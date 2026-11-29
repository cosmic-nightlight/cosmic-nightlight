// SPDX-License-Identifier: MPL-2.0

//! Backend bridge from the (unprivileged) GUI/daemon to the privileged
//! `cosmic-ext-nightlight-helper`.
//!
//! Setting the DRM gamma under COSMIC requires root (to switch VTs and grab
//! the DRM master lock), so the GUI never touches DRM directly. Instead it
//! shells out to the helper through `pkexec`; the bundled polkit rule lets
//! members of the `wheel`/`sudo` group run it without a password prompt.
//!
//! Inside a flatpak the same call is prefixed with `flatpak-spawn --host`, so
//! pkexec and the helper both run on the host — the sandbox has no way to hold
//! DRM master itself, whatever permissions it is given. See [`in_flatpak`].
//! Which helper the host runs is then a question of what the user has set up:
//! a root-owned copy at a whitelisted path if they have run the host setup, and
//! otherwise the one bundled in the flatpak, which works but prompts for a
//! password every time. See [`host_helper_path`].
//!
//! Every apply is visible to the user as a brief flicker, so this module also
//! records what is currently on screen ([`applied`] / [`record_applied`]) in the
//! session's runtime directory. Callers consult that record before acting, which
//! keeps them from re-applying — and flickering the screen a second time — a
//! tint one of the other processes has already put up. The record names the
//! displays that were lit as well as the tint, so plugging in a monitor or
//! waking one gets it tinted too; see [`Shown`].
//!
//! An apply that *didn't* happen is recorded there too, and shared for the same
//! reason: a refused password prompt is a fact about the user rather than about
//! whichever process was asking, so all of them have to hear about it. See
//! [`backoff_path`].
//!
//! Which of those password prompts may appear at all is decided by who asked.
//! [`apply_now`] carries a change the user just made and may spend a prompt on
//! it; [`reconcile`] carries a verdict nobody asked for — a schedule boundary, a
//! resume, a snapshot loaded at startup — and may not. So an unset-up host is
//! quiet until someone touches a control, and the settings that outlive an
//! uninstall cannot put a dialog on the screen of their own accord. See
//! [`would_prompt`] and [`defer_without_setup`].
//!
//! [`reconcile`] also notices a resume from suspend, whose modeset drops the
//! gamma LUT we wrote, and discards the record so the tint is pushed again.
//! Every run mode reconciles, so this happens whether or not the daemon is the
//! one doing it.

use std::fs::File;
use std::os::fd::AsRawFd;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use crate::config;

/// Where the helper may live on the host, in priority order. The `.deb` installs
/// to `/usr/bin`; `install.sh` and the flatpak's host setup use `/usr/local/bin`.
/// Both paths are whitelisted by the polkit rule, so either can run without a
/// password — which is why they are tried ahead of the flatpak's own bundled copy
/// (see [`bundled_helper_path`]), which is not.
///
/// Sandboxed, a path only wins if its helper speaks our contract. See
/// [`pick_installed_helper`] for why order alone is not enough.
const HELPER_CANDIDATES: &[&str] = &[
    "/usr/bin/cosmic-ext-nightlight-helper",
    "/usr/local/bin/cosmic-ext-nightlight-helper",
];

/// Where the polkit rule may live on the host. `install.sh` and the flatpak's
/// host setup both write the first; the second is where a distro package would
/// put it. Either one authorizes every path in [`HELPER_CANDIDATES`].
const RULE_CANDIDATES: &[&str] = &[
    "/etc/polkit-1/rules.d/49-cosmic-ext-nightlight.rules",
    "/usr/share/polkit-1/rules.d/49-cosmic-ext-nightlight.rules",
];

/// The path the flatpak's host setup installs to, and so the one to name in an
/// error when nothing is found at all.
const SETUP_INSTALLS_TO: &str = HELPER_CANDIDATES[1];

/// What the displays are currently showing: `None` for a neutral (untinted)
/// ramp, `Some(kelvin)` for a tint at that temperature.
pub type TintState = Option<u32>;

/// What was put on the screen: the tint, its brightness, and the displays that
/// were lit at the time. The shared record holds one, and [`reconcile`] applies
/// when the one it wants has a different tint or brightness, or a display the
/// record lacks.
///
/// The displays are there because the tint lives in each CRTC, so a display
/// that lights up after an apply (one plugged in, or turned back on) can come up
/// without it while the tint and brightness still match. Re-applying is cheap
/// when nothing needed changing: the helper reads the hardware first and skips
/// the VT bounce if every display already shows the ramp. It waits for the
/// displays to settle first, though; see [`DISPLAYS_SETTLE`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Shown {
    state: TintState,
    /// In thousandths, the precision the helper is given it at. Always 1000
    /// when the tint is off, since off ignores it.
    brightness: u32,
    /// The lit connectors, sorted and comma-separated, or `-` for none.
    displays: String,
}

impl Shown {
    fn new(state: TintState, brightness: f32, displays: String) -> Self {
        let brightness = match state {
            Some(_) => (brightness.clamp(0.0, 1.0) * 1000.0).round() as u32,
            None => 1000,
        };
        Shown {
            state,
            brightness,
            displays,
        }
    }

    /// `state` at `brightness`, on the displays lit right now.
    fn now(state: TintState, brightness: f32) -> Self {
        Shown::new(state, brightness, lit_displays())
    }
}

/// True when we are running inside a flatpak sandbox.
///
/// This changes two things. The helper cannot ship *inside* the sandbox and be
/// run from there — setting gamma needs DRM master, which needs `CAP_SYS_ADMIN`,
/// which no sandbox permission grants — so it has to live on the host and be
/// reached through `flatpak-spawn --host`. And because our `/usr` is the flatpak
/// runtime rather than the host's, we cannot stat the host's copy directly.
pub fn in_flatpak() -> bool {
    static IN_FLATPAK: OnceLock<bool> = OnceLock::new();
    *IN_FLATPAK.get_or_init(|| std::path::Path::new("/.flatpak-info").exists())
}

/// Launches a host program and returns immediately, without waiting for it.
///
/// For handing the user off to another application, where the point is that they
/// go and do something there — so the child outliving us is correct, and a
/// window that blocked until they were done would be a bug.
///
/// Sandboxed this needs `flatpak-spawn --host`: the program lives on the host,
/// not in the runtime, and reaching it needs no permission we don't already hold
/// for the helper.
///
/// `activation_token`, when there is one, lets the program's window to the
/// front. The token travels in `XDG_ACTIVATION_TOKEN`, which
/// `flatpak-spawn --host` does not forward from our own environment, so
/// sandboxed it goes on the command line instead.
pub fn spawn_on_host(
    program: &str,
    args: &[&str],
    activation_token: Option<&str>,
) -> Result<(), String> {
    host_command(program, activation_token)
        .args(args)
        .spawn()
        .map(|_| ())
        .map_err(|err| format!("could not start {program}: {err}"))
}

/// The exit status clap gives arguments it does not recognise.
const USAGE_ERROR: i32 = 2;

/// As [`spawn_on_host`], for a program whose newer versions take arguments its
/// older ones refuse. `attempts` runs from most to least wanted; each is tried
/// only once the one before it has exited with a usage error.
///
/// For COSMIC Settings, which grew deeper page subcommands than the ones
/// released. It parses its arguments before looking for a running instance, so
/// an older one refuses straight away, and without raising or opening a window,
/// which leaves the activation token unspent for the next attempt. A newer one
/// either stays open or hands the page to the running instance and exits
/// cleanly; either way nothing more is tried. `flatpak-spawn --host` passes the
/// exit status through, so this works the same sandboxed.
///
/// Every attempt but the last has its stderr dropped, so an older version's
/// usage message does not land in our log as if something had gone wrong.
/// Waiting happens on its own thread, which may outlive the window: it stays
/// until COSMIC Settings closes when we were the ones to start it.
pub fn spawn_on_host_falling_back(
    program: &'static str,
    attempts: &'static [&'static [&'static str]],
    activation_token: Option<String>,
) -> Result<(), String> {
    let Some((args, rest)) = attempts.split_first() else {
        return Ok(());
    };
    if rest.is_empty() {
        return spawn_on_host(program, args, activation_token.as_deref());
    }

    let mut child = host_command(program, activation_token.as_deref())
        .args(*args)
        .stderr(Stdio::null())
        .spawn()
        .map_err(|err| format!("could not start {program}: {err}"))?;

    thread::spawn(move || {
        let refused = child
            .wait()
            .is_ok_and(|status| status.code() == Some(USAGE_ERROR));
        if refused {
            if let Err(err) = spawn_on_host_falling_back(program, rest, activation_token) {
                eprintln!("cosmic-ext-nightlight: {err}");
            }
        }
    });
    Ok(())
}

/// The command for running `program` on the host, carrying `activation_token`
/// as described at [`spawn_on_host`].
fn host_command(program: &str, activation_token: Option<&str>) -> Command {
    if in_flatpak() {
        let mut command = Command::new("flatpak-spawn");
        command.arg("--host");
        if let Some(token) = activation_token {
            command.arg(format!("--env=XDG_ACTIVATION_TOKEN={token}"));
        }
        command.arg(program);
        command
    } else {
        let mut command = Command::new(program);
        if let Some(token) = activation_token {
            command.env("XDG_ACTIVATION_TOKEN", token);
        }
        command
    }
}

/// Runs `test <flag> <path>` on the host, for probing paths our own filesystem
/// view cannot see. Any failure to even launch the probe counts as "no".
fn host_test(flag: &str, path: &str) -> bool {
    Command::new("flatpak-spawn")
        .args(["--host", "test", flag, path])
        .status()
        .map(|status| status.success())
        .unwrap_or(false)
}

/// Whether the host has something to run at `path`.
fn host_has_executable(path: &str) -> bool {
    host_test("-x", path)
}

/// As [`host_has_executable`], for a file that is meant to be read rather than
/// run — the polkit rule is `0644`, so `test -x` would miss it.
fn host_has_file(path: &str) -> bool {
    host_test("-f", path)
}

/// Whether `dir` is a directory on the host. Answerable even about one closed to
/// us, since stat-ing a directory needs search permission on its parent rather
/// than on the directory itself.
fn host_has_dir(dir: &str) -> bool {
    host_test("-d", dir)
}

/// Whether the host lets *us* look inside `dir`. On a directory the execute bit
/// is search permission, which is what every stat of a path below it needs.
fn host_can_search(dir: &str) -> bool {
    host_test("-x", dir)
}

/// What looking for one polkit rule turned up.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RuleProbe {
    /// The rule is there.
    Present,
    /// It is not: the directory that would hold it is open to us, and does not.
    Absent,
    /// No answer. That directory cannot be searched from here, so a rule sitting
    /// in it looks exactly like one that was never installed.
    Unreadable,
}

/// Looks for one polkit rule on the host, keeping "not there" apart from
/// "cannot look".
///
/// `test -f` needs search permission on every directory along the way and
/// answers false when it is missing either the file or the permission — two
/// results that mean opposite things to a caller, which is why they cannot be
/// left folded together here.
fn probe_rule(path: &str) -> RuleProbe {
    if host_has_file(path) {
        return RuleProbe::Present;
    }
    let Some(dir) = std::path::Path::new(path)
        .parent()
        .and_then(std::path::Path::to_str)
    else {
        return RuleProbe::Absent;
    };
    // A directory that is there but closed to us is the case this exists for. One
    // that is not there at all holds no rule and is a genuine `Absent`; `test -x`
    // alone cannot tell those apart, since both come back false.
    if host_has_dir(dir) && !host_can_search(dir) {
        return RuleProbe::Unreadable;
    }
    RuleProbe::Absent
}

/// Whether the host carries the rule that makes the whitelisted helper paths
/// password-less. Without it those paths are just ordinary programs, and pkexec
/// prompts for every apply.
///
/// A rule we cannot see counts as installed. That is not optimism, it is the only
/// safe way round. Polkit's own `/etc/polkit-1/rules.d` — where both the setup and
/// `install.sh` write — is `0750 root:polkitd` across the Debian family, so the
/// probe cannot see a rule sitting in it on very nearly every host this build runs
/// on. And being wrong in that direction is far the more expensive of the two:
/// [`HostSetup::Needed`] is what routes an apply through the setup program, whose
/// path inside the flatpak no rule whitelists, so a false `Needed` *causes* a
/// password prompt on every single change — the exact thing a missing rule was
/// being looked for in order to prevent. A false `Ready` costs only a setup offer
/// withheld from a host that was going to keep prompting either way.
fn host_has_polkit_rule() -> bool {
    RULE_CANDIDATES
        .iter()
        .map(|path| probe_rule(path))
        .any(counts_as_installed)
}

/// Whether one candidate's probe counts as the rule being installed. See
/// [`host_has_polkit_rule`] for why "cannot look" lands on the yes side.
fn counts_as_installed(probe: RuleProbe) -> bool {
    probe != RuleProbe::Absent
}

/// One of our own `/app/libexec` programs, named by its path *on the host* —
/// our sandbox-internal paths mean nothing to a process spawned outside.
///
/// `/.flatpak-info` records the location as `app-path`, already resolved to the
/// running commit, so this needs to know neither where flatpak keeps its
/// installations (per-user or system) nor which commit is current.
fn bundled_host_path(program: &str) -> Option<String> {
    let info = std::fs::read_to_string("/.flatpak-info").ok()?;
    let app_path = info
        .lines()
        .find_map(|line| line.trim().strip_prefix("app-path="))?;
    Some(format!("{app_path}/libexec/{program}"))
}

/// The helper we ship inside the flatpak, as the host sees it.
fn bundled_helper_path() -> Option<String> {
    bundled_host_path("cosmic-ext-nightlight-helper")
}

/// What probing the host turned up — which decides whether the answer is worth
/// remembering. See [`host_helper_path`].
enum HostHelper {
    /// A polkit-whitelisted path. Applies cost no password, and nothing the user
    /// can do later improves on that, so this answer is final.
    Whitelisted(String),
    /// A polkit-whitelisted path whose helper is too old for our command line,
    /// with no current one at any other whitelisted path. Running the host setup
    /// installs a current one, so this answer can go out of date too.
    Outdated(String),
    /// Our own bundled copy. It works, but no rule names its path, so pkexec
    /// prompts every time — and running the host setup replaces it with a
    /// whitelisted path. This answer can therefore go out of date.
    Bundled(String),
    /// Nothing anywhere: no host install, and our own copy unreachable.
    Missing,
}

/// Probes the host for a helper, in preference order, because our own `/usr` is
/// the flatpak runtime rather than the host's.
///
/// The whitelisted paths come first so a set-up system never falls back. Our
/// bundled copy is the last resort and is deliberately still *usable*: the app
/// tints the screen before the host setup has ever been run rather than failing
/// outright. The setup stops the prompting; it does not unlock the feature.
///
/// Costs one or two `flatpak-spawn`s per candidate (a stat, then `--version` for
/// one that is there). See [`host_helper_path`] for when that is paid.
fn probe_host_helper() -> HostHelper {
    let installed = HELPER_CANDIDATES
        .iter()
        .filter(|candidate| host_has_executable(candidate))
        .map(|candidate| (*candidate, host_helper_contract(candidate)));
    if let Some(found) = pick_installed_helper(installed) {
        return found;
    }
    if let Some(bundled) = bundled_helper_path() {
        if host_has_executable(&bundled) {
            return HostHelper::Bundled(bundled);
        }
    }
    HostHelper::Missing
}

/// Picks from the whitelisted helpers found on the host, given in
/// [`HELPER_CANDIDATES`] order with the contract each one reported: the first
/// that speaks ours, or else the first one found, as [`HostHelper::Outdated`].
///
/// Taking the first one found regardless trapped anyone with an old `.deb` still
/// installed. Its `/usr/bin` helper read as outdated, so every apply went through
/// the setup, which installs to `/usr/local/bin` and so could never fix it. That
/// was a password prompt on every change, and a contract bump would have done
/// the same to every `.deb` user running the flatpak alongside.
///
/// Lazy over `found`, so a current helper at the first path costs no
/// `--version` for the second.
fn pick_installed_helper<'a>(
    found: impl IntoIterator<Item = (&'a str, Option<u32>)>,
) -> Option<HostHelper> {
    let mut first_outdated = None;
    for (path, contract) in found {
        if contract.is_some_and(|contract| contract >= nightlight_core::HELPER_CONTRACT) {
            return Some(HostHelper::Whitelisted(path.to_string()));
        }
        first_outdated.get_or_insert(path);
    }
    first_outdated.map(|path| HostHelper::Outdated(path.to_string()))
}

/// The helper resolved for a sandboxed apply, once that answer is worth keeping.
/// Empty outside a flatpak, where resolution is a cheap local `stat`.
static HOST_HELPER: Mutex<Option<String>> = Mutex::new(None);

/// The helper to run for a sandboxed apply, remembering the answer only once it
/// is final.
///
/// A [`HostHelper::Whitelisted`] result cannot be improved on, so it is kept and
/// the probes are paid once. Anything else is re-probed on every apply, which is
/// what makes the host setup take effect *without restarting the app*: the setup
/// is offered from inside the running app, so an answer cached before it ran
/// would otherwise keep prompting for a password afterwards and read as a setup
/// that silently failed.
///
/// The cost is bounded and lands in the right place — two `flatpak-spawn`s per
/// apply, paid only while degraded, where a password prompt already dwarfs them.
fn host_helper_path() -> String {
    if let Some(path) = HOST_HELPER.lock().ok().and_then(|held| held.clone()) {
        return path;
    }
    match probe_host_helper() {
        HostHelper::Whitelisted(path) => {
            if let Ok(mut held) = HOST_HELPER.lock() {
                *held = Some(path.clone());
            }
            path
        }
        HostHelper::Outdated(path) | HostHelper::Bundled(path) => path,
        // Name the path the setup installs to, so pkexec's error points at what
        // is missing rather than at a sandbox-internal path meaningless outside.
        HostHelper::Missing => SETUP_INSTALLS_TO.to_string(),
    }
}

/// Drops everything remembered about the host, so the next question resolves
/// from scratch.
///
/// Called whenever an apply fails, because the cheap explanation for a helper
/// that worked and then didn't is that it is no longer there — a `.deb` upgrade
/// swapping it out mid-flight, or an uninstall. Without this, the one answer we
/// treat as final could wedge a long-running instance until it was restarted.
///
/// Most failures are something else entirely (a dismissed password prompt,
/// displays asleep, the session not foreground), and for those this is merely one
/// re-probe on the next attempt — already damped by the retry backoff.
fn forget_host_helper() {
    if let Ok(mut held) = HOST_HELPER.lock() {
        *held = None;
    }
    HOST_SETUP_READY.store(false, Ordering::Relaxed);
}

