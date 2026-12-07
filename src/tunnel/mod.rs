//! Built-in SSH reverse tunnel for `dip share`.
//!
//! Spawns the system OpenSSH client (present out of the box on macOS/Linux)
//! to connect to localhost.run with a reverse port-forward. OpenSSH handles
//! the forwarding and proxying itself — we only watch its output for the
//! public URL assigned by the service.

use std::process::Stdio;
use std::sync::Arc;

use anyhow::Result;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::Mutex;

use crate::utils::output::Output;
use crate::utils::style::Stylize;

const SSH_HOST: &str = "localhost.run";
const SSH_USER: &str = "nokey";

// ─── public entry point ───────────────────────────────────────────────────────

pub async fn run_tunnel(upstream: &str, out: &Output) -> Result<()> {
    let mut child = spawn_ssh(upstream)?;

    let stdout = child.stdout.take().expect("ssh stdout is piped");
    let stderr = child.stderr.take().expect("ssh stderr is piped");

    // Capture stderr for error reporting; surface lines that aren't known
    // ssh noise (e.g. the host-key warning produced by accept-new).
    let captured: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let captured_writer = Arc::clone(&captured);
    let stderr_task = tokio::spawn(async move {
        let mut lines = BufReader::new(stderr).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            if !is_ssh_noise(&line) && !line.trim().is_empty() {
                eprintln!("  {line}");
            }
            captured_writer.lock().await.push(line);
        }
    });

    // Read stdout line by line, printing public URLs as they arrive,
    // while also waiting for Ctrl+C.
    let mut url_seen = false;
    let mut lines = BufReader::new(stdout).lines();
    loop {
        tokio::select! {
            line = lines.next_line() => match line {
                Ok(Some(line)) => {
                    if let Some(url) = extract_url(&line) {
                        // The URL is the whole point of `dip share`, so it goes
                        // to stdout even though it reads like a success notice —
                        // `dip share 8080 | grep -o 'https://[^ ]*'` has to work.
                        println!("{}   Public URL: {url}", "✓".green().bold());
                        url_seen = true;
                    } else if !line.trim().is_empty() {
                        println!("  {line}");
                    }
                }
                // EOF or read error — ssh exited or the connection dropped
                _ => break,
            },
            result = tokio::signal::ctrl_c() => {
                result.map_err(|e| anyhow::anyhow!("Signal error: {e}"))?;
                // The terminal delivers SIGINT to ssh too (same process group),
                // but kill explicitly so we never leave a child behind.
                let _ = child.kill().await;
                let _ = child.wait().await;
                stderr_task.abort();
                out.info("Disconnected");
                return Ok(());
            }
        }
    }

    // ssh exited on its own — reap it and finish collecting stderr.
    let status = child.wait().await?;
    let _ = stderr_task.await;

    if !url_seen {
        let stderr_output = captured.lock().await.join("\n");
        anyhow::bail!(
            "ssh exited before a public URL was received ({status}){}",
            if stderr_output.is_empty() {
                String::new()
            } else {
                format!("\n{stderr_output}")
            }
        );
    }

    out.info("Disconnected (tunnel closed by remote)");
    Ok(())
}

// ─── ssh process ──────────────────────────────────────────────────────────────

/// Spawn the system OpenSSH client with a reverse forward of remote port 80
/// to the local upstream (`host:port`).
fn spawn_ssh(upstream: &str) -> Result<Child> {
    Command::new("ssh")
        .arg("-T") // no PTY — we only read the service banner
        .args(["-o", "StrictHostKeyChecking=accept-new"])
        .args(["-o", "ServerAliveInterval=30"])
        .args(["-o", "ExitOnForwardFailure=yes"])
        .args(["-R", &format!("80:{upstream}")])
        .arg(format!("{SSH_USER}@{SSH_HOST}"))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                anyhow::anyhow!("ssh client not found — install OpenSSH client")
            } else {
                anyhow::anyhow!("Cannot start ssh: {e}")
            }
        })
}

/// Known noisy ssh messages that shouldn't pollute the tunnel output.
fn is_ssh_noise(line: &str) -> bool {
    // Printed by StrictHostKeyChecking=accept-new on first connect
    line.starts_with("Warning: Permanently added")
}

