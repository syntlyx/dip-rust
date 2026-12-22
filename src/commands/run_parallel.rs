//! `dip run --parallel`: several project scripts at once.
//!
//! Every script's output is held back until it finishes and then printed in
//! one piece, so two linters do not write into each other's reports. What
//! passed and what did not comes last, in the order the scripts were named.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use anyhow::Result;

use crate::commands::ctx::Ctx;
use crate::commands::run::resolve_script;
use crate::hooks::STDOUT_GRACE;
use crate::utils::output::Output;
use crate::utils::style::Stylize;

/// What a script that could not be started at all counts as, as in a shell.
const CANNOT_START: i32 = 126;

struct Finished {
    code: i32,
    /// stdout and stderr, in the order they were written.
    output: Vec<u8>,
    elapsed: Duration,
}

/// Run every script in `scripts`. Returns 0 when all of them succeeded, and
/// otherwise the exit code of the first one named that did not.
pub fn run(scripts: &[String], verbose: bool, no_color: bool) -> Result<i32> {
    if scripts.is_empty() {
        anyhow::bail!("Name the scripts to run: dip run --parallel <script> <script>...");
    }
    if let Some(option) = scripts.iter().find(|s| s.starts_with('-')) {
        anyhow::bail!(
            "--parallel takes the names of scripts and no arguments for them, so '{option}' has no place here"
        );
    }

    let ctx = Ctx::load(verbose, no_color)?;
    let commands_dir = ctx.rt.project.dip_dir.join("commands");
    // All of them before any starts: a typo in the third name must not leave
    // the first two running.
    let paths = scripts
        .iter()
        .map(|script| resolve_script(&commands_dir, script))
        .collect::<Result<Vec<_>>>()?;

    let mut spinner = ctx.out.spinner(&waiting_for(scripts, &[]));
    let mut done = Vec::new();
    let finished = run_all(&paths, &ctx.rt.project.get_env(), |index, finished| {
        spinner.finish_and_clear();
        print_output(&scripts[index], &finished.output);
        done.push(index);
        if done.len() < scripts.len() {
            spinner = ctx.out.spinner(&waiting_for(scripts, &done));
        }
    });

    print_summary(scripts, &finished, &ctx.out);
    Ok(finished
        .iter()
        .map(|f| f.code)
        .find(|code| *code != 0)
        .unwrap_or(0))
}

/// Start all of `paths` and wait for all of them, handing each to
/// `on_finished` as it ends. The result is in the order of `paths`.
fn run_all(
    paths: &[PathBuf],
    env: &HashMap<String, String>,
    mut on_finished: impl FnMut(usize, &Finished),
) -> Vec<Finished> {
    let (tx, rx) = mpsc::channel();
    // Started one after another from this thread, not each from its own: on
    // macOS a pipe is inheritable for a moment after it is made, and a script
    // forked in that moment would hold another one's open.
    for (index, path) in paths.iter().enumerate() {
        let started = Instant::now();
        let child = start(path, env);
        let tx = tx.clone();
        std::thread::spawn(move || {
            let (code, output) = match child.and_then(|(child, reader)| wait(child, reader)) {
                Ok(result) => result,
                Err(e) => (CANNOT_START, format!("{e}\n").into_bytes()),
            };
            let _ = tx.send((
                index,
                Finished {
                    code,
                    output,
                    elapsed: started.elapsed(),
                },
            ));
        });
    }
    drop(tx);

    let mut finished: Vec<(usize, Finished)> = rx
        .into_iter()
        .inspect(|(index, finished)| on_finished(*index, finished))
        .collect();
    finished.sort_by_key(|(index, _)| *index);
    finished.into_iter().map(|(_, finished)| finished).collect()
}

/// Start a script with both its streams on one pipe and nothing to read: a
/// terminal cannot be shared between scripts that ask it questions.
fn start(path: &Path, env: &HashMap<String, String>) -> Result<(Child, std::io::PipeReader)> {
    let (reader, writer) = std::io::pipe()?;
    let child = Command::new(path)
        .envs(env)
        .stdin(Stdio::null())
        .stdout(writer.try_clone()?)
        .stderr(writer)
        .spawn()
        .map_err(|e| anyhow::anyhow!("Cannot run {}: {e}", path.display()))?;
    Ok((child, reader))
}

