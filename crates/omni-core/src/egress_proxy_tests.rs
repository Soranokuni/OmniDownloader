//! The egress proxy's tests (P11.15b2, P18.9). Local hosts only, no network.

use super::*;

fn head(raw: &str) -> Head {
    let (h, rest) = raw.split_once("\r\n\r\n").unwrap();
    let mut lines = h.split("\r\n");
    let mut first = lines.next().unwrap().split(' ');
    Head {
        method: first.next().unwrap().into(),
        target: first.next().unwrap().into(),
        version: first.next().unwrap().into(),
        headers: lines.map(str::to_string).collect(),
        rest: rest.as_bytes().to_vec(),
    }
}

#[test]
fn a_tunnel_is_judged_by_its_host_and_port_and_plain_http_by_its_address() {
    assert_eq!(judged_url(&head("CONNECT files.example:443 HTTP/1.1\r\nHost: files.example:443\r\n\r\n")).as_deref(), Some("https://files.example:443/"));
    assert_eq!(judged_url(&head("CONNECT [::1]:80 HTTP/1.1\r\n\r\n")).as_deref(), Some("https://[::1]:80/"));
    assert_eq!(judged_url(&head("GET http://127.0.0.1:81/file?a=1 HTTP/1.1\r\n\r\n")).as_deref(), Some("http://127.0.0.1:81/file?a=1"));
    assert_eq!(judged_url(&head("GET /file HTTP/1.1\r\n\r\n")), None, "not a proxy request");
    assert_eq!(judged_url(&head("GET ftp://files.example/x HTTP/1.1\r\n\r\n")), None);
    assert_eq!(judged_url(&head("CONNECT user@files.example:443 HTTP/1.1\r\n\r\n")), None);
}

#[test]
fn a_plain_request_goes_on_in_origin_form_one_per_connection() {
    let h = head("GET http://127.0.0.1:81/file?a=1 HTTP/1.1\r\nHost: 127.0.0.1:81\r\nProxy-Connection: keep-alive\r\nConnection: keep-alive\r\nAccept: */*\r\n\r\nBODY");
    let url = reqwest::Url::parse(&h.target).unwrap();
    let out = String::from_utf8(rewritten(&h, &url)).unwrap();
    assert_eq!(out, "GET /file?a=1 HTTP/1.1\r\nHost: 127.0.0.1:81\r\nAccept: */*\r\nConnection: close\r\n\r\nBODY");
}

async fn ask(proxy: SocketAddr, request: &str) -> String {
    let mut s = TcpStream::connect(proxy).await.unwrap();
    s.write_all(request.as_bytes()).await.unwrap();
    let mut out = Vec::new();
    let _ = tokio::time::timeout(Duration::from_secs(5), s.read_to_end(&mut out)).await;
    String::from_utf8_lossy(&out).into_owned()
}

/// The header line that lets `proxy`'s own browser in.
fn auth(proxy: &EgressProxy) -> String {
    format!("Proxy-Authorization: Basic {}\r\n", base64(format!("{PROXY_USER}:{}", proxy.password.as_deref().unwrap()).as_bytes()))
}

type Hits = std::sync::Arc<std::sync::atomic::AtomicUsize>;

/// A host on 127.0.0.1 that answers every request with `ok`, and counts the connections it gets.
async fn host() -> (SocketAddr, Hits) {
    serve_with(|| b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok".to_vec()).await
}

/// A host on 127.0.0.1 that answers every request with `answer()`, and counts the connections it gets.
async fn serve_with(answer: impl Fn() -> Vec<u8> + Send + Sync + 'static) -> (SocketAddr, Hits) {
    let host = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = host.local_addr().unwrap();
    let hits = Hits::default();
    let counted = hits.clone();
    let answer = std::sync::Arc::new(answer);
    tokio::spawn(async move {
        while let Ok((mut c, _)) = host.accept().await {
            counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let answer = answer.clone();
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let _ = c.read(&mut buf).await;
                let _ = c.write_all(&answer()).await;
                let _ = c.shutdown().await;
            });
        }
    });
    (addr, hits)
}

