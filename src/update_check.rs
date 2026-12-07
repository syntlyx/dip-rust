//! Telling the user, now and then, that a newer dip is out.
//!
//! Once a day a command starts `dip __update-check` in the background, which
//! asks GitHub for the latest release and writes it down. The command itself
//! never waits on the network: it only reads what an earlier check wrote, and
//! after it has done its work prints a line when that release is newer than
//! itself — at most once a day for the same release.
//!
//! Only for a person at a terminal: not when stderr goes elsewhere, not in CI,
//! and not with `DIP_NO_UPDATE_CHECK` set. A build ahead of the latest release
//! is told nothing.

use std::cmp::Ordering;
use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::Result;
use serde::{Deserialize, Serialize};

use crate::cli::{Commands, ProxyCommands};
use crate::commands::update::{compare_versions, latest_release, version_of};
use crate::utils::style::Stylize;

/// Set to anything but empty, it turns the check and the notice off.
pub const DISABLE_VAR: &str = "DIP_NO_UPDATE_CHECK";

/// Set by a dip that takes part, for the processes it starts. Hooks and
/// project scripts call dip themselves; the notice is the outer command's to
/// give, once, after its own output — not in the middle of it.
const PARENT_VAR: &str = "DIP_UPDATE_CHECK_PARENT";

/// How long what a check found stays good, and how long before the same
/// release is mentioned again.
const DAY: u64 = 24 * 60 * 60;

const CURRENT: &str = env!("CARGO_PKG_VERSION");

/// What the checks found, and what was last said about it.
#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
struct State {
    /// When a check was last started, in seconds since the epoch.
    #[serde(default)]
    checked_at: u64,
    /// The latest release that check found, without the `v`.
    #[serde(default)]
    latest: Option<String>,
    /// The release the notice last named, and when.
    #[serde(default)]
    notified: Option<String>,
    #[serde(default)]
    notified_at: u64,
}

/// What a command started, to be finished once it has done its work.
pub struct UpdateCheck {
    path: PathBuf,
}

/// Before a command runs: whether this run takes part at all, and if it
/// does, start a check in the background when the last one is a day old.
///
/// Call it first thing in `main`, before any thread is started.
pub fn begin(command: &Commands) -> Option<UpdateCheck> {
    let set = |name: &str| std::env::var_os(name).is_some_and(|v| !v.is_empty());
    if set(DISABLE_VAR)
        || set(PARENT_VAR)
        || std::env::var_os("CI").is_some()
        || !std::io::stderr().is_terminal()
        || !takes_part(command)
    {
        return None;
    }
    // SAFETY: called from `main` before it starts any thread, so nothing can
    // be reading the environment while it changes.
    unsafe { std::env::set_var(PARENT_VAR, "1") };

    let path = state_path();
    let mut state = load(&path);
    let now = now();
    if check_due(&state, now) {
        // Written before the check starts, so that the commands run in the
        // next moments do not start one each. A check that fails is tried
        // again the next day.
        state.checked_at = now;
        save(&path, &state);
        spawn_check();
    }
    Some(UpdateCheck { path })
}

impl UpdateCheck {
    /// After the command: say so when a newer release is known.
    pub fn finish(self) {
        let now = now();
        // Read again: the check this very command started may have finished
        // while it ran, and another dip may have given the notice meanwhile.
        let mut state = load(&self.path);
        let Some(latest) = notice_due(&state, CURRENT, now).map(str::to_string) else {
            return;
        };
        eprintln!();
        eprintln!(
            "{} dip v{latest} is out (this is v{CURRENT}) — {} installs it",
            "↑".yellow(),
            "dip update".cyan()
        );
        eprintln!(
            "  {}",
            format!("{DISABLE_VAR}=1 turns this notice off").dimmed()
        );
        state.notified = Some(latest);
        state.notified_at = now;
        save(&self.path, &state);
    }
}

/// `dip __update-check`: ask GitHub for the latest release and remember it.
pub fn run_check() -> Result<()> {
    let release = latest_release()?;
    let latest = version_of(&release)?.to_string();
    let path = state_path();
    let mut state = load(&path);
    state.latest = Some(latest);
    state.checked_at = state.checked_at.max(now());
    save(&path, &state);
    Ok(())
}

/// Commands that run for other programs rather than for a person, and the
/// two that are about updating already.
fn takes_part(command: &Commands) -> bool {
    !matches!(
        command,
        Commands::Update { .. }
            | Commands::UpdateCheck
            // Run by the shell hook on every directory change.
            | Commands::Root
            | Commands::Completions { .. }
            | Commands::Proxy(ProxyCommands::Serve)
    )
}

