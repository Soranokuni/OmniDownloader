//! Background tasks that survive a panic (P17.3).
//!
//! Every long-lived loop of the daemon (the mail watcher, the scheduler, the
//! reaper, the share watch, the alerts) was a `tokio::spawn` whose handle was
//! dropped. A panic in one ended that task for the life of the process, with
//! nothing in the log under the service and its health line frozen on its last
//! value: mail stayed "polling" while nothing polled.
//!
//! Here the *body of each iteration* runs under [`guarded`]: a panic is caught,
//! logged, counted in a [`TaskFaults`] and shown on the `tasks` health line,
//! and the loop goes on to its next tick with its own state. Nothing is
//! respawned. [`caught`] is the same catch without the bookkeeping, for a
//! caller that turns a panic into an ordinary error (one mail, P17.3 D).

use std::any::Any;
use std::collections::VecDeque;
use std::future::Future;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard};
use std::task::{Context, Poll};

use chrono::{DateTime, Duration, Utc};
use tracing::error;

use crate::health::{checks, Check, HealthState};

/// How long a fault keeps the `tasks` line amber.
const KEEP: Duration = Duration::hours(24);
/// The most faults remembered; the oldest go first.
const CAP: usize = 200;
/// Faults of one task inside this window that turn the line red.
const BURST_WINDOW: Duration = Duration::minutes(10);
const BURST: usize = 3;

struct Fault {
    task: &'static str,
    at: DateTime<Utc>,
    text: String,
}

/// The internal errors the background tasks hit, for the `tasks` health line.
/// Cheap to clone; every clone shares one list.
#[derive(Clone, Default)]
pub struct TaskFaults {
    faults: Arc<Mutex<VecDeque<Fault>>>,
}

impl TaskFaults {
    pub fn new() -> Self {
        Self::default()
    }

    /// This type exists to survive panics: a poisoned list is still used.
    fn list(&self) -> MutexGuard<'_, VecDeque<Fault>> {
        self.faults.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn prune(list: &mut VecDeque<Fault>, now: DateTime<Utc>) {
        while list.front().is_some_and(|f| now - f.at >= KEEP) {
            list.pop_front();
        }
        while list.len() > CAP {
            list.pop_front();
        }
    }

    /// `task` hit an internal error at `now`; `text` is what the log said.
    pub fn note(&self, task: &'static str, text: impl Into<String>, now: DateTime<Utc>) {
        let mut list = self.list();
        list.push_back(Fault { task, at: now, text: text.into() });
        Self::prune(&mut list, now);
    }

    /// The faults of the last 24 h, oldest first: task, when, and the logged text.
    pub fn recent(&self, now: DateTime<Utc>) -> Vec<(&'static str, DateTime<Utc>, String)> {
        let mut list = self.list();
        Self::prune(&mut list, now);
        list.iter().map(|f| (f.task, f.at, f.text.clone())).collect()
    }

    /// The `tasks` line as of `now`: green with no fault in 24 h, amber after
    /// one, red while one task fails again and again (3 in 10 minutes).
    pub fn check(&self, now: DateTime<Utc>) -> Check {
        let mut list = self.list();
        Self::prune(&mut list, now);
        let Some(last) = list.back() else {
            return Check::ok("every background task is running");
        };

        // Red: the task with the most faults inside the burst window, if it has enough.
        let mut tasks: Vec<&'static str> = Vec::new();
        for f in list.iter() {
            if !tasks.contains(&f.task) {
                tasks.push(f.task);
            }
        }
        let burst = tasks
            .iter()
            .map(|t| (*t, list.iter().filter(|f| f.task == *t && now - f.at < BURST_WINDOW).count()))
            .filter(|(_, n)| *n >= BURST)
            .max_by_key(|(_, n)| *n);
        if let Some((task, n)) = burst {
            return Check::down(format!("{task} keeps failing: {n} internal errors in 10 minutes; see the log"));
        }

        let n = list.len();
        let at = last.at.format("%H:%M");
        if tasks.len() == 1 {
            Check::degraded(format!(
                "{} hit an internal error at {at} UTC ({n} in the last 24 h); it keeps running, see the log",
                last.task
            ))
        } else {
            Check::degraded(format!(
                "{} hit an internal error at {at} UTC ({n} in the last 24 h, in {} tasks); they keep running, see the log",
                last.task,
                tasks.len()
            ))
        }
    }
}

/// Run `fut`, catching a panic raised while it is polled: `Err` carries the
/// panic's message as [`panic_text`] makes it (short, no full address).
pub async fn caught<F: Future>(fut: F) -> Result<F::Output, String> {
    CatchPanic { fut: Some(Box::pin(fut)) }.await
}

