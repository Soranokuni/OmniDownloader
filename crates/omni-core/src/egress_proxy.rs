//! The egress proxy (P11.15b2, shared since P18.9): a loopback HTTP proxy that
//! applies the "no LAN egress" rule to every connection before it opens it.
//! The file-locker capture's browser, the sniffer's browser, yt-dlp and the
//! repair gate's ffprobe all go through one, so a redirect (each hop is a new
//! request through the proxy), page JavaScript or an HLS segment cannot reach
//! a private address. The proxy resolves the name itself and connects to the
//! address it checked; the tool's own resolver is never used, so a name that
//! answers public to the rule and internal a moment later (DNS rebinding)
//! cannot take a tool inside.
//!
//! `CONNECT host:port` (https, wss, and ws through a proxy) is tunnelled; a
//! plain http request is sent on with `Connection: close`, so one connection
//! carries one request to one checked host. Anything else is refused. Bytes
//! are streamed both ways (`copy_bidirectional`), never held whole: a
//! multi-GB download passes through in small buffers.
//!
//! One instance per user (a capture, a sniff, a yt-dlp or ffprobe run): it
//! binds `127.0.0.1:0` and is stopped, with every connection it carries, when
//! dropped, so nothing outlives the run or the process. It holds no job state.
//!
//! [`ProxyOptions::capture`] keeps the capture's own limits (P11.15b3): a
//! random `Proxy-Authorization` every request must carry (407 without it),
//! which its browser answers through `Fetch.authRequired`, and only ports 80
//! and 443 plus the sent link's own. [`ProxyOptions::open`] (the sniffer and
//! the tools, P18.9) asks for no password and reaches any port: whoever else
//! on this machine uses it can still reach only public addresses, which they
//! can do without it, and the rule is about addresses, not ports.

use std::net::SocketAddr;
use std::sync::Mutex;
use std::time::Duration;

use chrono::{DateTime, Utc};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver, UnboundedSender};
use tokio::task::{JoinHandle, JoinSet};

use crate::net::CidrSet;
use crate::urlnorm::site_for_log;

/// The longest request head read from a client.
const MAX_HEAD: usize = 32 * 1024;

/// How long a client has to send a request head, and the proxy to reach the host.
const HEAD_WAIT: Duration = Duration::from_secs(30);
const CONNECT_WAIT: Duration = Duration::from_secs(10);

/// How long one name lookup of the rule may take in an [`ProxyOptions::open`] proxy.
pub const OPEN_LOOKUP: Duration = Duration::from_secs(4);

/// The wait before a name that did not resolve is looked up once more (P25.1).
const LOOKUP_AGAIN_AFTER: Duration = Duration::from_millis(500);

/// The environment variables a tool run behind a proxy must not inherit: with
/// them a tool (ffmpeg reads `no_proxy` even when given `-http_proxy`) would
/// connect to the hosts they name directly, around the rule.
pub const BYPASS_ENV: &[&str] = &["NO_PROXY", "no_proxy"];

/// The user name of the capture's credentials; the password is the random part.
pub const PROXY_USER: &str = "omni-capture";

/// A running proxy: stopped, with every connection it carries, when dropped.
pub struct EgressProxy {
    pub addr: SocketAddr,
    /// The capture's proxy password: random, never logged. `None` for an open proxy.
    pub password: Option<String>,
    /// The site of every refused connection, in order.
    pub refused: UnboundedReceiver<String>,
    task: JoinHandle<()>,
}

impl EgressProxy {
    /// `http://127.0.0.1:<port>`, as a tool's proxy option takes it.
    pub fn url(&self) -> String {
        format!("http://{}", self.addr)
    }
}

impl Drop for EgressProxy {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Which ports a connection may go to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Ports {
    Any,
    Only(Vec<u16>),
}

/// What one proxy holds every connection to.
#[derive(Clone, Debug)]
pub struct ProxyOptions {
    /// Internal networks the rule admits (`security.egress_allow_networks`).
    pub allow: CidrSet,
    pub ports: Ports,
    /// Every request must carry a new random password.
    pub password: bool,
    /// How long one name lookup may take; past it the connection is refused.
    pub lookup: Duration,
}

impl ProxyOptions {
    /// The capture's (P11.15b3): a password, ports 80 and 443 and `own_port`.
    pub fn capture(allow: CidrSet, lookup: Duration, own_port: Option<u16>) -> Self {
        let mut ports = vec![80, 443];
        ports.extend(own_port.filter(|p| !ports.contains(p)));
        Self { allow, ports: Ports::Only(ports), password: true, lookup }
    }