fn check_due(state: &State, now: u64) -> bool {
    // Never checked; or the clock was set back, which would otherwise put
    // the next check off for as long.
    state.checked_at == 0 || now < state.checked_at || now - state.checked_at >= DAY
}

/// The release to tell the user about, if there is one and it is time.
fn notice_due<'a>(state: &'a State, current: &str, now: u64) -> Option<&'a str> {
    let latest = state.latest.as_deref()?;
    // Unparsable is not newer: better say nothing than nag about a tag.
    if compare_versions(latest, current) != Some(Ordering::Greater) {
        return None;
    }
    let said_lately = state.notified.as_deref() == Some(latest)
        && now >= state.notified_at
        && now - state.notified_at < DAY;
    (!said_lately).then_some(latest)
}

/// Start `dip __update-check`, detached: its output goes nowhere, and in a
/// process group of its own, so `Ctrl+C` on the command does not reach it.
fn spawn_check() {
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let mut command = std::process::Command::new(exe);
    command
        .arg("__update-check")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    let _ = command.spawn();
}

fn state_path() -> PathBuf {
    crate::dirs::cache_dir().join("update-check.json")
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs())
}

/// Missing or unreadable is the same as never checked.
fn load(path: &Path) -> State {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|content| serde_json::from_str(&content).ok())
        .unwrap_or_default()
}

/// Best effort, and replaced whole, so that a command reading it while the
/// background check writes it never sees half a file.
fn save(path: &Path, state: &State) {
    let Some(dir) = path.parent() else {
        return;
    };
    let Ok(content) = serde_json::to_string(state) else {
        return;
    };
    let tmp = dir.join(format!(".update-check.{}.tmp", std::process::id()));
    let written = std::fs::create_dir_all(dir)
        .and_then(|()| std::fs::write(&tmp, content))
        .and_then(|()| std::fs::rename(&tmp, path));
    if written.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn found(latest: &str) -> State {
        State {
            checked_at: 1_000,
            latest: Some(latest.to_string()),
            ..State::default()
        }
    }

    #[test]
    fn a_check_is_due_once_a_day() {
        let state = found("0.3.0");
        assert!(!check_due(&state, 1_000 + DAY - 1));
        assert!(check_due(&state, 1_000 + DAY));
        assert!(check_due(&State::default(), 1_000));
        // The clock went back: check rather than wait for it to catch up.
        assert!(check_due(&state, 10));
    }

    #[test]
    fn only_a_newer_release_is_mentioned() {
        assert_eq!(notice_due(&found("0.3.0"), "0.2.1", 2_000), Some("0.3.0"));
        assert_eq!(notice_due(&found("0.2.1"), "0.2.1", 2_000), None);
        // A build ahead of the release, or a tag that is not a version.
        assert_eq!(notice_due(&found("0.2.1"), "0.3.0-rc.1", 2_000), None);
        assert_eq!(notice_due(&found("nightly"), "0.2.1", 2_000), None);
        assert_eq!(notice_due(&State::default(), "0.2.1", 2_000), None);
    }

    #[test]
    fn the_same_release_is_mentioned_once_a_day() {
        let mut state = found("0.3.0");
        state.notified = Some("0.3.0".to_string());
        state.notified_at = 5_000;
        assert_eq!(notice_due(&state, "0.2.1", 5_000 + DAY - 1), None);
        assert_eq!(notice_due(&state, "0.2.1", 5_000 + DAY), Some("0.3.0"));

        // A newer one than the one mentioned is news at once.
        state.latest = Some("0.3.1".to_string());
        assert_eq!(notice_due(&state, "0.2.1", 5_001), Some("0.3.1"));
    }

    #[test]
    fn commands_run_for_other_programs_stay_quiet() {
        assert!(!takes_part(&Commands::Root));
        assert!(!takes_part(&Commands::UpdateCheck));
        assert!(!takes_part(&Commands::Update { force: false }));
        assert!(!takes_part(&Commands::Proxy(ProxyCommands::Serve)));
        assert!(takes_part(&Commands::Sysinfo));
    }

    #[test]
    fn state_survives_a_round_trip_and_a_bad_file_reads_as_never_checked() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cache").join("update-check.json");
        assert_eq!(load(&path), State::default());

        let state = State {
            checked_at: 7,
            latest: Some("0.3.0".to_string()),
            notified: Some("0.2.9".to_string()),
            notified_at: 3,
        };
        save(&path, &state);
        assert_eq!(load(&path), state);

        std::fs::write(&path, "{ half a fi").unwrap();
        assert_eq!(load(&path), State::default());
    }
}