/// Run one iteration of the background task `task` (P17.3). A panic is logged,
/// noted in `faults`, shown on the `tasks` health line, and turned into `None`,
/// so the loop that called this goes on to its next tick.
pub async fn guarded<F: Future>(faults: &TaskFaults, health: &HealthState, task: &'static str, fut: F) -> Option<F::Output> {
    match caught(fut).await {
        Ok(v) => Some(v),
        Err(text) => {
            error!("{task}: internal error (panic): {text}");
            let now = Utc::now();
            faults.note(task, text, now);
            health.set_if_changed(checks::TASKS, faults.check(now));
            None
        }
    }
}

/// The future behind [`caught`]: polls the inner one inside `catch_unwind`.
///
/// `AssertUnwindSafe` is acceptable here because nothing observes a broken
/// invariant after the catch: the inner future is dropped at once and never
/// polled again, the loops that use [`guarded`] keep only plain values across
/// iterations (counters, an alerter's memory, a join handle), and what they
/// share with other tasks is behind locks that are taken with
/// `unwrap_or_else(|p| p.into_inner())` or behind types that do not poison
/// (tokio's mutexes, the r2d2 pool).
struct CatchPanic<F> {
    /// `None` once it finished or panicked.
    fut: Option<Pin<Box<F>>>,
}

impl<F: Future> Future for CatchPanic<F> {
    type Output = Result<F::Output, String>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        // `Pin<Box<F>>` is `Unpin`, so this type is too.
        let this = self.get_mut();
        let Some(fut) = this.fut.as_mut() else {
            return Poll::Ready(Err("polled again after it ended".to_string()));
        };
        match catch_unwind(AssertUnwindSafe(|| fut.as_mut().poll(cx))) {
            Ok(Poll::Pending) => Poll::Pending,
            Ok(Poll::Ready(v)) => {
                this.fut = None;
                Poll::Ready(Ok(v))
            }
            Err(payload) => {
                // What the future held is released now; a destructor that
                // panics as well must not escape either.
                let dead = this.fut.take();
                let _ = catch_unwind(AssertUnwindSafe(move || drop(dead)));
                Poll::Ready(Err(panic_text(payload.as_ref())))
            }
        }
    }
}

/// A panic's message, for the log, the job and the health line: at most 300
/// characters, every address cut to host and path (a slicing panic quotes its
/// string; JSON escapes `/` as `\/`), and the query, password and fragment a
/// `url::Url` prints with `{:?}` left out.
pub fn panic_text(payload: &(dyn Any + Send)) -> String {
    let raw = if let Some(s) = payload.downcast_ref::<&str>() {
        s.to_string()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        "non-string panic payload".to_string()
    };
    let raw = without_debug_url_parts(raw);
    let scrubbed: Vec<String> = raw
        .split_whitespace()
        .map(|w| {
            if w.contains(r":\/\/") {
                crate::cookies::host_and_path(&w.replace(r"\/", "/"))
            } else if w.contains("://") {
                crate::cookies::host_and_path(w)
            } else {
                w.to_string()
            }
        })
        .collect();
    scrubbed.join(" ").chars().take(300).collect()
}