/// The tunnel's public URL, if `line` announces it.
///
/// localhost.run opens with a banner full of links — its docs, the admin
/// site, an FAQ — and the first URL on any line used to be taken for the
/// tunnel's, so `dip share` printed `https://admin.localhost.run/` as the
/// public URL before the real one. The tunnel is announced on a line of its
/// own, `<id>.lhr.life tunneled with tls termination, https://<id>.lhr.life`;
/// the URL is taken from that line, `https` before `http`. Failing that, a
/// bare `https://<id>.lhr.life` — the free tunnel domain, which no banner
/// link uses — still counts, in case the wording changes.
fn extract_url(line: &str) -> Option<&str> {
    let urls: Vec<&str> = line
        .split(|c: char| c.is_whitespace() || c == ',')
        .map(|word| {
            word.trim_matches(|c: char| matches!(c, '[' | ']' | '(' | ')' | '<' | '>' | '"' | '\''))
                .trim_end_matches(['.', ';', ':', '!'])
        })
        .filter(|word| word.starts_with("https://") || word.starts_with("http://"))
        .collect();

    if line.contains("tunneled") {
        return urls
            .iter()
            .find(|url| url.starts_with("https://"))
            .or_else(|| urls.first())
            .copied();
    }
    urls.into_iter().find(|url| {
        let host = url
            .trim_start_matches("https://")
            .trim_start_matches("http://");
        let host = host.trim_end_matches('/');
        !host.contains('/') && host.ends_with(".lhr.life")
    })
}

// ─── tests ────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::extract_url;

    /// A session as localhost.run prints it for an anonymous tunnel: the
    /// banner, the announcement, and the advice after it. Written from its
    /// published banner, not captured — tests never open a real tunnel —
    /// and the ids are made up.
    const SESSION: &str = "\
===============================================================================
Welcome to localhost.run!

Follow your favourite reverse tunnel at [https://twitter.com/localhost_run].

To set up and manage custom domains go to https://admin.localhost.run/

More details on custom domains (and how to enable subdomains of your custom
domain) at https://localhost.run/docs/custom-domains

If you get a permission denied error check the faq for how to connect with a key or
create a free tunnel without a key at [http://localhost:3000/docs/faq#generating-an-ssh-key].

To explore using localhost.run visit the documentation site:
https://localhost.run/docs/

===============================================================================


** your connection id is 1a2b3c4d-5e6f-7a8b-9c0d-1e2f3a4b5c6d, please mention it if you send me a message about an issue. **

authenticated as anonymous user
4f2c9e1a7b3d5e.lhr.life tunneled with tls termination, https://4f2c9e1a7b3d5e.lhr.life
create an account and add your key for a longer lasting domain name. see https://localhost.run/docs/forever-free/ for more information.
Open your tunnel address on your mobile with this QR:
";

    #[test]
    fn of_a_whole_session_only_the_tunnel_is_taken() {
        let urls: Vec<&str> = SESSION.lines().filter_map(extract_url).collect();
        assert_eq!(urls, ["https://4f2c9e1a7b3d5e.lhr.life"]);
    }

    #[test]
    fn the_announcement_gives_its_https_url() {
        assert_eq!(
            extract_url("abc.lhr.life tunneled with tls termination, https://abc.lhr.life"),
            Some("https://abc.lhr.life")
        );
        // A custom domain, announced the same way.
        assert_eq!(
            extract_url("shop.example.com tunneled with tls termination, https://shop.example.com"),
            Some("https://shop.example.com")
        );
        assert_eq!(
            extract_url("abc.lhr.life tunneled, http://abc.lhr.life"),
            Some("http://abc.lhr.life")
        );
    }

    #[test]
    fn a_bare_tunnel_url_still_counts() {
        assert_eq!(
            extract_url("https://abc123.lhr.life"),
            Some("https://abc123.lhr.life")
        );
        assert_eq!(
            extract_url("== ======= ===== == https://abc123def.lhr.life."),
            Some("https://abc123def.lhr.life")
        );
    }

    #[test]
    fn banner_links_are_not_the_tunnel() {
        assert_eq!(extract_url("go to https://admin.localhost.run/"), None);
        assert_eq!(extract_url("https://localhost.run/docs/"), None);
        assert_eq!(extract_url("at [https://twitter.com/localhost_run]."), None);
        assert_eq!(extract_url("see https://x.lhr.life/docs for more"), None);
    }

    #[test]
    fn returns_none_for_line_without_url() {
        assert_eq!(extract_url("connecting to localhost.run..."), None);
        assert_eq!(extract_url(""), None);
        assert_eq!(extract_url("   "), None);
        assert_eq!(extract_url("abc.lhr.life"), None);
    }
}