/// What the GUI should offer the user about the host-side helper.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HostSetup {
    /// Nothing to offer. Not sandboxed at all, or a host helper is installed and
    /// still speaks our contract.
    Ready,
    /// Sandboxed without a working host install: no helper at a whitelisted path,
    /// or one with no polkit rule to make it password-less. Everything works, but
    /// a change has to ask for the one-time permission before it lands, and asks
    /// again on the next change until it is granted.
    Needed,
    /// A host helper is installed, but it predates the command line this build
    /// sends it. Installed once by an older release and never refreshed since.
    Outdated,
}

/// Set once the host has been found fully set up. That is the one answer worth
/// remembering, for the same reason [`host_helper_path`] only remembers a
/// whitelisted path: nothing the user can do improves on it, while re-deriving it
/// costs round trips out of the sandbox.
static HOST_SETUP_READY: AtomicBool = AtomicBool::new(false);

/// Whether to offer the user the one-time host setup, and which way to word it.
///
/// Every answer but [`HostSetup::Ready`] is re-probed rather than held, because
/// those are precisely the answers something else may have just made stale — our
/// own other processes above all. The setup is offered from the settings window,
/// but the applet and the daemon steer their applies by the same verdict and each
/// works it out separately. Holding a `Needed` there left the applet sending
/// applies through the setup program long after the settings window had finished
/// the setup, and the setup program's path is inside the flatpak, which no rule
/// whitelists — so it charged the user a second password prompt for the privilege
/// of re-installing what was already installed.
///
/// The re-probe is a handful of `flatpak-spawn`s, paid once a tick and only while the app
/// is unconfigured — which is exactly the state in which every one of those ticks
/// is otherwise liable for a password prompt.
pub fn host_setup() -> HostSetup {
    if HOST_SETUP_READY.load(Ordering::Relaxed) {
        return HostSetup::Ready;
    }
    let state = probe_host_setup();
    if state == HostSetup::Ready {
        HOST_SETUP_READY.store(true, Ordering::Relaxed);
        // The setup that just finished is what takes the old flatpak's uninstall
        // cleanup off the host, and that is what this was waiting for.
        retire_old_flatpak();
    }
    state
}

/// The path unit of the uninstall cleanup that the host setup of a 0.6 flatpak
/// installed. See [`retire_old_flatpak`].
const OLD_CLEANUP_UNIT: &str = "/etc/systemd/system/cosmic-nightlight-cleanup.path";

/// Guards [`retire_old_flatpak`] against running twice at once in one process.
static RETIRING_OLD_FLATPAK: AtomicBool = AtomicBool::new(false);

/// Uninstalls the flatpak from before 0.7.0, which had another app ID.
///
/// Flatpak treats a new ID as a new app, so installing this version leaves the
/// old one installed beside it: a second Night Light in the launcher and in the
/// applet picker, reading settings this one no longer writes. Nothing in flatpak
/// connects the two, so the new one removes the old.
///
/// By the time this runs, [`crate::migrate`] has carried over everything the old
/// one had, and the panel entry has been renamed, so cosmic-panel is no longer
/// starting the old applet.
///
/// It waits while the old flatpak's own uninstall cleanup is still on the host.
/// That cleanup reacts to the uninstall by resetting the screen's colors through
/// the old helper, which would blink the screen and take the tint away with the
/// night light on. Our host setup removes that cleanup (`remove_old_install` in
/// flatpak-host-setup.sh), and [`host_setup`] calls this again once it has. A
/// flatpak that never ran the old setup has no cleanup to wait for.
///
/// Costs nothing for anyone who never had the old one: without its settings
/// directory this returns before running a single command. Once the old flatpak
/// is found gone, a marker in our data directory stops the question being asked
/// again. The work happens on a thread, since it is several commands on the host
/// and no run mode should wait for them.
///
/// `--noninteractive` keeps this silent. A system-wide install is removed for
/// an administrator, as flatpak's own rule allows, and anyone else is left with
/// the old one rather than shown a password prompt they did not ask for.
pub fn retire_old_flatpak() {
    if !in_flatpak() || !had_old_app_id() || old_flatpak_marker().is_some_and(|m| m.exists()) {
        return;
    }
    if RETIRING_OLD_FLATPAK.swap(true, Ordering::Relaxed) {
        return;
    }
    thread::spawn(|| {
        retire_old_flatpak_now();
        RETIRING_OLD_FLATPAK.store(false, Ordering::Relaxed);
    });
}

/// Whether the setup this flatpak offers is, to the user, finishing an update.
///
/// Anyone who used Night Light before 0.7.0 has seen a setup already, and a
/// second one worded as a first-time permission reads like the upgrade failed.
/// Their settings under the old app ID give them away, and stay true for good,
/// which is fine: the update wording still fits a setup asked for again later.
pub fn setup_is_update() -> bool {
    static ANSWER: OnceLock<bool> = OnceLock::new();
    *ANSWER.get_or_init(|| in_flatpak() && had_old_app_id())
}

/// Whether this user has settings under the old app ID, which anyone who ran
/// the old flatpak does.
fn had_old_app_id() -> bool {
    crate::autostart::config_home().is_some_and(|home| had_old_app_id_in(&home))
}

fn had_old_app_id_in(config_home: &std::path::Path) -> bool {
    config_home.join("cosmic").join(config::OLD_APP_ID).is_dir()
}

/// The file that records the old flatpak as gone. In the sandbox this is under
/// `~/.var/app/<our ID>/data`, so it lasts as long as our own install does.
fn old_flatpak_marker() -> Option<PathBuf> {
    let data_home = std::env::var_os("XDG_DATA_HOME").filter(|dir| !dir.is_empty())?;
    Some(PathBuf::from(data_home).join("old-flatpak-retired"))
}

/// The installations that have the old flatpak, or `None` if flatpak could not
/// be asked. A list we could not get says nothing about what is installed.
fn list_old_flatpak() -> Option<Vec<String>> {
    let listed = Command::new("flatpak-spawn")
        .args(["--host", "flatpak", "list", "--app"])
        .arg("--columns=application,installation")
        .stderr(Stdio::null())
        .output()
        .ok()?;
    listed
        .status
        .success()
        .then(|| old_flatpak_installations(&String::from_utf8_lossy(&listed.stdout)))
}

fn retire_old_flatpak_now() {
    let Some(installations) = list_old_flatpak() else {
        return;
    };

    if installations.is_empty() {
        if let Some(marker) = old_flatpak_marker() {
            if let Some(dir) = marker.parent() {
                let _ = std::fs::create_dir_all(dir);
            }
            let _ = std::fs::write(marker, "");
        }
        return;
    }
    if host_has_file(OLD_CLEANUP_UNIT) {
        return;
    }

    // Whatever of the old one is still running would be left without its files.
    let _ = Command::new("flatpak-spawn")
        .args(["--host", "flatpak", "kill", config::OLD_APP_ID])
        .stderr(Stdio::null())
        .status();

    for installation in installations {
        let removed = Command::new("flatpak-spawn")
            .args(["--host", "flatpak", "uninstall", "--noninteractive", "-y"])
            .arg("--delete-data")
            .arg(installation_flag(&installation))
            .arg(config::OLD_APP_ID)
            .stdout(Stdio::null())
            .status();
        // The applet, the settings window and the service each do this when the
        // setup lands, so another of them can get there first. Its uninstall
        // makes ours fail, and that is not worth reporting.
        let removed_elsewhere =
            || list_old_flatpak().is_some_and(|left| !left.contains(&installation));
        match removed {
            Ok(status) if status.success() => println!(
                "cosmic-ext-nightlight: removed the flatpak from before 0.7.0 ({installation})"
            ),
            Ok(_) | Err(_) if removed_elsewhere() => {}
            Ok(status) => eprintln!(
                "cosmic-ext-nightlight: could not remove the flatpak from before 0.7.0 \
                 ({installation}): {status}"
            ),
            Err(err) => eprintln!(
                "cosmic-ext-nightlight: could not remove the flatpak from before 0.7.0 \
                 ({installation}): {err}"
            ),
        }
    }
}

/// The installations that have the old flatpak, from the output of
/// `flatpak list --app --columns=application,installation`.
///
/// The ID has to match whole, so that only the old app is ever uninstalled:
/// not this one, and not an app whose ID merely starts the same way.
fn old_flatpak_installations(listing: &str) -> Vec<String> {
    listing
        .lines()
        .filter_map(|line| {
            let mut columns = line.split('\t').map(str::trim);
            let application = columns.next()?;
            let installation = columns.next()?;
            (application == config::OLD_APP_ID && !installation.is_empty())
                .then(|| installation.to_string())
        })
        .collect()
}

/// The `flatpak` option that names an installation from that column.
fn installation_flag(installation: &str) -> String {
    match installation {
        "user" => "--user".to_string(),
        "system" => "--system".to_string(),
        custom => format!("--installation={custom}"),
    }
}

fn probe_host_setup() -> HostSetup {
    // The `.deb` ships the GUI and the helper in one package, so they cannot
    // disagree and there is nothing to install.
    if !in_flatpak() {
        return HostSetup::Ready;
    }
    match probe_host_helper() {
        // A helper at a whitelisted path is only half the setup: the rule is what
        // makes that path password-less, and without it every apply still prompts
        // — the exact thing the setup exists to stop. Checking the helper alone
        // called such a host `Ready`, which is also what stops
        // `privileged_program` routing through the setup, so the missing half
        // never got installed and the prompting had no end.
        //
        // Half-installed is reachable in ordinary use: the setup writes the two
        // separately and is deliberately non-fatal when only the second fails, and
        // an uninstall can take away either one.
        HostHelper::Whitelisted(_) if host_has_polkit_rule() => HostSetup::Ready,
        // Either too old to understand us, or old enough to predate `--version`
        // entirely. Same remedy, so the same answer.
        HostHelper::Outdated(_) if host_has_polkit_rule() => HostSetup::Outdated,
        HostHelper::Whitelisted(_)
        | HostHelper::Outdated(_)
        | HostHelper::Bundled(_)
        | HostHelper::Missing => HostSetup::Needed,
    }
}

/// Whether a privileged call would put a password prompt on the screen right
/// now.
///
/// [`HostSetup::Ready`] is exactly the state in which it would not: a helper
/// sitting at a path the polkit rule whitelists, speaking a command line this
/// build still knows. Every other answer routes the call through the setup
/// program instead — see [`privileged_program`] — whose path inside the flatpak
/// no rule can name, so it asks. Unsandboxed there is nothing to install and the
/// answer is always `Ready`.
///
/// Neither install helps a user the rule does not cover, though. It only lets
/// members of `sudo` and `wheel` through, so for anyone else every call asks,
/// and for an account that isn't an administrator it asks for a password that
/// account doesn't have.
fn would_prompt() -> bool {
    host_setup() != HostSetup::Ready || !in_passwordless_group()
}

/// The groups `polkit/49-cosmic-ext-nightlight.rules` lets run the helper without a
/// password. Keep the two in step.
const PASSWORDLESS_GROUPS: [&str; 2] = ["sudo", "wheel"];

/// Whether the user is in one of [`PASSWORDLESS_GROUPS`].
///
/// Asked of the host, because a flatpak's own group list can't name the host's
/// groups. Asked by user name, because polkit checks the group database rather
/// than the groups this session started with, so someone just added to `sudo`
/// counts straight away. Learned once per process.
///
/// Answers yes when `id` can't tell us, which is how this behaved before it
/// asked: the cost of being wrong that way is the prompt it always had.
fn in_passwordless_group() -> bool {
    static ANSWER: OnceLock<bool> = OnceLock::new();
    *ANSWER.get_or_init(|| {
        let mut command = host_command("id", None);
        command.arg("-Gn");
        if let Ok(user) = std::env::var("USER") {
            command.arg("--").arg(user);
        }
        let output = match command.stderr(Stdio::null()).output() {
            Ok(output) if output.status.success() => output,
            _ => return true,
        };
        let member = lists_a_passwordless_group(&String::from_utf8_lossy(&output.stdout));
        if !member {
            println!(
                "backend: not in sudo or wheel, so changes nobody asked for will wait rather than ask for a password"
            );
        }
        member
    })
}

/// Whether `id -Gn` output names one of [`PASSWORDLESS_GROUPS`].
fn lists_a_passwordless_group(groups: &str) -> bool {
    groups
        .split_whitespace()
        .any(|group| PASSWORDLESS_GROUPS.contains(&group))
}

/// Stands the stored settings down to what the host can actually deliver:
/// parking a schedule with no setup under it until the setup lands, and dropping
/// a force-on the same missing setup makes undeliverable.
///
/// Both exist because the config outlives the app. It lives in the user's own
/// `~/.config/cosmic`, which survives uninstalling the flatpak, so reinstalling
/// brings back settings that were fine under the previous install and have
/// nothing underneath them now.
///
/// Every run mode does this on its tick, next to [`config::expire_override`], so
/// it happens whichever part of the app is running.
pub fn defer_without_setup(
    handler: &Option<cosmic::cosmic_config::Config>,
    settings: &mut config::Settings,
) {
    // One probe for both halves. Unset-up it costs round trips out of the
    // sandbox, and asking twice a tick would double them for one answer.
    let ready = settings_deliverable(host_setup());
    defer_schedule(handler, settings, ready);
    drop_undeliverable_override(handler, settings, ready);
}

/// Whether the stored settings have a host setup under them, for
/// [`defer_without_setup`].
///
/// Only a host with no setup at all stands them down. An outdated one keeps
/// them, because a flatpak update leaves the instances that were already
/// running on the old build: the panel applet above all, which cosmic-panel
/// does not restart. That build reads the same helper as current, since it
/// speaks the old contract, and restores whatever this one parks. Parking here
/// set the two flipping the schedule between manual and its own value on every
/// tick, and each time it read as manual the old applet cleared the screen and
/// put the tint back a moment later.
///
/// Keeping them costs nothing the parking was protecting against. An outdated
/// host still holds every unasked apply back, as [`would_prompt`] treats
/// anything but [`HostSetup::Ready`] as a password prompt, so a schedule left
/// in place cannot prompt at sunset. It also hands back a schedule an earlier
/// build parked on an outdated host, as the deferral already does once the
/// setup lands.
fn settings_deliverable(setup: HostSetup) -> bool {
    setup != HostSetup::Needed
}

/// Parks a schedule that has no host setup under it, and restores it once the
/// setup lands.
///
/// A schedule is the one setting that acts while nobody is watching, which makes
/// it the one that must not outlive the helper that lets it act silently.
/// Choosing a schedule in the settings window is already gated on the setup, but
/// a schedule can also arrive *already stored* — see [`defer_without_setup`] —
/// and left alone it would fire a password prompt at sunset with the user away
/// from the screen, exactly what the setup exists to prevent.
///
/// So the schedule drops to `Manual` and is remembered rather than discarded: the
/// user gets their schedule back when the setup completes instead of having to
/// notice it was silently turned off and pick it again.
fn defer_schedule(
    handler: &Option<cosmic::cosmic_config::Config>,
    settings: &mut config::Settings,
    ready: bool,
) {
    let Some(next) = deferral(ready, settings.schedule, settings.deferred_schedule) else {
        return;
    };

    settings.schedule = next.schedule;
    settings.deferred_schedule = next.deferred;
    config::store_schedule(handler, next.schedule);
    config::store_deferred_schedule(handler, next.deferred);
}

/// Drops a stored force-on the host has no way to act on, so the app comes up
/// describing the screen the user is actually looking at.
///
/// An override survives an uninstall exactly as a schedule does, and a reinstall
/// inherits it the same way. [`reconcile`] will not spend a password prompt
/// putting it back up, which is what keeps the reinstall quiet — but left
/// standing it would leave the applet showing a moon over an untinted screen,
/// and a toggle offering to turn *off* a night light that was never on. That
/// click goes through [`apply_now`], which does prompt, so the stale setting
/// would have cost a password prompt after all, just later and for no change.
///
/// Unlike the schedule this is dropped rather than parked. An override is a
/// decision about *right now*, taken in a session that has since ended; handing
/// it back at the end of a setup hours later is not what its owner asked for,
/// and by then they will have set whatever they meant with the toggle anyway.
fn drop_undeliverable_override(
    handler: &Option<cosmic::cosmic_config::Config>,
    settings: &mut config::Settings,
    ready: bool,
) {
    // The free test first, so a settled tick — which is every tick but the one
    // that changes something — reaches neither the lock nor the record.
    if !undeliverable_override(ready, settings.tint_override) {
        return;
    }
    // Then the lock, and only then the record, in that order. An apply in flight
    // is one the user is answering for as we ask: its override was written by a
    // toggle a moment ago and its record is not written yet, so the test below
    // would read it as stale state and take the tint away from under someone
    // part-way through typing a password for it. Asking the lock first also
    // closes the gap the other way round, since an applier holds it across its
    // own `record_applied` — a lock that is free means the record it wrote is
    // already there to be read.
    if apply_in_flight() {
        return;
    }
    // A tint already on screen is the one thing that makes a force-on
    // deliverable without the setup, and it is reachable: a host the setup
    // cannot write to — `/usr/local` read-only, say — falls back to the bundled
    // helper, which works and charges a password prompt per change. Someone who
    // has just paid one to warm their screen must not have it taken away on the
    // next tick, and be charged a second prompt to put it back.
    if applied().is_some_and(|shown| shown.state.is_some()) {
        return;
    }
    // The same goes for a tint the flatpak from before 0.7.0 put up. Its record
    // is out of sight of `applied`, so without this everyone who upgraded with
    // the tint forced on had it turned off before they had finished the setup.
    if old_flatpak_shows_tint() {
        return;
    }

    settings.tint_override = config::Override::Auto;
    config::store_override(handler, config::Override::Auto);
}

