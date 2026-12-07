//! Upstream dialing strategy: direct TCP, or SOCKS5 through whalet's agent.
//!
//! On Linux the host reaches container bridge networks directly, so the proxy
//! just connects. On macOS container IPs live inside whalet's Linux VM and
//! are unreachable from the host; whalet forwards a SOCKS5 agent out of the
//! VM's root netns, which gives rootless access to any container IP.
//!
//! The agent port is dynamic: whalet takes 1080 if free, otherwise any open
//! port, and publishes the real address in `whalet status`. We never dial a
//! conventional port blind — if some other SOCKS proxy (ssh -D, shadowsocks,
//! a container publishing 1080) squats there, it would silently receive
//! container-bound traffic. whalet's own status output is the only source
//! of truth, and the address it names is still handshake-probed before use.
//!
//! Detection is live, re-checked every RECHECK, so the proxy follows the app
//! being started or quit mid-session. Pooled keep-alive connections opened
//! before a flip keep their old path until they idle out; only new connects
//! see the new mode.
//!
//! `DIP_SOCKS` overrides detection:
//!   DIP_SOCKS=off          never use SOCKS (also `0`, `false`, `no`)
//!   DIP_SOCKS=host:port    probe this address instead of asking whalet

use std::future::Future;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::RwLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context, Poll};
use std::time::Duration;

use hyper::Uri;
use hyper_util::rt::TokioIo;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

use super::BoxError;

/// SOCKS5 greeting offering one method: VER=5, NMETHODS=1, METHODS=[NO AUTH].
const GREETING: [u8; 3] = [0x05, 0x01, 0x00];

/// The only acceptable answer to it: VER=5, METHOD=NO AUTH.
const GREETING_ACCEPTED: [u8; 2] = [0x05, 0x00];

/// How often to re-check whether the agent is alive. When the last known
/// address still answers, a check is one local TCP handshake plus 5 bytes;
/// `whalet status` is only consulted when that fails.
const RECHECK: Duration = Duration::from_secs(10);

/// Budget for one liveness probe (TCP connect + SOCKS5 greeting).
const PROBE_TIMEOUT: Duration = Duration::from_millis(500);

/// Budget for asking `whalet status` where the agent listens.
const DISCOVER_TIMEOUT: Duration = Duration::from_secs(2);

/// Agent address the last check saw alive; `None` means dial direct.
/// Written only by the refresh task, read per-connect.
static AGENT: RwLock<Option<SocketAddr>> = RwLock::new(None);

/// Whether the agent coming and going is logged. The proxy daemon logs it;
/// `dip share`, which shares the dialer, says what it needs in its own words.
static LOG_CHANGES: AtomicBool = AtomicBool::new(true);

