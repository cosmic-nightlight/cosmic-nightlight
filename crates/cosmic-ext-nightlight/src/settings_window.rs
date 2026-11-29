// SPDX-License-Identifier: MPL-2.0

//! The settings window (`cosmic-ext-nightlight`, or `cosmic-ext-nightlight --settings`).
//!
//! A normal libcosmic top-level window for the less-frequent configuration: the
//! night temperature and brightness, the schedule mode, and the times the tint
//! turns on and off. Every change is written through to the shared `cosmic_config`
//! store, so the applet and the daemon pick it up.

use std::time::Instant;

use cosmic::app::{Core, Task};
use cosmic::iced::{Alignment, Length, Limits, Size};
use cosmic::{widget, Element};

use crate::autostart;
use crate::backend;
use crate::config::{self, Schedule, SETTINGS_APP_ID};
use crate::fl;
use crate::settle::{self, Settle, Woke};
use crate::shortcut;
use crate::solar;
use crate::toggle_revert::{Click, Toggles};
use crate::TICK_INTERVAL;

/// Labels for the schedule dropdown.
///
/// Must stay in the same order as [`Schedule::ALL`], which is what the dropdown
/// index means — the catalog names each one separately rather than listing them
/// together, so that reordering this list is the only way to reorder the menu.
fn schedule_labels() -> Vec<String> {
    vec![
        fl!("schedule-off"),
        fl!("schedule-solar"),
        fl!("schedule-custom"),
    ]
}

/// Labels for the AM/PM dropdown, indexed by `usize::from(hour >= 12)`.
fn meridiem_labels() -> Vec<String> {
    vec![fl!("meridiem-am"), fl!("meridiem-pm")]
}

/// Width of each part of a time picker. Fixed so that the `From` and `To` rows
/// line up regardless of how wide their current values happen to render.
///
/// Every part is two characters at its widest — hours are `00`–`23` or
/// `12, 1…11`, minutes `00`–`59`, meridiem `AM`/`PM` — so this only has to fit
/// that plus the caret. Sized generously enough for both, and no wider: a
/// dropdown left-aligns its label and right-aligns its caret, so surplus width
/// all lands in the middle and reads as three loose controls rather than one
/// time.
///
/// Only the meridiem is translated, and it is the one part that could outgrow
/// this. Check the time pickers when adding a language whose AM/PM runs longer
/// than two characters.
const TIME_PART_WIDTH: f32 = 60.0;

/// Floor for the brightness slider. See [`config::MIN_BRIGHTNESS`].
const MIN_BRIGHTNESS: f32 = config::MIN_BRIGHTNESS as f32;

/// Shared by both sliders so their tracks line up down the column, and so the
/// temperature slider's end captions can be laid out against the same width.
const SLIDER_WIDTH: f32 = 200.0;

/// Below this, the schedule row's label and dropdown no longer fit
/// side by side and start overlapping.
const MIN_WIDTH: f32 = 400.0;
const MIN_HEIGHT: f32 = 300.0;

/// COSMIC Settings' arguments for the panel's applet picker. Each page is a
/// list of argument lists, tried in order; see
/// [`backend::spawn_on_host_falling_back`].
const PANEL_APPLET_PAGE: &[&[&str]] = &[&["panel-applet"]];

/// COSMIC Settings' arguments for the custom shortcuts page, where ours is
/// listed. Versions without that subcommand (pop-os/cosmic-settings#2252) get
/// the keyboard page instead, two clicks short of it.
const CUSTOM_SHORTCUTS_PAGE: &[&[&str]] = &[&["keyboard", "shortcuts", "custom"], &["keyboard"]];

/// Runs the settings window.
pub fn run() -> cosmic::iced::Result {
    let settings = cosmic::app::Settings::default()
        // Wide enough for the content to reach its 600 max width with some
        // margin on either side, and tall enough to open with every section
        // visible, including the two schedule time pickers, rather than
        // starting part-scrolled.
        .size(Size::new(740.0, 660.0))
        .size_limits(Limits::NONE.min_width(MIN_WIDTH).min_height(MIN_HEIGHT));
    cosmic::app::run::<SettingsWindow>(settings, ())
}

/// Which end of the schedule a time-picker edit applies to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Bound {
    /// When the tint turns on.
    Sunset,
    /// When the tint turns off.
    Sunrise,
}

/// The part of a time a picker dropdown changed, carrying the selected index.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TimePart {
    /// Index into `hour_labels`: the hour itself in 24-hour mode, or the
    /// 12-hour position (`0` = "12", `1..=11`) otherwise.
    Hour(usize),
    /// Index into `minute_labels`, which is the minute itself.
    Minute(usize),
    /// Index into `meridiem_labels`.
    Meridiem(usize),
}