/// Whether the flatpak from before 0.7.0 recorded a tint on screen.
///
/// Flatpak gives each app a private runtime directory, kept on the host under
/// `$XDG_RUNTIME_DIR/.flatpak/<app ID>/xdg-run`, so the old app's record of what
/// it put up can only be read through the host. Its format has not changed.
///
/// Asked once per process, and only by someone who had the old app. The runtime
/// directory goes a few seconds after the last logout, so a record found here
/// is from this session, or at worst from a quick logout and back in, where the
/// tint is put back once the setup is done anyway.
fn old_flatpak_shows_tint() -> bool {
    static ANSWER: OnceLock<bool> = OnceLock::new();
    *ANSWER.get_or_init(|| {
        if !in_flatpak() || !had_old_app_id() {
            return false;
        }
        let Some(runtime_dir) = std::env::var_os("XDG_RUNTIME_DIR") else {
            return false;
        };
        let record = PathBuf::from(runtime_dir)
            .join(".flatpak")
            .join(config::OLD_APP_ID)
            .join("xdg-run")
            .join("cosmic-nightlight-shown");
        let mut command = host_command("cat", None);
        command.arg("--").arg(record);
        match command.stderr(Stdio::null()).output() {
            Ok(output) if output.status.success() => {
                parse_shown(&String::from_utf8_lossy(&output.stdout))
                    .is_some_and(|shown| shown.state.is_some())
            }
            _ => false,
        }
    })
}

/// Whether a stored override asks for something this host has no way to deliver.
///
/// Only a force-*on* ever does. `Off` and `Auto` ask for nothing privileged that
/// the schedule deferral above hasn't already covered, and `Auto` is the value
/// the drop writes — rewriting it would have every tick waking the config watch
/// in the other two processes.
///
/// Split from the config writes, and from the two records the caller consults
/// around it, so the rule can be tested without a host to probe or a store to
/// write to.
fn undeliverable_override(ready: bool, tint_override: config::Override) -> bool {
    !ready && tint_override == config::Override::On
}

/// The schedule and its parked companion after a deferral pass.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ScheduleDeferral {
    schedule: config::Schedule,
    deferred: Option<config::Schedule>,
}

/// What [`defer_schedule`] should write, or `None` when the two values already
/// agree with the host — which is every tick but the one that changes something,
/// so the common path writes nothing.
///
/// Split from the config writes so the decision can be tested without a host to
/// probe or a config store to write to.
fn deferral(
    ready: bool,
    schedule: config::Schedule,
    deferred: Option<config::Schedule>,
) -> Option<ScheduleDeferral> {
    if !ready {
        // Park whatever is live. If something was parked already, the live
        // schedule is the more recent intent and replaces it.
        (schedule != config::Schedule::Manual).then_some(ScheduleDeferral {
            schedule: config::Schedule::Manual,
            deferred: Some(schedule),
        })
    } else {
        // Hand the parked schedule back, unless one is live already. That one
        // was picked since, in the settings window that ran the setup, so it is
        // the more recent intent, and restoring the parked one over it would
        // undo the user's choice on the next tick.
        deferred.map(|parked| ScheduleDeferral {
            schedule: if schedule == config::Schedule::Manual {
                parked
            } else {
                schedule
            },
            deferred: None,
        })
    }
}

/// Asks the installed helper which command line it speaks. Needs no privilege,
/// so no pkexec and no prompt.
fn host_helper_contract(path: &str) -> Option<u32> {
    let output = Command::new("flatpak-spawn")
        .args(["--host", path, "--version"])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    nightlight_core::parse_contract(&String::from_utf8_lossy(&output.stdout))
}

/// What the settings row says when the setup never got as far as asking, because
/// the user had already turned down a prompt it would only have repeated.
/// Worded as what happened from where they were sitting: they dismissed the
/// dialog that would have authorized this.
const PROMPT_DISMISSED: &str = "the password prompt was dismissed";

/// Runs the one-time host setup: copies our bundled helper to a root-owned path
/// and installs the polkit rule beside it. Costs exactly one password prompt,
/// after which applies stop prompting.
///
/// Takes the apply lock, so its prompt cannot land on top of one an apply is
/// already showing. Without that the two ran on different threads with nothing
/// between them, and picking a schedule while a toggle's prompt was still up put
/// a second dialog on the screen beside the first.
///
/// **Blocks** on the lock and on the prompt, so callers must keep it off the UI
/// thread.
pub fn run_host_setup() -> Result<(), String> {
    if !in_flatpak() {
        return Err("the host setup applies to the flatpak build only".to_string());
    }
    // Sampled before the wait for the lock, because it is the moment the *user*
    // asked that decides whether a refusal arriving in the meantime answers this
    // request too.
    let requested_at = SystemTime::now();
    let script = bundled_host_path("cosmic-ext-nightlight-setup")
        .ok_or("could not find the setup program inside the flatpak")?;

    with_apply_lock(|| {
        // Whoever held the lock may have been turned down while we waited. The
        // setup asks for the very same credential, so putting it up now would be
        // re-asking a question just answered — which from the user's side is the
        // dialog they cancelled coming straight back.
        if refused_since(requested_at) {
            return Err(PROMPT_DISMISSED.to_string());
        }

        let status = Command::new("flatpak-spawn")
            .args(["--host", "pkexec", &script])
            .status()
            .map_err(|err| format!("could not reach the host ({err})"))?;

        // Whether or not it succeeded, what is installed may have moved.
        forget_host_helper();

        if status.success() {
            clear_backoff();
            return Ok(());
        }
        Err(match status.code() {
            // pkexec's own codes, distinct from anything the script returns (it
            // exits 0 or 1). See `PKEXEC_DISMISSED` for what each one covers.
            //
            // Both are the user declining, and recording that is what stops the
            // applies queued behind us from spending the same refusal again.
            Some(PKEXEC_DISMISSED) => {
                note_auth_refusal();
                PROMPT_DISMISSED.to_string()
            }
            Some(PKEXEC_NOT_AUTHORIZED) => {
                note_auth_refusal();
                "authentication failed, or the setup could not be run on the host".to_string()
            }
            _ => format!("the setup exited with {status}"),
        })
    })
}

/// Resolves the helper path: the first candidate that exists is used, falling
/// back to the `.deb`'s path so pkexec produces a clear error naming it.
///
/// Unsandboxed this re-checks every call, which is a cheap local `stat`, so an
/// install or removal is picked up without restarting. Sandboxed the same
/// question costs a round trip out of the sandbox — see [`host_helper_path`].
///
/// The `COSMIC_EXT_NIGHTLIGHT_HELPER` override is handled a level up, in
/// [`privileged_program`], so that it wins over the setup routing too.
fn helper_path() -> String {
    if in_flatpak() {
        return host_helper_path();
    }
    for candidate in HELPER_CANDIDATES {
        if std::path::Path::new(candidate).exists() {
            return candidate.to_string();
        }
    }
    if let Some(beside) = libexec_helper_path().filter(|path| path.exists()) {
        return beside.to_string_lossy().into_owned();
    }
    HELPER_CANDIDATES[0].to_string()
}

/// The helper in the `libexec` directory beside our own `bin`, for a package
/// that installs to a prefix of its own instead of `/usr`.
///
/// This is the Nix package: NixOS has no `/usr/bin`, and the helper lives in the
/// same store path as we do. Its NixOS module writes a polkit rule naming that
/// exact path, so it runs without a password like the fixed paths do. It comes
/// after them so a development build run from `target/` still uses an installed
/// helper rather than its own copy, which no rule names.
fn libexec_helper_path() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    libexec_helper_beside(&exe)
}

/// The path [`libexec_helper_path`] looks at for a given binary. Split out so it
/// can be tested without depending on where the test binary lives.
fn libexec_helper_beside(exe: &std::path::Path) -> Option<PathBuf> {
    let prefix = exe.parent()?.parent()?;
    Some(prefix.join("libexec").join("cosmic-ext-nightlight-helper"))
}

/// The graphical-session VT, as the `--session-vt` argument to the helper, or
/// an empty vec if `XDG_VTNR` is unset (no local VT — best-effort, the helper
/// then snapshots the foreground VT). `pkexec` strips the environment, so this
/// has to be passed explicitly rather than inherited.
///
/// Flatpak passes `XDG_VTNR` into the sandbox, so this works there too — which
/// matters, because the host side of `flatpak-spawn --host` does *not* inherit
/// it and could not work the VT out for itself.
fn session_vt_args() -> Vec<String> {
    match std::env::var("XDG_VTNR") {
        Ok(vt) if !vt.is_empty() => vec!["--session-vt".to_string(), vt],
        _ => Vec::new(),
    }
}

/// What the privileged call should run, and whether that program also installs.
///
/// Sandboxed and not yet set up, this is the setup program rather than the helper
/// — it installs, then forwards the same arguments on to what it installed. The
/// user was going to be asked for a password by this call either way, so spending
/// that one prompt on both the change and the setup is strictly better than
/// spending it on the change alone and asking again next time.
///
/// A stale contract routes here too: an old helper would reject arguments it does
/// not know and the apply would simply fail, so replacing it is the only way the
/// change lands. That does cost a prompt on a system that had been silent, which
/// is the intended price of a contract bump — see `HELPER_CONTRACT`.
fn privileged_program() -> (String, bool) {
    // An override names the program outright, so honor it ahead of the setup
    // routing rather than installing something else over the top of it.
    if let Ok(path) = std::env::var("COSMIC_EXT_NIGHTLIGHT_HELPER") {
        return (path, false);
    }
    if in_flatpak() && host_setup() != HostSetup::Ready && !setup_is_ineffective() {
        if let Some(setup) = bundled_host_path("cosmic-ext-nightlight-setup") {
            return (setup, true);
        }
    }
    (helper_path(), false)
}

/// Set once the setup has run to completion and left the host no better off,
/// which means it cannot install here — `/usr/local` or `/etc` read-only, or
/// otherwise locked down.
///
/// Without this the app would route every later apply through the setup as well,
/// re-running an install that cannot work and charging a password prompt for it
/// on every schedule transition, forever. Falling back to the bundled helper
/// still prompts — there is no avoiding that with no host helper to reach — but
/// it stops promising an install that is never going to happen.
static SETUP_INEFFECTIVE: AtomicBool = AtomicBool::new(false);

fn setup_is_ineffective() -> bool {
    SETUP_INEFFECTIVE.load(Ordering::Relaxed)
}

/// Why an apply didn't happen, which decides how hard to back off from it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Failure {
    /// pkexec refused: the prompt was dismissed, or polkit did not authorize the
    /// user at all. Either way this is a person saying no — or a machine on which
    /// the answer will keep being no — rather than a transient fault, so retrying
    /// on the usual timescale would only re-open the dialog they just closed.
    /// See [`FIRST_AUTH_RETRY_DELAY`].
    Auth,
    /// Anything else. Chiefly the helper's own non-zero exit (a display asleep,
    /// no CRTCs up yet, the session not foreground), and a helper that has gone
    /// missing underneath us. All worth retrying soon — the world may change.
    Other,
    /// Some displays took the change and some didn't
    /// ([`nightlight_core::EXIT_PARTIAL`]). Retried on the same scale as
    /// [`Failure::Other`], but only a few times; see [`settle_failure`].
    Partial,
}

/// pkexec's exit code for "the user dismissed the authentication dialog".
const PKEXEC_DISMISSED: i32 = 126;

/// pkexec's exit code for "not authorized, authentication failed, or an error
/// occurred" — which lumps polkit turning the user down together with pkexec
/// being unable to run the program at all. [`run_helper`] tells those apart by
/// looking to see whether the program is still there.
///
/// Neither code can come from our own programs: the helper exits 0 or 1, and so
/// does the setup script. Nor can they be a shell's own "found but not
/// executable", since pkexec is always invoked directly rather than through one.
const PKEXEC_NOT_AUTHORIZED: i32 = 127;

/// Whether the program we just asked pkexec to run is actually there. Answered
/// only on a failure path, to resolve what exit 127 meant.
fn program_exists(program: &str) -> bool {
    if in_flatpak() {
        host_has_executable(program)
    } else {
        std::path::Path::new(program).exists()
    }
}

/// Runs the helper via `pkexec` with the given arguments, logging the result.
/// `Ok` only if it ran and exited successfully, so callers (the daemon) can
/// retry instead of assuming a failed apply took effect.
///
/// Sandboxed, the whole thing is prefixed with `flatpak-spawn --host` so that
/// pkexec and the helper both run on the host rather than in here. `flatpak-spawn`
/// passes the child's exit code through unchanged, so pkexec's own codes are
/// readable from in here.
fn run_helper(args: &[String]) -> Result<(), Failure> {
    let (program, installs) = privileged_program();
    let mut command = pkexec_command();
    command
        .arg(&program)
        .args(args)
        .args(session_vt_args())
        .stdout(Stdio::piped());

    let result = command.spawn().and_then(|child| child.wait_with_output());
    if let Ok(output) = &result {
        let stdout = String::from_utf8_lossy(&output.stdout);
        // Passed on, so the log reads as it did when the helper wrote to it.
        print!("{stdout}");
        note_route(nightlight_core::parse_route(&stdout));
    }

    match result.map(|output| output.status) {
        Ok(status) if status.success() => {
            println!("backend: helper applied {args:?}");
            if installs {
                // The host just changed under us: there should now be a
                // whitelisted helper, so re-resolve and stop routing through the
                // setup.
                forget_host_helper();
                // Unless there isn't. The setup installs best-effort and forwards
                // the change either way, so a host it cannot write to lands here
                // looking like a success. Notice that now, or every later apply
                // would route through it again and charge a password prompt for
                // an install that cannot happen.
                if host_setup() != HostSetup::Ready {
                    eprintln!(
                        "backend: the setup ran but installed nothing; falling back to the bundled helper"
                    );
                    SETUP_INEFFECTIVE.store(true, Ordering::Relaxed);
                }
            }
            Ok(())
        }
        Ok(status) => {
            // A missing helper arrives here rather than in the `Err` arm: pkexec
            // launched fine and it is pkexec that reports the program is gone.
            eprintln!("backend: helper exited with {status} (args: {args:?})");
            forget_host_helper();
            Err(match status.code() {
                // The dialog was closed. A person said no.
                Some(PKEXEC_DISMISSED) => Failure::Auth,
                // Only the helper itself says this. Through the setup script it
                // could also be the script failing, so it means nothing there.
                Some(code) if !installs && code == i32::from(nightlight_core::EXIT_PARTIAL) => {
                    Failure::Partial
                }
                // Overloaded, so look: a program still sitting where we left it
                // means polkit turned us down, which asking again shortly will
                // not change. One that has gone means it was swapped underneath
                // us — a `.deb` upgrade mid-flight — and is worth retrying soon.
                Some(PKEXEC_NOT_AUTHORIZED) if program_exists(&program) => Failure::Auth,
                _ => Failure::Other,
            })
        }
        Err(err) => {
            let launcher = if in_flatpak() {
                "flatpak-spawn"
            } else {
                "pkexec"
            };
            eprintln!("backend: failed to launch {launcher} for {program} ({err})");
            forget_host_helper();
            Err(Failure::Other)
        }
    }
}

/// Remembers whether changes on this machine need the VT bounce, so the GUIs
/// can say the screen may flicker.
///
/// A change that was already showing tried neither route, and a helper too old
/// to say leaves the route unknown. Neither tells us anything, so both keep
/// whatever was learned before.
fn note_route(route: Option<nightlight_core::Route>) {
    use nightlight_core::Route;
    match route {
        Some(Route::Bounced) => config::store_flickers(true),
        Some(Route::Borrowed) => config::store_flickers(false),
        Some(Route::Unchanged) | None => {}
    }
}

/// `pkexec`, reached through `flatpak-spawn --host` when sandboxed.
fn pkexec_command() -> Command {
    if in_flatpak() {
        let mut command = Command::new("flatpak-spawn");
        command.args(["--host", "pkexec"]);
        command
    } else {
        Command::new("pkexec")
    }
}

/// How long a change takes to fade in. Long enough to read as a fade and not a
/// jump, short enough that a toggle still feels like it answered the click.
const FADE: Duration = Duration::from_millis(1000);

/// How long each step of a slider drag takes to fade in. The slider moves in
/// steps, and this is what makes the screen glide between them.
const PREVIEW_FADE: Duration = Duration::from_millis(120);

/// The helper arguments that put `state` on the screen.
fn tint_args(state: TintState, brightness: f32, fade: Duration) -> Vec<String> {
    let mut args = match state {
        Some(kelvin) => vec![
            "--temp".to_string(),
            kelvin.to_string(),
            "--brightness".to_string(),
            format!("{brightness:.3}"),
        ],
        None => vec!["--off".to_string()],
    };
    args.extend(["--fade-ms".to_string(), fade.as_millis().to_string()]);
    args
}

/// Pushes `state` to every display through the helper. Callers must already
/// hold the apply lock; use [`apply_now`] or [`reconcile`] instead.
fn apply_unlocked(state: TintState, brightness: f32) -> Result<(), Failure> {
    run_helper(&tint_args(state, brightness, FADE))
}

/// How long to leave previews alone after one did not work.
///
/// A preview only runs where the screen can change without a blink. Where it
/// can't, the helper says so and changes nothing, and asking again on every
/// step of the drag would spawn it for nothing. Not forever, though: the same
/// answer comes back for passing reasons too, like the session being in the
/// background.
const PREVIEW_PAUSE: Duration = Duration::from_secs(30);

/// When the last preview failed, if one has.
fn preview_failed_at() -> &'static Mutex<Option<Instant>> {
    static FAILED: Mutex<Option<Instant>> = Mutex::new(None);
    &FAILED
}

/// Shows `kelvin` at `brightness` on the screen without recording it, while a
/// slider is still being dragged.
///
/// It must never cost the user anything: no password prompt, no setup, no
/// blink. So it only runs when the helper is reachable without a prompt, and it
/// asks the helper for a live change, which the helper refuses where it would
/// need a VT bounce. The drag then previews nothing and the change lands on
/// release, as it always did.
///
/// The shared record is left alone on purpose. It keeps describing the stored
/// setting, so our other processes go on seeing nothing to do while the drag
/// lasts. The release applies for real and records what ended up on screen.
fn preview_now(kelvin: u32, brightness: f32) {
    let paused = preview_failed_at()
        .lock()
        .is_ok_and(|failed| failed.is_some_and(|at| at.elapsed() < PREVIEW_PAUSE));
    if paused || would_prompt() {
        return;
    }
    let (program, installs) = privileged_program();
    if installs {
        return;
    }
    let mut command = pkexec_command();
    command
        .arg(&program)
        .args(tint_args(Some(kelvin), brightness, PREVIEW_FADE))
        .arg("--live")
        .args(session_vt_args())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let shown = with_apply_lock(|| command.status().is_ok_and(|status| status.success()));
    if !shown {
        if let Ok(mut failed) = preview_failed_at().lock() {
            *failed = Some(Instant::now());
        }
    }
}

