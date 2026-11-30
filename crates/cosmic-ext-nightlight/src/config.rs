// SPDX-License-Identifier: MPL-2.0

//! Persistent settings shared by every run mode (applet, settings window,
//! daemon). They are stored through libcosmic's `cosmic_config` so the three
//! processes — all running as the same user — read and write the same state at
//! `~/.config/cosmic/io.github.cosmic_ext_nightlight/v1/<key>`.
//!
//! Reads fall back to [`Settings::default`] when a key is missing or the config
//! directory is unavailable; writes are best-effort (a missing config handle
//! just means nothing is persisted).

use chrono::{Local, Timelike};
use cosmic::cosmic_config::{Config, ConfigGet, ConfigSet};

use crate::fl;
use crate::solar;

/// Config namespace; also the applet's application/desktop id. Every run mode
/// shares this namespace, so it is what [`handler`] opens regardless of which
/// one is running.
pub const APP_ID: &str = "io.github.cosmic_ext_nightlight";

/// [`APP_ID`] before 0.7.0. It lacked the `ext` that marks an app as not being
/// part of COSMIC itself, so it read as the app calling itself "COSMIC Night
/// Light".
///
/// Everything a user's system still files under this name is carried over at
/// startup by [`crate::migrate`]: the settings, the panel entry, a dock pin, the
/// keyboard shortcut and the autostart entry.
pub const OLD_APP_ID: &str = "io.github.cosmic_nightlight";

/// The settings window's own application id, which is the desktop id of
/// `io.github.cosmic_ext_nightlight.Settings.desktop`.
///
/// It must differ from [`APP_ID`]: a dock or task switcher identifies a window by
/// the id it reports and then looks for the desktop entry of the same name to get
/// a name and an icon for it. Under [`APP_ID`] that search lands on the *applet's*
/// entry, which is `NoDisplay=true` — deliberately, since launching a panel applet
/// outside the panel does nothing — and an entry hidden from the launcher is
/// skipped, leaving the window with no entry and so no icon at all.
///
/// This is only the window's identity. The config namespace stays [`APP_ID`] for
/// every run mode, so the applet and the settings window still read and write the
/// same settings.
pub const SETTINGS_APP_ID: &str = "io.github.cosmic_ext_nightlight.Settings";

/// [`SETTINGS_APP_ID`] before 0.7.0, which is what a dock pin made back then
/// still names.
pub const OLD_SETTINGS_APP_ID: &str = "io.github.cosmic_nightlight.settings";

/// Bumped if the on-disk schema ever changes incompatibly.
pub const CONFIG_VERSION: u64 = 1;

const KEY_OVERRIDE: &str = "override";
const KEY_TEMPERATURE: &str = "temperature";
const KEY_BRIGHTNESS: &str = "brightness";
const KEY_SCHEDULE: &str = "schedule";
const KEY_DEFERRED_SCHEDULE: &str = "deferred_schedule";
const KEY_SUNRISE_MINUTES: &str = "sunrise_minutes";
const KEY_SUNSET_MINUTES: &str = "sunset_minutes";

/// Schedule times used to be whole hours (`sunrise_hour`/`sunset_hour`). These
/// keys are still *read* — as a fallback when the minute-precision key is
/// missing — so upgrading keeps an existing schedule, but they are never
/// written again.
const LEGACY_KEY_SUNRISE_HOUR: &str = "sunrise_hour";
const LEGACY_KEY_SUNSET_HOUR: &str = "sunset_hour";

/// Schedule times are stored as minutes since local midnight, so the valid
/// range is `0..MINUTES_PER_DAY`.
pub const MINUTES_PER_DAY: u32 = 24 * 60;

/// How the night tint is driven.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Schedule {
    /// Tint follows the manual on/off toggle only.
    Manual,
    /// Tint follows the real sun where the machine is — see [`crate::solar`].
    Solar,
    /// Tint follows a window the user typed in, the same every day.
    Custom,
}

impl Schedule {
    pub const ALL: [Schedule; 3] = [Schedule::Manual, Schedule::Solar, Schedule::Custom];

    /// Index into [`Schedule::ALL`], for the settings dropdown.
    pub fn index(self) -> usize {
        Self::ALL.iter().position(|s| *s == self).unwrap_or(0)
    }

    fn as_key(self) -> &'static str {
        match self {
            Schedule::Manual => "manual",
            Schedule::Solar => "solar",
            Schedule::Custom => "custom",
        }
    }

    fn from_key(key: &str) -> Self {
        match key {
            "solar" => Schedule::Solar,
            // `"sunset"` is what the one scheduled mode was stored as before
            // there were two of them. It named itself after sunset but ran off
            // hand-typed times, which is exactly what `Custom` is now — so it
            // has to read as `Custom`, not as the mode that inherited the name.
            // Reading it wrong would silently move every existing schedule onto
            // the real sun and abandon the times its owner set.
            "custom" | "sunset" => Schedule::Custom,
            _ => Schedule::Manual,
        }
    }
}

/// Manual override of the current scheduled tint state.
///
/// `Auto` follows the schedule. `On`/`Off` force the tint regardless of the
/// schedule (e.g. warm the screen at noon); [`expire_override`] clears it back to
/// `Auto` once the schedule next agrees with it, so a manual choice lasts only
/// until the next sunset/sunrise transition.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Override {
    Auto,
    On,
    Off,
}

impl Override {
    fn as_key(self) -> &'static str {
        match self {
            Override::Auto => "auto",
            Override::On => "on",
            Override::Off => "off",
        }
    }

    fn from_key(key: &str) -> Self {
        match key {
            "on" => Override::On,
            "off" => Override::Off,
            _ => Override::Auto,
        }
    }
}

/// A snapshot of all persisted settings.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Settings {
    pub tint_override: Override,
    pub temperature: u32,
    pub brightness: f64,
    pub schedule: Schedule,
    /// A schedule parked because the host setup it depends on is not in place,
    /// waiting to be restored once it is. `None` when nothing is parked. See
    /// `backend::defer_without_setup`.
    pub deferred_schedule: Option<Schedule>,
    /// When the tint turns off, as minutes since local midnight.
    pub sunrise_minutes: u32,
    /// When the tint turns on, as minutes since local midnight.
    pub sunset_minutes: u32,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            tint_override: Override::Auto,
            temperature: 4500,
            brightness: 1.0,
            schedule: Schedule::Manual,
            deferred_schedule: None,
            sunrise_minutes: 6 * 60,
            sunset_minutes: 18 * 60,
        }
    }
}

impl Settings {
    /// Reads every key from the store, falling back to defaults.
    pub fn load() -> Self {
        let handler = handler();
        Self::load_from(&handler)
    }

    /// Reads every key from an already-opened handle, falling back to defaults.
    pub fn load_from(handler: &Option<Config>) -> Self {
        let mut settings = Settings::default();
        let Some(config) = handler else {
            return settings;
        };

        if let Ok(v) = config.get::<String>(KEY_OVERRIDE) {
            settings.tint_override = Override::from_key(&v);
        }
        if let Ok(v) = config.get::<u32>(KEY_TEMPERATURE) {
            settings.temperature = v;
        }
        if let Ok(v) = config.get::<f64>(KEY_BRIGHTNESS) {
            // Held to the slider's range, so a hand-edited or damaged value
            // cannot black out the screen. NaN keeps the default.
            if v.is_finite() {
                settings.brightness = v.clamp(MIN_BRIGHTNESS, 1.0);
            }
        }
        if let Ok(v) = config.get::<String>(KEY_SCHEDULE) {
            settings.schedule = Schedule::from_key(&v);
        }
        if let Ok(v) = config.get::<String>(KEY_DEFERRED_SCHEDULE) {
            // `Manual` is the "nothing parked" value: it needs no setup, so
            // parking it would be a no-op. That also makes an unset or
            // unrecognized key read as `None` for free.
            let parked = Schedule::from_key(&v);
            settings.deferred_schedule = (parked != Schedule::Manual).then_some(parked);
        }
        if let Some(v) = read_time_of_day(config, KEY_SUNRISE_MINUTES, LEGACY_KEY_SUNRISE_HOUR) {
            settings.sunrise_minutes = v;
        }
        if let Some(v) = read_time_of_day(config, KEY_SUNSET_MINUTES, LEGACY_KEY_SUNSET_HOUR) {
            settings.sunset_minutes = v;
        }

        settings
    }

    /// The `(sunset, sunrise)` window the schedule is working to right now, as
    /// minutes since local midnight, or `None` when nothing is scheduled.
    ///
    /// This is the one place the two scheduled modes differ, so every caller
    /// that wants to know *when* — the tint decision, the status line, the
    /// settings summary — goes through here rather than reading the stored
    /// times, which are only half the answer once [`Schedule::Solar`] exists.
    pub fn window(&self) -> Option<(u32, u32)> {
        let typed = (self.sunset_minutes, self.sunrise_minutes);
        match self.schedule {
            Schedule::Manual => None,
            Schedule::Custom => Some(typed),
            // No location to compute from, or a latitude where the sun doesn't
            // rise or set today. Falling back to the typed window keeps a
            // schedule the user asked for doing *something* — the alternative is
            // a mode that silently never fires. The settings window says which
            // of the two is happening, and offers the pickers to edit.
            Schedule::Solar => Some(
                solar::today()
                    .map(|sun| (sun.sunset_minutes, sun.sunrise_minutes))
                    .unwrap_or(typed),
            ),
        }
    }

    /// Whether the *schedule alone* (ignoring any manual override) wants the
    /// tint on at `minute_of_day`, in minutes since midnight. Manual mode has no
    /// time schedule, so its baseline is always off; the tint there is driven
    /// purely by the override.
    fn schedule_wants_tint_at(&self, minute_of_day: u32) -> bool {
        match self.window() {
            Some((sunset, sunrise)) => is_night_at(minute_of_day, sunrise, sunset),
            None => false,
        }
    }

    /// Whether the tint should be on right now, accounting for the override.
    ///
    /// This depends on the wall clock, so callers must recompute it as time
    /// passes rather than caching it — otherwise a UI built at night keeps
    /// claiming the tint is on well into the next day.
    pub fn tint_on(&self) -> bool {
        self.tint_on_at(now_minute_of_day())
    }

    /// [`Settings::tint_on`] for an arbitrary time of day.
    fn tint_on_at(&self, minute_of_day: u32) -> bool {
        match self.tint_override {
            Override::Auto => self.schedule_wants_tint_at(minute_of_day),
            Override::On => true,
            Override::Off => false,
        }
    }

    /// How far the schedule alone has warmed the screen at `minute_of_day`,
    /// from `0.0` (clear) to `1.0` (the full tint). See [`scheduled_warmth`].
    fn schedule_warmth_at(&self, minute_of_day: u32, fades: bool) -> f64 {
        match self.window() {
            Some((sunset, sunrise)) => scheduled_warmth(minute_of_day, sunset, sunrise, fades),
            None => 0.0,
        }
    }

    /// Whether the schedule is still fading the tint in after sunset.
    fn warming_at(&self, minute_of_day: u32, fades: bool) -> bool {
        match self.window() {
            Some((sunset, sunrise)) => warming(minute_of_day, sunset, sunrise, fades),
            None => false,
        }
    }

