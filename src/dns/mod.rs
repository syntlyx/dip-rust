pub mod server;

/// DNS resolver setup for local *.{tld} domains.
///
/// dip runs its own DNS server (server.rs) on a high port (default 5354).
/// macOS routes queries to it via /etc/resolver/<tld> files.
///
/// One-time init
/// -------------
/// `setup_once` takes ownership of /etc/resolver/ (sudo chown current user).
/// After that, dip can create/update/delete resolver files without sudo.
///
/// Ongoing sync
/// ------------
/// `sync_resolver_files` writes one /etc/resolver/<tld> per TLD in config
/// and removes the files of TLDs the previous config had and this one dropped.
///
/// /etc/resolver/ is shared with other tools (a dnsmasq setup, Consul, a
/// container runtime's own domain). dip touches only the files of TLDs its
/// own config names, now or before: never by what a file happens to contain.
use std::io::Write;
use std::process::{Command, Stdio};

use anyhow::Result;

use crate::utils::output::Output;

const RESOLVER_DIR: &str = "/etc/resolver";

// ─── public API ───────────────────────────────────────────────────────────────

/// Called once at `dip proxy init`.
/// Creates /etc/resolver/ if missing, chowns it to the current user,
/// then writes resolver files for all configured TLDs.
pub fn setup_once(
    tlds: &[String],
    previous_tlds: &[String],
    dns_port: u16,
    out: &Output,
) -> Result<()> {
    if cfg!(target_os = "macos") {
        setup_once_macos(tlds, previous_tlds, dns_port, out)
    } else if cfg!(target_os = "linux") {
        setup_linux(tlds, dns_port, out)
    } else {
        out.warning("Automatic DNS setup is only supported on macOS and Linux");
        Ok(())
    }
}

/// Called whenever TLDs or DNS port change.
/// Writes new resolver files and removes those of the TLDs in `previous_tlds`
/// that are no longer configured (no sudo needed after init on macOS).
pub fn sync_resolver_files(tlds: &[String], previous_tlds: &[String], dns_port: u16, out: &Output) {
    if cfg!(target_os = "macos") {
        // Write/update one file per TLD
        for tld in tlds {
            let path = format!("{RESOLVER_DIR}/{tld}");
            let content = resolver_content(dns_port);
            if resolver_needs_update(&path, &content) {
                match std::fs::write(&path, &content) {
                    Ok(_) => out.success(&format!("/etc/resolver/{tld} → 127.0.0.1:{dns_port}")),
                    Err(e) => out.warning(&format!("Failed to write /etc/resolver/{tld}: {e}")),
                }
            }
        }
        remove_stale_resolvers(tlds, previous_tlds, out);
    } else if cfg!(target_os = "linux") && std::path::Path::new("/run/systemd/resolve").exists() {
        let mut changed = false;
        for tld in tlds {
            if setup_systemd_resolved(tld, dns_port, out) {
                changed = true;
            }
        }
        remove_stale_systemd_confs(tlds, out, &mut changed);
        if changed {
            let _ = Command::new("sudo")
                .args(["systemctl", "restart", "systemd-resolved"])
                .status();
        }
    }
}

// ─── macOS ────────────────────────────────────────────────────────────────────

fn setup_once_macos(
    tlds: &[String],
    previous_tlds: &[String],
    dns_port: u16,
    out: &Output,
) -> Result<()> {
    // 1. Create /etc/resolver/ if it doesn't exist
    if !std::path::Path::new(RESOLVER_DIR).exists() {
        out.info("Creating /etc/resolver/ — requires sudo (one-time)...");
        let ok = Command::new("sudo")
            .args(["mkdir", "-p", RESOLVER_DIR])
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if !ok {
            anyhow::bail!("Failed to create {RESOLVER_DIR}");
        }
    }

    // 2. Take ownership of /etc/resolver/ and of dip's own files in it, so
    //    future writes don't need sudo. Its own files, because a previous run
    //    as root may have left them root-owned. Not `chown -R`: the other
    //    files in there belong to other tools.
    let root_owned = root_owned_resolver_files(tlds.iter().chain(previous_tlds));
    if !we_own_resolver_dir() || !root_owned.is_empty() {
        out.info("Taking ownership of /etc/resolver/ — requires sudo (one-time)...");
        let user = current_user();
        let ok = Command::new("sudo")
            .args(["chown", &user, RESOLVER_DIR])
            .args(&root_owned)
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if ok {
            out.success("You now own /etc/resolver/ — future DNS changes need no sudo");
        } else {
            out.warning(&format!(
                "Could not chown {RESOLVER_DIR} — run manually:\n  sudo chown {user} {RESOLVER_DIR} {}",
                root_owned.join(" ")
            ));
        }
    } else {
        out.info("/etc/resolver/ already owned by you");
    }

    // 3. Write resolver files for all configured TLDs
    sync_resolver_files(tlds, previous_tlds, dns_port, out);

    Ok(())
}