/// `admitted.test` resolves to 127.0.0.1; every other name fails.
async fn resolve(name: String, port: u16) -> std::io::Result<Vec<SocketAddr>> {
    if name == "admitted.test" {
        Ok(vec![SocketAddr::from(([127, 0, 0, 1], port))])
    } else {
        Err(std::io::Error::new(std::io::ErrorKind::NotFound, "no lookups in tests"))
    }
}

fn loopback() -> CidrSet {
    CidrSet::parse(&["127.0.0.1/32".to_string()]).unwrap()
}

fn capture_proxy(own_port: Option<u16>) -> ProxyOptions {
    ProxyOptions::capture(loopback(), Duration::from_secs(2), own_port)
}

fn open_proxy() -> ProxyOptions {
    ProxyOptions { lookup: Duration::from_secs(2), ..ProxyOptions::open(loopback()) }
}

fn client_through(proxy: &EgressProxy) -> reqwest::Client {
    reqwest::Client::builder().proxy(reqwest::Proxy::all(proxy.url()).unwrap()).build().unwrap()
}

#[test]
fn basic_credentials_are_standard_base64() {
    assert_eq!(base64(b"Aladdin:open sesame"), "QWxhZGRpbjpvcGVuIHNlc2FtZQ==");
    assert_eq!(base64(b"a"), "YQ==");
    assert_eq!(base64(b"ab"), "YWI=");
    assert_eq!(base64(b"abc"), "YWJj");
}

#[tokio::test]
async fn the_proxy_refuses_what_the_rule_refuses_and_connects_to_what_it_checked() {
    let (host_addr, _) = host().await;
    let port = host_addr.port();
    let mut proxy = start(capture_proxy(Some(port)), resolve).await.unwrap();
    let a = auth(&proxy);

    let ok = ask(proxy.addr, &format!("GET http://admitted.test:{port}/x HTTP/1.1\r\nHost: admitted.test\r\n{a}\r\n")).await;
    assert!(ok.starts_with("HTTP/1.1 200") && ok.ends_with("ok"), "{ok}");
    let tunnel = ask(proxy.addr, &format!("CONNECT 127.0.0.1:{port} HTTP/1.1\r\n{a}\r\nGET / HTTP/1.1\r\n\r\n")).await;
    assert!(tunnel.starts_with("HTTP/1.1 200 Connection Established"), "{tunnel}");

    let internal = ask(proxy.addr, &format!("CONNECT 127.0.0.2:{port} HTTP/1.1\r\n{a}\r\n")).await;
    assert!(internal.starts_with("HTTP/1.1 403"), "{internal}");
    let unknown = ask(proxy.addr, &format!("GET http://nowhere.test/x HTTP/1.1\r\n{a}\r\n")).await;
    assert!(unknown.starts_with("HTTP/1.1 502"), "fails closed: {unknown}");
    let origin = ask(proxy.addr, &format!("GET /x HTTP/1.1\r\n{a}\r\n")).await;
    assert!(origin.starts_with("HTTP/1.1 400"), "{origin}");
    assert_eq!(proxy.refused.recv().await.as_deref(), Some("127.0.0.2"));
    assert_eq!(proxy.refused.recv().await.as_deref(), Some("nowhere.test"));
}

/// A resolver that counts its lookups and gives answer `n` of `answers` to the
/// n-th one (the last one from then on): `None` fails, else 127.0.0.x.
fn counted_resolver(answers: &'static [Option<u8>]) -> (Hits, impl Fn(String, u16) -> std::future::Ready<std::io::Result<Vec<SocketAddr>>> + Clone + Send + Sync + 'static) {
    let asked = Hits::default();
    let counted = asked.clone();
    (asked, move |_name: String, port: u16| {
        let n = counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        std::future::ready(match answers[n.min(answers.len() - 1)] {
            Some(last) => Ok(vec![SocketAddr::from(([127, 0, 0, last], port))]),
            None => Err(std::io::Error::new(std::io::ErrorKind::NotFound, "no lookups in tests")),
        })
    })
}

fn count(h: &Hits) -> usize {
    h.load(std::sync::atomic::Ordering::SeqCst)
}

