//! Mutable device state shared by the servers, and change notification.

use std::collections::VecDeque;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::SystemTime;

use tokio::sync::{mpsc, watch};

use ovsc_clock::MediaClock;
use ovsc_proto::arc::{RxFlowInfo, SubscriptionStatus, TxFlowInfo};

use crate::buffer::TimedRing;
use crate::device::ExternalRings;
use crate::info::DeviceInfo;
use crate::{Error, Result};

/// A receive channel's subscription.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Subscription {
    pub tx_channel: String,
    pub tx_device: String,
    pub status: SubscriptionStatus,
}

/// State that controllers can change or observe.
#[derive(Clone, Debug)]
pub struct State {
    /// Current device name (user-assigned or factory).
    pub name: String,
    /// Another device using the device name, as mDNS shows it. Status only:
    /// setting it doesn't go through [`Shared::modify`].
    pub name_conflict: Option<crate::mdns::NameConflict>,
    /// The device name the device announces on the network, once it has
    /// claimed it, or from the start if it holds it already (see
    /// [`crate::Device::announced_name`]). Saved as the device's claim of
    /// the name ([`crate::SavedClaim`]), so a change goes through
    /// [`Shared::modify`], which wakes the task that saves the state.
    pub announced: Option<String>,
    /// Current transmit channel names (user-assigned or factory).
    pub tx_names: Vec<String>,
    /// Current receive channel names.
    pub rx_names: Vec<String>,
    /// Per receive channel.
    pub subscriptions: Vec<Option<Subscription>>,
    /// For ARC flow listings.
    pub tx_flows: Vec<TxFlowInfo>,
    pub rx_flows: Vec<RxFlowInfo>,
    /// Timing of each receive flow, by flow id, for the heartbeat.
    pub rx_flow_stats: Vec<(u16, Arc<FlowStats>)>,
    /// A receive latency set by a controller or the app, in ns, in place of
    /// the configured one. The running device keeps its latency
    /// ([`DeviceInfo::latency`]) until [`Shared::restart_rx`] applies the new
    /// one, which [`Shared::latency_requests`] listeners call.
    pub latency_override_ns: Option<u32>,
    /// The show lock: while it is on, controllers may not change the
    /// latency, which pauses the inputs, the sample rate or the encoding,
    /// which interrupt audio both ways, nor the device or channel names,
    /// which other devices' subscriptions depend on. Subscriptions stay
    /// open, and the app's changes still apply. See
    /// [`Shared::lock_remote_settings`].
    pub remote_settings_locked: bool,
    /// The lock as the app last set it, saved with the state so that it
    /// survives restarts; `None` until then, when the configuration's
    /// `lock_remote_settings` applies.
    pub remote_settings_lock_set: Option<bool>,
}

impl State {
    /// Index of the transmit channel called `name` (current or factory name).
    pub fn tx_channel_index(&self, info: &DeviceInfo, name: &str) -> Option<usize> {
        self.tx_names
            .iter()
            .position(|n| n.eq_ignore_ascii_case(name))
            .or_else(|| info.tx_channels.iter().position(|n| n.eq_ignore_ascii_case(name)))
    }
}

/// Messages to the conmon task.
#[derive(Debug)]
pub enum Notify {
    /// Receive channels (0-based) whose name or subscription changed.
    RxChannelsChanged(Vec<usize>),
    /// The show lock turned on or off ([`Shared::lock_remote_settings`]),
    /// which decides whether controllers may set the sample rate and the
    /// encoding.
    RemoteSettingsLockChanged,
}

