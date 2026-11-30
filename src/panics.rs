//! The panic hook of the daemon modes (P17.3).
//!
//! Under the Windows service stderr is discarded, so a panic outside a job body
//! (which the worker logs itself, P11.8) left no trace at all. The hook writes
//! every panic to the file log, and under the service one Event Log line at
//! most every 10 minutes, then hands over to the previous hook.
//!
//! It runs on every panic of the process, inside `spawn_blocking` threads too:
//! it must be cheap, must never panic, and must never block on something the
//! panicking thread may hold. A nested call (a panic while the hook runs on the
//! same thread) returns at once.

use std::cell::Cell;
use std::sync::atomic::{AtomicI64, Ordering};

use omni_core::logging::Redactions;
use omni_core::task_faults::panic_text;
use tracing::error;

/// At most one Event Log line per this many seconds; the file log has every one.
const EVENT_LOG_EVERY_SECS: i64 = 10 * 60;

thread_local! {
    /// Set while this thread is inside the hook.
    static IN_HOOK: Cell<bool> = const { Cell::new(false) };
}

/// When the hook last wrote to the Event Log, in Unix seconds; 0: never.
static LAST_EVENT_LOG: AtomicI64 = AtomicI64::new(0);

/// Install the hook. Only for `run` and `run-service`, after logging is up;
/// `service`: also write the Event Log.
pub(crate) fn install(service: bool, redactions: Option<Redactions>) {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        // A thread being torn down has no thread-locals left: treated as nested.
        let nested = IN_HOOK.try_with(|f| f.replace(true)).unwrap_or(true);
        if nested {
            return;
        }
        let line = hook_line(info.location().map(|l| (l.file(), l.line())), &panic_text(info.payload()));
        error!("{line}");
        if service {
            let now = chrono::Utc::now().timestamp();
            let last = LAST_EVENT_LOG.load(Ordering::Relaxed);
            // Only the thread that moves the timestamp writes, when several panic together.
            if should_report(last, now) && LAST_EVENT_LOG.compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed).is_ok() {
                omni_service::eventlog::report(omni_service::eventlog::EventLevel::Error, &event_log_text(&line, redactions.as_ref()));
            }
        }
        previous(info);
        let _ = IN_HOOK.try_with(|f| f.set(false));
    }));
}

/// The log line for a panic at `location` with the (already scrubbed) `message`.
fn hook_line(location: Option<(&str, u32)>, message: &str) -> String {
    match location {
        Some((file, line)) => format!("internal error (panic) at {file}:{line}: {message}"),
        None => format!("internal error (panic): {message}"),
    }
}

/// Whether a panic at `now` goes to the Event Log, the last one having gone
/// at `last` (Unix seconds; 0: never).
fn should_report(last: i64, now: i64) -> bool {
    last == 0 || now - last >= EVENT_LOG_EVERY_SECS
}

/// The Event Log line: one line, without any secret the log knows, 600 characters at most.
fn event_log_text(line: &str, redactions: Option<&Redactions>) -> String {
    crate::one_safe_line(
        &format!("omni-ingest hit an internal error; the part that failed carries on where it can (see the log; further ones within 10 minutes are only in the log): {line}"),
        redactions,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_line_names_the_place_and_the_message() {
        let msg = panic_text(&String::from("called `Option::unwrap()` on a `None` value"));
        assert_eq!(
            hook_line(Some(("crates\\omni-email\\src\\watcher.rs", 562)), &msg),
            "internal error (panic) at crates\\omni-email\\src\\watcher.rs:562: called `Option::unwrap()` on a `None` value"
        );
        assert_eq!(hook_line(None, "boom"), "internal error (panic): boom");
    }

    #[test]
    fn the_event_log_gets_one_line_per_ten_minutes() {
        let t0 = 1_800_000_000;
        assert!(should_report(0, t0), "the first one is reported");
        assert!(!should_report(t0, t0 + 9 * 60), "9 minutes later: only the file log");
        assert!(should_report(t0, t0 + 11 * 60), "11 minutes later: reported again");
    }

    #[test]
    fn the_message_carries_no_full_address_and_the_event_line_no_secret() {
        let msg = panic_text(&String::from("byte index 9 is out of range of `https://news.example.gr/v/1?sig=S3CRETSIG#t=1`"));
        assert!(msg.contains("news.example.gr/v/1"), "{msg}");
        assert!(!msg.contains("sig=") && !msg.contains("S3CRETSIG"), "{msg}");

        let redactions = Redactions::new(vec!["hunter2-mailbox".to_string()]);
        let line = hook_line(Some(("src\\main.rs", 1)), "bad value hunter2-mailbox\r\nsecond line");
        let text = event_log_text(&line, Some(&redactions));
        assert!(!text.contains("hunter2-mailbox"), "{text}");
        assert!(!text.contains('\n') && !text.contains('\r'), "{text}");
        let long = event_log_text(&"x".repeat(2000), None);
        assert_eq!(long.chars().count(), 600);
    }
}
