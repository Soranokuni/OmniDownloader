//! P23.5: the videos an article's own text embeds, by the site's public
//! WordPress interface, for a job whose page gave no video of the story. Read
//! once a run, and used in two places:
//!
//! - The browser saw only videos outside the article: a video it saw that the
//!   text names too is marked as in the article ([`confirm`]), nothing else, and
//!   the usual way judges what was seen.
//! - The usual way ended without a video: the text's own are taken
//!   ([`take_articles_video`]), by the rules of a sniffed one. When that fails too,
//!   the page's own failure goes on as if nobody had asked (the nightly yt-dlp, the
//!   second look, the repair ladder); the text's failure is retried when only it can
//!   pass, and is what the job says at the end when the page's says less ([`Failure`]).

use super::*;
use omni_broadcast::pipeline::RunOutcome;
use omni_browser::sniffer::{DiscoveredMedia, StreamMeta};

/// How taking a text's video failed: its code and readable cause.
pub(super) type Failure = (ErrorCode, String);

/// What taking the text's video came to.
pub(super) enum Taken {
    /// The job ended, was cancelled or is no longer ours: nothing more to do.
    Stop,
    /// There was none to take.
    Nothing,
    /// The job's result: delivered, or made and waiting for the watchfolder.
    Done(Result<RunOutcome>),
    Failed(Failure),
}

/// Whether the interface may be asked for the article's videos after this sniff:
/// for a web page the browser found no video of the story on. A video outside the
/// article, in another story's card or only linked is none; one whose place is not known may be.
/// Not when no browser was free (the page is read again later), for a photo, or when the page
/// led to a video platform.
pub(super) fn asks_wordpress(url: &str, media: &Result<DiscoveredMedia>, final_url: Option<&str>) -> bool {
    use omni_broadcast::downloader::{is_direct_media, is_video_platform, landed_on_platform};
    if !url.starts_with("http") || is_video_platform(url) || is_direct_media(url) || omni_core::locker::is_locker(url) || landed_on_platform(final_url) {
        return false;
    }
    match media {
        Ok(m) => m.all_streams.iter().all(|u| {
            m.meta.get(u).is_some_and(|x| x.link || x.elsewhere || x.contextual || x.in_article == Some(false))
        }),
        Err(e) => !browsers_busy(e) && !matches!(e.downcast_ref(), Some(omni_browser::BrowserError::IsPhoto(_))),
    }
}

/// Whether the usual way ended without a video to take: a download that failed. Not one that
/// was made and waits for the watchfolder or the disk, is too long, still live, or not to be
/// fetched at all.
pub(super) fn found_no_video(result: &Result<RunOutcome>) -> bool {
    use ErrorCode::*;
    result.as_ref().is_err_and(|e| {
        matches!(
            classify_pipeline_error(e),
            NoStreamFound
                | UnsupportedUrl
                | Http403
                | LoginRequired
                | GeoBlocked
                | PrivateOrRemoved
                | PageNotFound
                | Network
                | RateLimited
                | DownloadTimeout
                | ExtractTimeout
                | PipelineFailed
                | DrmProtected
        )
    })
}

/// The number of a Vimeo video, for `vimeo.com/N`, `/N/hash` and `player.vimeo.com/video/N`. Kept
/// here: the shared keys are stored, and would no longer match what is stored under them.
fn vimeo_number(url: &str) -> Option<&str> {
    let rest = url.split_once("://")?.1;
    let rest = rest.strip_prefix("player.vimeo.com/video/").or_else(|| rest.trim_start_matches("www.").strip_prefix("vimeo.com/"))?;
    let number = rest.split(['/', '?', '#']).next()?;
    (!number.is_empty() && number.bytes().all(|b| b.is_ascii_digit())).then_some(number)
}

pub(super) fn same_video(a: &str, b: &str) -> bool {
    use omni_core::site_videos::video_key;
    omni_broadcast::same_video::same_address(a, b).is_some()
        || video_key(a) == video_key(b)
        || vimeo_number(a).is_some_and(|n| vimeo_number(b) == Some(n))
}

/// Ask the site's interface; the article's headline is kept as the link's title when there is none
/// yet (P23.2). `None`: the job was cancelled meanwhile.
pub(super) async fn read_text(repo: &Repository, env: &dyn repair::Env, job_id: i64, url: &str, cancel: &CancellationToken) -> Option<Vec<String>> {
    match until_cancelled(cancel, env.article_videos(url)).await {
        Some(Ok(found)) => {
            let article = found.unwrap_or_default();
            // The page itself may have shown its robot check to the title's lookup too.
            keep_source_title(repo, job_id, url, &omni_email::mail::html_to_text(&article.title));
            Some(article.videos.into_iter().map(|v| v.url).collect())
        }
        Some(Err(e)) => {
            info!("Job #{job_id}: the site's WordPress interface was no help: {e:#}");
            Some(Vec::new())
        }
        None => {
            info!("Job #{job_id}: cancelled while the site's WordPress interface was asked");
            None
        }
    }
}

