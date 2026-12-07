use std::net::SocketAddr;

use crate::utils::style::Stylize;
use anyhow::Result;
use tokio::net::{TcpListener, TcpStream};

use crate::commands::proxy::parse_host_labels;
use crate::project::ProjectConfig;
use crate::proxy::dialer::{self, Dialer};
use crate::proxy::upstream::CONNECT_TIMEOUT;
use crate::runtime::Runtime;
use crate::utils::output::Output;

pub fn run(port: Option<u16>, service: Option<&str>, verbose: bool, no_color: bool) -> Result<()> {
    let out = Output::new(no_color);

    // --port: something listening on this machine, which ssh reaches itself.
    // Otherwise a container, which it may not (see `start_relay`).
    let (upstream, label, via_relay) = if let Some(p) = port {
        (format!("127.0.0.1:{p}"), format!("localhost:{p}"), false)
    } else {
        let (upstream, label) = detect_upstream(service, verbose)?;
        (upstream, label, true)
    };

    out.section("dip share", || {
        println!("  Tunneling {} → localhost.run", label.cyan());
        println!("  Press {} to stop\n", "Ctrl+C".dimmed());
    });

    let rt = tokio::runtime::Runtime::new()?;
    rt.block_on(async {
        if !via_relay {
            return crate::tunnel::run_tunnel(&upstream, &out).await;
        }
        dialer::init_quietly().await;
        let dialer = dialer::current();
        // Before the tunnel opens: a target that cannot be reached is
        // better reported now than as a 502 on the public URL.
        drop(dial(dialer, &upstream).await?);
        if let Dialer::Socks5(agent) = dialer {
            out.info(&format!(
                "Reaching {upstream} through whalet's SOCKS agent at {agent}"
            ));
        }
        let (relay_addr, relay) = start_relay(upstream.clone()).await?;
        crate::utils::log_verbose(verbose, &format!("Relay: {relay_addr} → {upstream}"));
        let result = crate::tunnel::run_tunnel(&relay_addr.to_string(), &out).await;
        // ssh is gone, and with it every reason for the relay to listen.
        relay.abort();
        result
    })
}

/// Listen on an ephemeral port of 127.0.0.1 and pass every connection on to
/// `upstream` — a container address — through the dialer.
///
/// `ssh -R` connects to its forward target from this machine, and a container
/// address is not always reachable from here: with whalet on macOS only its
/// SOCKS agent gets into the VM. Handed the container's own address, the
/// tunnel opened, the URL was printed, and every request through it failed.
/// The relay dials the way the proxy does — through the agent when it is up,
/// directly otherwise — so whatever the proxy reaches, a share reaches too.
async fn start_relay(upstream: String) -> Result<(SocketAddr, tokio::task::JoinHandle<()>)> {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
    let addr = listener.local_addr()?;
    let task = tokio::spawn(async move {
        loop {
            let mut inbound = match listener.accept().await {
                Ok((stream, _)) => stream,
                Err(e) => {
                    eprintln!("  relay: accept failed: {e}");
                    tokio::time::sleep(std::time::Duration::from_millis(250)).await;
                    continue;
                }
            };
            let upstream = upstream.clone();
            tokio::spawn(async move {
                // The agent may come or go while the share runs.
                match dial(dialer::current(), &upstream).await {
                    // Each direction ends on its own: one side closing its
                    // write half shuts the other's, and the reverse
                    // direction carries on until it ends too.
                    Ok(mut outbound) => {
                        let _ = tokio::io::copy_bidirectional(&mut inbound, &mut outbound).await;
                    }
                    Err(e) => eprintln!("  relay: {e}"),
                }
            });
        }
    });
    Ok((addr, task))
}

/// Connect to `upstream` the way the proxy does, with its deadline.
async fn dial(dialer: Dialer, upstream: &str) -> Result<TcpStream> {
    match tokio::time::timeout(CONNECT_TIMEOUT, dialer.connect(upstream)).await {
        Ok(Ok(stream)) => Ok(stream),
        Ok(Err(e)) => anyhow::bail!("Cannot reach {upstream}: {e}"),
        Err(_) => anyhow::bail!(
            "Cannot reach {upstream}: no answer within {}s — is the service running?",
            CONNECT_TIMEOUT.as_secs()
        ),
    }
}

/// One place a tunnel could point at: a `dip.host` label on one of this
/// project's running containers.
#[derive(Debug, Clone, PartialEq)]
struct Target {
    service: String,
    domain: String,
    upstream: String,
}

/// Detect the upstream to tunnel from this project's running containers.
///
/// From the containers and not from the proxy's route table: that one holds
/// every project's routes, and picking from it by name could publish another
/// project's container on a public URL.
/// Returns (upstream, display_label).
fn detect_upstream(service: Option<&str>, _verbose: bool) -> Result<(String, String)> {
    let project = ProjectConfig::load()?;
    let domain = project.get_env().get("DOMAIN").cloned().unwrap_or_default();

    let rt = Runtime::new(project, false, true);
    let targets: Vec<Target> = rt
        .project_containers(false)?
        .iter()
        .flat_map(|container| {
            let service = container.labels["com.docker.compose.service"]
                .as_str()
                .unwrap_or_default()
                .to_string();
            let ip = container.ip.clone();
            parse_host_labels(&container.labels)
                .into_iter()
                .filter_map(move |(domain, port)| {
                    Some(Target {
                        service: service.clone(),
                        domain,
                        upstream: format!("{}:{port}", ip.as_ref()?),
                    })
                })
        })
        .collect();

    let target = pick_target(&targets, service, &domain)?;
    Ok((target.upstream.clone(), target.domain.clone()))
}

