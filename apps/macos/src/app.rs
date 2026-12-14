//! The window: a header with the device's name, its lock and its status
//! lights, and whatever needs attention now; then a Status tab and a
//! Settings tab.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use eframe::egui::{self, Align, Color32, Layout, RichText, Ui, vec2};
use ovsc_control::{
    DeviceStatus, InterfaceInfo, MAX_CHANNELS, Restart, Settings, SettingsChange, Status,
};

use crate::logic::{self, Indicator, Light, Problem};
use crate::worker::{Command, Event, Worker};

/// How long after a change that restarts the daemon its absence reads as
/// the restart rather than as a problem.
const RESTART_GRACE: Duration = Duration::from_secs(40);

/// The least width of each status light in the header.
const INDICATOR_WIDTH: f32 = 112.0;

/// Text sizes: labels (a light's title, a row's name) and values (a
/// light's word), and the device's name.
const LABEL_SIZE: f32 = 13.0;
const VALUE_SIZE: f32 = 15.0;
const NAME_SIZE: f32 = 18.0;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Tab {
    Status,
    Settings,
}

/// A place in the Status tab to bring into view.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Section {
    Diagnostics,
}

/// The connection, as far as the UI knows.
enum Connection {
    /// Nothing heard yet.
    Connecting,
    Up(Box<Status>),
    Down(Problem),
}

/// The daemon's settings and the user's edit of them.
struct Form {
    current: Settings,
    edited: Settings,
}

/// A change waiting for the user to accept what it interrupts.
struct Pending {
    change: SettingsChange,
    confirmation: logic::Confirmation,
    /// Whether the dialog has been drawn yet: Cancel takes the focus then.
    shown: bool,
}

/// What a sent change was sent against, for the words once it is applied.
#[derive(Default)]
struct Sent {
    change: SettingsChange,
    /// The device's name before the change.
    name: String,
    /// Who received from the device before the change.
    receivers: Vec<String>,
}

pub struct App {
    worker: Worker,
    tab: Tab,
    connection: Connection,
    interfaces: Vec<InterfaceInfo>,
    /// Once the settings were read.
    form: Option<Form>,
    /// A change waiting for the user to accept what it interrupts.
    confirm: Option<Pending>,
    /// A change was sent and is not answered yet.
    applying: bool,
    /// The change sent last.
    sent: Sent,
    /// What became of the last change.
    outcome: Option<Result<String, String>>,
    /// The receivers to subscribe again after a rename, until the user is
    /// done with them.
    resubscribe: Option<logic::Resubscribe>,
    /// The next settings follow an applied change: they replace the edit.
    take_next: bool,
    /// Until when the daemon is expected to be restarting.
    restart_until: Option<Instant>,
    /// Where the Status tab should scroll to next.
    scroll_to: Option<Section>,
}

impl App {
    pub fn new(cc: &eframe::CreationContext<'_>, socket: PathBuf) -> App {
        style(&cc.egui_ctx);
        let ctx = cc.egui_ctx.clone();
        App {
            worker: Worker::start(socket, move || ctx.request_repaint()),
            tab: Tab::Status,
            connection: Connection::Connecting,
            interfaces: Vec::new(),
            form: None,
            confirm: None,
            applying: false,
            sent: Sent::default(),
            outcome: None,
            resubscribe: None,
            take_next: false,
            restart_until: None,
            scroll_to: None,
        }
    }

    fn handle(&mut self, event: Event) {
        match event {
            Event::Problem(problem) => self.connection = Connection::Down(problem),
            Event::Status(status) => {
                if matches!(self.connection, Connection::Down(_)) {
                    // Back from the restart, if one was expected.
                    self.restart_until = None;
                }
                self.connection = Connection::Up(status);
            }
            Event::Settings(new) => {
                // The edit survives a reload, a failure and a reconnection:
                // only an applied change replaces it.
                let edited = match &self.form {
                    Some(form) if !self.take_next => {
                        logic::rebase(&form.current, &form.edited, &new)
                    }
                    _ => new.clone(),
                };
                self.form = Some(Form { current: new, edited });
                self.take_next = false;
            }
            Event::Interfaces(interfaces) => self.interfaces = interfaces,
            Event::Applied(Ok(restart)) => {
                self.applying = false;
                self.outcome = Some(Ok(logic::applied_message(&self.sent.change, restart)));
                if let Some(task) = logic::Resubscribe::after(
                    &self.sent.change,
                    &self.sent.name,
                    &self.sent.receivers,
                ) {
                    self.resubscribe = Some(task);
                }
                // Saved: the edit is the daemon's now, until it says more.
                if let Some(form) = &mut self.form {
                    form.edited.name = form.edited.name.trim().to_owned();
                    form.current = form.edited.clone();
                }
                self.take_next = true;
                if restart == Restart::Daemon {
                    self.restart_until = Some(Instant::now() + RESTART_GRACE);
                }
            }
            Event::Applied(Err(message)) => {
                self.applying = false;
                self.outcome = Some(Err(message));
            }
        }
    }

