/// Docker event watcher.
///
/// Watches `docker events` and keeps proxy routes in sync automatically:
///
///   container start → inspect new IP → add/update route
///   container stop  → remove route
///
/// This handles OrbStack/Docker Desktop restarts where container IPs change —
/// routes update within seconds without any manual `dip start`.
///
/// Events only cover the time the stream is connected, so every (re)connect
/// and every reload of the config file is followed by a [`resync`] against the
/// containers that are running at that moment.
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::Deserialize;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;
use tokio::sync::RwLock;

use super::config::Route;

const MIN_BACKOFF: Duration = Duration::from_secs(2);
const MAX_BACKOFF: Duration = Duration::from_secs(30);
/// A stream that lasted this long was a working one: its end is a new outage,
/// not another failed attempt of the same one.
const STABLE_AFTER: Duration = Duration::from_secs(60);

/// Compose marks `docker compose run` containers with this label. They carry
/// the service's `dip.host` labels but are not the service.
const ONE_OFF_LABEL: &str = "com.docker.compose.oneoff";

// ─── types ────────────────────────────────────────────────────────────────────

#[derive(Debug, Deserialize)]
struct DockerEvent {
    #[serde(rename = "Action")]
    action: String,
    #[serde(rename = "Actor")]
    actor: Actor,
}

/// The container an event is about. Its ID is read from here and not from the
/// event's top-level `id`: that one is a legacy field Docker 29 (API 1.52)
/// stopped sending, and requiring it made every event fail to parse.
#[derive(Debug, Deserialize)]
struct Actor {
    #[serde(rename = "ID")]
    id: String,
    #[serde(rename = "Attributes", default)]
    attributes: HashMap<String, String>,
}

/// Which container last claimed each domain.
///
/// Routes are keyed by domain, but several containers can carry the same
/// `dip.host` label over time: Compose recreates a service by starting the new
/// container before it destroys the old one. Without knowing the owner, the
/// old container's `destroy` would take the new container's route with it.
#[derive(Debug, Default)]
struct Owners(HashMap<String, String>);

impl Owners {
    fn claim(&mut self, domain: &str, container: &str) {
        self.0.insert(domain.to_string(), container.to_string());
    }

    /// The domains to drop now that `container` is gone: the ones it owns, and
    /// the ones nobody is known to own (routes loaded from the config file).
    fn release(&mut self, domains: Vec<String>, container: &str) -> Vec<String> {
        domains
            .into_iter()
            .filter(|domain| match self.0.get(domain) {
                Some(owner) if owner == container => {
                    self.0.remove(domain);
                    true
                }
                Some(_) => false,
                None => true,
            })
            .collect()
    }
}

static OWNERS: Mutex<Option<Owners>> = Mutex::new(None);

fn with_owners<T>(f: impl FnOnce(&mut Owners) -> T) -> T {
    let mut guard = OWNERS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    f(guard.get_or_insert_with(Owners::default))
}

/// What the log last said about the event stream, so that it reports changes
/// and not every retry: a Docker that is switched off used to add two lines
/// every 30 seconds for as long as it stayed off.
#[derive(Clone, Copy, PartialEq)]
enum Reported {
    Nothing,
    Watching,
    Down,
}

// ─── public entry point ───────────────────────────────────────────────────────

/// Run the Docker event watcher. Restarts automatically on errors.
pub async fn run(routes: Arc<RwLock<Vec<Route>>>) {
    let mut backoff = MIN_BACKOFF;
    let mut reported = Reported::Nothing;
    loop {
        let began = Instant::now();
        let error = watch_loop(&routes, &mut reported).await;
        if began.elapsed() >= STABLE_AFTER {
            backoff = MIN_BACKOFF;
        }
        if reported != Reported::Down {
            eprintln!("dip-watcher: {error}; retrying until Docker answers");
            reported = Reported::Down;
        }
        tokio::time::sleep(backoff).await;
        backoff = (backoff * 2).min(MAX_BACKOFF);
    }
}

