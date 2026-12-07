//! Route management — add, remove, sync, and Docker label discovery.

use std::collections::HashSet;

use crate::utils::style::Stylize;
use anyhow::Result;

use crate::project::ProjectConfig;
use crate::proxy::certs;
use crate::proxy::config::{self, Route};
use crate::runtime::Runtime;
use crate::utils::output::Output;

use super::daemon::{daemon_pid, sighup_daemon, spawn_daemon_reported};

/// The label Compose puts on every container it creates, naming its service.
const COMPOSE_SERVICE_LABEL: &str = "com.docker.compose.service";

// ─── public commands ──────────────────────────────────────────────────────────

/// `dip proxy routes`
pub fn run_routes(no_color: bool) -> Result<()> {
    let out = Output::new(no_color);
    let cfg = config::load()?;
    out.section("proxy routes", || {
        if cfg.routes.is_empty() {
            println!(
                "  {}",
                "no routes — run `dip start` inside a project to populate".dimmed()
            );
        } else {
            for r in &cfg.routes {
                let kind = if r.domain.contains('*') {
                    "wildcard"
                } else {
                    "exact   "
                };
                let origin = if r.manual { "  (added by hand)" } else { "" };
                println!(
                    "  {} {:38} → {}{}",
                    kind.dimmed(),
                    r.domain.cyan(),
                    r.upstream.green(),
                    origin.dimmed()
                );
            }
        }
    });
    Ok(())
}

/// `dip proxy add <domain> <upstream>` — a route of the user's own, which
/// containers that claim the same domain leave alone (see [`Route::manual`]).
pub fn run_add(domain: &str, upstream: &str, no_color: bool) -> Result<()> {
    let out = Output::new(no_color);
    let _lock = config::lock()?;
    let mut cfg = config::load()?;
    cfg.routes.retain(|r| r.domain != domain);
    cfg.routes.push(Route {
        manual: true,
        ..Route::found(domain, upstream)
    });
    config::save(&cfg)?;
    out.success(&format!("{} → {}", domain.cyan(), upstream.green()));

    // The route is no use to a browser until the cert names the domain too.
    let all_domains: Vec<String> = cfg.routes.iter().map(|r| r.domain.clone()).collect();
    let cert_changed = match certs::ensure_server_cert(&all_domains) {
        Ok(changed) => changed,
        Err(e) => {
            out.warning(&format!("Cert update failed: {e}"));
            false
        }
    };
    match (daemon_pid(), cert_changed) {
        (Some(_), false) => sighup_daemon(),
        (Some(_), true) => {
            out.info("TLS cert updated — restarting proxy...");
            super::daemon::run_stop(no_color)?;
            spawn_daemon_reported(&out);
        }
        (None, _) => {}
    }
    Ok(())
}

/// `dip proxy remove <domain>`
pub fn run_remove(domain: &str, no_color: bool) -> Result<()> {
    let out = Output::new(no_color);
    let _lock = config::lock()?;
    let mut cfg = config::load()?;
    let before = cfg.routes.len();
    cfg.routes.retain(|r| r.domain != domain);
    if cfg.routes.len() < before {
        config::save(&cfg)?;
        out.success(&format!("Removed: {domain}"));
        sighup_daemon();
    } else {
        out.warning(&format!("No route for: {domain}"));
    }
    Ok(())
}

/// `dip proxy sync` — discover routes from running docker-compose containers.
pub fn run_sync(no_color: bool) -> Result<()> {
    let project = ProjectConfig::load()?;
    sync_from_project(&project, no_color)
}

// ─── lifecycle helpers (called from start.rs / stop.rs) ──────────────────────

/// Best-effort proxy sync called from lifecycle commands (start, restart).
/// Errors are printed as warnings only when verbose — never propagated.
pub fn apply_sync(project: &ProjectConfig, verbose: bool, no_color: bool) {
    if let Err(e) = sync_from_project(project, no_color)
        && verbose
    {
        Output::new(no_color).warning(&format!("Proxy sync: {e}"));
    }
}

/// Best-effort proxy cleanup called from lifecycle commands (stop).
/// With a `service`, only that service's routes go: the rest of the project
/// is still running and still needs its own.
/// Errors are printed as warnings only when verbose — never propagated.
pub fn apply_unsync(project: &ProjectConfig, service: Option<&str>, verbose: bool, no_color: bool) {
    let domains = claimed_domains(project, service, verbose, no_color);
    apply_unsync_domains(&domains, verbose, no_color);
}