    /// Whether the daemon is away because a change restarts it.
    fn restarting(&self, ctx: &egui::Context) -> bool {
        let Some(until) = self.restart_until else { return false };
        let left = until.saturating_duration_since(Instant::now());
        if left.is_zero() || !matches!(self.connection, Connection::Down(_)) {
            return false;
        }
        // Show the problem, if there still is one, when the time is up.
        ctx.request_repaint_after(left);
        true
    }

    fn status(&self) -> Option<&Status> {
        match &self.connection {
            Connection::Up(status) => Some(status),
            _ => None,
        }
    }

    fn device(&self) -> Option<&DeviceStatus> {
        self.status().and_then(|s| s.device.as_ref())
    }

    /// Sends `change`, noting what it was sent against.
    fn send(&mut self, change: SettingsChange) {
        self.applying = true;
        self.outcome = None;
        self.sent = Sent {
            name: self.form.as_ref().map(|f| f.current.name.clone()).unwrap_or_default(),
            receivers: logic::receivers(self.device()),
            change: change.clone(),
        };
        self.worker.send(Command::Apply(change));
    }

    fn header(&mut self, ui: &mut Ui) {
        ui.add_space(10.0);
        // The name has a line of its own, with the lock: neither is cut
        // short to make room for the lights.
        let locked = self.device().is_some_and(|d| d.remote_settings_locked);
        let name = self.device_name();
        ui.horizontal(|ui| {
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if locked {
                    badge(ui, &format!("🔒 {}", logic::lock_label(true)));
                }
                ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                    let name = RichText::new(name).size(NAME_SIZE).strong();
                    ui.add(egui::Label::new(name).truncate());
                });
            });
        });
        ui.add_space(6.0);
        ui.horizontal_wrapped(|ui| {
            for light in logic::indicators(self.status()) {
                indicator(ui, &light);
            }
        });
        ui.add_space(6.0);
        self.pinned(ui);
        ui.horizontal(|ui| {
            let was = self.tab;
            ui.selectable_value(&mut self.tab, Tab::Status, RichText::new("Status").size(14.0));
            ui.selectable_value(&mut self.tab, Tab::Settings, RichText::new("Settings").size(14.0));
            if self.tab == Tab::Settings && was != Tab::Settings {
                // The interfaces may have changed since.
                self.worker.send(Command::Reload);
            }
        });
        ui.add_space(6.0);
    }

    fn device_name(&self) -> String {
        if let Some(device) = self.device() {
            return device.name.clone();
        }
        match &self.form {
            Some(form) => form.current.name.clone(),
            None => "OpenVirtualSoundcard".to_owned(),
        }
    }

    /// What needs attention now, under the header whatever the tab and
    /// however far it scrolled: the connection, a failure, and the
    /// receivers to subscribe again after a rename.
    fn pinned(&mut self, ui: &mut Ui) {
        let restarting = self.restarting(ui.ctx());
        match &self.connection {
            Connection::Connecting => {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label("Connecting to OpenVirtualSoundcard…");
                });
                ui.add_space(6.0);
            }
            Connection::Down(_) if restarting => notice(ui, Light::Grey, "↻", |ui| {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label("OpenVirtualSoundcard is restarting. Audio returns in 10–20 seconds.");
                });
            }),
            Connection::Down(problem) => notice(ui, Light::Red, "✖", |ui| {
                ui.label(RichText::new(problem.message()).strong());
                if let Some(hint) = problem.hint() {
                    ui.label(hint);
                }
                if let Some(command) = problem.command() {
                    ui.horizontal(|ui| {
                        ui.label(RichText::new(command).monospace());
                        if ui.small_button("Copy").clicked() {
                            ui.ctx().copy_text(command.to_owned());
                        }
                    });
                }
            }),
            Connection::Up(status) => {
                if let Some(alert) = logic::alert(status) {
                    let mut open = false;
                    notice(ui, Light::Red, "✖", |ui| {
                        ui.add(egui::Label::new(RichText::new(&alert.cause).strong()).wrap());
                        ui.horizontal_wrapped(|ui| {
                            ui.label(alert.scope);
                            if alert.more > 0 {
                                ui.label(format!("+{} more.", alert.more));
                            }
                            open = ui.small_button("View diagnostics").clicked();
                        });
                    });
                    if open {
                        self.tab = Tab::Status;
                        self.scroll_to = Some(Section::Diagnostics);
                    }
                }
            }
        }
        if let Some(task) = &self.resubscribe {
            let mut done = false;
            notice(ui, Light::Amber, "⚠", |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new(task.text()).strong());
                    done = ui.small_button("Done").clicked();
                });
            });
            if done {
                self.resubscribe = None;
            }
        }
    }

    fn status_tab(&mut self, ui: &mut Ui) {
        let scroll_to = self.scroll_to.take();
        let Connection::Up(status) = &self.connection else { return };
        // Audio down now first, in red; then what is worth a look.
        let (urgent, other) = logic::split_warnings(status);
        let diagnostics = ui
            .scope(|ui| {
                if !urgent.is_empty() {
                    notice(ui, Light::Red, "✖", |ui| {
                        for warning in urgent {
                            ui.add(egui::Label::new(RichText::new(warning).strong()).wrap());
                        }
                        if status.driver.faulted {
                            ui.horizontal(|ui| {
                                ui.label(RichText::new(logic::RESTART_CORE_AUDIO).monospace());
                                if ui.small_button("Copy").clicked() {
                                    ui.ctx().copy_text(logic::RESTART_CORE_AUDIO.to_owned());
                                }
                            });
                        }
                    });
                }
                if !other.is_empty() {
                    notice(ui, Light::Amber, "⚠", |ui| {
                        for warning in other {
                            ui.add(egui::Label::new(RichText::new(warning).strong()).wrap());
                        }
                    });
                }
                if !status.engine_running {
                    notice(ui, Light::Red, "✖", |ui| {
                        ui.label(RichText::new("The network engine is not running.").strong());
                        if let Some(error) = &status.engine_error {
                            ui.label(error);
                        }
                    });
                }
            })
            .response;
        if scroll_to == Some(Section::Diagnostics) {
            diagnostics.scroll_to_me(Some(Align::TOP));
        }
        pair(
            ui,
            |ui| {
                section(ui, "Device", |ui| match &status.device {
                    Some(device) => device_rows(ui, device),
                    None => {
                        ui.label(RichText::new("Not running.").weak());
                    }
                });
            },
            |ui| {
                section(ui, "Clock", |ui| {
                    let clock = &status.clock;
                    rows(
                        ui,
                        "clock",
                        &[
                            ("Source", logic::clock_source_label(&clock.source)),
                            ("State", logic::clock_light(clock).1),
                            ("Leader", clock.leader.clone().unwrap_or_else(|| "None".to_owned())),
                            ("Offset", logic::micros_label(clock.offset_ns)),
                            ("Network delay", logic::micros_label(clock.path_delay_ns)),
                            ("Rate", logic::ppm_label(clock.freq_offset_ppm)),
                        ],
                    );
                });
            },
        );
        if let Some(device) = &status.device {
            section(ui, "Receive channels", |ui| rx_table(ui, device));
            section(ui, "Transmit", |ui| tx_table(ui, device));
            pair(
                ui,
                |ui| {
                    section(ui, "Packets", |ui| {
                        let p = device.packets;
                        rows(
                            ui,
                            "packets",
                            &[
                                ("Sent", logic::count_label(p.tx)),
                                ("Sent without audio", logic::count_label(p.tx_underruns)),
                                ("Received", logic::count_label(p.rx)),
                                ("Arrived too late", logic::count_label(p.rx_late)),
                                ("Lost", logic::count_label(p.rx_lost)),
                            ],
                        );
                    });
                },
                |ui| {
                    section(ui, "Core Audio driver", |ui| driver_rows(ui, status));
                },
            );
        } else {
            section(ui, "Core Audio driver", |ui| driver_rows(ui, status));
        }
        if !status.earlier.is_empty() {
            section(ui, "Earlier", |ui| {
                for news in &status.earlier {
                    ui.add(egui::Label::new(RichText::new(news).weak()).wrap());
                }
            });
        }
        section(ui, "About", |ui| {
            rows(
                ui,
                "about",
                &[
                    ("App version", env!("CARGO_PKG_VERSION").to_owned()),
                    ("Daemon version", status.version.clone()),
                    ("Control protocol", status.protocol.to_string()),
                ],
            );
        });
    }

    /// The settings form; what it changes, and Apply, are in the footer.
    fn settings_tab(&mut self, ui: &mut Ui) {
        let up = matches!(self.connection, Connection::Up(_));
        let Some(form) = &mut self.form else {
            if up {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label("Reading the settings…");
                });
            }
            return;
        };
        let usable = up && !self.applying;
        let before = form.edited.clone();
        let name_problem = logic::edited_name_problem(&form.current.name, &form.edited.name);
        ui.add_enabled_ui(usable, |ui| {
            section(ui, "Device", |ui| settings_form(ui, form, &self.interfaces, name_problem));
        });
        if form.edited != before {
            self.outcome = None;
            // The footer was drawn before this edit.
            ui.ctx().request_repaint();
        }
    }

    /// The footer of the Settings tab, which does not scroll: the change
    /// under review, what it cuts, what became of the last one, and Revert
    /// and Apply.
    fn settings_footer(&mut self, ui: &mut Ui) {
        let Some(form) = &self.form else { return };
        let up = matches!(self.connection, Connection::Up(_));
        let usable = up && !self.applying;
        let change = logic::change(&form.current, &form.edited);
        let name_problem = logic::edited_name_problem(&form.current.name, &form.edited.name);
        // Restarts and renames interrupt audio or other devices'
        // subscriptions, the returns to the console among them: say so
        // before Apply, and ask once more after it.
        let receivers = logic::receivers(self.device());
        let confirmation = logic::confirmation(&change, &form.current.name, &receivers);
        let lines = logic::change_lines(&form.current, &change);
        ui.add_space(8.0);
        if let Some(c) = &confirmation {
            notice(ui, Light::Amber, "⚠", |ui| {
                ui.label(RichText::new(&c.headline).strong());
                if let Some(heading) = c.receivers_heading() {
                    ui.label(heading);
                }
            });
        }
        match &self.outcome {
            Some(Ok(message)) => notice(ui, Light::Green, "✔", |ui| {
                ui.add(egui::Label::new(message.as_str()).wrap());
            }),
            Some(Err(message)) => notice(ui, Light::Red, "✖", |ui| {
                ui.add(egui::Label::new(message.as_str()).wrap());
            }),
            None => {}
        }
        ui.horizontal(|ui| {
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let apply = usable && !change.is_empty() && name_problem.is_none();
                if ui.add_enabled(apply, egui::Button::new("Apply")).clicked() {
                    match confirmation {
                        Some(confirmation) => {
                            self.confirm = Some(Pending {
                                change: change.clone(),
                                confirmation,
                                shown: false,
                            });
                        }
                        None => self.send(change.clone()),
                    }
                }
                let revert = !self.applying && !change.is_empty();
                if ui.add_enabled(revert, egui::Button::new("Revert")).clicked()
                    && let Some(form) = &mut self.form
                {
                    form.edited = form.current.clone();
                    self.outcome = None;
                    self.worker.send(Command::Reload);
                }
                if self.applying {
                    ui.label("Applying…");
                    ui.spinner();
                }
                ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                    let summary = match lines.len() {
                        0 => "No changes.".to_owned(),
                        1 => lines[0].clone(),
                        n => format!("{n} changes"),
                    };
                    let label = egui::Label::new(RichText::new(summary).weak()).truncate();
                    let response = ui.add(label);
                    if lines.len() > 1 {
                        response.on_hover_text(lines.join("\n"));
                    }
                });
            });
        });
        if lines.len() > 1 {
            for line in &lines {
                ui.label(RichText::new(line).weak().size(LABEL_SIZE));
            }
        }
        ui.add_space(8.0);
    }

    /// Asks before a change that interrupts audio or other devices'
    /// subscriptions: a restart or a new name. The title, what it cuts and
    /// the buttons stay put; the details and the receivers scroll. Cancel
    /// has the focus, and Escape or a click outside cancels.
    fn confirm_change(&mut self, ctx: &egui::Context) {
        let Some(pending) = &mut self.confirm else { return };
        let first = !pending.shown;
        pending.shown = true;
        let confirmation = &pending.confirmation;
        let mut accept = None;
        // What the details and the list may take of the window's height.
        let room = (ctx.content_rect().height() - 260.0).max(120.0);
        let modal = egui::Modal::new(egui::Id::new("confirm-change")).show(ctx, |ui| {
            ui.set_width(400.0);
            ui.label(RichText::new(confirmation.title).strong().size(VALUE_SIZE));
            ui.add_space(6.0);
            notice(ui, Light::Amber, "⚠", |ui| {
                ui.add(egui::Label::new(RichText::new(&confirmation.headline).strong()).wrap());
            });
            egui::ScrollArea::vertical()
                .id_salt("confirm-details")
                .max_height(room * 0.5)
                .auto_shrink([false, true])
                .show(ui, |ui| {
                    for paragraph in &confirmation.details {
                        ui.add(egui::Label::new(paragraph.as_str()).wrap());
                        ui.add_space(4.0);
                    }
                });
            if let Some(heading) = confirmation.receivers_heading() {
                ui.add_space(4.0);
                ui.label(RichText::new(heading).strong());
                egui::ScrollArea::vertical()
                    .id_salt("confirm-receivers")
                    .max_height(room * 0.5)
                    .auto_shrink([false, true])
                    .show(ui, |ui| {
                        for receiver in &confirmation.receivers {
                            ui.label(format!("• {receiver}"));
                        }
                    });
            }
            ui.add_space(8.0);
            ui.separator();
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if ui.button(confirmation.button).clicked() {
                    accept = Some(true);
                }
                let cancel = ui.button("Cancel");
                if first {
                    cancel.request_focus();
                }
                if cancel.clicked() {
                    accept = Some(false);
                }
            });
        });
        if accept.is_none() && modal.should_close() {
            accept = Some(false);
        }
        match accept {
            Some(true) => {
                if let Some(pending) = self.confirm.take() {
                    self.send(pending.change);
                }
            }
            Some(false) => self.confirm = None,
            None => {}
        }
    }
}