    /// The sniffer's and the tools' (P18.9): no password, any port.
    pub fn open(allow: CidrSet) -> Self {
        Self { allow, ports: Ports::Any, password: false, lookup: OPEN_LOOKUP }
    }
}

/// What every connection is held to.
#[derive(Clone)]
struct Rules {
    allow: CidrSet,
    ports: Ports,
    /// The `Proxy-Authorization` value a request must carry, if any.
    credentials: Option<String>,
    lookup: Duration,
}

/// The internal networks the daemon's open proxies admit
/// (`security.egress_allow_networks`), set once at start-up. Unset: none.
static ALLOW: std::sync::RwLock<Option<CidrSet>> = std::sync::RwLock::new(None);

/// Set the networks every [`start_open`] proxy of this process admits.
pub fn set_allow(allow: CidrSet) {
    *ALLOW.write().unwrap_or_else(|p| p.into_inner()) = Some(allow);
}

/// The networks set by [`set_allow`]; none (the strictest rule) when unset.
pub fn allow() -> CidrSet {
    ALLOW.read().unwrap_or_else(|p| p.into_inner()).clone().unwrap_or_default()
}

/// The proxy starts of this process, for the `egress` health line.
#[derive(Clone, Debug, Default)]
struct Starts {
    /// When and why a proxy last failed to start.
    failed: Option<(DateTime<Utc>, String)>,
    /// When a proxy last started.
    started: Option<DateTime<Utc>>,
}

static STARTS: Mutex<Starts> = Mutex::new(Starts { failed: None, started: None });

fn record_start(outcome: Result<(), String>) {
    let mut s = STARTS.lock().unwrap_or_else(|p| p.into_inner());
    match outcome {
        Ok(()) => s.started = Some(Utc::now()),
        Err(e) => s.failed = Some((Utc::now(), e)),
    }
}

/// How long a start failure keeps the line amber after a proxy started again.
const FAILURE_SHOWN: chrono::Duration = chrono::Duration::hours(24);

/// The `egress` health line: red while the last proxy start failed (every
/// sniff and tool run fails closed then, and is retried); amber for 24 h after
/// a failure that a later start cleared; green otherwise.
pub fn check(now: DateTime<Utc>) -> crate::health::Check {
    health_of(&STARTS.lock().unwrap_or_else(|p| p.into_inner()).clone(), now)
}

fn health_of(s: &Starts, now: DateTime<Utc>) -> crate::health::Check {
    use crate::health::Check;
    match &s.failed {
        Some((at, why)) if s.started.is_none_or(|ok| ok < *at) => Check::down(format!(
            "the egress proxy did not start at {} UTC ({why}); pages and downloads wait until it starts",
            at.format("%H:%M")
        )),
        Some((at, why)) if now - *at < FAILURE_SHOWN => {
            Check::degraded(format!("the egress proxy did not start at {} UTC ({why}); it starts again now", at.format("%H:%M")))
        }
        _ => Check::ok("every page, download and probe goes through the egress proxy"),
    }
}

/// Start a proxy on 127.0.0.1 under the rule (`options.allow`, `resolve`).
/// A failure is recorded for the health line and returned: the caller never
/// connects without it.
pub async fn start<R, Fut>(options: ProxyOptions, resolve: R) -> std::io::Result<EgressProxy>
where
    R: Fn(String, u16) -> Fut + Clone + Send + Sync + 'static,
    Fut: std::future::Future<Output = std::io::Result<Vec<SocketAddr>>> + Send + 'static,
{
    let bound = match TcpListener::bind("127.0.0.1:0").await {
        Ok(l) => l.local_addr().map(|a| (l, a)),
        Err(e) => Err(e),
    };
    let (listener, addr) = match bound {
        Ok(b) => b,
        Err(e) => {
            tracing::warn!("Egress proxy: could not start on 127.0.0.1: {e}");
            record_start(Err(e.to_string()));
            return Err(e);
        }
    };
    record_start(Ok(()));
    let password = options.password.then(crate::auth::generate_session_token);
    let credentials = password.as_ref().map(|p| format!("Basic {}", base64(format!("{PROXY_USER}:{p}").as_bytes())));
    let rules = Rules { allow: options.allow, ports: options.ports, credentials, lookup: options.lookup };
    let (tx, refused) = unbounded_channel();
    let task = tokio::spawn(async move {
        // Dropping the set (when the task is aborted) aborts every connection.
        let mut connections = JoinSet::new();
        loop {
            tokio::select! {
                accepted = listener.accept() => match accepted {
                    Ok((client, _)) => {
                        connections.spawn(serve(client, rules.clone(), resolve.clone(), tx.clone()));
                    }
                    Err(_) => tokio::time::sleep(Duration::from_millis(50)).await,
                },
                Some(_) = connections.join_next() => {}
            }
        }
    });
    Ok(EgressProxy { addr, password, refused, task })
}

/// [`start`] with the system resolver and [`ProxyOptions::open`]: the proxy a
/// sniff or a tool run goes through.
pub async fn start_open(allow: CidrSet) -> std::io::Result<EgressProxy> {
    start(ProxyOptions::open(allow), crate::net::system_lookup).await
}

/// Standard base64, padded (the `Basic` scheme's encoding).
fn base64(bytes: &[u8]) -> String {
    const ABC: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let n = (u32::from(chunk[0]) << 16) | (u32::from(*chunk.get(1).unwrap_or(&0)) << 8) | u32::from(*chunk.get(2).unwrap_or(&0));
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(char::from(ABC[((n >> (18 - 6 * i)) & 63) as usize]));
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// True when the request carries this capture's credentials.
fn authorised(head: &Head, credentials: &str) -> bool {
    head.headers.iter().any(|h| {
        h.split_once(':')
            .is_some_and(|(name, value)| name.trim().eq_ignore_ascii_case("proxy-authorization") && value.trim() == credentials)
    })
}

/// One request head: its first line's parts, the header lines, and the bytes after it.
struct Head {
    method: String,
    target: String,
    version: String,
    headers: Vec<String>,
    rest: Vec<u8>,
}

async fn read_head(client: &mut TcpStream) -> Option<Head> {
    let mut buf = Vec::with_capacity(4096);
    let end = loop {
        if let Some(at) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break at;
        }
        if buf.len() > MAX_HEAD {
            return None;
        }
        let mut chunk = [0u8; 4096];
        let n = tokio::time::timeout(HEAD_WAIT, client.read(&mut chunk)).await.ok()?.ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&chunk[..n]);
    };
    let text = std::str::from_utf8(&buf[..end]).ok()?;
    let mut lines = text.split("\r\n");
    let mut first = lines.next()?.split(' ');
    let (method, target, version) = (first.next()?.to_string(), first.next()?.to_string(), first.next()?.to_string());
    let headers = lines.map(str::to_string).collect();
    Some(Head { method, target, version, headers, rest: buf[end + 4..].to_vec() })
}