/// The domains this project's containers claim through `dip.host` labels,
/// running or stopped, optionally for one compose service only.
///
/// `dip remove` calls this before it removes the containers: the labels go
/// with them, and the routes could not be found afterwards.
pub fn claimed_domains(
    project: &ProjectConfig,
    service: Option<&str>,
    verbose: bool,
    no_color: bool,
) -> HashSet<String> {
    match discover_project_domains(project, service) {
        Ok(domains) => domains,
        Err(e) => {
            if verbose {
                Output::new(no_color).warning(&format!("Proxy cleanup: {e}"));
            }
            HashSet::new()
        }
    }
}

/// Best-effort removal of the given domains from the proxy config.
pub fn apply_unsync_domains(domains: &HashSet<String>, verbose: bool, no_color: bool) {
    if let Err(e) = unsync_domains(domains, no_color)
        && verbose
    {
        Output::new(no_color).warning(&format!("Proxy cleanup: {e}"));
    }
}

// ─── sync internals ───────────────────────────────────────────────────────────

/// Remove the proxy routes found for `domains` and tell the daemon. A route
/// added by hand for one of them stays.
fn unsync_domains(domains: &HashSet<String>, no_color: bool) -> Result<()> {
    if domains.is_empty() {
        return Ok(());
    }

    let _lock = config::lock()?;
    let mut cfg = config::load()?;
    let removed = remove_found(&mut cfg.routes, domains);
    if removed.is_empty() {
        return Ok(());
    }

    config::save(&cfg)?;

    let out = Output::new(no_color);
    for d in &removed {
        out.info(&format!("  proxy: removed {}", d.as_str().dimmed()));
    }

    // Regenerate cert without the removed domains.
    // If the remaining routes no longer need those SANs, the cert shrinks.
    let remaining: Vec<String> = cfg.routes.iter().map(|r| r.domain.clone()).collect();
    let cert_changed = certs::ensure_server_cert(&remaining).unwrap_or(false);

    match (daemon_pid(), cert_changed) {
        (Some(_), false) => sighup_daemon(),
        (Some(_), true) => {
            out.info("TLS cert updated — restarting proxy...");
            super::daemon::run_stop(no_color)?;
            spawn_daemon_reported(&out);
        }
        (None, _) => {}
    }

    Ok(())
}

/// Discover routes from running containers and update the proxy config.
/// Called from `dip start` after containers are up.
pub fn sync_from_project(project: &ProjectConfig, no_color: bool) -> Result<()> {
    let out = Output::new(no_color);

    let discovered = match discover_routes(project) {
        Ok(r) => r,
        Err(e) => {
            out.warning(&format!("Proxy route discovery failed: {e}"));
            return Ok(());
        }
    };

    if discovered.is_empty() {
        return Ok(());
    }

    let _lock = config::lock()?;
    let mut cfg = config::load()?;
    let (added, kept) = merge_found(&mut cfg.routes, discovered);
    for manual in &kept {
        out.warning(&format!(
            "  proxy: {} keeps the route added by hand → {} (`dip proxy remove {}` hands it to the container)",
            manual.domain.cyan(),
            manual.upstream,
            manual.domain
        ));
    }

    // Regenerate cert if new domains appeared
    let all_domains: Vec<String> = cfg.routes.iter().map(|r| r.domain.clone()).collect();
    let cert_changed = match certs::ensure_server_cert(&all_domains) {
        Ok(v) => v,
        Err(e) => {
            out.warning(&format!("Cert update failed: {e}"));
            false
        }
    };

    config::save(&cfg)?;

    for r in &added {
        out.success(&format!(
            "  proxy: {} → {}",
            r.domain.cyan(),
            r.upstream.green()
        ));
    }

    if !certs::srv_cert_path().exists() {
        return Ok(());
    }

    match (daemon_pid(), cert_changed) {
        (Some(_), false) => {
            // Running, cert unchanged: hot-reload via SIGHUP
            sighup_daemon();
        }
        (Some(_), true) => {
            // Running, cert changed: restart to pick up new cert
            out.info("TLS cert updated — restarting proxy...");
            super::daemon::run_stop(no_color)?;
            spawn_daemon_reported(&out);
        }
        (None, _) => {
            // Not running — start it
            out.info("Starting proxy...");
            spawn_daemon_reported(&out);
        }
    }

    Ok(())
}

