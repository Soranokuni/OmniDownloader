//! A long video through `run_job` (P23.3): found, waiting for the desk, and
//! made from the kept file once decided. The engine's longest source is 3 s, so
//! a 6 s film is long. A site on the loopback and the real tools; skipped with
//! a visible warning where `bin\` is missing.

use super::article_videos_tests::{clip, loopback, site, tools};
use super::*;
use std::path::PathBuf;

use omni_core::clip::{clip_dir, ClipDecision, Cut};
use omni_core::config::{ClipConfig, LiveClip};
use omni_core::models::{Job, NewJob};
use omni_core::repository::{RunAgain, DEFAULT_DEDUP_WINDOW_HOURS};

const OWNER: &str = "w1";
const SLUG: &str = "1_SEED_LONG";

struct Rig {
    _dir: tempfile::TempDir,
    root: PathBuf,
    bin: PathBuf,
    repo: Repository,
    health: HealthState,
    url: String,
}

async fn rig() -> Option<Rig> {
    let bin = tools(false)?;
    let ytdl = omni_core::dependencies::ytdl_exe_in(&bin);
    if !bin.join("bmxtranswrap.exe").is_file() || !ytdl.is_file() {
        eprintln!("WARNING: skipping the long-video job test -- no bmxtranswrap or yt-dlp in bin/");
        return None;
    }
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_path_buf();
    omni_browser::adblock::UnifiedAdBlocker::init(root.join("adblock"));
    std::fs::create_dir_all(root.join("watch")).unwrap();
    let port = site(vec![("/v/film.mp4", clip(&bin, &root, 6).await)]).await;
    let repo = Repository::new(root.join("omni.db")).unwrap();
    Some(Rig { _dir: dir, root, bin, repo, health: HealthState::new(), url: format!("http://127.0.0.1:{port}/v/film.mp4") })
}

impl Rig {
    /// The daemon's engine, with other tools where a test needs one to fail.
    fn engine(&self, ytdl: Option<&str>) -> Arc<BroadcastEngine> {
        let ytdl = ytdl.map_or_else(|| omni_core::dependencies::ytdl_exe_in(&self.bin), |n| self.root.join(n));
        Arc::new(
            BroadcastEngine::new(self.repo.clone(), ytdl, self.bin.join("ffmpeg.exe"), self.bin.join("ffprobe.exe"), self.bin.join("bmxtranswrap.exe"), self.root.join("temp"), self.root.join("watch"))
                .with_max_source_secs(3.0)
                .with_second_route(true)
                .with_archive(Some(omni_core::archive::ArchiveSettings::new(self.root.join("archive"), 14)))
                .with_clip_gate(LiveClip::new(ClipConfig { ask_over_mins: 180 })),
        )
    }

    fn queue(&self) -> i64 {
        self.repo.enqueue(&NewJob::new(&self.url, SLUG, "SEED"), DEFAULT_DEDUP_WINDOW_HOURS).unwrap().job_id()
    }

    async fn work(&self, id: i64, engine: Arc<BroadcastEngine>) -> Job {
        assert!(self.repo.lease_job_by_id(id, OWNER, 600).unwrap());
        let job = self.repo.get_job(id).unwrap().unwrap();
        let ctx = repair::RepairCtx {
            repo: self.repo.clone(),
            cfg: repair::RepairCfg {
                mode: omni_core::config::RepairMode::Off,
                live: None,
                budget: Duration::from_secs(5),
                hold_hours: 24,
                held_max_bytes: 20 << 30,
                auto_deliver_after_approvals: 5,
                auto_approve: true,
                llm: repair::LlmCfg::default(),
                egress_allow: loopback(),
            },
            env: Arc::new(repair::RealEnv::new(engine.clone(), self.bin.join("ffprobe.exe"), self.root.join("no-yt-dlp.exe"), self.bin.join("ffmpeg.exe"))),
        };
        let canary = Arc::new(canary::CanaryEnv::new(self.repo.clone(), self.health.clone(), self.root.join("bin"), "stable".into()));
        run_job(&self.repo, &engine, OWNER, job, CancellationToken::new(), &self.root.join("evidence"), &ctx, &self.health, &canary).await.unwrap();
        self.repo.get_job(id).unwrap().unwrap()
    }