    /// Whether this schedule fades on this machine. See [`fades_for`].
    fn fades(&self) -> bool {
        fades_for(self.schedule, !flickers())
    }

    /// What the screen should show right now: the temperature, or `None` for
    /// clear, and the brightness to show it at.
    ///
    /// This is [`Settings::tint_on`] plus the fade. Every path that puts the
    /// settings on the screen goes through here, and so does the check for a
    /// request the settings have moved on from, so they all agree on the same
    /// in-between step while the schedule is fading.
    pub fn target(&self) -> (Option<u32>, f32) {
        self.target_at(now_minute_of_day(), self.fades())
    }

    /// [`Settings::target`] for an arbitrary time of day.
    fn target_at(&self, minute_of_day: u32, fades: bool) -> (Option<u32>, f32) {
        let brightness = self.brightness;
        let full = (Some(self.temperature), brightness as f32);
        match self.tint_override {
            Override::On => full,
            Override::Off => (None, brightness as f32),
            Override::Auto => {
                let warmth = self.schedule_warmth_at(minute_of_day, fades);
                if warmth >= 1.0 {
                    full
                } else {
                    blend(self.temperature, brightness, warmth)
                }
            }
        }
    }

    /// The override that puts the tint `on` (or off) right now.
    ///
    /// Read relative to what the schedule wants: asking for what the schedule
    /// would do anyway just follows it (`Auto`), while asking against it sets a
    /// manual override that lasts until the next sunset/sunrise transition. The
    /// applet, the settings window and `--toggle` all decide through this, so a
    /// flip means the same thing wherever it came from.
    pub fn override_for(&self, on: bool) -> Override {
        let minute = now_minute_of_day();
        let fades = self.fades();
        override_for_at(
            on,
            self.schedule_wants_tint_at(minute),
            self.warming_at(minute, fades),
        )
    }

    /// Whether the schedule has caught up to the manual override — the override
    /// now asks for what the schedule would anyway, so it has served its purpose
    /// and should lapse. `Auto` is never "caught up": there is nothing to expire.
    ///
    /// Forced on waits for the fade after sunset to finish. Lapsing at sunset
    /// itself would hand the screen to a schedule that starts out clear, and
    /// the tint the user asked for would vanish and then fade back in.
    fn override_caught_up_at(&self, minute_of_day: u32, fades: bool) -> bool {
        let want = self.schedule_wants_tint_at(minute_of_day);
        match self.tint_override {
            Override::On => want && !self.warming_at(minute_of_day, fades),
            Override::Off => !want,
            Override::Auto => false,
        }
    }

    /// The override to carry over when switching to `schedule`, keeping the
    /// screen as it is when turning the schedule off.
    ///
    /// Under a schedule, being on at night is stored as [`Override::Auto`] rather
    /// than [`Override::On`] (even if the user just flipped the toggle on).
    /// Switching straight to [`Schedule::Manual`] with that `Auto` still stored
    /// would immediately clear the screen because manual mode has no window of its
    /// own. Converting the current on/off state into manual mode's representation
    /// (`On` if tinted, `Auto` if clear) keeps turning the schedule off from
    /// acting as an unexpected toggle.
    ///
    /// Switching *to* a scheduled mode leaves the override alone, so `Auto` hands
    /// control to the new schedule and an explicit `On`/`Off` keeps holding until
    /// the schedule catches up to it.
    fn override_for_schedule_at(&self, schedule: Schedule, minute_of_day: u32) -> Override {
        match schedule {
            Schedule::Manual => override_for_at(self.tint_on_at(minute_of_day), false, false),
            Schedule::Solar | Schedule::Custom => self.tint_override,
        }
    }
}

/// [`Settings::override_for`] given what the schedule wants, so it can be
/// tested without the clock.
///
/// Turning the tint on while the schedule is still fading it in sets
/// [`Override::On`], even though the schedule already counts as on. Handing it
/// back to the schedule there would answer the click with a screen that is
/// barely tinted, if at all. The override then lapses once the fade is done.
fn override_for_at(on: bool, schedule_wants: bool, warming: bool) -> Override {
    if on {
        if schedule_wants && !warming {
            Override::Auto
        } else {
            Override::On
        }
    } else if schedule_wants {
        Override::Off
    } else {
        Override::Auto
    }
}

/// How long the schedule takes to fade the tint in after sunset, and to fade it
/// out before sunrise, in minutes.
///
/// An hour is about how long it takes to get dark after sunset. It also hides
/// most of the error in the sunset time. That comes from the time zone rather
/// than the user's real location, and in a wide zone it can be off by half an
/// hour or more (see [`crate::solar`]). Starting slowly at a sunset that is too
/// early means hardly anything shows until the real one.
pub const FADE_MINUTES: u32 = 60;

/// Whether `schedule` fades the tint in and out, rather than switching it at
/// the boundary, on a machine where `can_fade`.
///
/// Only [`Schedule::Solar`] fades. Sunset is a moment in a slow change from
/// light to dark, and the fade follows that. A custom schedule is a time the
/// user picked, so the tint is all there at that time.
///
/// Not where every change blinks the screen ([`flickers`]): a fade there would
/// be a blink a minute for an hour, twice a day. Those machines keep the single
/// switch at sunset and sunrise. The flag is only learned from a change, so the
/// first fade on such a machine can blink twice before it is known.
fn fades_for(schedule: Schedule, can_fade: bool) -> bool {
    can_fade && schedule == Schedule::Solar
}

/// Where `minute_of_day` sits in the night window `[sunset, sunrise)`:
/// minutes since it opened and minutes until it closes. `None` outside it, and
/// for a window that covers the whole day, which has no edges to fade at.
fn night_position(minute_of_day: u32, sunset: u32, sunrise: u32) -> Option<(u32, u32)> {
    let length = (sunrise + MINUTES_PER_DAY - sunset) % MINUTES_PER_DAY;
    let since = (minute_of_day + MINUTES_PER_DAY - sunset) % MINUTES_PER_DAY;
    (length > 0 && since < length).then(|| (since, length - since))
}

/// How long each fade lasts in a window `length` minutes long: [`FADE_MINUTES`],
/// cut down to half the window so a short night's fade in and fade out never
/// overlap.
fn fade_length(sunset: u32, sunrise: u32) -> u32 {
    let length = (sunrise + MINUTES_PER_DAY - sunset) % MINUTES_PER_DAY;
    FADE_MINUTES.min(length / 2)
}

/// How far the schedule has warmed the screen at `minute_of_day`, from `0.0`
/// (clear) to `1.0` (the full tint).
///
/// The tint fades in over [`FADE_MINUTES`] after sunset and out over the same
/// before sunrise. Each fade starts slowly and speeds up, squaring how far
/// through it is. In the evening that keeps the first half nearly invisible,
/// which is what hides a sunset worked out too early. In the morning it is the
/// same curve run backwards, so the last stretch before sunrise is the gentle
/// one.
///
/// Without `fades` this is the old switch: full all night, clear all day.
fn scheduled_warmth(minute_of_day: u32, sunset: u32, sunrise: u32, fades: bool) -> f64 {
    if !is_night_at(minute_of_day, sunrise, sunset) {
        return 0.0;
    }
    let fade = fade_length(sunset, sunrise);
    let Some((since, until)) = night_position(minute_of_day, sunset, sunrise) else {
        return 1.0;
    };
    if !fades || fade == 0 {
        return 1.0;
    }
    let progress = (since.min(until) as f64 / fade as f64).min(1.0);
    progress * progress
}

/// Whether `minute_of_day` falls in the fade after sunset.
fn warming(minute_of_day: u32, sunset: u32, sunrise: u32, fades: bool) -> bool {
    let fade = fade_length(sunset, sunrise);
    fades && night_position(minute_of_day, sunset, sunrise).is_some_and(|(since, _)| since < fade)
}

/// The step `warmth` of the way from clear to `temperature` at `brightness`.
///
/// Temperature moves in mireds (a million over the Kelvin) rather than in
/// Kelvin. Equal steps in mireds look about equally big, while a straight line
/// in Kelvin would barely change at first and then rush at the end. The result
/// is rounded to 10K, which is finer than anyone can see and means the early,
/// slow minutes repeat a step instead of each costing an apply.
///
/// A step that rounds to clear comes back as `None`, so the first minutes after
/// sunset leave the screen alone rather than writing a ramp that changes
/// nothing.
fn blend(temperature: u32, brightness: f64, warmth: f64) -> (Option<u32>, f32) {
    let warmth = warmth.clamp(0.0, 1.0);
    let neutral = 1_000_000.0 / MAX_KELVIN as f64;
    let full = 1_000_000.0 / temperature.max(1) as f64;
    let kelvin = 1_000_000.0 / (neutral + (full - neutral) * warmth);
    let kelvin = ((kelvin / 10.0).round() * 10.0) as u32;
    let brightness = 1.0 - (1.0 - brightness) * warmth;
    let brightness = ((brightness * 1000.0).round() / 1000.0) as f32;
    if kelvin >= MAX_KELVIN as u32 && brightness >= 1.0 {
        (None, brightness)
    } else {
        (Some(kelvin.min(MAX_KELVIN as u32)), brightness)
    }
}

/// Re-reads the store over `settings`, correcting a snapshot that has drifted
/// away from it.
///
/// The two GUIs cache their snapshot and refresh it from [`subscription`], which
/// is the quick path but not a guaranteed one: a notification that never arrives
/// — a watcher that failed to install, a write that landed in a way inotify
/// didn't report — leaves that cache wrong for as long as the process lives, and
/// nothing else ever puts it back.
///
/// A wrong cache is not merely a display fault. Every run mode reconciles the
/// *screen* against its own snapshot on its tick, so two processes holding
/// snapshots that disagree take turns applying opposite states, and the screen
/// flickers between tinted and clear on the tick for as long as both are
/// running. That is the bug this exists to close.
///
/// So the tick re-reads rather than trusting that it was told. The daemon has
/// always worked this way — it loads afresh every pass, which is why it was
/// never the process holding a stale view — and this is the GUIs doing the same.
/// Unlike the deciding steps it sits in front of, it writes nothing, so it is
/// safe to repeat and cannot feed a change back to the watchers that woke it.
pub fn resync(handler: &Option<Config>, settings: &mut Settings) {
    *settings = Settings::load_from(handler);
}

/// Clears a manual override back to `Auto` once the schedule has caught up to it,
/// so a force-on/force-off lasts only until the next scheduled transition and
/// automatic scheduling then resumes. A no-op when the override is already `Auto`
/// or still differs from the schedule.
///
/// `settings` is updated in place as well as persisted, so a caller that keeps a
/// snapshot doesn't have to wait for the config watch to round-trip back before
/// its next decision — and doesn't write the same expiry again in the meantime.
///
/// Every run mode does this on its tick. It must not be the daemon's job alone:
/// otherwise turning the tint off for an evening with no daemon running would
/// stick past sunrise and swallow the following night too.
pub fn expire_override(handler: &Option<Config>, settings: &mut Settings) {
    if settings.override_caught_up_at(now_minute_of_day(), settings.fades()) {
        settings.tint_override = Override::Auto;
        store_override(handler, Override::Auto);
    }
}

