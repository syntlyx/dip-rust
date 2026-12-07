//! Proxy daemon lifecycle — start, stop, logs, status, serve.
//!
//! Also owns the low-level helpers (PID file, log file, port conflict check)
//! shared with the other proxy submodules.

use std::path::PathBuf;

use crate::utils::style::Stylize;
use anyhow::Result;

use crate::dirs;
use crate::proxy::config;
use crate::utils::output::Output;

// ─── public commands ──────────────────────────────────────────────────────────

/// `dip proxy start`
pub fn run_start(verbose: bool, no_color: bool) -> Result<()> {
    let out = Output::new(no_color);

    if let Some(pid) = daemon_pid() {
        out.info(&format!("Proxy already running (PID {pid})"));
        return Ok(());
    }

    let cfg = config::load().unwrap_or_default();
    check_port_conflicts(&cfg, &out)?;

    // Auto-init on first run
    if !crate::proxy::certs::srv_cert_path().exists() {
        out.info("First run — initialising proxy...");
        super::setup::run_init(no_color)?;
    }

    spawn_daemon(&out, verbose)
}

/// `dip proxy stop`
pub fn run_stop(no_color: bool) -> Result<()> {
    let out = Output::new(no_color);
    let Some(pid) = daemon_pid() else {
        // Whatever the file says, it is not a running proxy.
        let _ = std::fs::remove_file(pid_file());
        out.info("Proxy is not running");
        return Ok(());
    };
    out.info(&format!("Stopping proxy (PID {pid})..."));
    let signalled = std::process::Command::new("kill")
        .arg(pid.to_string())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    if !signalled {
        // Most likely started with sudo: the process is there, but it is not
        // ours to signal. Saying "stopped" would leave it holding the ports.
        anyhow::bail!(
            "Could not signal the proxy (PID {pid}). If it was started with sudo, \
             stop it the same way: sudo dip proxy stop"
        );
    }
    for _ in 0..20 {
        std::thread::sleep(std::time::Duration::from_millis(100));
        if daemon_pid().is_none() {
            break;
        }
    }
    let _ = std::fs::remove_file(pid_file());
    out.success("Proxy stopped");
    Ok(())
}

/// `dip proxy logs`
pub fn run_logs(lines: usize, no_color: bool) -> Result<()> {
    let out = Output::new(no_color);
    let log = log_file();

    if !log.exists() {
        out.info("No proxy log found — start the proxy first with `dip proxy start`");
        return Ok(());
    }

    out.info(&format!("Tailing {} (Ctrl+C to exit)...", log.display()));

    let status = std::process::Command::new("tail")
        .args(["-n", &lines.to_string(), "-f"])
        .arg(&log)
        .status();

    match status {
        Ok(s) if s.code() == Some(130) || s.success() => {}
        Ok(s) => anyhow::bail!("tail exited with {s}"),
        Err(e) => anyhow::bail!("failed to run tail: {e}"),
    }

    Ok(())
}

/// `dip proxy status`
pub fn run_status(no_color: bool) -> Result<()> {
    let out = Output::new(no_color);
    match daemon_pid() {
        Some(pid) => {
            let cfg = config::load()?;
            out.section("proxy", || {
                println!(
                    "  {:18} {} (PID {})",
                    "Status:".dimmed(),
                    "running".green().bold(),
                    pid
                );
                println!(
                    "  {:18} :{} → :{}",
                    "Ports:".dimmed(),
                    cfg.http_port,
                    cfg.https_port
                );
                println!("  {:18} {} route(s)", "Routes:".dimmed(), cfg.routes.len());
                println!("  {:18} {}", "Logs:".dimmed(), log_file().display());
            });
        }
        None => out.warning("Proxy is not running"),
    }
    Ok(())
}

/// `dip proxy serve` — runs the async proxy server in the foreground.
/// Called internally by the daemon spawner via `dip proxy serve`.
pub fn run_serve(no_color: bool) -> Result<()> {
    let out = Output::new(no_color);
    let cfg = config::load()?;
    out.info(&format!(
        "Proxy: HTTP :{} → HTTPS :{}, {} route(s)",
        cfg.http_port,
        cfg.https_port,
        cfg.routes.len()
    ));
    let rt = tokio::runtime::Runtime::new()?;
    rt.block_on(crate::proxy::server::run(cfg))
}

// ─── shared helpers (pub(super) — used by routes.rs and setup.rs) ─────────────

pub(super) fn pid_file() -> PathBuf {
    dirs::proxy_dir().join("proxy.pid")
}

pub(super) fn log_file() -> PathBuf {
    dirs::proxy_dir().join("proxy.log")
}

/// Return the PID of the running proxy daemon, or `None` if it is not running.
///
/// The PID file alone does not say that. Nothing removes it when the daemon
/// crashes or the machine restarts, and the number is handed out again in
/// time: checking only that *some* process has it made dip send SIGHUP and
/// SIGTERM to whatever that was. So the process must also look like the
/// daemon — its command line is `<dip> proxy serve`.
pub fn daemon_pid() -> Option<u32> {
    let pid: u32 = std::fs::read_to_string(pid_file())
        .ok()
        .and_then(|s| s.trim().parse().ok())?;
    let command = process_command(pid)?;
    is_proxy_command(&command).then_some(pid)
}