// ─── Linux ────────────────────────────────────────────────────────────────────

fn setup_linux(tlds: &[String], dns_port: u16, out: &Output) -> Result<()> {
    if !std::path::Path::new("/run/systemd/resolve").exists() {
        out.warning(
            "systemd-resolved not found — configure DNS manually\n  \
             Add: nameserver 127.0.0.1 to /etc/resolv.conf",
        );
        return Ok(());
    }

    let mut changed = false;
    for tld in tlds {
        if setup_systemd_resolved(tld, dns_port, out) {
            changed = true;
        }
    }
    if changed {
        let _ = Command::new("sudo")
            .args(["systemctl", "restart", "systemd-resolved"])
            .status();
    }
    Ok(())
}

/// Write a systemd-resolved drop-in for the given TLD.
/// Returns true if the file was created or updated (caller should restart systemd-resolved).
fn setup_systemd_resolved(tld: &str, dns_port: u16, out: &Output) -> bool {
    let conf_dir = "/etc/systemd/resolved.conf.d";
    let conf_file = format!("{conf_dir}/dip-{tld}.conf");
    // systemd-resolved always queries port 53; port 53 works directly,
    // other ports require an iptables redirect set up separately.
    let content =
        format!("[Resolve]\nDNS=127.0.0.1\nFallbackDNS=8.8.8.8 1.1.1.1\nDomains=~{tld}\n");

    // Idempotency: skip if content already matches
    if std::fs::read_to_string(&conf_file)
        .map(|c| c.trim() == content.trim())
        .unwrap_or(false)
    {
        out.info(&format!(
            "systemd-resolved .{tld} already configured (port {dns_port})"
        ));
        return false;
    }

    let tmp = format!("/tmp/dip-resolved-{tld}.conf");
    if std::fs::write(&tmp, &content).is_err() {
        out.warning(&format!("Failed to write tmp conf for .{tld}"));
        return false;
    }

    let _ = Command::new("sudo")
        .args(["mkdir", "-p", conf_dir])
        .status();
    let ok = Command::new("sudo")
        .args(["mv", &tmp, &conf_file])
        .status()
        .map(|s| s.success())
        .unwrap_or(false);

    if ok {
        out.success(&format!("systemd-resolved: .{tld} → 127.0.0.1:{dns_port}"));
        true
    } else {
        out.warning(&format!("Failed to configure systemd-resolved for .{tld}"));
        false
    }
}

// ─── helpers ─────────────────────────────────────────────────────────────────

fn resolver_content(dns_port: u16) -> String {
    format!("nameserver 127.0.0.1\nport {dns_port}\n")
}

fn resolver_needs_update(path: &str, expected: &str) -> bool {
    std::fs::read_to_string(path)
        .map(|c| c.trim() != expected.trim())
        .unwrap_or(true)
}

/// Returns true if the current process user owns /etc/resolver/.
fn we_own_resolver_dir() -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let Ok(meta) = std::fs::metadata(RESOLVER_DIR) else {
            return false;
        };
        // SAFETY: getuid() has no preconditions; it never fails and does not
        // touch Rust-managed memory. Always safe to call on Unix.
        unsafe extern "C" {
            fn getuid() -> u32;
        }
        meta.uid() == unsafe { getuid() }
    }
    #[cfg(not(unix))]
    false
}

/// The resolver files of the given TLDs that are owned by root (uid 0):
/// left behind by a dip that was run as root, and not writable until chowned.
fn root_owned_resolver_files<'a>(tlds: impl Iterator<Item = &'a String>) -> Vec<String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let mut paths: Vec<String> = tlds
            .map(|tld| format!("{RESOLVER_DIR}/{tld}"))
            .filter(|path| std::fs::metadata(path).is_ok_and(|m| m.uid() == 0))
            .collect();
        paths.sort();
        paths.dedup();
        paths
    }
    #[cfg(not(unix))]
    {
        let _ = tlds;
        Vec::new()
    }
}

fn current_user() -> String {
    std::env::var("USER")
        .or_else(|_| std::env::var("LOGNAME"))
        .unwrap_or_else(|_| "root".to_string())
}