/// Switches `settings` to `schedule` and persists both keys in an order that
/// never exposes a transient opposite tint state to other processes watching
/// the store.
///
/// When turning the schedule off while the tint is on, `override` must land
/// as `On` before `schedule` becomes `Manual` — otherwise a watcher reading
/// between the two writes sees `(Manual, Auto)` and starts clearing the
/// screen. When turning it off while forced off (`Off` -> `Auto`), `schedule`
/// must become `Manual` before `override` becomes `Auto` — otherwise a
/// watcher sees `(Solar/Custom, Auto)` at night and starts tinting it.
pub fn set_schedule(handler: &Option<Config>, settings: &mut Settings, schedule: Schedule) {
    let next_override = settings.override_for_schedule_at(schedule, now_minute_of_day());
    settings.schedule = schedule;
    settings.tint_override = next_override;

    if next_override == Override::On {
        store_override(handler, next_override);
        store_schedule(handler, schedule);
    } else {
        store_schedule(handler, schedule);
        store_override(handler, next_override);
    }
}

/// Watches the config store on disk and emits a fresh [`Settings`] snapshot on
/// startup and again whenever any key changes.
///
/// This lets the applet and settings window mirror each other's toggle and
/// temperature changes live: each writes through `cosmic_config`, and the
/// resulting file change wakes up the other process's subscription.
pub fn subscription() -> cosmic::iced::Subscription<Settings> {
    cosmic::iced::Subscription::run(|| {
        cosmic::iced::stream::channel(
            10,
            |mut output: cosmic::iced::futures::channel::mpsc::Sender<Settings>| async move {
                use cosmic::iced::futures::{SinkExt, StreamExt};

                let Some(config) = handler() else {
                    std::future::pending::<()>().await;
                    unreachable!();
                };

                let _ = output
                    .send(Settings::load_from(&Some(config.clone())))
                    .await;

                let (tx, mut rx) = cosmic::iced::futures::channel::mpsc::channel(10);
                let Ok(_watcher) = config.watch(move |_, _keys| {
                    let _ = tx.clone().try_send(());
                }) else {
                    std::future::pending::<()>().await;
                    unreachable!();
                };

                while rx.next().await.is_some() {
                    let _ = output
                        .send(Settings::load_from(&Some(config.clone())))
                        .await;
                }
            },
        )
    })
}

/// Whether `minute_of_day` falls within the night window
/// `[sunset_minutes, sunrise_minutes)`.
///
/// The window wraps past midnight only when it actually needs to — i.e. when it
/// ends earlier in the day than it starts, as an overnight schedule does. A
/// window that doesn't wrap (`From 9:00AM To 5:00PM`) is a plain range; treating
/// it as wrapping too, as this used to, left the tint on around the clock.
///
/// Equal endpoints mean the window covers the whole day, which is how a
/// `From`/`To` pair reading e.g. "9:00PM to 9:00PM" is displayed.
fn is_night_at(minute_of_day: u32, sunrise_minutes: u32, sunset_minutes: u32) -> bool {
    if sunset_minutes < sunrise_minutes {
        (sunset_minutes..sunrise_minutes).contains(&minute_of_day)
    } else if sunset_minutes > sunrise_minutes {
        minute_of_day >= sunset_minutes || minute_of_day < sunrise_minutes
    } else {
        true
    }
}

/// The current local time as minutes since midnight.
pub fn now_minute_of_day() -> u32 {
    let now = Local::now();
    now.hour() * 60 + now.minute()
}

/// Reads a schedule time, preferring the minute-precision key and falling back
/// to the legacy whole-hour key so an existing config carries over. `None` when
/// neither key is set. Out-of-range values are clamped rather than rejected, so
/// a hand-edited config can't push the schedule outside a single day.
fn read_time_of_day(config: &Config, key: &str, legacy_hour_key: &str) -> Option<u32> {
    if let Ok(minutes) = config.get::<u32>(key) {
        return Some(minutes.min(MINUTES_PER_DAY - 1));
    }
    let hour = config.get::<u32>(legacy_hour_key).ok()?;
    Some(hour.min(23) * 60)
}

/// Splits minutes-since-midnight into `(hour, minute)` on a 24-hour clock.
pub fn split_time(minutes: u32) -> (u32, u32) {
    let minutes = minutes % MINUTES_PER_DAY;
    (minutes / 60, minutes % 60)
}

/// Combines a 24-hour `hour` and `minute` back into minutes since midnight.
pub fn compose_time(hour: u32, minute: u32) -> u32 {
    (hour.min(23) * 60 + minute.min(59)) % MINUTES_PER_DAY
}

/// Opens (or creates) the config store; `None` if no config directory exists.
pub fn handler() -> Option<Config> {
    Config::new(APP_ID, CONFIG_VERSION).ok()
}

/// What this machine has taught us, kept apart from the settings in
/// `~/.local/state` rather than `~/.config`. It describes the hardware, not a
/// choice the user made, so it should not follow a synced config to another
/// machine.
fn state_handler() -> Option<Config> {
    Config::new_state(APP_ID, CONFIG_VERSION).ok()
}

/// Whether the last change that touched the screen needed the VT bounce.
const KEY_FLICKERS: &str = "flickers";

/// Whether changes on this machine flicker the screen, as far as we know.
///
/// Most machines change the screen through the compositor's own handle and
/// never blink. Where that does not work the helper falls back to the VT
/// bounce, and the GUIs show the old "may briefly flicker" note so the blink
/// does not read as a fault. False until a change has said otherwise.
pub fn flickers() -> bool {
    state_handler()
        .and_then(|config| config.get::<bool>(KEY_FLICKERS).ok())
        .unwrap_or(false)
}

/// Records what the last change that touched the screen said about
/// [`flickers`]. Written only when it changes, so the GUIs' watch on it stays
/// quiet.
pub fn store_flickers(value: bool) {
    let Some(config) = state_handler() else {
        return;
    };
    if config
        .get::<bool>(KEY_FLICKERS)
        .is_ok_and(|stored| stored == value)
    {
        return;
    }
    report(KEY_FLICKERS, config.set(KEY_FLICKERS, value));
}

/// Emits [`flickers`] on start and whenever another process changes it, so a
/// note shown by the applet or the settings window comes and goes with the
/// first change that settles it.
pub fn flickers_subscription() -> cosmic::iced::Subscription<bool> {
    cosmic::iced::Subscription::run(|| {
        cosmic::iced::stream::channel(
            4,
            |mut output: cosmic::iced::futures::channel::mpsc::Sender<bool>| async move {
                use cosmic::iced::futures::{SinkExt, StreamExt};

                let _ = output.send(flickers()).await;

                let Some(config) = state_handler() else {
                    std::future::pending::<()>().await;
                    unreachable!();
                };
                let (tx, mut rx) = cosmic::iced::futures::channel::mpsc::channel(4);
                let Ok(_watcher) = config.watch(move |_, _keys| {
                    let _ = tx.clone().try_send(());
                }) else {
                    std::future::pending::<()>().await;
                    unreachable!();
                };

                while rx.next().await.is_some() {
                    let _ = output.send(flickers()).await;
                }
            },
        )
    })
}

/// The note the GUIs show while [`flickers`] is true.
///
/// It speaks for a whole group of controls rather than any one of them: the
/// toggle and the sliders all go through the same apply, so all of them cost a
/// flicker. It sits under the section heading in the settings window and under
/// the control group in the applet popup, never as one row's description,
/// which would claim it applies to that row alone.
pub fn flicker_note() -> String {
    fl!("flicker-note")
}

/// Best-effort write helpers. Each silently no-ops without a config handle.
/// `value` types are concrete so the `Serialize` bound on [`ConfigSet::set`] is
/// satisfied by inference (avoids a direct `serde` dependency).
pub fn store_override(handler: &Option<Config>, value: Override) {
    if let Some(config) = handler {
        set_str_if_changed(config, KEY_OVERRIDE, value.as_key());
    }
}

pub fn store_temperature(handler: &Option<Config>, value: u32) {
    if let Some(config) = handler {
        set_u32_if_changed(config, KEY_TEMPERATURE, value);
    }
}

pub fn store_brightness(handler: &Option<Config>, value: f64) {
    if let Some(config) = handler {
        set_f64_if_changed(config, KEY_BRIGHTNESS, value);
    }
}

pub fn store_schedule(handler: &Option<Config>, value: Schedule) {
    if let Some(config) = handler {
        set_str_if_changed(config, KEY_SCHEDULE, value.as_key());
    }
}

/// `None` is written as `Manual`'s key rather than by removing the key, so the
/// value always round-trips through [`Settings::load_from`] the same way.
pub fn store_deferred_schedule(handler: &Option<Config>, value: Option<Schedule>) {
    if let Some(config) = handler {
        let key = value.unwrap_or(Schedule::Manual).as_key();
        set_str_if_changed(config, KEY_DEFERRED_SCHEDULE, key);
    }
}

pub fn store_sunrise_minutes(handler: &Option<Config>, value: u32) {
    if let Some(config) = handler {
        set_u32_if_changed(config, KEY_SUNRISE_MINUTES, value);
    }
}

pub fn store_sunset_minutes(handler: &Option<Config>, value: u32) {
    if let Some(config) = handler {
        set_u32_if_changed(config, KEY_SUNSET_MINUTES, value);
    }
}

// A write that changes nothing still costs an atomic write, an fsync, and — the
// part that bites — a notification to every process watching this store.
//
// Both GUIs answer that notification by reconciling, and reconciling writes. So
// an unconditional write closes a loop: one write wakes both, each writes, each
// write wakes the other, with nothing but disk speed setting the pace. It has
// been observed running for minutes at ~100 writes/sec per process, which backs
// up the filesystem journal and so freezes far more than this app.
//
// Skipping the write when the value already matches breaks that loop wherever it
// starts, and the re-read is the cheap half of the trade — it costs one read to
// save an atomic write plus the fsync behind it. Callers stay free to write
// whenever they like without having to know what is already stored.
//
// Split by type rather than made generic because expressing the bound
// (`Serialize + DeserializeOwned + PartialEq`) would mean naming `serde`, which
// this crate deliberately does not depend on directly.

fn set_str_if_changed(config: &Config, key: &str, value: &str) {
    if config
        .get::<String>(key)
        .is_ok_and(|stored| stored == value)
    {
        return;
    }
    report(key, config.set(key, value));
}

fn set_u32_if_changed(config: &Config, key: &str, value: u32) {
    if config.get::<u32>(key).is_ok_and(|stored| stored == value) {
        return;
    }
    report(key, config.set(key, value));
}

// Exact comparison is the right test here: the question is whether writing would
// change the stored bytes, not whether two numbers are near enough to each other.
// A `f64` round-trips through the store exactly, so an unchanged brightness
// compares equal and a changed one never compares equal by accident.
#[allow(clippy::float_cmp)]
fn set_f64_if_changed(config: &Config, key: &str, value: f64) {
    if config.get::<f64>(key).is_ok_and(|stored| stored == value) {
        return;
    }
    report(key, config.set(key, value));
}

fn report(key: &str, result: Result<(), cosmic::cosmic_config::Error>) {
    if let Err(err) = result {
        eprintln!("cosmic-ext-nightlight: failed to persist {key}: {err}");
    }
}

