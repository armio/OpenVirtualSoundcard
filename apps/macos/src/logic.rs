//! The app's decisions, apart from the UI so they can be tested: what an
//! edit changes and restarts, and the words shown for values and problems.

use std::io;
use std::time::Duration;

use ovsc_control::{
    BITS_PER_SAMPLE, ClockInfo, DeviceStatus, DriverInfo, InterfaceInfo, LATENCY_CHOICES_MS,
    PROTOCOL_VERSION, Restart, RxChannelStatus, SAMPLE_RATES, Settings, SettingsChange, Status,
};

/// The command that starts the daemon, for when it does not run.
pub const START_COMMAND: &str =
    "sudo launchctl bootstrap system /Library/LaunchDaemons/org.openvirtualsoundcard.daemon.plist";

/// The network interface menu's entry for the interface of the default
/// route (an empty setting), when which one that is is not known.
pub const AUTOMATIC_INTERFACE: &str = "Automatic (default route)";

/// The longest device name, as for `ovsc_proto::validate_device_name`.
pub const MAX_NAME_LEN: usize = 31;

/// The fields of `edited` that differ from the daemon's `current` settings.
/// The name is sent without surrounding spaces.
pub fn change(current: &Settings, edited: &Settings) -> SettingsChange {
    let name = edited.name.trim();
    SettingsChange {
        name: (name != current.name).then(|| name.to_owned()),
        interface: (edited.interface != current.interface).then(|| edited.interface.clone()),
        sample_rate: (edited.sample_rate != current.sample_rate).then_some(edited.sample_rate),
        bits_per_sample: (edited.bits_per_sample != current.bits_per_sample)
            .then_some(edited.bits_per_sample),
        rx_channels: (edited.rx_channels != current.rx_channels).then_some(edited.rx_channels),
        tx_channels: (edited.tx_channels != current.tx_channels).then_some(edited.tx_channels),
        latency_ms: (edited.latency_ms != current.latency_ms).then_some(edited.latency_ms),
        lock_remote_settings: (edited.lock_remote_settings != current.lock_remote_settings)
            .then_some(edited.lock_remote_settings),
    }
}

/// The edit under review, a line per field: `Sample rate: 48 kHz → 96 kHz`.
pub fn change_lines(current: &Settings, change: &SettingsChange) -> Vec<String> {
    let interface = |s: &str| if s.is_empty() { "Automatic".to_owned() } else { s.to_owned() };
    let mut lines = Vec::new();
    let mut line = |field: &str, from: String, to: String| {
        lines.push(format!("{field}: {from} → {to}"));
    };
    if let Some(name) = &change.name {
        line("Name", current.name.clone(), name.clone());
    }
    if let Some(i) = &change.interface {
        line("Network interface", interface(&current.interface), interface(i));
    }
    if let Some(rate) = change.sample_rate {
        line("Sample rate", rate_label(current.sample_rate), rate_label(rate));
    }
    if let Some(bits) = change.bits_per_sample {
        line("Bit depth", bits_label(current.bits_per_sample), bits_label(bits));
    }
    if let Some(n) = change.rx_channels {
        line("Receive channels", current.rx_channels.to_string(), n.to_string());
    }
    if let Some(n) = change.tx_channels {
        line("Transmit channels", current.tx_channels.to_string(), n.to_string());
    }
    if let Some(ms) = change.latency_ms {
        line("RX latency", latency_label(current.latency_ms), latency_label(ms));
    }
    if let Some(locked) = change.lock_remote_settings {
        let word = |l: bool| if l { "locked" } else { "allowed" }.to_owned();
        line("Remote edits", word(current.lock_remote_settings), word(locked));
    }
    lines
}

/// What applying `change` should restart. The daemon's answer has the last
/// word; this decides whether to ask first.
pub fn expected_restart(change: &SettingsChange) -> Restart {
    if change.interface.is_some()
        || change.sample_rate.is_some()
        || change.bits_per_sample.is_some()
        || change.rx_channels.is_some()
        || change.tx_channels.is_some()
    {
        Restart::Daemon
    } else if change.latency_ms.is_some() {
        Restart::Receive
    } else {
        Restart::None
    }
}

/// What a change that restarts `restart` cuts, in one line to lead with:
/// what stops, and for how long.
pub fn interruption_headline(restart: Restart) -> Option<&'static str> {
    match restart {
        Restart::None => None,
        Restart::Receive => Some("Inputs stop for about a second. Returns carry on."),
        Restart::Device => Some("Inputs and returns stop for a second or two."),
        Restart::Daemon => Some("Inputs and returns stop for 10–20 s."),
    }
}

/// What applying a change that restarts `restart` does to the audio, if
/// anything, past the headline. A new latency restarts the inputs only. A
/// restart of the network engine (by daemons before that) or of the daemon
/// closes the flows other devices receive from this one too, so the
/// returns to a console drop with the inputs. Receivers subscribe again on
/// their own once the device is back under the same name, so `renamed`
/// says whether that holds.
pub fn interruption(restart: Restart, renamed: bool) -> Option<String> {
    let back = if renamed {
        ""
    } else {
        " Devices receiving from it, such as a console taking returns, subscribe again on their \
         own once it is back."
    };
    match restart {
        Restart::None => None,
        Restart::Receive => Some(
            "This device's inputs stop while it requests them again at the new latency. The \
             feeds other devices receive from it, such as returns to the console, carry on. Core \
             Audio sees the device change its input timing, and some applications restart their \
             audio engine on that, which interrupts their audio for a moment."
                .to_owned(),
        ),
        Restart::Device => Some(format!(
            "The network engine restarts: this device's inputs stop, and so do the feeds other \
             devices receive from it.{back}"
        )),
        Restart::Daemon => Some(format!(
            "OpenVirtualSoundcard restarts and its clock locks again: this device's inputs stop, \
             and so do the feeds other devices receive from it.{back}"
        )),
    }
}

/// The devices receiving from this one, as the status lists them: names,
/// or addresses for those that gave none.
pub fn receivers(device: Option<&DeviceStatus>) -> Vec<String> {
    let mut names: Vec<String> = device
        .map(|d| &d.tx_flows[..])
        .unwrap_or_default()
        .iter()
        .map(|f| {
            f.receiver.clone().unwrap_or_else(|| {
                f.destination.rsplit_once(':').map_or(&f.destination[..], |(ip, _)| ip).to_owned()
            })
        })
        .collect();
    names.sort();
    names.dedup();
    names
}

/// What renaming the device from `old` to `new` does to the devices
/// subscribed to its channels. Dante subscriptions name the transmitting
/// device (`channel@device`), so theirs stop resolving, and stay so after
/// any restart, until they are made again. Who receives now is listed
/// apart ([`Confirmation::receivers`]), not run into these words.
pub fn rename_warning(old: &str, new: &str) -> String {
    format!(
        "Subscriptions to this device's channels name \"{old}\". Once it is \"{new}\" they stop \
         resolving, and the returns they carry stay silent, through any restart, until each \
         receiver is subscribed again to \"{new}\" in Dante Controller."
    )
}

/// What the user must accept before a change is sent: a fixed title and
/// headline, details, and the devices it cuts off, listed apart so that a
/// long list scrolls instead of pushing the buttons away.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Confirmation {
    pub title: &'static str,
    /// What stops, and for how long: the first thing read.
    pub headline: String,
    pub details: Vec<String>,
    /// The devices receiving from this one now whose audio the change
    /// cuts; empty when it leaves the returns alone.
    pub receivers: Vec<String>,
    pub button: &'static str,
}

impl Confirmation {
    /// The heading of the receiver list: `32 receivers affected`. None when
    /// the change leaves the returns alone.
    pub fn receivers_heading(&self) -> Option<String> {
        match self.receivers.len() {
            0 => None,
            1 => Some("1 receiver affected".to_owned()),
            n => Some(format!("{n} receivers affected")),
        }
    }
}

/// The confirmation `change` needs, if it interrupts audio or breaks other
/// devices' subscriptions: a restart of either kind, or a new name.
/// `current` is the device's name now and `receivers` who receives from it.
pub fn confirmation(
    change: &SettingsChange,
    current: &str,
    receivers: &[String],
) -> Option<Confirmation> {
    let restart = expected_restart(change);
    let renamed = change.name.is_some();
    let mut details: Vec<String> = interruption(restart, renamed).into_iter().collect();
    if let Some(name) = &change.name {
        details.push(rename_warning(current, name));
        if receivers.is_empty() {
            details.push(
                "No device receives from this one right now, but subscriptions to it may still \
                 exist."
                    .to_owned(),
            );
        }
    }
    if details.is_empty() {
        return None;
    }
    let (title, button) = match restart {
        Restart::Daemon => ("Restart OpenVirtualSoundcard?", "Restart"),
        Restart::Device => ("Restart the network engine?", "Restart"),
        Restart::Receive => ("Restart the inputs?", "Restart"),
        Restart::None => ("Rename the device?", "Rename"),
    };
    let headline = match interruption_headline(restart) {
        Some(h) => h.to_owned(),
        None => "Returns to subscribed devices stop until each is subscribed again.".to_owned(),
    };
    // A new latency leaves the returns alone, unless the name changes too.
    let cuts_returns = renamed || matches!(restart, Restart::Device | Restart::Daemon);
    let receivers = if cuts_returns { receivers.to_vec() } else { Vec::new() };
    Some(Confirmation { title, headline, details, receivers, button })
}