/// The command line of process `pid`. `None` when there is no such process,
/// or only the remains of one: a zombie has no command line left.
fn process_command(pid: u32) -> Option<String> {
    // Linux: read it directly. `/proc` is absent on macOS.
    if let Ok(raw) = std::fs::read(format!("/proc/{pid}/cmdline")) {
        let command = String::from_utf8_lossy(&raw).replace('\0', " ");
        let command = command.trim();
        return (!command.is_empty()).then(|| command.to_string());
    }

    let output = std::process::Command::new("ps")
        .args(["-o", "command=", "-p", &pid.to_string()])
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let command = String::from_utf8_lossy(&output.stdout).trim().to_string();
    (!command.is_empty()).then_some(command)
}

/// Whether a command line is the daemon's: `<any path to dip> proxy serve`.
fn is_proxy_command(command: &str) -> bool {
    let words: Vec<&str> = command.split_whitespace().collect();
    words.windows(2).any(|pair| pair == ["proxy", "serve"])
}

/// Send SIGHUP to the proxy daemon to trigger a hot-reload of routes.
pub(super) fn sighup_daemon() {
    if let Some(pid) = daemon_pid() {
        let _ = std::process::Command::new("kill")
            .args(["-HUP", &pid.to_string()])
            .status();
    }
}

/// [`spawn_daemon`] for the commands that start the proxy as a side effect
/// (`dip start`, a changed certificate): a proxy that does not come up is
/// reported, but does not fail the command that was actually asked for.
pub(super) fn spawn_daemon_reported(out: &Output) {
    if let Err(e) = spawn_daemon(out, false) {
        out.error(&format!("{e}"));
    }
}

/// Spawn the proxy daemon in the background, writing PID and output to files.
pub(super) fn spawn_daemon(out: &Output, verbose: bool) -> Result<()> {
    use std::os::unix::process::CommandExt;

    let log_path = log_file();
    let log_dir = log_path
        .parent()
        .ok_or_else(|| anyhow::anyhow!("Invalid log path: {}", log_path.display()))?;
    std::fs::create_dir_all(log_dir)?;
    rotate_log(&log_path, LOG_ROTATE_BYTES);

    let log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)?;
    let log_start = log.metadata().map(|m| m.len()).unwrap_or(0);

    let mut child = std::process::Command::new(std::env::current_exe()?)
        .args(["proxy", "serve"])
        .stdin(std::process::Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log)
        // A group of its own: the daemon outlives this command, and must not
        // get the Ctrl+C meant for it — `dip start` goes on to wait in the
        // post-start hook, which is exactly when people press it.
        .process_group(0)
        .spawn()?;

    let pid = child.id();
    std::fs::write(pid_file(), pid.to_string())?;

    std::thread::sleep(std::time::Duration::from_millis(400));

    // Ask the child itself, not the process table: a daemon that gave up
    // already (port taken, no permission to bind) is still listed there until
    // it is reaped, and used to be reported as started.
    if let Ok(Some(status)) = child.try_wait() {
        let _ = std::fs::remove_file(pid_file());
        let mut message = format!(
            "Proxy failed to start ({status}) — log: {}",
            log_path.display()
        );
        for line in log_tail(&log_path, log_start, 5) {
            message.push_str("\n  ");
            message.push_str(&line);
        }
        anyhow::bail!(message);
    }

    out.success(&format!("Proxy started (PID {pid})"));
    if verbose {
        out.info(&format!("Logs: {}", log_path.display()));
    }
    Ok(())
}

/// The last `count` lines the log gained after byte offset `from`.
/// The size at which the proxy log is set aside when the daemon next starts.
const LOG_ROTATE_BYTES: u64 = 10 * 1024 * 1024;

/// Move a log that has grown past `limit` to `<name>.1`, replacing the one
/// set aside before it.
///
/// Nothing else ever shortened the file: every request and every retry of the
/// event watcher is a line, and a daemon left running for months had written
/// 50 MB. Done when the daemon starts, because it holds the file open in
/// append mode for as long as it runs. Failing to rotate is not worth failing
/// to start over, so errors are ignored.
fn rotate_log(path: &std::path::Path, limit: u64) {
    let too_big = std::fs::metadata(path).is_ok_and(|meta| meta.len() > limit);
    if too_big {
        let mut previous = path.as_os_str().to_owned();
        previous.push(".1");
        let _ = std::fs::rename(path, previous);
    }
}

fn log_tail(path: &std::path::Path, from: u64, count: usize) -> Vec<String> {
    use std::io::{Read, Seek, SeekFrom};

    let mut added = Vec::new();
    if let Ok(mut file) = std::fs::File::open(path)
        && file.seek(SeekFrom::Start(from)).is_ok()
    {
        let _ = file.read_to_end(&mut added);
    }
    let text = String::from_utf8_lossy(&added);
    let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
    lines[lines.len().saturating_sub(count)..]
        .iter()
        .map(|l| l.to_string())
        .collect()
}

