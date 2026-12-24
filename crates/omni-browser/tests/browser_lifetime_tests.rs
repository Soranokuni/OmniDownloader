//! P17.18: a headless browser ends with the process that holds it. A helper
//! process (this test binary run again) joins the daemon's job with
//! `contain_children`, passes the sandboxed self-test under it, launches a
//! browser and is then killed; every process whose command line names that
//! browser's profile must be gone soon after. A session dropped without
//! `shutdown` kills its browser before it removes its profile (P17.18b).
//!
//! The test ends only the processes that name its own helper's profile
//! (`{helper pid}-{n}`, unique), by PID, never anything by image name.
//! No skip for a host job without breakaway (omni-core's `own_job_tests`
//! covers the restart helper's breakaway; nothing here breaks away).

#![cfg(windows)]

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use omni_browser::adblock::UnifiedAdBlocker;
use omni_browser::sniffer::StreamSniffer;
use omni_browser::HeadlessBrowserManager;

const HELPER_ENV: &str = "OMNI_BROWSER_HELPER";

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

/// Runs only when the test below starts this binary again with the env var.
#[test]
#[ignore]
fn helper_holds_a_browser() {
    if std::env::var(HELPER_ENV).as_deref() != Ok("1") {
        return;
    }
    let joined = omni_core::process::contain_children();
    println!("CONTAIN={joined:?}");
    let adblock = tempfile::tempdir().unwrap();
    UnifiedAdBlocker::init(adblock.path().to_path_buf());
    let rt = tokio::runtime::Runtime::new().unwrap();
    let _session = rt.block_on(async {
        match StreamSniffer::self_test().await {
            Ok(_) => println!("SELFTEST=true"),
            Err(e) => println!("SELFTEST=false {e:#}"),
        }
        let s = HeadlessBrowserManager::launch().await.expect("a browser");
        println!("PROFILE={}", s.profile_dir().display());
        s
    });
    std::io::stdout().flush().unwrap();
    std::thread::sleep(Duration::from_secs(120));
}

/// The ids of every process whose command line names `profile`. The path goes
/// by environment, so the query's own command line does not name it.
fn processes_naming(rt: &tokio::runtime::Runtime, profile: &Path) -> Vec<u32> {
    let shell = omni_core::paths::system_tool(r"WindowsPowerShell\v1.0\powershell.exe").expect("the system directory");
    let mut query = tokio::process::Command::new(shell);
    query
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            "Get-CimInstance Win32_Process | Where-Object { $_.CommandLine -and $_.CommandLine.Contains($env:OMNI_PROFILE) } | ForEach-Object { $_.ProcessId }",
        ])
        .env("OMNI_PROFILE", profile)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    let out = rt
        .block_on(async { tokio::time::timeout(Duration::from_secs(60), query.output()).await })
        .expect("the process query took over 60 s")
        .expect("powershell");
    String::from_utf8_lossy(&out.stdout).lines().filter_map(|l| l.trim().parse().ok()).collect()
}

/// Ends the helper, then whatever still names its profile, by PID, and removes
/// the profile; also when an assert fails.
struct Cleanup {
    helper: Option<Child>,
    profile: Option<PathBuf>,
    rt: tokio::runtime::Runtime,
}

impl Drop for Cleanup {
    fn drop(&mut self) {
        if let Some(mut h) = self.helper.take() {
            let _ = h.kill();
            let _ = h.wait();
        }
        let Some(profile) = self.profile.take() else { return };
        let taskkill = omni_core::paths::system_tool("taskkill.exe").expect("the system directory");
        for pid in processes_naming(&self.rt, &profile) {
            let _ = Command::new(&taskkill).args(["/PID", &pid.to_string(), "/F"]).stdout(Stdio::null()).stderr(Stdio::null()).status();
        }
        for _ in 0..50 {
            if !profile.exists() || std::fs::remove_dir_all(&profile).is_ok() {
                break;
            }
            std::thread::sleep(Duration::from_millis(200));
        }
    }
}