/// What the show lock does, for the settings form.
pub const LOCK_HELP: &str = "While locked, Dante Controller cannot change the latency, sample \
    rate, encoding or names. Routing stays open, and changes made here still apply.";

/// The show lock's state, for the status and the header.
pub fn lock_label(locked: bool) -> &'static str {
    if locked { "Remote edits locked" } else { "Remote edits allowed" }
}

/// What the user is told once the daemon accepted `change`, which restarts
/// `restart`: what happens to the audio. A rename leaves a task too
/// ([`Resubscribe`]), shown apart from this; so the words here never say
/// the receivers come back on their own when the name changed.
pub fn applied_message(change: &SettingsChange, restart: Restart) -> String {
    let renamed = change.name.is_some();
    let on_their_own =
        if renamed { "" } else { " Devices receiving from this one subscribe again on their own." };
    match restart {
        Restart::Receive => "Saved. The inputs return at the new latency in about a second; the \
                             returns carried on."
            .to_owned(),
        Restart::Device => format!(
            "Saved. The network engine restarts; audio returns in a second or two.{on_their_own}"
        ),
        Restart::Daemon => format!(
            "Saved. OpenVirtualSoundcard restarts; audio returns in 10–20 seconds.{on_their_own}"
        ),
        Restart::None if renamed => "Saved. The new name applies now.".to_owned(),
        Restart::None => match change.lock_remote_settings {
            Some(true) => "Saved. Dante Controller can no longer change these settings.",
            Some(false) => "Saved. Dante Controller can change these settings again.",
            None => "Saved.",
        }
        .to_owned(),
    }
}

/// What is left to do after a rename, kept in view until the user is done
/// with it: the receivers that subscribed to the old name, as listed
/// before the change.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Resubscribe {
    pub old: String,
    pub new: String,
    pub receivers: Vec<String>,
}

impl Resubscribe {
    /// The task after `change`, sent while the device was called `old` and
    /// `receivers` received from it, if it renames the device.
    pub fn after(change: &SettingsChange, old: &str, receivers: &[String]) -> Option<Resubscribe> {
        let new = change.name.as_deref()?;
        (new != old).then(|| Resubscribe {
            old: old.to_owned(),
            new: new.to_owned(),
            receivers: receivers.to_vec(),
        })
    }

    /// `studio-mac → studio-b. Reconnect console-foh in Dante Controller.`
    pub fn text(&self) -> String {
        let who = match &self.receivers[..] {
            [] => "every device subscribed to its channels".to_owned(),
            [one] => one.clone(),
            [a, b] => format!("{a} and {b}"),
            [a, b, c] => format!("{a}, {b} and {c}"),
            [a, b, rest @ ..] => format!("{a}, {b} and {} more", rest.len()),
        };
        let old = if self.old.is_empty() { "The old name" } else { &self.old };
        format!("{old} → {}. Reconnect {who} in Dante Controller.", self.new)
    }
}

/// The user's edit of the `old` settings carried over to `new` ones from the
/// daemon: fields the user changed keep the edit, the others take the new
/// value.
pub fn rebase(old: &Settings, edited: &Settings, new: &Settings) -> Settings {
    fn pick<T: PartialEq + Clone>(old: &T, edited: &T, new: &T) -> T {
        if edited == old { new.clone() } else { edited.clone() }
    }
    Settings {
        name: if edited.name.trim() == old.name { new.name.clone() } else { edited.name.clone() },
        interface: pick(&old.interface, &edited.interface, &new.interface),
        sample_rate: pick(&old.sample_rate, &edited.sample_rate, &new.sample_rate),
        bits_per_sample: pick(&old.bits_per_sample, &edited.bits_per_sample, &new.bits_per_sample),
        rx_channels: pick(&old.rx_channels, &edited.rx_channels, &new.rx_channels),
        tx_channels: pick(&old.tx_channels, &edited.tx_channels, &new.tx_channels),
        latency_ms: pick(&old.latency_ms, &edited.latency_ms, &new.latency_ms),
        lock_remote_settings: pick(
            &old.lock_remote_settings,
            &edited.lock_remote_settings,
            &new.lock_remote_settings,
        ),
    }
}

/// What is wrong with the name in the form, if the user changed it. An
/// unchanged name is never a problem, even an empty one: a device without a
/// name of its own (`name = ""`, named after its interface once it runs)
/// shows an empty name while its engine waits for the network, and the
/// other settings must still apply.
pub fn edited_name_problem(current: &str, edited: &str) -> Option<&'static str> {
    if edited == current { None } else { name_problem(edited) }
}

/// Why `name` cannot be the device name, if it cannot: the daemon takes 1–31
/// ASCII letters, digits and inner hyphens.
pub fn name_problem(name: &str) -> Option<&'static str> {
    let name = name.trim();
    if name.is_empty() {
        Some("Enter a name.")
    } else if !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') {
        Some("Use only letters A–Z, digits and hyphens.")
    } else if name.len() > MAX_NAME_LEN {
        Some("Use at most 31 characters.")
    } else if name.starts_with('-') || name.ends_with('-') {
        Some("The name cannot start or end with a hyphen.")
    } else {
        None
    }
}

/// `x` with at most three decimals and no trailing zeros: `44.1`, `48`.
fn decimal(x: f64) -> String {
    let s = format!("{x:.3}");
    s.trim_end_matches('0').trim_end_matches('.').to_owned()
}

/// A sample rate in kHz: `44.1 kHz`.
pub fn rate_label(hz: u32) -> String {
    format!("{} kHz", decimal(f64::from(hz) / 1000.0))
}

/// A bit depth: `24-bit`.
pub fn bits_label(bits: u16) -> String {
    format!("{bits}-bit")
}

/// The bit depths to offer, with `current` among them.
pub fn bits_choices(current: u16) -> Vec<u16> {
    let mut bits = BITS_PER_SAMPLE.to_vec();
    if !bits.contains(&current) {
        bits.push(current);
        bits.sort_unstable();
    }
    bits
}

/// A latency: `0.25 ms`, `4 ms`.
pub fn latency_label(ms: f64) -> String {
    format!("{} ms", decimal(ms))
}

/// The sample rates to offer, with `current` among them.
pub fn rate_choices(current: u32) -> Vec<u32> {
    let mut rates = SAMPLE_RATES.to_vec();
    if !rates.contains(&current) {
        rates.push(current);
        rates.sort_unstable();
    }
    rates
}

/// The latencies to offer, with `current` among them.
pub fn latency_choices(current: f64) -> Vec<f64> {
    let mut choices = LATENCY_CHOICES_MS.to_vec();
    if !choices.contains(&current) {
        choices.push(current);
        choices.sort_by(f64::total_cmp);
    }
    choices
}

/// An interface as the menu shows it: `USB 10/100/1000 LAN — en7 (192.168.0.8)`,
/// or `(no address)` for an adapter without IPv4 yet.
pub fn interface_label(interface: &InterfaceInfo) -> String {
    let mut label = String::new();
    if !interface.description.is_empty() && interface.description != interface.name {
        label.push_str(&interface.description);
        label.push_str(" — ");
    }
    label.push_str(&interface.name);
    if interface.ipv4.is_empty() {
        label.push_str(" (no address)");
    } else {
        label.push_str(&format!(" ({})", interface.ipv4.join(", ")));
    }
    label
}

/// The Automatic entry, naming the interface it stands for when that is
/// known: `Automatic · Wi-Fi · en0 · 10.0.0.3`. The running device's
/// interface when it runs on the automatic setting (`automatic_now`),
/// else the interface of the default route.
pub fn automatic_label(
    interfaces: &[InterfaceInfo],
    device: Option<&DeviceStatus>,
    automatic_now: bool,
) -> String {
    let (name, ip) = match device {
        Some(d) if automatic_now && !d.interface.is_empty() => (d.interface.clone(), d.ip.clone()),
        _ => match interfaces.iter().find(|i| i.default_route) {
            Some(i) => (i.name.clone(), i.ipv4.first().cloned().unwrap_or_default()),
            None => return AUTOMATIC_INTERFACE.to_owned(),
        },
    };
    let description = interfaces
        .iter()
        .find(|i| i.name == name)
        .map(|i| i.description.clone())
        .filter(|d| !d.is_empty() && *d != name);
    let mut parts = vec!["Automatic".to_owned()];
    parts.extend(description);
    parts.push(name);
    if !ip.is_empty() {
        parts.push(ip);
    }
    parts.join(" · ")
}