/// Mark what the text names too among `pool` (what the browser saw, without the site's
/// furniture) as in the article; how many. One in a card of another article (P21.5) stays that
/// article's. Nothing is added, removed or moved.
pub(super) fn confirm(seen: &mut DiscoveredMedia, pool: &[String], named: &[String]) -> usize {
    let own = seen.meta.iter_mut().filter(|(u, m)| !m.elsewhere && pool.contains(u) && named.iter().any(|n| same_video(n, u)));
    own.map(|(_, m)| m.in_article = Some(true)).count()
}

/// Whether the text's failure says more than the page's own.
pub(super) fn says_little(page: ErrorCode) -> bool {
    matches!(page, ErrorCode::NoStreamFound | ErrorCode::UnsupportedUrl | ErrorCode::PipelineFailed | ErrorCode::NoVideoOnPage)
}

/// The videos queued as this job's siblings, by this attempt or an earlier one.
fn siblings_of(repo: &Repository, job_id: i64) -> Result<Vec<String>> {
    Ok(omni_broadcast::article::queued_children(&repo.jobs_with_children(job_id)?, job_id))
}

/// After the text's first video failed: what the page's own failure still leads to never takes a
/// video that a sibling holds, which would air twice. The repair ladder is told of them
/// (`not_for_repair`), and yt-dlp's own attempt is repeated (under the name the job has now) only
/// when it cannot be one of them.
pub(super) fn leave_siblings_alone(
    repo: &Repository,
    job_id: i64,
    page: &str,
    own: Option<nightly_rung::OwnAttempt>,
    not_for_repair: &mut Vec<String>,
) -> Result<Option<nightly_rung::OwnAttempt>> {
    let queued = siblings_of(repo, job_id)?;
    let safe = |url: &str| queued.is_empty() || (url != page && !queued.iter().any(|q| same_video(q, url)));
    let own = match (own.filter(|o| safe(&o.job.url)), repo.get_job(job_id)?) {
        (Some(mut own), Some(row)) => {
            (own.job.index_str, own.job.slug) = (row.index_str, row.slug);
            Some(own)
        }
        _ => None,
    };
    not_for_repair.extend(queued);
    Ok(own)
}

pub(super) struct Take<'a> {
    pub(super) repo: &'a Repository,
    pub(super) engine: &'a Arc<BroadcastEngine>,
    pub(super) owner: &'a str,
    pub(super) url: &'a str,
    /// The page as the browser read it; none when it saw a robot check instead.
    pub(super) snapshot: Option<&'a omni_browser::PageSnapshot>,
    pub(super) egress_allow: &'a omni_core::net::CidrSet,
    pub(super) cancel: &'a CancellationToken,
}