#[test]
fn a_browser_ends_with_the_process_that_holds_it() {
    if !browser_installed() {
        eprintln!("WARNING: browser_lifetime_tests skipped: no Chrome/Edge installed");
        return;
    }
    let helper = Command::new(std::env::current_exe().unwrap())
        .args(["helper_holds_a_browser", "--exact", "--ignored", "--nocapture", "--test-threads=1"])
        .env(HELPER_ENV, "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("the helper");
    let mut cleanup = Cleanup { helper: Some(helper), profile: None, rt: tokio::runtime::Runtime::new().unwrap() };
    let stdout = cleanup.helper.as_mut().unwrap().stdout.take().unwrap();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if tx.send(line).is_err() {
                break;
            }
        }
    });
    let guard = Instant::now() + Duration::from_secs(90);
    let mut lines: Vec<String> = Vec::new();
    while !lines.iter().any(|l| l.starts_with("PROFILE=")) {
        match rx.recv_timeout(guard.saturating_duration_since(Instant::now())) {
            Ok(line) => lines.push(line),
            Err(_) => panic!("the helper printed no PROFILE line within 90 s: {lines:?}"),
        }
    }
    let profile = PathBuf::from(lines.iter().find_map(|l| l.strip_prefix("PROFILE=")).unwrap().trim());
    cleanup.profile = Some(profile.clone());
    let all = lines.join("\n");
    assert!(all.contains("SELFTEST=true"), "the sandboxed self-test failed under the job: {all}");
    assert!(!processes_naming(&cleanup.rt, &profile).is_empty(), "no process names the profile while the browser runs: {all}");

    let mut helper = cleanup.helper.take().unwrap();
    let _ = helper.kill();
    let _ = helper.wait();
    let ended = Instant::now();

    let mut left = processes_naming(&cleanup.rt, &profile);
    while !left.is_empty() && ended.elapsed() < Duration::from_secs(20) {
        std::thread::sleep(Duration::from_secs(1));
        left = processes_naming(&cleanup.rt, &profile);
    }
    assert!(left.is_empty(), "browser processes {left:?} outlived their contained parent by 20 s: {all}");
    eprintln!("the browser's processes were gone {} ms after the helper", ended.elapsed().as_millis());
}

/// P17.18b: a session dropped without `shutdown` (an early return, a cancel)
/// kills its browser first, so its profile can be and is removed soon after.
#[tokio::test]
async fn a_dropped_session_kills_its_browser_and_then_its_profile_goes() {
    if !browser_installed() {
        eprintln!("WARNING: browser_lifetime_tests skipped: no Chrome/Edge installed");
        return;
    }
    let run = async {
        let session = HeadlessBrowserManager::launch().await.expect("a browser");
        let profile = session.profile_dir().to_path_buf();
        assert!(profile.exists(), "the profile exists while the browser runs");
        let dropped = Instant::now();
        drop(session);
        while profile.exists() && dropped.elapsed() < Duration::from_secs(10) {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        (profile, dropped.elapsed())
    };
    let (profile, took) = tokio::time::timeout(Duration::from_secs(60), run).await.expect("the test's 60 s guard");
    let gone = !profile.exists();
    if !gone {
        // Leave nothing behind, also when the assert below fails.
        for _ in 0..50 {
            if !profile.exists() || std::fs::remove_dir_all(&profile).is_ok() {
                break;
            }
            std::thread::sleep(Duration::from_millis(200));
        }
    }
    assert!(gone, "the dropped session's profile {profile:?} was still there after 10 s");
    eprintln!("the dropped session's profile was gone {} ms after the drop", took.as_millis());
}

/// P24.3: a launch dropped half way (its 30 s bound, a cancel) kills the
/// browser it started: the bound relies on the library's `kill_on_drop`. The
/// browser holds `lockfile` in its profile from its start to its end.
#[tokio::test]
async fn a_launch_dropped_half_way_kills_its_browser() {
    if !browser_installed() {
        eprintln!("WARNING: browser_lifetime_tests skipped: no Chrome/Edge installed");
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let profile = root.path().join("half-way");
    let lock = profile.join("lockfile");
    let slot_by = tokio::time::Instant::now() + Duration::from_secs(60);
    let launch = HeadlessBrowserManager::launch_with(profile.clone(), Vec::new(), None, slot_by);
    let started = async {
        while !lock.exists() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    // The unfinished launch is dropped when `started` is first.
    tokio::select! {
        biased;
        _ = started => {}
        launched = launch => panic!("the launch ended before the browser held its profile: {:?}", launched.err()),
        _ = tokio::time::sleep(Duration::from_secs(60)) => panic!("the browser never started"),
    }
    let dropped = Instant::now();
    while lock.exists() && dropped.elapsed() < Duration::from_secs(10) {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(!lock.exists(), "the browser of a dropped launch was still running after 10 s");
    // Its helpers let go of the profile a moment later.
    while std::fs::remove_dir_all(&profile).is_err() && profile.exists() && dropped.elapsed() < Duration::from_secs(20) {
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}