/// What is wrong with choosing `value` as the interface, if it is an
/// adapter without an address.
pub fn interface_problem(interfaces: &[InterfaceInfo], value: &str) -> Option<&'static str> {
    interfaces.iter().any(|i| i.name == value && i.ipv4.is_empty()).then_some(
        "This adapter has no IPv4 address yet: the device cannot run on it until it gets one.",
    )
}

/// The network interface menu: each entry's setting and label. Automatic
/// (labelled `automatic`, see [`automatic_label`]) comes first, then the
/// interfaces, then each of `keep` (the configured and the selected
/// setting) that is none of them, so it stays visible.
pub fn interface_choices(
    interfaces: &[InterfaceInfo],
    keep: &[&str],
    automatic: String,
) -> Vec<(String, String)> {
    let mut choices = vec![(String::new(), automatic)];
    choices.extend(interfaces.iter().map(|i| (i.name.clone(), interface_label(i))));
    for &value in keep {
        if choices.iter().any(|(v, _)| v == value) {
            continue;
        }
        // The setting may be an address rather than a name.
        let label = match interfaces.iter().find(|i| i.ipv4.iter().any(|a| a == value)) {
            Some(i) => format!("{value} (on {})", i.name),
            None => format!("{value} (not available)"),
        };
        choices.push((value.to_owned(), label));
    }
    choices
}

/// The colour of a status light.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Light {
    Green,
    Amber,
    Red,
    Grey,
}

/// The panel's background in the light and dark themes (egui's
/// `panel_fill`, which modal windows share).
pub const BACKGROUND: [[u8; 3]; 2] = [[248, 248, 248], [27, 27, 27]];

/// A light's colour in the light (`dark` false) or dark theme. macOS's
/// system colours are too pale on a light background (its orange is
/// 1.9:1), so the light theme takes darker ones, close to macOS's
/// increased-contrast colours. Text keeps the theme's colour wherever it
/// can; these also hold 4.5:1 for the few words drawn in them.
pub fn rgb(light: Light, dark: bool) -> [u8; 3] {
    match (light, dark) {
        (Light::Green, false) => [0x1B, 0x7A, 0x36],
        (Light::Amber, false) => [0xA8, 0x4A, 0x00],
        (Light::Red, false) => [0xC4, 0x12, 0x1E],
        (Light::Grey, false) => [0x6A, 0x6A, 0x70],
        (Light::Green, true) => [0x30, 0xD1, 0x58],
        (Light::Amber, true) => [0xFF, 0x9F, 0x0A],
        (Light::Red, true) => [0xFF, 0x6B, 0x61],
        (Light::Grey, true) => [0x98, 0x98, 0x9D],
    }
}

/// The WCAG contrast ratio of two sRGB colours, 1 to 21.
#[cfg(test)]
pub fn contrast(a: [u8; 3], b: [u8; 3]) -> f64 {
    fn luminance([r, g, b]: [u8; 3]) -> f64 {
        let channel = |c: u8| {
            let c = f64::from(c) / 255.0;
            if c <= 0.04045 { c / 12.92 } else { ((c + 0.055) / 1.055).powf(2.4) }
        };
        0.2126 * channel(r) + 0.7152 * channel(g) + 0.0722 * channel(b)
    }
    let (la, lb) = (luminance(a), luminance(b));
    (la.max(lb) + 0.05) / (la.min(lb) + 0.05)
}

/// The clock's light and word.
pub fn clock_light(clock: &ClockInfo) -> (Light, String) {
    let (light, text) = match clock.state.as_str() {
        "Locked" => (Light::Green, "Locked"),
        "Locking" => (Light::Amber, "Locking"),
        "Holdover" => (Light::Amber, "Holdover"),
        "Unlocked" => (Light::Red, "Unlocked"),
        "FreeRunning" => (Light::Grey, "Free running"),
        other => (if clock.locked { Light::Green } else { Light::Grey }, other),
    };
    (light, text.to_owned())
}

/// Where the clock comes from, in words.
pub fn clock_source_label(source: &str) -> String {
    match source {
        "ptp" => "The network (PTP)".to_owned(),
        "free" => "This Mac's own clock".to_owned(),
        other => other.to_owned(),
    }
}

/// The command that brings a failed driver back.
pub const RESTART_CORE_AUDIO: &str = "sudo killall coreaudiod";

/// The driver's light and word: whether the Core Audio device is there and
/// ready, whether or not anything uses it. Red when missing or failed.
pub fn driver_light(driver: &DriverInfo) -> (Light, &'static str) {
    if driver.faulted {
        (Light::Red, "Failed")
    } else if driver.connected {
        (Light::Green, "Ready")
    } else {
        (Light::Red, "Not connected")
    }
}

/// What the driver light means now.
pub fn driver_detail(driver: &DriverInfo) -> String {
    let what = if driver.faulted {
        format!(
            "The driver has failed: every input and return is silent. Restart Core Audio with \
             {RESTART_CORE_AUDIO} in Terminal."
        )
    } else if driver.connected {
        "The Core Audio device is loaded and connected: applications can use it.".to_owned()
    } else {
        "The Core Audio driver is not connected: the device does not appear in applications."
            .to_owned()
    };
    if driver.detail.is_empty() { what } else { format!("{what}\n{}", driver.detail) }
}

/// The client light: whether an application plays or records through the
/// device, and how that goes. Apart from the driver's, so that a ready
/// device nobody uses is never read as audio flowing. Grey without a
/// client; red when one plays but the audio is held back or the driver
/// failed (audio down now); amber with recent dropouts.
pub fn client_light(driver: &DriverInfo) -> (Light, &'static str) {
    if driver.faulted {
        (Light::Red, "Silent")
    } else if !driver.io_running {
        (Light::Grey, "None")
    } else if !driver.audio_flowing {
        (Light::Red, "Held back")
    } else if driver.audio_trouble {
        (Light::Amber, "Dropouts")
    } else {
        (Light::Green, "Active")
    }
}

/// Where the returns can be checked: this app sees what it sends, not
/// whether it arrives.
pub const DESTINATION_METERS: &str = "Whether the returns arrive shows on the receiving \
    devices' meters: the console's inputs, or Dante Controller.";

/// What the client light means now.
pub fn client_detail(driver: &DriverInfo) -> String {
    match client_light(driver).1 {
        "Silent" => format!(
            "The driver has failed: every input and return is silent. Restart Core Audio with \
             {RESTART_CORE_AUDIO} in Terminal."
        ),
        "None" if driver.connected => "No application is playing or recording through \
                                       OpenVirtualSoundcard. The driver is ready: audio flows \
                                       once one starts."
            .to_owned(),
        "None" => "No application is playing or recording through OpenVirtualSoundcard.".to_owned(),
        "Held back" => "An application is using OpenVirtualSoundcard, but the driver holds the \
                        audio back: inputs and returns are silent. See the warnings."
            .to_owned(),
        "Dropouts" => format!(
            "An application plays or records, with dropouts or other problems in the last 30 \
             seconds: see the warnings. {DESTINATION_METERS}"
        ),
        _ => format!(
            "An application is playing or recording through OpenVirtualSoundcard. \
             {DESTINATION_METERS}"
        ),
    }
}

/// Whether a receive channel is subscribed but gets no audio.
pub fn rx_fault(channel: &RxChannelStatus) -> bool {
    channel.source.is_some() && !channel.receiving
}

/// The receive channels at a glance.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RxSummary {
    pub channels: usize,
    /// Channels with a subscription.
    pub subscribed: usize,
    /// Subscribed channels that receive audio.
    pub receiving: usize,
    /// The indices of the subscribed channels without audio.
    pub faults: Vec<usize>,
}

pub fn rx_summary(device: &DeviceStatus) -> RxSummary {
    let channels = &device.rx_channels;
    RxSummary {
        channels: channels.len(),
        subscribed: channels.iter().filter(|c| c.source.is_some()).count(),
        receiving: channels.iter().filter(|c| c.source.is_some() && c.receiving).count(),
        faults: channels.iter().enumerate().filter(|(_, c)| rx_fault(c)).map(|(i, _)| i).collect(),
    }
}

/// The rows of the receive table to show: all, or with `only_faults` the
/// subscribed channels without audio.
pub fn rx_rows(device: &DeviceStatus, only_faults: bool) -> Vec<usize> {
    if only_faults { rx_summary(device).faults } else { (0..device.rx_channels.len()).collect() }
}

/// The receive light: subscribed channels receiving, as `63/64`. Grey
/// without subscriptions or a running engine, green when all receive, red
/// when none does, amber in between.
pub fn receive_light(device: Option<&DeviceStatus>) -> (Light, String) {
    let Some(device) = device else { return (Light::Grey, "Off".to_owned()) };
    let s = rx_summary(device);
    let light = match (s.subscribed, s.receiving) {
        (0, _) => return (Light::Grey, "None".to_owned()),
        (n, r) if r == n => Light::Green,
        (_, 0) => Light::Red,
        _ => Light::Amber,
    };
    (light, format!("{}/{}", s.receiving, s.subscribed))
}

