//! P18.9: the sniffer's browser reaches a page only through its egress proxy.
//! Its own test binary: it changes the process's allow list, which the other
//! sniffer tests set to admit loopback.
//!
//! Skipped with a visible warning when no browser is installed.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use axum::extract::State;
use axum::response::Html;
use axum::routing::get;
use axum::Router;

use omni_browser::adblock::UnifiedAdBlocker;
use omni_browser::browser::egress_proxy_args;
use omni_browser::sniffer::StreamSniffer;
use omni_core::net::CidrSet;

fn browser_installed() -> bool {
    [
        r"C:\Program Files\Google\Chrome\Application\chrome.exe",
        r"C:\Program Files (x86)\Google\Chrome\Application\chrome.exe",
        r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe",
        r"C:\Program Files\Microsoft\Edge\Application\msedge.exe",
    ]
    .iter()
    .any(|p| std::path::Path::new(p).exists())
}

#[test]
fn the_launch_flags_send_every_connection_loopback_included_to_the_proxy() {
    let args = egress_proxy_args("127.0.0.1:5000".parse().unwrap());
    assert_eq!(args, ["--proxy-server=http://127.0.0.1:5000", "--proxy-bypass-list=<-loopback>"]);
}

/// With loopback outside the allow list, the sniff of a page on 127.0.0.1
/// never reaches it; with loopback admitted, the same sniff does. Without the
/// proxy the browser would connect straight to the page both times.
#[tokio::test]
async fn the_sniffer_reaches_a_page_only_through_the_egress_proxy() {
    if !browser_installed() {
        eprintln!("WARNING: skipping the sniffer egress test -- no Chrome/Edge installed");
        return;
    }
    let adblock = tempfile::tempdir().unwrap();
    UnifiedAdBlocker::init(adblock.path().to_path_buf());

    async fn page(State(hits): State<Arc<AtomicUsize>>) -> Html<&'static str> {
        hits.fetch_add(1, Ordering::SeqCst);
        Html("<!doctype html><meta charset=utf-8><h1>Invented story</h1><video src=\"/clip.mp4\"></video>")
    }
    let hits = Arc::new(AtomicUsize::new(0));
    let app = Router::new().route("/story", get(page)).with_state(hits.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let url = format!("http://127.0.0.1:{port}/story");

    omni_core::egress_proxy::set_allow(CidrSet::default());
    let _ = StreamSniffer::extract_media_bundle(&url, 8).await;
    assert_eq!(hits.load(Ordering::SeqCst), 0, "the browser reached a loopback page the rule refuses");

    omni_core::egress_proxy::set_allow(CidrSet::parse(&["127.0.0.1/32".to_string()]).unwrap());
    let _ = StreamSniffer::extract_media_bundle(&url, 8).await;
    assert!(hits.load(Ordering::SeqCst) >= 1, "the admitted page was never reached");
}

/// P18.9 review: the guarded launch carries the capture's lock-down. The
/// browser itself reports its WebRTC policy and proxy flags, and the profile
/// it runs on holds the WebRTC preference (the one that stops ICE UDP).
#[tokio::test]
async fn the_guarded_browser_sends_no_webrtc_udp_around_the_proxy() {
    use chromiumoxide::cdp::browser_protocol::browser::GetBrowserCommandLineParams;
    if !browser_installed() {
        eprintln!("WARNING: skipping the guarded launch test -- no Chrome/Edge installed");
        return;
    }
    let args = omni_browser::browser::guarded_launch_args("127.0.0.1:5000".parse().unwrap());
    for flag in omni_browser::browser::QUIET_FLAGS {
        assert!(args.iter().any(|a| a == flag), "{flag} missing from {args:?}");
    }

    let mut session = omni_browser::browser::HeadlessBrowserManager::launch_guarded_by(
        tokio::time::Instant::now() + std::time::Duration::from_secs(60),
    )
    .await
    .expect("the guarded browser starts");
    let line = session.browser.execute(GetBrowserCommandLineParams::default()).await.map(|r| r.result.arguments);
    let prefs = std::fs::read_to_string(session.profile_dir().join("Default").join("Preferences")).unwrap_or_default();
    session.shutdown().await;
    let line = line.expect("the browser reports its command line");
    assert!(line.iter().any(|a| a == "--force-webrtc-ip-handling-policy=disable_non_proxied_udp"), "{line:?}");
    assert!(line.iter().any(|a| a.starts_with("--proxy-server=http://127.0.0.1:")), "{line:?}");
    let prefs: serde_json::Value = serde_json::from_str(&prefs).expect("the profile has its preferences");
    assert_eq!(prefs.pointer("/webrtc/ip_handling_policy").and_then(|v| v.as_str()), Some("disable_non_proxied_udp"), "{prefs}");
}