impl eframe::App for App {
    fn logic(&mut self, _ctx: &egui::Context, _frame: &mut eframe::Frame) {
        let events: Vec<Event> = self.worker.events().collect();
        for event in events {
            self.handle(event);
        }
    }

    fn ui(&mut self, ui: &mut Ui, _frame: &mut eframe::Frame) {
        egui::Panel::top("header").show(ui, |ui| self.header(ui));
        if self.tab == Tab::Settings && self.form.is_some() {
            egui::Panel::bottom("review").show(ui, |ui| self.settings_footer(ui));
        }
        egui::CentralPanel::default().show(ui, |ui| {
            egui::ScrollArea::vertical().auto_shrink(false).show(ui, |ui| {
                ui.add_space(4.0);
                match self.tab {
                    Tab::Status => self.status_tab(ui),
                    Tab::Settings => self.settings_tab(ui),
                }
                ui.add_space(8.0);
            });
        });
        self.confirm_change(ui.ctx());
    }
}

/// A form row's label, which names the control after it for VoiceOver.
fn field_label(ui: &mut Ui, text: &str) -> egui::Id {
    ui.label(text).id
}

/// Tells VoiceOver what is wrong with `response`'s value, after its label
/// and value.
fn describe(ui: &Ui, response: &egui::Response, description: Option<&str>) {
    if let Some(description) = description {
        ui.ctx().accesskit_node_builder(response.id, |node| {
            node.set_description(description);
        });
    }
}