/// Packet counters, written by the transmit thread and the receive threads
/// (relaxed increments) and read for status displays.
#[derive(Debug, Default)]
pub struct Counters {
    /// Audio packets sent.
    pub tx_packets: AtomicU64,
    /// Packets sent while a channel they carry had no audio from the backend.
    pub tx_underruns: AtomicU64,
    /// Audio packets received.
    pub rx_packets: AtomicU64,
    /// Received packets older than the receive latency on arrival.
    pub rx_late_packets: AtomicU64,
    /// How long received audio packets took from their timestamp to their
    /// arrival, less any extra latency their transmitter demands, over all
    /// receive flows since the device started: what receive latency would
    /// have played them all.
    pub rx_arrival: ArrivalHistogram,
    /// Audio packets the network stack refused to send (a full queue,
    /// no route, ...) or reported undeliverable (ICMP host or port
    /// unreachable).
    pub tx_send_errors: AtomicU64,
    /// The OS error code of the latest failed send, 0 if none or unknown.
    pub tx_last_send_error: AtomicI32,
    /// Audio packets sent more than the transmit thread's late allowance
    /// (250 µs) after their send time, timestamp + guard. The first packet
    /// of a flow, and the first after a resync, are not counted: they are
    /// up to one packet late by design.
    pub tx_late_packets: AtomicU64,
    /// The latest any audio packet left after its send time, in ns, since
    /// the device started (the packets [`Counters::tx_late_packets`] skips
    /// excluded).
    pub tx_max_lateness_ns: AtomicU64,
    /// Audio packets never sent: overdue by more than any receiver can
    /// play after a stall or a media clock step, or (never expected) too
    /// large to encode.
    pub tx_skipped_packets: AtomicU64,
    /// Times a flow's timeline restarted after a stall or a media clock
    /// step.
    pub tx_resyncs: AtomicU64,
    /// Unicast flows removed after 4 s without keepalives.
    pub tx_expired_flows: AtomicU64,
    /// Set when the transmit thread runs without real-time scheduling.
    pub tx_not_realtime: AtomicBool,
    /// Set once a receive thread has started without real-time scheduling,
    /// until the device restarts.
    pub rx_not_realtime: AtomicBool,
    /// Set when the transmit thread has stopped on a panic: no flow sends
    /// audio any more, and flow requests are refused until the device
    /// restarts.
    pub tx_engine_failed: AtomicBool,
    /// Packets missing from received flows: gaps in their timestamps.
    pub rx_lost_packets: AtomicU64,
    /// Received packets stamped ahead of our clock by more than a packet,
    /// a sign that the transmitter's clock disagrees with ours.
    pub rx_early_packets: AtomicU64,
    /// Datagrams dropped by receive flows: not from the flow's transmitter,
    /// or not whole frames of the flow's slots.
    pub rx_rejected_packets: AtomicU64,
}

/// How many received packets arrived within each 0.25 ms of their
/// timestamp, up to [`ArrivalHistogram::RANGE_US`], plus the latest arrival:
/// what receive latency the network needs. A few relaxed atomics per packet.
/// Arrivals of [`ArrivalHistogram::IGNORED_US`] or more are a clock step or
/// a restarted transmitter, not the network, and are left out.
#[derive(Debug)]
pub struct ArrivalHistogram {
    buckets: [AtomicU64; ArrivalHistogram::BUCKETS + 1],
    max_us: AtomicU64,
}

impl Default for ArrivalHistogram {
    fn default() -> Self {
        Self { buckets: std::array::from_fn(|_| AtomicU64::new(0)), max_us: AtomicU64::new(0) }
    }
}

impl ArrivalHistogram {
    /// The width of a bucket, in µs.
    pub const BUCKET_US: u64 = 250;
    /// The arrivals the buckets tell apart: up to the longest latency, 40 ms.
    /// Later ones share one last bucket.
    pub const RANGE_US: u64 = 40_000;
    /// Arrivals left out: no network delays a packet this long.
    pub const IGNORED_US: u64 = 1_000_000;
    const BUCKETS: usize = (Self::RANGE_US / Self::BUCKET_US) as usize;

    /// Counts a packet that arrived `samples` after its timestamp at
    /// `sample_rate`.
    pub fn record(&self, samples: u64, sample_rate: u32) {
        let us = samples.saturating_mul(1_000_000) / u64::from(sample_rate.max(1));
        if us >= Self::IGNORED_US {
            return;
        }
        let bucket = ((us / Self::BUCKET_US) as usize).min(Self::BUCKETS);
        self.buckets[bucket].fetch_add(1, Ordering::Relaxed);
        self.max_us.fetch_max(us, Ordering::Relaxed);
    }