pub struct SettingsWindow {
    core: Core,
    config: Option<cosmic::cosmic_config::Config>,
    /// The last snapshot of the shared settings. Whether the tint is *on* is
    /// derived from this and the current clock on every render — never cached —
    /// so the toggle follows the schedule as time passes.
    settings: config::Settings,
    /// The slider's live position in Kelvin, which runs ahead of
    /// `settings.temperature` while a drag is in progress.
    temperature: f32,
    /// The brightness slider's live position (`MIN_BRIGHTNESS..=1.0`), which runs
    /// ahead of `settings.brightness` the same way.
    brightness: f32,
    /// True between a slider drag starting and being released, so an incoming
    /// config change doesn't yank the handle out from under the pointer. One per
    /// slider: a drag on either must not disturb the other.
    temperature_dragging: bool,
    brightness_dragging: bool,
    /// Saves a slider moved by Ctrl+scroll or the arrow keys, which never
    /// release it. One per slider, like the flags above.
    temperature_settle: Settle,
    brightness_settle: Settle,
    /// Whether to present times on a 24-hour clock, which also decides whether
    /// the pickers show an AM/PM dropdown.
    military: bool,
    /// Pre-built dropdown labels, owned by `self` so the dropdowns' borrows
    /// outlive `view`. The last two are looked up rather than computed, but they
    /// are held for the same reason: a dropdown borrows its options.
    hour_labels: Vec<String>,
    minute_labels: Vec<String>,
    schedule_labels: Vec<String>,
    meridiem_labels: Vec<String>,
    /// Whether the flatpak build still wants its one-time host setup, which
    /// decides whether the setup row exists at all. Held rather than re-derived
    /// per render because answering costs round trips out of the sandbox; the
    /// backend refreshes it whenever something could have changed the answer.
    setup: backend::HostSetup,
    /// True while a setup attempt is outstanding. The password prompt is another
    /// process, so the window stays live and needs to say something is happening.
    setup_busy: bool,
    /// Why the last attempt didn't take. Cleared when another one starts.
    setup_error: Option<String>,
    /// Set while a setup is running on behalf of a schedule the user just
    /// picked, holding the schedule to fall back to if it doesn't land.
    schedule_revert: Option<Schedule>,
    /// What to put back when a toggle's apply doesn't land.
    toggles: Toggles,
    /// Whether the applet is on a panel, or `None` where that can't be told.
    /// Decides whether this window is the only thing keeping the schedule, and
    /// so whether there is anything to offer. Kept current by
    /// [`config::panel_subscription`], because the fix for it happens in another
    /// application while this one sits open, and re-derived on the tick too.
    applet_present: Option<bool>,
    /// Whether we have an autostart entry installed for the headless daemon.
    autostart: bool,
    /// Why the last autostart change didn't take, if it didn't.
    autostart_error: Option<String>,
    /// Whether the keyboard shortcut is bound. Kept current by
    /// [`shortcut::subscription`], since it is changed or removed in COSMIC
    /// Settings rather than here, and re-read on the tick too.
    shortcut: shortcut::State,
    /// Why the last attempt to add the shortcut didn't take, if it didn't.
    shortcut_error: Option<String>,
    /// Whether changes on this machine flicker the screen, which decides
    /// whether the window says so. See [`config::flickers`].
    flickers: bool,
}

#[derive(Clone, Debug)]
pub enum Message {
    ScheduleSelected(usize),
    TimeSelected(Bound, TimePart),
    Toggle(bool),
    TemperatureChanged(f32),
    TemperatureCommitted,
    /// The temperature slider's [`Settle`] timer went off.
    TemperatureSettle,
    BrightnessChanged(f32),
    BrightnessCommitted,
    /// The brightness slider's [`Settle`] timer went off.
    BrightnessSettle,
    ConfigUpdated(config::Settings),
    /// The applet was added to or removed from a panel, or the answer to that
    /// became unknown.
    PanelChanged(Option<bool>),
    /// The keyboard shortcut was added, changed or removed, here or in COSMIC
    /// Settings.
    ShortcutChanged(shortcut::State),
    /// Whether changes flicker the screen, as learned by the last one.
    FlickersChanged(bool),
    Tick,
    /// A toggle's apply came back. `click` is the number the toggle was given,
    /// `wrote` the override it stored, and `landed` whether the apply worked, or
    /// `None` if a newer request took its place before it ran.
    ToggleFinished {
        click: Click,
        wrote: config::Override,
        landed: Option<bool>,
    },
    /// The setup row's button. Starts the one-time host setup.
    RunHostSetup,
    /// That setup finished, one way or the other.
    HostSetupFinished(Result<(), String>),
    /// The "Start on login" toggle, or the banner's shortcut to it.
    SetAutostart(bool),
    /// The banner's primary action: put the applet on the panel, or failing that
    /// hand off to COSMIC Settings' applet picker.
    AddToPanel,
    /// The shortcut row's button while there is no shortcut: bind one.
    AddShortcut,
    /// The shortcut row itself, once there is one: COSMIC Settings is where it
    /// is changed or removed.
    OpenKeyboardSettings,
    /// An activation token came back for opening a COSMIC Settings page, or
    /// didn't (`None`); see [`SettingsWindow::open_cosmic_settings`].
    LaunchCosmicSettings {
        page: &'static [&'static [&'static str]],
        token: Option<String>,
    },
}

/// Applies a toggle the user flipped, and reports back so the toggle can be put
/// where the screen actually ended up.
///
/// A superseded apply answers with nothing at all, as the channel is dropped,
/// and that must not read as a failure, because the request that superseded it
/// is the one describing the screen. So "no answer" comes back as `None`, which
/// puts nothing back and leaves it to the newer apply's own report.
fn apply_toggle(
    state: backend::TintState,
    brightness: f32,
    click: Click,
    wrote: config::Override,
) -> Task<Message> {
    let (sender, receiver) = cosmic::iced::futures::channel::oneshot::channel();
    backend::apply_in_background_reporting(
        state,
        brightness,
        Box::new(move |applied| {
            let _ = sender.send(applied);
        }),
    );
    cosmic::task::future(async move {
        Message::ToggleFinished {
            click,
            wrote,
            landed: receiver.await.ok(),
        }
    })
}

impl cosmic::Application for SettingsWindow {
    type Executor = cosmic::executor::Default;
    type Flags = ();
    type Message = Message;

    // The window's identity, not the config namespace — see `SETTINGS_APP_ID`.
    const APP_ID: &'static str = SETTINGS_APP_ID;

    fn core(&self) -> &Core {
        &self.core
    }

    fn core_mut(&mut self) -> &mut Core {
        &mut self.core
    }

    fn init(core: Core, _flags: Self::Flags) -> (Self, Task<Self::Message>) {
        let settings = config::Settings::load();
        let military = config::is_military_time();

        let mut app = Self {
            core,
            config: config::handler(),
            settings,
            temperature: settings.temperature as f32,
            brightness: settings.brightness as f32,
            temperature_dragging: false,
            brightness_dragging: false,
            temperature_settle: Settle::default(),
            brightness_settle: Settle::default(),
            military,
            hour_labels: hour_labels(military),
            minute_labels: (0..60).map(|minute| format!("{minute:02}")).collect(),
            schedule_labels: schedule_labels(),
            meridiem_labels: meridiem_labels(),
            setup: backend::host_setup(),
            setup_busy: false,
            setup_error: None,
            schedule_revert: None,
            toggles: Toggles::default(),
            applet_present: config::applet_on_panel(),
            autostart: autostart::is_enabled(),
            autostart_error: None,
            shortcut: shortcut::state(),
            shortcut_error: None,
            flickers: config::flickers(),
        };

        // Before the first render, so a setting the applet has made redundant is
        // already gone rather than appearing and then vanishing a tick later.
        app.retire_redundant_background();

        (app, Task::none())
    }