/// The settings that can be changed, as a form.
fn settings_form(
    ui: &mut Ui,
    form: &mut Form,
    interfaces: &[InterfaceInfo],
    name_problem: Option<&str>,
) {
    let Form { current, edited } = form;
    egui::Grid::new("settings").num_columns(2).spacing([16.0, 10.0]).show(ui, |ui| {
        let label = field_label(ui, "Device name");
        ui.vertical(|ui| {
            let response = ui
                .add(
                    egui::TextEdit::singleline(&mut edited.name)
                        .desired_width(240.0)
                        .char_limit(logic::MAX_NAME_LEN),
                )
                .labelled_by(label);
            describe(ui, &response, name_problem);
            match name_problem {
                Some(problem) => {
                    ui.horizontal(|ui| {
                        ui.label(RichText::new("✖").color(color(ui, Light::Red)));
                        ui.label(RichText::new(problem).size(LABEL_SIZE));
                    });
                }
                None => {
                    ui.label(RichText::new("Shown in Dante Controller.").small().weak());
                }
            }
        });
        ui.end_row();

        let label = field_label(ui, "Network interface");
        let choices = logic::interface_choices(interfaces, &[&current.interface, &edited.interface]);
        let selected = choices
            .iter()
            .find(|(value, _)| *value == edited.interface)
            .map_or_else(|| edited.interface.clone(), |(_, label)| label.clone());
        egui::ComboBox::from_id_salt("interface")
            .width(340.0)
            .selected_text(selected)
            .show_ui(ui, |ui| {
                for (value, label) in choices {
                    ui.selectable_value(&mut edited.interface, value, label);
                }
            })
            .response
            .labelled_by(label);
        ui.end_row();

        let label = field_label(ui, "Sample rate");
        egui::ComboBox::from_id_salt("rate")
            .selected_text(logic::rate_label(edited.sample_rate))
            .show_ui(ui, |ui| {
                for rate in logic::rate_choices(current.sample_rate) {
                    ui.selectable_value(&mut edited.sample_rate, rate, logic::rate_label(rate));
                }
            })
            .response
            .labelled_by(label);
        ui.end_row();

        let label = field_label(ui, "Bit depth");
        egui::ComboBox::from_id_salt("bits")
            .selected_text(logic::bits_label(edited.bits_per_sample))
            .show_ui(ui, |ui| {
                for bits in logic::bits_choices(current.bits_per_sample) {
                    ui.selectable_value(&mut edited.bits_per_sample, bits, logic::bits_label(bits));
                }
            })
            .response
            .labelled_by(label);
        ui.end_row();

        let label = field_label(ui, "Receive channels");
        ui.add(egui::DragValue::new(&mut edited.rx_channels).range(1..=MAX_CHANNELS))
            .labelled_by(label);
        ui.end_row();

        let label = field_label(ui, "Transmit channels");
        ui.add(egui::DragValue::new(&mut edited.tx_channels).range(1..=MAX_CHANNELS))
            .labelled_by(label);
        ui.end_row();

        let label = field_label(ui, "Latency");
        ui.vertical(|ui| {
            egui::ComboBox::from_id_salt("latency")
                .selected_text(logic::latency_label(edited.latency_ms))
                .show_ui(ui, |ui| {
                    for ms in logic::latency_choices(current.latency_ms) {
                        ui.selectable_value(&mut edited.latency_ms, ms, logic::latency_label(ms));
                    }
                })
                .response
                .labelled_by(label);
            ui.label(
                RichText::new("How long received audio waits before it plays: more is safer on a busy network.")
                    .small()
                    .weak(),
            );
        });
        ui.end_row();

        let label = field_label(ui, "Show lock");
        ui.vertical(|ui| {
            ui.set_max_width(340.0);
            ui.checkbox(&mut edited.lock_remote_settings, "Lock remote edits").labelled_by(label);
            ui.add(egui::Label::new(RichText::new(logic::LOCK_HELP).small().weak()).wrap());
        });
        ui.end_row();
    });
}

