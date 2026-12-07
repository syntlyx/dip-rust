use std::path::{Path, PathBuf};

use anyhow::Result;
use serde::{Deserialize, Serialize};

use crate::dirs;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProxyConfig {
    /// Port for plain HTTP — all requests are redirected to HTTPS
    #[serde(default = "default_http_port")]
    pub http_port: u16,
    /// Port for HTTPS
    #[serde(default = "default_https_port")]
    pub https_port: u16,
    /// Built-in DNS server port (must match /etc/resolver/<tld>)
    #[serde(default = "default_dns_port")]
    pub dns_port: u16,
    /// TLDs resolved by the built-in DNS server → 127.0.0.1
    #[serde(default = "default_tlds")]
    pub tlds: Vec<String>,
    /// Upstream DNS servers for forwarding non-local queries
    #[serde(default = "default_upstream_dns")]
    pub upstream_dns: Vec<String>,
    /// Routing rules — exact matches always beat wildcards
    #[serde(default)]
    pub routes: Vec<Route>,
}

impl Default for ProxyConfig {
    fn default() -> Self {
        Self {
            http_port: 80,
            https_port: 443,
            dns_port: 5354,
            tlds: default_tlds(),
            upstream_dns: default_upstream_dns(),
            routes: vec![],
        }
    }
}

fn default_http_port() -> u16 {
    80
}
fn default_https_port() -> u16 {
    443
}
fn default_dns_port() -> u16 {
    5354
}
fn default_tlds() -> Vec<String> {
    vec!["test".to_string()]
}
fn default_upstream_dns() -> Vec<String> {
    vec!["1.1.1.1".to_string(), "8.8.8.8".to_string()]
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Route {
    /// Domain pattern — "api.foo.test" (exact) or "*.foo.test" (wildcard)
    pub domain: String,
    /// Upstream address — "host:port"
    pub upstream: String,
    /// Added by hand (`dip proxy add`), not found on a container's
    /// `dip.host` label. Only `dip proxy remove` takes it away or changes it:
    /// a container that claims the same domain neither replaces it while it
    /// runs nor takes it along when it stops. Routes from before the flag
    /// existed read as found ones.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub manual: bool,
}

impl Route {
    /// A route found on a container's `dip.host` label.
    pub fn found(domain: impl Into<String>, upstream: impl Into<String>) -> Self {
        Self {
            domain: domain.into(),
            upstream: upstream.into(),
            manual: false,
        }
    }
}

pub fn config_path() -> PathBuf {
    dirs::proxy_dir().join("config.json")
}

pub fn load() -> Result<ProxyConfig> {
    let path = config_path();
    if !path.exists() {
        return Ok(ProxyConfig::default());
    }
    let content = std::fs::read_to_string(&path)?;
    serde_json::from_str(&content).map_err(|e| anyhow::anyhow!("Invalid proxy config: {e}"))
}

/// Held while a command reads the config, changes it and writes it back.
///
/// Without it, two dip commands at once — `dip start` in two projects, or a
/// `dip proxy add` beside a `dip stop` — each load the file, change their own
/// part and write the whole file back, and the second one written loses the
/// first one's change. The lock covers what goes with the change: the server
/// cert that has to name the new domains, and restarting the proxy for it.
/// It is released when dropped. The proxy itself only reads the file, and
/// [`save`] replaces it whole, so a reader never needs the lock.
pub struct ConfigLock {
    _file: std::fs::File,
}

/// Wait for, then take, the lock on the config (see [`ConfigLock`]).
pub fn lock() -> Result<ConfigLock> {
    let dir = dirs::proxy_dir();
    std::fs::create_dir_all(&dir)?;
    let path = dir.join("config.lock");
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .map_err(|e| anyhow::anyhow!("Cannot open {}: {e}", path.display()))?;
    file.lock()
        .map_err(|e| anyhow::anyhow!("Cannot lock {}: {e}", path.display()))?;
    Ok(ConfigLock { _file: file })
}

/// Write the config, replacing the file whole: written beside it, then
/// renamed over it. The proxy reloads the file on SIGHUP, and a file written
/// in place could be read half-written, which failed the reload.
pub fn save(config: &ProxyConfig) -> Result<()> {
    save_to(&config_path(), config)
}

fn save_to(path: &Path, config: &ProxyConfig) -> Result<()> {
    let dir = path
        .parent()
        .ok_or_else(|| anyhow::anyhow!("Invalid proxy config path: {}", path.display()))?;
    std::fs::create_dir_all(dir)?;
    let content = serde_json::to_string_pretty(config)?;
    let tmp = dir.join(format!(".config.json.{}.tmp", std::process::id()));
    std::fs::write(&tmp, content)?;
    if let Err(e) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e.into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_manual_route_keeps_its_flag_and_an_old_one_reads_as_found() {
        let old: ProxyConfig = serde_json::from_str(
            r#"{"routes": [{"domain": "shop.test", "upstream": "172.18.0.2:80"}]}"#,
        )
        .unwrap();
        assert!(!old.routes[0].manual);

        let config = ProxyConfig {
            routes: vec![
                Route {
                    manual: true,
                    ..Route::found("api.test", "127.0.0.1:3000")
                },
                Route::found("shop.test", "172.18.0.2:80"),
            ],
            ..ProxyConfig::default()
        };
        let json = serde_json::to_string(&config).unwrap();
        // Found routes are written as before: an older dip reads them as is.
        assert_eq!(json.matches("manual").count(), 1, "{json}");
        let back: ProxyConfig = serde_json::from_str(&json).unwrap();
        assert!(back.routes[0].manual);
        assert!(!back.routes[1].manual);
    }

    #[test]
    fn save_replaces_the_file_and_leaves_nothing_beside_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        std::fs::write(&path, "{ not json, and longer than what replaces it }").unwrap();

        save_to(&path, &ProxyConfig::default()).unwrap();

        let back: ProxyConfig =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(back.https_port, 443);
        let names: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(names, ["config.json"]);
    }
}