/// What the receive light means now, with the returns counted apart.
pub fn receive_detail(device: Option<&DeviceStatus>) -> String {
    let Some(device) = device else {
        return "The network engine is not running: nothing is received.".to_owned();
    };
    let s = rx_summary(device);
    let inputs = match s.subscribed {
        0 => format!("None of the {} receive channels is subscribed.", s.channels),
        n => {
            let mut words =
                format!("{} of {n} subscribed receive channels get audio.", s.receiving);
            if let Some(&first) = s.faults.first() {
                let c = &device.rx_channels[first];
                words.push_str(&format!(
                    " No audio on {}{}.",
                    c.name,
                    if s.faults.len() > 1 {
                        format!(" and {} more", s.faults.len() - 1)
                    } else {
                        String::new()
                    }
                ));
            }
            words
        }
    };
    let returns = match receivers(Some(device)).len() {
        0 => "No device receives from this one.".to_owned(),
        1 => "1 device receives from this one.".to_owned(),
        n => format!("{n} devices receive from this one."),
    };
    format!("{inputs}\n{returns}")
}

/// A status light in the header.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Indicator {
    pub title: &'static str,
    pub light: Light,
    /// The state in a word or two, always shown.
    pub word: String,
    /// What it means, on hover and for VoiceOver.
    pub detail: String,
}

/// The header's lights: the clock, the driver, the client and the receive
/// side, each its own, so "the driver is ready", "an application plays"
/// and "4/4 inputs receive" never share one word.
pub fn indicators(status: Option<&Status>) -> [Indicator; 4] {
    let indicator =
        |title, (light, word): (Light, String), detail| Indicator { title, light, word, detail };
    let Some(status) = status else {
        let unknown = |title| indicator(title, (Light::Grey, "Unknown".to_owned()), String::new());
        return [unknown("Clock"), unknown("Driver"), unknown("Client"), unknown("Receive")];
    };
    let driver = &status.driver;
    let words = |(light, word): (Light, &str)| (light, word.to_owned());
    [
        indicator(
            "Clock",
            clock_light(&status.clock),
            format!("Source: {}", clock_source_label(&status.clock.source)),
        ),
        indicator("Driver", words(driver_light(driver)), driver_detail(driver)),
        indicator("Client", words(client_light(driver)), client_detail(driver)),
        indicator(
            "Receive",
            receive_light(status.device.as_ref()),
            receive_detail(status.device.as_ref()),
        ),
    ]
}

/// A failure to keep in view whatever the tab: what is wrong, what it
/// affects, and how many more such problems there are.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Alert {
    pub cause: String,
    pub scope: &'static str,
    pub more: usize,
}

/// The failure to keep in view, if audio is down now: a failed driver, a
/// stopped engine, or the daemon's urgent warnings, the worst first.
pub fn alert(status: &Status) -> Option<Alert> {
    let (urgent, _) = split_warnings(status);
    if status.driver.faulted {
        return Some(Alert {
            cause: "The Core Audio driver has failed.".to_owned(),
            scope: "Every input and return is silent until Core Audio restarts.",
            more: urgent.len().saturating_sub(1),
        });
    }
    if !status.engine_running {
        return Some(Alert {
            cause: match &status.engine_error {
                Some(e) => format!("The network engine is not running: {e}"),
                None => "The network engine is not running.".to_owned(),
            },
            scope: "Nothing is sent to or received from the network.",
            more: urgent.len(),
        });
    }
    let (first, rest) = urgent.split_first()?;
    Some(Alert {
        cause: first.clone(),
        scope: "Audio is down in at least one direction.",
        more: rest.len(),
    })
}

/// The status's warnings, as the urgent ones (audio is down now: shown in
/// red) and the others. A daemon before the split marks none urgent.
pub fn split_warnings(status: &Status) -> (&[String], &[String]) {
    status.warnings.split_at(status.urgent_warnings.min(status.warnings.len()))
}

/// Nanoseconds in microseconds: `-1.2 µs`.
pub fn micros_label(ns: i64) -> String {
    format!("{:.1} µs", ns as f64 / 1000.0)
}

/// A clock rate difference: `+1.250 ppm`.
pub fn ppm_label(ppm: f64) -> String {
    format!("{ppm:+.3} ppm")
}

/// A count with thousands separators: `1,234,567`.
pub fn count_label(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// A flow's channels, 1-based with 0 for an empty slot, as ranges: `1–4, 7`.
pub fn channels_label(channels: &[u16]) -> String {
    let mut used: Vec<u16> = channels.iter().copied().filter(|&c| c != 0).collect();
    used.sort_unstable();
    used.dedup();
    let mut parts = Vec::new();
    let mut i = 0;
    while i < used.len() {
        let mut j = i;
        while j + 1 < used.len() && used[j + 1] == used[j] + 1 {
            j += 1;
        }
        parts.push(if j == i { used[i].to_string() } else { format!("{}–{}", used[i], used[j]) });
        i = j + 1;
    }
    if parts.is_empty() { "none".to_owned() } else { parts.join(", ") }
}

/// How far a stage of a restart is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StageState {
    Waiting,
    Done,
}

/// A part of the way back from a restart that can be checked: the daemon
/// (or the network engine), the clock, the receive side.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Stage {
    pub name: &'static str,
    pub state: StageState,
    /// Where it is, in a word or two: `locking`, `2/4`.
    pub detail: String,
}

/// The stages a restart of `restart` goes through, and how far each is,
/// from what the app knows now: `status` if the daemon answers, and
/// `seen_down`, whether it went away since the change (a restarted daemon
/// does; until then its answers are the old daemon's). A new latency
/// restarts the receive side only, and the network engine keeps the clock.
pub fn restart_stages(restart: Restart, seen_down: bool, status: Option<&Status>) -> Vec<Stage> {
    let stage = |name, done: bool, detail: String| Stage {
        name,
        state: if done { StageState::Done } else { StageState::Waiting },
        detail,
    };
    let mut stages = Vec::new();
    match restart {
        Restart::None => return stages,
        Restart::Daemon => {
            let back = seen_down && status.is_some();
            let detail = if back { "back" } else { "restarting" };
            stages.push(stage("Service", back, detail.to_owned()));
        }
        Restart::Device => {
            let running = status.is_some_and(|s| s.engine_running && s.device.is_some());
            stages.push(stage(
                "Network engine",
                running,
                if running { "running" } else { "restarting" }.to_owned(),
            ));
        }
        Restart::Receive => {}
    }
    // The old daemon's status says nothing about the new one.
    let status = status.filter(|_| restart != Restart::Daemon || seen_down);
    if restart == Restart::Daemon {
        match status {
            Some(s) => stages.push(stage("Clock", s.clock.locked, clock_light(&s.clock).1)),
            None => stages.push(stage("Clock", false, "waiting".to_owned())),
        }
    }
    let reception = match status.and_then(|s| s.device.as_ref()) {
        Some(device) => {
            let s = rx_summary(device);
            match s.subscribed {
                0 => stage("Reception", true, "no subscriptions".to_owned()),
                n => stage("Reception", s.receiving == n, format!("{}/{n}", s.receiving)),
            }
        }
        None => stage("Reception", false, "waiting".to_owned()),
    };
    stages.push(reception);
    stages
}

/// How long a restart of `restart` should take at most, before the app
/// says it takes longer.
pub fn restart_expected(restart: Restart) -> Duration {
    Duration::from_secs(match restart {
        Restart::Daemon => 20,
        Restart::Device => 10,
        Restart::Receive | Restart::None => 5,
    })
}

/// The line over the stages of a restart, `elapsed` after the change.
pub fn restart_headline(restart: Restart, elapsed: Duration) -> String {
    let what = match restart {
        Restart::Daemon => "OpenVirtualSoundcard is restarting",
        Restart::Device => "The network engine is restarting",
        _ => "The inputs are restarting",
    };
    let seconds = elapsed.as_secs();
    if elapsed > restart_expected(restart) {
        format!("Taking longer than expected: {seconds} s")
    } else {
        let expected = match restart {
            Restart::Daemon => "usually 10–20 s",
            Restart::Device => "usually a second or two",
            _ => "usually about a second",
        };
        format!("{what}: {seconds} s ({expected})")
    }
}

/// Why the app cannot show or change anything.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Problem {
    /// The socket is missing, or nobody listens on it.
    NotRunning,
    /// The socket is closed to this user.
    NotAdmin,
    /// The daemon took too long to answer.
    NoAnswer,
    /// The daemon closed the connection.
    Lost,
    /// The daemon speaks another protocol version (`None`: an answer this app
    /// could not read).
    Version {
        daemon: Option<(String, u32)>,
    },
    /// The daemon answered with an error.
    Daemon(String),
    Other(String),
}