/// Put the routes found on running containers in place of the ones found
/// before for the same domains. A route added by hand for one of those
/// domains stays as it is. Returns the routes put in and the manual ones that
/// kept their domain.
fn merge_found(routes: &mut Vec<Route>, found: Vec<Route>) -> (Vec<Route>, Vec<Route>) {
    let manual: Vec<Route> = routes.iter().filter(|r| r.manual).cloned().collect();
    let (kept, added): (Vec<Route>, Vec<Route>) = found
        .into_iter()
        .partition(|r| manual.iter().any(|m| m.domain == r.domain));
    let kept = manual
        .into_iter()
        .filter(|m| kept.iter().any(|r| r.domain == m.domain))
        .collect();
    routes.retain(|r| r.manual || !added.iter().any(|a| a.domain == r.domain));
    routes.extend(added.iter().cloned());
    (added, kept)
}

/// Remove the found routes for `domains`; the ones added by hand stay.
/// Returns the domains whose route went.
fn remove_found(routes: &mut Vec<Route>, domains: &HashSet<String>) -> Vec<String> {
    let mut removed = Vec::new();
    routes.retain(|r| {
        let goes = !r.manual && domains.contains(&r.domain);
        if goes {
            removed.push(r.domain.clone());
        }
        !goes
    });
    removed.sort();
    removed
}

// ─── runtime label discovery ──────────────────────────────────────────────────

/// Collect domain names for the containers in this project (running or stopped).
fn discover_project_domains(
    project: &ProjectConfig,
    service: Option<&str>,
) -> Result<HashSet<String>> {
    let rt = Runtime::new(project.clone(), false, true);
    let containers = rt.project_containers(true)?;
    Ok(domains_of(
        containers.iter().map(|container| &container.labels),
        service,
    ))
}

/// The `dip.host` domains in a set of container label maps. With a `service`,
/// only containers of that compose service count.
fn domains_of<'a>(
    labels: impl Iterator<Item = &'a serde_json::Value>,
    service: Option<&str>,
) -> HashSet<String> {
    labels
        .filter(|labels| match service {
            Some(service) => labels[COMPOSE_SERVICE_LABEL].as_str() == Some(service),
            None => true,
        })
        .flat_map(parse_host_labels)
        .map(|(domain, _port)| domain)
        .collect()
}

/// Read `dip.host*` labels from running containers and return proxy routes.
fn discover_routes(project: &ProjectConfig) -> Result<Vec<Route>> {
    let rt = Runtime::new(project.clone(), false, true);
    let mut routes = Vec::new();
    for container in rt.project_containers(false)? {
        let host_entries = parse_host_labels(&container.labels);
        if host_entries.is_empty() {
            continue;
        }

        let Some(ip) = container.ip else {
            eprintln!("dip-proxy: no IP for container — skipping");
            continue;
        };

        for (domain, port) in host_entries {
            routes.push(Route::found(domain, format!("{ip}:{port}")));
        }
    }

    Ok(routes)
}

// ─── label parsing ────────────────────────────────────────────────────────────

/// Parse all `dip.host*` labels from a container's label map.
///
/// Supports:
///   dip.host: "example.test:80"
///   dip.host.web: "example.test:80"
///   dip.host.api: "api.example.test:3000"
///
/// Value format: "domain:port" or "domain" (defaults to port 80).
pub fn parse_host_labels(labels: &serde_json::Value) -> Vec<(String, String)> {
    let Some(map) = labels.as_object() else {
        return vec![];
    };

    let mut entries = Vec::new();

    for (key, value) in map {
        if key != "dip.host" && !key.starts_with("dip.host.") {
            continue;
        }

        let raw = value
            .as_str()
            .unwrap_or("")
            .trim()
            .trim_matches('"')
            .trim_matches('\'')
            .trim();

        if raw.is_empty() {
            continue;
        }

        let (domain, port) = if let Some((d, p)) = raw.split_once(':') {
            (
                d.trim().trim_matches('"').trim_matches('\'').to_string(),
                p.trim().to_string(),
            )
        } else {
            (raw.to_string(), "80".to_string())
        };

        if !domain.is_empty() {
            entries.push((domain, port));
        }
    }

    entries
}

