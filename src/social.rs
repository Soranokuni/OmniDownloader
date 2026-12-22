//! A post's words from Instagram, Facebook and TikTok, for the name of its
//! video (P23.2): yt-dlp asked for the metadata alone, with the site's stored
//! cookies as a download has them. `omni_email::link_titles` decides which
//! links get here, how many at once and for how long. A name is worth no
//! wait: nothing is asked while yt-dlp is being updated, or while a download
//! holds or waits for the platform's turn. Nothing of a post is logged.

use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use omni_broadcast::downloader::Downloader;
use omni_broadcast::pipeline::BroadcastEngine;
use omni_core::repository::Repository;
use omni_core::update_gate::UpdateGate;
use omni_email::link_titles::{RawPost, SocialLookup, SOCIAL_TIMEOUT};

pub(crate) struct YtDlpPosts {
    pub(crate) engine: Arc<BroadcastEngine>,
    pub(crate) repo: Repository,
    /// The workers' gate: no yt-dlp runs while its files are swapped.
    pub(crate) gate: UpdateGate,
    pub(crate) ytdl: PathBuf,
    pub(crate) ffmpeg: PathBuf,
    /// The install's temp directory: a cookie jar is written under it for one run.
    pub(crate) temp: PathBuf,
}

impl std::fmt::Debug for YtDlpPosts {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("YtDlpPosts")
    }
}

#[async_trait]
impl SocialLookup for YtDlpPosts {
    async fn post(&self, url: &str) -> Option<RawPost> {
        // Held until the run has ended, or was dropped at the time limit.
        let _pass = self.gate.try_enter()?;
        let jar = omni_broadcast::cookie_file::for_urls(&self.repo, &[url], &self.temp, true);
        let asked = Downloader::new(&self.ytdl, Some(&self.ffmpeg), &self.engine.pacer())
            .resolving_live_in(self.engine.ytdl_live_bin())
            .with_cookie_jar(jar.as_ref())
            .only_if_free()
            .probe_info(url, SOCIAL_TIMEOUT)
            .await;
        drop(jar);
        match asked {
            Ok(info) => Some(RawPost { title: info.title, description: info.description, author: info.uploader }),
            Err(e) => {
                let code = omni_broadcast::errors::classify_download_error(&e);
                tracing::debug!("{}: no words from the post ({})", omni_core::urlnorm::site_for_log(url), code.as_str());
                None
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    const REEL: &str = "https://www.instagram.com/reel/EXAMPLE1/";

    /// The lookup with `ytdl` as its yt-dlp and a stored jar for the site.
    fn rig(dir: &std::path::Path, ytdl: PathBuf) -> YtDlpPosts {
        let p = |n: &str| dir.join(n);
        let repo = Repository::new(p("omni.db")).unwrap();
        let jar = omni_core::cookies::parse_netscape("instagram.com", ".instagram.com\tTRUE\t/\tTRUE\t0\tn\tvalue-123456\n").unwrap();
        repo.put_cookie_jar("instagram.com", &jar, "admin", chrono::Utc::now()).unwrap();
        let engine = BroadcastEngine::new(repo.clone(), ytdl.clone(), p("f.exe"), p("p.exe"), p("b.exe"), p("temp"), p("watch"));
        YtDlpPosts { engine: Arc::new(engine), repo, gate: UpdateGate::new(), ytdl, ffmpeg: p("f.exe"), temp: p("temp") }
    }

    /// The jar is on disk only for the run, also when yt-dlp cannot start.
    #[tokio::test]
    async fn a_failed_lookup_is_nothing_and_leaves_no_cookie_file() {
        let dir = tempfile::tempdir().unwrap();
        let posts = rig(dir.path(), dir.path().join("y.exe"));
        assert!(posts.post(REEL).await.is_none());
        let left = std::fs::read_dir(posts.temp.join("cookies")).expect("the jar was written for the run").count();
        assert_eq!(left, 0);
        assert_eq!(posts.gate.active(), 0);
        assert_eq!(format!("{posts:?}"), "YtDlpPosts");
    }

    /// Fix round 1: yt-dlp is not started while it is being updated, and an
    /// update waits for a lookup that runs. The tool is a script that writes a
    /// file and takes a moment. Negative controls: no `try_enter` → "started"
    /// in the pause; `let _ =` for the pass → the update does not wait.
    #[cfg(windows)]
    #[tokio::test]
    async fn a_lookup_and_a_yt_dlp_update_keep_out_of_each_others_way() {
        let dir = tempfile::tempdir().unwrap();
        let (tool, started, ended) = (dir.path().join("fake-yt-dlp.cmd"), dir.path().join("started"), dir.path().join("ended"));
        let ping = omni_core::paths::system_tool("ping.exe").unwrap();
        std::fs::write(
            &tool,
            format!("@echo off\r\necho x>\"{}\"\r\n\"{}\" -n 3 127.0.0.1 >nul\r\necho x>\"{}\"\r\nexit /b 1\r\n", started.display(), ping.display(), ended.display()),
        )
        .unwrap();
        let posts = Arc::new(rig(dir.path(), tool));

        assert!(posts.gate.pause_and_drain(Duration::ZERO).await);
        assert!(posts.post(REEL).await.is_none());
        assert!(!started.exists(), "yt-dlp was started during its update");
        assert!(!posts.temp.join("cookies").exists(), "nothing was prepared either");
        posts.gate.resume();

        let running = tokio::spawn({
            let posts = posts.clone();
            async move { posts.post(REEL).await.is_none() }
        });
        for _ in 0..500 {
            if started.exists() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(started.exists(), "the tool runs");
        assert!(posts.gate.pause_and_drain(Duration::from_secs(20)).await);
        assert!(ended.exists(), "the update went on under a running yt-dlp");
        assert!(running.await.unwrap());
    }

    /// Fix round 1: a lookup does not queue behind a download.
    #[tokio::test]
    async fn a_lookup_is_skipped_while_a_download_has_the_platform() {
        let dir = tempfile::tempdir().unwrap();
        let posts = rig(dir.path(), dir.path().join("y.exe"));
        let pacer = posts.engine.pacer();
        let _turn = pacer.acquire("instagram", &Default::default()).await.unwrap();
        let asked = tokio::time::timeout(Duration::from_secs(5), posts.post(REEL)).await;
        assert!(asked.expect("it waited for the turn").is_none());
    }
}
