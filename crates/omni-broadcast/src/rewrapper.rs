//! SMPTE RDD9 OP1a re-wrap with bmxtranswrap (plan P1.3, P1.7).
//!
//! ffmpeg's MXF muxer produces a file most tools accept; Dalet Galaxy wants
//! RDD9 OP1a specifically, with the timecode rate declared. bmxtranswrap
//! rewraps the essence without re-encoding, so this stage is fast and lossless —
//! but it still needs a timeout and a process-tree kill like any other tool
//! (defect D-03).

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{anyhow, Context, Result};
use omni_core::process::{run, RunOpts, RunOutcome};
use tokio_util::sync::CancellationToken;
use tracing::info;

use crate::errors::{disk_full_text, ErrorCode};

/// The shortest limit a rewrap gets, whatever the file's size.
const REWRAP_MIN: Duration = Duration::from_secs(600);
/// Disk speed for a copy that reads and writes the same temp volume.
const REWRAP_BYTES_PER_SEC: u64 = 20_000_000;
/// Start-up and index writing on top of the copy itself.
const REWRAP_SLACK: Duration = Duration::from_secs(120);

/// How long bmxtranswrap may run on an intermediate of `intermediate_bytes`
/// (P17.14). Rewrapping copies essence rather than re-encoding, so it runs at
/// disk speed for a copy that reads and writes the same temp volume; 27 GB
/// (a 60-minute programme at 50 Mbps) → about 26 min. A flat ten minutes
/// killed such a programme every time. No upper bound: the plan sets none.
pub fn rewrap_timeout(intermediate_bytes: u64) -> Duration {
    let by_size = Duration::from_secs(intermediate_bytes / REWRAP_BYTES_PER_SEC) + REWRAP_SLACK;
    by_size.max(REWRAP_MIN)
}

/// Build the bmxtranswrap argument vector.
///
/// Pure, so the compliance tests assert the flags this process will actually
/// run (plan P0.4). RDD9 OP1a at 25 fps is what Dalet ingests; anything else is
/// rejected or mis-plays.
pub fn build_args(source_mxf: &Path, output_mxf: &Path) -> Vec<String> {
    vec![
        "-t".into(),
        "rdd9".into(),
        "--tc-rate".into(),
        "25".into(),
        "-o".into(),
        output_mxf.to_string_lossy().into_owned(),
        // The picture descriptor's primaries (P14.9). bmx writes the transfer
        // and coding equations itself but leaves the primaries out, so the
        // delivered file read "unknown" there although the bitstream says
        // BT.709. A label only: the essence is copied byte for byte.
        "--color-prim".into(),
        "bt709".into(),
        source_mxf.to_string_lossy().into_owned(),
    ]
}

/// Build the argument vector with a clip name.
///
/// `--clip` sets the MXF material package name, which Dalet shows as the asset
/// title. Without it the operator sees the filename only.
pub fn build_args_with_clip(source_mxf: &Path, output_mxf: &Path, clip: &str) -> Vec<String> {
    let mut args = build_args(source_mxf, output_mxf);
    // Insert before the trailing input path: bmxtranswrap treats the last
    // argument as the source.
    let input = args.pop().expect("build_args always ends with the source");
    args.push("--clip".into());
    args.push(clip.to_string());
    args.push(input);
    args
}

pub struct Rewrapper {
    bmxtranswrap_path: PathBuf,
    low_priority: bool,
}

impl Rewrapper {
    pub fn new<P: AsRef<Path>>(bmxtranswrap_path: P) -> Self {
        Self {
            bmxtranswrap_path: bmxtranswrap_path.as_ref().to_path_buf(),
            low_priority: false,
        }
    }

    /// Run below normal priority (P22.6, `performance.low_priority`).
    pub fn with_low_priority(mut self, on: bool) -> Self {
        self.low_priority = on;
        self
    }

    pub async fn rewrap(
        &self,
        job_id: i64,
        intermediate_mxf: &Path,
        temp_dir: &Path,
    ) -> Result<PathBuf> {
        self.rewrap_with_clip(job_id, intermediate_mxf, temp_dir, None, None)
            .await
    }