    /// The latest arrival, in µs; `None` before any packet was counted.
    pub fn max_us(&self) -> Option<u64> {
        self.quantile_us(1.0).map(|_| self.max_us.load(Ordering::Relaxed))
    }

    /// The arrival, in µs (rounded up to the end of its bucket), within
    /// which the fraction `q` (0 to 1) of the packets arrived; `None` before
    /// any packet was counted. Past [`Self::RANGE_US`] it is the latest
    /// arrival. Not for real-time threads: it allocates.
    pub fn quantile_us(&self, q: f64) -> Option<u64> {
        let counts: Vec<u64> = self.buckets.iter().map(|b| b.load(Ordering::Relaxed)).collect();
        let total: u64 = counts.iter().sum();
        if total == 0 {
            return None;
        }
        let max = self.max_us.load(Ordering::Relaxed);
        let want = ((total as f64 * q.clamp(0.0, 1.0)).ceil() as u64).max(1);
        let mut seen = 0;
        for (i, &n) in counts.iter().enumerate() {
            seen += n;
            if seen >= want {
                let end = (i as u64 + 1) * Self::BUCKET_US;
                return Some(if i == Self::BUCKETS { max } else { end.min(max) });
            }
        }
        Some(max)
    }
}

/// What one receive flow's packets look like, written by its receive thread
/// (and [`FlowStats::degraded`] by the subscription manager).
#[derive(Debug, Default)]
pub struct FlowStats {
    /// The longest a packet took, from its timestamp to its arrival, in
    /// samples, since the heartbeat last took it.
    pub max_arrival: AtomicU32,
    /// Packets that arrived later than the flow's latency.
    pub late_packets: AtomicU64,
    /// The latest past its play time a packet arrived, in samples, since
    /// the flow's warning last reported it.
    pub max_late: AtomicU32,
    /// Packets accepted and written into the rings.
    pub packets: AtomicU64,
    /// Packets missing from the timestamp sequence.
    pub lost_packets: AtomicU64,
    /// Timestamp jumps too large to be packet loss (a transmitter restart,
    /// a clock step).
    pub discontinuities: AtomicU64,
    /// Packets stamped more than a packet ahead of our clock.
    pub early_packets: AtomicU64,
    /// The furthest ahead of our clock a packet was stamped, in samples,
    /// since someone last took it.
    pub max_early: AtomicU32,
    /// Datagrams dropped: from another address or source port than the
    /// flow's transmitter, or not whole frames of the flow's slots.
    pub rejected_packets: AtomicU64,
    /// The last dropped datagram, for diagnostics: source IPv4 address
    /// (high 32 bits), source port (next 16) and length (low 16).
    pub last_rejected: AtomicU64,
    /// Set while the flow recently lost packets or received them too late
    /// to play: audible trouble, though the flow still counts as receiving.
    pub degraded: AtomicBool,
}

/// A change a controller made, or tried to make, to a setting that
/// interrupts audio or that other devices depend on: the latency, the sample
/// rate, the encoding or a name. Kept so that the app can show who did what
/// once the audio dropped, or why a controller's change did not take.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemoteChange {
    /// When, by the system clock.
    pub at: SystemTime,
    /// The controller's address.
    pub from: SocketAddr,
    /// What it asked for, in words: "the receive latency to 2 ms".
    pub what: String,
    /// Whether it was refused because remote settings are locked.
    pub refused: bool,
}

/// The last few [`RemoteChange`]s, oldest first. Clones share the log: a
/// daemon hands it to the device it restarts
/// ([`crate::StartOptions::remote_changes`]), so that what controllers
/// changed before a restart (a new network address) is still listed
/// afterwards.
#[derive(Clone, Debug, Default)]
pub struct RemoteChanges(Arc<Mutex<VecDeque<RemoteChange>>>);

impl RemoteChanges {
    /// How many changes the log keeps.
    pub const KEPT: usize = 8;

    /// Adds `change`, dropping the oldest beyond [`RemoteChanges::KEPT`].
    pub fn push(&self, change: RemoteChange) {
        let mut log = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if log.len() == Self::KEPT {
            log.pop_front();
        }
        log.push_back(change);
    }