/// Whether our applet is configured on any COSMIC panel or dock.
///
/// `None` means the question could not be answered — the panel's config was
/// missing or in a shape we don't understand, which is what a non-COSMIC session
/// or a future schema looks like. Callers must read that as "assume it is
/// there": everything keyed off this offers the user a background scheduler they
/// would not otherwise need, and pushing that on someone whose applet is already
/// running is worse than staying quiet.
///
/// The settings window learns of changes from [`panel_subscription`], which
/// calls this whenever cosmic-panel's config changes, and also re-reads it on
/// its tick in case a watch failed to install or missed a write.
///
/// `com.system76.CosmicPanel`'s `entries` names the panels that exist (`Panel`,
/// `Dock`, or whatever the user has built); each has a config of its own holding
/// the applet ids it shows. Those ids are desktop-file basenames, so ours is
/// [`APP_ID`] — flatpak's export preserves it, so this works sandboxed too.
///
/// An entry under [`OLD_APP_ID`] counts as well. The packages still ship a
/// desktop entry of that name which starts this same applet, so until
/// [`adopt_panel_entry`] has renamed it, that entry is our applet on the panel.
///
/// The list of panels is often out of reach inside the flatpak; see
/// [`panel_entries`] for how the panels are found then.
///
/// None of this is a documented interface. It is cosmic-panel's private config,
/// which is the reason for the fail-open above rather than for not asking.
pub fn applet_on_panel() -> Option<bool> {
    let entries = panel_entries()?;

    Some(entries.iter().any(|entry| {
        let Ok(panel) = Config::new(&format!("com.system76.CosmicPanel.{entry}"), 1) else {
            return false;
        };

        // Both keys are stored wrapped in `Option`, and the wings are a
        // (left, right) pair. A panel that has never been touched may be
        // missing either one, which is not the same as it being empty.
        let center = panel
            .get::<Option<Vec<String>>>("plugins_center")
            .ok()
            .flatten()
            .unwrap_or_default();
        let (left, right) = panel
            .get::<Option<(Vec<String>, Vec<String>)>>("plugins_wings")
            .ok()
            .flatten()
            .unwrap_or_default();

        [center, left, right]
            .iter()
            .flatten()
            .any(|id| is_applet(id))
    }))
}

/// Emits [`applet_on_panel`] on startup and again whenever the answer changes,
/// so the settings window's banner follows the applet being added to or removed
/// from a panel in COSMIC Settings as it happens, rather than on its next tick.
///
/// cosmic-panel keeps the list of panels in one config and each panel's applets
/// in a config of its own, and a `cosmic_config` watch only covers the config it
/// was made from. So there is one watch on the list and one per panel, and the
/// set is rebuilt whenever the list changes. That is what keeps a dock created
/// after the window opened from going unwatched.
///
/// A single save in COSMIC Settings arrives as several file events, so the ones
/// already queued are taken together and answered with one read. Only a change
/// in the answer is sent on, which keeps edits that don't touch our applet,
/// like reordering the others, from reaching the window at all.
pub fn panel_subscription() -> cosmic::iced::Subscription<Option<bool>> {
    cosmic::iced::Subscription::run(|| {
        cosmic::iced::stream::channel(
            10,
            |mut output: cosmic::iced::futures::channel::mpsc::Sender<Option<bool>>| async move {
                use cosmic::iced::futures::{SinkExt, StreamExt};

                let Ok(panels) = Config::new("com.system76.CosmicPanel", 1) else {
                    std::future::pending::<()>().await;
                    unreachable!();
                };

                let (tx, mut rx) = cosmic::iced::futures::channel::mpsc::channel(10);
                let watch = |config: &Config| {
                    let tx = tx.clone();
                    config
                        .watch(move |_, _keys| {
                            let _ = tx.clone().try_send(());
                        })
                        .ok()
                };

                let mut watched_entries: Option<Vec<String>> = None;
                let mut _watchers = Vec::new();
                let mut last = None;
                loop {
                    let entries = panel_entries().unwrap_or_default();
                    if watched_entries.as_ref() != Some(&entries) {
                        _watchers = std::iter::once(Some(panels.clone()))
                            .chain(entries.iter().map(|entry| {
                                Config::new(&format!("com.system76.CosmicPanel.{entry}"), 1).ok()
                            }))
                            .flatten()
                            .filter_map(|config| watch(&config))
                            .collect();
                        watched_entries = Some(entries);
                    }

                    let present = applet_on_panel();
                    if last != Some(present) {
                        last = Some(present);
                        let _ = output.send(present).await;
                    }

                    if rx.next().await.is_none() {
                        break;
                    }
                    while rx.try_recv().is_ok() {}
                }
                std::future::pending::<()>().await;
            },
        )
    })
}

/// Puts the applet on the panel by writing it into cosmic-panel's config, the
/// same keys COSMIC Settings writes when the user adds an applet by hand.
/// cosmic-panel watches them and shows the applet straight away.
///
/// Doing nothing counts as success when the applet is already on any panel or
/// dock. An `Err` means nothing was written, and the caller should send the user
/// to COSMIC Settings to add it there instead.
///
/// The wings have to be read successfully before anything is written. On a panel
/// the user has never edited they exist only as a system default, and inside the
/// flatpak that default can be out of sight. Treating an unreadable value as
/// empty would replace every applet the user has with ours alone.
pub fn add_applet_to_panel() -> Result<(), String> {
    if applet_on_panel() == Some(true) {
        return Ok(());
    }

    let entries = panel_entries().ok_or("could not find the list of panels")?;
    let entry = pick_panel(&entries).ok_or("there is no panel to add it to")?;

    let panel = Config::new(&format!("com.system76.CosmicPanel.{entry}"), 1)
        .map_err(|err| format!("could not open the config of panel {entry}: {err}"))?;
    let wings: Option<(Vec<String>, Vec<String>)> = panel
        .get("plugins_wings")
        .map_err(|err| format!("could not read the applets of panel {entry}: {err}"))?;

    panel
        .set("plugins_wings", Some(with_applet(wings)))
        .map_err(|err| format!("could not write the applets of panel {entry}: {err}"))
}

/// The panel to add the applet to: `Panel` when it exists, as that is where a
/// status icon belongs and the one a default install has, otherwise the first.
fn pick_panel(entries: &[String]) -> Option<&str> {
    entries
        .iter()
        .find(|entry| *entry == "Panel")
        .or_else(|| entries.first())
        .map(String::as_str)
}

/// Whether a panel entry is our applet, under its name now or before 0.7.0.
fn is_applet(id: &str) -> bool {
    id == APP_ID || id == OLD_APP_ID
}

/// The wings with [`APP_ID`] added at the start of the right one, so it sits
/// beside the other status applets rather than after the power button.
fn with_applet(wings: Option<(Vec<String>, Vec<String>)>) -> (Vec<String>, Vec<String>) {
    let (left, mut right) = wings.unwrap_or_default();
    if !left.iter().chain(&right).any(|id| is_applet(id)) {
        right.insert(0, APP_ID.to_string());
    }
    (left, right)
}

/// Renames the panel entry an earlier version left under [`OLD_APP_ID`], so the
/// applet stays where the user put it.
///
/// cosmic-panel starts an applet by looking up the desktop entry named in its
/// config. The packages ship a hidden entry under the old name for exactly this
/// moment: it is what gets the applet started after an upgrade, and the applet
/// then moves its own panel entry to the new name here. cosmic-panel watches the
/// config and restarts the applet under that name straight away. Once nobody is
/// upgrading from 0.6 any more, that old desktop entry can be dropped.
///
/// Runs at startup in every mode, and writes only when it finds the old name,
/// which after the first run is never. The same rules as
/// [`add_applet_to_panel`] apply: this is cosmic-panel's private config, so a
/// list is written back only after it was read successfully, and only if it
/// held the old name.
///
/// Nothing is renamed unless our own desktop entry is installed. A build run
/// out of a target directory has none, and pointing the panel at a name with no
/// entry behind it would take the applet off the panel.
pub fn adopt_panel_entry() {
    if desktop_entry_installed() {
        let cosmic = crate::autostart::config_home().map(|home| home.join("cosmic"));
        adopt_panel_entry_in(&|name| Config::new(name, 1).ok(), cosmic.as_deref());
    }
}

/// The config name of each panel is this followed by the panel's entry name.
const PANEL_CONFIG_PREFIX: &str = "com.system76.CosmicPanel.";

/// [`adopt_panel_entry`] on configs opened by `open`, so it can be tested on a
/// directory of its own. `cosmic` is the user's `cosmic` config directory.
fn adopt_panel_entry_in(open: &dyn Fn(&str) -> Option<Config>, cosmic: Option<&std::path::Path>) {
    let listed = open("com.system76.CosmicPanel")
        .and_then(|config| config.get::<Vec<String>>("entries").ok());

    let panels: Vec<(String, Config)> = panel_names(listed, cosmic)
        .into_iter()
        .filter_map(|entry| {
            let config = open(&format!("com.system76.CosmicPanel.{entry}"))?;
            Some((entry, config))
        })
        .collect();

    // Whether the new name is on a panel already. It is for anyone who added
    // the applet again by hand after upgrading, and then the old entry is a
    // duplicate to remove, not one to rename.
    let mut present = panels.iter().any(|(_, panel)| {
        let center = panel.get::<Option<Vec<String>>>("plugins_center");
        let wings = panel.get::<Option<(Vec<String>, Vec<String>)>>("plugins_wings");
        let (left, right) = wings.ok().flatten().unwrap_or_default();
        center
            .ok()
            .flatten()
            .iter()
            .flatten()
            .chain(&left)
            .chain(&right)
            .any(|id| id == APP_ID)
    });

    for (entry, panel) in &panels {
        if let Ok(Some(mut center)) = panel.get::<Option<Vec<String>>>("plugins_center") {
            if rename_applet(&mut center, &mut present) {
                report_adoption(entry, panel.set("plugins_center", Some(center)));
            }
        }
        if let Ok(Some((mut left, mut right))) =
            panel.get::<Option<(Vec<String>, Vec<String>)>>("plugins_wings")
        {
            // Not `||`, which would skip the right wing once the left changed.
            let left_changed = rename_applet(&mut left, &mut present);
            let right_changed = rename_applet(&mut right, &mut present);
            if left_changed || right_changed {
                report_adoption(entry, panel.set("plugins_wings", Some((left, right))));
            }
        }
    }
}

/// The panels to look in: the ones cosmic-panel lists, then any other that has
/// a config directory of the user's own.
///
/// The list stays in cosmic-panel's system defaults until the user adds or
/// removes a panel, and the flatpak cannot see system defaults. Going by the
/// list alone, the flatpak found no panels for most people, so the applet kept
/// the old name while the old flatpak was uninstalled, and it vanished from the
/// panel. A panel that holds the old name always has a directory of the user's
/// own, since no default puts our applet on a panel, so looking at those too
/// finds it.
fn panel_names(listed: Option<Vec<String>>, cosmic: Option<&std::path::Path>) -> Vec<String> {
    let mut names = listed.unwrap_or_default();
    let mut found: Vec<String> = cosmic
        .and_then(|dir| std::fs::read_dir(dir).ok())
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().into_string().ok()?;
            let panel = name.strip_prefix(PANEL_CONFIG_PREFIX)?;
            (!panel.is_empty() && entry.path().is_dir()).then(|| panel.to_string())
        })
        .collect();
    found.sort();
    for panel in found {
        if !names.contains(&panel) {
            names.push(panel);
        }
    }
    names
}