/// Applies `state` whether or not the record already claims the screen shows it,
/// for changes the user asked for explicitly. Forcing matters when the record is
/// wrong — a modeset we couldn't detect wiped the LUT — because then toggling
/// the tint off and on again is the user's way out.
///
/// `requested_at` is when the user asked. It is what separates a change made in
/// ignorance of a refusal from one made in answer to it: this is the one path
/// that ignores the backoff, on the grounds that a person acting is worth more
/// than a timer, but that only holds for a person who has *seen* the refusal.
/// A request already queued when the prompt was cancelled was made before there
/// was anything to see, so it is answered by that same refusal rather than
/// spending a fresh prompt on it.
///
/// Blocks for as long as the helper runs (~1s: a VT bounce plus polkit).
fn apply_now(state: TintState, brightness: f32, requested_at: SystemTime) -> Outcome {
    with_apply_lock(|| {
        if outdated(state, brightness) {
            // Not a failure: the change that replaced this one is what the
            // screen should show, and its own apply will say whether it landed.
            println!("backend: skipping an apply the settings have moved on from");
            return Outcome::Overtaken;
        }
        if refused_since(requested_at) {
            println!("backend: skipping an apply the user already declined");
            return Outcome::Failed;
        }
        let wanted = Shown::now(state, brightness);
        if answered_since(recorded_on_disk(), record_modified(), &wanted, requested_at) {
            println!("backend: skipping an apply another process just made");
            return Outcome::Landed;
        }
        match apply_unlocked(state, brightness) {
            Ok(()) => {
                record_applied(&wanted);
                clear_backoff();
                Outcome::Landed
            }
            // Some screens changed, so as far as the user can see the change
            // happened: don't undo their toggle. The rest is left to reconcile.
            Err(Failure::Partial) => {
                settle_failure(&wanted, Failure::Partial);
                Outcome::Landed
            }
            Err(failure) => {
                if settle_failure(&wanted, failure) {
                    Outcome::Landed
                } else {
                    Outcome::Failed
                }
            }
        }
    })
}

/// What became of an [`apply_now`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Outcome {
    /// The screen shows it, or as good as: another process put it up first, or
    /// some of the displays took it.
    Landed,
    /// The settings had moved on by the time it got the lock, so it was never
    /// tried. Like a request superseded in the queue, it says nothing about the
    /// screen, and the newer change's own apply answers for it.
    Overtaken,
    /// It didn't take, most often because the password prompt was dismissed.
    Failed,
}

/// Whether the stored settings no longer ask for `state` at `brightness`, so a
/// request for it has been overtaken by a newer change. Callers must hold the
/// apply lock, and must only ask about requests that came from the settings.
///
/// Every request is decided from the settings and queued after they are stored,
/// but it can then wait a long time for the lock: each apply is about a second
/// of fade, and every one of our processes queues its own. Spamming the toggle
/// or the shortcut used to line up one apply per press, across the applet, the
/// settings window, the daemon and each `--toggle` process, and the screen kept
/// flipping on and off for a minute or two after the last press. Checked once
/// the lock is held, all but the latest state fall away, so a burst of presses
/// costs at most the apply in flight plus one more.
///
/// Without a config store there is nothing newer to defer to, so nothing is
/// outdated.
fn outdated(state: TintState, brightness: f32) -> bool {
    let handler = config::handler();
    if handler.is_none() {
        return false;
    }
    let settings = config::Settings::load_from(&handler);
    let current = settings.tint_on().then_some(settings.temperature);
    superseded(current, settings.brightness as f32, state, brightness)
}

/// Whether the settings, now asking for `current` at `current_brightness`, have
/// moved on from a request for `state` at `brightness`.
///
/// Brightness only counts while tinted, as it does in [`Shown::new`]. Turning
/// off ignores it, so a slider moved while an off was waiting for the lock must
/// not cancel that off. Nothing else would take its place, since a brightness
/// change with the tint off applies nothing.
fn superseded(
    current: TintState,
    current_brightness: f32,
    state: TintState,
    brightness: f32,
) -> bool {
    current != state || (state.is_some() && current_brightness != brightness)
}

/// Whether another of our processes has already put `wanted` on the screen
/// since the user asked for it, so a forced apply would only repeat it.
///
/// This is the usual shape of a toggle with both GUIs open. The window that was
/// clicked stores the setting and queues its forced apply, the store wakes the
/// other window's config watcher, and that window's reconcile tends to reach the
/// apply lock first. It applies the new state and records it, and without this
/// check the forced apply then ran the same helper call a second time, costing
/// a second flicker for every flip.
///
/// Requiring the record to be newer than the request is what keeps forcing
/// useful. A record that is wrong because a modeset wiped the LUT was written
/// before the user asked, so toggling off and on still re-applies for real. A
/// record whose time can't be read counts as old, which errs toward applying.
///
/// Brightness is part of the match: a record of the same temperature at another
/// brightness is no answer to a brightness change.
fn answered_since(
    record: Option<Shown>,
    written: Option<SystemTime>,
    wanted: &Shown,
    requested_at: SystemTime,
) -> bool {
    record.as_ref() == Some(wanted) && written.is_some_and(|written| written >= requested_at)
}

/// Deals with an apply that failed, and says whether it counts as done anyway.
///
/// Usually it doesn't: the failure is recorded and backed off from. A partial
/// apply is the exception once it has been retried a few times. Its failing
/// displays are most likely failing for good (a GPU the helper can't drive),
/// and each retry is a VT bounce that flickers every screen that did work. So
/// after [`LAST_PARTIAL_RETRY_DELAY`] the state is recorded as shown and left
/// alone, until the tint or the displays change.
///
/// Callers must hold the apply lock.
fn settle_failure(wanted: &Shown, failure: Failure) -> bool {
    let retries_spent = failure == Failure::Partial
        && current_backoff().is_some_and(|backoff| {
            retrying(&backoff, wanted) && backoff.delay >= LAST_PARTIAL_RETRY_DELAY
        });
    if retries_spent {
        eprintln!("backend: some displays still can't be changed; leaving them as they are");
        record_applied(wanted);
        clear_backoff();
        return true;
    }
    note_failure(wanted.state, Some(wanted), failure);
    false
}

/// Whether `backoff` is a partial apply of exactly `wanted`, whose retries
/// [`settle_failure`] is counting.
///
/// The brightness and displays count as well as the tint. A brightness change
/// or a monitor plugged in while an earlier target is on its last retry is a
/// new target, and gets its own retries rather than the one left over. A record
/// with no target matches nothing, so its retries start again from the first.
fn retrying(backoff: &Backoff, wanted: &Shown) -> bool {
    backoff.failure == Failure::Partial && backoff.target.as_ref() == Some(wanted)
}

/// The longest wait before a partial apply is retried. The retry after it is
/// the last; see [`settle_failure`].
const LAST_PARTIAL_RETRY_DELAY: Duration = Duration::from_secs(40);

/// Brings the displays in line with `state`, doing nothing if they already show
/// it. This is how a schedule boundary reaches the screen, so it runs on the
/// GUI tick as well as in the daemon — the app tints on schedule whenever *any*
/// of its processes is running, rather than only when the daemon is.
///
/// Also re-pushes the tint after a resume from suspend (see
/// [`discard_record_if_resumed`]) and when a display lights up or goes dark
/// (see [`Shown`]).
///
/// **Never prompts for a password.** Nobody asked for this apply — it is a
/// schedule boundary, a resume, or a snapshot loaded at startup — so there is
/// nobody owed a dialog, and quite possibly nobody at the screen at all. Without
/// the host setup under it this therefore stands down and reports
/// [`Reconcile::Pending`], leaving the first prompt to be spent by [`apply_now`]
/// on a change the user made with their own hands.
///
/// That is what keeps a reinstall quiet. The config lives in the user's own
/// `~/.config/cosmic` and outlives the flatpak, so a reinstalled app comes back
/// up holding settings that were fine under the previous install and have
/// nothing under them now — and putting them on the screen used to open a polkit
/// dialog seconds after startup, with nothing on screen to say what had asked
/// for it.
///
/// Blocks like [`apply_now`] when there is work to do.
pub fn reconcile(state: TintState, brightness: f32) -> Reconcile {
    with_apply_lock(|| {
        // Before trusting the record, check whether a suspend has invalidated it.
        discard_record_if_resumed();
        // Re-read inside the lock: another of our processes may have applied
        // this very state while we were waiting for it.
        let wanted = Shown::now(state, brightness);
        // Every tick, so that a change is timed from when it happened, even one
        // that needed no apply.
        let settled = displays_settled(&wanted.displays);
        let record = applied();
        if record.as_ref() == Some(&wanted) {
            return Reconcile::UpToDate;
        }
        // A stale request is not ours to apply: whoever changed the settings
        // queued the newer state, and the next tick re-reads them anyway.
        if outdated(state, brightness) {
            return Reconcile::UpToDate;
        }
        // Do not bounce the VT to apply a schedule change while every display is
        // asleep. The bounce wakes the panel (logind revokes the compositor's
        // DRM master and, on switch-back, cosmic-comp re-modesets with DPMS on),
        // and because nothing reports that wake as activity, cosmic-idle never
        // re-arms its timer and the panel stays lit until real input arrives.
        // Deferring until a display is awake means there is nothing to wake and
        // nothing to strand; the reconcile tick retries, and a resume re-pushes
        // via discard_record_if_resumed.
        // Only defers when *every* connected display is off, so a closed lid
        // with an external monitor still applies to the monitor.
        if every_connected_display_asleep() {
            // Logged once per stretch of sleep, not on every tick: a display
            // can stay asleep all night.
            if !DEFERRING_WHILE_ASLEEP.swap(true, Ordering::Relaxed) {
                println!("backend: deferring an unasked apply: every connected display is asleep");
            }
            // Note that the displays went dark, keeping the tint the record
            // already had. A display that comes back on can come up without its
            // tint, and the record is how the wake gets noticed: without this
            // it still listed the displays from before, so waking them all at
            // once matched it and nothing re-applied.
            if let Some(record) = record.filter(|record| record.displays != "-") {
                record_applied(&Shown {
                    displays: lit_displays_from(Vec::new()),
                    ..record
                });
            }
            return Reconcile::Pending;
        }
        DEFERRING_WHILE_ASLEEP.store(false, Ordering::Relaxed);
        if backing_off(state) {
            return Reconcile::Pending;
        }
        // Asked here rather than at the top because this is the only branch that
        // can reach pkexec: a screen that already matches, or a state we are
        // backing off from, pays nothing for the question.
        if would_prompt() {
            // Once per stretch, like the deferral above: for a user outside the
            // rule's groups this is every tick, all session long.
            if !DEFERRING_FOR_PASSWORD.swap(true, Ordering::Relaxed) {
                println!("backend: not applying unasked: it would ask for a password");
            }
            return Reconcile::Pending;
        }
        DEFERRING_FOR_PASSWORD.store(false, Ordering::Relaxed);
        let displays_only = record.as_ref().is_some_and(|record| {
            record.state == wanted.state && record.brightness == wanted.brightness
        });
        if displays_only {
            let record = record
                .as_ref()
                .map_or("-", |record| record.displays.as_str());
            // A display going away leaves the others as they were, so there is
            // nothing to apply. A bounce right after an unplug, while the
            // compositor was still tearing that output down, is what left
            // cosmic-comp without its GPU on a hybrid laptop.
            if !displays_added(record, &wanted.displays) {
                record_applied(&wanted);
                return Reconcile::UpToDate;
            }
            if !settled {
                return Reconcile::Pending;
            }
            println!("backend: a display lit up; re-applying the tint");
        }
        match apply_unlocked(state, brightness) {
            Ok(()) => {
                record_applied(&wanted);
                clear_backoff();
                Reconcile::Applied
            }
            // One try per change. A retry is another VT bounce, and a display
            // still coming up is the worst time for one. The next change, or
            // the user's next toggle, tries again.
            Err(_) if displays_only => {
                eprintln!("backend: re-applying for a new display failed; not retrying");
                record_applied(&wanted);
                clear_backoff();
                Reconcile::Applied
            }
            Err(failure) if settle_failure(&wanted, failure) => Reconcile::Applied,
            Err(_) => Reconcile::Pending,
        }
    })
}

/// Outcome of a [`reconcile`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reconcile {
    /// The displays already showed the wanted state; nothing was done.
    UpToDate,
    /// The wanted state was applied.
    Applied,
    /// Not applied: the attempt failed, we are still backing off from an
    /// earlier failure, applying would prompt for a password, or every
    /// connected display is asleep. Worth trying again later.
    Pending,
}

/// Set while [`reconcile`] is holding off because every display is asleep, so
/// the deferral is logged once rather than on every tick.
static DEFERRING_WHILE_ASLEEP: AtomicBool = AtomicBool::new(false);

/// Set while [`reconcile`] is holding off because applying would prompt, so that
/// is logged once rather than on every tick.
static DEFERRING_FOR_PASSWORD: AtomicBool = AtomicBool::new(false);

/// Whether to hold off an unasked apply because every connected display is
/// already asleep. See the deferral in [`reconcile`] for why.
///
/// Reads the world-readable `/sys/class/drm/<card>-<connector>/` attributes:
/// `status` to tell connected connectors from empty ports, `dpms` for the
/// panel's power state (`drivers/gpu/drm/drm_sysfs.c`, `DEVICE_ATTR_RO`). A
/// connector that has lost its CRTC reads `Off`
/// (`drivers/gpu/drm/drm_atomic_helper.c`, `disable_outputs`), which is how
/// smithay blanks.
///
/// Fails open: if sysfs is missing or unreadable we report "not asleep" and let
/// the apply proceed, so an unusual layout never silently suppresses a tint.
fn every_connected_display_asleep() -> bool {
    let entries = match std::fs::read_dir("/sys/class/drm") {
        Ok(entries) => entries,
        Err(_) => return false,
    };
    let mut states = Vec::new();
    for entry in entries.flatten() {
        let dir = entry.path();
        // Connector directories are `cardN-<connector>` (e.g. `card0-eDP-1`);
        // the bare `cardN` node has no dash and is not a connector.
        match dir.file_name().and_then(|n| n.to_str()) {
            Some(name) if name.starts_with("card") && name.contains('-') => {}
            _ => continue,
        }
        let status = match sysfs_trim(&dir.join("status")) {
            Some(status) => status,
            None => continue,
        };
        let connected = status == "connected";
        let dpms = sysfs_trim(&dir.join("dpms")).unwrap_or_default();
        states.push((connected, dpms));
    }
    every_connected_display_asleep_from(states)
}

/// The connectors with a display that is connected and not asleep, as stored in
/// [`Shown::displays`]. Read from the same world-readable sysfs attributes as
/// [`every_connected_display_asleep`], which never wake a GPU.
///
/// Unreadable sysfs gives `-`, the same as no displays, so it never causes an
/// apply by itself changing from one tick to the next.
fn lit_displays() -> String {
    let Ok(entries) = std::fs::read_dir("/sys/class/drm") else {
        return lit_displays_from(Vec::new());
    };
    let mut lit = Vec::new();
    for entry in entries.flatten() {
        let dir = entry.path();
        let Some(name) = dir.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !(name.starts_with("card") && name.contains('-')) {
            continue;
        }
        let connected = sysfs_trim(&dir.join("status")).as_deref() == Some("connected");
        let asleep = sysfs_trim(&dir.join("dpms")).as_deref() == Some("Off");
        if connected && !asleep {
            lit.push(name.to_owned());
        }
    }
    lit_displays_from(lit)
}

/// [`lit_displays`] from connector names, split out so it can be tested.
fn lit_displays_from(mut names: Vec<String>) -> String {
    if names.is_empty() {
        return "-".to_owned();
    }
    names.sort();
    names.join(",")
}

/// Whether `now` has a lit display that `before` did not, both as
/// [`lit_displays`] gives them.
fn displays_added(before: &str, now: &str) -> bool {
    let before: Vec<&str> = before.split(',').collect();
    now.split(',')
        .any(|display| display != "-" && !before.contains(&display))
}

/// How long the lit displays must stay the same before a new one is tinted.
///
/// Plugging in a monitor changes the set several times over a few seconds, as
/// it connects and then wakes, and cosmic-comp is setting the output up all
/// the while. A VT bounce in that window can make it lose the GPU for good: on
/// an Intel and NVIDIA laptop every screen went black until a reboot. 30
/// seconds is two reconcile ticks.
const DISPLAYS_SETTLE: Duration = Duration::from_secs(30);

/// Whether the lit displays have been `lit` for at least [`DISPLAYS_SETTLE`],
/// noting `lit` as the current set if it is a change.
///
/// Kept in a file rather than in memory, because the panel restarts its applets
/// when a monitor is plugged in. A fresh applet would otherwise see the new set
/// for the first time and apply straight away, in the middle of the setup this
/// waits out. The file's mtime is when the set last changed.
///
/// Callers must hold the apply lock.
fn displays_settled(lit: &str) -> bool {
    let Some(path) = displays_path() else {
        // Nowhere to keep the time. Applying at once is how this behaved
        // before it waited at all.
        return true;
    };
    if std::fs::read_to_string(&path).is_ok_and(|seen| seen == lit) {
        // An mtime we can't read, or one in the future after the clock was set
        // back, counts as settled, so the wait can't get stuck.
        return std::fs::metadata(&path)
            .and_then(|meta| meta.modified())
            .ok()
            .and_then(|changed| changed.elapsed().ok())
            .is_none_or(|elapsed| elapsed >= DISPLAYS_SETTLE);
    }
    if std::fs::write(&path, lit).is_err() {
        return true;
    }
    false
}

/// Path of the file [`displays_settled`] keeps the lit displays in.
fn displays_path() -> Option<PathBuf> {
    let runtime_dir = std::env::var_os("XDG_RUNTIME_DIR")?;
    Some(PathBuf::from(runtime_dir).join("cosmic-nightlight-displays"))
}

/// Reads a sysfs attribute and trims it, or `None` if unreadable.
fn sysfs_trim(path: &std::path::Path) -> Option<String> {
    std::fs::read_to_string(path)
        .ok()
        .map(|value| value.trim().to_string())
}

/// The decision, split from the sysfs read so it can be tested without a GPU.
///
/// `true` only when at least one connector is connected and *every* connected
/// one reports DPMS `Off`. A single lit display, such as an external monitor
/// beside a closed lid, returns `false` so the apply still lands on it. No
/// connected connector at all returns `false`, so an unreadable sysfs fails open.
fn every_connected_display_asleep_from(
    connectors: impl IntoIterator<Item = (bool, String)>,
) -> bool {
    let mut any_connected = false;
    for (connected, dpms) in connectors {
        if connected {
            any_connected = true;
            if dpms != "Off" {
                return false;
            }
        }
    }
    any_connected
}