    fn update(&mut self, message: Self::Message) -> Task<Self::Message> {
        match message {
            Message::ScheduleSelected(index) => {
                // The dropdown stays live while a setup's password prompt is up,
                // but a second pick must not start a second setup. It would take
                // the pending choice as the one to fall back to, and once the
                // first prompt was answered it would ask for the password again.
                if self.setup_busy {
                    return Task::none();
                }
                let chosen = Schedule::ALL[index];
                // A schedule is a promise to change the screen while nobody is
                // watching — which is the one moment a password prompt is worst,
                // because there is no one there to answer it. So this is the one
                // place worth asking for the setup up front rather than letting
                // it ride along: the payment comes due at 9pm otherwise.
                //
                // Everything else stays ungated. The app still works unset-up;
                // it is scheduling specifically that cannot.
                if chosen != Schedule::Manual && self.setup != backend::HostSetup::Ready {
                    let previous = self.settings.schedule;
                    // Show the choice while the prompt is up, but don't persist
                    // it until the setup that makes it work has actually landed.
                    self.settings.schedule = chosen;
                    return self.start_host_setup(Some(previous));
                }
                config::set_schedule(&self.config, &mut self.settings, chosen);
            }
            Message::TimeSelected(bound, part) => {
                let current = match bound {
                    Bound::Sunset => self.settings.sunset_minutes,
                    Bound::Sunrise => self.settings.sunrise_minutes,
                };
                let updated = self.edit_time(current, part);
                match bound {
                    Bound::Sunset => {
                        self.settings.sunset_minutes = updated;
                        config::store_sunset_minutes(&self.config, updated);
                    }
                    Bound::Sunrise => {
                        self.settings.sunrise_minutes = updated;
                        config::store_sunrise_minutes(&self.config, updated);
                    }
                }
            }
            Message::Toggle(_) if !self.toggle_allowed() => {}
            Message::Toggle(on) => {
                // Relative to the schedule: see `Settings::override_for`.
                let new_override = self.settings.override_for(on);
                let click = self.toggles.started(self.settings.tint_override);
                self.settings.tint_override = new_override;
                config::store_override(&self.config, new_override);
                return apply_toggle(
                    on.then_some(self.temperature as u32),
                    self.settings.brightness as f32,
                    click,
                    new_override,
                );
            }
            Message::ToggleFinished {
                click,
                wrote,
                landed,
            } => {
                // The apply is what makes a toggle true. When it doesn't land —
                // the password prompt dismissed, most often — leaving the toggle
                // where the user clicked would have it describing a screen that
                // never changed, and would leave a stored override to re-prompt
                // from at the next launch. So put both back.
                //
                // A click made while an earlier apply was still out is part of
                // the same burst, and only the burst's last apply puts anything
                // back. See `toggle_revert`.
                if let Some(previous) = self.toggles.finished(click, wrote, landed) {
                    self.settings.tint_override = previous;
                    config::store_override(&self.config, previous);
                }
                // That apply is the likeliest thing ever to have run the setup —
                // it rides along on the first tint change, and turning the night
                // light on is what most people's first one is. Ask again here
                // rather than leaving it to the tick, so the row goes the moment
                // the screen turns amber instead of up to fifteen seconds later,
                // which reads as the setup having failed and invites a click that
                // costs a second password prompt.
                self.setup = backend::host_setup();
            }
            Message::TemperatureChanged(value) => {
                self.temperature = value;
                self.temperature_dragging = true;
                self.preview_if_tinted();
                if let Some(delay) = self.temperature_settle.stepped(Instant::now()) {
                    return settle::after(delay, Message::TemperatureSettle);
                }
            }
            Message::TemperatureCommitted => {
                self.temperature_settle.released();
                self.commit_temperature();
            }
            Message::TemperatureSettle => match self.temperature_settle.woke(Instant::now()) {
                Woke::Idle => {}
                Woke::Settled => self.commit_temperature(),
                Woke::Wait(delay) => return settle::after(delay, Message::TemperatureSettle),
            },
            Message::BrightnessChanged(value) => {
                self.brightness = value;
                self.brightness_dragging = true;
                self.preview_if_tinted();
                if let Some(delay) = self.brightness_settle.stepped(Instant::now()) {
                    return settle::after(delay, Message::BrightnessSettle);
                }
            }
            Message::BrightnessCommitted => {
                self.brightness_settle.released();
                self.commit_brightness();
            }
            Message::BrightnessSettle => match self.brightness_settle.woke(Instant::now()) {
                Woke::Idle => {}
                Woke::Settled => self.commit_brightness(),
                Woke::Wait(delay) => return settle::after(delay, Message::BrightnessSettle),
            },
            Message::ConfigUpdated(settings) => {
                // A schedule waiting on the setup is shown but not stored yet, so
                // no config update carries it. Taking the update whole would put
                // the stored schedule back under the open password prompt, and the
                // setup finishing would then store that instead of the choice.
                // Moving a slider meanwhile is enough to cause it.
                let pending = self
                    .schedule_revert
                    .is_some()
                    .then_some(self.settings.schedule);
                self.settings = settings;
                if let Some(chosen) = pending {
                    // If the setup doesn't land, fall back to what is stored now,
                    // which another process may have changed since the choice.
                    self.schedule_revert = Some(settings.schedule);
                    self.settings.schedule = chosen;
                }
                if !self.temperature_dragging {
                    self.temperature = settings.temperature as f32;
                }
                if !self.brightness_dragging {
                    self.brightness = settings.brightness as f32;
                }
                self.show_current();
            }
            Message::PanelChanged(present) => {
                self.applet_present = present;
                self.retire_redundant_background();
            }
            Message::ShortcutChanged(state) => {
                self.shortcut = state;
            }
            Message::FlickersChanged(flickers) => {
                self.flickers = flickers;
            }
            Message::Tick => {
                // Before anything decides: the steps below reconcile the screen
                // against this snapshot, so a stale one doesn't just draw wrong,
                // it fights the applet for the screen every tick.
                self.resync();
                // Re-renders so the toggle and the "On/Off Until …" line pick up
                // the schedule crossing a boundary while the window sits open,
                // and puts that verdict on the screen.
                self.reconcile();
                // The setup normally happens without this row being touched — it
                // rides along on the first tint change, which the toggle right
                // above can be what triggers. So re-derive the row rather than
                // waiting on its own button: otherwise it sits there still
                // offering a setup that has already happened, and clicking it
                // costs a password prompt for nothing.
                //
                // The backend re-probes the host on each of these until it finds
                // the setup done, after which it answers from memory. So the cost
                // is three `flatpak-spawn`s a tick, and only for as long as there
                // is genuinely still something to offer.
                if !self.setup_busy {
                    self.setup = backend::host_setup();
                }
                // The applet can also be added or removed in COSMIC Settings, with
                // this window still open beside it. `PanelChanged` normally
                // reports that as it happens; this catches it anyway if a panel
                // watch failed to install or missed a write.
                self.applet_present = config::applet_on_panel();
                self.autostart = autostart::is_enabled();
                self.retire_redundant_background();
                // `ShortcutChanged` normally reports edits made in COSMIC
                // Settings as they happen; this is in case the watch missed one.
                self.shortcut = shortcut::state();
            }
            Message::RunHostSetup => {
                return self.start_host_setup(None);
            }
            Message::HostSetupFinished(result) => {
                self.setup_busy = false;
                self.setup_error = result.err();
                // Ask the backend again rather than assuming success installed
                // what we wanted: it re-probes the host, so the row disappears
                // only once there is genuinely a whitelisted helper to find.
                self.setup = backend::host_setup();

                // A schedule waiting on this setup is only real once the setup
                // is. Commit it if the helper is now there; otherwise put the
                // dropdown back, so the user is never left with a schedule that
                // would ask for a password at sunset with nobody watching.
                if let Some(previous) = self.schedule_revert.take() {
                    if self.setup == backend::HostSetup::Ready {
                        config::store_schedule(&self.config, self.settings.schedule);
                    } else {
                        self.settings.schedule = previous;
                    }
                }

                // Reconcile straight away once the setup lands: any schedule parked while
                // the host was unset-up comes back immediately, and a tint cleared by
                // uninstalling 0.6 returns without waiting up to 15 seconds for the next
                // tick.
                if self.setup == backend::HostSetup::Ready {
                    self.resync();
                    self.reconcile();
                }
            }
            Message::SetAutostart(enabled) => {
                match autostart::set_enabled(enabled) {
                    Ok(()) => self.autostart_error = None,
                    Err(err) => self.autostart_error = Some(err),
                }
                // From the filesystem rather than from what we just asked for, so
                // a write that failed leaves the toggle where it really is.
                self.autostart = autostart::is_enabled();
            }
            Message::AddToPanel => match config::add_applet_to_panel() {
                // Straight away rather than on the next tick, so the banner goes
                // as the icon appears.
                Ok(()) => self.applet_present = Some(true),
                Err(err) => {
                    eprintln!("cosmic-ext-nightlight: could not add the applet: {err}");
                    // Panel and dock have separate applet pages, and the panel
                    // is the one we tried to add to, so it is the one to open.
                    return self.open_cosmic_settings(PANEL_APPLET_PAGE);
                }
            },
            Message::AddShortcut => match shortcut::add() {
                Ok(keys) => {
                    self.shortcut = shortcut::State::Bound(keys);
                    self.shortcut_error = None;
                }
                Err(err) => {
                    eprintln!("cosmic-ext-nightlight: could not add the keyboard shortcut: {err}");
                    self.shortcut_error = Some(err);
                }
            },
            Message::OpenKeyboardSettings => {
                return self.open_cosmic_settings(CUSTOM_SHORTCUTS_PAGE);
            }
            Message::LaunchCosmicSettings { page, token } => {
                if let Err(err) =
                    backend::spawn_on_host_falling_back("cosmic-settings", page, token)
                {
                    eprintln!("cosmic-ext-nightlight: {err}");
                }
            }
        }

        Task::none()
    }