/// P25.1: a name lookup that failed once is asked again, and the connection
/// goes on; one that fails twice is a passing fault (502), not a verdict, and
/// still opens nothing.
#[tokio::test]
async fn a_name_that_does_not_resolve_is_asked_twice_and_then_a_bad_gateway() {
    let (host_addr, hits) = host().await;
    let request = format!("GET http://slow.test:{}/x HTTP/1.1\r\nHost: slow.test\r\n\r\n", host_addr.port());

    let (asked, once) = counted_resolver(&[None, Some(1)]);
    let mut proxy = start(open_proxy(), once).await.unwrap();
    let ok = ask(proxy.addr, &request).await;
    assert!(ok.starts_with("HTTP/1.1 200") && ok.ends_with("ok"), "{ok}");
    assert_eq!((count(&asked), count(&hits)), (2, 1));
    assert!(proxy.refused.try_recv().is_err(), "nothing was refused");

    let (asked, never) = counted_resolver(&[None]);
    let mut proxy = start(open_proxy(), never).await.unwrap();
    let gone = ask(proxy.addr, &request).await;
    assert!(gone.starts_with("HTTP/1.1 502"), "{gone}");
    assert_eq!((count(&asked), count(&hits)), (2, 1), "asked twice, nothing opened");
    assert_eq!(proxy.refused.try_recv().ok().as_deref(), Some("slow.test"), "still told to the reader");
}

/// P25.1: a lookup that takes too long is the same passing fault.
#[tokio::test]
async fn a_lookup_that_takes_too_long_is_a_bad_gateway() {
    let hang = |_: String, _: u16| std::future::pending::<std::io::Result<Vec<SocketAddr>>>();
    let proxy = start(ProxyOptions { lookup: Duration::from_millis(50), ..open_proxy() }, hang).await.unwrap();
    let slow = ask(proxy.addr, "CONNECT slow.test:443 HTTP/1.1\r\n\r\n").await;
    assert!(slow.starts_with("HTTP/1.1 502"), "{slow}");
}

/// P25.1: an internal address is a verdict: 403 after one lookup. The second
/// lookup of a name that failed first is held to the same rule.
#[tokio::test]
async fn an_internal_address_is_refused_at_once_and_on_the_second_lookup() {
    let (inside, hits) = host().await;
    let request = format!("GET http://inside.test:{}/x HTTP/1.1\r\n\r\n", inside.port());
    let cases: [(&'static [Option<u8>], usize); 2] = [(&[Some(2)], 1), (&[None, Some(2)], 2)];
    for (answers, lookups) in cases {
        let (asked, resolver) = counted_resolver(answers);
        let mut proxy = start(open_proxy(), resolver).await.unwrap();
        let refused = ask(proxy.addr, &request).await;
        assert!(refused.starts_with("HTTP/1.1 403"), "{answers:?}: {refused}");
        assert_eq!(count(&asked), lookups, "{answers:?}");
        assert_eq!(proxy.refused.try_recv().ok().as_deref(), Some("inside.test"));
    }
    assert_eq!(count(&hits), 0, "nothing was opened");
}

/// P11.15b3: another local process cannot use a capture's proxy: without this
/// capture's credentials (or with another capture's) it gets 407, and nothing
/// is opened for it.
#[tokio::test]
async fn only_this_captures_browser_may_use_the_proxy() {
    let (host_addr, hits) = host().await;
    let port = host_addr.port();
    let proxy = start(capture_proxy(Some(port)), resolve).await.unwrap();
    let other = start(capture_proxy(Some(port)), resolve).await.unwrap();
    assert_ne!(proxy.password, other.password, "a new password per capture");
    assert!(proxy.password.as_deref().unwrap().len() >= 32);

    let bare = ask(proxy.addr, &format!("CONNECT 127.0.0.1:{port} HTTP/1.1\r\n\r\n")).await;
    assert!(bare.starts_with("HTTP/1.1 407") && bare.contains("Proxy-Authenticate: Basic"), "{bare}");
    let plain = ask(proxy.addr, &format!("GET http://127.0.0.1:{port}/x HTTP/1.1\r\n\r\n")).await;
    assert!(plain.starts_with("HTTP/1.1 407"), "{plain}");
    let wrong = ask(proxy.addr, &format!("CONNECT 127.0.0.1:{port} HTTP/1.1\r\n{}\r\n", auth(&other))).await;
    assert!(wrong.starts_with("HTTP/1.1 407"), "another capture's password: {wrong}");
    assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 0, "nothing was opened");

    let right = ask(proxy.addr, &format!("CONNECT 127.0.0.1:{port} HTTP/1.1\r\n{}\r\n", auth(&proxy))).await;
    assert!(right.starts_with("HTTP/1.1 200"), "{right}");
}

/// P11.15b3: a capture's proxy reaches only ports 80 and 443, and the sent link's own.
#[tokio::test]
async fn only_the_web_ports_and_the_links_own_are_reached() {
    let (host_addr, hits) = host().await;
    let port = host_addr.port();
    let mut proxy = start(capture_proxy(None), resolve).await.unwrap();
    let a = auth(&proxy);
    let tunnel = ask(proxy.addr, &format!("CONNECT 127.0.0.1:{port} HTTP/1.1\r\n{a}\r\n")).await;
    assert!(tunnel.starts_with("HTTP/1.1 403"), "{tunnel}");
    let plain = ask(proxy.addr, &format!("GET http://127.0.0.1:{port}/x HTTP/1.1\r\n{a}\r\n")).await;
    assert!(plain.starts_with("HTTP/1.1 403"), "{plain}");
    assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 0, "nothing was opened");
    assert_eq!(proxy.refused.recv().await.as_deref(), Some("127.0.0.1"));

    let own = start(capture_proxy(Some(port)), resolve).await.unwrap();
    let tunnel = ask(own.addr, &format!("CONNECT 127.0.0.1:{port} HTTP/1.1\r\n{}\r\n", auth(&own))).await;
    assert!(tunnel.starts_with("HTTP/1.1 200"), "the link's own port: {tunnel}");
}