fn device_rows(ui: &mut Ui, device: &DeviceStatus) {
    rows(
        ui,
        "device",
        &[
            ("Name", device.name.clone()),
            ("Network interface", device.interface.clone()),
            ("IP address", device.ip.clone()),
            ("Sample rate", logic::rate_label(device.sample_rate)),
            ("Bit depth", format!("{}-bit", device.bits_per_sample)),
            ("Latency", logic::latency_label(device.latency_ms)),
            ("Show lock", logic::lock_label(device.remote_settings_locked).into()),
        ],
    );
}

fn driver_rows(ui: &mut Ui, status: &Status) {
    let yes_no = |b: bool| if b { "Yes" } else { "No" }.to_owned();
    let driver = &status.driver;
    let mut lines = vec![
        ("Driver", logic::driver_light(driver).1.to_owned()),
        ("Client", logic::client_light(driver).1.to_owned()),
        ("Connected", yes_no(driver.connected)),
        ("In use", yes_no(driver.io_running)),
    ];
    if !driver.detail.is_empty() {
        lines.push(("Details", driver.detail.clone()));
    }
    rows(ui, "driver", &lines);
}

fn rx_table(ui: &mut Ui, device: &DeviceStatus) {
    if device.rx_channels.is_empty() {
        ui.label(RichText::new("No receive channels.").weak());
        return;
    }
    egui::Grid::new("rx").num_columns(4).striped(true).spacing([16.0, 4.0]).show(ui, |ui| {
        ui.label("");
        ui.label(RichText::new("Channel").weak());
        ui.label(RichText::new("Source").weak());
        ui.label(RichText::new("State").weak());
        ui.end_row();
        for channel in &device.rx_channels {
            let receiving = channel.receiving.then(|| color(ui, Light::Green));
            dot(ui, receiving).on_hover_text(if channel.receiving {
                "Receiving"
            } else {
                "Not receiving"
            });
            ui.label(&channel.name);
            ui.label(channel.source.as_deref().unwrap_or("—"));
            ui.label(if channel.state.is_empty() { "—" } else { &channel.state });
            ui.end_row();
        }
    });
}