    fn subscription(&self) -> cosmic::iced::Subscription<Self::Message> {
        cosmic::iced::Subscription::batch([
            config::subscription().map(Message::ConfigUpdated),
            config::panel_subscription().map(Message::PanelChanged),
            shortcut::subscription().map(Message::ShortcutChanged),
            config::flickers_subscription().map(Message::FlickersChanged),
            cosmic::iced::time::every(TICK_INTERVAL).map(|_| Message::Tick),
        ])
    }

    fn view(&self) -> Element<'_, Self::Message> {
        let tint_on = self.settings.tint_on();

        // `title` is just `header` with a heading in it, so building the header
        // by hand hangs the flicker note off the section instead of off a row.
        // Every control below it flickers, and the toggle already spends its
        // description on the schedule status.
        let mut header = widget::Column::new()
            .spacing(2)
            .push(widget::text::heading(fl!("app-name")));
        if self.flickers {
            header = header.push(widget::text::caption(config::flicker_note()));
        }
        let night_light = widget::settings::section()
            .header(header)
            .add(
                widget::settings::item::builder(fl!("app-name"))
                    .description(config::status_text(&self.settings, tint_on))
                    .control(
                        widget::toggler(tint_on)
                            .on_toggle_maybe(self.toggle_allowed().then_some(Message::Toggle)),
                    ),
            )
            .add(
                widget::settings::item::builder(fl!(
                    "temperature",
                    kelvin = (self.temperature as i32).to_string()
                ))
                .control(self.temperature_slider()),
            )
            .add(
                widget::settings::item::builder(fl!(
                    "brightness",
                    percent = ((self.brightness * 100.0).round() as i32).to_string()
                ))
                // Brightness rides on the tint, so it does nothing while the
                // night light is off — say so, or setting it by day looks broken.
                .description(fl!("brightness-description"))
                .control(
                    widget::slider(
                        MIN_BRIGHTNESS..=1.0,
                        self.brightness,
                        Message::BrightnessChanged,
                    )
                    .step(0.01_f32)
                    .on_release(Message::BrightnessCommitted)
                    .width(Length::Fixed(SLIDER_WIDTH)),
                ),
            );
        let night_light = self.with_shortcut_row(night_light);