    /// The changes kept, oldest first.
    pub fn recent(&self) -> Vec<RemoteChange> {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).iter().cloned().collect()
    }
}

/// The receive latency a device runs at: received audio plays this long
/// after its timestamp. Unlike the rest of [`DeviceInfo`], it changes while
/// the device runs ([`crate::Device::restart_rx`]), and only the receive side
/// follows it: the receive flows, and audio backends, which read the receive
/// rings this far behind the media clock. Clones share the value. Reading it
/// neither locks nor allocates, so real-time threads may.
#[derive(Clone, Debug)]
pub struct RxLatency(Arc<AtomicU64>);

impl RxLatency {
    /// A latency of `ns`, which is `samples` at the device's sample rate
    /// ([`crate::config::latency_samples`]).
    pub fn new(ns: u32, samples: u64) -> Self {
        Self(Arc::new(AtomicU64::new(pack_latency(ns, samples))))
    }

    /// The latency in ns and in samples, read together.
    pub fn get(&self) -> (u32, u64) {
        let v = self.0.load(Ordering::Relaxed);
        ((v >> 32) as u32, v & u64::from(u32::MAX))
    }

    /// The latency in ns.
    pub fn ns(&self) -> u32 {
        self.get().0
    }

    /// The latency in samples at the device's sample rate.
    pub fn samples(&self) -> u64 {
        self.get().1
    }

    /// Sets the latency. Only for one you made yourself (to test an audio
    /// backend, say): a device's own is set by
    /// [`crate::Device::restart_rx`], which also requests its receive flows
    /// again for it.
    pub fn set(&self, ns: u32, samples: u64) {
        self.0.store(pack_latency(ns, samples), Ordering::Relaxed);
    }
}

/// Both halves of a latency in one word, so that they are read together:
/// ns above, samples below (40 ms at 192 kHz is 7680 samples).
fn pack_latency(ns: u32, samples: u64) -> u64 {
    u64::from(ns) << 32 | samples.min(u64::from(u32::MAX))
}

/// A sample rate or bit depth that a controller asked for, applied when the
/// device next starts; see [`Shared::request_format`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FormatRequest {
    pub sample_rate: Option<u32>,
    pub bits_per_sample: Option<u16>,
}

/// What every task of a device shares.
pub struct Shared {
    pub info: DeviceInfo,
    state: Mutex<State>,
    /// Bumped whenever configuration-like state (names, subscriptions)
    /// changes. Status-only updates don't bump it.
    generation: watch::Sender<u64>,
    pub clock: MediaClock,
    pub rx_rings: Vec<Arc<TimedRing>>,
    pub tx_rings: Vec<Arc<TimedRing>>,
    /// Shared with the receive threads, which don't hold the rest.
    pub counters: Arc<Counters>,
    notify: mpsc::UnboundedSender<Notify>,
    /// The latest latency asked for, in ns; see [`Shared::request_latency`].
    latency_request: watch::Sender<Option<u32>>,
    /// Bumped whenever [`Shared::restart_rx`] changes the receive latency,
    /// to wake the receive manager.
    rx_restart: watch::Sender<u64>,
    /// Whether controllers may change the sample rate and the bit depth:
    /// only when something listens to [`Shared::format_requests`].
    pub format_configurable: bool,
    /// The latest format asked for; see [`Shared::request_format`].
    format_request: watch::Sender<FormatRequest>,
    /// What controllers changed or tried to change; see [`RemoteChange`].
    pub remote_changes: RemoteChanges,
}