/// Bring the routes in line with the containers that are running right now.
///
/// Returns false when Docker did not answer. Routes of containers that are
/// not running are left alone: they may be manual ones (`dip proxy add`).
pub async fn resync(routes: &Arc<RwLock<Vec<Route>>>) -> bool {
    let Some(containers) = running_containers().await else {
        return false;
    };

    let mut w = routes.write().await;
    for container in &containers {
        if container.one_off() {
            continue;
        }
        let Some(ip) = &container.ip else { continue };
        for (domain, port) in dip_host_entries(&container.labels) {
            with_owners(|owners| owners.claim(&domain, &container.id));
            set_route(&mut w, &domain, format!("{ip}:{port}"));
        }
    }
    true
}

// ─── event loop ──────────────────────────────────────────────────────────────

/// Follow the event stream until it ends, and say why it did.
async fn watch_loop(routes: &Arc<RwLock<Vec<Route>>>, reported: &mut Reported) -> anyhow::Error {
    match follow_events(routes, reported).await {
        Ok(()) => anyhow::anyhow!("docker events stream ended"),
        Err(e) => e,
    }
}

async fn follow_events(
    routes: &Arc<RwLock<Vec<Route>>>,
    reported: &mut Reported,
) -> anyhow::Result<()> {
    let mut child = Command::new("docker")
        .args([
            "events",
            "--format",
            "{{json .}}",
            "--filter",
            "type=container",
        ])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| anyhow::anyhow!("cannot spawn `docker events`: {e}"))?;

    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| anyhow::anyhow!("no stdout from docker events"))?;

    let mut lines = BufReader::new(stdout).lines();

    // After the stream is open, so that nothing starts unseen in between:
    // whatever happened while it was closed is caught up here.
    if resync(routes).await && *reported != Reported::Watching {
        eprintln!("dip-watcher: watching Docker events");
        *reported = Reported::Watching;
    }

    while let Some(line) = lines.next_line().await? {
        let event = match serde_json::from_str::<DockerEvent>(&line) {
            Ok(event) => event,
            Err(e) => {
                // Loud on purpose: skipping these silently is how a changed
                // event format went unnoticed.
                eprintln!("dip-watcher: unreadable event ({e}): {line}");
                continue;
            }
        };

        if is_one_off(&event.actor.attributes) {
            continue;
        }

        match event.action.as_str() {
            "start" => {
                // Runs as a task so a burst of starting containers (dip start
                // on a big project) doesn't serialize behind each other's
                // 400ms networking-init pause. If the container dies before
                // the task runs, inspect returns no IP and we simply skip it.
                let routes = routes.clone();
                tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_millis(400)).await;
                    handle_start(&event, &routes).await;
                });
            }
            // Not `kill`: Docker reports it for every signal sent, including
            // the ones a container survives (`docker kill -s HUP`). A
            // container that does go down reports `die`.
            "stop" | "die" | "destroy" => {
                handle_stop(&event, routes).await;
            }
            _ => {}
        }
    }

    Ok(())
}

// ─── event handlers ───────────────────────────────────────────────────────────

/// Container started — inspect its IP and register routes for all dip.host labels.
async fn handle_start(event: &DockerEvent, routes: &Arc<RwLock<Vec<Route>>>) {
    let host_entries = dip_host_entries(&event.actor.attributes);
    if host_entries.is_empty() {
        return; // not a dip container
    }

    let id = &event.actor.id;
    let Some(ip) = container_ip(id).await else {
        eprintln!(
            "dip-watcher: cannot get IP for container {}",
            id.get(..12).unwrap_or(id)
        );
        return;
    };

    let mut w = routes.write().await;
    for (domain, port) in &host_entries {
        with_owners(|owners| owners.claim(domain, id));
        set_route(&mut w, domain, format!("{ip}:{port}"));
    }
}