// ─── tests ────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    fn labels(pairs: &[(&str, &str)]) -> serde_json::Value {
        let map: serde_json::Map<String, serde_json::Value> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), serde_json::Value::String(v.to_string())))
            .collect();
        serde_json::Value::Object(map)
    }

    #[test]
    fn stopping_one_service_releases_only_its_own_domains() {
        let nginx = labels(&[
            ("com.docker.compose.service", "nginx"),
            ("dip.host", "shop.test:80"),
        ]);
        let mailpit = labels(&[
            ("com.docker.compose.service", "mailpit"),
            ("dip.host", "mail.shop.test:8025"),
        ]);
        let queue = labels(&[("com.docker.compose.service", "queue")]);
        let project = [nginx, mailpit, queue];

        let of = |service| {
            let mut domains: Vec<String> =
                domains_of(project.iter(), service).into_iter().collect();
            domains.sort();
            domains
        };

        assert_eq!(of(None), ["mail.shop.test", "shop.test"]);
        assert_eq!(of(Some("mailpit")), ["mail.shop.test"]);
        assert!(of(Some("queue")).is_empty());
        assert!(of(Some("no-such-service")).is_empty());
    }

    fn manual(domain: &str, upstream: &str) -> Route {
        Route {
            manual: true,
            ..Route::found(domain, upstream)
        }
    }

    fn table(routes: &[Route]) -> Vec<(String, String, bool)> {
        let mut rows: Vec<_> = routes
            .iter()
            .map(|r| (r.domain.clone(), r.upstream.clone(), r.manual))
            .collect();
        rows.sort();
        rows
    }

    #[test]
    fn a_sync_replaces_found_routes_and_leaves_manual_ones() {
        let mut routes = vec![
            Route::found("shop.test", "172.18.0.2:80"),
            manual("api.shop.test", "127.0.0.1:3000"),
            Route::found("other.test", "172.19.0.2:80"),
        ];
        let (added, kept) = merge_found(
            &mut routes,
            vec![
                Route::found("shop.test", "172.18.0.5:80"),
                Route::found("api.shop.test", "172.18.0.6:3000"),
            ],
        );

        assert_eq!(
            table(&routes),
            [
                ("api.shop.test".into(), "127.0.0.1:3000".into(), true),
                ("other.test".into(), "172.19.0.2:80".into(), false),
                ("shop.test".into(), "172.18.0.5:80".into(), false),
            ]
        );
        assert_eq!(
            table(&added),
            [("shop.test".into(), "172.18.0.5:80".into(), false)]
        );
        assert_eq!(
            table(&kept),
            [("api.shop.test".into(), "127.0.0.1:3000".into(), true)]
        );
    }

    #[test]
    fn stopping_a_project_leaves_a_manual_route_for_its_domain() {
        let mut routes = vec![
            Route::found("shop.test", "172.18.0.2:80"),
            manual("api.shop.test", "127.0.0.1:3000"),
            Route::found("other.test", "172.19.0.2:80"),
        ];
        let domains: HashSet<String> = ["shop.test", "api.shop.test"]
            .into_iter()
            .map(String::from)
            .collect();

        assert_eq!(remove_found(&mut routes, &domains), ["shop.test"]);
        assert_eq!(
            table(&routes),
            [
                ("api.shop.test".into(), "127.0.0.1:3000".into(), true),
                ("other.test".into(), "172.19.0.2:80".into(), false),
            ]
        );
    }

    #[test]
    fn single_host_label() {
        let l = labels(&[("dip.host", "app.test:80")]);
        let entries = parse_host_labels(&l);
        assert_eq!(entries, vec![("app.test".to_string(), "80".to_string())]);
    }

    #[test]
    fn named_host_labels() {
        let l = labels(&[
            ("dip.host.web", "app.test:80"),
            ("dip.host.api", "api.test:3000"),
        ]);
        let mut entries = parse_host_labels(&l);
        entries.sort();
        assert!(entries.contains(&("app.test".to_string(), "80".to_string())));
        assert!(entries.contains(&("api.test".to_string(), "3000".to_string())));
    }

    #[test]
    fn default_port_80_when_omitted() {
        let l = labels(&[("dip.host", "app.test")]);
        let entries = parse_host_labels(&l);
        assert_eq!(entries[0].1, "80");
    }

    #[test]
    fn quoted_values_handled() {
        let l = labels(&[("dip.host", "\"app.test:80\"")]);
        let entries = parse_host_labels(&l);
        assert_eq!(entries[0].0, "app.test");
    }

    #[test]
    fn non_dip_labels_ignored() {
        let l = labels(&[
            ("com.docker.compose.service", "app"),
            ("dip.host", "app.test:80"),
        ]);
        let entries = parse_host_labels(&l);
        assert_eq!(entries.len(), 1);
    }

    #[test]
    fn no_labels_returns_empty() {
        let entries = parse_host_labels(&serde_json::Value::Null);
        assert!(entries.is_empty());
    }
}