impl Shared {
    /// Creates the shared state, with rings of `ring_capacity` samples on the
    /// heap, or with `rings` when given. Those must match the channel counts
    /// and have exactly `ring_capacity` samples each.
    pub fn new(
        info: DeviceInfo,
        state: State,
        clock: MediaClock,
        ring_capacity: usize,
        rings: Option<ExternalRings>,
        format_configurable: bool,
        remote_changes: RemoteChanges,
    ) -> Result<(Arc<Self>, mpsc::UnboundedReceiver<Notify>)> {
        let (rx_rings, tx_rings) = match rings {
            Some(r) => {
                check_rings("rx", &r.rx, info.rx_channels.len(), ring_capacity)?;
                check_rings("tx", &r.tx, info.tx_channels.len(), ring_capacity)?;
                (r.rx, r.tx)
            }
            None => {
                let rings = |n: usize| (0..n).map(|_| Arc::new(TimedRing::new(ring_capacity)));
                (rings(info.rx_channels.len()).collect(), rings(info.tx_channels.len()).collect())
            }
        };
        let (notify, notify_rx) = mpsc::unbounded_channel();
        let shared = Arc::new(Self {
            rx_rings,
            tx_rings,
            info,
            state: Mutex::new(state),
            generation: watch::channel(0).0,
            clock,
            counters: Arc::default(),
            notify,
            latency_request: watch::channel(None).0,
            rx_restart: watch::channel(0).0,
            format_configurable,
            format_request: watch::channel(FormatRequest::default()).0,
            remote_changes,
        });
        Ok((shared, notify_rx))
    }

    /// Read access to the state. Keep the guard short-lived.
    pub fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Changes names or subscriptions and wakes everyone who reacts to them.
    pub fn modify<R>(&self, f: impl FnOnce(&mut State) -> R) -> R {
        let r = f(&mut self.state());
        self.generation.send_modify(|g| *g += 1);
        r
    }

    /// Sets the receive latency to `ns`, saved with the other state for the
    /// next start of the device, and tells [`Shared::latency_requests`]
    /// listeners, who apply it with [`Shared::restart_rx`].
    pub fn request_latency(&self, ns: u32) -> crate::Result<()> {
        // The rule the device checks when it starts with this latency.
        let guard_us = (self.info.tx_guard_ns / 1000) as u32;
        crate::config::check_latency_ms("the latency", ns as f64 / 1e6, guard_us)?;
        self.modify(|s| s.latency_override_ns = Some(ns));
        self.latency_request.send_replace(Some(ns));
        Ok(())
    }

    /// Wakes up whenever [`Shared::request_latency`] asks for a latency.
    pub fn latency_requests(&self) -> watch::Receiver<Option<u32>> {
        self.latency_request.subscribe()
    }

    /// The receive latency asked for last, in ns: the one the device runs
    /// at once [`Shared::restart_rx`] has applied it, and starts with next.
    /// Without a request, the one it runs at.
    pub fn configured_latency_ns(&self) -> u32 {
        self.state().latency_override_ns.unwrap_or_else(|| self.info.latency.ns())
    }

    /// Applies the receive latency asked for last
    /// ([`Shared::configured_latency_ns`]) to the receive side: from now on
    /// [`DeviceInfo::latency`] holds it, and the receive manager requests
    /// every receive flow again with it. Nothing else changes: the transmit
    /// flows, flow control and the mDNS records go on as they are. Returns
    /// whether the latency changed.
    pub fn restart_rx(&self) -> bool {
        let ns = self.configured_latency_ns();
        let samples = crate::config::latency_samples(ns, self.info.sample_rate);
        if self.info.latency.get() == (ns, samples) {
            return false;
        }
        self.info.latency.set(ns, samples);
        self.rx_restart.send_modify(|n| *n += 1);
        true
    }

    /// Wakes up whenever [`Shared::restart_rx`] changes the receive latency.
    pub fn rx_restarts(&self) -> watch::Receiver<u64> {
        self.rx_restart.subscribe()
    }

    /// Asks for a new sample rate or bit depth, for [`Shared::format_requests`]
    /// listeners to apply (the device restarts). Fails unless the device is
    /// [`Shared::format_configurable`] and the values are valid.
    pub fn request_format(&self, request: FormatRequest) -> crate::Result<()> {
        if !self.format_configurable {
            return Err(Error::Config("the format of this device is fixed".into()));
        }
        if let Some(rate) = request.sample_rate {
            if !crate::config::SAMPLE_RATES.contains(&rate) {
                return Err(Error::Config(format!("unsupported sample rate {rate}")));
            }
        }
        if let Some(bits) = request.bits_per_sample {
            if !crate::config::BITS_PER_SAMPLE.contains(&bits) {
                return Err(Error::Config(format!("unsupported bit depth {bits}")));
            }
        }
        self.format_request.send_modify(|r| {
            r.sample_rate = request.sample_rate.or(r.sample_rate);
            r.bits_per_sample = request.bits_per_sample.or(r.bits_per_sample);
        });
        Ok(())
    }