/// Wait for the script itself, not for the end of its output: a process it
/// leaves behind keeps the pipe open (see `hooks::run_hook_with_env`).
fn wait(mut child: Child, mut reader: std::io::PipeReader) -> Result<(i32, Vec<u8>)> {
    let output = Arc::new(Mutex::new(Vec::new()));
    let (done_tx, done_rx) = mpsc::channel::<()>();
    let sink = Arc::clone(&output);
    std::thread::spawn(move || {
        let mut chunk = [0; 8192];
        while let Ok(n @ 1..) = reader.read(&mut chunk) {
            sink.lock()
                .unwrap_or_else(|e| e.into_inner())
                .extend_from_slice(&chunk[..n]);
        }
        let _ = done_tx.send(());
    });

    let status = child.wait()?;
    let _ = done_rx.recv_timeout(STDOUT_GRACE);
    let output = std::mem::take(&mut *output.lock().unwrap_or_else(|e| e.into_inner()));
    Ok((crate::runtime::exit_code(&status), output))
}

// ─── output ───────────────────────────────────────────────────────────────────

fn waiting_for(scripts: &[String], done: &[usize]) -> String {
    let running: Vec<&str> = scripts
        .iter()
        .enumerate()
        .filter(|(index, _)| !done.contains(index))
        .map(|(_, script)| script.as_str())
        .collect();
    format!("Running {}...", running.join(", "))
}

/// The output is written as it came, whatever bytes it holds. A reader that
/// has gone away (`| head`) is no reason to stop: the exit code still counts.
fn print_output(script: &str, output: &[u8]) {
    let mut out = std::io::stdout().lock();
    let _ = writeln!(out, "{} {}", "▸".blue(), script.bold());
    let _ = out.write_all(output);
    if !output.is_empty() && !output.ends_with(b"\n") {
        let _ = writeln!(out);
    }
    let _ = writeln!(out);
    let _ = out.flush();
}

fn print_summary(scripts: &[String], finished: &[Finished], out: &Output) {
    let width = scripts.iter().map(|s| s.len()).max().unwrap_or(0);
    for (script, result) in scripts.iter().zip(finished) {
        let line = format!("{script:<width$}  {:.1}s", result.elapsed.as_secs_f64());
        if result.code == 0 {
            out.success(&line);
        } else {
            out.error(&format!("{line}  exit code {}", result.code));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn script(dir: &Path, name: &str, body: &str) -> PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        crate::utils::ensure_executable(&path).unwrap();
        path
    }

    fn run_quietly(paths: &[PathBuf]) -> Vec<Finished> {
        run_all(paths, &std::env::vars().collect(), |_, _| {})
    }

    #[test]
    fn every_script_keeps_its_own_code_and_output() {
        let dir = tempfile::tempdir().unwrap();
        // The later a script is named, the sooner it ends.
        let paths: Vec<PathBuf> = (0..5)
            .map(|i| {
                let body = format!("sleep 0.{}\necho out{i}\necho err{i} >&2\nexit {i}", 4 - i);
                script(dir.path(), &format!("s{i}"), &body)
            })
            .collect();

        let finished = run_quietly(&paths);

        for (i, result) in finished.iter().enumerate() {
            assert_eq!(result.code, i as i32);
            assert_eq!(
                String::from_utf8_lossy(&result.output),
                format!("out{i}\nerr{i}\n")
            );
        }
        assert_eq!(finished.len(), 5);
    }

    #[test]
    fn the_scripts_run_at_the_same_time() {
        let dir = tempfile::tempdir().unwrap();
        // Each waits for a file the other one writes: one after the other,
        // the first would give up.
        let meet = |mine: &str, theirs: &str| {
            format!(
                "cd '{}' && touch {mine}\nfor _ in $(seq 100); do\n  [ -e {theirs} ] && exit 0\n  sleep 0.1\ndone\nexit 1",
                dir.path().display()
            )
        };
        let paths = [
            script(dir.path(), "one", &meet("a", "b")),
            script(dir.path(), "two", &meet("b", "a")),
        ];

        let codes: Vec<i32> = run_quietly(&paths).iter().map(|f| f.code).collect();

        assert_eq!(codes, [0, 0]);
    }

    #[test]
    fn a_process_left_behind_does_not_hold_up_the_rest() {
        let dir = tempfile::tempdir().unwrap();
        let paths = [script(dir.path(), "s", "sleep 20 &\necho started")];

        let started = Instant::now();
        let finished = run_quietly(&paths);

        assert!(started.elapsed() < Duration::from_secs(10));
        assert_eq!(finished[0].output, b"started\n");
    }

    #[test]
    fn a_script_that_cannot_start_fails_alone() {
        let dir = tempfile::tempdir().unwrap();
        let broken = dir.path().join("broken");
        std::fs::write(&broken, "#!/no/such/interpreter\n").unwrap();
        crate::utils::ensure_executable(&broken).unwrap();
        let paths = [broken, script(dir.path(), "fine", "echo ok")];

        let finished = run_quietly(&paths);

        assert_eq!(finished[0].code, CANNOT_START);
        assert!(String::from_utf8_lossy(&finished[0].output).contains("Cannot run"));
        assert_eq!(finished[1].code, 0);
    }
}
