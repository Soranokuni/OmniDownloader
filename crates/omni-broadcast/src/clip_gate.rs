//! A long video is not made until the desk chose the whole or a piece of it
//! (P23.3): what a probed source is, given the job's choice so far.

use anyhow::Result;
use omni_core::clip::{Cut, CUT, WHOLE};
use omni_core::models::Job;

use crate::probe::SourceProbe;

/// How far the length of a file downloaded again may lie from the one the
/// desk chose from, in seconds: further, it is another video.
const SAME_VIDEO_SECS: f64 = 2.0;

/// Why the desk is asked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Why {
    /// Over the limit, and nobody chose yet.
    Long,
    /// The chosen piece ends after this file does.
    Shorter,
    /// The choice was made for a file of another length.
    OtherLength,
    /// A piece was chosen of a file that is gone, and the new one does not say its length.
    UnknownLength,
}

/// A run that ended because the desk must choose. A success that delivered
/// nothing: the worker parks the job, nothing else is tried for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClipWait {
    /// The kept file's name in the job's clip folder; `None`: not kept there.
    pub source: Option<String>,
    /// The picture's length, in milliseconds: where a piece can end.
    pub source_ms: i64,
    pub why: Why,
}

impl ClipWait {
    pub fn source_secs(&self) -> f64 {
        self.source_ms as f64 / 1000.0
    }

    /// The job's history line, and what its card says.
    pub fn message(&self) -> String {
        let secs = self.source_ms / 1000;
        let long = if secs >= 120 { format!("{} min", (secs + 30) / 60) } else { format!("{secs} s") };
        match self.why {
            Why::Long => format!("The video is {long} long; the desk chooses the whole or a piece"),
            Why::Shorter => format!("The video downloaded now is {long} long and ends before the chosen piece; the desk chooses again"),
            Why::OtherLength => format!("The link now gives a video of another length ({long}); the desk chooses again"),
            Why::UnknownLength => "The video was downloaded again and does not say how long it is; the desk chooses again".to_string(),
        }
    }
}

/// What to do with a probed source.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Gate {
    Whole,
    Piece(Cut),
    Ask(Why),
}

fn known(secs: f64) -> bool {
    secs.is_finite() && secs > 0.0
}

fn over_the_limit(secs: f64, ask_over_mins: Option<u32>, max_secs: f64) -> bool {
    ask_over_mins.is_some_and(|m| m > 0 && (secs > f64::from(m) * 60.0 || secs > max_secs))
}

fn another_length(job: &Job, secs: f64) -> bool {
    job.source_secs.is_some_and(|chosen| (secs - chosen).abs() > SAME_VIDEO_SECS)
}

/// Judge `probe` for `job`. `same_file`: the source is the very file the desk
/// chose from (the kept one, an attachment); a choice is never applied to a
/// download of another length. `ask_over_mins`: the limit, `None` where nobody
/// is asked (the engine's gate is off, or the file is held for a person
/// anyway). A choice already made holds in every case: when a piece was chosen
/// the whole is never made. An error is SOURCE_TOO_LONG. A length ffprobe
/// cannot tell is judged by [`judge_made`] once the file is made.
pub fn judge(job: &Job, probe: &SourceProbe, same_file: bool, ask_over_mins: Option<u32>, max_secs: f64) -> Result<Gate> {
    let is_known = known(probe.duration_secs);
    let decided = matches!(job.clip_state.as_deref(), Some(CUT | WHOLE));
    if decided && !same_file && is_known && another_length(job, probe.picture_secs()) {
        return Ok(Gate::Ask(Why::OtherLength));
    }
    // The desk knows a length ffprobe does not: that of the file made before it was asked.
    let chosen_from = job.source_secs.filter(|s| decided && known(*s));
    let secs = if is_known { probe.duration_secs } else { chosen_from.unwrap_or(probe.duration_secs) };
    match job.clip_state.as_deref() {
        Some(CUT) => {
            let ends = (job.clip_in_ms.unwrap_or(-1), job.clip_out_ms.unwrap_or(-1));
            let Ok(cut) = Cut::new(ends.0, ends.1, (max_secs * 1000.0) as i64) else {
                return Ok(Gate::Ask(Why::Long));
            };
            let end = match (is_known, chosen_from) {
                (true, _) => probe.picture_secs(),
                (false, Some(_)) if !same_file => return Ok(Gate::Ask(Why::UnknownLength)),
                (false, Some(s)) => s,
                // No length to hold it against: the encode fails if the file ends before the piece does.
                (false, None) => return Ok(Gate::Piece(cut)),
            };
            return Ok(cut.within(end).map_or(Gate::Ask(Why::Shorter), Gate::Piece));
        }
        Some(WHOLE) => {}
        _ if is_known && over_the_limit(secs, ask_over_mins, max_secs) => return Ok(Gate::Ask(Why::Long)),
        _ => {}
    }
    crate::probe::check_source_length_against(secs, max_secs)?;
    Ok(Gate::Whole)
}