impl Problem {
    /// The problem behind a failed connection or request.
    pub fn from_io(e: &io::Error) -> Problem {
        match e.kind() {
            io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused => Problem::NotRunning,
            io::ErrorKind::PermissionDenied => Problem::NotAdmin,
            io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock => Problem::NoAnswer,
            io::ErrorKind::UnexpectedEof
            | io::ErrorKind::BrokenPipe
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::ConnectionAborted => Problem::Lost,
            io::ErrorKind::InvalidData => Problem::Version { daemon: None },
            _ => Problem::Other(e.to_string()),
        }
    }

    /// The problem with a daemon that sends `status`, if any.
    pub fn check(status: &Status) -> Option<Problem> {
        (status.protocol != PROTOCOL_VERSION)
            .then(|| Problem::Version { daemon: Some((status.version.clone(), status.protocol)) })
    }

    /// What went wrong, in a sentence.
    pub fn message(&self) -> String {
        match self {
            Problem::NotRunning => "The OpenVirtualSoundcard daemon is not running.".to_owned(),
            Problem::NotAdmin => "Only administrators can control OpenVirtualSoundcard.".to_owned(),
            Problem::NoAnswer => "The OpenVirtualSoundcard daemon does not answer.".to_owned(),
            Problem::Lost => {
                "The connection to the OpenVirtualSoundcard daemon was lost.".to_owned()
            }
            Problem::Version { daemon: Some((version, protocol)) } => format!(
                "This app and the OpenVirtualSoundcard daemon (version {version}) are different versions: \
                 the app speaks control protocol {PROTOCOL_VERSION}, the daemon {protocol}."
            ),
            Problem::Version { daemon: None } => {
                "This app cannot read the OpenVirtualSoundcard daemon's \
                answers: the app and the daemon are probably different versions."
                    .to_owned()
            }
            Problem::Daemon(message) => {
                format!("The OpenVirtualSoundcard daemon reports: {message}")
            }
            Problem::Other(message) => {
                format!("Cannot reach the OpenVirtualSoundcard daemon: {message}")
            }
        }
    }