/// Container stopped — remove the routes it owns.
async fn handle_stop(event: &DockerEvent, routes: &Arc<RwLock<Vec<Route>>>) {
    let domains: Vec<String> = dip_host_entries(&event.actor.attributes)
        .into_iter()
        .map(|(domain, _)| domain)
        .collect();

    if domains.is_empty() {
        return;
    }

    let released = with_owners(|owners| owners.release(domains, &event.actor.id));

    let mut w = routes.write().await;
    for domain in &released {
        let before = w.len();
        // A route added by hand is not the container's to take along.
        w.retain(|r| r.manual || r.domain != *domain);
        if w.len() < before {
            eprintln!("dip-watcher: - {domain}");
        }
    }
}

/// Point `domain` at `upstream`, logging only when that changes something.
/// A route added by hand for the domain wins: it is left as it is.
fn set_route(routes: &mut Vec<Route>, domain: &str, upstream: String) {
    if routes
        .iter()
        .any(|r| r.domain == domain && (r.manual || r.upstream == upstream))
    {
        return;
    }
    routes.retain(|r| r.domain != domain);
    eprintln!("dip-watcher: + {domain} → {upstream}");
    routes.push(Route::found(domain, upstream));
}

// ─── helpers ─────────────────────────────────────────────────────────────────

/// A running container, as far as routing cares.
#[derive(Debug, PartialEq)]
struct RunningContainer {
    id: String,
    ip: Option<String>,
    labels: HashMap<String, String>,
}

impl RunningContainer {
    fn one_off(&self) -> bool {
        is_one_off(&self.labels)
    }
}

fn is_one_off(labels: &HashMap<String, String>) -> bool {
    labels
        .get(ONE_OFF_LABEL)
        .is_some_and(|value| value.eq_ignore_ascii_case("true"))
}

/// One line per container: ID, addresses, labels as JSON — tab-separated.
/// The tabs are real ones; JSON escapes any tab inside a label.
const INSPECT_FORMAT: &str =
    "{{.Id}}\t{{range .NetworkSettings.Networks}}{{.IPAddress}} {{end}}\t{{json .Config.Labels}}";

/// Every running container, or None when Docker does not answer.
async fn running_containers() -> Option<Vec<RunningContainer>> {
    let ps = Command::new("docker")
        .args(["ps", "-q", "--no-trunc"])
        .stderr(std::process::Stdio::null())
        .output()
        .await
        .ok()?;
    if !ps.status.success() {
        return None;
    }
    let ids = String::from_utf8_lossy(&ps.stdout);
    let ids: Vec<&str> = ids.split_whitespace().collect();
    if ids.is_empty() {
        return Some(Vec::new());
    }

    // The exit status is not checked: a container that went away since `ps`
    // fails its own line only, and the rest are still printed.
    let inspect = Command::new("docker")
        .args(["inspect", "--format", INSPECT_FORMAT])
        .args(&ids)
        .stderr(std::process::Stdio::null())
        .output()
        .await
        .ok()?;
    Some(
        String::from_utf8_lossy(&inspect.stdout)
            .lines()
            .filter_map(parse_inspect_line)
            .collect(),
    )
}

fn parse_inspect_line(line: &str) -> Option<RunningContainer> {
    let mut fields = line.splitn(3, '\t');
    let id = fields.next().filter(|id| !id.is_empty())?;
    let addresses = fields.next()?;
    // `null` for a container without labels.
    let labels: Option<HashMap<String, String>> = serde_json::from_str(fields.next()?).ok()?;
    Some(RunningContainer {
        id: id.to_string(),
        ip: first_ip(addresses),
        labels: labels.unwrap_or_default(),
    })
}

/// Extract all `dip.host` / `dip.host.*` label values from a container's attributes.
/// Returns `(domain, port)` pairs.
fn dip_host_entries(attrs: &HashMap<String, String>) -> Vec<(String, String)> {
    attrs
        .iter()
        .filter(|(k, _)| k.as_str() == "dip.host" || k.starts_with("dip.host."))
        .map(|(_, v)| parse_host_value(v))
        .collect()
}

/// Get the primary IP address of a running container.
async fn container_ip(id: &str) -> Option<String> {
    let out = Command::new("docker")
        .args([
            "inspect",
            "--format",
            "{{range .NetworkSettings.Networks}}{{.IPAddress}} {{end}}",
            id,
        ])
        .output()
        .await
        .ok()?;

    first_ip(&String::from_utf8_lossy(&out.stdout))
}

