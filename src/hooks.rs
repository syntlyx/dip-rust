/// Hook runner for `.dip/hooks/<hook-name>` scripts.
///
/// Hooks are plain executable files.  Their **stdout** is parsed as
/// environment variables (`KEY=VALUE` or `export KEY=VALUE`), which are then
/// merged into the project environment before docker-compose is invoked.
/// This is the canonical way to inject dynamic credentials such as:
///
///   #!/usr/bin/env bash
///   aws configure export-credentials --format env
///
/// stdout visibility:
///   pre-start  — silent by default (may contain secrets); shown only with -v
///   all others — always streamed to the terminal (health checks, messages)
///
/// Stderr is always forwarded to the terminal.
/// A non-zero exit code aborts the dip command.
use std::collections::HashMap;
use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use anyhow::Result;

use crate::project::ProjectConfig;
use crate::utils::ensure_executable;
use crate::utils::env;
use crate::utils::output::Output;

/// Run `.dip/hooks/pre-start` if it exists.
/// Returns env vars emitted by the hook (parsed from stdout).
pub fn run_pre_start(
    project: &ProjectConfig,
    verbose: bool,
    no_color: bool,
) -> Result<HashMap<String, String>> {
    // pre-start stdout is silent by default — it may contain secrets (AWS keys etc.)
    // Pass show_stdout=verbose so `-v` reveals what was exported.
    run_named_hook("pre-start", project, verbose, no_color, verbose)
}

/// Run the `pre-start` hook and merge any exported env vars into the project.
pub fn apply_pre_start(
    project: &mut ProjectConfig,
    out: &Output,
    verbose: bool,
    no_color: bool,
) -> Result<()> {
    let hook_env = run_pre_start(project, verbose, no_color)?;
    if !hook_env.is_empty() {
        out.info(&format!("Hook exported {} variable(s)", hook_env.len()));
        project.merge_env(hook_env);
    }
    Ok(())
}

/// Run `.dip/hooks/post-start` if it exists (best-effort, errors are warnings).
pub fn run_post_start(project: &ProjectConfig, verbose: bool, no_color: bool) {
    if let Err(e) = run_named_hook("post-start", project, verbose, no_color, true) {
        Output::new(no_color).warning(&format!("post-start hook: {e}"));
    }
}

/// Run `.dip/hooks/pre-stop` if it exists (best-effort, errors are warnings).
pub fn run_pre_stop(project: &ProjectConfig, verbose: bool, no_color: bool) {
    if let Err(e) = run_named_hook("pre-stop", project, verbose, no_color, true) {
        Output::new(no_color).warning(&format!("pre-stop hook: {e}"));
    }
}

/// Run `.dip/hooks/post-stop` if it exists (best-effort, errors are warnings).
pub fn run_post_stop(project: &ProjectConfig, verbose: bool, no_color: bool) {
    if let Err(e) = run_named_hook("post-stop", project, verbose, no_color, true) {
        Output::new(no_color).warning(&format!("post-stop hook: {e}"));
    }
}

fn run_named_hook(
    name: &str,
    project: &ProjectConfig,
    verbose: bool,
    no_color: bool,
    show_stdout: bool,
) -> Result<HashMap<String, String>> {
    let hook = project.dip_dir.join("hooks").join(name);
    if !hook.exists() {
        return Ok(HashMap::new());
    }
    let out = Output::new(no_color);
    out.info(&format!("Running {name} hook..."));
    run_hook(&hook, project, verbose, show_stdout)
}

fn run_hook(
    path: &Path,
    project: &ProjectConfig,
    verbose: bool,
    show_stdout: bool,
) -> Result<HashMap<String, String>> {
    crate::utils::log_verbose(verbose, &format!("Hook: {}", path.display()));
    run_hook_with_env(path, project.get_env(), show_stdout)
}

/// How long a hook's output is still read after the hook itself has exited.
pub(crate) const STDOUT_GRACE: Duration = Duration::from_millis(500);

fn run_hook_with_env(
    path: &Path,
    env: HashMap<String, String>,
    show_stdout: bool,
) -> Result<HashMap<String, String>> {
    ensure_executable(path)?;

    let mut child = Command::new(path)
        .envs(env)
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .map_err(|e| anyhow::anyhow!("Failed to run hook {}: {e}", path.display()))?;

    // Read on a thread of its own. The hook is over when it exits, not when
    // its stdout closes: a hook that leaves something running behind it (an
    // ssh tunnel, a file watcher, `some-daemon &`) hands that process the
    // pipe too, and waiting here for end-of-file meant waiting for *it* —
    // `dip start` never came back.
    let captured = Arc::new(Mutex::new(String::new()));
    let (done_tx, done_rx) = mpsc::channel::<()>();
    if let Some(stdout) = child.stdout.take() {
        let captured = Arc::clone(&captured);
        std::thread::spawn(move || {
            let mut terminal = std::io::stdout();
            for line in crate::utils::lossy_lines(stdout) {
                if show_stdout {
                    let _ = writeln!(terminal, "  {line}");
                }
                let mut captured = captured.lock().unwrap_or_else(|e| e.into_inner());
                captured.push_str(&line);
                captured.push('\n');
            }
            let _ = done_tx.send(());
        });
    } else {
        drop(done_tx);
    }

    let status = child
        .wait()
        .map_err(|e| anyhow::anyhow!("Hook wait failed: {e}"))?;

    // Normally the pipe closes with the hook and this returns at once.
    let _ = done_rx.recv_timeout(STDOUT_GRACE);

    if !status.success() {
        anyhow::bail!("Hook '{}' exited with status {}", path.display(), status);
    }

    let captured = captured.lock().unwrap_or_else(|e| e.into_inner());
    Ok(env::parse_env_str(&captured))
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use super::*;

    fn hook(dir: &Path, body: &str) -> std::path::PathBuf {
        let path = dir.join("pre-start");
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        path
    }

    #[test]
    fn exported_variables_are_read_from_the_hooks_stdout() {
        let dir = tempfile::tempdir().unwrap();
        let path = hook(dir.path(), "echo TOKEN=abc\necho 'export REGION=eu'");

        let env = run_hook_with_env(&path, HashMap::new(), false).unwrap();

        assert_eq!(env["TOKEN"], "abc");
        assert_eq!(env["REGION"], "eu");
    }

    #[test]
    fn a_hook_that_leaves_a_process_behind_still_returns() {
        let dir = tempfile::tempdir().unwrap();
        // The background sleep inherits the hook's stdout and keeps it open.
        let path = hook(dir.path(), "sleep 20 &\necho TOKEN=abc");

        let started = Instant::now();
        let env = run_hook_with_env(&path, HashMap::new(), false).unwrap();

        assert!(
            started.elapsed() < Duration::from_secs(10),
            "waited for the background process: {:?}",
            started.elapsed()
        );
        assert_eq!(env["TOKEN"], "abc");
    }

    #[test]
    fn output_that_is_not_utf8_does_not_cut_the_hook_short() {
        let dir = tempfile::tempdir().unwrap();
        let path = hook(dir.path(), "printf 'caf\\351\\n'\necho TOKEN=abc");

        let env = run_hook_with_env(&path, HashMap::new(), false).unwrap();

        assert_eq!(env["TOKEN"], "abc");
    }

    #[test]
    fn a_failing_hook_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = hook(dir.path(), "echo TOKEN=abc\nexit 3");

        let error = run_hook_with_env(&path, HashMap::new(), false).unwrap_err();

        assert!(error.to_string().contains("exited with status"), "{error}");
    }
}