/// `query: Some("…")`, `password: Some("…")` and `fragment: Some("…")` of a
/// `url::Url` printed with `{:?}`, with the value left out.
fn without_debug_url_parts(mut s: String) -> String {
    for key in [r#"query: Some(""#, r#"password: Some(""#, r#"fragment: Some(""#] {
        let mut from = 0;
        while let Some(at) = s[from..].find(key) {
            let start = from + at + key.len();
            // The closing `")`, not an escaped quote inside the value.
            let mut end = s.len();
            let mut look = start;
            while let Some(i) = s[look..].find("\")") {
                let i = look + i;
                if !s[..i].ends_with('\\') {
                    end = i;
                    break;
                }
                look = i + 1;
            }
            s.replace_range(start..end, "…");
            from = start + "…".len();
        }
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::health::Health;

    fn at(h: i64, m: i64) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339("2026-11-30T00:00:00Z").unwrap().with_timezone(&Utc) + Duration::hours(h) + Duration::minutes(m)
    }

    /// Yields once, so the future is polled twice: a panic after an `.await`.
    struct YieldOnce(bool);
    impl Future for YieldOnce {
        type Output = ();
        fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
            if self.0 {
                Poll::Ready(())
            } else {
                self.0 = true;
                cx.waker().wake_by_ref();
                Poll::Pending
            }
        }
    }

    #[tokio::test]
    async fn a_panicking_iteration_is_caught_noted_and_shown_on_the_tasks_line() {
        let (faults, health) = (TaskFaults::new(), HealthState::new());
        let boom = true;
        let r = guarded(&faults, &health, "scheduler", async {
            if boom {
                panic!("index out of bounds at https://news.example.gr/a/1?token=T0K");
            }
            1_u32
        })
        .await;
        assert_eq!(r, None);
        let recent = faults.recent(Utc::now());
        assert_eq!(recent.len(), 1);
        assert_eq!(recent[0].0, "scheduler");
        assert!(!recent[0].2.contains("token=") && recent[0].2.contains("news.example.gr/a/1"), "{}", recent[0].2);
        let line = health.get(checks::TASKS).expect("a tasks line");
        assert_eq!(line.state, Health::Degraded);
        let detail = line.detail.unwrap();
        assert!(detail.starts_with("scheduler hit an internal error at "), "{detail}");
        assert!(detail.contains("(1 in the last 24 h); it keeps running"), "{detail}");
    }

    #[tokio::test]
    async fn a_panic_after_an_await_is_caught_as_well_as_one_at_the_first_poll() {
        let first = caught(async {
            panic!("at once");
        })
        .await;
        assert_eq!(first, Err::<(), _>("at once".to_string()));
        let later = caught(async {
            YieldOnce(false).await;
            panic!("{}", String::from("after a yield"));
        })
        .await;
        assert_eq!(later, Err::<(), _>("after a yield".to_string()));
        let other = caught(async {
            std::panic::panic_any(42_u32);
        })
        .await;
        assert_eq!(other, Err::<(), _>("non-string panic payload".to_string()));
    }

    #[tokio::test]
    async fn a_future_that_does_not_panic_gives_its_value_and_no_fault() {
        let (faults, health) = (TaskFaults::new(), HealthState::new());
        let r = guarded(&faults, &health, "alerts", async {
            YieldOnce(false).await;
            7
        })
        .await;
        assert_eq!(r, Some(7));
        assert!(faults.recent(Utc::now()).is_empty());
        assert!(health.get(checks::TASKS).is_none(), "a clean run writes nothing");
        assert_eq!(faults.check(Utc::now()).state, Health::Ok);
    }

    #[tokio::test]
    async fn a_loop_keeps_going_with_its_own_state_after_a_panicking_iteration() {
        let (faults, health) = (TaskFaults::new(), HealthState::new());
        let mut done = 0_u32;
        let mut seen = Vec::new();
        for i in 1..=5 {
            guarded(&faults, &health, "queue reaper", async {
                seen.push(i);
                if i == 2 {
                    panic!("iteration two");
                }
                done += 1;
            })
            .await;
        }
        assert_eq!(seen, vec![1, 2, 3, 4, 5], "the loop reached its 5th iteration");
        assert_eq!(done, 4, "the counter kept its value across the caught panic");
        assert_eq!(faults.recent(Utc::now()).len(), 1);
    }

    #[test]
    fn three_faults_of_one_task_in_ten_minutes_are_down() {
        let f = TaskFaults::new();
        f.note("share watch", "x", at(10, 0));
        f.note("share watch", "x", at(10, 4));
        assert_eq!(f.check(at(10, 5)).state, Health::Degraded);
        f.note("share watch", "x", at(10, 8));
        let c = f.check(at(10, 9));
        assert_eq!(c.state, Health::Down);
        assert_eq!(c.detail.as_deref(), Some("share watch keeps failing: 3 internal errors in 10 minutes; see the log"));
        // Out of the 10 minutes: amber again, still counted for the day.
        let later = f.check(at(10, 20));
        assert_eq!(later.state, Health::Degraded);
        assert_eq!(
            later.detail.as_deref(),
            Some("share watch hit an internal error at 10:08 UTC (3 in the last 24 h); it keeps running, see the log")
        );
    }

    #[test]
    fn faults_of_different_tasks_are_degraded_not_down() {
        let f = TaskFaults::new();
        f.note("alerts", "x", at(9, 0));
        f.note("scheduler", "x", at(9, 1));
        f.note("mail", "x", at(9, 2));
        let c = f.check(at(9, 3));
        assert_eq!(c.state, Health::Degraded);
        assert_eq!(
            c.detail.as_deref(),
            Some("mail hit an internal error at 09:02 UTC (3 in the last 24 h, in 3 tasks); they keep running, see the log")
        );
    }

    #[test]
    fn a_fault_older_than_a_day_is_forgotten() {
        let f = TaskFaults::new();
        f.note("alerts", "x", at(0, 0));
        assert_eq!(f.check(at(23, 59)).state, Health::Degraded);
        let c = f.check(at(25, 0));
        assert_eq!(c.state, Health::Ok);
        assert_eq!(c.detail.as_deref(), Some("every background task is running"));
        assert!(f.recent(at(25, 0)).is_empty());
    }

    #[test]
    fn the_list_is_capped() {
        let f = TaskFaults::new();
        for i in 0..(CAP as i64 + 50) {
            f.note("mail", "x", at(1, 0) + Duration::seconds(i));
        }
        assert_eq!(f.recent(at(2, 0)).len(), CAP);
    }

    #[test]
    fn a_poisoned_list_is_still_used() {
        let f = TaskFaults::new();
        let g = f.clone();
        let _ = std::thread::spawn(move || {
            let _held = g.faults.lock().unwrap();
            panic!("poison it");
        })
        .join();
        assert!(f.faults.is_poisoned());
        f.note("alerts", "x", at(3, 0));
        assert_eq!(f.check(at(3, 1)).state, Health::Degraded);
    }
}