fn tx_table(ui: &mut Ui, device: &DeviceStatus) {
    ui.label(format!("{} transmit channels.", device.tx_channels.len()));
    if device.tx_flows.is_empty() {
        ui.label(RichText::new("No other device receives from this one.").weak());
        return;
    }
    ui.add(egui::Label::new(RichText::new(logic::DESTINATION_METERS).weak()).wrap());
    ui.add_space(4.0);
    egui::Grid::new("tx").num_columns(3).striped(true).spacing([16.0, 4.0]).show(ui, |ui| {
        ui.label(RichText::new("Receiver").weak());
        ui.label(RichText::new("Destination").weak());
        ui.label(RichText::new("Channels").weak());
        ui.end_row();
        for flow in &device.tx_flows {
            ui.label(flow.receiver.as_deref().unwrap_or("Unknown"));
            ui.label(&flow.destination);
            ui.label(logic::channels_label(&flow.channels));
            ui.end_row();
        }
    });
}

/// Two sections side by side, or one above the other when the window is
/// too narrow for both.
fn pair(ui: &mut Ui, left: impl FnOnce(&mut Ui), right: impl FnOnce(&mut Ui)) {
    if ui.available_width() >= 640.0 {
        ui.columns(2, |columns| {
            left(&mut columns[0]);
            right(&mut columns[1]);
        });
    } else {
        left(ui);
        right(ui);
    }
}