/// Take the first video of `named` that plays; the others become siblings or offers. What is the
/// site's furniture among them joins `furniture_urls`, for the repair ladder.
pub(super) async fn take_articles_video(
    take: &Take<'_>,
    job: &omni_core::models::Job,
    named: Vec<String>,
    furniture_urls: &mut Vec<String>,
) -> Result<Taken> {
    let Take { repo, engine, owner, url, cancel, .. } = *take;
    let job_id = job.id;
    if named.is_empty() {
        info!("Job #{job_id}: the site's WordPress interface names no video of the article");
        return Ok(Taken::Nothing);
    }
    if !still_ours(repo, job_id, owner) {
        warn!("Job #{job_id}: no longer ours; not taking the article's video");
        return Ok(Taken::Stop);
    }
    let event = format!("The article's text names {} video(s) (the site's public WordPress interface)", named.len());
    note_event(repo, job_id, "INFO", Some(JobStage::Extract), &event);

    let screen = site_memory::screen_sniff(repo, url, take.snapshot, &named, false, |_| false);
    furniture_urls.extend(screen.furniture.iter().map(|f| f.url.clone()));
    let pool = match egress::screen_candidates(screen.pool, take.egress_allow).await {
        egress::Screened::Kept { urls, dropped, unreadable } => {
            if let Err(e) = egress::record_dropped_hosts(repo, job_id, &dropped, unreadable) {
                warn!("Job #{job_id}: the dropped streams could not be recorded: {e:#}");
            }
            urls
        }
        egress::Screened::AllInternal { dropped } => {
            egress::end_job_internal_hosts(repo, job_id, owner, &dropped)?;
            return Ok(Taken::Stop);
        }
    };
    let probes = omni_broadcast::downloader::ProbeCache::new();
    let streams = without_videoless_posts(repo, engine, &probes, job_id, &pool, cancel).await;
    if cancel.is_cancelled() {
        return Ok(Taken::Stop);
    }
    // Asked now: the usual way may have queued some since the job began.
    let queued = siblings_of(repo, job_id)?;
    let (mut streams, _) = omni_broadcast::article::remaining_after_queued(&streams, &queued);
    streams.retain(|u| !queued.iter().any(|q| same_video(q, u)));
    let user_agent = omni_browser::browser::current_user_agent();
    let cands = omni_broadcast::downloader::sniffed_cands(&streams, |_| false);
    let probe_cache = &probes;
    let choice = omni_broadcast::downloader::choose_primary(&cands, omni_broadcast::downloader::MAX_LIVE_PROBES, |u| async move {
        tokio::select! {
            p = engine.probe_candidate(probe_cache, job_id, &u, Some(url), Some(user_agent), None) => p,
            _ = cancel.cancelled() => omni_broadcast::downloader::Probe::Unknown,
        }
    })
    .await;
    if cancel.is_cancelled() {
        return Ok(Taken::Stop);
    }
    use omni_broadcast::downloader::Choice;
    let (primary, live, dead) = match choice {
        Choice::Primary { url, live, dead } => (url, live, dead),
        none => {
            omni_broadcast::article::offer_site_wide(repo, job, &screen.furniture);
            let code = match none {
                Choice::AllLive { .. } => ErrorCode::LiveStream,
                Choice::AllDead { code, .. } => code,
                _ => return Ok(Taken::Nothing),
            };
            let cause = format!("Every video the article's text names is live or gone ({})", code.as_str());
            note_event(repo, job_id, "ERROR", Some(JobStage::Extract), &cause);
            return Ok(Taken::Failed((code, cause)));
        }
    };
    for l in &live {
        note_event(repo, job_id, "INFO", Some(JobStage::Extract), &format!("Live stream skipped: {l}"));
    }
    for d in &dead {
        note_event(repo, job_id, "WARN", Some(JobStage::Extract), &format!("Video that is gone skipped: {d}"));
    }
    streams.retain(|u| !live.contains(u) && !dead.contains(u));

    info!("Job #{job_id}: taking {}", omni_core::cookies::host_and_path(&primary));
    note_event(repo, job_id, "INFO", Some(JobStage::Extract), &format!("Video of the article's text: {primary}"));
    let in_text = StreamMeta { in_article: Some(true), embedded: true, ..Default::default() };
    let look = DiscoveredMedia {
        primary_stream: primary.clone(),
        all_streams: streams.clone(),
        meta: streams.iter().map(|u| (u.clone(), in_text)).collect(),
        user_agent: user_agent.to_string(),
        referer: url.to_string(),
        cookies: None,
        frame_of: Default::default(),
        players: Default::default(),
    };
    let mut job = job.clone();
    // The usual way may have queued siblings and renamed the job since.
    if let Some(row) = repo.get_job(job_id)? {
        (job.index_str, job.slug) = (row.index_str, row.slug);
    }
    let facts = article_facts(engine, &probes, &job, &primary, &streams, PageLook::of(&look), cancel).await;
    if cancel.is_cancelled() || !still_ours(repo, job_id, owner) {
        warn!("Job #{job_id}: no longer ours; not queuing the article's other videos");
        return Ok(Taken::Stop);
    }
    omni_broadcast::article::queue_article_siblings(repo, owner, &mut job, &primary, &streams, &facts);
    omni_broadcast::article::offer_site_wide(repo, &job, &screen.furniture);
    if !repo.set_stage(job_id, owner, JobStage::Download)? {
        warn!("Job #{job_id}: no longer ours; not downloading the article's video");
        return Ok(Taken::Stop);
    }
    let before = job.extraction_method.clone();
    mark_extraction(repo, job_id, owner, Some("wordpress"));
    job.url = primary;
    let deliver = omni_broadcast::pipeline::DeliveryMode::Deliver;
    let result = engine.process_job_mode(job, owner, Some(url), Some(user_agent), None, Some(cancel.clone()), deliver).await;
    if result.is_err() && cancel.is_cancelled() {
        warn!("Job #{job_id}: cancelled while the article's video was downloaded");
        return Ok(Taken::Stop);
    }
    let failure = match &result {
        Err(e) if !lost_lease(&result) && classify_pipeline_error(e) != ErrorCode::DeliveryFailed => (classify_pipeline_error(e), readable_cause(e)),
        _ => return Ok(Taken::Done(result)),
    };
    mark_extraction(repo, job_id, owner, before.as_deref());
    let event = format!("The video of the article's text could not be taken ({})", failure.0.as_str());
    note_event(repo, job_id, "WARN", Some(JobStage::Download), &event);
    Ok(Taken::Failed(failure))
}