/// [`apply_now`] on the calling thread, for a change asked for from the command
/// line. There is no event loop to keep responsive there, and the caller needs
/// the outcome before it exits. Returns whether the apply landed.
pub fn apply(state: TintState, brightness: f32) -> bool {
    // Overtaken counts as done here. The change that overtook it came from
    // somewhere else, which applies it on its own account.
    apply_now(state, brightness, SystemTime::now()) != Outcome::Failed
}

/// Queues an [`apply_now`] on a background thread.
///
/// The GUI processes must never apply on their event-loop thread: an apply
/// spawns `pkexec`, waits for polkit, and bounces the VT, which would freeze the
/// applet or settings window for about a second. Requests that arrive while an
/// apply is in flight coalesce, so flipping the toggle several times in a row
/// only applies the state it ended on.
pub fn apply_in_background(state: TintState, brightness: f32) {
    queue(Request::force(state, brightness, None));
}

/// Told whether an apply landed. See [`apply_in_background_reporting`].
pub type Report = Box<dyn FnOnce(bool) + Send>;

/// [`apply_in_background`], but says afterwards whether it worked.
///
/// For the one case that has to know: a toggle the user flipped. Turning the
/// night light on can fail — most often because the password prompt was
/// dismissed — and a toggle left sitting in the position the user clicked would
/// then be describing a screen that never changed, and a stored setting that
/// re-prompts the next time anything starts up. The GUIs use this to put the
/// toggle back.
///
/// The report is **dropped without being called** when a newer request
/// supersedes this one, since it is then the newer apply that describes the
/// screen. That covers a request replaced in the queue and one whose settings
/// moved on while it waited for the lock. Callers must treat that as "no
/// answer" and leave the toggle alone, not as a failure.
pub fn apply_in_background_reporting(state: TintState, brightness: f32, report: Report) {
    queue(Request::force(state, brightness, Some(report)));
}

/// Queues a preview of `kelvin` at `brightness` for a slider that is still
/// being dragged. See [`preview_now`]. Follow it with [`apply_in_background`]
/// when the slider is released.
pub fn preview_in_background(kelvin: u32, brightness: f32) {
    queue(Request::Preview(kelvin, brightness));
}

/// Queues a [`reconcile`] on the background thread; see [`apply_in_background`].
pub fn reconcile_in_background(state: TintState, brightness: f32) {
    queue(Request::Reconcile(state, brightness));
}

fn queue(request: Request) {
    // A missing worker, a poisoned lock, and a hung-up receiver all mean the
    // thread is gone; fall back to running the request inline rather than
    // dropping the change on the floor. Inline means on the caller's thread,
    // which for a GUI is its event loop — a bad place to spend a second, but a
    // better one than losing the change entirely.
    let Some(worker) = worker() else {
        request.run();
        return;
    };
    let Ok(sender) = worker.lock() else {
        request.run();
        return;
    };
    if let Err(returned) = sender.send(request) {
        returned.0.run();
    }
}

enum Request {
    /// A change the user asked for: apply it regardless of the record, and tell
    /// whoever asked whether it landed.
    Force {
        state: TintState,
        brightness: f32,
        report: Option<Report>,
        /// When the user asked, stamped as the request is queued rather than as
        /// it runs — the two can be a whole password prompt apart, and it is the
        /// asking that this has to date. See [`apply_now`].
        requested_at: SystemTime,
    },
    /// A scheduled change: apply it only if the screen doesn't already match.
    Reconcile(TintState, f32),
    /// A slider part-way through a drag: show it if that costs nothing.
    Preview(u32, f32),
}

impl Request {
    fn force(state: TintState, brightness: f32, report: Option<Report>) -> Self {
        Request::Force {
            state,
            brightness,
            report,
            requested_at: SystemTime::now(),
        }
    }

    /// Folds a newer request into this one, for the worker's drain loop.
    ///
    /// Usually the newer request simply wins: the earlier ones describe states
    /// the user has already moved on from, which is the whole point of draining.
    ///
    /// A [`Request::Force`] overtaken by a [`Request::Reconcile`] is the one
    /// pairing that is not that. It is not the user moving on — it is the config
    /// write the `Force` was queued beside arriving back as a watcher
    /// notification, and it takes that shape on every single change: the commit
    /// stores the setting and queues the apply, the store wakes our own
    /// subscription, and the resulting `ConfigUpdated` reconciles. Both requests
    /// carry the same freshly-stored values; only their intent differs.
    ///
    /// Letting the `Reconcile` win dropped the change. `Reconcile` applies
    /// nothing when the record already matches, and the record then held only
    /// the temperature ([`record_applied`]), so a brightness-only change found its
    /// temperature unchanged and returned `UpToDate` without touching the
    /// screen. That left the stored settings describing one screen and the user
    /// looking at another, and it stayed that way: every later tick reconciles
    /// the same snapshot against the same record and lands on `UpToDate` again,
    /// so nothing short of a temperature change or a resume discarding the
    /// record ever put it right.
    ///
    /// Only reachable with an apply already in flight — otherwise the worker has
    /// taken the `Force` before the watcher gets a word in — which is to say
    /// while the user is adjusting both sliders in the same second.
    ///
    /// So the newer *values* win, as they should. What survives is everything
    /// that made the `Force` a `Force`: the intent to apply regardless of the
    /// record, the moment the user asked (which dates the ask against a refusal
    /// arriving in the meantime — see [`apply_now`]), and the report owed to
    /// whoever is waiting to hear whether it landed.
    fn superseded_by(self, newer: Request) -> Request {
        match (self, newer) {
            (
                Request::Force {
                    report,
                    requested_at,
                    ..
                },
                Request::Reconcile(state, brightness),
            ) => Request::Force {
                state,
                brightness,
                report,
                requested_at,
            },
            // A preview is only a courtesy, so it never displaces real work.
            // The drag's next step, or its release, follows close behind.
            (older @ (Request::Force { .. } | Request::Reconcile(..)), Request::Preview(..)) => {
                older
            }
            (_, newer) => newer,
        }
    }

    fn run(self) {
        match self {
            Request::Force {
                state,
                brightness,
                report,
                requested_at,
            } => {
                // An overtaken apply drops its report unanswered, the same as
                // one superseded in the queue. It only got further because it
                // had left the queue before the newer change arrived.
                let landed = match apply_now(state, brightness, requested_at) {
                    Outcome::Landed => Some(true),
                    Outcome::Failed => Some(false),
                    Outcome::Overtaken => None,
                };
                if let (Some(report), Some(landed)) = (report, landed) {
                    report(landed);
                }
            }
            Request::Reconcile(state, brightness) => {
                reconcile(state, brightness);
            }
            Request::Preview(kelvin, brightness) => preview_now(kelvin, brightness),
        }
    }
}

/// The apply worker's queue, or `None` if the thread couldn't be spawned.
fn worker() -> Option<&'static Mutex<Sender<Request>>> {
    static WORKER: OnceLock<Option<Mutex<Sender<Request>>>> = OnceLock::new();

    WORKER
        .get_or_init(|| {
            let (sender, receiver) = mpsc::channel::<Request>();
            match thread::Builder::new()
                .name("nightlight-apply".to_owned())
                .spawn(move || run_worker(receiver))
            {
                Ok(_handle) => Some(Mutex::new(sender)),
                Err(err) => {
                    eprintln!("backend: failed to spawn the apply thread ({err})");
                    None
                }
            }
        })
        .as_ref()
}

fn run_worker(receiver: Receiver<Request>) {
    while let Ok(mut request) = receiver.recv() {
        // Only the most recent request matters — the earlier ones describe
        // states the user has already moved on from. Dropping a superseded
        // `Force` drops its report unanswered, which is the intended signal:
        // its outcome would describe a screen that request never got to set.
        // See [`Request::superseded_by`] for the one pairing where the newer
        // request is not the user moving on, and does not get to win outright.
        while let Ok(newer) = receiver.try_recv() {
            request = request.superseded_by(newer);
        }
        request.run();
    }
}

/// Runs `f` holding an exclusive lock shared by every cosmic-ext-nightlight process.
///
/// The applet, the settings window, and the daemon can all notice the same
/// schedule boundary at once. Each apply bounces the VT to steal DRM master, so
/// two running at once would fight over it and show the user two flickers where
/// one would do. Whoever gets the lock second re-reads the record, finds the
/// state already applied, and does nothing.
///
/// The lock is advisory `flock`, released by the kernel when the file closes, so
/// a killed holder cannot wedge it. Without a runtime directory to keep it in we
/// simply run unserialized, which is what the app did before.
fn with_apply_lock<T>(f: impl FnOnce() -> T) -> T {
    let Some(lock) = lock_file() else {
        return f();
    };
    // SAFETY: `lock` owns a live file descriptor for the whole call, and
    // `flock` only ever inspects the descriptor. The lock is released when
    // `lock` is dropped at the end of this function.
    unsafe {
        libc::flock(lock.as_raw_fd(), libc::LOCK_EX);
    }
    f()
}

/// Whether one of our processes is part-way through an apply right now.
///
/// A non-blocking probe of the same lock [`with_apply_lock`] takes: whoever is
/// applying holds it across the whole privileged call, so failing to take it
/// means a change is in flight — most likely with a password prompt up, waiting
/// on the user.
///
/// Only ever consulted in order to *decline* to act, because that is the only
/// honest reading of it: taking the lock says nothing was in flight a moment
/// ago, not that nothing will be a moment later. Nothing here waits, since the
/// callers are GUI event loops and the wait is as long as a person takes to type
/// a password. Without a runtime directory to lock in we answer "no", which is
/// the same way [`with_apply_lock`] fails open.
fn apply_in_flight() -> bool {
    let Some(lock) = lock_file() else {
        return false;
    };
    // SAFETY: `lock` owns a live file descriptor for the whole call, and `flock`
    // only ever inspects the descriptor. A lock we do take is released when
    // `lock` is dropped at the end of this function.
    let taken = unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0;
    !taken
}

/// Opens (creating if needed) the file the apply lock is taken on. `None` when
/// there is no runtime directory, or it can't be written.
///
/// This and the other files we keep in `$XDG_RUNTIME_DIR` still carry the
/// package's name before 0.7.0, on purpose. Processes started before an upgrade
/// run on beside new ones until the session ends, and they only share the lock
/// and the record of what is on screen if the names match. The old packages'
/// removal scripts also clear `cosmic-nightlight-shown` by that name.
fn lock_file() -> Option<File> {
    let runtime_dir = std::env::var_os("XDG_RUNTIME_DIR")?;
    let path = PathBuf::from(runtime_dir).join("cosmic-nightlight-apply.lock");
    File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)
        .ok()
}

/// Path of the file tracking what is currently on screen.
///
/// It lives in the user's runtime directory, which does not line up with what
/// it describes in either direction. The directory outlives a logout: systemd
/// keeps it for `UserStopDelaySec` (10 seconds by default) after the last
/// session ends, and for good with lingering or another session open. The
/// gamma LUT, meanwhile, may not: the greeter's compositor can reset it, so a
/// quick re-login found a record saying the tint was up on a neutral screen and
/// never applied it.
///
/// So a record only counts if it was written since the current compositor
/// started; see [`record_predates_compositor`]. A new session therefore starts
/// out not knowing what is on screen, and its first reconcile asks the helper,
/// which reads the hardware; see [`assumed`].
///
/// Named `-shown` because it holds a [`Shown`]. The older `-applied` file held
/// only the temperature, and a process from before an upgrade may still be
/// reading that one; a different name keeps the two from misreading each other.
fn applied_state_path() -> Option<PathBuf> {
    let runtime_dir = std::env::var_os("XDG_RUNTIME_DIR")?;
    Some(PathBuf::from(runtime_dir).join("cosmic-nightlight-shown"))
}

/// Reads what is currently on screen, as recorded by whichever of our
/// processes last applied one. `None` means "unknown", which callers must treat
/// as "needs applying".
pub fn applied() -> Option<Shown> {
    // Not even this process's own memory survives a new compositor: a daemon
    // run as a user service lives across a quick logout and back in.
    if record_predates_compositor() || record_predates_import() {
        return None;
    }
    recorded_on_disk().or_else(|| {
        assumed()
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .clone()
    })
}

/// Records what is now on screen, so another of our processes doesn't re-apply
/// — and re-flicker — a tint this one just put up.
fn record_applied(shown: &Shown) {
    *assumed().lock().unwrap_or_else(|err| err.into_inner()) = Some(shown.clone());

    let Some(path) = applied_state_path() else {
        return;
    };
    if let Err(err) = std::fs::write(&path, format_shown(shown)) {
        eprintln!("backend: failed to record the applied tint in {path:?}: {err}");
        // The record is now stuck describing an older tint. Stop reading it, or
        // every later reconcile would find that stale value and bounce the VT
        // again trying to "correct" a screen that is already right.
        RECORD_UNUSABLE.store(true, Ordering::Relaxed);
    }
}

/// How far the wall clock may run ahead of the monotonic clock between two
/// reconciles before we call it a suspend rather than clock drift. Well above
/// what NTP slewing or a small step correction produces.
const SUSPEND_SKEW: Duration = Duration::from_secs(30);

/// Discards the record of what is on screen when the machine has resumed from
/// suspend since this process's last reconcile, so the tint gets pushed again.
///
/// A resume reprograms the CRTCs and drops the gamma LUT we wrote, leaving the
/// screen neutral while the record still claims a tint is up — so without this
/// the reconcile that follows a resume decides there is nothing to do and the
/// user's night light silently stays off until the next schedule boundary.
///
/// Suspending pauses the monotonic clock but not the wall clock, so a gap that
/// is far longer in wall-clock terms than it is monotonically spans one. If a
/// platform's clocks don't behave that way we simply never notice a resume,
/// which is the behavior the app had before.
///
/// Every run mode reconciles on the same tick, so several of our processes can
/// each notice the same resume — and each discard the record the previous one
/// just wrote, costing an extra flicker per process. Only the first should act,
/// so a record written since the resume is taken to be another process's fresh
/// apply rather than a stale pre-suspend one.
///
/// Callers must hold the apply lock.
fn discard_record_if_resumed() {
    let now_monotonic = Instant::now();
    let now_wall = SystemTime::now();

    let previous = clock_sample()
        .lock()
        .unwrap_or_else(|err| err.into_inner())
        .replace((now_monotonic, now_wall));

    // Nothing to compare against on this process's first reconcile.
    let Some((then_monotonic, then_wall)) = previous else {
        return;
    };

    let monotonic = now_monotonic.duration_since(then_monotonic);
    // A wall clock that went *backwards* yields an error; treat it as no jump.
    let wall = now_wall.duration_since(then_wall).unwrap_or(monotonic);
    if wall.saturating_sub(monotonic) < SUSPEND_SKEW {
        return;
    }

    // The monotonic clock stood still while we were suspended, so stepping back
    // from now by the monotonic gap lands at roughly the moment we resumed. It
    // errs early by however long we were awake before suspending — under one
    // tick — which at worst leaves an apply from just before the suspend looking
    // post-resume, i.e. the behavior we had before.
    let resumed_at = now_wall - monotonic;
    if record_written_since(resumed_at) {
        return;
    }

    println!("cosmic-ext-nightlight: resumed from suspend; re-applying the tint");
    forget_applied();
}

/// The clocks as of this process's last reconcile, for spotting a suspend across
/// the gap. `None` until the first one.
fn clock_sample() -> &'static Mutex<Option<(Instant, SystemTime)>> {
    static SAMPLE: Mutex<Option<(Instant, SystemTime)>> = Mutex::new(None);
    &SAMPLE
}

/// Whether the record was written at or after `instant`. A record we can't stat
/// counts as not written, so we re-apply rather than trust it.
fn record_written_since(instant: SystemTime) -> bool {
    record_modified().is_some_and(|modified| modified >= instant)
}

/// Whether the record on disk was written before the running compositor
/// started, and so describes a screen from an earlier session (or from before a
/// compositor restart) that may since have been reset.
///
/// The compositor creates its Wayland socket in the runtime directory when it
/// starts, so the socket's mtime is that start. Every run mode has
/// `WAYLAND_DISPLAY`, the daemon's user service included, which is why this is
/// used rather than `XDG_SESSION_ID`, which a user service does not get.
///
/// No record, or no socket to compare with, counts as not stale: the first
/// already reads as unknown, and the second is how this behaved before. Nor
/// does a record we have stopped writing, since its mtime would then never
/// catch up and every reconcile would apply again.
fn record_predates_compositor() -> bool {
    !RECORD_UNUSABLE.load(Ordering::Relaxed) && predates(record_modified(), compositor_started())
}

/// Stops our processes trusting a record written before now. Called once the
/// settings have been carried over from the app ID used before 0.7.0.
///
/// A record from then was written by 0.6, which always bounced the VT and
/// recorded the tint whether or not it stayed up. Some compositors clear the
/// gamma when the VT comes back (Pop's cosmic-comp re-opens the card and resets
/// it), so the record could say the tint was up on a neutral screen. Trusted,
/// it kept the screen neutral after the upgrade until the next toggle, schedule
/// change or login.
///
/// The record is only ignored here, never removed. A 0.6 daemon can run on
/// beside us until the session ends, and a record that disappeared would have it
/// apply again the old way, with a bounce and a blink. Ignoring it costs one
/// helper call, which reads the screen and changes nothing when the tint is
/// already up, and the record that call writes is trusted as usual.
///
/// The moment of the import is kept as a file's mtime, not in memory. The
/// process that imports is often gone a moment later: an applet renames its
/// panel entry, and cosmic-panel restarts it. The file only means anything
/// until the record is next written, and the runtime directory goes with the
/// session.
///
/// Never in the flatpak, whose runtime directory is its own per app ID, so the
/// old flatpak's record is out of sight anyway. Asking there could also cost a
/// password prompt before the setup.
pub fn distrust_older_record() {
    if in_flatpak() {
        return;
    }
    let Some(path) = import_marker_path() else {
        return;
    };
    if let Err(err) = std::fs::write(&path, b"") {
        eprintln!("backend: failed to mark the settings import in {path:?}: {err}");
    }
}

/// Whether the record was written before the settings were carried over. See
/// [`distrust_older_record`].
fn record_predates_import() -> bool {
    let imported = import_marker_path()
        .and_then(|path| std::fs::metadata(path).ok())
        .and_then(|meta| meta.modified().ok());
    !RECORD_UNUSABLE.load(Ordering::Relaxed) && predates(record_modified(), imported)
}

