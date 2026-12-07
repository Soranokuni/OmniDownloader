//! One sampler for the free space of temp, the watchfolder and the archive
//! (P17.12).
//!
//! `GetDiskFreeSpaceExW` on a share that hangs blocks for the SMB timeout. The
//! worker loop (about once a second), the status route every desk polls and
//! `/metrics` used to ask the volumes themselves, some of them on the async
//! threads. Now one background task asks every [`SAMPLE_EVERY`], on the
//! blocking pool and bounded, and every reader takes its last figures from
//! memory: "Blocking work … goes through `spawn_blocking`; never `block_on`
//! inside an async context."
//!
//! The sampler only reads. It never writes into the watchfolder (P11.2a:
//! "share watch: read-only while up, write probe only while down").

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::task::JoinHandle;
use tracing::warn;

/// How often the sampler asks the volumes.
pub const SAMPLE_EVERY: Duration = Duration::from_secs(15);
/// A figure older than this is unknown: the volume has not answered for a minute.
pub const MAX_AGE: Duration = Duration::from_secs(60);

/// `(free, total)` bytes.
pub type Figure = (u64, u64);

/// A volume the sampler watches.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Volume {
    Temp,
    Watchfolder,
    Archive,
}

impl Volume {
    pub const ALL: [Volume; 3] = [Volume::Temp, Volume::Watchfolder, Volume::Archive];

    /// The stable label (the `/metrics` series and the log).
    pub fn as_str(self) -> &'static str {
        match self {
            Volume::Temp => "temp",
            Volume::Watchfolder => "watchfolder",
            Volume::Archive => "archive",
        }
    }

    fn idx(self) -> usize {
        match self {
            Volume::Temp => 0,
            Volume::Watchfolder => 1,
            Volume::Archive => 2,
        }
    }
}

/// One volume's last figure and when it was read.
type Slot = Option<(u64, u64, Instant)>;

/// The last figures of each volume. Clones share them. Readers never touch the disk.
#[derive(Clone, Default)]
pub struct DiskWatch {
    slots: Arc<Mutex<[Slot; 3]>>,
}

impl DiskWatch {
    pub fn new() -> Self {
        Self::default()
    }

    /// Record the figure of `v` read at `at`; `None` clears it.
    pub fn record(&self, v: Volume, figure: Option<Figure>, at: Instant) {
        let mut slots = self.slots.lock().unwrap_or_else(|p| p.into_inner());
        slots[v.idx()] = figure.map(|(free, total)| (free, total, at));
    }

    /// The figure of `v` as of `now`: `None` when there is none or it is older than [`MAX_AGE`].
    pub fn latest_at(&self, v: Volume, now: Instant) -> Option<Figure> {
        let slots = self.slots.lock().unwrap_or_else(|p| p.into_inner());
        let (free, total, at) = slots[v.idx()]?;
        if now.saturating_duration_since(at) > MAX_AGE {
            return None;
        }
        Some((free, total))
    }

    /// The figure of `v` now.
    pub fn latest(&self, v: Volume) -> Option<Figure> {
        self.latest_at(v, Instant::now())
    }

    /// Free bytes of `v` now.
    pub fn free(&self, v: Volume) -> Option<u64> {
        self.latest(v).map(|(free, _)| free)
    }
}

/// Reads one volume's `(free, total)`; blocking.
pub type Probe = Arc<dyn Fn(&Path) -> Option<Figure> + Send + Sync>;

/// Asks the volumes and records into a [`DiskWatch`]. Owned by one task.
pub struct DiskSampler {
    watch: DiskWatch,
    probe: Probe,
    limit: Duration,
    /// A probe that has not answered yet, per volume, with the path it asks.
    running: [Option<(PathBuf, JoinHandle<Option<Figure>>)>; 3],
}

impl DiskSampler {
    pub fn new(watch: DiskWatch) -> Self {
        Self {
            watch,
            probe: Arc::new(crate::selftest::disk_space),
            limit: crate::selftest::WATCHFOLDER_PROBE_TIMEOUT,
            running: [None, None, None],
        }
    }

    /// Replace the probe and its limit (tests).
    pub fn with_probe(mut self, probe: Probe, limit: Duration) -> Self {
        self.probe = probe;
        self.limit = limit;
        self
    }

