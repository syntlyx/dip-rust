use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use bytes::Bytes;
use http_body_util::Full;
use hyper::server::conn::http1 as server_http1;
use hyper_util::client::legacy::Client;
use hyper_util::rt::{TokioExecutor, TokioIo};
use rustls::ServerConfig;
use tokio::net::TcpListener;
use tokio::sync::RwLock;
use tokio_rustls::TlsAcceptor;

use super::config::ProxyConfig;
use super::{PooledClient, Routes};

/// How long an accept loop waits after `accept` has failed.
///
/// The failure that matters is running out of file descriptors, and that one
/// does not clear by trying again: `accept` fails at once, every time. Without
/// a pause the loop took a whole core and wrote the same line to the log as
/// fast as the disk allowed.
const ACCEPT_RETRY_DELAY: Duration = Duration::from_millis(250);

pub async fn run(config: ProxyConfig) -> Result<()> {
    // Without an installed provider, rustls panics when both ring and
    // aws-lc-rs are present.
    let _ = crypto_provider().install_default();

    let tls_acceptor = make_tls_acceptor()?;

    let http_addr: SocketAddr = format!("0.0.0.0:{}", config.http_port).parse()?;
    let https_addr: SocketAddr = format!("0.0.0.0:{}", config.https_port).parse()?;

    let http_listener = TcpListener::bind(http_addr).await.map_err(|e| {
        anyhow::anyhow!(
            "Cannot bind HTTP port {} — try running with sudo: {e}",
            config.http_port
        )
    })?;
    let https_listener = TcpListener::bind(https_addr).await.map_err(|e| {
        anyhow::anyhow!(
            "Cannot bind HTTPS port {} — try running with sudo: {e}",
            config.https_port
        )
    })?;

    eprintln!(
        "dip-proxy: HTTP :{} → HTTPS :{}, {} route(s)",
        config.http_port,
        config.https_port,
        config.routes.len()
    );

    // Routes are in a RwLock so SIGHUP can hot-reload them without restart
    let routes: Routes = Arc::new(RwLock::new(config.routes));

    // ── SIGHUP handler — reload routes from config file ───────────────────
    {
        let routes = routes.clone();
        tokio::spawn(async move {
            use tokio::signal::unix::{SignalKind, signal};
            let mut sig = match signal(SignalKind::hangup()) {
                Ok(s) => s,
                Err(e) => {
                    eprintln!("dip-proxy: cannot register SIGHUP handler: {e}");
                    return;
                }
            };
            loop {
                sig.recv().await;
                match super::config::load() {
                    Ok(new_cfg) => {
                        let n = new_cfg.routes.len();
                        *routes.write().await = new_cfg.routes;
                        eprintln!("dip-proxy: routes reloaded ({n} route(s))");
                        // The file is only as fresh as the last `dip start` of
                        // each project. Loading it must not undo what the
                        // watcher learned since (a container that came back
                        // with another address), so the running containers
                        // are laid over it again.
                        super::watcher::resync(&routes).await;
                    }
                    Err(e) => eprintln!("dip-proxy: config reload failed: {e}"),
                }
            }
        });
    }

    let https_port = config.https_port;

    // Clone routes for the watcher before https_task consumes them via `move`
    let watcher_routes = routes.clone();

    // Decide direct vs SOCKS-via-agent dialing before the first request, and
    // keep re-probing in the background (see dialer.rs).
    super::dialer::init().await;

    // One shared HTTP/1.1 client for all proxy requests — reuses TCP connections
    // per upstream via keep-alive, avoiding a new TCP handshake on every request.
    // Connect timeout: upstreams are local containers, so if a connect takes
    // seconds the container is gone — fail fast instead of the ~75s OS default.
    // No response timeout on purpose: xdebug sessions hold requests for minutes.
    let connector = super::dialer::DipConnector::new(super::upstream::CONNECT_TIMEOUT);
    let http_client: PooledClient =
        Arc::new(Client::builder(TokioExecutor::new()).build::<_, Full<Bytes>>(connector));

    // ── HTTP: redirect to HTTPS ───────────────────────────────────────────
    let http_task = tokio::spawn(async move {
        loop {
            let (stream, _) = match http_listener.accept().await {
                Ok(v) => v,
                Err(e) => {
                    eprintln!("HTTP accept error: {e}");
                    tokio::time::sleep(ACCEPT_RETRY_DELAY).await;
                    continue;
                }
            };
            tokio::spawn(async move {
                let io = TokioIo::new(stream);
                let _ = server_http1::Builder::new()
                    .serve_connection(
                        io,
                        hyper::service::service_fn(move |req| {
                            super::handler::redirect_to_https(req, https_port)
                        }),
                    )
                    .await;
            });
        }
    });

    // ── HTTPS: TLS + reverse proxy (with WebSocket upgrade support) ───────
    let https_task = tokio::spawn(async move {
        loop {
            let (stream, client_addr) = match https_listener.accept().await {
                Ok(v) => v,
                Err(e) => {
                    eprintln!("HTTPS accept error: {e}");
                    tokio::time::sleep(ACCEPT_RETRY_DELAY).await;
                    continue;
                }
            };
            let tls_acceptor = tls_acceptor.clone();
            let routes = routes.clone();
            let http_client = http_client.clone();
            tokio::spawn(async move {
                let tls_stream = match tls_acceptor.accept(stream).await {
                    Ok(s) => s,
                    Err(e) => {
                        if !is_client_tls_rejection(&e.to_string()) {
                            eprintln!("TLS error: {e}");
                        }
                        return;
                    }
                };
                let io = TokioIo::new(tls_stream);
                // HTTP/1.1 only: a local dev proxy gains nothing from h2, and
                // dropping it removes the whole h2 stack from the binary.
                // with_upgrades() keeps WebSocket working.
                let _ = server_http1::Builder::new()
                    .serve_connection(
                        io,
                        hyper::service::service_fn(move |req| {
                            super::handler::handle_https(
                                req,
                                routes.clone(),
                                client_addr,
                                http_client.clone(),
                            )
                        }),
                    )
                    .with_upgrades()
                    .await;
            });
        }
    });

    // ── Docker event watcher — auto-syncs routes on container start/stop ─
    let watcher_task = tokio::spawn(async move {
        super::watcher::run(watcher_routes).await;
    });

    // ── Built-in DNS server ───────────────────────────────────────────────
    let dns_task = {
        let dns_port = config.dns_port;
        let tlds = config.tlds.clone();
        let upstream_dns = config
            .upstream_dns
            .first()
            .map(|s| format!("{s}:53"))
            .unwrap_or_else(|| "8.8.8.8:53".to_string());
        tokio::spawn(async move {
            if let Err(e) = crate::dns::server::run(dns_port, tlds, upstream_dns).await {
                eprintln!("dip-dns: {e}");
            }
        })
    };

    tokio::try_join!(
        async { http_task.await.map_err(|e| anyhow::anyhow!(e)) },
        async { https_task.await.map_err(|e| anyhow::anyhow!(e)) },
        async { dns_task.await.map_err(|e| anyhow::anyhow!(e)) },
        async { watcher_task.await.map_err(|e| anyhow::anyhow!(e)) },
    )?;

    Ok(())
}