/// Where refresh() gets its candidate address from — decided once at startup.
#[derive(Clone, Copy)]
enum Source {
    /// DIP_SOCKS=host:port — trust the user, skip whalet discovery.
    Forced(SocketAddr),
    /// Ask `whalet status` for the published agent address.
    Whalet,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dialer {
    Direct,
    Socks5(SocketAddr),
}

impl Dialer {
    /// Open a TCP connection to `target` ("host:port"). No timeout here —
    /// callers own the deadline (upstream.rs and DipConnector both wrap this).
    pub async fn connect(self, target: &str) -> Result<TcpStream, BoxError> {
        match self {
            Dialer::Socks5(agent) if !is_this_host(target) => socks5_connect(agent, target)
                .await
                .map_err(|failure| failure.describe(agent).into()),
            _ => Ok(TcpStream::connect(target).await?),
        }
    }
}

/// Whether `target` ("host:port") names this machine's own loopback.
///
/// Such an upstream is a route added by hand to something listening on the
/// host (`dip proxy add api.test 127.0.0.1:3000`). The agent lives on the
/// other side, among the containers, where 127.0.0.1 is the agent itself —
/// sent through it, the request could only ever be refused.
fn is_this_host(target: &str) -> bool {
    let host = target.rsplit_once(':').map_or(target, |(host, _port)| host);
    let host = host.trim_start_matches('[').trim_end_matches(']');
    host.eq_ignore_ascii_case("localhost")
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

/// Why a connect through the agent failed, split by where the fault lies.
/// `proxy_error_hint` in handler.rs gives each a different remedy and tells
/// them apart by the "SOCKS agent" wording, so only the first may carry it.
#[derive(Debug)]
enum SocksFailure {
    /// The agent is unreachable, is not a SOCKS5 server, or turned the
    /// request down — look at whalet, not at the container.
    Agent(String),
    /// The agent works; the target does not answer (a stopped service, a
    /// stale container IP), or was never a valid address — look at the route.
    Target(String),
}

impl SocksFailure {
    fn agent(cause: impl std::fmt::Display) -> Self {
        Self::Agent(cause.to_string())
    }

    fn describe(&self, agent: SocketAddr) -> String {
        match self {
            Self::Agent(why) => format!("via SOCKS agent {agent}: {why}"),
            Self::Target(why) => why.clone(),
        }
    }
}

/// Open a tunnel to `target` ("host:port") through the agent: the CONNECT
/// half of RFC 1928 with no authentication — the same method the liveness
/// probe checks the agent for, and the only part of SOCKS5 dip uses.
///
/// Every read is exact-length and unbuffered, so the returned stream sits
/// precisely at the first byte of the tunnel — nothing the upstream sends
/// early can be swallowed by the handshake.
async fn socks5_connect(agent: SocketAddr, target: &str) -> Result<TcpStream, SocksFailure> {
    let mut stream = TcpStream::connect(agent)
        .await
        .map_err(|e| SocksFailure::Agent(format!("Proxy server unreachable: {e}")))?;

    stream
        .write_all(&GREETING)
        .await
        .map_err(SocksFailure::agent)?;
    let mut method = [0u8; 2];
    stream
        .read_exact(&mut method)
        .await
        .map_err(SocksFailure::agent)?;
    // Version first: whatever else took the port (an HTTP server answers
    // "HT") should not be reported as a disagreement about authentication.
    if method[0] != GREETING_ACCEPTED[0] {
        return Err(SocksFailure::agent("Invalid response version"));
    }
    if method != GREETING_ACCEPTED {
        return Err(SocksFailure::agent("No acceptable auth methods"));
    }

    // VER=5, CMD=CONNECT, RSV=0, then ATYP + DST.ADDR + DST.PORT.
    let mut request = vec![0x05, 0x01, 0x00];
    encode_target(target, &mut request).map_err(SocksFailure::Target)?;
    stream
        .write_all(&request)
        .await
        .map_err(SocksFailure::agent)?;

    // VER, REP, RSV, ATYP — then BND.ADDR + BND.PORT, sized by ATYP.
    let mut head = [0u8; 4];
    stream
        .read_exact(&mut head)
        .await
        .map_err(SocksFailure::agent)?;
    if head[0] != 0x05 {
        return Err(SocksFailure::agent("Invalid response version"));
    }
    if head[1] != 0x00 {
        return Err(reply_failure(head[1], agent));
    }
    if head[2] != 0x00 {
        return Err(SocksFailure::agent("Invalid reserved byte"));
    }
    let addr_len = match head[3] {
        0x01 => 4,
        0x04 => 16,
        0x03 => usize::from(stream.read_u8().await.map_err(SocksFailure::agent)?),
        _ => return Err(SocksFailure::agent("Unknown address type")),
    };
    // Where the agent bound its outgoing socket is of no use here, but the
    // bytes sit in front of the tunnel and have to be consumed.
    let mut bound = [0u8; u8::MAX as usize + 2];
    stream
        .read_exact(&mut bound[..addr_len + 2])
        .await
        .map_err(SocksFailure::agent)?;

    Ok(stream)
}

/// Append ATYP + DST.ADDR + DST.PORT for `target`. An IP literal travels as
/// an address; anything else goes as a hostname, left for the agent to
/// resolve on its side of the tunnel.
fn encode_target(target: &str, request: &mut Vec<u8>) -> Result<(), String> {
    if let Ok(addr) = target.parse::<SocketAddr>() {
        match addr {
            SocketAddr::V4(v4) => {
                request.push(0x01);
                request.extend_from_slice(&v4.ip().octets());
            }
            SocketAddr::V6(v6) => {
                request.push(0x04);
                request.extend_from_slice(&v6.ip().octets());
            }
        }
        request.extend_from_slice(&addr.port().to_be_bytes());
        return Ok(());
    }

    let invalid = || format!("Target address is invalid: {target:?} (expected host:port)");
    let (host, port) = target.rsplit_once(':').ok_or_else(invalid)?;
    let port: u16 = port.parse().map_err(|_| invalid())?;
    // The length prefix is a single byte, and an empty name is meaningless.
    let len = u8::try_from(host.len())
        .ok()
        .filter(|&n| n > 0)
        .ok_or_else(invalid)?;

    request.push(0x03);
    request.push(len);
    request.extend_from_slice(host.as_bytes());
    request.extend_from_slice(&port.to_be_bytes());
    Ok(())
}

/// Turn an RFC 1928 §6 reply code into a failure. Codes 3–6 are the agent
/// passing on what happened when *it* dialed the target — the same refusals
/// and unreachables a direct connect would have met — so they are the
/// target's, and keep the wording `proxy_error_hint` recognises. The rest
/// are the agent declining the request itself.
fn reply_failure(code: u8, agent: SocketAddr) -> SocksFailure {
    let relayed =
        |reason: &str| SocksFailure::Target(format!("{reason} (through SOCKS5 at {agent})"));
    match code {
        0x03 => relayed("Network unreachable"),
        0x04 => relayed("Host unreachable"),
        0x05 => relayed("Connection refused"),
        0x06 => relayed("TTL expired"),
        0x01 => SocksFailure::agent("General SOCKS server failure"),
        0x02 => SocksFailure::agent("Connection not allowed by ruleset"),
        0x07 => SocksFailure::agent("Command not supported"),
        0x08 => SocksFailure::agent("Address type not supported"),
        _ => SocksFailure::Agent(format!("Unknown error (reply code {code:#04x})")),
    }
}

/// The dialer to use for the next connect, per the latest check.
pub fn current() -> Dialer {
    match *AGENT.read().unwrap() {
        Some(addr) => Dialer::Socks5(addr),
        None => Dialer::Direct,
    }
}

/// `init`, without the log lines about the agent coming and going.
pub async fn init_quietly() {
    LOG_CHANGES.store(false, Ordering::Relaxed);
    init().await;
}

/// Decide the detection source, run the first check (so the startup log line
/// is accurate), and spawn the background recheck task.
pub async fn init() {
    let source = match std::env::var("DIP_SOCKS") {
        Ok(v)
            if matches!(
                v.to_ascii_lowercase().as_str(),
                "off" | "0" | "false" | "no"
            ) =>
        {
            return;
        }
        Ok(v) => match resolve_forced(&v).await {
            Some(addr) => Source::Forced(addr),
            None => {
                eprintln!("dip-proxy: ignoring DIP_SOCKS={v}: expected host:port or `off`");
                return;
            }
        },
        // Only macOS needs the agent — on Linux direct connects reach
        // container networks and whalet doesn't exist.
        Err(_) if cfg!(target_os = "macos") => Source::Whalet,
        Err(_) => return,
    };

    refresh(source).await;
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(RECHECK).await;
            refresh(source).await;
        }
    });
}