    /// Rewrap to RDD9 OP1a, optionally naming the material package.
    pub async fn rewrap_with_clip(
        &self,
        job_id: i64,
        intermediate_mxf: &Path,
        temp_dir: &Path,
        clip: Option<&str>,
        cancel: Option<CancellationToken>,
    ) -> Result<PathBuf> {
        tokio::fs::create_dir_all(temp_dir).await?;
        let final_temp_mxf = temp_dir.join(format!("{job_id}_output.mxf"));

        if final_temp_mxf.exists() {
            // A leftover from a previous attempt; bmxtranswrap will not
            // overwrite it, and a stale file here would be delivered as if new.
            let _ = tokio::fs::remove_file(&final_temp_mxf).await;
        }

        let args = match clip {
            Some(name) => build_args_with_clip(intermediate_mxf, &final_temp_mxf, name),
            None => build_args(intermediate_mxf, &final_temp_mxf),
        };

        info!("Job #{job_id}: bmxtranswrap RDD9 OP1a re-wrap");

        // A missing file gives the floor; bmxtranswrap then fails on its own.
        let bytes = tokio::fs::metadata(intermediate_mxf)
            .await
            .map(|m| m.len())
            .unwrap_or(0);
        let limit = rewrap_timeout(bytes);
        let mut opts = RunOpts::new(limit);
        if self.low_priority {
            opts = opts.below_normal_priority();
        }
        if let Some(token) = cancel {
            opts = opts.with_cancel(token);
        }

        let outcome = run(&self.bmxtranswrap_path, &args, opts)
            .await
            .with_context(|| {
                format!("Could not run bmxtranswrap at {:?}", self.bmxtranswrap_path)
            })?;

        if outcome.timed_out {
            return Err(timed_out(outcome, limit, job_id, bytes));
        }
        outcome.ok_or_err("bmxtranswrap").map_err(|e| {
            let code = rewrap_failure_code(&format!("{e:#}"));
            e.context(code.as_str())
        })?;

        if !final_temp_mxf.exists() {
            return Err(no_output(&final_temp_mxf));
        }

        Ok(final_temp_mxf)
    }
}

/// The error for a bmxtranswrap run that hit its limit: the stderr tail
/// (how far it got) under a `REWRAP_TIMEOUT:` context, which stays outermost
/// so the chain reads as that code.
fn timed_out(outcome: RunOutcome, limit: Duration, job_id: i64, bytes: u64) -> anyhow::Error {
    let what = format!(
        "{}: bmxtranswrap exceeded {} s for job #{job_id} ({:.1} GB intermediate)",
        ErrorCode::RewrapTimeout.as_str(),
        limit.as_secs(),
        bytes as f64 / 1e9
    );
    match outcome.ok_or_err("bmxtranswrap") {
        Err(e) => e.context(what),
        // Cannot happen: a timed-out run is never a success.
        Ok(_) => anyhow!("{what}"),
    }
}

/// The error for a bmxtranswrap run that exited 0 but left no file.
fn no_output(final_temp_mxf: &Path) -> anyhow::Error {
    anyhow!(
        "{}: bmxtranswrap reported success but produced no file at {final_temp_mxf:?}",
        ErrorCode::RewrapFailed.as_str()
    )
}