// ─── TLS ─────────────────────────────────────────────────────────────────────

/// ring, as the TLS crypto provider.
///
/// rustls 0.23.48 deprecates this constructor because ring has no
/// post-quantum key exchange. That protects recorded traffic from a future
/// quantum attacker — not a threat for loopback connections to a dev proxy —
/// while the alternative, aws-lc-rs, is a C library the musl release builds
/// would have to cross-compile. Revisit if rustls drops the ring provider
/// outright.
#[allow(deprecated)]
fn crypto_provider() -> rustls::crypto::CryptoProvider {
    rustls::crypto::ring::default_provider()
}

fn make_tls_acceptor() -> Result<TlsAcceptor> {
    use rustls::pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject};

    let cert_path = super::certs::srv_cert_path();
    let key_path = super::certs::srv_key_path();

    let cert_chain: Vec<CertificateDer<'static>> = CertificateDer::pem_file_iter(&cert_path)
        .map_err(|e| {
            anyhow::anyhow!(
                "TLS cert not found ({}): {e}\nRun: dip proxy init",
                cert_path.display()
            )
        })?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| anyhow::anyhow!("Bad TLS cert: {e}"))?;

    let key: PrivateKeyDer<'static> = PrivateKeyDer::from_pem_file(&key_path).map_err(|e| {
        anyhow::anyhow!(
            "TLS key not found or invalid ({}): {e}\nRun: dip proxy init",
            key_path.display()
        )
    })?;

    let mut tls_config = ServerConfig::builder_with_provider(Arc::new(crypto_provider()))
        .with_safe_default_protocol_versions()
        .map_err(|e| anyhow::anyhow!("TLS config error: {e}"))?
        .with_no_client_auth()
        .with_single_cert(cert_chain, key)
        .map_err(|e| anyhow::anyhow!("TLS config error: {e}"))?;

    tls_config.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(TlsAcceptor::from(Arc::new(tls_config)))
}

/// Returns true for TLS alerts that originate from the client rejecting our cert.
/// These are normal when the client doesn't trust the dip CA and shouldn't pollute logs.
fn is_client_tls_rejection(msg: &str) -> bool {
    msg.contains("CertificateUnknown")
        || msg.contains("UnknownCa")
        || msg.contains("CertificateExpired")
        || msg.contains("BadCertificate")
        || msg.contains("received fatal alert")
}