/// The same question for a whole file of `made_secs`, made from a source that
/// did not say its length, before anything of it is delivered.
pub fn judge_made(job: &Job, made_secs: f64, same_file: bool, ask_over_mins: Option<u32>, max_secs: f64) -> Option<Why> {
    if job.clip_state.as_deref() == Some(WHOLE) {
        return (!same_file && another_length(job, made_secs)).then_some(Why::OtherLength);
    }
    over_the_limit(made_secs, ask_over_mins, max_secs).then_some(Why::Long)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::errors::ErrorCode;
    use crate::probe::{ScanType, VideoStream};

    const MAX: f64 = crate::probe::MAX_SOURCE_SECONDS;

    fn probe(secs: f64, picture: Option<f64>) -> SourceProbe {
        SourceProbe {
            duration_secs: secs,
            size_bytes: 1,
            video: VideoStream {
                index: 0,
                codec: "h264".into(),
                width: 1280,
                height: 720,
                fps: 25.0,
                scan: ScanType::Progressive,
                pix_fmt: Some("yuv420p".into()),
                duration_secs: picture,
            },
            audio: None,
            audio_stream_count: 0,
            container: "mov,mp4".into(),
            start_secs: Some(0.0),
            first_video_index: Some(0),
        }
    }

    fn job(state: Option<&str>, piece: Option<(i64, i64)>) -> Job {
        let dir = tempfile::tempdir().unwrap();
        let repo = omni_core::repository::Repository::new(dir.path().join("omni.db")).unwrap();
        let id = repo.enqueue(&omni_core::models::NewJob::new("https://site.example/v", "1_SEED_X", "SEED"), 0).unwrap().job_id();
        let mut job = repo.get_job(id).unwrap().unwrap();
        job.clip_state = state.map(str::to_string);
        (job.clip_in_ms, job.clip_out_ms) = piece.unzip();
        job
    }

    fn at(job: &Job, secs: f64, ask: Option<u32>) -> Result<Gate> {
        judge(job, &probe(secs, None), true, ask, MAX)
    }

    #[test]
    fn only_a_known_length_over_the_limit_is_asked_about() {
        let new = job(None, None);
        let ask = Gate::Ask(Why::Long);
        for (secs, limit, want) in [
            (1799.0, Some(30), Gate::Whole),
            (1800.0, Some(30), Gate::Whole),
            (1800.04, Some(30), ask),
            (MAX + 0.5, Some(180), ask),
            (20_000.0, Some(180), ask),
            (0.0, Some(30), Gate::Whole),
            (f64::NAN, Some(30), Gate::Whole),
            (5000.0, Some(0), Gate::Whole),
            (5000.0, None, Gate::Whole),
        ] {
            assert_eq!(at(&new, secs, limit).unwrap(), want, "{secs} s, limit {limit:?}");
        }
        // Still waiting for the choice: asked again, never made.
        assert_eq!(at(&job(Some("wait"), None), 5000.0, Some(30)).unwrap(), ask);
        // With nobody to ask, over 3 hours is refused as before.
        for limit in [Some(0), None] {
            let e = at(&new, 20_000.0, limit).unwrap_err();
            assert!(format!("{e:#}").contains(ErrorCode::SourceTooLong.as_str()));
        }
    }

    #[test]
    fn a_choice_holds_whatever_the_gate_says() {
        for ask in [Some(30), Some(0), None] {
            assert_eq!(at(&job(Some("whole"), None), 5000.0, ask).unwrap(), Gate::Whole);
            assert!(at(&job(Some("whole"), None), 20_000.0, ask).is_err(), "the whole over 3 h");
            let cut = Cut::new(12_000_000, 12_060_000, 10_800_000).unwrap();
            let j = job(Some("cut"), Some((12_000_000, 12_060_000)));
            assert_eq!(at(&j, 20_000.0, ask).unwrap(), Gate::Piece(cut), "a piece of a video over 3 h");
            assert_eq!(at(&j, 0.0, ask).unwrap(), Gate::Piece(cut), "a length nobody knows");
            assert_eq!(at(&j, 12_050.0, ask).unwrap(), Gate::Ask(Why::Shorter));
            // A row without its times is never made whole.
            assert_eq!(at(&job(Some("cut"), None), 60.0, ask).unwrap(), Gate::Ask(Why::Long));
        }
    }

    #[test]
    fn a_piece_ends_where_the_picture_ends() {
        let j = job(Some("cut"), Some((2000, 10_000)));
        let gate = |picture| judge(&j, &probe(12.0, Some(picture)), true, None, MAX).unwrap();
        assert_eq!(gate(9.5), Gate::Piece(Cut::new(2000, 9480, 100_000).unwrap()), "half a second short: to the end");
        assert_eq!(gate(8.9), Gate::Ask(Why::Shorter));
    }

    #[test]
    fn the_message_says_the_length() {
        let wait = |ms, why| ClipWait { source: None, source_ms: ms, why }.message();
        assert_eq!(wait(2_820_000, Why::Long), "The video is 47 min long; the desk chooses the whole or a piece");
        assert!(wait(4_000, Why::Long).starts_with("The video is 4 s long"));
        assert!(wait(2_820_000, Why::Shorter).contains("ends before the chosen piece"));
    }

    /// A choice is for the file it was made from: a new download of another
    /// length, longer or shorter, is asked about.
    #[test]
    fn a_choice_is_never_applied_to_a_video_of_another_length() {
        let other = Gate::Ask(Why::OtherLength);
        for (state, piece) in [("whole", None), ("cut", Some((60_000, 120_000)))] {
            let mut j = job(Some(state), piece);
            j.source_secs = Some(2820.0);
            let gate = |secs: f64, same| judge(&j, &probe(secs, None), same, Some(30), MAX).unwrap();
            for secs in [2822.1, 5000.0, 2817.9, 600.0] {
                assert_eq!(gate(secs, false), other, "{state} of 2820 s, now {secs} s");
            }
            for secs in [2818.0, 2820.0, 2822.0] {
                assert!(!matches!(gate(secs, false), Gate::Ask(_)), "{state}, {secs} s");
            }
            assert!(!matches!(gate(2830.0, true), Gate::Ask(_)), "{state}: the very file chosen from");
        }
    }

    /// Without a length in the file, the one known from the first run counts.
    #[test]
    fn a_source_that_does_not_say_its_length() {
        let mut j = job(Some("cut"), Some((2000, 12_000)));
        j.source_secs = Some(11.5);
        let gate = |j: &Job, same| judge(j, &probe(0.0, None), same, Some(30), MAX).unwrap();
        assert_eq!(gate(&j, true), Gate::Piece(Cut::new(2000, 11_480, 100_000).unwrap()));
        assert_eq!(gate(&j, false), Gate::Ask(Why::UnknownLength));
        j.source_secs = Some(8.0);
        assert_eq!(gate(&j, true), Gate::Ask(Why::Shorter));

        let mut whole = job(Some("whole"), None);
        whole.source_secs = Some(2820.0);
        assert_eq!(gate(&whole, true), Gate::Whole);
        let made = |j: &Job, secs, same, ask| judge_made(j, secs, same, ask, MAX);
        assert_eq!(made(&whole, 5000.0, true, Some(30)), None, "decided: never asked again");
        assert_eq!(made(&whole, 2820.5, false, Some(30)), None);
        assert_eq!(made(&whole, 5000.0, false, Some(30)), Some(Why::OtherLength));
        let new = job(None, None);
        assert_eq!((made(&new, 1800.0, false, Some(30)), made(&new, 1801.0, false, Some(30))), (None, Some(Why::Long)));
        assert_eq!((made(&new, 5000.0, false, Some(0)), made(&new, 5000.0, false, None)), (None, None));
    }
}