/// The panels that exist, for the functions that look for our applet on them.
/// `None` when they cannot be found at all.
///
/// The list is in cosmic-panel's system defaults until the user adds or removes
/// a panel, and the flatpak cannot see system defaults. Only then does this go
/// by the panels with a config directory of the user's own, as [`panel_names`]
/// does. A readable list is used on its own, so a directory left behind by a
/// panel the user has since removed does not count as a panel. A panel with no
/// directory of its own is missed, but it has only its defaults, and no default
/// puts our applet on a panel.
fn panel_entries() -> Option<Vec<String>> {
    let listed = Config::new("com.system76.CosmicPanel", 1)
        .ok()
        .and_then(|config| config.get::<Vec<String>>("entries").ok());
    let cosmic = crate::autostart::config_home().map(|home| home.join("cosmic"));
    listed_or_found(listed, cosmic.as_deref())
}

/// [`panel_entries`] from what was read, split out so it can be tested.
fn listed_or_found(
    listed: Option<Vec<String>>,
    cosmic: Option<&std::path::Path>,
) -> Option<Vec<String>> {
    if listed.is_some() {
        return listed;
    }
    Some(panel_names(None, cosmic)).filter(|found| !found.is_empty())
}

fn report_adoption(entry: &str, result: Result<(), cosmic::cosmic_config::Error>) {
    match result {
        Ok(()) => println!("cosmic-ext-nightlight: renamed the applet on panel {entry}"),
        Err(err) => {
            eprintln!("cosmic-ext-nightlight: could not rename the applet on panel {entry}: {err}")
        }
    }
}

/// Renames [`OLD_APP_ID`] to [`APP_ID`] in one list of applets, keeping its
/// place. Returns whether the list changed.
///
/// `present` says whether the new name is already on a panel, and is set once it
/// is. From then on an old entry is dropped, so the applet is never shown twice.
fn rename_applet(ids: &mut Vec<String>, present: &mut bool) -> bool {
    let before = ids.len();
    let mut renamed = false;
    ids.retain_mut(|id| {
        if id != OLD_APP_ID {
            return true;
        }
        if *present {
            return false;
        }
        *id = APP_ID.to_string();
        *present = true;
        renamed = true;
        true
    });
    renamed || ids.len() != before
}

/// Whether the desktop entry cosmic-panel would start us from is installed.
///
/// The flatpak always has one: flatpak exports it on install, to a directory on
/// the host that the sandbox cannot see to check.
fn desktop_entry_installed() -> bool {
    if crate::backend::in_flatpak() {
        return true;
    }
    let name = format!("applications/{APP_ID}.desktop");
    let nonempty = |var: &str| std::env::var_os(var).filter(|value| !value.is_empty());

    let data_home = nonempty("XDG_DATA_HOME")
        .map(std::path::PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME").map(|home| std::path::PathBuf::from(home).join(".local/share"))
        });
    let data_dirs =
        nonempty("XDG_DATA_DIRS").unwrap_or_else(|| "/usr/local/share:/usr/share".into());

    data_home
        .into_iter()
        .chain(std::env::split_paths(&data_dirs))
        .any(|dir| dir.join(&name).is_file())
}

/// Renames a dock pin of the settings window made before 0.7.0, which names
/// [`OLD_SETTINGS_APP_ID`].
///
/// The dock keeps its pins as a list of desktop ids and shows nothing for one
/// that no longer has a desktop entry, so without this the pin would vanish with
/// the upgrade. Read with `get_local`, since a pin is only ever in the user's
/// own file, and written back only if it held the old name. The order of the
/// other pins is kept.
pub fn adopt_dock_pin() {
    if let Ok(dock) = Config::new("com.system76.CosmicAppList", 1) {
        adopt_dock_pin_in(&dock);
    }
}

/// [`adopt_dock_pin`] on a config already opened.
fn adopt_dock_pin_in(dock: &Config) {
    let Ok(mut favorites) = dock.get_local::<Vec<String>>("favorites") else {
        return;
    };
    if !rename_pin(&mut favorites) {
        return;
    }
    match dock.set("favorites", favorites) {
        Ok(()) => println!("cosmic-ext-nightlight: renamed the pin on the dock"),
        Err(err) => eprintln!("cosmic-ext-nightlight: could not rename the pin on the dock: {err}"),
    }
}

/// [`adopt_dock_pin`] on a list already read. Returns whether it changed.
fn rename_pin(favorites: &mut Vec<String>) -> bool {
    if !favorites.iter().any(|id| id == OLD_SETTINGS_APP_ID) {
        return false;
    }
    if favorites.iter().any(|id| id == SETTINGS_APP_ID) {
        favorites.retain(|id| id != OLD_SETTINGS_APP_ID);
    } else {
        for id in favorites.iter_mut().filter(|id| *id == OLD_SETTINGS_APP_ID) {
            *id = SETTINGS_APP_ID.to_string();
        }
        // Two pins of the old name would now be two of the new one.
        let mut seen = false;
        favorites.retain(|id| id != SETTINGS_APP_ID || !std::mem::replace(&mut seen, true));
    }
    true
}

/// Returns whether the system is configured to use 24-hour time.
pub fn is_military_time() -> bool {
    cosmic::cosmic_config::Config::new("com.system76.CosmicAppletTime", 1)
        .ok()
        .and_then(|c| c.get::<bool>("military_time").ok())
        .unwrap_or(false) // Default to 12-hour if unknown
}

/// Formats minutes-since-midnight according to the system's 24-hour setting,
/// e.g. `"21:45"` or `"9:45PM"`.
pub fn format_time(minutes: u32, military: bool) -> String {
    let (hour, minute) = split_time(minutes);
    if military {
        format!("{hour:02}:{minute:02}")
    } else {
        let h12 = if hour % 12 == 0 { 12 } else { hour % 12 };
        let meridiem = if hour < 12 {
            fl!("meridiem-am")
        } else {
            fl!("meridiem-pm")
        };
        format!("{h12}:{minute:02}{meridiem}")
    }
}

/// The lowest brightness the app will use.
///
/// The helper accepts anything down to `0.0`, but that is a black screen, and
/// because this dims by crushing the gamma ramp rather than by driving the
/// backlight there is no obvious way back from one. So the slider stops well
/// short of it, and a stored value below it is raised to it on load; the full
/// range stays available on the helper's command line. At `0.35` text is still
/// easy to read on a white page, which is the case where finding the slider
/// again matters.
pub const MIN_BRIGHTNESS: f64 = 0.35;

/// The ends of the temperature range, in Kelvin. [`MIN_KELVIN`] is a deep
/// orange and [`MAX_KELVIN`] is near enough untinted.
///
/// 1900K is where the blackbody fit in `nightlight_core::gamma` takes blue to
/// zero. Below it only green keeps falling, so the screen turns redder and
/// harder to read without losing any more blue, which is the point of the tint.
pub const MIN_KELVIN: f32 = 1900.0;
pub const MAX_KELVIN: f32 = 6500.0;

/// The temperature slider's own range, which is *warmth* rather than Kelvin —
/// how far the tint sits from neutral.
///
/// Kelvin runs the wrong way for a slider. It descends as the screen warms, so
/// putting it on the track directly made dragging right *weaken* the night
/// light, against both the convention that right means more and the way GNOME's
/// equivalent reads. Worse, iced fills a slider from its range minimum, so the
/// filled portion grew as the tint got weaker — the bar said "lots" while the
/// screen showed "barely any".
///
/// Running the track in warmth fixes both at once, and costs only the mapping
/// below: dragging right warms the screen, and a fuller bar is a stronger tint.
/// The label still reads out the Kelvin, which is the number worth knowing and
/// the one GNOME declines to show at all.
pub const MAX_WARMTH: f32 = MAX_KELVIN - MIN_KELVIN;

/// Where a temperature sits on the warmth track.
pub fn warmth_of(kelvin: f32) -> f32 {
    (MAX_KELVIN - kelvin).clamp(0.0, MAX_WARMTH)
}

/// The temperature a warmth track position means.
pub fn kelvin_of(warmth: f32) -> f32 {
    (MAX_KELVIN - warmth).clamp(MIN_KELVIN, MAX_KELVIN)
}

/// The captions under the temperature slider, left and right. The Kelvin number
/// is exact but says nothing about which way is warmer, and "2500" reading as
/// *more* orange than "6500" is not something to make anyone infer.
pub fn warmth_ends() -> (String, String) {
    (fl!("warmth-less"), fl!("warmth-more"))
}