    fn events(&self, id: i64) -> Vec<String> {
        self.repo.get_job_events(id, 500).unwrap().into_iter().map(|e| e.message).collect()
    }

    fn kept(&self, id: i64) -> bool {
        clip_dir(&self.root.join("temp"), id).join("source.mp4").is_file()
    }

    async fn on_air_secs(&self) -> Vec<f64> {
        let mut out = Vec::new();
        for e in std::fs::read_dir(self.root.join("watch")).unwrap() {
            out.push(omni_broadcast::probe::probe(&self.bin.join("ffprobe.exe"), &e.unwrap().path()).await.unwrap().duration_secs);
        }
        out
    }
}

fn piece(in_ms: i64, out_ms: i64) -> ClipDecision {
    ClipDecision::Piece(Cut::new(in_ms, out_ms, 3000).unwrap())
}

/// Downloaded once, it waits; a delivery that fails leaves it in review with its
/// file; the retry makes the chosen piece with no download at all.
#[tokio::test]
async fn a_long_video_waits_and_its_piece_is_made_from_the_kept_file() {
    let Some(r) = rig().await else { return };
    let id = r.queue();
    let job = r.work(id, r.engine(None)).await;
    let events = r.events(id);
    assert_eq!((job.status, job.error_code.as_deref()), (JobStatus::RequiresReview, Some("LONG_VIDEO")), "{events:?}");
    assert_eq!((job.clip_state.as_deref(), job.clip_source.as_deref()), (Some("wait"), Some("source.mp4")));
    assert!((job.source_secs.unwrap() - 6.0).abs() < 0.2);
    assert_eq!((job.first_error_code.as_deref(), job.attempts), (None, 1));
    assert!(r.kept(id) && r.on_air_secs().await.is_empty());
    assert!(!events.iter().any(|e| e.contains("nightly") || e.contains("second route")), "something more was tried: {events:?}");

    // No yt-dlp from here on, and first a delivery the watchfolder refuses.
    let full: Vec<PathBuf> = (1..=999).map(|n| r.root.join("watch").join(if n == 1 { format!("{SLUG}.mxf") } else { format!("{SLUG}_{n}.mxf") })).collect();
    full.iter().for_each(|f| std::fs::write(f, b"on air").unwrap());
    assert!(r.repo.decide_clip(id, piece(1000, 3000), "anna").unwrap());
    let job = r.work(id, r.engine(Some("none.exe"))).await;
    full.iter().for_each(|f| std::fs::remove_file(f).unwrap());
    assert_eq!((job.status, job.clip_state.as_deref()), (JobStatus::RequiresReview, Some("cut")));
    assert_ne!(job.error_code.as_deref(), Some("LONG_VIDEO"));
    assert!(r.kept(id), "a failed run took the kept file");

    assert_eq!(r.repo.retry_job_outcome(id, None).unwrap(), RunAgain::Queued);
    let job = r.work(id, r.engine(Some("none.exe"))).await;
    assert_eq!(job.status, JobStatus::Completed, "{:?}", r.events(id));
    assert!(job.clip_state.as_deref() == Some("cut") && job.duration_secs == 2.0 && job.video_secs() > 5.0);
    assert_eq!(r.on_air_secs().await, [2.0]);
    assert!(!clip_dir(&r.root.join("temp"), id).exists());
}

