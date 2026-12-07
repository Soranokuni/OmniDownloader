//! P17.18: the daemon's own job. A process that called `contain_children`
//! takes every plain child with it when it ends, however it ends, while the
//! restart helper (`spawn_detached`, CREATE_BREAKAWAY_FROM_JOB) outlives it.
//!
//! The job is joined by a helper process (this test binary run again), never
//! by the test process itself, so no other test runs inside it. The test ends
//! only the process ids its own helper printed, never anything by name.

#![cfg(windows)]

use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use omni_core::process::{contain_children, run, spawn_detached, RunOpts};
use windows::Win32::Foundation::{CloseHandle, WAIT_TIMEOUT};
use windows::Win32::System::Threading::{
    OpenProcess, TerminateProcess, WaitForSingleObject, PROCESS_QUERY_LIMITED_INFORMATION,
    PROCESS_SYNCHRONIZE, PROCESS_TERMINATE,
};

const HELPER_ENV: &str = "OMNI_OWN_JOB_HELPER";

fn tool(name: &str) -> PathBuf {
    omni_core::paths::system_tool(name).expect("the Windows system directory")
}

/// Runs only when the test below starts this binary again with the env var.
#[test]
#[ignore]
// The plain child is left running on purpose: the parent test finds its pid and checks containment.
#[allow(clippy::zombie_processes)]
fn helper_in_its_own_job() {
    if std::env::var(HELPER_ENV).as_deref() != Ok("1") {
        return;
    }
    let mut out = std::io::stdout();
    let first = contain_children();
    let again = contain_children();
    println!("CONTAIN={first:?} AGAIN={again:?}");
    let plain = Command::new(tool("PING.EXE"))
        .args(["-n", "60", "127.0.0.1"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("a plain ping");
    println!("PLAIN={}", plain.id());
    match spawn_detached(&tool("PING.EXE"), &["-n", "60", "127.0.0.1"]) {
        Ok(pid) => println!("DETACHED={pid}"),
        Err(e) => println!("DETACHED_ERR={e:#}"),
    }
    let rt = tokio::runtime::Runtime::new().unwrap();
    let nested = rt.block_on(run(&tool("cmd.exe"), ["/c", "ping -n 31 127.0.0.1 > nul"], RunOpts::new(Duration::from_millis(1500))));
    match nested {
        Ok(o) => println!("NESTED timed_out={} ms={}", o.timed_out, o.elapsed.as_millis()),
        Err(e) => println!("NESTED error={e:#}"),
    }
    out.flush().unwrap();
    std::thread::sleep(Duration::from_secs(120));
}

fn alive(pid: u32) -> bool {
    // SAFETY: the handle is closed before return.
    unsafe {
        match OpenProcess(PROCESS_SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION, false, pid) {
            Ok(h) => {
                let running = WaitForSingleObject(h, 0) == WAIT_TIMEOUT;
                let _ = CloseHandle(h);
                running
            }
            Err(_) => false,
        }
    }
}

fn end(pid: u32) {
    // SAFETY: the handle is closed before return; only pids our helper printed.
    unsafe {
        if let Ok(h) = OpenProcess(PROCESS_TERMINATE, false, pid) {
            let _ = TerminateProcess(h, 1);
            let _ = CloseHandle(h);
        }
    }
}

/// Ends the helper and every pid it printed, also when an assert fails.
struct Cleanup {
    helper: Option<Child>,
    pids: Vec<u32>,
}

impl Drop for Cleanup {
    fn drop(&mut self) {
        if let Some(mut h) = self.helper.take() {
            let _ = h.kill();
            let _ = h.wait();
        }
        for pid in &self.pids {
            end(*pid);
        }
    }
}

fn pid_after(lines: &[String], key: &str) -> Option<u32> {
    lines.iter().find_map(|l| l.trim().strip_prefix(key)).and_then(|v| v.trim().parse().ok())
}

/// No skip for a host job without breakaway (cargo's own job is one: limit
/// flags 0x2000): the helper's job nests inside it, and a breakaway leaves the
/// helper's job (which allows it) and stays in the host's, so the helper's
/// death still shows whether the restart helper survives the daemon's job.
#[test]
fn the_daemon_job_kills_children_and_lets_the_restart_helper_go() {
    let helper = Command::new(std::env::current_exe().unwrap())
        .args(["helper_in_its_own_job", "--exact", "--ignored", "--nocapture", "--test-threads=1"])
        .env(HELPER_ENV, "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("the helper");
    let mut cleanup = Cleanup { helper: Some(helper), pids: Vec::new() };
    let stdout = cleanup.helper.as_mut().unwrap().stdout.take().unwrap();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if tx.send(line).is_err() {
                break;
            }
        }
    });
    let guard = Instant::now() + Duration::from_secs(60);
    let mut lines = Vec::new();
    while !lines.iter().any(|l: &String| l.contains("NESTED")) {
        let left = guard.saturating_duration_since(Instant::now());
        match rx.recv_timeout(left) {
            Ok(line) => {
                if let Some(pid) = pid_after(std::slice::from_ref(&line), "PLAIN=").or_else(|| pid_after(std::slice::from_ref(&line), "DETACHED=")) {
                    cleanup.pids.push(pid);
                }
                lines.push(line);
            }
            Err(_) => panic!("the helper printed no NESTED line within 60 s: {lines:?}"),
        }
    }
    let all = lines.join("\n");
    assert!(all.contains("CONTAIN=Ok(Joined) AGAIN=Ok(AlreadyJoined)"), "{all}");
    let nested = lines.iter().find(|l| l.contains("NESTED")).unwrap();
    assert!(nested.contains("timed_out=true"), "a per-tool timeout no longer kills inside the daemon's job: {nested}");
    let ms: u64 = nested.rsplit("ms=").next().and_then(|v| v.trim().parse().ok()).unwrap_or(u64::MAX);
    assert!(ms < 15_000, "{nested}");
    let plain = pid_after(&lines, "PLAIN=").expect("a PLAIN pid");
    let detached = pid_after(&lines, "DETACHED=");
    assert!(alive(plain), "the plain ping ended before the helper did: {all}");

    let mut helper = cleanup.helper.take().unwrap();
    let _ = helper.kill();
    let _ = helper.wait();
    let ended = Instant::now();

    let by = ended + Duration::from_secs(10);
    while alive(plain) && Instant::now() < by {
        std::thread::sleep(Duration::from_millis(100));
    }
    assert!(!alive(plain), "a plain child outlived its jobbed parent by 10 s");
    eprintln!("the plain child ended {} ms after the helper", ended.elapsed().as_millis());
    let detached = detached.unwrap_or_else(|| panic!("the restart helper could not be started under the job: {all}"));
    std::thread::sleep(Duration::from_secs(3).saturating_sub(ended.elapsed()));
    assert!(alive(detached), "the restart helper died with its jobbed parent");
}