    /// Wakes up whenever [`Shared::request_format`] asks for a format.
    pub fn format_requests(&self) -> watch::Receiver<FormatRequest> {
        self.format_request.subscribe()
    }

    /// The format asked for and not applied yet.
    pub fn pending_format(&self) -> FormatRequest {
        *self.format_request.borrow()
    }

    /// Whether the show lock is on: see [`State::remote_settings_locked`].
    pub fn remote_settings_locked(&self) -> bool {
        self.state().remote_settings_locked
    }

    /// Turns the show lock on or off, and saves that with the state: from
    /// then on it replaces the configuration's `lock_remote_settings`. Only
    /// the device's owner (the app) calls this; controllers cannot.
    pub fn lock_remote_settings(&self, locked: bool) {
        let changed = self.modify(|s| {
            let changed = s.remote_settings_locked != locked;
            s.remote_settings_locked = locked;
            s.remote_settings_lock_set = Some(locked);
            changed
        });
        // Conmon tells controllers again whether the format is settable.
        if changed {
            self.notify(Notify::RemoteSettingsLockChanged);
        }
    }

    /// Notes a controller's change, or refused attempt, in
    /// [`Shared::remote_changes`].
    pub fn record_remote_change(&self, from: SocketAddr, what: String, refused: bool) {
        self.remote_changes.push(RemoteChange { at: SystemTime::now(), from, what, refused });
    }

    /// Subscribes to [`Shared::modify`] notifications.
    pub fn watch(&self) -> watch::Receiver<u64> {
        self.generation.subscribe()
    }

    pub fn notify(&self, n: Notify) {
        let _ = self.notify.send(n);
    }

    /// Current device name.
    pub fn name(&self) -> String {
        self.state().name.clone()
    }
}

fn check_rings(
    what: &str,
    rings: &[Arc<TimedRing>],
    channels: usize,
    capacity: usize,
) -> Result<()> {
    if rings.len() != channels {
        return Err(Error::Config(format!(
            "{} external {what} rings for {channels} {what} channels",
            rings.len()
        )));
    }
    if let Some(r) = rings.iter().find(|r| r.capacity() != capacity) {
        return Err(Error::Config(format!(
            "external {what} ring of {} samples, ring_capacity is {capacity}",
            r.capacity()
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::ArrivalHistogram;

    #[test]
    fn arrival_quantiles() {
        let h = ArrivalHistogram::default();
        assert_eq!((h.quantile_us(0.999), h.max_us()), (None, None));
        // 998 packets 1 ms after their timestamp (48 samples at 48 kHz),
        // one at 7.1 ms, one at 60 ms.
        for _ in 0..998 {
            h.record(48, 48_000);
        }
        h.record(341, 48_000);
        h.record(2_880, 48_000);
        // 1 ms is in the 1.0–1.25 ms bucket.
        assert_eq!(h.quantile_us(0.5), Some(1_250));
        assert_eq!(h.quantile_us(0.998), Some(1_250));
        // The 999th packet: the end of the 7.0–7.25 ms bucket.
        assert_eq!(h.quantile_us(0.999), Some(7_250));
        // The last, past the buckets' range: the latest arrival.
        assert_eq!(h.quantile_us(1.0), Some(60_000));
        assert_eq!(h.max_us(), Some(60_000));
        // A clock step's 2 s is left out.
        h.record(96_000, 48_000);
        assert_eq!(h.max_us(), Some(60_000));
    }

    #[test]
    fn a_quantile_is_never_past_the_latest_arrival() {
        let h = ArrivalHistogram::default();
        h.record(10, 48_000); // 208 µs, in the first bucket
        assert_eq!(h.quantile_us(0.999), Some(208));
    }
}