/// The address the rule judges for a request: `https://host:port/` for a
/// tunnel, the request's own address for plain http. `None`: not something a
/// proxy carries (an origin-form request, another scheme).
fn judged_url(head: &Head) -> Option<String> {
    if head.method.eq_ignore_ascii_case("CONNECT") {
        let authority = head.target.as_str();
        return (!authority.is_empty() && !authority.contains('/') && !authority.contains('@')).then(|| format!("https://{authority}/"));
    }
    head.target.to_ascii_lowercase().starts_with("http://").then(|| head.target.clone())
}

/// The plain http request as the host should see it: origin-form, one request per connection.
fn rewritten(head: &Head, url: &reqwest::Url) -> Vec<u8> {
    let path = match url.query() {
        Some(q) => format!("{}?{q}", url.path()),
        None => url.path().to_string(),
    };
    let mut out = format!("{} {path} {}\r\n", head.method, head.version);
    for h in &head.headers {
        let name = h.split(':').next().unwrap_or_default().trim().to_ascii_lowercase();
        if matches!(name.as_str(), "proxy-connection" | "connection" | "keep-alive" | "proxy-authorization") {
            continue;
        }
        out.push_str(h);
        out.push_str("\r\n");
    }
    out.push_str("Connection: close\r\n\r\n");
    let mut bytes = out.into_bytes();
    bytes.extend_from_slice(&head.rest);
    bytes
}