        let schedule_control = widget::dropdown(
            &self.schedule_labels,
            Some(self.settings.schedule.index()),
            Message::ScheduleSelected,
        )
        // Wide enough for the longest option ("Sunset to Sunrise") so the
        // popup menu (which is sized to the longest option but anchored
        // to this widget's left edge) doesn't extend past the window's
        // right edge and get clipped. A translation with a longer option than
        // that gets a wider menu than this, and the clipping comes back — worth
        // a look when adding one.
        .width(Length::Fixed(SLIDER_WIDTH));

        // With no schedule there is no summary, and the row must carry no
        // description *at all* rather than an empty one: an empty caption still
        // takes up a line, which grows the row and leaves the "Schedule" label
        // sitting above the dropdown instead of level with it.
        let schedule_row = match self.schedule_summary() {
            Some(summary) => widget::settings::item::builder(fl!("schedule"))
                .description(summary)
                .control(schedule_control),
            None => widget::settings::item(fl!("schedule"), schedule_control),
        };

        let mut schedule = widget::settings::section()
            .title(fl!("schedule"))
            .add(schedule_row);

        // The pickers appear exactly when the times they edit are the ones in
        // force — which is `Custom` always, and `Sunset to Sunrise` only where
        // it has no sun to follow and has fallen back to them. Showing them
        // under a working solar schedule would offer edits that change nothing.
        if self.uses_typed_times() {
            schedule = schedule
                .add(widget::settings::item(
                    fl!("schedule-from"),
                    self.time_picker(Bound::Sunset, self.settings.sunset_minutes),
                ))
                .add(widget::settings::item(
                    fl!("schedule-to"),
                    self.time_picker(Bound::Sunrise, self.settings.sunrise_minutes),
                ));
        }

        let mut sections: Vec<Element<'_, Message>> =
            vec![widget::text::title2(fl!("settings-title")).into()];
        // Above the settings proper, because it is a thing to do rather than a
        // thing to configure — and absent entirely on any install that doesn't
        // need it, which is every `.deb` and every flatpak already set up.
        sections.extend(self.host_setup_row());
        sections.extend(self.no_scheduler_banner());
        sections.push(night_light.into());

        sections.push(schedule.into());
        // After the schedule, because it is about what keeps that schedule
        // running — but in a section of its own, since it configures this app's
        // own lifetime rather than anything about the times above it.
        sections.extend(self.background_section());

        let content = widget::settings::view_column(sections).width(Length::Fill);

        // `max_width` and `center_x(Fill)` must be on separate containers:
        // applying both to the same container caps its own resolved width at
        // 600, leaving it pinned to the top-left instead of centered. The
        // inner container caps the content at 600px; the outer one centers
        // that box within the full window width.
        let constrained = widget::container(content).max_width(600.0);

        let centered = widget::container(constrained)
            .padding(20)
            .center_x(Length::Fill);

        // Wrap in a vertical scrollable so a short window scrolls instead of
        // compressing the rows. Filling the height makes the scrollable
        // viewport track the window size.
        widget::scrollable(centered)
            .width(Length::Fill)
            .height(Length::Fill)
            .into()
    }
}

impl SettingsWindow {
    /// Whether the on/off toggle takes clicks.
    ///
    /// Not while a picked schedule waits on the setup's password prompt. The
    /// window shows that schedule before it is stored, and a toggle is judged
    /// against the schedule it sees, so a click then would store an override
    /// meant for a schedule that a dismissed prompt takes back.
    fn toggle_allowed(&self) -> bool {
        self.schedule_revert.is_none()
    }

    /// Starts the one-time host setup.
    ///
    /// `schedule_revert` carries the schedule to fall back to when the setup was
    /// asked for by picking one, so a dismissed prompt doesn't leave a schedule
    /// standing that has no way to act on itself.
    ///
    /// The setup blocks on a polkit password dialog, so it runs on a thread of
    /// its own and reports back through a channel the runtime can await. Doing
    /// it inline would freeze the window for as long as the prompt was up.
    fn start_host_setup(&mut self, schedule_revert: Option<Schedule>) -> Task<Message> {
        self.setup_busy = true;
        self.setup_error = None;
        self.schedule_revert = schedule_revert;

        let (sender, receiver) = cosmic::iced::futures::channel::oneshot::channel();
        std::thread::spawn(move || {
            let _ = sender.send(backend::run_host_setup());
        });
        cosmic::task::future(async move {
            Message::HostSetupFinished(
                receiver
                    .await
                    .unwrap_or_else(|_| Err("the setup did not report back".to_string())),
            )
        })
    }

    /// The one-time host setup offer, or `None` when there is nothing to offer.
    ///
    /// Deliberately not a wizard and not modal. The first change asks for the
    /// permission on its own, so gating startup on it would put a chore in front
    /// of a night light for nothing; this row is the way back for a user who
    /// dismissed that prompt. It is kept to two short lines — what the permission
    /// is for, and what skipping it costs — and it disappears on its own once the
    /// setup has taken.
    ///
    /// Its existence is derived from the backend's view of the host, never
    /// stored, so there is no "already dismissed" flag to go stale — and it comes
    /// back correctly if the helper is ever removed.
    fn host_setup_row(&self) -> Option<Element<'_, Message>> {
        // Says *why* the password is being asked for, because the place the
        // question actually gets asked cannot. pkexec picks its wording from the
        // program's path, and a flatpak's path carries the commit hash, so no
        // polkit action can be written to match it. See
        // docs/flatpak-design.md. This row is the only place the reason fits.
        //
        // Worded as an update for a helper that is only outdated, and for
        // anyone coming from before 0.7.0, whose old helper this one cannot use
        // but who did a setup once already.
        let update = match self.setup {
            backend::HostSetup::Ready => return None,
            backend::HostSetup::Needed => backend::setup_is_update(),
            backend::HostSetup::Outdated => true,
        };
        let (title, description, action) = if update {
            (
                fl!("setup-update-title"),
                fl!("setup-update-description"),
                fl!("setup-action-update"),
            )
        } else {
            (
                fl!("setup-title"),
                fl!("setup-description"),
                fl!("setup-action"),
            )
        };

        // No `on_press` while busy, which is what makes the button inert — the
        // prompt is a separate process and clicking again would stack another.
        let button = if self.setup_busy {
            widget::button::standard(fl!("setup-working"))
        } else {
            widget::button::suggested(action).on_press(Message::RunHostSetup)
        };