/// The file whose mtime is when the settings were carried over.
fn import_marker_path() -> Option<PathBuf> {
    let runtime_dir = std::env::var_os("XDG_RUNTIME_DIR")?;
    Some(PathBuf::from(runtime_dir).join("cosmic-nightlight-imported"))
}

/// The decision behind [`record_predates_compositor`], split out for tests.
fn predates(record: Option<SystemTime>, compositor: Option<SystemTime>) -> bool {
    matches!((record, compositor), (Some(record), Some(compositor)) if record < compositor)
}

/// When the running compositor started, from its Wayland socket's mtime.
fn compositor_started() -> Option<SystemTime> {
    let display = std::env::var_os("WAYLAND_DISPLAY")?;
    // WAYLAND_DISPLAY may be an absolute path to the socket.
    let socket = match PathBuf::from(&display) {
        path if path.is_absolute() => path,
        name => PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR")?).join(name),
    };
    std::fs::metadata(socket).ok()?.modified().ok()
}

/// When the record was last written, or `None` if it can't be stat'ed.
fn record_modified() -> Option<SystemTime> {
    applied_state_path()
        .and_then(|path| std::fs::metadata(path).ok())
        .and_then(|meta| meta.modified().ok())
}

/// Forgets what is on screen, so the next [`reconcile`] applies unconditionally.
/// Used when something outside our control has reprogrammed the CRTCs and
/// dropped our gamma LUT — a resume from suspend being the case we can detect.
fn forget_applied() {
    *assumed().lock().unwrap_or_else(|err| err.into_inner()) = None;
    if let Some(path) = applied_state_path() {
        let _ = std::fs::remove_file(path);
    }
}

/// What *this* process believes is on screen, consulted when the shared record
/// is unavailable (no runtime directory, or writing it has failed).
///
/// It starts as `None`, unknown, rather than assuming neutral. Assuming neutral
/// was wrong after a logout with the tint up: the LUT stays on the hardware, so
/// the next session agreed with itself that the screen was neutral and never
/// cleared it. Not knowing costs one helper call at login, which reads the
/// hardware and skips the VT bounce when it already shows the right thing.
fn assumed() -> &'static Mutex<Option<Shown>> {
    static ASSUMED: Mutex<Option<Shown>> = Mutex::new(None);
    &ASSUMED
}

fn recorded_on_disk() -> Option<Shown> {
    if RECORD_UNUSABLE.load(Ordering::Relaxed) {
        return None;
    }
    let text = std::fs::read_to_string(applied_state_path()?).ok()?;
    parse_shown(&text)
}

/// Set when a write to the shared record fails; see [`record_applied`].
static RECORD_UNUSABLE: AtomicBool = AtomicBool::new(false);

/// How long to wait before retrying the same state after a failed apply, and the
/// ceiling that delay doubles up to.
///
/// Something has to damp this: [`reconcile`] runs on a 15-second tick, and a
/// failure that persists — displays asleep, no CRTCs up yet, the session not
/// foreground — would otherwise re-spawn `pkexec` and re-bounce the VT every
/// tick, forever. These are faults that tend to clear on their own, so the first
/// retry is quick.
const FIRST_RETRY_DELAY: Duration = Duration::from_secs(5);
const MAX_RETRY_DELAY: Duration = Duration::from_secs(300);

/// The same, for an apply the user refused: they dismissed the password prompt,
/// or they are not in `wheel`/`sudo` and polkit turned them down.
///
/// This needs its own, far longer scale. The delays above are tuned for faults
/// that fix themselves while nobody is watching, but a dismissed prompt fixes
/// itself only when a person decides otherwise — and every retry re-opens the
/// dialog they just closed. On the five-minute ceiling above, one dismissal at
/// sunset costs around a hundred password prompts before sunrise. Starting at an
/// hour and doubling to six turns that into two or three, which is a reminder
/// rather than a siege.
///
/// It stays finite, and deliberately so: the prompt may have been dismissed by
/// accident, or mistyped. Anything the user does themselves is faster than
/// waiting it out, because neither route consults the backoff — the toggle goes
/// through [`apply_now`], and the settings row through [`run_host_setup`].
const FIRST_AUTH_RETRY_DELAY: Duration = Duration::from_secs(60 * 60);
const MAX_AUTH_RETRY_DELAY: Duration = Duration::from_secs(6 * 60 * 60);

/// The apply we are currently backing off from, if any.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Backoff {
    /// The state that failed. A request for a *different* state is always worth
    /// trying immediately — the world has changed.
    state: TintState,
    /// When it becomes worth trying again, on the **wall** clock, so the deadline
    /// means the same thing to every process that reads it. The monotonic clock
    /// cannot be shared: its zero is per-boot at best and its readings are not
    /// comparable between processes at all.
    ///
    /// Wall clock is also the honest clock for what this measures. "Re-offer in
    /// an hour" is a promise about the user's hour, and suspending the machine in
    /// the middle of it should spend that hour, not pause it.
    retry_at: SystemTime,
    delay: Duration,
    /// What went wrong, which decides how far the record reaches. Only a refusal
    /// speaks for the user, and so only a refusal can answer a request that was
    /// made before it — see [`refused_since`] and [`covers`].
    failure: Failure,
    /// The whole apply that failed, brightness and displays included, so a
    /// partial apply's retries are counted per target (see [`retrying`]).
    /// `None` for a refusal from the host setup, and in a record written by a
    /// version that did not store it.
    target: Option<Shown>,
}

/// Path of the file recording the apply every process is backing off from.
///
/// A refusal is a fact about the *user* — they dismissed the dialog, or polkit
/// will not authorize them at all — rather than about whichever process happened
/// to be the one asking. So it has to be shared, for the same reason the applied
/// record is: our processes all reconcile on the same tick and queue up on the
/// apply lock behind each other.
///
/// Without this they each learned about a refusal only by earning their own. One
/// click with the applet and the settings window both open put up two prompts:
/// the first process asked and was refused, and the second — already blocked on
/// the lock, and with nothing in the record to say the state had been refused
/// rather than never tried — walked straight into pkexec the moment the lock came
/// free. A success suppressed the duplicate and a refusal did not, which is why
/// it only ever showed up before authenticating.
///
/// Lives beside the applied record and is read and written under the apply lock,
/// so it needs no locking of its own.
fn backoff_path() -> Option<PathBuf> {
    let runtime_dir = std::env::var_os("XDG_RUNTIME_DIR")?;
    Some(PathBuf::from(runtime_dir).join("cosmic-nightlight-backoff"))
}

/// What *this* process is backing off from, consulted when the shared record is
/// unavailable (no runtime directory, or writing it has failed) so that losing
/// the file costs us the sharing rather than the damping.
fn backoff() -> &'static Mutex<Option<Backoff>> {
    static BACKOFF: Mutex<Option<Backoff>> = Mutex::new(None);
    &BACKOFF
}

/// The backoff in force, preferring the shared record so that a refusal any of
/// our processes collected counts for all of them.
fn current_backoff() -> Option<Backoff> {
    recorded_backoff().or_else(|| {
        backoff()
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .clone()
    })
}

fn recorded_backoff() -> Option<Backoff> {
    let text = std::fs::read_to_string(backoff_path()?).ok()?;
    parse_backoff(&text)
}

/// Whether applying `state` should be skipped for now after earlier failures.
fn backing_off(state: TintState) -> bool {
    current_backoff().is_some_and(|backoff| holds(&backoff, state, SystemTime::now()))
}

/// Whether an authentication refusal has been recorded since `instant`.
///
/// This is what keeps one "no" from being spent more than once. Our processes
/// queue privileged work up behind each other on the apply lock, so by the time
/// a request reaches the front the user may already have turned down the prompt
/// belonging to the request ahead of it — and that answer covers this one too,
/// because it is the same credential being asked for either way.
///
/// Deliberately not keyed to the state: what was refused is the authentication,
/// not the tint, so a request carrying a different temperature would put up the
/// identical dialog and collect the identical answer.
fn refused_since(instant: SystemTime) -> bool {
    current_backoff().is_some_and(|backoff| answers_a_request_from(&backoff, instant))
}

/// Whether `backoff` is a refusal that also answers a request made at
/// `requested_at`.
///
/// Split out so the ordering can be tested without a record on disk to arrange.
fn answers_a_request_from(backoff: &Backoff, requested_at: SystemTime) -> bool {
    // Only a person can answer for a person. An ordinary fault put no question
    // in front of anyone, so it speaks for nothing but itself.
    if backoff.failure != Failure::Auth {
        return false;
    }
    // The deadline was set `delay` past the moment of the refusal, so stepping
    // back by it recovers that moment without storing it twice.
    backoff
        .retry_at
        .checked_sub(backoff.delay)
        .is_some_and(|refused_at| refused_at >= requested_at)
}

/// Whether `backoff` speaks to a request for `state`.
///
/// An ordinary fault is a fact about what was attempted — a helper that rejected
/// this tint may be perfectly happy with the next one — so it holds only against
/// the state that hit it. A refusal is a fact about the user, and holds against
/// every state: any privileged call raises the same dialog and gets the same
/// answer, whatever tint it happens to be carrying.
fn covers(backoff: &Backoff, state: TintState) -> bool {
    backoff.failure == Failure::Auth || backoff.state == state
}

/// Whether `backoff` still stands against a request for `state` at `now`.
///
/// Split out so the wall clock can be supplied by a test rather than waited on.
fn holds(backoff: &Backoff, state: TintState, now: SystemTime) -> bool {
    if !covers(backoff, state) {
        return false;
    }
    // `Err`, or a remainder of zero, means the deadline has been reached: the
    // wait is over.
    let Ok(remaining) = backoff.retry_at.duration_since(now) else {
        return false;
    };
    if remaining.is_zero() {
        return false;
    }
    // A deadline further out than the longest wait we ever set cannot be one of
    // ours — the clock has been stepped backwards under a record already written,
    // by an NTP correction or a dual-boot leaving the RTC in local time. Left
    // alone it would park the tint until the clock caught up, which for a year's
    // step means forever. Treat it as expired and re-earn it if the failure is
    // still there.
    remaining <= MAX_AUTH_RETRY_DELAY
}

/// How long to wait after a failure, given how long we waited after the previous
/// one at this same state (`None` if there wasn't one, or it was for a different
/// state — a different state is always worth trying at once).
///
/// Clamped into *this* failure's range rather than carrying the last one's, so
/// the two scales cannot leak into each other: a dismissed prompt following a
/// few fast retries still waits the full hour, and an ordinary fault following a
/// dismissal doesn't inherit the hours.
fn retry_delay(previous: Option<Duration>, failure: Failure) -> Duration {
    let (first, max) = match failure {
        Failure::Auth => (FIRST_AUTH_RETRY_DELAY, MAX_AUTH_RETRY_DELAY),
        Failure::Other | Failure::Partial => (FIRST_RETRY_DELAY, MAX_RETRY_DELAY),
    };
    match previous {
        // Still failing the same way: wait twice as long as last time.
        // Saturating, because `previous` can come from the shared record, and a
        // damaged one may hold a delay too large to double.
        Some(previous) => previous.saturating_mul(2).clamp(first, max),
        None => first,
    }
}

/// Records a failed apply, so the next attempt at the same state — from this
/// process or any of the others — waits.
///
/// The previous delay is read back from the shared record too, so a failure that
/// keeps happening doubles once per attempt rather than once per attempt *per
/// process*, which would have three processes climbing three separate ladders.
///
/// `target` is the whole apply that failed, when there was one.
///
/// Callers must hold the apply lock.
fn note_failure(state: TintState, target: Option<&Shown>, failure: Failure) {
    let previous = carried_delay(current_backoff().as_ref(), state, target, failure);
    let delay = retry_delay(previous, failure);

    eprintln!(
        "backend: apply failed ({failure:?}); retrying in {}s at the earliest",
        delay.as_secs()
    );
    store_backoff(Some(Backoff {
        state,
        retry_at: SystemTime::now() + delay,
        delay,
        failure,
        target: target.cloned(),
    }));
}

/// The delay from `previous` that a new failure of `state` doubles, if any.
///
/// A partial apply only carries on from a partial apply of the same target, so
/// a new target's retries start from the first (see [`retrying`]). Every other
/// failure carries on from whatever [`covers`] it.
fn carried_delay(
    previous: Option<&Backoff>,
    state: TintState,
    target: Option<&Shown>,
    failure: Failure,
) -> Option<Duration> {
    let previous = previous.filter(|backoff| covers(backoff, state))?;
    if failure == Failure::Partial && !target.is_some_and(|target| retrying(previous, target)) {
        return None;
    }
    Some(previous.delay)
}

/// Records a refusal that came from the host setup's own prompt rather than from
/// an apply, so the applies queued behind it are answered by it too.
///
/// The state recorded is immaterial and never consulted: a refusal holds against
/// every state (see [`covers`]). It carries what is on screen so the log line
/// reads sensibly.
///
/// Callers must hold the apply lock.
fn note_auth_refusal() {
    note_failure(applied().and_then(|shown| shown.state), None, Failure::Auth);
}

/// Clears the backoff: something just worked, so nothing is worth waiting out.
///
/// Callers must hold the apply lock.
fn clear_backoff() {
    store_backoff(None);
}

/// Writes `backoff` to both the shared record and this process's own copy.
fn store_backoff(backoff_state: Option<Backoff>) {
    *backoff().lock().unwrap_or_else(|err| err.into_inner()) = backoff_state.clone();

    let Some(path) = backoff_path() else {
        return;
    };
    let result = match backoff_state {
        Some(backoff) => std::fs::write(&path, format_backoff(&backoff)),
        None => match std::fs::remove_file(&path) {
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
            other => other,
        },
    };
    if let Err(err) = result {
        eprintln!("backend: failed to record the apply backoff in {path:?}: {err}");
        // Whatever is on disk now describes some older attempt, and a stale
        // deadline is worse than none: it would hold every process off a state
        // one of them may since have been asked for. Take it out of play and let
        // each process fall back to its own copy, which is what they had before
        // the record was shared.
        let _ = std::fs::remove_file(&path);
    }
}

/// Parses a recorded tint state, or `None` if the record is unreadable — which
/// callers must treat as "unknown", never as "off", so a corrupt record can't
/// convince the daemon a tint it never applied is already up.
fn parse_applied(text: &str) -> Option<TintState> {
    match text.trim() {
        "off" => Some(None),
        kelvin => kelvin.parse().ok().map(Some),
    }
}

fn format_applied(state: TintState) -> String {
    match state {
        Some(kelvin) => kelvin.to_string(),
        None => "off".to_owned(),
    }
}

/// Renders a [`Shown`] as `<state> <brightness> <displays>`.
fn format_shown(shown: &Shown) -> String {
    format!(
        "{} {} {}",
        format_applied(shown.state),
        shown.brightness,
        shown.displays
    )
}

/// Parses a [`Shown`], or `None` if the record is unreadable, which callers
/// treat as unknown.
fn parse_shown(text: &str) -> Option<Shown> {
    let mut fields = text.split_whitespace();
    let shown = Shown {
        state: parse_applied(fields.next()?)?,
        brightness: fields.next()?.parse().ok()?,
        displays: fields.next()?.to_owned(),
    };
    fields.next().is_none().then_some(shown)
}

/// Renders a backoff as `<state> <retry-at> <delay> <failure>`, the deadline in
/// seconds since the epoch so it reads the same in every process, followed by
/// `<brightness> <displays>` when it has a target. Those go last because older
/// versions stop reading after the failure.
fn format_backoff(backoff: &Backoff) -> String {
    let retry_at = backoff
        .retry_at
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|since_epoch| since_epoch.as_secs())
        .unwrap_or_default();
    let failure = match backoff.failure {
        Failure::Auth => "auth",
        Failure::Other => "other",
        Failure::Partial => "partial",
    };
    let mut text = format!(
        "{} {retry_at} {} {failure}",
        format_applied(backoff.state),
        backoff.delay.as_secs()
    );
    if let Some(target) = &backoff.target {
        text.push_str(&format!(" {} {}", target.brightness, target.displays));
    }
    text
}