/// P18.9: the sniffer's and the tools' proxy asks for no password and reaches
/// any port, but keeps the address rule.
#[tokio::test]
async fn an_open_proxy_needs_no_password_and_any_port_but_keeps_the_rule() {
    let (host_addr, _) = host().await;
    let port = host_addr.port();
    let proxy = start(open_proxy(), resolve).await.unwrap();
    assert!(proxy.password.is_none());
    let ok = ask(proxy.addr, &format!("GET http://127.0.0.1:{port}/x HTTP/1.1\r\nHost: x\r\n\r\n")).await;
    assert!(ok.starts_with("HTTP/1.1 200") && ok.ends_with("ok"), "{ok}");
    let internal = ask(proxy.addr, &format!("CONNECT 127.0.0.2:{port} HTTP/1.1\r\n\r\n")).await;
    assert!(internal.starts_with("HTTP/1.1 403"), "{internal}");
    let lan = ask(proxy.addr, "CONNECT 10.255.255.1:443 HTTP/1.1\r\n\r\n").await;
    assert!(lan.starts_with("HTTP/1.1 403"), "{lan}");
    assert_eq!(proxy.url(), format!("http://{}", proxy.addr));
}

/// P18.9: a first hop the rule admits redirects to a private address. The
/// client follows the 302 through the proxy, and the second hop is refused
/// before anything is opened there.
#[tokio::test]
async fn a_redirect_to_a_private_address_is_refused_on_the_second_hop() {
    let (inside, inside_hits) = host().await;
    // The first hop is the admitted 127.0.0.1; its 302 points at 127.0.0.2, outside the allow list.
    let target = format!("http://127.0.0.2:{}/secret", inside.port());
    let (first, first_hits) = serve_with(move || {
        format!("HTTP/1.1 302 Found\r\nLocation: {target}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").into_bytes()
    })
    .await;
    let mut proxy = start(open_proxy(), resolve).await.unwrap();

    let resp = client_through(&proxy).get(format!("http://127.0.0.1:{}/video", first.port())).send().await.unwrap();

    assert_eq!(first_hits.load(std::sync::atomic::Ordering::SeqCst), 1, "the first hop was not reached");
    assert_eq!(resp.status().as_u16(), 403, "the second hop was not refused");
    assert_eq!(proxy.refused.recv().await.as_deref(), Some("127.0.0.2"));
    assert_eq!(inside_hits.load(std::sync::atomic::Ordering::SeqCst), 0, "the private host was reached");
}