/// Remove /etc/systemd/resolved.conf.d/dip-{tld}.conf files for TLDs no longer configured.
fn remove_stale_systemd_confs(active_tlds: &[String], out: &Output, changed: &mut bool) {
    let conf_dir = "/etc/systemd/resolved.conf.d";
    let Ok(entries) = std::fs::read_dir(conf_dir) else {
        return;
    };

    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        // Only touch files dip created: dip-{tld}.conf
        let Some(tld) = name
            .strip_prefix("dip-")
            .and_then(|s| s.strip_suffix(".conf"))
        else {
            continue;
        };
        if active_tlds.iter().any(|t| t == tld) {
            continue;
        }
        let conf_path = path.to_string_lossy().to_string();
        let ok = Command::new("sudo")
            .args(["rm", "-f", &conf_path])
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if ok {
            out.info(&format!("Removed stale systemd conf: {name}"));
            *changed = true;
        }
    }
}

/// Remove the /etc/resolver/<tld> files of TLDs that were configured before
/// and are not any more.
///
/// A file is dip's because dip's config named its TLD, not because of what is
/// in it: `nameserver 127.0.0.1` is what any local resolver's file says, and
/// matching on that deleted dnsmasq's and Consul's along with dip's own. The
/// content is still checked, in case the file was replaced by hand since.
fn remove_stale_resolvers(active_tlds: &[String], previous_tlds: &[String], out: &Output) {
    for tld in dropped_tlds(active_tlds, previous_tlds) {
        let path = format!("{RESOLVER_DIR}/{tld}");
        let Ok(content) = std::fs::read_to_string(&path) else {
            continue;
        };
        if !is_dip_resolver_file(&content) {
            continue;
        }
        if std::fs::remove_file(&path).is_ok() {
            out.info(&format!("Removed stale /etc/resolver/{tld}"));
        }
    }
}

/// The TLDs in `previous` that `active` no longer has.
fn dropped_tlds<'a>(active: &[String], previous: &'a [String]) -> Vec<&'a str> {
    previous
        .iter()
        .filter(|tld| !active.contains(tld))
        // A TLD is one label; anything else is not a file name dip wrote.
        .filter(|tld| !tld.is_empty() && !tld.contains(['/', '.']))
        .map(String::as_str)
        .collect()
}

/// Whether a resolver file has exactly the shape [`resolver_content`] writes.
fn is_dip_resolver_file(content: &str) -> bool {
    let mut lines = content.lines().map(str::trim).filter(|l| !l.is_empty());
    lines.next() == Some("nameserver 127.0.0.1")
        && lines
            .next()
            .and_then(|line| line.strip_prefix("port "))
            .is_some_and(|port| port.parse::<u16>().is_ok())
        && lines.next().is_none()
}

/// Write `content` to `path` using `sudo tee`.
#[allow(dead_code)]
fn sudo_write(path: &str, content: &str) -> bool {
    let mut child = match Command::new("sudo")
        .args(["tee", path])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()
    {
        Ok(c) => c,
        Err(_) => return false,
    };

    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(content.as_bytes());
    }

    child.wait().map(|s| s.success()).unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tlds(names: &[&str]) -> Vec<String> {
        names.iter().map(|n| n.to_string()).collect()
    }

    #[test]
    fn only_tlds_dip_had_configured_are_dropped() {
        assert_eq!(
            dropped_tlds(&tlds(&["test"]), &tlds(&["test", "dev"])),
            ["dev"]
        );
        assert!(dropped_tlds(&tlds(&["test"]), &tlds(&["test"])).is_empty());
        // Nothing was configured before: nothing in /etc/resolver is dip's.
        assert!(dropped_tlds(&tlds(&["test"]), &[]).is_empty());
        // Never a path out of the directory.
        assert!(dropped_tlds(&[], &tlds(&["../hosts", "a/b", "", "co.uk"])).is_empty());
    }

    #[test]
    fn a_resolver_file_is_dips_only_in_dips_exact_shape() {
        assert!(is_dip_resolver_file(&resolver_content(5354)));
        assert!(is_dip_resolver_file("nameserver 127.0.0.1\nport 53\n"));

        // dnsmasq, Consul, a container runtime: local resolvers of their own.
        assert!(!is_dip_resolver_file("nameserver 127.0.0.1\n"));
        assert!(!is_dip_resolver_file(
            "nameserver 127.0.0.1\nport 8600\nsearch_order 1\n"
        ));
        assert!(!is_dip_resolver_file(
            "domain consul\nnameserver 127.0.0.1\nport 8600\n"
        ));
        assert!(!is_dip_resolver_file("nameserver 192.168.127.2\n"));
        assert!(!is_dip_resolver_file(""));
    }
}