async fn refuse(client: &mut TcpStream, status: &str) {
    let _ = client.write_all(format!("HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").as_bytes()).await;
    let _ = client.shutdown().await;
}

async fn serve<R, Fut>(mut client: TcpStream, rules: Rules, resolve: R, refused: UnboundedSender<String>)
where
    R: Fn(String, u16) -> Fut + Clone + Send + Sync + 'static,
    Fut: std::future::Future<Output = std::io::Result<Vec<SocketAddr>>> + Send + 'static,
{
    let Some(head) = read_head(&mut client).await else { return };
    // A capture's proxy: only its own browser; nothing is judged, resolved or opened for anyone else.
    if rules.credentials.as_deref().is_some_and(|c| !authorised(&head, c)) {
        let _ = client
            .write_all(b"HTTP/1.1 407 Proxy Authentication Required\r\nProxy-Authenticate: Basic realm=\"omni-capture\"\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
            .await;
        let _ = client.shutdown().await;
        return;
    }
    let Some(url) = judged_url(&head) else {
        return refuse(&mut client, "400 Bad Request").await;
    };
    let Ok(parsed) = reqwest::Url::parse(&url) else {
        return refuse(&mut client, "400 Bad Request").await;
    };
    let port = parsed.port_or_known_default().unwrap_or(80);
    if let Ports::Only(ports) = &rules.ports {
        if !ports.contains(&port) {
            let _ = refused.send(site_for_log(&url));
            return refuse(&mut client, "403 Forbidden").await;
        }
    }
    // Fails closed: a name that does not resolve, or not in time, is refused. That
    // is a passing fault, not a verdict (P25.1): looked up once more, then a 502,
    // which the tools report as a network failure. An address the rule refuses is a 403.
    let mut verdict = crate::net::check_public_with(&url, &rules.allow, rules.lookup, &resolve).await;
    if verdict.as_ref().is_err_and(|e| e.is_unknown()) {
        tokio::time::sleep(LOOKUP_AGAIN_AFTER).await;
        verdict = crate::net::check_public_with(&url, &rules.allow, rules.lookup, &resolve).await;
    }
    let checked = match verdict {
        Ok(c) => c,
        Err(why) => {
            let _ = refused.send(site_for_log(&url));
            let status = if why.is_unknown() { "502 Bad Gateway" } else { "403 Forbidden" };
            return refuse(&mut client, status).await;
        }
    };
    // The addresses the rule checked, and no others: an IP literal is its own.
    let addrs: Vec<SocketAddr> = if checked.addrs.is_empty() {
        let host = parsed.host_str().unwrap_or_default().trim_start_matches('[').trim_end_matches(']');
        host.parse().ok().map(|ip| vec![SocketAddr::new(ip, port)]).unwrap_or_default()
    } else {
        checked.addrs.iter().map(|a| SocketAddr::new(a.ip(), port)).collect()
    };
    let mut upstream = None;
    for addr in addrs {
        if let Ok(Ok(s)) = tokio::time::timeout(CONNECT_WAIT, TcpStream::connect(addr)).await {
            upstream = Some(s);
            break;
        }
    }
    let Some(mut upstream) = upstream else {
        return refuse(&mut client, "502 Bad Gateway").await;
    };
    let sent = if head.method.eq_ignore_ascii_case("CONNECT") {
        match client.write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n").await {
            Ok(()) => upstream.write_all(&head.rest).await,
            Err(e) => Err(e),
        }
    } else {
        upstream.write_all(&rewritten(&head, &parsed)).await
    };
    if sent.is_ok() {
        let _ = tokio::io::copy_bidirectional(&mut client, &mut upstream).await;
    }
}

#[cfg(test)]
#[path = "egress_proxy_tests.rs"]
mod tests;