/// P24.3: the flags reach the browser as they were written. The browser reads
/// an argument such as `----proxy-server=…` without an error and ignores it, so
/// only its own report of its command line shows that the proxy, the WebRTC
/// policy and the user agent are in force.
#[tokio::test]
async fn the_browser_gets_every_flag_as_it_was_written() {
    use chromiumoxide::cdp::browser_protocol::browser::GetBrowserCommandLineParams;
    use omni_browser::browser::{guarded_launch_args, user_agent_for, HeadlessBrowserManager};
    if !browser_installed() {
        eprintln!("WARNING: skipping the command line test -- no Chrome/Edge installed");
        return;
    }
    let slot_by = tokio::time::Instant::now() + std::time::Duration::from_secs(60);
    let mut session = HeadlessBrowserManager::launch_guarded_by(slot_by).await.expect("the guarded browser starts");
    let user_agent = user_agent_for(session.in_use().exe.as_deref());
    let line = session.browser.execute(GetBrowserCommandLineParams::default()).await.map(|r| r.result.arguments);
    session.shutdown().await;
    let line = line.expect("the browser reports its command line");

    // The values of every `--name=value` of this name.
    let values = |name: &str| -> Vec<&str> { line.iter().filter_map(|a| a.strip_prefix(name)?.strip_prefix('=')).collect() };
    assert!(!line.iter().any(|a| a.starts_with("----")), "a flag the browser ignores: {line:?}");
    assert!(!line.iter().any(|a| a.contains("no-sandbox")), "{line:?}");
    assert!(!line.iter().any(|a| a.contains("remote-allow-origins") || a.contains("remote-debugging-address")), "{line:?}");
    assert_eq!(line.iter().filter(|a| a.starts_with("--headless")).collect::<Vec<_>>(), ["--headless=new"], "{line:?}");
    assert_eq!(values("--user-agent"), [user_agent.as_str()], "{line:?}");
    assert_eq!(values("--proxy-bypass-list"), ["<-loopback>"], "{line:?}");
    assert_eq!(values("--force-webrtc-ip-handling-policy"), ["disable_non_proxied_udp"], "{line:?}");
    assert_eq!(values("--remote-debugging-port"), ["0"], "a random port: {line:?}");
    let proxy = values("--proxy-server");
    assert_eq!(proxy.len(), 1, "{line:?}");
    let port = proxy[0].strip_prefix("http://127.0.0.1:").and_then(|p| p.parse::<u16>().ok());
    assert!(port.is_some_and(|p| p != 0), "{line:?}");
    for flag in ["--disable-gpu", "--mute-audio", "--disable-dev-shm-usage", "--dns-prefetch-disable"] {
        assert!(line.iter().any(|a| a == flag), "{flag} missing: {line:?}");
    }

    // One `--disable-features` with every name of ours: with two, the browser keeps the last.
    let ours = guarded_launch_args("127.0.0.1:5000".parse().unwrap());
    let ours = ours.iter().find_map(|a| a.strip_prefix("--disable-features=")).expect("our own list");
    let features = values("--disable-features");
    assert_eq!(features.len(), 1, "{line:?}");
    for name in ours.split(',') {
        assert!(features[0].split(',').any(|f| f == name), "{name} missing: {line:?}");
    }
}