    /// What to do about it, if there is advice.
    pub fn hint(&self) -> Option<&'static str> {
        match self {
            Problem::NotRunning => Some("To start it, run this in Terminal:"),
            Problem::NotAdmin => {
                Some("Log in with an administrator account to see and change its settings.")
            }
            Problem::Version { .. } => {
                Some("Install the app and the daemon from the same release.")
            }
            _ => None,
        }
    }

    /// The command that fixes it, if one does.
    pub fn command(&self) -> Option<&'static str> {
        matches!(self, Problem::NotRunning).then_some(START_COMMAND)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ovsc_control::{Response, decode_line};

    fn settings() -> Settings {
        Settings {
            name: "studio-mac".into(),
            interface: "en7".into(),
            sample_rate: 48_000,
            bits_per_sample: 24,
            rx_channels: 8,
            tx_channels: 8,
            latency_ms: 4.0,
            lock_remote_settings: false,
        }
    }

    fn interface(name: &str, description: &str, ipv4: &[&str]) -> InterfaceInfo {
        InterfaceInfo {
            name: name.into(),
            description: description.into(),
            ipv4: ipv4.iter().map(|&a| a.into()).collect(),
            default_route: false,
        }
    }

    #[test]
    fn an_unchanged_edit_changes_nothing() {
        let s = settings();
        assert!(change(&s, &s).is_empty());
        let spaced = Settings { name: "  studio-mac ".into(), ..settings() };
        assert!(change(&s, &spaced).is_empty());
        assert_eq!(expected_restart(&change(&s, &s)), Restart::None);
    }

    #[test]
    fn the_change_holds_only_the_edited_fields() {
        let s = settings();
        let edited = Settings { name: " stage-left ".into(), latency_ms: 2.0, ..settings() };
        assert_eq!(
            change(&s, &edited),
            SettingsChange {
                name: Some("stage-left".into()),
                latency_ms: Some(2.0),
                ..Default::default()
            }
        );
        let edited = Settings {
            interface: String::new(),
            sample_rate: 96_000,
            rx_channels: 2,
            tx_channels: 64,
            ..settings()
        };
        assert_eq!(
            change(&s, &edited),
            SettingsChange {
                interface: Some(String::new()),
                sample_rate: Some(96_000),
                rx_channels: Some(2),
                tx_channels: Some(64),
                ..Default::default()
            }
        );
    }

    #[test]
    fn the_review_lists_each_changed_field() {
        let s = settings();
        let edited = Settings {
            name: "studio-b".into(),
            interface: String::new(),
            sample_rate: 96_000,
            lock_remote_settings: true,
            ..settings()
        };
        assert_eq!(
            change_lines(&s, &change(&s, &edited)),
            [
                "Name: studio-mac → studio-b",
                "Network interface: en7 → Automatic",
                "Sample rate: 48 kHz → 96 kHz",
                "Remote edits: allowed → locked",
            ]
        );
        assert!(change_lines(&s, &change(&s, &s)).is_empty());
    }

    #[test]
    fn restarts_are_predicted_from_the_fields() {
        let only = |f: fn(&mut SettingsChange)| {
            let mut c = SettingsChange::default();
            f(&mut c);
            expected_restart(&c)
        };
        assert_eq!(only(|c| c.name = Some("x".into())), Restart::None);
        assert_eq!(only(|c| c.latency_ms = Some(1.0)), Restart::Receive);
        assert_eq!(only(|c| c.interface = Some("en0".into())), Restart::Daemon);
        assert_eq!(only(|c| c.sample_rate = Some(44_100)), Restart::Daemon);
        assert_eq!(only(|c| c.bits_per_sample = Some(16)), Restart::Daemon);
        assert_eq!(only(|c| c.rx_channels = Some(2)), Restart::Daemon);
        assert_eq!(only(|c| c.tx_channels = Some(2)), Restart::Daemon);
        let both = SettingsChange {
            name: Some("x".into()),
            latency_ms: Some(1.0),
            tx_channels: Some(4),
            ..Default::default()
        };
        assert_eq!(expected_restart(&both), Restart::Daemon);
        assert_eq!(only(|c| c.lock_remote_settings = Some(true)), Restart::None);
        assert_eq!(interruption(Restart::None, false), None);
        assert_eq!(
            interruption_headline(Restart::Daemon),
            Some("Inputs and returns stop for 10–20 s.")
        );
    }

    #[test]
    fn interruptions_name_the_returns_to_the_console() {
        // Either restart closes the flows other devices receive from this
        // one, not only its inputs.
        for restart in [Restart::Device, Restart::Daemon] {
            let headline = interruption_headline(restart).unwrap();
            assert!(headline.starts_with("Inputs and returns stop"), "{headline}");
            let words = interruption(restart, false).unwrap();
            assert!(words.contains("feeds other devices receive from it"), "{words}");
            assert!(words.contains("subscribe again on their own"), "{words}");
            // Renamed, they do not: the words must not say so.
            let words = interruption(restart, true).unwrap();
            assert!(!words.contains("on their own"), "{words}");
        }
        // A new latency restarts the inputs only, and says so.
        assert_eq!(
            interruption_headline(Restart::Receive),
            Some("Inputs stop for about a second. Returns carry on.")
        );
        let words = interruption(Restart::Receive, false).unwrap();
        assert!(words.contains("returns to the console, carry on"), "{words}");
    }

    fn device_with_flows(receivers: &[Option<&str>]) -> DeviceStatus {
        DeviceStatus {
            name: "studio-mac".into(),
            interface: "en7".into(),
            ip: "192.168.0.8".into(),
            sample_rate: 48_000,
            bits_per_sample: 24,
            latency_ms: 4.0,
            tx_latency_ms: Some(1.0),
            rx_channels: Vec::new(),
            tx_channels: vec!["01".into(), "02".into()],
            tx_flows: receivers
                .iter()
                .map(|r| ovsc_control::TxFlowStatus {
                    receiver: r.map(str::to_owned),
                    destination: "192.168.0.20:14400".into(),
                    channels: vec![1, 2],
                })
                .collect(),
            packets: Default::default(),
            remote_settings_locked: false,
        }
    }

    #[test]
    fn a_rename_asks_first_and_names_the_receivers() {
        let s = settings();
        let renamed = change(&s, &Settings { name: "vox-fx".into(), ..settings() });
        // The daemon applies it at once, but other devices lose their
        // subscriptions: the app asks first.
        assert_eq!(expected_restart(&renamed), Restart::None);
        let device = device_with_flows(&[Some("desk"), None, Some("desk")]);
        let receivers = receivers(Some(&device));
        assert_eq!(receivers, ["192.168.0.20", "desk"]);
        let c = confirmation(&renamed, "studio-mac", &receivers).unwrap();
        assert_eq!((c.title, c.button), ("Rename the device?", "Rename"));
        // The receivers are listed apart, not run into the words.
        assert_eq!(c.receivers, ["192.168.0.20", "desk"]);
        assert_eq!(c.receivers_heading().as_deref(), Some("2 receivers affected"));
        let text = c.details.join(" ");
        assert!(!text.contains("desk"), "{text}");
        assert!(text.contains("\"studio-mac\""), "{text}");
        assert!(text.contains("subscribed again to \"vox-fx\""), "{text}");
        // Nobody receiving now: subscriptions may still exist.
        let c = confirmation(&renamed, "studio-mac", &[]).unwrap();
        assert_eq!(c.receivers_heading(), None);
        assert!(c.details.last().unwrap().contains("may still exist"));
        assert_eq!(applied_message(&renamed, Restart::None), "Saved. The new name applies now.");
    }

    /// The previous receivers, as many as a device can have.
    fn names(n: usize) -> Vec<String> {
        (1..=n).map(|i| format!("receiver-{i:02}")).collect()
    }

    #[test]
    fn the_dialog_counts_one_or_32_receivers() {
        let s = settings();
        let rate = change(&s, &Settings { sample_rate: 96_000, ..settings() });
        let one = confirmation(&rate, "studio-mac", &names(1)).unwrap();
        assert_eq!(one.receivers_heading().as_deref(), Some("1 receiver affected"));
        assert_eq!(one.headline, "Inputs and returns stop for 10–20 s.");
        // As many receivers as the device takes flows: a count and a list,
        // with none of the names in the fixed words.
        let all = confirmation(&rate, "studio-mac", &names(32)).unwrap();
        assert_eq!(all.receivers.len(), 32);
        assert_eq!(all.receivers_heading().as_deref(), Some("32 receivers affected"));
        assert!(
            !all.headline.contains("receiver-") && !all.details.join(" ").contains("receiver-")
        );
        assert_eq!((all.title, all.button), ("Restart OpenVirtualSoundcard?", "Restart"));
        // A new latency leaves the returns alone: no list.
        let latency = change(&s, &Settings { latency_ms: 2.0, ..settings() });
        assert!(confirmation(&latency, "studio-mac", &names(32)).unwrap().receivers.is_empty());
    }

    #[test]
    fn a_rename_with_a_restart_says_who_to_reconnect() {
        let s = settings();
        let before = vec!["console-foh".to_owned()];
        // Name and sample rate: the daemon restarts, and the receivers do
        // not come back on their own.
        let both =
            change(&s, &Settings { name: "studio-b".into(), sample_rate: 96_000, ..settings() });
        let c = confirmation(&both, "studio-mac", &before).unwrap();
        assert_eq!(c.headline, "Inputs and returns stop for 10–20 s.");
        assert_eq!(c.receivers, before);
        assert!(!c.details.join(" ").contains("on their own"), "{:?}", c.details);
        let message = applied_message(&both, Restart::Daemon);
        assert!(
            message.contains("10–20 seconds") && !message.contains("on their own"),
            "{message}"
        );
        let task = Resubscribe::after(&both, "studio-mac", &before).unwrap();
        assert_eq!(
            task.text(),
            "studio-mac → studio-b. Reconnect console-foh in Dante Controller."
        );

        // Name and latency: the inputs restart, the returns stop for the
        // new name.
        let both = change(&s, &Settings { name: "studio-b".into(), latency_ms: 2.0, ..settings() });
        let c = confirmation(&both, "studio-mac", &before).unwrap();
        assert_eq!(c.title, "Restart the inputs?");
        assert_eq!(c.receivers, before);
        let message = applied_message(&both, Restart::Receive);
        assert!(!message.contains("on their own"), "{message}");
        assert_eq!(Resubscribe::after(&both, "studio-mac", &before).unwrap().receivers, before);

        // No rename, no task; a restart alone brings the receivers back.
        let rate = change(&s, &Settings { sample_rate: 96_000, ..settings() });
        assert_eq!(Resubscribe::after(&rate, "studio-mac", &before), None);
        assert!(applied_message(&rate, Restart::Daemon).contains("on their own"));
        // Many receivers: the line stays short.
        let task = Resubscribe { old: "a".into(), new: "b".into(), receivers: names(32) };
        assert_eq!(
            task.text(),
            "a → b. Reconnect receiver-01, receiver-02 and 30 more in Dante Controller."
        );
        let task = Resubscribe { old: "a".into(), new: "b".into(), receivers: vec![] };
        assert!(task.text().contains("every device subscribed"));
    }

    #[test]
    fn restarts_ask_first_too() {
        let s = settings();
        let latency = change(&s, &Settings { latency_ms: 2.0, ..settings() });
        let c = confirmation(&latency, "studio-mac", &[]).unwrap();
        assert_eq!((c.title, c.button), ("Restart the inputs?", "Restart"));
        assert_eq!(c.details, [interruption(Restart::Receive, false).unwrap()]);
        let both = change(&s, &Settings { name: "x".into(), sample_rate: 96_000, ..settings() });
        let c = confirmation(&both, "studio-mac", &[]).unwrap();
        assert_eq!(c.title, "Restart OpenVirtualSoundcard?");
        assert!(c.headline.contains("10–20 s") && c.details.join(" ").contains("\"x\""));
        // The lock interrupts nothing.
        let lock = change(&s, &Settings { lock_remote_settings: true, ..settings() });
        assert_eq!(lock, SettingsChange { lock_remote_settings: Some(true), ..Default::default() });
        assert_eq!(confirmation(&lock, "studio-mac", &[]), None);
    }

    #[test]
    fn applied_messages() {
        let none = SettingsChange::default();
        assert_eq!(applied_message(&none, Restart::None), "Saved.");
        assert!(applied_message(&none, Restart::Receive).contains("carried on"));
        assert!(applied_message(&none, Restart::Device).contains("a second or two"));
        assert!(applied_message(&none, Restart::Daemon).contains("10–20 seconds"));
        assert!(applied_message(&none, Restart::Daemon).contains("on their own"));
        let lock = |on| SettingsChange { lock_remote_settings: Some(on), ..Default::default() };
        assert!(applied_message(&lock(true), Restart::None).contains("can no longer"));
        assert!(applied_message(&lock(false), Restart::None).contains("again"));
        assert_eq!(lock_label(true), "Remote edits locked");
    }

    #[test]
    fn rebase_keeps_edits_and_takes_the_rest() {
        let old = settings();
        let edited = Settings { latency_ms: 1.0, ..settings() };
        let new = Settings {
            name: "renamed".into(),
            latency_ms: 10.0,
            lock_remote_settings: true,
            ..settings()
        };
        let rebased = rebase(&old, &edited, &new);
        assert_eq!(rebased.name, "renamed");
        assert_eq!(rebased.latency_ms, 1.0);
        assert!(rebased.lock_remote_settings);
        // Nothing edited: the new settings as they are.
        assert_eq!(rebase(&old, &old, &new), new);
    }

    #[test]
    fn device_names_follow_the_daemons_rule() {
        assert_eq!(name_problem("studio-mac-2"), None);
        assert_eq!(name_problem(" studio "), None);
        assert_eq!(name_problem(&"a".repeat(31)), None);
        assert!(name_problem("").is_some());
        // Only a changed name is checked: an empty one from the daemon
        // must not block the other settings.
        assert_eq!(edited_name_problem("", ""), None);
        assert_eq!(edited_name_problem("vox-mac", "vox-mac"), None);
        assert!(edited_name_problem("vox-mac", "").is_some());
        assert!(edited_name_problem("", "bad name!").is_some());
        assert!(name_problem("   ").is_some());
        assert!(name_problem(&"a".repeat(32)).is_some());
        assert!(name_problem("studio mac").is_some());
        assert!(name_problem("studio_mac").is_some());
        assert!(name_problem("stüdio").is_some());
        assert!(name_problem("-studio").is_some());
        assert!(name_problem("studio-").is_some());
    }

    #[test]
    fn rate_and_latency_labels() {
        let rates: Vec<String> = SAMPLE_RATES.iter().map(|&r| rate_label(r)).collect();
        assert_eq!(rates, ["44.1 kHz", "48 kHz", "88.2 kHz", "96 kHz", "176.4 kHz", "192 kHz"]);
        assert_eq!(rate_label(22_050), "22.05 kHz");
        assert_eq!(latency_label(1.0), "1 ms");
        assert_eq!(latency_label(0.25), "0.25 ms");
        assert_eq!(latency_label(0.5), "0.5 ms");
        assert_eq!(latency_label(40.0), "40 ms");
    }

    #[test]
    fn current_values_stay_in_the_menus() {
        assert_eq!(latency_choices(4.0), LATENCY_CHOICES_MS);
        let choices = latency_choices(3.0);
        assert_eq!(choices.len(), LATENCY_CHOICES_MS.len() + 1);
        assert!(choices.windows(2).all(|w| w[0] < w[1]));
        assert!(choices.contains(&3.0));
        assert_eq!(rate_choices(48_000), SAMPLE_RATES);
        assert_eq!(rate_choices(32_000)[0], 32_000);
    }

    #[test]
    fn interface_labels() {
        let en7 = interface("en7", "USB 10/100/1000 LAN", &["192.168.0.8"]);
        assert_eq!(interface_label(&en7), "USB 10/100/1000 LAN — en7 (192.168.0.8)");
        assert_eq!(interface_label(&interface("en0", "", &[])), "en0 (no address)");
        assert_eq!(interface_label(&interface("en0", "en0", &["10.0.0.2"])), "en0 (10.0.0.2)");
        assert_eq!(
            interface_label(&interface("en1", "Wi-Fi", &["10.0.0.3", "169.254.1.2"])),
            "Wi-Fi — en1 (10.0.0.3, 169.254.1.2)"
        );
    }

    #[test]
    fn automatic_names_its_adapter() {
        let mut wifi = interface("en0", "Wi-Fi", &["10.0.0.3"]);
        wifi.default_route = true;
        let list = [
            wifi,
            interface("en7", "USB 10/100/1000 LAN", &["192.168.0.8"]),
            interface("en5", "Thunderbolt Ethernet", &[]),
        ];
        // Not running: the interface of the default route.
        assert_eq!(automatic_label(&list, None, true), "Automatic · Wi-Fi · en0 · 10.0.0.3");
        // Running on the automatic setting: the interface it runs on.
        let device = device_with_flows(&[]);
        assert_eq!(
            automatic_label(&list, Some(&device), true),
            "Automatic · USB 10/100/1000 LAN · en7 · 192.168.0.8"
        );
        // Running on a chosen interface: Automatic is still the default
        // route's.
        assert_eq!(
            automatic_label(&list, Some(&device), false),
            "Automatic · Wi-Fi · en0 · 10.0.0.3"
        );
        // Nothing known.
        assert_eq!(automatic_label(&list[1..], None, true), AUTOMATIC_INTERFACE);
        // An adapter without an address is listed, marked, and warned of.
        let choices = interface_choices(&list, &[""], automatic_label(&list, None, true));
        assert_eq!(choices[3].1, "Thunderbolt Ethernet — en5 (no address)");
        assert!(interface_problem(&list, "en5").is_some());
        assert_eq!(interface_problem(&list, "en7"), None);
        assert_eq!(interface_problem(&list, ""), None);
    }

    #[test]
    fn the_interface_menu_keeps_the_configured_value() {
        let list = [
            interface("en0", "Ethernet", &["10.0.0.2"]),
            interface("en7", "USB 10/100/1000 LAN", &["192.168.0.8"]),
        ];
        let values = |keep: &[&str]| -> Vec<String> {
            interface_choices(&list, keep, AUTOMATIC_INTERFACE.into())
                .into_iter()
                .map(|(v, _)| v)
                .collect()
        };
        assert_eq!(values(&["en7", ""]), ["", "en0", "en7"]);
        assert_eq!(values(&["en9", "en9"]), ["", "en0", "en7", "en9"]);
        let choices = interface_choices(&list, &["en9", "192.168.0.8"], AUTOMATIC_INTERFACE.into());
        assert_eq!(choices[0].1, AUTOMATIC_INTERFACE);
        assert_eq!(choices[1].1, "Ethernet — en0 (10.0.0.2)");
        assert_eq!(choices[3].1, "en9 (not available)");
        assert_eq!(choices[4].1, "192.168.0.8 (on en7)");
        assert_eq!(interface_choices(&[], &[""], AUTOMATIC_INTERFACE.into()).len(), 1);
    }

    #[test]
    fn lights() {
        let clock = |state: &str, locked: bool| ClockInfo {
            source: "ptp".into(),
            state: state.into(),
            locked,
            leader: None,
            offset_ns: 0,
            path_delay_ns: 0,
            freq_offset_ppm: 0.0,
        };
        assert_eq!(clock_light(&clock("Locked", true)), (Light::Green, "Locked".into()));
        assert_eq!(clock_light(&clock("Locking", false)).0, Light::Amber);
        assert_eq!(clock_light(&clock("Holdover", true)).0, Light::Amber);
        assert_eq!(clock_light(&clock("Unlocked", false)).0, Light::Red);
        assert_eq!(clock_light(&clock("FreeRunning", true)), (Light::Grey, "Free running".into()));
        assert_eq!(clock_light(&clock("Strange", false)), (Light::Grey, "Strange".into()));

        let driver = |connected, audio_flowing| DriverInfo {
            connected,
            io_running: false,
            audio_flowing,
            faulted: false,
            audio_trouble: false,
            detail: String::new(),
        };
        assert_eq!(driver_light(&driver(true, true)), (Light::Green, "Ready"));
        assert_eq!(driver_light(&driver(false, false)).0, Light::Red);

        // A failed driver is red, with the way back.
        let failed = DriverInfo { faulted: true, ..driver(true, false) };
        assert_eq!(driver_light(&failed), (Light::Red, "Failed"));
        assert_eq!(client_light(&failed), (Light::Red, "Silent"));
        assert!(driver_detail(&failed).contains(RESTART_CORE_AUDIO));
        // Audio that flows with recent problems is amber.
        let troubled = DriverInfo { audio_trouble: true, io_running: true, ..driver(true, true) };
        assert_eq!(client_light(&troubled), (Light::Amber, "Dropouts"));
        assert!(client_detail(&troubled).contains("dropouts"));
        // Held back while an application plays: audio is down, red.
        let held = DriverInfo { io_running: true, ..driver(true, false) };
        assert_eq!(client_light(&held), (Light::Red, "Held back"));
        assert!(client_detail(&held).contains("holds the audio back"));
    }

    fn rx(name: &str, source: Option<&str>, receiving: bool) -> RxChannelStatus {
        RxChannelStatus {
            name: name.into(),
            source: source.map(str::to_owned),
            state: if receiving { "receiving".into() } else { String::new() },
            receiving,
        }
    }

    fn status_with(driver: DriverInfo, device: Option<DeviceStatus>) -> Status {
        Status {
            protocol: PROTOCOL_VERSION,
            version: "0.1.0".into(),
            engine_running: device.is_some(),
            engine_error: None,
            device,
            clock: ClockInfo {
                source: "ptp".into(),
                state: "Locked".into(),
                locked: true,
                leader: None,
                offset_ns: 0,
                path_delay_ns: 0,
                freq_offset_ppm: 0.0,
            },
            driver,
            warnings: vec![],
            urgent_warnings: 0,
            earlier: vec![],
        }
    }

    fn ready(io_running: bool) -> DriverInfo {
        DriverInfo {
            connected: true,
            io_running,
            audio_flowing: true,
            faulted: false,
            audio_trouble: false,
            detail: String::new(),
        }
    }

    #[test]
    fn no_client_no_routes_and_active_routes_read_apart() {
        // The words shown, without hovering: driver, client, receive.
        let words = |status: &Status| -> Vec<String> {
            indicators(Some(status))[1..].iter().map(|i| i.word.clone()).collect()
        };
        let mut device = device_with_flows(&[]);
        // No client: the driver is ready, nothing plays, and that is not
        // green.
        let none = status_with(ready(false), Some(device.clone()));
        assert_eq!(words(&none), ["Ready", "None", "None"]);
        let client = &indicators(Some(&none))[2];
        assert_eq!(client.light, Light::Grey);
        assert!(client.detail.starts_with("No application"), "{}", client.detail);
        // A client, but no route subscribed.
        let no_routes = status_with(ready(true), Some(device.clone()));
        assert_eq!(words(&no_routes), ["Ready", "Active", "None"]);
        assert_eq!(indicators(Some(&no_routes))[3].light, Light::Grey);
        assert!(indicators(Some(&no_routes))[2].detail.contains("receiving devices' meters"));
        // A client and routes receiving: the routes are counted apart.
        device.rx_channels = vec![
            rx("01", Some("01@desk"), true),
            rx("02", Some("02@desk"), true),
            rx("03", None, false),
        ];
        let active = status_with(ready(true), Some(device));
        assert_eq!(words(&active), ["Ready", "Active", "2/2"]);
        assert_eq!(indicators(Some(&active))[3].light, Light::Green);
        // Three different readings.
        assert!(words(&none) != words(&no_routes) && words(&no_routes) != words(&active));
        // Not connected: unknown, grey.
        assert!(indicators(None).iter().all(|i| i.light == Light::Grey && i.word == "Unknown"));
    }

    #[test]
    fn one_failed_channel_of_128_is_found_at_once() {
        // 128 receive channels, the first 64 subscribed, the last of them
        // without audio.
        let mut device = device_with_flows(&[Some("console-foh")]);
        device.rx_channels = (0..128)
            .map(|i| {
                let name = format!("{:03}", i + 1);
                let source = (i < 64).then(|| format!("{name}@stagebox"));
                rx(&name, source.as_deref(), i < 63)
            })
            .collect();
        let s = rx_summary(&device);
        assert_eq!((s.channels, s.subscribed, s.receiving), (128, 64, 63));
        assert_eq!(receive_light(Some(&device)), (Light::Amber, "63/64".to_owned()));
        // The filter leaves that one row.
        assert_eq!(rx_rows(&device, true), [63]);
        assert_eq!(device.rx_channels[63].name, "064");
        assert_eq!(rx_rows(&device, false).len(), 128);
        let detail = receive_detail(Some(&device));
        assert!(detail.contains("63 of 64") && detail.contains("No audio on 064"), "{detail}");
        assert!(detail.contains("1 device receives from this one"), "{detail}");
    }

    #[test]
    fn a_daemon_restart_goes_through_service_clock_and_reception() {
        let states = |stages: &[Stage]| -> Vec<(&str, StageState, String)> {
            stages.iter().map(|s| (s.name, s.state, s.detail.clone())).collect()
        };
        use StageState::{Done, Waiting};
        let mut device = device_with_flows(&[]);
        device.rx_channels =
            vec![rx("01", Some("01@desk"), false), rx("02", Some("02@desk"), false)];
        let mut status = status_with(ready(true), Some(device));
        // The old daemon still answers: nothing counts yet.
        assert_eq!(
            states(&restart_stages(Restart::Daemon, false, Some(&status))),
            [
                ("Service", Waiting, "restarting".to_owned()),
                ("Clock", Waiting, "waiting".to_owned()),
                ("Reception", Waiting, "waiting".to_owned()),
            ]
        );
        // Gone, then back with the clock locking.
        assert_eq!(restart_stages(Restart::Daemon, true, None)[0].state, Waiting);
        status.clock.locked = false;
        status.clock.state = "Locking".into();
        assert_eq!(
            states(&restart_stages(Restart::Daemon, true, Some(&status))),
            [
                ("Service", Done, "back".to_owned()),
                ("Clock", Waiting, "Locking".to_owned()),
                ("Reception", Waiting, "0/2".to_owned()),
            ]
        );
        // Locked and receiving: done.
        status.clock.locked = true;
        status.clock.state = "Locked".into();
        for c in &mut status.device.as_mut().unwrap().rx_channels {
            c.receiving = true;
        }
        let stages = restart_stages(Restart::Daemon, true, Some(&status));
        assert!(stages.iter().all(|s| s.state == Done), "{stages:?}");
        // A new latency: the receive side only.
        let stages = restart_stages(Restart::Receive, false, Some(&status));
        assert_eq!(states(&stages), [("Reception", Done, "2/2".to_owned())]);
        assert!(restart_stages(Restart::None, false, Some(&status)).is_empty());
    }

    #[test]
    fn a_slow_restart_says_so() {
        let at = |s| restart_headline(Restart::Daemon, Duration::from_secs(s));
        assert_eq!(at(12), "OpenVirtualSoundcard is restarting: 12 s (usually 10–20 s)");
        assert_eq!(at(20), "OpenVirtualSoundcard is restarting: 20 s (usually 10–20 s)");
        assert_eq!(at(21), "Taking longer than expected: 21 s");
        assert!(restart_headline(Restart::Receive, Duration::from_secs(6)).starts_with("Taking"));
    }

    #[test]
    fn a_failure_is_kept_in_view() {
        let mut status = status_with(ready(true), Some(device_with_flows(&[])));
        assert_eq!(alert(&status), None);
        // The daemon's urgent warnings: the first, and how many more.
        status.warnings = vec!["Transmit stopped".into(), "Clock lost".into(), "Late".into()];
        status.urgent_warnings = 2;
        let a = alert(&status).unwrap();
        assert_eq!((a.cause.as_str(), a.more), ("Transmit stopped", 1));
        // A failed driver comes first, whatever the warnings.
        status.driver.faulted = true;
        let a = alert(&status).unwrap();
        assert_eq!(a.cause, "The Core Audio driver has failed.");
        assert!(a.scope.contains("Every input and return"));
        // A stopped engine says why.
        let mut stopped = status_with(ready(false), None);
        stopped.engine_error = Some("no interface en7".into());
        let a = alert(&stopped).unwrap();
        assert!(a.cause.ends_with("no interface en7"), "{}", a.cause);
    }

    #[test]
    fn the_colours_are_readable_in_both_themes() {
        for dark in [false, true] {
            let background = BACKGROUND[usize::from(dark)];
            for light in [Light::Green, Light::Amber, Light::Red, Light::Grey] {
                let ratio = contrast(rgb(light, dark), background);
                assert!(
                    ratio >= 4.5,
                    "{light:?} in the {} theme: {ratio:.2}:1",
                    ["light", "dark"][usize::from(dark)]
                );
            }
        }
        // The critique's measurements of the old colours, for the record.
        let old = |rgb: [u8; 3]| contrast(rgb, BACKGROUND[0]);
        assert!((old([255, 159, 10]) - 1.94).abs() < 0.02);
        assert!((old([52, 199, 89]) - 2.09).abs() < 0.02);
        assert!((old([255, 69, 58]) - 3.21).abs() < 0.02);
    }

    #[test]
    fn urgent_warnings_come_apart() {
        let line = r#"{"result":"status","protocol":1,"version":"0.1.0","engine_running":true,
            "engine_error":null,"device":null,
            "clock":{"source":"ptp","state":"Locked","locked":true,"leader":null,
                "offset_ns":0,"path_delay_ns":0,"freq_offset_ppm":0.0},
            "driver":{"connected":true,"io_running":true,"audio_flowing":false,"faulted":true,
                "audio_trouble":false,"detail":""},
            "warnings":["down","late"],"urgent_warnings":1,"earlier":["old"]}"#
            .replace('\n', " ");
        let Response::Status(mut status) = decode_line(&line).unwrap() else {
            panic!("not a status");
        };
        assert_eq!(split_warnings(&status), (&["down".to_owned()][..], &["late".to_owned()][..]));
        assert_eq!(client_light(&status.driver).0, Light::Red);
        assert_eq!(status.earlier, ["old"]);
        // A count beyond the list (a confused daemon) takes the list.
        status.urgent_warnings = 5;
        assert_eq!(split_warnings(&status).0.len(), 2);
        // A daemon before the split: all amber.
        status.urgent_warnings = 0;
        assert!(split_warnings(&status).0.is_empty());
    }

    #[test]
    fn number_labels() {
        assert_eq!(micros_label(1_234), "1.2 µs");
        assert_eq!(micros_label(-56_789), "-56.8 µs");
        assert_eq!(ppm_label(1.25), "+1.250 ppm");
        assert_eq!(ppm_label(-0.5), "-0.500 ppm");
        assert_eq!(count_label(0), "0");
        assert_eq!(count_label(999), "999");
        assert_eq!(count_label(1_000), "1,000");
        assert_eq!(count_label(1_234_567), "1,234,567");
        assert_eq!(channels_label(&[1, 2, 3, 4]), "1–4");
        assert_eq!(channels_label(&[1, 0, 3, 4, 7]), "1, 3–4, 7");
        assert_eq!(channels_label(&[0, 0]), "none");
        assert_eq!(channels_label(&[]), "none");
    }

    #[test]
    fn connection_errors_in_words() {
        let problem = |kind| Problem::from_io(&io::Error::from(kind));
        assert_eq!(problem(io::ErrorKind::NotFound), Problem::NotRunning);
        assert_eq!(problem(io::ErrorKind::ConnectionRefused), Problem::NotRunning);
        assert_eq!(problem(io::ErrorKind::PermissionDenied), Problem::NotAdmin);
        assert_eq!(problem(io::ErrorKind::WouldBlock), Problem::NoAnswer);
        assert_eq!(problem(io::ErrorKind::UnexpectedEof), Problem::Lost);
        assert_eq!(problem(io::ErrorKind::InvalidData), Problem::Version { daemon: None });
        assert_eq!(
            Problem::NotRunning.message(),
            "The OpenVirtualSoundcard daemon is not running."
        );
        assert_eq!(Problem::NotRunning.command(), Some(START_COMMAND));
        assert_eq!(
            Problem::NotAdmin.message(),
            "Only administrators can control OpenVirtualSoundcard."
        );
        assert_eq!(Problem::NotAdmin.command(), None);
        assert!(matches!(problem(io::ErrorKind::OutOfMemory), Problem::Other(_)));
    }

    #[test]
    fn another_protocol_is_a_problem() {
        let line = r#"{"result":"status","protocol":1,"version":"0.1.0","engine_running":false,
            "engine_error":"no interface","device":null,
            "clock":{"source":"ptp","state":"Unlocked","locked":false,"leader":null,
                "offset_ns":0,"path_delay_ns":0,"freq_offset_ppm":0.0},
            "driver":{"connected":false,"io_running":false,"audio_flowing":false,"detail":""},
            "warnings":[]}"#
            .replace('\n', " ");
        let Response::Status(mut status) = decode_line(&line).unwrap() else {
            panic!("not a status");
        };
        assert_eq!(Problem::check(&status), None);
        status.protocol = PROTOCOL_VERSION + 1;
        status.version = "9.0.0".into();
        let problem = Problem::check(&status).unwrap();
        assert!(problem.message().contains("different versions"));
        assert!(problem.message().contains("9.0.0"));
    }
}