/// Turn a `DIP_SOCKS=host:port` value into the address to probe. A name can
/// map to several addresses — `localhost` is usually both `::1` and
/// `127.0.0.1` — while the agent listens on one, so take the one that
/// answers. If none does yet, keep the first: the recheck loop will find the
/// agent there once it starts.
async fn resolve_forced(value: &str) -> Option<SocketAddr> {
    let addrs: Vec<SocketAddr> = tokio::net::lookup_host(value).await.ok()?.collect();
    for addr in &addrs {
        if probe(*addr).await {
            return Some(*addr);
        }
    }
    addrs.first().copied()
}

/// One detection pass: find the agent, verify it answers SOCKS5, and update
/// the global state, logging transitions in either direction.
async fn refresh(source: Source) {
    let known = *AGENT.read().unwrap();

    let live = match source {
        Source::Forced(addr) => probe(addr).await.then_some(addr),
        Source::Whalet => match known {
            // Last known address still answers → no subprocess needed.
            Some(addr) if probe(addr).await => Some(addr),
            // Unknown, or the agent moved (whalet restart can land on a new
            // port when 1080 was taken) → ask whalet where it listens now.
            _ => match discover().await {
                Some(addr) if probe(addr).await => Some(addr),
                _ => None,
            },
        },
    };

    if live != known {
        match live {
            _ if !LOG_CHANGES.load(Ordering::Relaxed) => {}
            Some(addr) => eprintln!(
                "dip-proxy: whalet SOCKS agent live at {addr} — container connects go through it"
            ),
            None => eprintln!("dip-proxy: whalet SOCKS agent gone — using direct connects"),
        }
        *AGENT.write().unwrap() = live;
    }
}