/// Name and value pairs in two columns.
fn rows(ui: &mut Ui, id: &str, rows: &[(&str, String)]) {
    egui::Grid::new(id).num_columns(2).spacing([16.0, 4.0]).show(ui, |ui| {
        for (name, value) in rows {
            let label = ui.label(RichText::new(*name).weak().size(LABEL_SIZE)).id;
            ui.label(value).labelled_by(label);
            ui.end_row();
        }
    });
}

/// A titled group.
fn section(ui: &mut Ui, title: &str, add: impl FnOnce(&mut Ui)) -> egui::Response {
    ui.add_space(6.0);
    let heading = ui.label(RichText::new(title).strong().size(14.0));
    ui.add_space(2.0);
    egui::Frame::group(ui.style()).inner_margin(10.0).corner_radius(8.0).show(ui, |ui| {
        ui.set_width(ui.available_width());
        add(ui);
    });
    heading
}

/// A box for news that matters. The colour marks only its border and its
/// icon: the words keep the theme's text colour, so they read as well in
/// either theme.
fn notice(ui: &mut Ui, light: Light, icon: &str, add: impl FnOnce(&mut Ui)) {
    let c = color(ui, light);
    egui::Frame::new()
        .fill(c.gamma_multiply(0.08))
        .stroke(egui::Stroke::new(1.5, c))
        .corner_radius(8.0)
        .inner_margin(10.0)
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal_top(|ui| {
                ui.label(RichText::new(icon).color(c).strong().size(VALUE_SIZE));
                ui.vertical(|ui| add(ui));
            });
        });
    ui.add_space(6.0);
}