        let description = match &self.setup_error {
            Some(error) => format!(
                "{description}\n\n{}",
                fl!("action-failed", error = error.as_str())
            ),
            None => description,
        };

        Some(
            widget::settings::section()
                .add(
                    widget::settings::item::builder(title)
                        .description(description)
                        .control(button),
                )
                .into(),
        )
    }

    /// Whether a schedule is set that nothing will be around to act on.
    ///
    /// All three have to hold. `Manual` is excluded because it has no schedule to
    /// miss — someone driving the toggle by hand has nothing wrong with their
    /// setup, and telling them otherwise would be a notice they can never clear.
    /// An unreadable panel config counts as the applet being present, per
    /// [`config::applet_on_panel`].
    fn no_scheduler(&self) -> bool {
        self.settings.schedule != Schedule::Manual
            && !self.applet_present.unwrap_or(true)
            && !self.autostart
    }

    /// The banner shown when the schedule has nobody to run it, or `None`.
    ///
    /// This is the case the app used to fail silently: with the applet off the
    /// panel, the schedule advances only while this window is open, so closing it
    /// leaves the screen stuck at whatever it was and the next sunset never
    /// arrives. Nothing on screen said so.
    ///
    /// Deliberately not dismissible, because every state that shows it has two
    /// one-click ways out and both of them make it disappear for good. A dismiss
    /// button would only offer a way to keep the broken setup *and* hide the
    /// explanation for it.
    fn no_scheduler_banner(&self) -> Option<Element<'_, Message>> {
        if !self.no_scheduler() {
            return None;
        }

        let actions = widget::Row::new()
            .spacing(8)
            .align_y(Alignment::Center)
            .push(
                widget::button::suggested(fl!("banner-add-to-panel")).on_press(Message::AddToPanel),
            )
            .push(
                widget::button::standard(fl!("background-toggle"))
                    .on_press(Message::SetAutostart(true)),
            );

        Some(
            widget::settings::section()
                .add(
                    widget::settings::item::builder(fl!("banner-title"))
                        .description(fl!("banner-description"))
                        .control(actions),
                )
                .into(),
        )
    }

    /// Turns background running off once the applet is back on the panel to do
    /// the job, so the setting retires itself instead of sitting there explaining
    /// that it is redundant.
    ///
    /// Only on a confident `Some(true)`. A `None` means we could not read the
    /// panel's config, and switching off the only thing keeping the schedule on a
    /// guess is the one outcome here worth genuinely avoiding — everywhere else
    /// an unknown costs the user a visible row, but here it would cost them the
    /// schedule.
    ///
    /// Nothing is lost by doing this without asking, because there is no way to
    /// ask for the state it removes: the row is reachable only while the applet is
    /// absent, so "both at once" was never something a user could choose. What it
    /// removes is a leftover from before they added the applet.
    fn retire_redundant_background(&mut self) {
        if self.applet_present != Some(true) || !self.autostart {
            return;
        }

        match autostart::set_enabled(false) {
            Ok(()) => {
                self.autostart_error = None;
                println!(
                    "cosmic-ext-nightlight: the applet is on the panel, so background running \
                     is no longer needed and has been turned off"
                );
            }
            // Leaves the row on screen, still saying it is not needed, now with
            // the reason it is still there. Retried on each tick.
            Err(err) => self.autostart_error = Some(err),
        }
        self.autostart = autostart::is_enabled();
    }

    /// The Background section, or `None` when it has nothing to say.
    ///
    /// Visible when it is actionable *or when it is on*. That second half is the
    /// safety net against the bug [`crate::migrate`] cleans up after: a plain
    /// hide-when-applet-present rule would take the only control over a daemon
    /// that still starts every login, leaving it running with nowhere to switch it
    /// off. Nothing here ever hides a background process that is still enabled.
    ///
    /// In the ordinary case that net is never reached, because
    /// [`retire_redundant_background`](Self::retire_redundant_background) has
    /// already turned the setting off by the time the applet is seen — the row
    /// goes away rather than lingering to say it is unnecessary. What is left
    /// visible is the case where turning it off *failed*, which is worth a row.
    ///
    /// Called "Run in Background" rather than "Start on login" because that is
    /// what it does: it starts a background process immediately and arranges for
    /// one at each login. The old name described only the half that happens
    /// tomorrow, which is exactly the half a user turning it on today is not
    /// asking for.
    fn background_section(&self) -> Option<Element<'_, Message>> {
        if self.applet_present.unwrap_or(true) && !self.autostart {
            return None;
        }

        // Keyed to a confident `Some(true)`, not to the fail-open reading used
        // just above. Telling someone the applet has them covered has to be
        // grounded in having actually seen it; the worst version of this row is
        // one that talks a user out of a scheduler they still need.
        let description = if self.applet_present == Some(true) {
            fl!("background-description-redundant")
        } else {
            fl!("background-description")
        };

        let description = match &self.autostart_error {
            Some(error) => format!(
                "{description}\n\n{}",
                fl!("action-failed", error = error.as_str())
            ),
            None => description,
        };

        Some(
            widget::settings::section()
                .title(fl!("background"))
                .add(
                    widget::settings::item::builder(fl!("background-toggle"))
                        .description(description)
                        .control(widget::toggler(self.autostart).on_toggle(Message::SetAutostart)),
                )
                .into(),
        )
    }

    /// Opens a page of COSMIC Settings in front of everything else.
    ///
    /// Wayland gives no app the power to raise another's window. What it has
    /// instead is an activation token: we ask the compositor for one on behalf of
    /// our window, which it grants because the user just clicked in it, and the
    /// program we launch hands it back to be let to the front. Launched without
    /// one, an already-open COSMIC Settings switches to the page but stays behind
    /// whatever was above it. libcosmic forwards `XDG_ACTIVATION_TOKEN` to the
    /// running instance, so setting it on the launch is all that takes.
    ///
    /// No token (an older compositor, or one that refuses) still launches, just
    /// without the raise.
    fn open_cosmic_settings(&self, page: &'static [&'static [&'static str]]) -> Task<Message> {
        cosmic::iced::platform_specific::shell::commands::activation::request_token(
            // The app being activated, which the token is for, not us.
            Some("com.system76.CosmicSettings".to_string()),
            self.core.main_window_id(),
        )
        .map(move |token| cosmic::Action::App(Message::LaunchCosmicSettings { page, token }))
    }

    /// Adds the keyboard shortcut row, laid out like a shortcut in COSMIC
    /// Settings: before there is one, an Add button; after, the key on the right
    /// with a chevron, and the whole row opens COSMIC Settings, which is where it
    /// is changed or removed. Choosing a key is left to COSMIC Settings, which
    /// already does that well. Left out when the shortcut config can't be read,
    /// since nothing could be offered safely.
    fn with_shortcut_row<'a>(
        &'a self,
        section: widget::settings::Section<'a, Message>,
    ) -> widget::settings::Section<'a, Message> {
        let description = match &self.shortcut_error {
            Some(error) => format!(
                "{}\n\n{}",
                fl!("shortcut-description"),
                fl!("action-failed", error = error.as_str())
            ),
            None => fl!("shortcut-description"),
        };
        let row = widget::settings::item::builder(fl!("shortcut")).description(description);

        match &self.shortcut {
            shortcut::State::Unavailable => section,
            shortcut::State::Unbound => section.add(row.control(
                widget::button::standard(fl!("shortcut-add")).on_press(Message::AddShortcut),
            )),
            shortcut::State::Bound(keys) => section.add(
                widget::list::button(
                    row.control(
                        widget::Row::new()
                            .spacing(8)
                            .align_y(Alignment::Center)
                            .push(widget::text::body(keys.clone()))
                            .push(widget::icon::from_name("go-next-symbolic").size(16)),
                    ),
                )
                .on_press(Message::OpenKeyboardSettings),
            ),
        }
    }

    /// Stores the temperature slider's position and puts it on the screen, at
    /// the end of a drag or once a scroll or key step has settled.
    fn commit_temperature(&mut self) {
        self.temperature_dragging = false;
        self.settings.temperature = self.temperature as u32;
        config::store_temperature(&self.config, self.settings.temperature);
        self.apply_if_tinted();
    }

    /// The brightness slider's twin of [`Self::commit_temperature`].
    fn commit_brightness(&mut self) {
        self.brightness_dragging = false;
        self.settings.brightness = self.brightness as f64;
        config::store_brightness(&self.config, self.settings.brightness);
        self.apply_if_tinted();
    }

    /// Pushes the current temperature and brightness to the screen, but only if a
    /// tint is up: with the night light off the screen shows a neutral ramp, which
    /// neither setting affects, so there is nothing to apply.
    fn apply_if_tinted(&self) {
        if self.settings.tint_on() {
            backend::apply_in_background(
                Some(self.settings.temperature),
                self.settings.brightness as f32,
            );
        }
    }

    /// Shows the sliders' live positions on the screen while one is dragged, but
    /// only if a tint is up, for the same reason as [`Self::apply_if_tinted`].
    fn preview_if_tinted(&self) {
        if self.settings.tint_on() {
            backend::preview_in_background(self.temperature as u32, self.brightness);
        }
    }

    /// Expires a manual override the schedule has caught up to, then puts the
    /// schedule's current verdict on the screen unless it is already showing it —
    /// so setting a schedule here takes effect straight away whether or not the
    /// daemon is running. See the applet's equivalent.
    ///
    /// Belongs on the tick and nowhere else, for the reason spelled out on the
    /// applet's `reconcile`: both steps persist what they decide, and a config
    /// write wakes every watcher, so deciding in response to a config change
    /// answers a write with a write. [`show_current`](Self::show_current) is the
    /// half that is safe to run on a change.
    fn reconcile(&mut self) {
        // Not while a setup is in flight: `ScheduleSelected` shows the chosen
        // schedule for as long as the password prompt is up without persisting
        // it, and parking it here would blank the dropdown under the user while
        // they were still answering for it. `HostSetupFinished` settles that
        // choice either way, and the next tick picks up from there.
        //
        // The override waits too. It would be judged against the schedule on
        // show rather than the one stored: picking a schedule at night with the
        // tint on manually would store `Auto` beside a stored `Manual`, which
        // clears the screen, and dismissing the prompt would leave it cleared.
        if !self.setup_busy {
            backend::defer_without_setup(&self.config, &mut self.settings);
            config::expire_override(&self.config, &mut self.settings);
        }
        self.show_current();
    }

    /// Re-reads the stored settings, so a snapshot that has drifted from the
    /// store is corrected instead of fought over. See [`config::resync`] for
    /// what drift costs and why the tick can't just trust the watcher.
    ///
    /// Skipped while a setup is in flight, for the same reason the deferral in
    /// [`reconcile`](Self::reconcile) is: `ScheduleSelected` shows the chosen
    /// schedule without persisting it until the setup lands, so re-reading would
    /// blank the dropdown under the user while the password prompt was still up.
    ///
    /// The slider positions follow only when they are not being dragged, exactly
    /// as they do for an incoming config change — a drag owns its handle until
    /// it is released.
    fn resync(&mut self) {
        if self.setup_busy {
            return;
        }

        config::resync(&self.config, &mut self.settings);

        if !self.temperature_dragging {
            self.temperature = self.settings.temperature as f32;
        }
        if !self.brightness_dragging {
            self.brightness = self.settings.brightness as f32;
        }
    }

    /// Puts the settings as they stand on the screen. Decides nothing and writes
    /// nothing, so it is safe to run on every config change — which is where the
    /// window picks up a toggle flipped from the applet.
    fn show_current(&self) {
        backend::reconcile_in_background(
            self.settings.tint_on().then_some(self.settings.temperature),
            self.settings.brightness as f32,
        );
    }

    /// Builds the hour/minute (plus AM/PM) dropdowns that pick one end of the
    /// schedule to the minute.
    ///
    /// Minutes get their own 60-entry dropdown rather than being folded into the
    /// hour list, which would otherwise be 1440 entries long to scroll through.
    fn time_picker(&self, bound: Bound, minutes: u32) -> Element<'_, Message> {
        let (hour, minute) = config::split_time(minutes);

        let hour_index = if self.military {
            hour as usize
        } else {
            (hour % 12) as usize
        };

        let mut picker = widget::Row::new()
            .spacing(cosmic::theme::spacing().space_xxs)
            .align_y(Alignment::Center)
            .push(
                widget::dropdown(&self.hour_labels, Some(hour_index), move |index| {
                    Message::TimeSelected(bound, TimePart::Hour(index))
                })
                .width(Length::Fixed(TIME_PART_WIDTH)),
            )
            .push(
                widget::dropdown(&self.minute_labels, Some(minute as usize), move |index| {
                    Message::TimeSelected(bound, TimePart::Minute(index))
                })
                .width(Length::Fixed(TIME_PART_WIDTH)),
            );

        if !self.military {
            picker = picker.push(
                widget::dropdown(
                    &self.meridiem_labels,
                    Some(usize::from(hour >= 12)),
                    move |index| Message::TimeSelected(bound, TimePart::Meridiem(index)),
                )
                .width(Length::Fixed(TIME_PART_WIDTH)),
            );
        }

        picker.into()
    }

    /// Folds a single dropdown selection back into a minutes-since-midnight
    /// time, leaving the parts the user didn't touch alone.
    fn edit_time(&self, current: u32, part: TimePart) -> u32 {
        let (hour, minute) = config::split_time(current);

        match part {
            TimePart::Hour(index) => {
                let hour = if self.military {
                    index as u32
                } else {
                    to_hour24(index as u32, hour >= 12)
                };
                config::compose_time(hour, minute)
            }
            TimePart::Minute(index) => config::compose_time(hour, index as u32),
            TimePart::Meridiem(index) => {
                config::compose_time(to_hour24(hour % 12, index == 1), minute)
            }
        }
    }

    /// The temperature slider, plus the captions that say which way is warmer.
    ///
    /// The track runs in warmth rather than Kelvin — see [`config::MAX_WARMTH`]
    /// for why — so the Kelvin in the row's label is a readout of where the
    /// handle sits, not the quantity being dragged. The captions are what carry
    /// the direction: a bare "5300K" is exact and still says nothing about
    /// which end is the orange one.
    fn temperature_slider(&self) -> Element<'_, Message> {
        let slider = widget::slider(
            0.0..=config::MAX_WARMTH,
            config::warmth_of(self.temperature),
            |warmth| Message::TemperatureChanged(config::kelvin_of(warmth)),
        )
        .step(50.0_f32)
        .on_release(Message::TemperatureCommitted);

        let (less, more) = config::warmth_ends();
        // The left caption takes the slack rather than a spacer sitting between
        // the two, which keeps the right one pinned to the track's end.
        let ends = widget::Row::new()
            .push(widget::text::caption(less).width(Length::Fill))
            .push(widget::text::caption(more));

        widget::Column::new()
            .spacing(2)
            .width(Length::Fixed(SLIDER_WIDTH))
            .push(slider)
            .push(ends)
            .into()
    }

    /// Whether the times in the pickers are the ones actually in force.
    ///
    /// True for `Custom`, and for `Solar` only when it has fallen back to them —
    /// no location to compute from, or a latitude with no sunrise today.
    fn uses_typed_times(&self) -> bool {
        match self.settings.schedule {
            Schedule::Manual => false,
            Schedule::Custom => true,
            Schedule::Solar => solar::today().is_none(),
        }
    }

    /// One line under the schedule dropdown describing the window in force, so
    /// the effect of a minute-precise edit — or of today's sun — is visible
    /// without opening the pickers. `None` when nothing is scheduled.
    fn schedule_summary(&self) -> Option<String> {
        let (sunset, sunrise) = self.settings.window()?;
        let from = config::format_time(sunset, self.military);
        let to = config::format_time(sunrise, self.military);

        // A working solar schedule needs no more explaining than a custom one:
        // the dropdown above already says it follows the sun, so the line's job
        // is only to show what that works out to today. Saying so again ran the
        // caption onto a second line for nothing.
        //
        // The two fallbacks do need words, and they name the cause rather than
        // just the symptom: the pickers appear alongside them, and without a
        // reason their turning up under "Sunset to Sunrise" reads as a bug.
        if self.settings.schedule == Schedule::Solar && solar::today().is_none() {
            return Some(match solar::have_location() {
                true => fl!("schedule-no-sunset"),
                false => fl!("schedule-no-location"),
            });
        }

        if sunset == sunrise {
            return Some(fl!("schedule-summary-all-day", from = from.as_str()));
        }

        Some(fl!(
            "schedule-summary-window",
            from = from.as_str(),
            to = to.as_str()
        ))
    }
}