// ─── port conflict detection ──────────────────────────────────────────────────

/// Check whether ports needed by the proxy are already in use.
/// HTTP/HTTPS conflicts are hard errors; DNS conflict is a warning only.
fn check_port_conflicts(cfg: &config::ProxyConfig, out: &Output) -> Result<()> {
    let mut blocking = vec![];

    for (port, proto, required) in [
        (cfg.http_port, "tcp", true),
        (cfg.https_port, "tcp", true),
        (cfg.dns_port, "udp", false),
    ] {
        if let Some(proc) = port_in_use(port, proto) {
            if required {
                blocking.push((port, proc));
            } else {
                out.warning(&format!(
                    "DNS port {port} is in use by {proc} — built-in DNS server will not start"
                ));
            }
        }
    }

    if blocking.is_empty() {
        return Ok(());
    }

    let mut msg = String::from("Port conflict — cannot start proxy:\n");
    for (port, proc) in &blocking {
        msg.push_str(&format!("\n  :{port} is used by {}", proc.yellow()));
    }
    msg.push_str("\n\nOptions:");
    if blocking
        .iter()
        .any(|(p, _)| *p == cfg.http_port || *p == cfg.https_port)
    {
        msg.push_str("\n  • Stop the conflicting process and retry");
        msg.push_str("\n  • Or run with sudo if another dip/nginx is holding the port");
    }

    anyhow::bail!("{msg}")
}

/// Returns `Some("processname (PID 1234)")` if something is listening on `port`.
fn port_in_use(port: u16, proto: &str) -> Option<String> {
    let filter = format!("{proto}:{port}");
    let mut args = vec!["-i", &filter, "-n", "-P", "-F", "cpn"];
    if proto == "tcp" {
        args.extend(["-sTCP:LISTEN"]);
    }

    let output = std::process::Command::new("lsof")
        .args(&args)
        .output()
        .ok()?;

    if !output.status.success() || output.stdout.is_empty() {
        return None;
    }

    let text = String::from_utf8_lossy(&output.stdout);
    let mut pid = String::new();
    let mut cmd = String::new();

    for line in text.lines() {
        match line.chars().next() {
            Some('p') => pid = line[1..].to_string(),
            Some('c') => cmd = line[1..].to_string(),
            _ => {}
        }
        if !pid.is_empty() && !cmd.is_empty() {
            break;
        }
    }

    if cmd.is_empty() {
        return None;
    }

    Some(if pid.is_empty() {
        cmd
    } else {
        format!("{cmd} (PID {pid})")
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_dip_proxy_serve_command_line_is_the_daemon() {
        assert!(is_proxy_command("/Users/me/.local/bin/dip proxy serve"));
        assert!(is_proxy_command("dip proxy serve"));
        assert!(is_proxy_command("/opt/dip --no-color proxy serve"));

        // A recycled PID: some other program, or another dip command.
        assert!(!is_proxy_command(
            "/Applications/Zed.app/Contents/MacOS/zed"
        ));
        assert!(!is_proxy_command("dip proxy start"));
        assert!(!is_proxy_command("dip start"));
        assert!(!is_proxy_command("(dip)"));
        assert!(!is_proxy_command(""));
    }

    #[test]
    fn this_process_is_alive_but_is_not_the_daemon() {
        let command = process_command(std::process::id()).expect("the test's own command line");
        assert!(!is_proxy_command(&command), "{command}");
    }

    #[test]
    fn a_process_that_does_not_exist_has_no_command_line() {
        // PIDs stop well short of this on Linux (4194304) and macOS (99998).
        assert_eq!(process_command(u32::MAX / 2), None);
    }

    #[test]
    fn a_log_past_the_limit_is_set_aside_and_a_smaller_one_is_kept() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("proxy.log");
        let previous = dir.path().join("proxy.log.1");

        std::fs::write(&log, "short").unwrap();
        rotate_log(&log, 10);
        assert!(log.exists() && !previous.exists());

        std::fs::write(&previous, "an older one").unwrap();
        std::fs::write(&log, "longer than ten bytes").unwrap();
        rotate_log(&log, 10);
        assert!(!log.exists());
        assert_eq!(
            std::fs::read_to_string(&previous).unwrap(),
            "longer than ten bytes"
        );

        // No log yet: nothing to do, and nothing to fail on.
        rotate_log(&log, 10);
    }

    #[test]
    fn log_tail_reads_only_what_was_added() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("proxy.log");
        std::fs::write(&path, "old line\n").unwrap();
        let from = std::fs::metadata(&path).unwrap().len();
        std::fs::write(&path, "old line\none\ntwo\n\nthree\n").unwrap();

        assert_eq!(log_tail(&path, from, 2), ["two", "three"]);
        assert_eq!(log_tail(&path, from, 10), ["one", "two", "three"]);
        assert!(log_tail(&dir.path().join("missing.log"), 0, 5).is_empty());
    }
}