/// Parses a recorded backoff, or `None` if the record is unreadable — which
/// callers must treat as "nothing to wait for". Failing open is the right way
/// round here: the cost is a retry that could have waited, where failing closed
/// would park the tint on a record nobody can read.
fn parse_backoff(text: &str) -> Option<Backoff> {
    let mut fields = text.split_whitespace();
    let state = parse_applied(fields.next()?)?;
    // Checked: a record holding a time past what `SystemTime` can represent is
    // as unreadable as one holding letters, and the plain `+` panics on it.
    let retry_at =
        SystemTime::UNIX_EPOCH.checked_add(Duration::from_secs(fields.next()?.parse().ok()?))?;
    let delay = Duration::from_secs(fields.next()?.parse().ok()?);
    let failure = match fields.next()? {
        "auth" => Failure::Auth,
        "other" => Failure::Other,
        "partial" => Failure::Partial,
        _ => return None,
    };
    let target = match (fields.next(), fields.next()) {
        (Some(brightness), Some(displays)) => Some(Shown {
            state,
            brightness: brightness.parse().ok()?,
            displays: displays.to_owned(),
        }),
        _ => None,
    };
    Some(Backoff {
        state,
        retry_at,
        delay,
        failure,
        target,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::config::Schedule;

    #[test]
    fn only_the_old_app_id_is_found_for_removal() {
        let listing = "io.github.cosmic_ext_nightlight\tuser\n\
                       io.github.cosmic_nightlight\tsystem\n\
                       io.github.cosmic_nightlight.Other\tuser\n\
                       org.mozilla.firefox\tsystem\n\
                       io.github.cosmic_nightlight\tuser\n\
                       io.github.cosmic_nightlight\textra-drive\n";
        assert_eq!(
            old_flatpak_installations(listing),
            ["system", "user", "extra-drive"]
        );
        // With only this version installed there is nothing to remove.
        assert!(old_flatpak_installations("io.github.cosmic_ext_nightlight\tuser\n").is_empty());
        assert!(old_flatpak_installations("").is_empty());
        // A line without the installation column names nothing we could act on.
        assert!(old_flatpak_installations("io.github.cosmic_nightlight\n").is_empty());
    }

    #[test]
    fn each_installation_gets_its_own_flag() {
        assert_eq!(installation_flag("user"), "--user");
        assert_eq!(installation_flag("system"), "--system");
        assert_eq!(
            installation_flag("extra-drive"),
            "--installation=extra-drive"
        );
    }

    /// A closed lid (eDP asleep) with an external monitor lit must still apply
    /// to the monitor, so one awake display is enough to proceed.
    #[test]
    fn one_awake_display_is_enough_to_apply() {
        assert!(!every_connected_display_asleep_from([
            (true, "Off".to_string()),
            (true, "On".to_string()),
        ]));
    }

    #[test]
    fn all_connected_displays_off_defers() {
        assert!(every_connected_display_asleep_from([
            (true, "Off".to_string()),
            (true, "Off".to_string()),
        ]));
    }

    /// An empty port can read `Off` (some drivers report `On` instead); on its
    /// own it must not defer the apply, or a machine with nothing plugged in
    /// would never tint.
    #[test]
    fn disconnected_ports_do_not_count_as_asleep() {
        assert!(!every_connected_display_asleep_from([(
            false,
            "Off".to_string()
        )]));
    }

    /// No connected connector at all (an absent or unreadable sysfs) fails
    /// open so a tint is never silently lost.
    #[test]
    fn no_connectors_at_all_does_not_defer() {
        assert!(!every_connected_display_asleep_from([]));
    }

    /// Only `Off` counts as asleep. `Standby`/`Suspend`/`PreAuth` are not fully
    /// dark, so we do not treat them as a reason to defer.
    #[test]
    fn a_non_off_power_state_counts_as_awake() {
        for state in ["Standby", "Suspend", "PreAuth", "On"] {
            assert!(
                !every_connected_display_asleep_from([(true, state.to_string())]),
                "{state} should not read as asleep"
            );
        }
    }

    /// The two-window toggle: the other window applied the state after the click
    /// and recorded it, so the clicked window's forced apply has nothing to add.
    #[test]
    fn a_forced_apply_skips_a_state_applied_since_the_ask() {
        let asked = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000);
        let written = asked + Duration::from_millis(200);
        assert!(answered_since(
            Some(shown(Some(2600), 0.8)),
            Some(written),
            &shown(Some(2600), 0.8),
            asked
        ));
        assert!(answered_since(
            Some(shown(None, 1.0)),
            Some(written),
            &shown(None, 1.0),
            asked
        ));
    }

    fn shown(state: TintState, brightness: f32) -> Shown {
        Shown::new(state, brightness, "card1-eDP-1".to_owned())
    }

    /// The race the audit found: another process recorded the same temperature
    /// after the ask, but at the old brightness. That is not this change.
    #[test]
    fn a_forced_brightness_change_is_not_answered_by_the_old_brightness() {
        let asked = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000);
        let written = asked + Duration::from_millis(200);
        assert!(!answered_since(
            Some(shown(Some(2600), 0.8)),
            Some(written),
            &shown(Some(2600), 0.5),
            asked
        ));
    }

    /// A record from before the click may be wrong, since a modeset can wipe the
    /// LUT without our knowing, and forcing is how the user puts that right.
    #[test]
    fn a_forced_apply_still_runs_against_an_older_record() {
        let asked = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000);
        let written = asked - Duration::from_secs(60);
        assert!(!answered_since(
            Some(shown(Some(2600), 0.8)),
            Some(written),
            &shown(Some(2600), 0.8),
            asked
        ));
        assert!(!answered_since(
            Some(shown(Some(2600), 0.8)),
            None,
            &shown(Some(2600), 0.8),
            asked
        ));
    }

    /// A fresh record of some other state is no answer to this request.
    #[test]
    fn a_forced_apply_runs_when_the_fresh_record_differs() {
        let asked = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000);
        let written = asked + Duration::from_millis(200);
        assert!(!answered_since(
            Some(shown(None, 1.0)),
            Some(written),
            &shown(Some(2600), 0.8),
            asked
        ));
        assert!(!answered_since(
            Some(shown(Some(3400), 0.8)),
            Some(written),
            &shown(Some(2600), 0.8),
            asked
        ));
        assert!(!answered_since(
            None,
            Some(written),
            &shown(Some(2600), 0.8),
            asked
        ));
    }

    /// The reinstall case: the config outlives the flatpak, so a schedule comes
    /// back with no helper under it and must not be left standing to prompt for
    /// a password at sunset with nobody there.
    #[test]
    fn a_schedule_without_a_setup_is_parked_not_dropped() {
        assert_eq!(
            deferral(false, Schedule::Solar, None),
            Some(ScheduleDeferral {
                schedule: Schedule::Manual,
                deferred: Some(Schedule::Solar),
            })
        );
    }

    /// Both scheduled modes make the same promise — to change the screen while
    /// nobody is watching — so both need the setup and both get parked without
    /// it. Only `Manual`, which acts on a click that someone is present for, can
    /// run unset-up.
    #[test]
    fn every_scheduled_mode_needs_the_setup() {
        for schedule in [Schedule::Solar, Schedule::Custom] {
            assert_eq!(
                deferral(false, schedule, None),
                Some(ScheduleDeferral {
                    schedule: Schedule::Manual,
                    deferred: Some(schedule),
                }),
                "{schedule:?} should be parked without a setup"
            );
            assert_eq!(
                deferral(true, schedule, None),
                None,
                "{schedule:?} should be left alone once set up"
            );
        }
    }

    /// The parked schedule is the user's, so completing the setup gives it back
    /// rather than making them notice it was turned off and pick it again.
    #[test]
    fn completing_the_setup_restores_the_parked_schedule() {
        assert_eq!(
            deferral(true, Schedule::Manual, Some(Schedule::Solar)),
            Some(ScheduleDeferral {
                schedule: Schedule::Solar,
                deferred: None,
            })
        );
    }

    /// An off still waiting for the lock is the latest word on the screen even
    /// if the brightness has moved since, because turning off ignores it. A
    /// tint at the old brightness has been overtaken, though.
    #[test]
    fn only_a_tint_is_overtaken_by_a_brightness_change() {
        assert!(!superseded(None, 0.8, None, 1.0));
        assert!(superseded(Some(4000), 0.8, Some(4000), 1.0));
        assert!(!superseded(Some(4000), 0.8, Some(4000), 0.8));
        assert!(superseded(None, 1.0, Some(4000), 1.0));
        assert!(superseded(Some(4000), 1.0, None, 1.0));
    }

    /// Picking a schedule while unset-up runs the setup, and the pick is stored
    /// once it lands. A schedule parked before then must not replace it.
    #[test]
    fn a_schedule_picked_during_the_setup_beats_the_parked_one() {
        assert_eq!(
            deferral(true, Schedule::Solar, Some(Schedule::Custom)),
            Some(ScheduleDeferral {
                schedule: Schedule::Solar,
                deferred: None,
            })
        );
    }

    /// Every tick runs this, so anything already settled must write nothing —
    /// otherwise each pass would rewrite the same keys and wake the config watch
    /// in the other two processes.
    #[test]
    fn a_settled_schedule_writes_nothing() {
        assert_eq!(deferral(false, Schedule::Manual, None), None);
        assert_eq!(deferral(true, Schedule::Solar, None), None);
        assert_eq!(deferral(true, Schedule::Manual, None), None);
    }

    /// A parked schedule stays parked for as long as the setup is missing; it is
    /// only the live schedule that gets taken away.
    #[test]
    fn a_parked_schedule_survives_ticks_without_a_setup() {
        assert_eq!(
            deferral(false, Schedule::Manual, Some(Schedule::Solar)),
            None
        );
    }

    /// The other half of the reinstall case, and the one that was missed. A
    /// force-on outlives the flatpak just as a schedule does, and the schedule
    /// deferral above does nothing about it — so the app came back up with the
    /// night light "on", reconciled the screen against it seconds after startup,
    /// and put a password prompt in front of whoever happened to be working.
    #[test]
    fn a_force_on_without_a_setup_is_dropped() {
        assert!(undeliverable_override(false, config::Override::On));
    }

    /// Only a force-on is undeliverable. `Off` asks for nothing privileged that
    /// the schedule deferral hasn't already covered, and `Auto` is the value
    /// this drops *to* — rewriting it would have every tick waking the config
    /// watch in the other two processes.
    #[test]
    fn nothing_else_is_ever_dropped() {
        for tint_override in [config::Override::Auto, config::Override::Off] {
            assert!(
                !undeliverable_override(false, tint_override),
                "{tint_override:?} should survive an unset-up host"
            );
        }
        for tint_override in [
            config::Override::Auto,
            config::Override::On,
            config::Override::Off,
        ] {
            assert!(
                !undeliverable_override(true, tint_override),
                "a set-up host delivers {tint_override:?}"
            );
        }
    }

    /// Only a host with no setup at all stands the settings down. Parking on an
    /// outdated host fought the applet still running the build from before a
    /// flatpak update, which reads the same helper as current and restores the
    /// schedule, so the two flipped it on every tick and blinked the screen.
    #[test]
    fn an_outdated_helper_keeps_the_stored_settings() {
        assert!(settings_deliverable(HostSetup::Ready));
        assert!(settings_deliverable(HostSetup::Outdated));
        assert!(!settings_deliverable(HostSetup::Needed));
        assert_eq!(
            deferral(
                settings_deliverable(HostSetup::Outdated),
                Schedule::Manual,
                Some(Schedule::Custom),
            ),
            Some(ScheduleDeferral {
                schedule: Schedule::Custom,
                deferred: None,
            }),
            "a schedule an earlier build parked comes back"
        );
    }

    /// The regression this exists for. `/etc/polkit-1/rules.d` is `0750
    /// root:polkitd` across the Debian family, so the rule the setup installs
    /// there is invisible to the user we run as, and reading that as "not
    /// installed" pinned the app at `Needed` forever: the setup row never went
    /// away, a schedule picked in the settings window was reverted the instant
    /// its setup "failed", and every apply was routed through the setup program —
    /// which no rule whitelists — so the prompting the rule exists to stop
    /// happened on every change, in the applet as well as the window.
    #[test]
    fn a_rule_we_cannot_see_is_not_a_rule_that_is_missing() {
        assert!(counts_as_installed(RuleProbe::Present));
        assert!(counts_as_installed(RuleProbe::Unreadable));
        assert!(!counts_as_installed(RuleProbe::Absent));
    }

    /// An old `.deb` at `/usr/bin` must not hide a current helper at
    /// `/usr/local/bin`. Picking it anyway sent every apply through a setup that
    /// could not fix it, at a password prompt each time.
    #[test]
    fn an_outdated_helper_gives_way_to_a_current_one() {
        let current = nightlight_core::HELPER_CONTRACT;
        let picked = pick_installed_helper([(USR_BIN, None), (USR_LOCAL_BIN, Some(current))]);
        assert!(matches!(picked, Some(HostHelper::Whitelisted(path)) if path == USR_LOCAL_BIN));

        let picked =
            pick_installed_helper([(USR_BIN, Some(current - 1)), (USR_LOCAL_BIN, Some(current))]);
        assert!(matches!(picked, Some(HostHelper::Whitelisted(path)) if path == USR_LOCAL_BIN));
    }

    #[test]
    fn the_first_current_helper_wins() {
        let current = nightlight_core::HELPER_CONTRACT;
        let picked =
            pick_installed_helper([(USR_BIN, Some(current)), (USR_LOCAL_BIN, Some(current + 1))]);
        assert!(matches!(picked, Some(HostHelper::Whitelisted(path)) if path == USR_BIN));
    }

    #[test]
    fn only_outdated_helpers_name_the_first() {
        let picked = pick_installed_helper([(USR_BIN, None), (USR_LOCAL_BIN, None)]);
        assert!(matches!(picked, Some(HostHelper::Outdated(path)) if path == USR_BIN));
        assert!(pick_installed_helper([]).is_none());
    }

    const USR_BIN: &str = HELPER_CANDIDATES[0];
    const USR_LOCAL_BIN: &str = HELPER_CANDIDATES[1];

    /// Each rule candidate has to have a parent directory for [`probe_rule`] to
    /// ask about, or it could never report anything but `Absent` and the case
    /// above would be unreachable.
    #[test]
    fn every_rule_candidate_has_a_directory_to_probe() {
        for path in RULE_CANDIDATES {
            assert!(
                std::path::Path::new(path)
                    .parent()
                    .and_then(std::path::Path::to_str)
                    .is_some(),
                "{path} has no parent directory"
            );
        }
    }

    #[test]
    fn applied_state_round_trips() {
        for state in [None, Some(2500), Some(6500)] {
            assert_eq!(parse_applied(&format_applied(state)), Some(state));
        }
    }

    #[test]
    fn shown_round_trips() {
        for shown in [
            shown(None, 1.0),
            shown(Some(2500), 0.51),
            Shown::new(Some(6500), 1.0, lit_displays_from(Vec::new())),
            Shown::new(
                Some(3000),
                0.9,
                lit_displays_from(vec!["card1-eDP-1".into(), "card0-HDMI-A-1".into()]),
            ),
        ] {
            assert_eq!(parse_shown(&format_shown(&shown)), Some(shown));
        }
    }

    /// A brightness the helper would round to the same value is the same
    /// state, and off ignores brightness altogether.
    #[test]
    fn brightness_compares_at_the_helpers_precision() {
        assert_eq!(shown(Some(3000), 0.5101), shown(Some(3000), 0.51));
        assert_ne!(shown(Some(3000), 0.52), shown(Some(3000), 0.51));
        assert_eq!(shown(None, 0.3), shown(None, 1.0));
    }

    /// The hotplug case: same tint, a display more.
    #[test]
    fn a_new_display_is_a_different_state() {
        let one = Shown::new(
            Some(3000),
            1.0,
            lit_displays_from(vec!["card1-eDP-1".into()]),
        );
        let two = Shown::new(
            Some(3000),
            1.0,
            lit_displays_from(vec!["card1-eDP-1".into(), "card1-HDMI-A-1".into()]),
        );
        assert_ne!(one, two);
        // Order of discovery doesn't matter.
        let reversed = Shown::new(
            Some(3000),
            1.0,
            lit_displays_from(vec!["card1-HDMI-A-1".into(), "card1-eDP-1".into()]),
        );
        assert_eq!(two, reversed);
    }

    /// Unplugging needs no apply: the other displays keep their tint.
    #[test]
    fn only_a_new_display_counts_as_added() {
        assert!(displays_added("card1-eDP-1", "card0-HDMI-A-1,card1-eDP-1"));
        assert!(displays_added("-", "card1-eDP-1"));
        assert!(!displays_added("card0-HDMI-A-1,card1-eDP-1", "card1-eDP-1"));
        assert!(!displays_added("card1-eDP-1", "-"));
        assert!(!displays_added("card1-eDP-1", "card1-eDP-1"));
    }

    #[test]
    fn unreadable_shown_records_are_unknown() {
        assert_eq!(parse_shown(""), None);
        // What the older `-applied` file holds.
        assert_eq!(parse_shown("3500"), None);
        assert_eq!(parse_shown("3500 920"), None);
        assert_eq!(parse_shown("3500 bright card1-eDP-1"), None);
        assert_eq!(parse_shown("3500 920 card1-eDP-1 extra"), None);
    }

    /// A quick logout and back in: the runtime directory, and the record in
    /// it, outlived the old session, but the new compositor started after it.
    #[test]
    fn a_record_from_before_the_compositor_started_is_stale() {
        let login = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000);
        let before = login - Duration::from_secs(21);
        let after = login + Duration::from_secs(5);
        assert!(predates(Some(before), Some(login)));
        assert!(!predates(Some(after), Some(login)));
        assert!(!predates(Some(login), Some(login)));
        // Nothing to compare against: trust the record, as before.
        assert!(!predates(Some(before), None));
        assert!(!predates(None, Some(login)));
    }

    #[test]
    fn a_trailing_newline_is_tolerated() {
        assert_eq!(parse_applied("off\n"), Some(None));
        assert_eq!(parse_applied(" 3500 \n"), Some(Some(3500)));
    }

    #[test]
    fn unreadable_records_are_unknown_not_off() {
        assert_eq!(parse_applied(""), None);
        assert_eq!(parse_applied("garbage"), None);
        assert_eq!(parse_applied("-1"), None);
    }

    /// Replays the backoff against the reconcile tick, counting how many times a
    /// persistent failure would reach `pkexec` over `hours`. For a `Failure::Auth`
    /// that count is a count of password prompts put in front of the user.
    fn attempts_over(hours: u64, failure: Failure) -> usize {
        let mut elapsed = Duration::ZERO;
        let mut delay: Option<Duration> = None;
        let mut next_attempt = Duration::ZERO;
        let mut attempts = 0;

        while elapsed < Duration::from_secs(hours * 60 * 60) {
            if elapsed >= next_attempt {
                attempts += 1;
                let waited = retry_delay(delay, failure);
                next_attempt = elapsed + waited;
                delay = Some(waited);
            }
            elapsed += crate::TICK_INTERVAL;
        }
        attempts
    }

    /// A fault that clears on its own — a display asleep, no CRTCs up yet — is
    /// worth retrying briskly, and nobody sees the retries.
    #[test]
    fn an_ordinary_failure_retries_briskly() {
        assert_eq!(retry_delay(None, Failure::Other), FIRST_RETRY_DELAY);
        assert!(attempts_over(8, Failure::Other) > 90);
    }

    /// The regression this exists for: on the ordinary schedule, one dismissed
    /// password prompt at sunset reopened the dialog about a hundred times before
    /// sunrise.
    #[test]
    fn a_dismissed_prompt_does_not_besiege_the_user() {
        assert_eq!(retry_delay(None, Failure::Auth), FIRST_AUTH_RETRY_DELAY);
        let prompts = attempts_over(8, Failure::Auth);
        assert!(
            (1..=4).contains(&prompts),
            "a dismissed prompt should be re-offered a couple of times a night, got {prompts}"
        );
    }

    /// Each failure is damped on its own scale, however the two interleave, so a
    /// dismissal can never be retried on the five-second one.
    #[test]
    fn the_two_scales_do_not_leak_into_each_other() {
        // A dismissal after a run of fast retries still waits the full hour.
        assert_eq!(
            retry_delay(Some(FIRST_RETRY_DELAY), Failure::Auth),
            FIRST_AUTH_RETRY_DELAY
        );
        assert_eq!(
            retry_delay(Some(MAX_RETRY_DELAY), Failure::Auth),
            FIRST_AUTH_RETRY_DELAY
        );
        // An ordinary fault after a dismissal doesn't inherit the hours.
        assert_eq!(
            retry_delay(Some(MAX_AUTH_RETRY_DELAY), Failure::Other),
            MAX_RETRY_DELAY
        );
    }

    /// A fixed, arbitrary "now" for the backoff tests, so they read the same
    /// whenever they run.
    fn t0() -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_secs(1_753_000_000)
    }

    /// A refusal recorded at [`t0`], as `note_failure` would write it.
    fn refusal_at(now: SystemTime, state: TintState) -> Backoff {
        Backoff {
            state,
            retry_at: now + FIRST_AUTH_RETRY_DELAY,
            delay: FIRST_AUTH_RETRY_DELAY,
            failure: Failure::Auth,
            target: None,
        }
    }

    #[test]
    fn only_sudo_and_wheel_skip_the_password() {
        assert!(lists_a_passwordless_group(
            "daniel adm cdrom sudo dip plugdev"
        ));
        assert!(lists_a_passwordless_group("alex wheel\n"));
        assert!(!lists_a_passwordless_group("guest users"));
        // Whole names only.
        assert!(!lists_a_passwordless_group("sudoers wheelers"));
        assert!(!lists_a_passwordless_group(""));
    }

    /// A backoff has to survive the trip through the file that shares it, or the
    /// process that reads it back learns nothing and prompts again.
    #[test]
    fn a_backoff_round_trips() {
        for state in [None, Some(2500), Some(6500)] {
            for failure in [Failure::Auth, Failure::Other, Failure::Partial] {
                let backoff = Backoff {
                    state,
                    // Truncated to the whole second the format stores.
                    retry_at: t0(),
                    delay: FIRST_AUTH_RETRY_DELAY,
                    failure,
                    target: None,
                };
                assert_eq!(
                    parse_backoff(&format_backoff(&backoff)),
                    Some(backoff.clone())
                );
                let backoff = Backoff {
                    target: Some(Shown::new(state, 0.8, "card1-eDP-1".to_owned())),
                    ..backoff
                };
                assert_eq!(
                    parse_backoff(&format_backoff(&backoff)),
                    Some(backoff.clone())
                );
            }
        }
    }

    /// A record from a version that stored no target still reads, as one with
    /// no target.
    #[test]
    fn a_backoff_without_a_target_reads_as_untargeted() {
        let backoff = parse_backoff("3500 1753000000 40 partial").expect("an older record");
        assert_eq!(backoff.target, None);
        assert_eq!(backoff.delay, LAST_PARTIAL_RETRY_DELAY);
    }

    /// A partial apply on its last retry, as `settle_failure` would find it.
    fn partial_on_last_retry(target: &Shown) -> Backoff {
        Backoff {
            state: target.state,
            retry_at: t0(),
            delay: LAST_PARTIAL_RETRY_DELAY,
            failure: Failure::Partial,
            target: Some(target.clone()),
        }
    }

    /// Only the same target spends the retries already used. A brightness
    /// change or a new display at the same tint is a new target, and gets
    /// retries of its own instead of being recorded as shown after one try.
    #[test]
    fn a_new_target_does_not_inherit_partial_retries() {
        let tried = Shown::new(Some(3500), 1.0, "card1-eDP-1".to_owned());
        let backoff = partial_on_last_retry(&tried);
        let dimmer = Shown::new(Some(3500), 0.8, "card1-eDP-1".to_owned());
        let plugged_in = Shown::new(Some(3500), 1.0, "card0-DP-1,card1-eDP-1".to_owned());

        assert!(retrying(&backoff, &tried));
        assert!(!retrying(&backoff, &dimmer));
        assert!(!retrying(&backoff, &plugged_in));

        let carried = |target: &Shown| {
            carried_delay(Some(&backoff), target.state, Some(target), Failure::Partial)
        };
        assert_eq!(carried(&tried), Some(LAST_PARTIAL_RETRY_DELAY));
        assert_eq!(carried(&dimmer), None);
        assert_eq!(carried(&plugged_in), None);
    }

    /// An ordinary fault still carries on from the last one at the same tint,
    /// whatever the target: it is about the helper, not the displays.
    #[test]
    fn an_ordinary_fault_carries_on_at_the_same_state() {
        let tried = Shown::new(Some(3500), 1.0, "card1-eDP-1".to_owned());
        let dimmer = Shown::new(Some(3500), 0.8, "card1-eDP-1".to_owned());
        let failed = Backoff {
            failure: Failure::Other,
            ..partial_on_last_retry(&tried)
        };

        assert_eq!(
            carried_delay(Some(&failed), Some(3500), Some(&dimmer), Failure::Other),
            Some(LAST_PARTIAL_RETRY_DELAY)
        );
        assert_eq!(
            carried_delay(Some(&failed), Some(4000), Some(&dimmer), Failure::Other),
            None
        );
    }

    /// An unreadable record must not park the tint: nothing to wait for beats
    /// waiting on something nobody can read.
    #[test]
    fn unreadable_backoffs_are_ignored() {
        assert_eq!(parse_backoff(""), None);
        assert_eq!(parse_backoff("garbage"), None);
        // Truncated writes, and a record from a build that wrote a format we no
        // longer understand.
        assert_eq!(parse_backoff("3500"), None);
        assert_eq!(parse_backoff("3500 1753000000"), None);
        assert_eq!(parse_backoff("3500 1753000000 3600"), None);
        assert_eq!(parse_backoff("off notanumber 3600 auth"), None);
        assert_eq!(parse_backoff("3500 1753000000 3600 sideways"), None);
        // A deadline too far out for `SystemTime` to hold.
        assert_eq!(parse_backoff(&format!("off {} 3600 auth", u64::MAX)), None);
    }

    /// A delay read back from a damaged record is clamped, not overflowed.
    #[test]
    fn a_huge_recorded_delay_still_clamps() {
        let huge = Duration::from_secs(u64::MAX);
        assert_eq!(retry_delay(Some(huge), Failure::Other), MAX_RETRY_DELAY);
        assert_eq!(retry_delay(Some(huge), Failure::Auth), MAX_AUTH_RETRY_DELAY);
    }

    /// The two-GUI bug. One click with the applet and the settings window open:
    /// the first process is refused and records it, and the second — sitting on
    /// the apply lock behind it — must find that record rather than putting the
    /// same dialog up again.
    #[test]
    fn a_refusal_one_process_collected_holds_off_the_others() {
        let refused = refusal_at(t0(), Some(3500));
        // What the second process reads back a moment later.
        let shared = parse_backoff(&format_backoff(&refused)).expect("a record we just wrote");

        assert!(holds(&shared, Some(3500), t0() + Duration::from_secs(1)));
        // Still holding most of an hour later, and released after it.
        assert!(holds(
            &shared,
            Some(3500),
            t0() + Duration::from_secs(3_500)
        ));
        assert!(!holds(&shared, Some(3500), t0() + FIRST_AUTH_RETRY_DELAY));
    }

    /// An ordinary fault is specific to what was attempted, so a request for a
    /// different tint is a different question and worth asking at once.
    #[test]
    fn an_ordinary_fault_does_not_hold_off_a_different_state() {
        let failed = Backoff {
            state: Some(3500),
            retry_at: t0() + FIRST_RETRY_DELAY,
            delay: FIRST_RETRY_DELAY,
            failure: Failure::Other,
            target: None,
        };

        assert!(holds(&failed, Some(3500), t0()));
        assert!(!holds(&failed, Some(4000), t0()));
        assert!(!holds(&failed, None, t0()));
    }

    /// A refusal is not: what was turned down is the authentication, and every
    /// state asks for it the same way. This is what stops a temperature change
    /// made while the prompt was up from spending a second prompt on the tint
    /// the user just declined.
    #[test]
    fn a_refusal_holds_off_every_state() {
        let refused = refusal_at(t0(), Some(3500));

        assert!(holds(&refused, Some(3500), t0()));
        assert!(holds(&refused, Some(4000), t0()));
        assert!(holds(&refused, None, t0()));
    }

    /// The pile-up this exists to stop. With a password prompt already on
    /// screen, changing the temperature, the brightness, or the schedule queues
    /// more privileged work behind it — all of it decided before the user had
    /// seen any answer. Cancelling the prompt answers the lot.
    #[test]
    fn a_refusal_answers_everything_queued_before_it() {
        let clicked_toggle = t0();
        let changed_temperature = t0() + Duration::from_secs(3);
        let picked_a_schedule = t0() + Duration::from_secs(6);
        // The user cancels a few seconds after that, and the refusal is recorded
        // then rather than when the toggle was clicked.
        let refused = refusal_at(t0() + Duration::from_secs(9), Some(3500));

        for (requested_at, what) in [
            (clicked_toggle, "the toggle"),
            (changed_temperature, "the temperature"),
            (picked_a_schedule, "the schedule"),
        ] {
            assert!(
                answers_a_request_from(&refused, requested_at),
                "{what} was asked for before the refusal, so the refusal answers it"
            );
        }
    }

    /// The other half of the same rule. Acting *after* seeing the prompt close
    /// is the user trying again, which is exactly what the backoff must never
    /// swallow — a dismissal can be a slip, and clicking the toggle again has to
    /// work rather than going quiet for an hour.
    #[test]
    fn a_refusal_does_not_answer_a_request_made_after_it() {
        let refused = refusal_at(t0(), Some(3500));

        assert!(!answers_a_request_from(
            &refused,
            t0() + Duration::from_secs(1)
        ));
    }

    /// An ordinary fault never showed the user anything, so it cannot stand in
    /// for an answer from them — the queued work behind it is still worth doing.
    #[test]
    fn an_ordinary_fault_answers_nothing() {
        let failed = Backoff {
            failure: Failure::Other,
            ..refusal_at(t0() + Duration::from_secs(9), Some(3500))
        };

        assert!(!answers_a_request_from(&failed, t0()));
    }

    /// The record carries a wall-clock deadline, so a clock stepped backwards
    /// underneath it must not park the tint until the clock catches up.
    #[test]
    fn a_deadline_beyond_any_we_set_is_treated_as_expired() {
        let stepped_back = Backoff {
            retry_at: t0() + MAX_AUTH_RETRY_DELAY + Duration::from_secs(1),
            delay: MAX_AUTH_RETRY_DELAY,
            ..refusal_at(t0(), Some(3500))
        };

        assert!(!holds(&stepped_back, Some(3500), t0()));
        // The longest wait we do set is still honored, so the clamp cannot eat a
        // legitimate backoff.
        assert!(holds(
            &Backoff {
                retry_at: t0() + MAX_AUTH_RETRY_DELAY,
                ..stepped_back.clone()
            },
            Some(3500),
            t0()
        ));
    }

    /// Both scales have to actually stop growing, or a long-lived session ends up
    /// never retrying at all.
    #[test]
    fn both_scales_are_bounded() {
        let mut delay = FIRST_RETRY_DELAY;
        let mut auth = FIRST_AUTH_RETRY_DELAY;
        for _ in 0..40 {
            delay = retry_delay(Some(delay), Failure::Other);
            auth = retry_delay(Some(auth), Failure::Auth);
        }
        assert_eq!(delay, MAX_RETRY_DELAY);
        assert_eq!(auth, MAX_AUTH_RETRY_DELAY);
    }

    /// Pulls the parts back out of a request, so a fold can be asserted on
    /// without `Request` needing to be comparable — it holds a boxed callback,
    /// which is neither `Debug` nor `PartialEq`.
    fn as_force(request: Request) -> (TintState, f32, Option<Report>, SystemTime) {
        match request {
            Request::Force {
                state,
                brightness,
                report,
                requested_at,
            } => (state, brightness, report, requested_at),
            Request::Reconcile(state, brightness) => {
                panic!("expected a forced apply, got a reconcile of {state:?} at {brightness}")
            }
            Request::Preview(kelvin, brightness) => {
                panic!("expected a forced apply, got a preview of {kelvin} at {brightness}")
            }
        }
    }

    /// A drag's preview arriving behind real work must not push it out of the
    /// queue: the apply the user is owed would never run.
    #[test]
    fn a_preview_does_not_displace_an_apply() {
        let force = Request::force(Some(3500), 0.9, None);
        let (state, brightness, ..) = as_force(force.superseded_by(Request::Preview(4000, 0.8)));
        assert_eq!((state, brightness), (Some(3500), 0.9));

        let reconcile = Request::Reconcile(Some(3500), 0.9);
        assert!(matches!(
            reconcile.superseded_by(Request::Preview(4000, 0.8)),
            Request::Reconcile(Some(3500), _)
        ));
    }

    /// The other way round, the release of a drag replaces its previews.
    #[test]
    fn an_apply_replaces_a_pending_preview() {
        let preview = Request::Preview(4000, 0.8);
        let (state, ..) = as_force(preview.superseded_by(Request::force(Some(3500), 0.9, None)));
        assert_eq!(state, Some(3500));

        let newer = Request::Preview(4000, 0.8).superseded_by(Request::Preview(4100, 0.8));
        assert!(matches!(newer, Request::Preview(4100, _)));
    }

    #[test]
    fn every_change_asks_for_a_fade() {
        let on = tint_args(Some(3500), 0.9, FADE);
        assert_eq!(
            on,
            [
                "--temp",
                "3500",
                "--brightness",
                "0.900",
                "--fade-ms",
                "1000"
            ]
        );
        assert_eq!(tint_args(None, 0.9, FADE), ["--off", "--fade-ms", "1000"]);
    }

    /// The queue as a brightness change actually fills it: the commit stores the
    /// setting and queues the apply, and the store wakes our own config
    /// subscription, whose `ConfigUpdated` reconciles the very same values. With
    /// an apply already in flight both are sitting there when the worker drains.
    ///
    /// The reconcile used to win, and a reconcile whose temperature matches the
    /// record applies nothing at all — so the brightness the user just chose
    /// never reached the screen, and no later tick put it there either.
    #[test]
    fn a_reconcile_does_not_cancel_an_apply_the_user_asked_for() {
        let asked = Request::Force {
            state: Some(3500),
            brightness: 1.0,
            report: None,
            requested_at: t0(),
        };

        let (state, brightness, _, _) =
            as_force(asked.superseded_by(Request::Reconcile(Some(3500), 0.6)));

        assert_eq!(state, Some(3500));
        assert_eq!(
            brightness, 0.6,
            "the newer values still win, only the intent is kept"
        );
    }

    /// The fold has to keep the moment the *user* asked, not the moment it was
    /// folded: that timestamp is what decides whether a password prompt refused
    /// in the meantime has already answered this request. See [`apply_now`].
    #[test]
    fn a_folded_apply_keeps_the_moment_the_user_asked() {
        let asked = Request::Force {
            state: None,
            brightness: 1.0,
            report: None,
            requested_at: t0(),
        };

        let (_, _, _, requested_at) =
            as_force(asked.superseded_by(Request::Reconcile(Some(4000), 1.0)));

        assert_eq!(requested_at, t0());
    }

    /// A toggle is put back when its apply doesn't land, which it only hears
    /// about through the report. Folding has to carry that along, or flipping the
    /// toggle while another apply is in flight leaves it describing a screen it
    /// may never have set.
    #[test]
    fn a_folded_apply_still_answers_its_caller() {
        let (tx, rx) = mpsc::channel();
        let asked = Request::Force {
            state: Some(3500),
            brightness: 1.0,
            report: Some(Box::new(move |ok| {
                let _ = tx.send(ok);
            })),
            requested_at: t0(),
        };

        let (_, _, report, _) = as_force(asked.superseded_by(Request::Reconcile(Some(3500), 0.6)));

        report.expect("the report survives the fold")(true);
        assert_eq!(rx.try_recv(), Ok(true));
    }

    /// Two reconciles in a row is the ordinary case for a window that both
    /// applies and ticks; the fold has to survive being applied repeatedly.
    #[test]
    fn folding_repeatedly_keeps_the_latest_values() {
        let asked = Request::Force {
            state: Some(3500),
            brightness: 1.0,
            report: None,
            requested_at: t0(),
        };

        let folded = asked
            .superseded_by(Request::Reconcile(Some(3500), 0.6))
            .superseded_by(Request::Reconcile(Some(2700), 0.4));
        let (state, brightness, _, requested_at) = as_force(folded);

        assert_eq!(state, Some(2700));
        assert_eq!(brightness, 0.4);
        assert_eq!(requested_at, t0());
    }

    /// Nothing above changes what the drain loop is for. A newer apply is the
    /// user moving on, so it wins outright — values, timestamp and all.
    #[test]
    fn a_newer_apply_supersedes_an_older_one() {
        let asked = Request::Force {
            state: Some(3500),
            brightness: 1.0,
            report: None,
            requested_at: t0(),
        };
        let newer_at = t0() + Duration::from_secs(5);

        let (state, brightness, _, requested_at) = as_force(asked.superseded_by(Request::Force {
            state: None,
            brightness: 0.5,
            report: None,
            requested_at: newer_at,
        }));

        assert_eq!(state, None);
        assert_eq!(brightness, 0.5);
        assert_eq!(requested_at, newer_at);
    }

    /// And an apply queued *after* a reconcile still replaces it, which is the
    /// direction that was never in question.
    #[test]
    fn an_apply_supersedes_the_reconcile_before_it() {
        let pending = Request::Reconcile(Some(3500), 1.0);

        let (state, brightness, _, _) = as_force(pending.superseded_by(Request::Force {
            state: Some(2700),
            brightness: 0.5,
            report: None,
            requested_at: t0(),
        }));

        assert_eq!(state, Some(2700));
        assert_eq!(brightness, 0.5);
    }

    /// A Nix store path keeps the helper in `libexec` beside the app's `bin`.
    #[test]
    fn the_libexec_helper_sits_beside_our_own_bin() {
        assert_eq!(
            libexec_helper_beside(std::path::Path::new(
                "/nix/store/abc-cosmic-ext-nightlight-0.6.0/bin/.cosmic-ext-nightlight-wrapped"
            )),
            Some(PathBuf::from(
                "/nix/store/abc-cosmic-ext-nightlight-0.6.0/libexec/cosmic-ext-nightlight-helper"
            ))
        );
    }

    #[test]
    fn old_app_id_detection_requires_a_directory() {
        let root = std::env::temp_dir().join(format!(
            "cosmic-ext-nightlight-old-app-id-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let cosmic_dir = root.join("cosmic");
        std::fs::create_dir_all(&cosmic_dir).unwrap();

        assert!(!had_old_app_id_in(&root));

        let old_path = cosmic_dir.join(config::OLD_APP_ID);
        std::fs::write(&old_path, "").unwrap();
        assert!(!had_old_app_id_in(&root));

        std::fs::remove_file(&old_path).unwrap();
        std::fs::create_dir_all(&old_path).unwrap();
        assert!(had_old_app_id_in(&root));

        std::fs::remove_dir_all(&root).unwrap();
    }
}