/// Choose among the project's targets: the named Compose service, or without
/// a name the project's main domain.
fn pick_target<'a>(
    targets: &'a [Target],
    service: Option<&str>,
    domain: &str,
) -> Result<&'a Target> {
    if targets.is_empty() {
        anyhow::bail!(
            "No running container of this project has a dip.host label — run `dip start` \
             first, or use --port to specify the port manually"
        );
    }

    let matching: Vec<&Target> = match service {
        Some(wanted) => {
            let by_service: Vec<&Target> = targets.iter().filter(|t| t.service == wanted).collect();
            if by_service.is_empty() {
                // What `--service` took before it took service names: a piece
                // of the domain ("api" for api.shop.test).
                targets
                    .iter()
                    .filter(|t| t.domain.contains(wanted))
                    .collect()
            } else {
                by_service
            }
        }
        None => targets.iter().collect(),
    };

    // Several: the project's main domain, or failing that the shortest one
    // (most likely the main entry point).
    matching
        .iter()
        .find(|t| t.domain == domain)
        .or_else(|| matching.iter().min_by_key(|t| t.domain.len()))
        .copied()
        .ok_or_else(|| {
            let mut known: Vec<String> = targets
                .iter()
                .map(|t| format!("{} ({})", t.service, t.domain))
                .collect();
            known.sort();
            known.dedup();
            anyhow::anyhow!(
                "No service '{}' with a dip.host label in this project. There is: {}",
                service.unwrap_or_default(),
                known.join(", ")
            )
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn target(service: &str, domain: &str, upstream: &str) -> Target {
        Target {
            service: service.to_string(),
            domain: domain.to_string(),
            upstream: upstream.to_string(),
        }
    }

    fn shop() -> Vec<Target> {
        vec![
            target("nginx", "shop.test", "172.18.0.2:80"),
            target("api", "api.shop.test", "172.18.0.3:3000"),
            target("mailpit", "mail.shop.test", "172.18.0.4:8025"),
        ]
    }

    #[test]
    fn without_a_service_the_main_domain_is_shared() {
        let targets = shop();
        assert_eq!(
            pick_target(&targets, None, "shop.test").unwrap().service,
            "nginx"
        );
        // No target on the main domain itself: the shortest domain.
        assert_eq!(
            pick_target(&targets[1..], None, "shop.test")
                .unwrap()
                .service,
            "api"
        );
    }

    #[test]
    fn a_service_is_matched_by_its_compose_name() {
        let targets = shop();
        // "nginx" appears in no domain; it used to find nothing.
        assert_eq!(
            pick_target(&targets, Some("nginx"), "shop.test")
                .unwrap()
                .upstream,
            "172.18.0.2:80"
        );
        assert_eq!(
            pick_target(&targets, Some("mailpit"), "shop.test")
                .unwrap()
                .domain,
            "mail.shop.test"
        );
    }

    #[test]
    fn a_domain_fragment_still_works_but_only_within_the_project() {
        let targets = shop();
        assert_eq!(
            pick_target(&targets, Some("mail"), "shop.test")
                .unwrap()
                .service,
            "mailpit"
        );

        let error = pick_target(&targets, Some("billing"), "shop.test")
            .unwrap_err()
            .to_string();
        assert!(error.contains("No service 'billing'"), "{error}");
        assert!(error.contains("nginx (shop.test)"), "{error}");
    }

    /// The relay passes both directions, and a client that has finished
    /// sending (shutting its write half) still gets the whole answer.
    #[tokio::test]
    async fn the_relay_carries_both_directions_past_a_half_close() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let upstream = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let upstream_addr = upstream.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut conn, _) = upstream.accept().await.unwrap();
            // Read the whole request first: it ends with the client's EOF.
            let mut request = Vec::new();
            conn.read_to_end(&mut request).await.unwrap();
            let answer = format!(
                "got {} bytes: {}",
                request.len(),
                String::from_utf8_lossy(&request)
            );
            conn.write_all(answer.as_bytes()).await.unwrap();
        });

        let (relay_addr, relay) = start_relay(upstream_addr.to_string()).await.unwrap();

        let mut client = TcpStream::connect(relay_addr).await.unwrap();
        client.write_all(b"hello").await.unwrap();
        client.shutdown().await.unwrap();
        let mut answer = String::new();
        client.read_to_string(&mut answer).await.unwrap();
        assert_eq!(answer, "got 5 bytes: hello");

        relay.abort();
    }

    #[tokio::test]
    async fn an_unreachable_target_is_reported_before_the_tunnel_opens() {
        // A port nothing listens on: bind one, note it, close it.
        let free = TcpListener::bind("127.0.0.1:0")
            .await
            .unwrap()
            .local_addr()
            .unwrap();
        let error = dial(Dialer::Direct, &free.to_string())
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains(&format!("Cannot reach {free}")), "{error}");
    }

    #[test]
    fn nothing_running_says_so() {
        let error = pick_target(&[], None, "shop.test").unwrap_err().to_string();
        assert!(error.contains("dip start"), "{error}");
    }
}