/// The line under the "Night Light" toggle, shared by the applet popup and the
/// settings window. On a schedule it names the time the current state runs out;
/// with no schedule there is nothing to count down to.
///
/// `tint_on` is passed in rather than recomputed so the caller's toggle and this
/// text can't disagree if the clock ticks over a boundary between the two.
pub fn status_text(settings: &Settings, tint_on: bool) -> String {
    let Some((sunset, sunrise)) = settings.window() else {
        return if tint_on {
            fl!("status-on")
        } else {
            fl!("status-off")
        };
    };

    let military = is_military_time();
    if tint_on {
        fl!("status-on-until", time = format_time(sunrise, military))
    } else {
        fl!("status-off-until", time = format_time(sunset, military))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A flip that agrees with the schedule hands control back to it; one that
    /// goes against it is the only kind that sets an override.
    #[test]
    fn a_flip_overrides_only_against_the_schedule() {
        assert_eq!(override_for_at(true, true, false), Override::Auto);
        assert_eq!(override_for_at(false, false, false), Override::Auto);
        assert_eq!(override_for_at(true, false, false), Override::On);
        assert_eq!(override_for_at(false, true, false), Override::Off);
    }

    /// `Custom` rather than `Solar` throughout, so the window under test is the
    /// one written here. `Solar` asks the sky what time it is, which is not
    /// something a test of the schedule logic should depend on.
    fn scheduled(sunset_minutes: u32, sunrise_minutes: u32) -> Settings {
        Settings {
            schedule: Schedule::Custom,
            sunset_minutes,
            sunrise_minutes,
            ..Settings::default()
        }
    }

    /// The pre-3-mode config stored its one scheduled mode as `"sunset"`, and
    /// that mode ran off hand-typed times. Reading it back as anything but
    /// `Custom` would move every existing schedule onto the real sun and throw
    /// away the times its owner set.
    #[test]
    fn the_legacy_schedule_key_still_means_custom() {
        assert_eq!(Schedule::from_key("sunset"), Schedule::Custom);
        assert_eq!(Schedule::from_key("custom"), Schedule::Custom);
        assert_eq!(Schedule::from_key("solar"), Schedule::Solar);
        assert_eq!(Schedule::from_key("manual"), Schedule::Manual);
        assert_eq!(Schedule::from_key("nonsense"), Schedule::Manual);
    }

    /// Every variant has to survive a round trip through the store, and the
    /// dropdown index has to agree with `ALL` or picking one option would
    /// select another.
    #[test]
    fn schedules_round_trip_through_their_keys() {
        for schedule in Schedule::ALL {
            assert_eq!(Schedule::from_key(schedule.as_key()), schedule);
            assert_eq!(Schedule::ALL[schedule.index()], schedule);
        }
    }

    /// `Manual` is the only mode with no window; the other two must produce one
    /// or the tint would never come on.
    #[test]
    fn only_manual_has_no_window() {
        let base = scheduled(21 * 60, 5 * 60);
        assert_eq!(
            Settings {
                schedule: Schedule::Manual,
                ..base
            }
            .window(),
            None
        );
        assert_eq!(base.window(), Some((21 * 60, 5 * 60)), "custom");
        assert!(
            Settings {
                schedule: Schedule::Solar,
                ..base
            }
            .window()
            .is_some(),
            "solar falls back to the typed window when it has no sun"
        );
    }

    #[test]
    fn night_window_wraps_past_midnight() {
        // 21:30 -> 05:15.
        let settings = scheduled(21 * 60 + 30, 5 * 60 + 15);
        assert!(!settings.schedule_wants_tint_at(21 * 60 + 29), "21:29");
        assert!(settings.schedule_wants_tint_at(21 * 60 + 30), "21:30");
        assert!(settings.schedule_wants_tint_at(0), "midnight");
        assert!(settings.schedule_wants_tint_at(5 * 60 + 14), "05:14");
        assert!(!settings.schedule_wants_tint_at(5 * 60 + 15), "05:15");
        assert!(!settings.schedule_wants_tint_at(12 * 60), "noon");
    }

    #[test]
    fn night_window_within_a_single_day_does_not_wrap() {
        // 09:00 -> 17:00 ends later in the day than it starts, so it is a plain
        // range and must not spill over into the evening or early morning.
        let settings = scheduled(9 * 60, 17 * 60);
        assert!(settings.schedule_wants_tint_at(9 * 60), "09:00");
        assert!(settings.schedule_wants_tint_at(12 * 60), "noon");
        assert!(settings.schedule_wants_tint_at(16 * 60 + 59), "16:59");
        assert!(!settings.schedule_wants_tint_at(17 * 60), "17:00");
        assert!(!settings.schedule_wants_tint_at(8 * 60 + 59), "08:59");
        assert!(!settings.schedule_wants_tint_at(22 * 60), "22:00");
        assert!(!settings.schedule_wants_tint_at(0), "midnight");
    }

    #[test]
    fn equal_endpoints_cover_the_whole_day() {
        let settings = scheduled(21 * 60, 21 * 60);
        assert!(settings.schedule_wants_tint_at(0));
        assert!(settings.schedule_wants_tint_at(12 * 60));
        assert!(settings.schedule_wants_tint_at(21 * 60));
    }

    #[test]
    fn manual_schedule_ignores_the_clock() {
        let settings = Settings {
            schedule: Schedule::Manual,
            ..scheduled(21 * 60, 5 * 60)
        };
        assert!(!settings.schedule_wants_tint_at(23 * 60));
        assert!(!settings.schedule_wants_tint_at(12 * 60));
    }

    /// The regression this exists for. A GUI that missed a config notification
    /// kept reconciling the *screen* against its stale snapshot, so it and the
    /// other process took turns applying opposite states and the screen flicked
    /// between tinted and clear once a tick for as long as both were running.
    /// Re-reading on the tick is what stops a missed notification from becoming
    /// permanent.
    #[test]
    fn a_drifted_snapshot_is_put_right() {
        let (keys, handler) = scratch_store("resync");

        store_schedule(&handler, Schedule::Custom);
        store_override(&handler, Override::Auto);
        store_temperature(&handler, 3800);

        // What a GUI is left holding when the notification for those never
        // arrives: an override forcing the tint on, over a schedule that by
        // itself would leave it off.
        let mut stale = Settings {
            schedule: Schedule::Manual,
            tint_override: Override::On,
            temperature: 5300,
            ..Settings::default()
        };
        assert!(stale.tint_on(), "the stale snapshot forces the tint on");

        resync(&handler, &mut stale);

        assert_eq!(stale.schedule, Schedule::Custom);
        assert_eq!(stale.tint_override, Override::Auto);
        assert_eq!(stale.temperature, 3800);
        assert_eq!(
            stale,
            Settings::load_from(&handler),
            "a resync must leave nothing of the stale snapshot behind"
        );

        let _ = std::fs::remove_dir_all(keys);
    }

    /// A resync must not write. The tick calls it right before two steps that do
    /// persist what they decide, and a config write wakes every watcher — so a
    /// resync that wrote would answer each notification with another one.
    #[test]
    fn a_resync_writes_nothing() {
        use std::os::unix::fs::MetadataExt;

        let (keys, handler) = scratch_store("resync-writes");
        store_temperature(&handler, 3800);
        store_schedule(&handler, Schedule::Custom);

        let inode = |key: &str| std::fs::metadata(keys.join(key)).map(|m| m.ino()).ok();
        let before = (inode(KEY_TEMPERATURE), inode(KEY_SCHEDULE));

        let mut settings = Settings::default();
        resync(&handler, &mut settings);
        resync(&handler, &mut settings);

        assert_eq!(
            (inode(KEY_TEMPERATURE), inode(KEY_SCHEDULE)),
            before,
            "resync must only read"
        );

        let _ = std::fs::remove_dir_all(keys);
    }

    #[test]
    fn override_wins_over_the_schedule() {
        let night = 23 * 60;
        let day = 12 * 60;
        let base = scheduled(21 * 60, 5 * 60);

        let forced_off = Settings {
            tint_override: Override::Off,
            ..base
        };
        assert!(!forced_off.tint_on_at(night));

        let forced_on = Settings {
            tint_override: Override::On,
            ..base
        };
        assert!(forced_on.tint_on_at(day));

        assert!(base.tint_on_at(night));
        assert!(!base.tint_on_at(day));
    }

    /// An override lapses exactly when the schedule comes round to agreeing with
    /// it, and not before — otherwise "off for tonight" would either snap back
    /// while it is still dark or persist through the following night.
    #[test]
    fn overrides_expire_once_the_schedule_agrees() {
        let night = 23 * 60;
        let day = 12 * 60;
        let base = scheduled(21 * 60, 5 * 60);

        let forced_off = Settings {
            tint_override: Override::Off,
            ..base
        };
        assert!(!forced_off.override_caught_up_at(night, true), "still dark");
        assert!(
            forced_off.override_caught_up_at(day, true),
            "sunrise reached"
        );

        let forced_on = Settings {
            tint_override: Override::On,
            ..base
        };
        assert!(!forced_on.override_caught_up_at(day, true), "still light");
        assert!(
            forced_on.override_caught_up_at(night, true),
            "sunset reached"
        );
    }

    /// `Auto` is the expired state, so there must be nothing left to expire —
    /// otherwise every tick would rewrite the same value to disk.
    #[test]
    fn auto_never_counts_as_caught_up() {
        let base = scheduled(21 * 60, 5 * 60);
        assert!(!base.override_caught_up_at(23 * 60, true));
        assert!(!base.override_caught_up_at(12 * 60, true));
    }

    /// Only Sunset to Sunrise fades, and only where a change doesn't blink.
    /// A custom schedule switches at the times it was given.
    #[test]
    fn only_sunset_to_sunrise_fades() {
        assert!(fades_for(Schedule::Solar, true));
        assert!(!fades_for(Schedule::Solar, false));
        assert!(!fades_for(Schedule::Custom, true));
        assert!(!fades_for(Schedule::Manual, true));
    }

    /// 21:00 to 05:00 at 4500K and full brightness, the window most fade tests
    /// below run in.
    ///
    /// The tests pass whether to fade straight to the `_at` functions, so a
    /// `Custom` window stands in for the sun here even though a real custom
    /// schedule never fades. See `scheduled` for why it isn't `Solar`.
    fn fading() -> Settings {
        Settings {
            temperature: 4500,
            ..scheduled(21 * 60, 5 * 60)
        }
    }

    /// The tint fades in over the hour after sunset and out over the hour
    /// before sunrise, and holds full in between.
    #[test]
    fn the_schedule_fades_in_after_sunset_and_out_before_sunrise() {
        let settings = fading();
        let at = |minute| settings.target_at(minute, true).0;

        assert_eq!(at(20 * 60 + 59), None, "before sunset");
        assert_eq!(at(21 * 60), None, "sunset itself starts clear");
        let halfway = at(21 * 60 + 30).expect("tinted halfway through");
        assert!(halfway > 4500 && halfway < 6500, "halfway is {halfway}K");
        assert_eq!(at(22 * 60), Some(4500), "an hour after sunset");
        assert_eq!(at(2 * 60), Some(4500), "the middle of the night");
        assert_eq!(at(4 * 60), Some(4500), "an hour before sunrise");
        assert!(at(4 * 60 + 30).is_some_and(|k| k > 4500), "fading out");
        assert_eq!(at(5 * 60), None, "sunrise");
    }

    /// The evening fade only ever warms and the morning one only ever cools,
    /// and the morning is the evening run backwards.
    #[test]
    fn the_fades_move_one_way_and_mirror_each_other() {
        let (sunset, sunrise) = (21 * 60, 5 * 60);
        let mut previous = 0.0;
        for minute in 0..=FADE_MINUTES {
            let evening = scheduled_warmth(sunset + minute, sunset, sunrise, true);
            let morning = scheduled_warmth(sunrise - minute, sunset, sunrise, true);
            assert!(evening >= previous, "minute {minute} went backwards");
            assert_eq!(evening, morning, "minute {minute}");
            previous = evening;
        }
        assert_eq!(previous, 1.0);
    }

    /// The fade starts slowly, so the first half of it barely shows. That is
    /// what hides a sunset worked out too early.
    #[test]
    fn the_first_half_of_the_fade_is_the_gentle_one() {
        let (sunset, sunrise) = (21 * 60, 5 * 60);
        let halfway = scheduled_warmth(sunset + FADE_MINUTES / 2, sunset, sunrise, true);
        assert!(halfway <= 0.25, "halfway is {halfway}");
    }

    /// Brightness dims along with the warmth rather than dropping at sunset.
    #[test]
    fn brightness_fades_with_the_tint() {
        let settings = Settings {
            brightness: 0.5,
            ..fading()
        };
        let (_, start) = settings.target_at(21 * 60 + 1, true);
        let (_, middle) = settings.target_at(21 * 60 + 30, true);
        let (_, end) = settings.target_at(22 * 60, true);
        assert!(start > 0.99, "start is {start}");
        assert!(middle > 0.5 && middle < 1.0, "middle is {middle}");
        assert_eq!(end, 0.5);
    }

    /// Where a change would blink the screen, the schedule switches at the
    /// boundary as it always did.
    #[test]
    fn without_fades_the_schedule_switches_at_the_boundary() {
        let settings = fading();
        assert_eq!(settings.target_at(21 * 60, false).0, Some(4500));
        assert_eq!(settings.target_at(4 * 60 + 59, false).0, Some(4500));
        assert_eq!(settings.target_at(5 * 60, false).0, None);
    }

    /// A short window splits itself between the two fades rather than letting
    /// them overlap, and still reaches the full tint in the middle.
    #[test]
    fn a_short_window_still_reaches_the_full_tint() {
        let (sunset, sunrise) = (21 * 60, 21 * 60 + 20);
        assert_eq!(scheduled_warmth(sunset + 10, sunset, sunrise, true), 1.0);
        assert!(scheduled_warmth(sunset + 5, sunset, sunrise, true) < 1.0);
        assert!(scheduled_warmth(sunrise - 5, sunset, sunrise, true) < 1.0);
    }

    /// A window that covers the whole day has no sunset to fade from.
    #[test]
    fn a_whole_day_window_is_always_full() {
        let settings = Settings {
            temperature: 4500,
            ..scheduled(21 * 60, 21 * 60)
        };
        for minute in [0, 21 * 60, 21 * 60 + 1, 12 * 60] {
            assert_eq!(settings.target_at(minute, true).0, Some(4500));
        }
    }

    /// A manual choice is never faded: on is the full tint and off is clear,
    /// whatever the schedule is in the middle of.
    #[test]
    fn overrides_skip_the_fade() {
        let mid_fade = 21 * 60 + 30;
        let on = Settings {
            tint_override: Override::On,
            ..fading()
        };
        let off = Settings {
            tint_override: Override::Off,
            ..fading()
        };
        assert_eq!(on.target_at(mid_fade, true).0, Some(4500));
        assert_eq!(off.target_at(mid_fade, true).0, None);
    }

    /// Turning the tint on while it is still fading in has to show it now, so
    /// it sets an override even though the schedule counts as on. That
    /// override must hold until the fade is done, or the next tick would hand
    /// the screen straight back to the barely tinted schedule.
    #[test]
    fn turning_on_during_the_fade_holds_until_it_is_done() {
        assert_eq!(override_for_at(true, true, true), Override::On);
        assert_eq!(override_for_at(false, true, true), Override::Off);

        let forced_on = Settings {
            tint_override: Override::On,
            ..fading()
        };
        assert!(!forced_on.override_caught_up_at(21 * 60, true), "sunset");
        assert!(
            !forced_on.override_caught_up_at(21 * 60 + 59, true),
            "fading"
        );
        assert!(forced_on.override_caught_up_at(22 * 60, true), "faded in");
        assert!(forced_on.override_caught_up_at(21 * 60, false), "no fade");
        // Woken from sleep partway through the morning fade: the schedule is
        // past the point of warming, so the override lapses.
        assert!(
            forced_on.override_caught_up_at(4 * 60 + 30, true),
            "morning"
        );
    }

    /// The blend's ends are exactly clear and exactly the setting, so the fade
    /// joins up with the screen on either side of it.
    #[test]
    fn the_blend_ends_at_clear_and_at_the_setting() {
        assert_eq!(blend(4500, 0.8, 0.0), (None, 1.0));
        assert_eq!(blend(4500, 0.8, 1.0), (Some(4500), 0.8));
        assert_eq!(blend(1900, 1.0, 1.0), (Some(1900), 1.0));
    }

    #[test]
    fn times_round_trip_through_split_and_compose() {
        for minutes in 0..MINUTES_PER_DAY {
            let (hour, minute) = split_time(minutes);
            assert_eq!(compose_time(hour, minute), minutes);
        }
    }

    /// A store backed by a directory of this test's own, so writing to it touches
    /// nothing the user owns and two tests can never collide.
    fn scratch_store(label: &str) -> (std::path::PathBuf, Option<Config>) {
        let root = std::env::temp_dir().join(format!(
            "cosmic-nightlight-test-{}-{label}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let config = Config::with_custom_path(APP_ID, CONFIG_VERSION, root.clone())
            .expect("scratch config store");
        let keys = root
            .join("cosmic")
            .join(APP_ID)
            .join(format!("v{CONFIG_VERSION}"));
        (keys, Some(config))
    }

    /// Writing a value that is already stored must not reach the disk.
    ///
    /// This is load-bearing rather than an optimization. `cosmic_config` notifies
    /// every watcher on every write, and both GUIs answer that notification by
    /// reconciling — which writes. An unconditional write therefore closes a loop
    /// between the two processes that runs at disk speed until something outside
    /// it happens to break the cycle; it has been seen backing up the filesystem
    /// journal badly enough to freeze the whole desktop.
    #[test]
    fn an_unchanged_value_is_never_rewritten() {
        use std::os::unix::fs::MetadataExt;

        let (keys, handler) = scratch_store("unchanged");
        let key_path = keys.join(KEY_TEMPERATURE);

        // `atomicwrites` renames a fresh temp file over the key, so every real
        // write lands a new inode. That makes "did this write?" an exact question,
        // with no dependence on mtime resolution or on sleeping.
        let inode = || std::fs::metadata(&key_path).map(|meta| meta.ino()).ok();

        store_temperature(&handler, 3400);
        let first = inode();
        assert!(first.is_some(), "the first write should create the key");

        store_temperature(&handler, 3400);
        assert_eq!(inode(), first, "an unchanged value must not be rewritten");

        store_temperature(&handler, 3500);
        assert_ne!(inode(), first, "a changed value must still be written");
        assert_eq!(Settings::load_from(&handler).temperature, 3500);

        let _ = std::fs::remove_dir_all(keys);
    }

    /// A stored brightness below the slider's floor would black out the screen,
    /// so loading raises it to the floor. NaN, which clamping would keep as NaN,
    /// falls back to the default instead.
    #[test]
    fn a_stored_brightness_is_held_to_the_slider_range() {
        let (keys, handler) = scratch_store("brightness");
        let loaded = |raw: &str| {
            std::fs::write(keys.join(KEY_BRIGHTNESS), raw).unwrap();
            Settings::load_from(&handler).brightness
        };

        assert_eq!(loaded("0.0"), MIN_BRIGHTNESS);
        assert_eq!(loaded("-3.0"), MIN_BRIGHTNESS);
        assert_eq!(loaded("2.0"), 1.0);
        assert_eq!(loaded("0.75"), 0.75);
        assert_eq!(loaded("NaN"), Settings::default().brightness);

        let _ = std::fs::remove_dir_all(keys);
    }

    /// The same guarantee for the two keys that drove the loop in practice: the
    /// schedule and its parked companion, which `defer_without_setup`
    /// writes as a pair on every pass that changes anything.
    #[test]
    fn an_unchanged_schedule_pair_is_never_rewritten() {
        use std::os::unix::fs::MetadataExt;

        let (keys, handler) = scratch_store("schedule");
        let inode = |key: &str| std::fs::metadata(keys.join(key)).map(|m| m.ino()).ok();

        store_schedule(&handler, Schedule::Solar);
        store_deferred_schedule(&handler, None);
        let before = (inode(KEY_SCHEDULE), inode(KEY_DEFERRED_SCHEDULE));

        store_schedule(&handler, Schedule::Solar);
        store_deferred_schedule(&handler, None);
        assert_eq!(
            (inode(KEY_SCHEDULE), inode(KEY_DEFERRED_SCHEDULE)),
            before,
            "re-deciding the same schedule must not write"
        );

        // `None` is stored as `Manual`'s key, so parking `Manual` is the one case
        // where a changed `Option` leaves the stored bytes alone. Still no write.
        store_deferred_schedule(&handler, Some(Schedule::Manual));
        assert_eq!(
            inode(KEY_DEFERRED_SCHEDULE),
            before.1,
            "`None` and `Some(Manual)` share a representation, so neither rewrites"
        );

        store_schedule(&handler, Schedule::Manual);
        assert_ne!(inode(KEY_SCHEDULE), before.0, "a real change must write");

        let _ = std::fs::remove_dir_all(keys);
    }

    /// The slider runs in warmth and reads out in Kelvin, so the two have to be
    /// exact inverses — a rounding slip here would drift the temperature every
    /// time the window rebuilt the slider from the stored value.
    #[test]
    fn warmth_and_kelvin_are_inverses() {
        let mut kelvin = MIN_KELVIN;
        while kelvin <= MAX_KELVIN {
            let round_tripped = kelvin_of(warmth_of(kelvin));
            assert!(
                (round_tripped - kelvin).abs() < 0.001,
                "{kelvin}K came back as {round_tripped}K"
            );
            kelvin += 50.0;
        }
    }

    /// Dragging right has to warm the screen. That is the whole reason the track
    /// is in warmth rather than Kelvin, so it is worth a test that fails loudly
    /// if anyone ever "fixes" the mapping back.
    #[test]
    fn more_warmth_means_a_lower_temperature() {
        assert!(kelvin_of(0.0) > kelvin_of(MAX_WARMTH));
        assert_eq!(kelvin_of(0.0), MAX_KELVIN, "the left end is barely tinted");
        assert_eq!(kelvin_of(MAX_WARMTH), MIN_KELVIN, "the right end is amber");
    }

    /// A hand-edited config can hold anything; the slider must not be handed a
    /// position outside its own track.
    #[test]
    fn out_of_range_temperatures_are_clamped_onto_the_track() {
        assert_eq!(warmth_of(9000.0), 0.0);
        assert_eq!(warmth_of(1000.0), MAX_WARMTH);
    }

    #[test]
    fn formats_times_in_both_clock_modes() {
        assert_eq!(format_time(0, false), "12:00AM");
        assert_eq!(format_time(0, true), "00:00");
        assert_eq!(format_time(12 * 60 + 5, false), "12:05PM");
        assert_eq!(format_time(21 * 60 + 45, false), "9:45PM");
        assert_eq!(format_time(21 * 60 + 45, true), "21:45");
        assert_eq!(format_time(23 * 60 + 59, false), "11:59PM");
    }

    fn ids(list: &[&str]) -> Vec<String> {
        list.iter().map(|id| id.to_string()).collect()
    }

    #[test]
    fn pick_panel_prefers_the_panel_over_the_dock() {
        assert_eq!(pick_panel(&ids(&["Dock", "Panel"])), Some("Panel"));
        assert_eq!(pick_panel(&ids(&["Dock", "Top"])), Some("Dock"));
        assert_eq!(pick_panel(&[]), None);
    }

    /// Every applet already there has to survive, in its place.
    #[test]
    fn with_applet_keeps_the_existing_applets() {
        let wings = (ids(&["workspaces"]), ids(&["audio", "power"]));
        assert_eq!(
            with_applet(Some(wings)),
            (ids(&["workspaces"]), ids(&[APP_ID, "audio", "power"]))
        );
    }

    #[test]
    fn with_applet_does_not_add_it_twice() {
        let wings = (ids(&[APP_ID]), ids(&["power"]));
        assert_eq!(with_applet(Some(wings.clone())), wings);
    }

    /// A panel stored with no wings at all is empty, not unreadable.
    #[test]
    fn with_applet_fills_a_panel_with_no_wings() {
        assert_eq!(with_applet(None), (vec![], ids(&[APP_ID])));
    }

    #[test]
    fn with_applet_counts_the_old_name_as_already_there() {
        let wings = (ids(&[]), ids(&[OLD_APP_ID, "power"]));
        assert_eq!(with_applet(Some(wings.clone())), wings);
    }

    #[test]
    fn the_old_panel_entry_is_renamed_in_place() {
        let mut list = ids(&["audio", OLD_APP_ID, "power"]);
        let mut present = false;
        assert!(rename_applet(&mut list, &mut present));
        assert_eq!(list, ids(&["audio", APP_ID, "power"]));
        assert!(present);

        // Done once, there is nothing left to change.
        assert!(!rename_applet(&mut list, &mut present));
    }

    #[test]
    fn an_old_panel_entry_beside_the_new_one_is_dropped() {
        let mut list = ids(&[OLD_APP_ID, "audio", OLD_APP_ID]);
        let mut present = true;
        assert!(rename_applet(&mut list, &mut present));
        assert_eq!(list, ids(&["audio"]));

        // One list renames it, and the next list then only drops its copy.
        let (mut left, mut right) = (ids(&[OLD_APP_ID]), ids(&[OLD_APP_ID, "power"]));
        let mut present = false;
        assert!(rename_applet(&mut left, &mut present));
        assert!(rename_applet(&mut right, &mut present));
        assert_eq!((left, right), (ids(&[APP_ID]), ids(&["power"])));
    }

    #[test]
    fn a_panel_without_the_old_entry_is_left_alone() {
        let mut list = ids(&["audio", APP_ID, "power"]);
        let mut present = true;
        assert!(!rename_applet(&mut list, &mut present));
        assert_eq!(list, ids(&["audio", APP_ID, "power"]));
    }

    /// A config directory with a `Panel` and a `Dock`, and the function that
    /// opens configs in it.
    fn panels(label: &str) -> (std::path::PathBuf, impl Fn(&str) -> Option<Config>) {
        let root = std::env::temp_dir().join(format!(
            "cosmic-nightlight-test-{}-{label}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let open = {
            let root = root.clone();
            move |name: &str| Config::with_custom_path(name, 1, root.clone()).ok()
        };
        open("com.system76.CosmicPanel")
            .unwrap()
            .set("entries", ids(&["Panel", "Dock"]))
            .unwrap();
        (root, open)
    }

    #[test]
    fn a_panel_from_before_the_rename_is_carried_over_on_disk() {
        let (root, open) = panels("adopt");
        let panel = open("com.system76.CosmicPanel.Panel").unwrap();
        let wings = (ids(&["workspaces"]), ids(&[OLD_APP_ID, "audio", "power"]));
        panel.set("plugins_wings", Some(wings)).unwrap();
        panel.set("plugins_center", Some(ids(&["time"]))).unwrap();
        let dock = open("com.system76.CosmicPanel.Dock").unwrap();
        dock.set("plugins_center", Some(ids(&["app-list", OLD_APP_ID])))
            .unwrap();

        adopt_panel_entry_in(&open, Some(&root.join("cosmic")));

        // Renamed where it first appears, and the second copy dropped.
        assert_eq!(
            panel
                .get::<Option<(Vec<String>, Vec<String>)>>("plugins_wings")
                .unwrap(),
            Some((ids(&["workspaces"]), ids(&[APP_ID, "audio", "power"])))
        );
        assert_eq!(
            panel.get::<Option<Vec<String>>>("plugins_center").unwrap(),
            Some(ids(&["time"]))
        );
        assert_eq!(
            dock.get::<Option<Vec<String>>>("plugins_center").unwrap(),
            Some(ids(&["app-list"]))
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// What the flatpak sees for most people: no list of panels, because it is
    /// only in cosmic-panel's system defaults, and a panel config of the user's
    /// own holding the old name.
    #[test]
    fn a_panel_is_found_without_the_list_of_panels() {
        let root = std::env::temp_dir().join(format!(
            "cosmic-nightlight-test-{}-adopt-unlisted",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let open = |name: &str| Config::with_custom_path(name, 1, root.clone()).ok();
        let panel = open("com.system76.CosmicPanel.Panel").unwrap();
        let wings = (ids(&["workspaces"]), ids(&[OLD_APP_ID, "audio"]));
        panel.set("plugins_wings", Some(wings)).unwrap();
        // Not panels, though their names start the same way.
        std::fs::create_dir_all(root.join("cosmic/com.system76.CosmicPanelButton")).unwrap();
        std::fs::write(root.join("cosmic/com.system76.CosmicPanel.Stray"), "").unwrap();

        assert_eq!(
            panel_names(None, Some(&root.join("cosmic"))),
            ids(&["Panel"])
        );
        adopt_panel_entry_in(&open, Some(&root.join("cosmic")));

        assert_eq!(
            panel
                .get::<Option<(Vec<String>, Vec<String>)>>("plugins_wings")
                .unwrap(),
            Some((ids(&["workspaces"]), ids(&[APP_ID, "audio"])))
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn listed_panels_come_first_and_are_not_repeated() {
        let root = std::env::temp_dir().join(format!(
            "cosmic-nightlight-test-{}-panel-names",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        for panel in ["Dock", "Panel", "Extra"] {
            std::fs::create_dir_all(root.join(format!("{PANEL_CONFIG_PREFIX}{panel}"))).unwrap();
        }
        assert_eq!(
            panel_names(Some(ids(&["Panel", "Dock"])), Some(&root)),
            ids(&["Panel", "Dock", "Extra"])
        );
        assert_eq!(panel_names(Some(ids(&["Panel"])), None), ids(&["Panel"]));
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn panels_are_found_by_directory_only_without_a_list() {
        let root = std::env::temp_dir().join(format!(
            "cosmic-nightlight-test-{}-panel-entries",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        for panel in ["Panel", "Removed"] {
            std::fs::create_dir_all(root.join(format!("{PANEL_CONFIG_PREFIX}{panel}"))).unwrap();
        }
        assert_eq!(
            listed_or_found(Some(ids(&["Panel"])), Some(&root)),
            Some(ids(&["Panel"]))
        );
        assert_eq!(
            listed_or_found(None, Some(&root)),
            Some(ids(&["Panel", "Removed"]))
        );
        std::fs::remove_dir_all(&root).unwrap();
        assert_eq!(listed_or_found(None, Some(&root)), None);
        assert_eq!(listed_or_found(None, None), None);
    }

    #[test]
    fn a_panel_without_the_applet_is_not_written_to() {
        let (root, open) = panels("adopt-untouched");
        let panel = open("com.system76.CosmicPanel.Panel").unwrap();
        panel.set("plugins_center", Some(ids(&["time"]))).unwrap();
        let file = root.join("cosmic/com.system76.CosmicPanel.Panel/v1/plugins_center");
        let before = std::fs::metadata(&file).unwrap().modified().unwrap();

        adopt_panel_entry_in(&open, Some(&root.join("cosmic")));

        assert_eq!(
            std::fs::metadata(&file).unwrap().modified().unwrap(),
            before
        );
        // Never created for a panel that had none of its own.
        assert!(!root
            .join("cosmic/com.system76.CosmicPanel.Panel/v1/plugins_wings")
            .exists());
        assert!(!root
            .join("com.system76.CosmicPanel.Dock/v1/plugins_wings")
            .exists());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_dock_pin_from_before_the_rename_is_carried_over_on_disk() {
        let (root, open) = panels("adopt-pin");
        let dock = open("com.system76.CosmicAppList").unwrap();
        dock.set("favorites", ids(&["firefox", OLD_SETTINGS_APP_ID]))
            .unwrap();

        adopt_dock_pin_in(&dock);

        assert_eq!(
            dock.get::<Vec<String>>("favorites").unwrap(),
            ids(&["firefox", SETTINGS_APP_ID])
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn an_old_dock_pin_is_renamed_in_place() {
        let mut pins = ids(&["firefox", OLD_SETTINGS_APP_ID, "com.system76.CosmicFiles"]);
        assert!(rename_pin(&mut pins));
        assert_eq!(
            pins,
            ids(&["firefox", SETTINGS_APP_ID, "com.system76.CosmicFiles"])
        );
        assert!(!rename_pin(&mut pins));
    }

    #[test]
    fn an_old_dock_pin_beside_the_new_one_is_dropped() {
        let mut pins = ids(&[SETTINGS_APP_ID, "firefox", OLD_SETTINGS_APP_ID]);
        assert!(rename_pin(&mut pins));
        assert_eq!(pins, ids(&[SETTINGS_APP_ID, "firefox"]));
    }

    #[test]
    fn turning_off_schedule_keeps_the_current_tint_state() {
        let night = 23 * 60;
        let day = 12 * 60;
        let base = scheduled(21 * 60, 5 * 60);

        assert_eq!(
            base.override_for_schedule_at(Schedule::Manual, night),
            Override::On,
            "Auto at night should become On so turning the schedule off keeps the tint"
        );
        assert_eq!(
            base.override_for_schedule_at(Schedule::Manual, day),
            Override::Auto,
            "Auto during the day should stay Auto so the screen remains clear"
        );
        assert_eq!(
            Settings {
                tint_override: Override::On,
                ..base
            }
            .override_for_schedule_at(Schedule::Manual, day),
            Override::On,
            "forced On during the day should stay On"
        );
        assert_eq!(
            Settings {
                tint_override: Override::Off,
                ..base
            }
            .override_for_schedule_at(Schedule::Manual, night),
            Override::Auto,
            "forced Off at night should become Auto so the screen stays clear without a stale Off"
        );
    }

    #[test]
    fn switching_to_a_scheduled_mode_leaves_the_override_alone() {
        let day = 12 * 60;
        for tint_override in [Override::Auto, Override::On, Override::Off] {
            let manual = Settings {
                schedule: Schedule::Manual,
                tint_override,
                ..Settings::default()
            };
            assert_eq!(
                manual.override_for_schedule_at(Schedule::Custom, day),
                tint_override
            );
            assert_eq!(
                manual.override_for_schedule_at(Schedule::Solar, day),
                tint_override
            );

            let custom = Settings {
                tint_override,
                ..scheduled(21 * 60, 5 * 60)
            };
            assert_eq!(
                custom.override_for_schedule_at(Schedule::Solar, day),
                tint_override
            );
        }
    }

    #[test]
    fn set_schedule_persists_override_and_schedule() {
        let (keys, handler) = scratch_store("set-schedule");

        // All-day Custom window so the test is independent of the wall clock.
        let mut settings = scheduled(0, 0);
        store_schedule(&handler, settings.schedule);
        store_override(&handler, settings.tint_override);
        assert!(settings.tint_on());

        set_schedule(&handler, &mut settings, Schedule::Manual);
        assert_eq!(settings.schedule, Schedule::Manual);
        assert_eq!(settings.tint_override, Override::On);
        assert!(settings.tint_on());
        let loaded = Settings::load_from(&handler);
        assert_eq!(loaded.schedule, Schedule::Manual);
        assert_eq!(loaded.tint_override, Override::On);
        assert!(loaded.tint_on());

        // Forced off in an active window -> Manual + Auto (stays clear).
        let mut settings = Settings {
            tint_override: Override::Off,
            ..scheduled(0, 0)
        };
        store_schedule(&handler, settings.schedule);
        store_override(&handler, settings.tint_override);
        assert!(!settings.tint_on());

        set_schedule(&handler, &mut settings, Schedule::Manual);
        assert_eq!(settings.schedule, Schedule::Manual);
        assert_eq!(settings.tint_override, Override::Auto);
        assert!(!settings.tint_on());
        let loaded = Settings::load_from(&handler);
        assert_eq!(loaded.schedule, Schedule::Manual);
        assert_eq!(loaded.tint_override, Override::Auto);
        assert!(!loaded.tint_on());

        let _ = std::fs::remove_dir_all(keys);
    }
}