/// Ask `whalet status` for the published agent address.
async fn discover() -> Option<SocketAddr> {
    let output = tokio::time::timeout(
        DISCOVER_TIMEOUT,
        tokio::process::Command::new("whalet")
            .arg("status")
            .output(),
    )
    .await
    .ok()?
    .ok()?;
    if !output.status.success() {
        return None;
    }
    parse_agent_addr(&String::from_utf8_lossy(&output.stdout))
}

/// Extract the address from the status line, e.g.
/// `socks5 proxy: 127.0.0.1:1080 (reaches container addresses)` —
/// only the first token after the key is the address.
fn parse_agent_addr(status: &str) -> Option<SocketAddr> {
    const KEY: &str = "socks5 proxy:";
    status.lines().find_map(|line| {
        let pos = line.to_ascii_lowercase().find(KEY)?;
        line[pos + KEY.len()..]
            .split_whitespace()
            .next()?
            .parse()
            .ok()
    })
}

/// True if `addr` answers a SOCKS5 no-auth greeting. Guards against stale
/// status info and non-SOCKS listeners: whalet may have died since it
/// published the address, and whatever answers must at least speak SOCKS5.
async fn probe(addr: SocketAddr) -> bool {
    let handshake = async {
        let mut stream = TcpStream::connect(addr).await.ok()?;
        stream.write_all(&GREETING).await.ok()?;
        let mut reply = [0u8; 2];
        stream.read_exact(&mut reply).await.ok()?;
        (reply == GREETING_ACCEPTED).then_some(())
    };
    tokio::time::timeout(PROBE_TIMEOUT, handshake)
        .await
        .ok()
        .flatten()
        .is_some()
}

/// Connector for the pooled hyper client: same dial path as the streaming
/// code, so SOCKS mode covers pooled requests too (HttpConnector would
/// silently keep dialing direct).
#[derive(Clone)]
pub struct DipConnector {
    connect_timeout: Duration,
}

impl DipConnector {
    pub fn new(connect_timeout: Duration) -> Self {
        Self { connect_timeout }
    }
}

impl tower_service::Service<Uri> for DipConnector {
    type Response = TokioIo<TcpStream>;
    type Error = BoxError;
    type Future = Pin<Box<dyn Future<Output = Result<Self::Response, Self::Error>> + Send>>;

    fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, uri: Uri) -> Self::Future {
        let timeout = self.connect_timeout;
        Box::pin(async move {
            let host = uri.host().ok_or("upstream URI missing host")?;
            let target = format!("{host}:{}", uri.port_u16().unwrap_or(80));
            match tokio::time::timeout(timeout, current().connect(&target)).await {
                Ok(Ok(stream)) => Ok(TokioIo::new(stream)),
                Ok(Err(e)) => Err(e),
                Err(_) => Err(format!(
                    "connect to {target} timed out after {}s (container gone?)",
                    timeout.as_secs()
                )
                .into()),
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    #[test]
    fn parses_agent_addr_from_status_output() {
        // Real `whalet status` output — note the trailing annotation.
        let status = "whalet: running (pid 44846), docker 29.7.1 ready\n\
                      docker socket: /Users/x/.local/state/whalet/run/docker.sock\n\
                      socks5 proxy: 127.0.0.1:1080 (reaches container addresses)\n";
        assert_eq!(
            parse_agent_addr(status),
            Some("127.0.0.1:1080".parse().unwrap())
        );
        // Fallback port, no annotation.
        assert_eq!(
            parse_agent_addr("socks5 proxy: 127.0.0.1:52341"),
            Some("127.0.0.1:52341".parse().unwrap())
        );
    }

    #[test]
    fn status_without_socks_line_yields_none() {
        // Older whalet builds don't publish the agent line at all.
        let status = "whalet: running (pid 41817), docker 29.7.1 ready\n\
                      docker socket: /Users/x/.local/state/whalet/run/docker.sock\n";
        assert_eq!(parse_agent_addr(status), None);
    }

    #[test]
    fn malformed_socks_line_yields_none() {
        assert_eq!(parse_agent_addr("socks5 proxy: starting...\n"), None);
        assert_eq!(parse_agent_addr("socks5 proxy:\n"), None);
    }

    /// Minimal RFC 1928 server: no-auth handshake, CONNECT, then a blind
    /// relay to the requested target. Enough to exercise the client
    /// end-to-end.
    async fn spawn_fake_socks() -> SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let (mut client, _) = match listener.accept().await {
                    Ok(v) => v,
                    Err(_) => break,
                };
                tokio::spawn(async move {
                    let mut greeting = [0u8; 3];
                    client.read_exact(&mut greeting).await.ok()?;
                    client.write_all(&[0x05, 0x00]).await.ok()?;

                    let mut head = [0u8; 4];
                    client.read_exact(&mut head).await.ok()?;
                    let target = match head[3] {
                        // ATYP=1: IPv4
                        0x01 => {
                            let mut rest = [0u8; 6];
                            client.read_exact(&mut rest).await.ok()?;
                            let ip = std::net::Ipv4Addr::new(rest[0], rest[1], rest[2], rest[3]);
                            let port = u16::from_be_bytes([rest[4], rest[5]]);
                            format!("{ip}:{port}")
                        }
                        // ATYP=3: domain
                        0x03 => {
                            let mut len = [0u8; 1];
                            client.read_exact(&mut len).await.ok()?;
                            let mut buf = vec![0u8; len[0] as usize + 2];
                            client.read_exact(&mut buf).await.ok()?;
                            let port = u16::from_be_bytes([
                                buf[len[0] as usize],
                                buf[len[0] as usize + 1],
                            ]);
                            let host = String::from_utf8_lossy(&buf[..len[0] as usize]).to_string();
                            format!("{host}:{port}")
                        }
                        _ => return None,
                    };

                    let mut upstream = TcpStream::connect(&target).await.ok()?;
                    client
                        .write_all(&[0x05, 0x00, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
                        .await
                        .ok()?;
                    let _ = tokio::io::copy_bidirectional(&mut client, &mut upstream).await;
                    Some(())
                });
            }
        });
        addr
    }

    #[tokio::test]
    async fn probe_accepts_socks5_server() {
        let agent = spawn_fake_socks().await;
        assert!(probe(agent).await);
    }

    #[tokio::test]
    async fn probe_rejects_non_socks_listener() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let (mut stream, _) = match listener.accept().await {
                    Ok(v) => v,
                    Err(_) => break,
                };
                // An HTTP server squatting on the port: answers, but not SOCKS.
                let _ = stream.write_all(b"HTTP/1.1 400 Bad Request\r\n\r\n").await;
            }
        });
        assert!(!probe(addr).await);
    }

    #[tokio::test]
    async fn probe_rejects_dead_port() {
        // Bind then drop: the port existed a moment ago but nobody listens now.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        drop(listener);
        assert!(!probe(addr).await);
    }

    #[tokio::test]
    async fn socks5_dialer_relays_to_target() {
        let echo = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let echo_addr = echo.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut stream, _) = echo.accept().await.unwrap();
            let mut buf = [0u8; 5];
            stream.read_exact(&mut buf).await.unwrap();
            stream.write_all(&buf).await.unwrap();
        });

        let agent = spawn_fake_socks().await;
        let mut stream = Dialer::Socks5(agent)
            .connect(&echo_addr.to_string())
            .await
            .unwrap();

        stream.write_all(b"hello").await.unwrap();
        let mut reply = [0u8; 5];
        stream.read_exact(&mut reply).await.unwrap();
        assert_eq!(&reply, b"hello");
    }

    /// One-shot agent: completes the greeting, reads one CONNECT request of
    /// any address type and hands its bytes back through the channel,
    /// answers with `reply` verbatim, then holds the socket open until the
    /// client hangs up.
    async fn spawn_scripted_socks(
        reply: &'static [u8],
    ) -> (SocketAddr, tokio::sync::oneshot::Receiver<Vec<u8>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (seen, request) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            let (mut client, _) = listener.accept().await.unwrap();
            let mut greeting = [0u8; 3];
            client.read_exact(&mut greeting).await.unwrap();
            client.write_all(&[0x05, 0x00]).await.unwrap();

            let mut bytes = vec![0u8; 4]; // VER CMD RSV ATYP
            client.read_exact(&mut bytes).await.unwrap();
            let rest = match bytes[3] {
                0x01 => 4 + 2,
                0x04 => 16 + 2,
                _ => {
                    let len = client.read_u8().await.unwrap();
                    bytes.push(len);
                    usize::from(len) + 2
                }
            };
            let at = bytes.len();
            bytes.resize(at + rest, 0);
            client.read_exact(&mut bytes[at..]).await.unwrap();
            let _ = seen.send(bytes);

            client.write_all(reply).await.unwrap();
            let _ = client.read(&mut [0u8; 1]).await;
        });
        (addr, request)
    }

    /// REP=0 with an IPv4 bound address of 0.0.0.0:0.
    const GRANTED: &[u8] = &[0x05, 0x00, 0x00, 0x01, 0, 0, 0, 0, 0, 0];

    async fn connect_error(agent: SocketAddr) -> String {
        Dialer::Socks5(agent)
            .connect("10.0.0.1:80")
            .await
            .unwrap_err()
            .to_string()
    }

    #[tokio::test]
    async fn socks5_dialer_hands_hostnames_to_the_agent() {
        // Asserted on the wire, not by whether a relay happens to connect:
        // resolving the name here and sending an address instead would break
        // names only the agent's side can resolve, and still relay fine.
        let (agent, request) = spawn_scripted_socks(GRANTED).await;
        Dialer::Socks5(agent)
            .connect("app.test:8080")
            .await
            .unwrap();

        assert_eq!(
            request.await.unwrap(),
            [&[0x05, 0x01, 0x00, 0x03, 8][..], b"app.test", &[0x1f, 0x90]].concat()
        );
    }

    #[tokio::test]
    async fn socks5_target_refusal_is_not_blamed_on_the_agent() {
        // REP=5 is the agent relaying what the container said. The text must
        // not carry "SOCKS agent", or handler.rs sends the reader to whalet
        // for what is a stopped service.
        let (agent, _) = spawn_scripted_socks(&[0x05, 0x05, 0x00, 0x01, 0, 0, 0, 0, 0, 0]).await;
        assert_eq!(
            connect_error(agent).await,
            format!("Connection refused (through SOCKS5 at {agent})")
        );
    }

    #[tokio::test]
    async fn socks5_agent_failure_names_the_agent() {
        // REP=1 is the agent's own failure, so it keeps the wording
        // handler.rs keys its whalet hint off.
        let (agent, _) = spawn_scripted_socks(&[0x05, 0x01, 0x00, 0x01, 0, 0, 0, 0, 0, 0]).await;
        assert_eq!(
            connect_error(agent).await,
            format!("via SOCKS agent {agent}: General SOCKS server failure")
        );
    }

    #[tokio::test]
    async fn socks5_dead_agent_reads_differently_from_a_refusing_target() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let agent = listener.local_addr().unwrap();
        drop(listener);

        let err = connect_error(agent).await;
        assert!(
            err.starts_with(&format!(
                "via SOCKS agent {agent}: Proxy server unreachable"
            )),
            "{err}"
        );
    }

    #[tokio::test]
    async fn socks5_rejects_a_reply_with_a_nonzero_reserved_byte() {
        let (agent, _) = spawn_scripted_socks(&[0x05, 0x00, 0x7f, 0x01, 0, 0, 0, 0, 0, 0]).await;
        assert!(
            connect_error(agent)
                .await
                .ends_with("Invalid reserved byte")
        );
    }

    #[tokio::test]
    async fn socks5_handshake_stops_exactly_at_the_tunnel() {
        // A hostname-typed bound address (the variable-length case) with
        // upstream bytes glued onto the same segment: the handshake must
        // consume the former and none of the latter.
        let (agent, _) = spawn_scripted_socks(b"\x05\x00\x00\x03\x04test\x00\x50early").await;
        let mut stream = Dialer::Socks5(agent).connect("10.0.0.1:80").await.unwrap();

        let mut early = [0u8; 5];
        stream.read_exact(&mut early).await.unwrap();
        assert_eq!(&early, b"early");
    }

    /// A listener that answers the greeting with `answer` and nothing else.
    async fn spawn_greeter(answer: &'static [u8]) -> SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut client, _) = listener.accept().await.unwrap();
            let mut greeting = [0u8; 3];
            client.read_exact(&mut greeting).await.unwrap();
            client.write_all(answer).await.unwrap();
            let _ = client.read(&mut [0u8; 1]).await;
        });
        addr
    }

    #[tokio::test]
    async fn socks5_rejects_an_agent_that_wants_authentication() {
        // METHOD=0xFF: none of the offered methods is acceptable.
        let agent = spawn_greeter(&[0x05, 0xff]).await;
        assert!(
            connect_error(agent)
                .await
                .ends_with("No acceptable auth methods")
        );
    }

    #[tokio::test]
    async fn socks5_tells_a_non_socks_listener_from_an_auth_mismatch() {
        // What an HTTP server squatting on the port starts its answer with.
        let agent = spawn_greeter(b"HT").await;
        assert!(
            connect_error(agent)
                .await
                .ends_with("Invalid response version")
        );
    }

    #[tokio::test]
    async fn dip_socks_value_may_be_a_hostname() {
        let agent = spawn_fake_socks().await;
        // `localhost` resolves to ::1 as well; the agent listens on IPv4 only,
        // and the address that answers the probe is the one to keep.
        assert_eq!(
            resolve_forced(&format!("localhost:{}", agent.port())).await,
            Some(agent)
        );
        assert_eq!(resolve_forced(&agent.to_string()).await, Some(agent));
        assert_eq!(resolve_forced("not an address").await, None);
    }

    fn encoded(target: &str) -> Vec<u8> {
        let mut out = Vec::new();
        encode_target(target, &mut out).unwrap();
        out
    }

    #[test]
    fn upstreams_on_this_host_are_never_sent_through_the_agent() {
        for target in [
            "127.0.0.1:3000",
            "localhost:3000",
            "LocalHost:80",
            "[::1]:8080",
            "127.8.9.1:1",
        ] {
            assert!(is_this_host(target), "{target}");
        }
        for target in [
            "172.18.0.5:80",
            "shop-nginx-1:80",
            "192.168.1.10:3000",
            "localhost.test:80",
        ] {
            assert!(!is_this_host(target), "{target}");
        }
    }

    #[tokio::test]
    async fn a_loopback_upstream_is_dialled_directly_in_socks_mode() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let upstream = listener.local_addr().unwrap().to_string();
        // An agent address nothing listens on: going through it would fail.
        let dead_agent: SocketAddr = "127.0.0.1:1".parse().unwrap();

        Dialer::Socks5(dead_agent)
            .connect(&upstream)
            .await
            .expect("connected straight to the host listener");
    }

    #[test]
    fn encodes_targets_by_address_type() {
        assert_eq!(
            encoded("172.18.0.5:8080"),
            [0x01, 172, 18, 0, 5, 0x1f, 0x90]
        );

        let v6 = encoded("[::1]:443");
        assert_eq!(v6.len(), 1 + 16 + 2);
        assert_eq!((v6[0], v6[16], &v6[17..]), (0x04, 1, &[0x01, 0xbb][..]));

        assert_eq!(
            encoded("app.test:80"),
            [&[0x03, 8][..], b"app.test", &[0, 80]].concat()
        );
    }

    #[test]
    fn rejects_targets_that_cannot_be_encoded() {
        let too_long = format!("{}:80", "a".repeat(256));
        for target in ["no-port", ":80", "host:notaport", "host:70000", &too_long] {
            assert!(
                encode_target(target, &mut Vec::new()).is_err(),
                "{target:?} should be rejected"
            );
        }
        // 255 bytes is the longest name a one-byte length prefix can carry.
        assert_eq!(
            encoded(&format!("{}:80", "a".repeat(255))).len(),
            2 + 255 + 2
        );
    }

    #[tokio::test]
    async fn direct_dialer_still_connects() {
        let echo = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let echo_addr = echo.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut stream, _) = echo.accept().await.unwrap();
            let mut buf = [0u8; 2];
            stream.read_exact(&mut buf).await.unwrap();
            stream.write_all(&buf).await.unwrap();
        });

        let mut stream = Dialer::Direct
            .connect(&echo_addr.to_string())
            .await
            .unwrap();
        stream.write_all(b"ok").await.unwrap();
        let mut reply = [0u8; 2];
        stream.read_exact(&mut reply).await.unwrap();
        assert_eq!(&reply, b"ok");
    }
}