/// Labels for the hour dropdown: `00`–`23` on a 24-hour clock, or the 12-hour
/// positions `12, 1, …, 11` so that index `0` reads as "12".
fn hour_labels(military: bool) -> Vec<String> {
    if military {
        (0..24).map(|hour| format!("{hour:02}")).collect()
    } else {
        (0..12)
            .map(|index| if index == 0 { 12 } else { index }.to_string())
            .collect()
    }
}

/// Combines a 12-hour clock position (`0` = "12", `1..=11`) and AM/PM into a
/// 24-hour hour.
fn to_hour24(index: u32, pm: bool) -> u32 {
    (index % 12) + if pm { 12 } else { 0 }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn twelve_hour_positions_map_to_the_right_hour() {
        assert_eq!(to_hour24(0, false), 0, "12AM");
        assert_eq!(to_hour24(0, true), 12, "12PM");
        assert_eq!(to_hour24(9, false), 9, "9AM");
        assert_eq!(to_hour24(9, true), 21, "9PM");
        assert_eq!(to_hour24(11, true), 23, "11PM");
    }

    /// Every hour must survive being shown in a 12-hour picker and read back.
    #[test]
    fn twelve_hour_positions_round_trip() {
        for hour in 0..24 {
            let index = hour % 12;
            assert_eq!(to_hour24(index, hour >= 12), hour, "hour {hour}");
        }
    }

    #[test]
    fn hour_labels_cover_both_clock_modes() {
        assert_eq!(hour_labels(true).first().map(String::as_str), Some("00"));
        assert_eq!(hour_labels(true).len(), 24);
        assert_eq!(hour_labels(false).first().map(String::as_str), Some("12"));
        assert_eq!(hour_labels(false).last().map(String::as_str), Some("11"));
        assert_eq!(hour_labels(false).len(), 12);
    }
}