/// The code for a bmxtranswrap run that failed: a full disk is LOW_DISK and
/// retried later (job 68 read as "unexpected error"); anything else is a
/// failed rewrap.
fn rewrap_failure_code(text: &str) -> ErrorCode {
    if disk_full_text(text) {
        ErrorCode::LowDisk
    } else {
        ErrorCode::RewrapFailed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_rewrap_on_a_full_disk_is_low_disk_and_any_other_failure_is_a_failed_rewrap() {
        // Job 68's stderr, verbatim apart from the header ok_or_err adds.
        let job68 = "bmxtranswrap exited with code Some(1). stderr tail: ERROR: 'mxf_file->write(data, size) == size' check failed\nERROR: near bmx/src/rdd9_mxf/RDD9ContentPackage.cpp:187\nERROR: BMX exception caught\n";
        assert_eq!(rewrap_failure_code(job68), ErrorCode::LowDisk);
        assert_eq!(
            rewrap_failure_code("bmxtranswrap exited with code Some(1). stderr tail: ERROR: Failed to open file\nERROR: BMX exception caught"),
            ErrorCode::RewrapFailed
        );
        assert_eq!(rewrap_failure_code("bmxtranswrap was cancelled"), ErrorCode::RewrapFailed);
    }

    #[test]
    fn the_rewrap_limit_grows_with_the_intermediate() {
        // A 60-minute programme at 50 Mbps is about 27 GB; ten minutes was
        // not enough to copy it.
        let big = rewrap_timeout(27 << 30);
        assert!(big > Duration::from_secs(600), "27 GB got only {big:?}");
        assert_eq!(big, Duration::from_secs(28_991_029_248 / 20_000_000 + 120));
        assert_eq!(big, Duration::from_secs(1_569));
        assert_eq!(rewrap_timeout(0), Duration::from_secs(600));
        assert_eq!(rewrap_timeout(1_000_000_000), Duration::from_secs(600));
        // Where the floor ends.
        assert_eq!(rewrap_timeout(9_600_000_000), Duration::from_secs(600));
        assert_eq!(rewrap_timeout(9_620_000_000), Duration::from_secs(601));
    }

    #[test]
    fn a_rewrap_timeout_keeps_the_stderr_tail_and_its_code() {
        let o = RunOutcome {
            exit_code: None,
            success: false,
            elapsed: Duration::from_secs(1_569),
            stdout: String::new(),
            stderr_tail: "Writing frame 41000 of 90000\n".into(),
            timed_out: true,
            cancelled: false,
            stalled: false,
        };
        let text = format!("{:#}", timed_out(o, Duration::from_secs(1_569), 7, 27 << 30));
        assert!(
            text.starts_with("REWRAP_TIMEOUT: bmxtranswrap exceeded 1569 s for job #7"),
            "{text}"
        );
        assert!(text.contains("Writing frame 41000"), "the stderr tail was lost: {text}");
        assert_eq!(crate::errors::code_in_text(&text), Some(ErrorCode::RewrapTimeout));
    }

    #[test]
    fn rewrap_errors_keep_their_text_and_code() {
        let e = no_output(Path::new("C:/temp/7_output.mxf"));
        let text = format!("{e:#}");
        assert_eq!(
            text,
            "REWRAP_FAILED: bmxtranswrap reported success but produced no file at \"C:/temp/7_output.mxf\""
        );
        assert_eq!(format!("{e}"), text);
        assert_eq!(crate::errors::code_in_text(&text), Some(ErrorCode::RewrapFailed));

        // The timeout's outermost context is the whole line, as before.
        let o = RunOutcome {
            exit_code: None,
            success: false,
            elapsed: Duration::from_secs(600),
            stdout: String::new(),
            stderr_tail: "tail\n".into(),
            timed_out: true,
            cancelled: false,
            stalled: false,
        };
        let e = timed_out(o, Duration::from_secs(600), 7, 1_000_000_000);
        assert_eq!(
            format!("{e}"),
            "REWRAP_TIMEOUT: bmxtranswrap exceeded 600 s for job #7 (1.0 GB intermediate)"
        );
        assert_eq!(crate::errors::code_in_text(&format!("{e:#}")), Some(ErrorCode::RewrapTimeout));

        // No error code is spelled as a literal in this file's production code.
        let src = include_str!("rewrapper.rs");
        let prod = &src[..src.find("#[cfg(test)]").expect("tests")];
        for lit in ["\"REWRAP_FAILED", "\"REWRAP_TIMEOUT"] {
            assert!(!prod.contains(lit), "{lit} literal in rewrapper.rs");
        }
    }

    #[test]
    fn the_rewrap_limit_is_taken_from_the_file_size() {
        // Source pin: the stage asks rewrap_timeout(), not a fixed constant.
        let src = include_str!("rewrapper.rs");
        let start = src.find("pub async fn rewrap_with_clip").expect("fn");
        let rest = &src[start..];
        let end = rest.find("\nfn ").expect("next fn");
        let body = &rest[..end];
        assert!(body.contains("rewrap_timeout("), "{body}");
        assert!(!body.contains("RunOpts::new(Duration::from_secs"), "{body}");
        assert!(!body.contains("REWRAP_MIN)"), "{body}");
    }

    #[test]
    fn the_source_stays_the_final_argument_when_a_clip_name_is_added() {
        // bmxtranswrap treats the last argument as the input; putting --clip
        // after it would make the clip name the source file.
        let args = build_args_with_clip(
            Path::new("C:/temp/7_transcode.mxf"),
            Path::new("C:/temp/7_output.mxf"),
            "3_PAPADAKI_KNICKS",
        );
        assert_eq!(args.last().unwrap(), "C:/temp/7_transcode.mxf");
        let i = args.iter().position(|a| a == "--clip").expect("--clip");
        assert_eq!(args[i + 1], "3_PAPADAKI_KNICKS");
        assert!(i + 2 < args.len(), "--clip must not be the final pair");
    }
}