/// The kept file went (three days, a full disk): the choice is cut from a new download.
#[tokio::test]
async fn without_the_kept_file_the_job_downloads_and_still_cuts() {
    let Some(r) = rig().await else { return };
    let id = r.queue();
    r.work(id, r.engine(None)).await;
    std::fs::remove_dir_all(clip_dir(&r.root.join("temp"), id)).unwrap();
    assert!(r.repo.decide_clip(id, piece(4000, 6000), "anna").unwrap());
    let job = r.work(id, r.engine(None)).await;
    assert_eq!(job.status, JobStatus::Completed, "{:?}", r.events(id));
    assert_eq!(r.on_air_secs().await, [2.0]);

    // The same choice with nothing to download it with: nothing is delivered whole or in part.
    let other = r.repo.enqueue(&NewJob::new(format!("{}?b", r.url), "2_SEED_LONG", "SEED"), 0).unwrap().job_id();
    r.work(other, r.engine(None)).await;
    std::fs::remove_dir_all(clip_dir(&r.root.join("temp"), other)).unwrap();
    assert!(r.repo.decide_clip(other, piece(0, 2000), "anna").unwrap());
    assert_ne!(r.work(other, r.engine(Some("none.exe"))).await.status, JobStatus::Completed);
    assert_eq!(r.on_air_secs().await.len(), 1);
}

/// A crash between the move and the row: the job, back in the queue, runs from
/// its link again and its new file replaces the orphan.
#[tokio::test]
async fn a_run_cut_before_the_row_was_written_starts_over() {
    let Some(r) = rig().await else { return };
    let id = r.queue();
    let orphan = clip_dir(&r.root.join("temp"), id);
    std::fs::create_dir_all(&orphan).unwrap();
    std::fs::write(orphan.join("source.webm"), b"half").unwrap();
    let job = r.work(id, r.engine(None)).await;
    assert_eq!(job.clip_state.as_deref(), Some("wait"), "{:?}", r.events(id));
    assert!(r.kept(id) && !orphan.join("source.webm").exists());
}

/// The kept file cannot be read: it goes, and the job downloads the video again
/// by itself, once, and makes the piece that was chosen.
#[tokio::test]
async fn a_kept_file_that_is_no_good_is_downloaded_again() {
    let Some(r) = rig().await else { return };
    let id = r.queue();
    r.work(id, r.engine(None)).await;
    std::fs::write(clip_dir(&r.root.join("temp"), id).join("source.mp4"), b"not a video").unwrap();
    assert!(r.repo.decide_clip(id, piece(1000, 3000), "anna").unwrap());
    let job = r.work(id, r.engine(None)).await;
    assert_eq!((job.status, job.clip_state.as_deref(), job.clip_source.as_deref()), (JobStatus::Pending, Some("cut"), None), "{:?}", r.events(id));
    assert!(!r.kept(id) && r.on_air_secs().await.is_empty());
    let job = r.work(id, r.engine(None)).await;
    assert_eq!(job.status, JobStatus::Completed, "{:?}", r.events(id));
    assert_eq!(r.on_air_secs().await, [2.0]);
}

/// The watchfolder is away when the piece is ready: delivered later, it still
/// leaves the full source in the archive and nothing in the clip folder.
#[tokio::test]
async fn a_piece_that_waited_for_the_watchfolder_archives_its_full_source() {
    let Some(r) = rig().await else { return };
    let id = r.queue();
    r.work(id, r.engine(None)).await;
    let film = std::fs::metadata(clip_dir(&r.root.join("temp"), id).join("source.mp4")).unwrap().len();
    let watch = r.root.join("watch");
    std::fs::remove_dir_all(&watch).unwrap();
    std::fs::write(&watch, b"not a folder").unwrap();
    assert!(r.repo.decide_clip(id, piece(1000, 3000), "anna").unwrap());
    let job = r.work(id, r.engine(Some("none.exe"))).await;
    assert!(job.status == JobStatus::Pending && job.delivery_wait && r.kept(id), "{:?}", r.events(id));

    std::fs::remove_file(&watch).unwrap();
    std::fs::create_dir(&watch).unwrap();
    // The 30 s back-off is over.
    rusqlite::Connection::open(r.root.join("omni.db")).unwrap().execute("UPDATE queue SET not_before = NULL", []).unwrap();
    let job = r.work(id, r.engine(Some("none.exe"))).await;
    assert_eq!(job.status, JobStatus::Completed, "{:?}", r.events(id));
    let archived = r.repo.archived_source(id).unwrap().expect("the source is not in the archive");
    assert_eq!(std::fs::metadata(archived).unwrap().len(), film, "not the full source");
    assert!(!clip_dir(&r.root.join("temp"), id).exists());
}