/// Pick one address from `docker inspect`'s space-separated, one-per-network
/// list. A container attached to several networks has several, and gluing
/// them together ("172.18.0.5172.19.0.3") made a route nothing could reach.
/// The first one is also what `dip proxy sync` settles on.
fn first_ip(inspect_output: &str) -> Option<String> {
    inspect_output
        .split_whitespace()
        .find(|token| token.parse::<std::net::IpAddr>().is_ok())
        .map(str::to_string)
}

/// Parse `"domain:port"` or `"domain"` → `(domain, port)`.
fn parse_host_value(value: &str) -> (String, String) {
    let value = value.trim().trim_matches('"').trim_matches('\'');
    if let Some((d, p)) = value.split_once(':') {
        (d.trim().to_string(), p.trim().to_string())
    } else {
        (value.to_string(), "80".to_string())
    }
}

// ─── tests ────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    /// A `start` event exactly as Docker 29.8 (API 1.56) prints it.
    const EVENT_DOCKER_29: &str = r#"{"Type":"container","Action":"start","Actor":{"ID":"313665376e24b0c3090ebb8d5989aaae5e197b16b68ae31e5188d598221af256","Attributes":{"dip.host":"shop.test:80","image":"nginx:alpine","name":"shop-nginx-1"}},"scope":"local","time":1796652982,"timeNano":1796652982710680013}"#;

    /// The same event from an engine older than 29, with the legacy fields.
    const EVENT_LEGACY: &str = r#"{"status":"start","id":"313665376e24b0c3090ebb8d5989aaae5e197b16b68ae31e5188d598221af256","from":"nginx:alpine","Type":"container","Action":"start","Actor":{"ID":"313665376e24b0c3090ebb8d5989aaae5e197b16b68ae31e5188d598221af256","Attributes":{"dip.host":"shop.test:80","image":"nginx:alpine","name":"shop-nginx-1"}},"scope":"local","time":1796652982,"timeNano":1796652982710680013}"#;

    #[test]
    fn events_parse_with_and_without_the_legacy_id_field() {
        for line in [EVENT_DOCKER_29, EVENT_LEGACY] {
            let event: DockerEvent = serde_json::from_str(line).expect(line);
            assert_eq!(event.action, "start");
            assert!(event.actor.id.starts_with("313665376e24"));
            assert_eq!(
                dip_host_entries(&event.actor.attributes),
                [("shop.test".to_string(), "80".to_string())]
            );
        }
    }

    #[test]
    fn a_replaced_container_does_not_take_the_new_ones_route() {
        let domains = || vec!["shop.test".to_string()];
        let mut owners = Owners::default();

        // Compose recreating a service: the new container starts before the
        // old one is destroyed.
        owners.claim("shop.test", "old");
        owners.claim("shop.test", "new");
        assert!(owners.release(domains(), "old").is_empty());
        assert_eq!(owners.release(domains(), "new"), domains());

        // Nobody known to own it (a route loaded from the config file): the
        // container that stops is taken to be the one behind it.
        assert_eq!(owners.release(domains(), "new"), domains());
    }

    #[test]
    fn compose_run_containers_are_not_the_service() {
        let labelled =
            |value: &str| HashMap::from([(ONE_OFF_LABEL.to_string(), value.to_string())]);
        assert!(is_one_off(&labelled("True")));
        assert!(!is_one_off(&labelled("False")));
        assert!(!is_one_off(&HashMap::new()));
    }

    #[test]
    fn inspect_lines_become_running_containers() {
        let line =
            "abc123\t172.18.0.5 172.19.0.3 \t{\"dip.host\":\"shop.test:80\",\"a\":\"tab\\there\"}";
        let container = parse_inspect_line(line).expect("a container");
        assert_eq!(container.id, "abc123");
        assert_eq!(container.ip.as_deref(), Some("172.18.0.5"));
        assert_eq!(container.labels["dip.host"], "shop.test:80");
        assert_eq!(container.labels["a"], "tab\there");

        // No labels at all, and no address yet.
        let bare = parse_inspect_line("def456\t \tnull").expect("a container");
        assert_eq!(bare.ip, None);
        assert!(bare.labels.is_empty());

        assert_eq!(parse_inspect_line(""), None);
        assert_eq!(parse_inspect_line("error: no such object"), None);
    }

    #[test]
    fn setting_a_route_replaces_the_domains_old_upstream() {
        let mut routes = vec![Route::found("shop.test", "172.18.0.5:80")];
        set_route(&mut routes, "shop.test", "172.18.0.9:80".to_string());
        set_route(&mut routes, "shop.test", "172.18.0.9:80".to_string());
        assert_eq!(routes.len(), 1);
        assert_eq!(routes[0].upstream, "172.18.0.9:80");
    }

    /// A container that claims a domain someone routed by hand neither takes
    /// the route over when it starts nor takes it along when it stops.
    #[tokio::test]
    async fn a_container_leaves_a_manual_route_alone() {
        let manual = Route {
            manual: true,
            ..Route::found("shop.test", "127.0.0.1:3000")
        };
        let mut routes = vec![manual];
        set_route(&mut routes, "shop.test", "172.18.0.9:80".to_string());
        assert_eq!(routes.len(), 1);
        assert_eq!(routes[0].upstream, "127.0.0.1:3000");

        let routes = Arc::new(RwLock::new(routes));
        let stop = DockerEvent {
            action: "die".to_string(),
            actor: Actor {
                id: "a-container-nobody-owns-routes-for".to_string(),
                attributes: HashMap::from([("dip.host".to_string(), "shop.test:80".to_string())]),
            },
        };
        handle_stop(&stop, &routes).await;
        assert_eq!(routes.read().await.len(), 1);
    }

    #[test]
    fn first_ip_takes_one_address_from_a_multi_network_container() {
        assert_eq!(first_ip("172.18.0.5 \n"), Some("172.18.0.5".to_string()));
        assert_eq!(
            first_ip("172.18.0.5 172.19.0.3 \n"),
            Some("172.18.0.5".to_string())
        );
        // A network the container is attached to but has no address on yet
        // prints an empty field; the template's separator keeps it apart.
        assert_eq!(first_ip(" 172.19.0.3 \n"), Some("172.19.0.3".to_string()));
        assert_eq!(first_ip("\n"), None);
        assert_eq!(first_ip("<no value> \n"), None);
    }

    #[test]
    fn parse_host_with_port() {
        let (d, p) = parse_host_value("backend.test:3000");
        assert_eq!(d, "backend.test");
        assert_eq!(p, "3000");
    }

    #[test]
    fn parse_host_without_port_defaults_80() {
        let (d, p) = parse_host_value("backend.test");
        assert_eq!(d, "backend.test");
        assert_eq!(p, "80");
    }

    #[test]
    fn parse_host_strips_quotes() {
        let (d, p) = parse_host_value("\"backend.test:80\"");
        assert_eq!(d, "backend.test");
        assert_eq!(p, "80");
    }

    #[test]
    fn dip_host_entries_picks_all_labels() {
        let mut attrs = HashMap::new();
        attrs.insert("dip.host".to_string(), "app.test:80".to_string());
        attrs.insert("dip.host.api".to_string(), "api.test:3000".to_string());
        attrs.insert(
            "com.docker.compose.project".to_string(),
            "myapp".to_string(),
        );

        let mut entries = dip_host_entries(&attrs);
        entries.sort();
        assert_eq!(entries.len(), 2);
        assert!(entries.contains(&("api.test".to_string(), "3000".to_string())));
        assert!(entries.contains(&("app.test".to_string(), "80".to_string())));
    }

    #[test]
    fn dip_host_entries_empty_for_non_dip_container() {
        let mut attrs = HashMap::new();
        attrs.insert(
            "com.docker.compose.service".to_string(),
            "redis".to_string(),
        );
        assert!(dip_host_entries(&attrs).is_empty());
    }
}
