//! P17.18b: at most N browsers run in one process at once. Its own test
//! binary, because the limit is set once per process; every other test
//! binary runs without one (D2).

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use omni_browser::browser::{set_browser_limit, BrowsersBusy};
use omni_browser::sniffer::StreamSniffer;
use omni_browser::HeadlessBrowserManager;

fn browser_installed() -> bool {
    // The pages here are served on this machine: the sniffer's egress proxy (P18.9) admits loopback for them.
    omni_core::egress_proxy::set_allow(omni_core::net::CidrSet::parse(&["127.0.0.0/8".to_string(), "::1/128".to_string()]).unwrap());
    [
        r"C:\Program Files\Google\Chrome\Application\chrome.exe",
        r"C:\Program Files (x86)\Google\Chrome\Application\chrome.exe",
        r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe",
        r"C:\Program Files\Microsoft\Edge\Application\msedge.exe",
    ]
    .iter()
    .any(|p| std::path::Path::new(p).exists())
}

/// This process's browser profiles (`{pid}-{n}`).
fn own_profiles() -> HashSet<PathBuf> {
    let prefix = format!("{}-", std::process::id());
    let root = std::env::temp_dir().join("omni-sniffer");
    let Ok(entries) = std::fs::read_dir(root) else { return HashSet::new() };
    entries
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with(&prefix))
        .map(|e| e.path())
        .collect()
}

async fn wait_gone(profile: &Path) {
    for _ in 0..100 {
        if !profile.exists() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_second_browser_waits_for_the_first_and_a_full_house_is_busy() {
    if !browser_installed() {
        eprintln!("WARNING: browser_limit_tests skipped: no Chrome/Edge installed");
        return;
    }
    assert_eq!(set_browser_limit(1), Some(1));
    let run = async {
        let (launched_tx, launched_rx) = tokio::sync::oneshot::channel();
        let a = tokio::spawn(async move {
            let a = HeadlessBrowserManager::launch().await.expect("browser A");
            let profile = a.profile_dir().to_path_buf();
            let _ = launched_tx.send(());
            tokio::time::sleep(Duration::from_secs(2)).await;
            // No shutdown: the drop alone releases the slot.
            let a_dropped = Instant::now();
            drop(a);
            (a_dropped, profile)
        });
        launched_rx.await.expect("A launched");
        tokio::time::sleep(Duration::from_millis(200)).await;
        let b = tokio::spawn(async {
            let b = HeadlessBrowserManager::launch().await.expect("browser B");
            (b, Instant::now())
        });
        let (a_dropped, a_profile) = a.await.unwrap();
        let (mut b, b_ready) = b.await.unwrap();
        assert!(b_ready >= a_dropped, "B started while A still held the only slot");
        assert!(b.slot_wait() >= Duration::from_millis(1500), "B waited only {:?}", b.slot_wait());
        eprintln!("B waited {} ms for its slot", b.slot_wait().as_millis());
        b.shutdown().await;
        drop(b);

        let mut c = HeadlessBrowserManager::launch().await.expect("browser C");
        let before = own_profiles();
        let asked = Instant::now();
        let busy = HeadlessBrowserManager::launch_by(tokio::time::Instant::now() + Duration::from_secs(1)).await;
        let took = asked.elapsed();
        let after = own_profiles();
        // A budgeted sniff (the repair ladder, the Test URL) waits for a slot
        // only within its budget, never the 180 s of an unbudgeted launch.
        let sniff_asked = Instant::now();
        let sniffed = tokio::time::timeout(Duration::from_secs(10), StreamSniffer::extract_within("http://127.0.0.1:9/story", 1))
            .await
            .expect("a budgeted sniff waits for a browser only within its budget");
        let sniff_took = sniff_asked.elapsed();
        let blocker_dir = tempfile::tempdir().unwrap();
        omni_browser::adblock::UnifiedAdBlocker::init(blocker_dir.path().to_path_buf());
        // The look at an article's player page (P22.3) goes on without a browser after 30 s.
        let frame_asked = Instant::now();
        let framed = tokio::time::timeout(
            Duration::from_secs(45),
            StreamSniffer::extract_frame("https://player.example-video.test/e/1", "https://www.example-news.gr/a/1", 5),
        )
        .await
        .expect("the look at a player's page waits 30 s for a browser, no more");
        let frame_took = frame_asked.elapsed();
        c.shutdown().await;
        drop(c);
        wait_gone(&a_profile).await;

        let err = busy.err().expect("a launch with every slot held fails");
        assert!(err.downcast_ref::<BrowsersBusy>().is_some(), "not BrowsersBusy: {err:#}");
        assert!(took < Duration::from_secs(3), "the busy launch took {took:?}");
        assert!(after.is_subset(&before), "a waiting launch made a profile: {:?}", after.difference(&before).collect::<Vec<_>>());
        eprintln!("the busy launch gave up after {} ms: {err:#}", took.as_millis());
        let err = sniffed.media.expect_err("a budgeted sniff with every slot held fails");
        assert!(err.downcast_ref::<BrowsersBusy>().is_some(), "not BrowsersBusy: {err:#}");
        assert!(sniff_took < Duration::from_secs(3), "the budgeted sniff took {sniff_took:?}");
        eprintln!("the budgeted sniff gave up after {} ms", sniff_took.as_millis());
        let err = framed.media.expect_err("no browser was free");
        assert!(err.downcast_ref::<BrowsersBusy>().is_some(), "not BrowsersBusy: {err:#}");
        assert!(frame_took >= Duration::from_secs(29), "it did not wait: {frame_took:?}");
    };
    tokio::time::timeout(Duration::from_secs(120), run).await.expect("the test's 120 s guard");
}