/// Six MiB of non-repeating bytes.
fn big_body() -> Vec<u8> {
    let mut x: u32 = 0x9E37_79B9;
    (0..6 * 1024 * 1024)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            x as u8
        })
        .collect()
}

/// P18.9: megabytes pass through byte for byte, as a plain request and in a
/// tunnel, two clients at once through one proxy (it keeps no per-client
/// state). The proxy copies in fixed small buffers (`copy_bidirectional`), so
/// its memory does not grow with the size; that is not measured here.
#[tokio::test]
async fn megabytes_stream_through_unchanged_for_two_clients_at_once() {
    let body = std::sync::Arc::new(big_body());
    let served = body.clone();
    let (big, _) = serve_with(move || {
        let mut reply = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", served.len()).into_bytes();
        reply.extend_from_slice(&served);
        reply
    })
    .await;
    let proxy = start(open_proxy(), resolve).await.unwrap();
    let client = client_through(&proxy);
    let url = format!("http://127.0.0.1:{}/big", big.port());
    let (a, b) = tokio::join!(client.get(&url).send(), client.get(&url).send());
    for resp in [a.unwrap(), b.unwrap()] {
        assert_eq!(resp.status().as_u16(), 200);
        assert!(resp.bytes().await.unwrap().as_ref() == body.as_slice(), "the bytes changed on the way");
    }
    // A tunnel carries them too.
    let mut s = TcpStream::connect(proxy.addr).await.unwrap();
    s.write_all(format!("CONNECT 127.0.0.1:{} HTTP/1.1\r\n\r\nGET /big HTTP/1.1\r\nHost: x\r\n\r\n", big.port()).as_bytes()).await.unwrap();
    let mut out = Vec::new();
    tokio::time::timeout(Duration::from_secs(30), s.read_to_end(&mut out)).await.unwrap().unwrap();
    assert!(out.len() > body.len(), "the tunnel cut the body: {} bytes", out.len());
    assert!(out[out.len() - body.len()..] == body[..], "the tunnel changed the bytes");
}

/// P18.9: a dropped proxy leaves no listener behind.
#[tokio::test]
async fn a_dropped_proxy_leaves_no_listener() {
    let proxy = start(open_proxy(), resolve).await.unwrap();
    let addr = proxy.addr;
    assert!(addr.ip().is_loopback());
    drop(proxy);
    let mut gone = false;
    for _ in 0..50 {
        if TcpStream::connect(addr).await.is_err() {
            gone = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(gone, "the proxy still listens on {addr} after it was dropped");
}

/// P18.9: the `egress` line is red while the last start failed, amber for a
/// day after a failure a later start cleared, green otherwise.
#[test]
fn the_health_line_is_red_while_the_proxy_cannot_start() {
    use crate::health::Health;
    let now = Utc::now();
    let ago = |mins: i64| now - chrono::Duration::minutes(mins);
    let failed = |at| Some((at, "address in use".to_string()));
    assert_eq!(health_of(&Starts::default(), now).state, Health::Ok);
    assert_eq!(health_of(&Starts { failed: None, started: Some(ago(1)) }, now).state, Health::Ok);
    let down = health_of(&Starts { failed: failed(ago(5)), started: None }, now);
    assert_eq!(down.state, Health::Down);
    assert!(down.detail.as_deref().unwrap().contains("address in use"));
    assert_eq!(health_of(&Starts { failed: failed(ago(5)), started: Some(ago(10)) }, now).state, Health::Down);
    assert_eq!(health_of(&Starts { failed: failed(ago(5)), started: Some(ago(1)) }, now).state, Health::Degraded);
    assert_eq!(health_of(&Starts { failed: failed(ago(25 * 60)), started: Some(ago(1)) }, now).state, Health::Ok);
}