/// A small outlined tag, such as the show lock in the header.
fn badge(ui: &mut Ui, text: &str) {
    egui::Frame::new()
        .stroke(ui.visuals().widgets.noninteractive.bg_stroke)
        .corner_radius(6.0)
        .inner_margin(vec2(8.0, 3.0))
        .show(ui, |ui| {
            ui.label(RichText::new(text).size(LABEL_SIZE));
        });
}

/// A status light with its title and word, which do not need the pointer,
/// and what it means on hover and for VoiceOver.
fn indicator(ui: &mut Ui, light: &Indicator) -> egui::Response {
    let response = ui
        .allocate_ui_with_layout(vec2(INDICATOR_WIDTH, 44.0), Layout::top_down(Align::Min), |ui| {
            ui.set_min_width(INDICATOR_WIDTH);
            let title = ui.label(RichText::new(light.title).weak().size(LABEL_SIZE)).id;
            ui.horizontal(|ui| {
                dot(ui, Some(color(ui, light.light)));
                let word = ui
                    .label(RichText::new(&light.word).strong().size(VALUE_SIZE))
                    .labelled_by(title);
                describe(ui, &word, (!light.detail.is_empty()).then_some(light.detail.as_str()));
            });
        })
        .response;
    if light.detail.is_empty() { response } else { response.on_hover_text(&light.detail) }
}

/// A round light, or its space when `None`.
fn dot(ui: &mut Ui, color: Option<Color32>) -> egui::Response {
    let height = ui.text_style_height(&egui::TextStyle::Body);
    let (rect, response) = ui.allocate_exact_size(vec2(height * 0.8, height), egui::Sense::hover());
    if let Some(color) = color {
        ui.painter().circle_filled(rect.center(), height * 0.32, color);
    }
    response
}

/// A light's colour in the current theme.
fn color(ui: &Ui, light: Light) -> Color32 {
    let [r, g, b] = logic::rgb(light, ui.visuals().dark_mode);
    Color32::from_rgb(r, g, b)
}

fn style(ctx: &egui::Context) {
    // Ubuntu, egui's text font, has no arrows ("studio-mac → studio-b"):
    // Hack, its monospace font, fills them in.
    let mut fonts = egui::FontDefinitions::default();
    if let Some(family) = fonts.families.get_mut(&egui::FontFamily::Proportional) {
        family.push("Hack".to_owned());
    }
    ctx.set_fonts(fonts);
    ctx.all_styles_mut(|style| {
        style.spacing.item_spacing = vec2(8.0, 6.0);
        // Room for every latency without scrolling the menu.
        style.spacing.combo_height = 360.0;
        style.spacing.scroll = egui::style::ScrollStyle::thin();
        style.spacing.button_padding = vec2(12.0, 4.0);
        style.spacing.interact_size.y = 22.0;
        // The backgrounds the colours are checked against.
        let [r, g, b] = logic::BACKGROUND[usize::from(style.visuals.dark_mode)];
        style.visuals.panel_fill = Color32::from_rgb(r, g, b);
        style.visuals.window_fill = Color32::from_rgb(r, g, b);
        for (text_style, size) in [
            (egui::TextStyle::Small, LABEL_SIZE - 1.0),
            (egui::TextStyle::Body, 14.0),
            (egui::TextStyle::Button, 14.0),
            (egui::TextStyle::Monospace, 13.0),
        ] {
            if let Some(font) = style.text_styles.get_mut(&text_style) {
                font.size = size;
            }
        }
    });
}