    /// Ask each of `volumes` on the blocking pool, all under one limit. A
    /// volume not listed is forgotten. A probe still running for the same path
    /// is waited on again, never started twice; one that does not answer in
    /// time is kept and its volume's old figure stays until it is
    /// [`MAX_AGE`] old.
    pub async fn sample(&mut self, volumes: &[(Volume, PathBuf)]) {
        for v in Volume::ALL {
            if !volumes.iter().any(|(listed, _)| *listed == v) {
                // Dropped, not aborted: a blocking task cannot be aborted.
                self.running[v.idx()] = None;
                self.watch.record(v, None, Instant::now());
            }
        }
        for (v, path) in volumes {
            let slot = &mut self.running[v.idx()];
            let still_running = matches!(slot, Some((p, h)) if p == path && !h.is_finished());
            if !still_running {
                // A hung probe of an old path (the panel changed it) is replaced, not reused.
                let (probe, p) = (self.probe.clone(), path.clone());
                *slot = Some((path.clone(), tokio::task::spawn_blocking(move || probe(&p))));
            }
        }
        let deadline = tokio::time::Instant::now() + self.limit;
        for (v, _) in volumes {
            let Some((_, handle)) = self.running[v.idx()].as_mut() else { continue };
            let answered = tokio::time::timeout_at(deadline, handle).await;
            match answered {
                Ok(Ok(figure)) => {
                    self.watch.record(*v, figure, Instant::now());
                    self.running[v.idx()] = None;
                }
                Ok(Err(e)) => {
                    warn!(volume = v.as_str(), "The free-space probe did not finish: {e}");
                    self.watch.record(*v, None, Instant::now());
                    self.running[v.idx()] = None;
                }
                // Kept: the next sample waits on it again.
                Err(_) => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn a_figure_is_read_from_memory_and_ages_out() {
        let w = DiskWatch::new();
        let t0 = Instant::now();
        assert_eq!(w.latest_at(Volume::Watchfolder, t0), None);
        w.record(Volume::Watchfolder, Some((5, 9)), t0);
        assert_eq!(w.latest_at(Volume::Watchfolder, t0 + Duration::from_secs(59)), Some((5, 9)));
        assert_eq!(w.latest_at(Volume::Watchfolder, t0 + Duration::from_secs(61)), None, "a minute-old figure is unknown");
        assert_eq!(w.latest_at(Volume::Temp, t0), None, "one volume's figure is not another's");
        w.record(Volume::Watchfolder, None, t0);
        assert_eq!(w.latest_at(Volume::Watchfolder, t0), None, "None clears the figure");
        // Clones share the figures.
        let reader = w.clone();
        w.record(Volume::Temp, Some((1, 2)), Instant::now());
        assert_eq!(reader.free(Volume::Temp), Some(1));
        assert_eq!(Volume::ALL.map(Volume::as_str), ["temp", "watchfolder", "archive"]);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_hung_volume_holds_up_neither_the_sample_nor_the_readers() {
        let wf_calls = Arc::new(AtomicUsize::new(0));
        let temp_calls = Arc::new(AtomicUsize::new(0));
        let (wf_c, temp_c) = (wf_calls.clone(), temp_calls.clone());
        let probe: Probe = Arc::new(move |p: &Path| {
            if p == Path::new("temp-vol") {
                let n = temp_c.fetch_add(1, Ordering::SeqCst) as u64 + 1;
                return Some((n, 100));
            }
            if wf_c.fetch_add(1, Ordering::SeqCst) == 0 {
                Some((5, 9))
            } else {
                std::thread::sleep(Duration::from_secs(5));
                Some((6, 9))
            }
        });
        let watch = DiskWatch::new();
        let mut sampler = DiskSampler::new(watch.clone()).with_probe(probe, Duration::from_millis(200));
        let volumes = [(Volume::Temp, PathBuf::from("temp-vol")), (Volume::Watchfolder, PathBuf::from("wf-vol"))];

        sampler.sample(&volumes).await;
        assert_eq!(watch.latest(Volume::Watchfolder), Some((5, 9)));
        assert_eq!(watch.latest(Volume::Temp), Some((1, 100)));

        // The share hangs now: the sample ends at its limit, the old figure stays.
        let started = std::time::Instant::now();
        sampler.sample(&volumes).await;
        assert!(started.elapsed() < Duration::from_millis(1500), "the sample waited {:?}", started.elapsed());
        assert_eq!(watch.latest(Volume::Watchfolder), Some((5, 9)));
        assert_eq!(watch.latest(Volume::Temp), Some((2, 100)), "temp was read again");
        let read = std::time::Instant::now();
        let _ = watch.latest(Volume::Watchfolder);
        assert!(read.elapsed() < Duration::from_millis(50), "a reader waited {:?}", read.elapsed());
        assert_eq!(wf_calls.load(Ordering::SeqCst), 2);

        // The hung probe is waited on again, never started a second time.
        sampler.sample(&volumes).await;
        assert_eq!(wf_calls.load(Ordering::SeqCst), 2, "a second probe of the hung share was started");
        assert_eq!(temp_calls.load(Ordering::SeqCst), 3);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_volume_no_longer_listed_is_forgotten() {
        let calls = Arc::new(std::sync::Mutex::new(Vec::<PathBuf>::new()));
        let seen = calls.clone();
        let probe: Probe = Arc::new(move |p: &Path| {
            seen.lock().unwrap().push(p.to_path_buf());
            if p == Path::new("old-wf") {
                std::thread::sleep(Duration::from_secs(1));
                return Some((1, 9));
            }
            Some((p.as_os_str().len() as u64, 100))
        });
        let watch = DiskWatch::new();
        let mut sampler = DiskSampler::new(watch.clone()).with_probe(probe, Duration::from_millis(100));

        sampler.sample(&[(Volume::Temp, "t".into()), (Volume::Archive, "arch".into())]).await;
        assert_eq!(watch.latest(Volume::Archive), Some((4, 100)));
        // The archive was switched off, or now conflicts with the watchfolder.
        sampler.sample(&[(Volume::Temp, "t".into())]).await;
        assert_eq!(watch.latest(Volume::Archive), None, "an archive no longer sampled kept its figure");
        assert_eq!(watch.latest(Volume::Temp), Some((1, 100)));

        // The watchfolder hangs, then the panel changes it: the new path is asked,
        // not the old path's hung probe waited on.
        sampler.sample(&[(Volume::Watchfolder, "old-wf".into())]).await;
        assert_eq!(watch.latest(Volume::Watchfolder), None);
        sampler.sample(&[(Volume::Watchfolder, "new-wf".into())]).await;
        assert_eq!(watch.latest(Volume::Watchfolder), Some((6, 100)));
        assert_eq!(calls.lock().unwrap().iter().filter(|p| *p == Path::new("new-wf")).count(), 1);
    }
}
