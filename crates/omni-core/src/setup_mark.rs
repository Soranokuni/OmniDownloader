//! The mark Setup holds while it works on an installation (P17.2b).
//!
//! A service that fails is started again by Windows (1 min, 1 min, then every
//! 5 min). Setup stops the service, replaces its executable and configuration,
//! and starts it again; a restart Windows fires in between would map the
//! executable Setup is replacing or run the half-written configuration. So
//! Setup holds `<root>\.setup-running` open while it works, and the service
//! declines to start while the file is held.
//!
//! Liveness is the open handle, never the file's existence: the handle is
//! opened with delete-on-close, so Windows removes the file when Setup ends,
//! even when Setup is killed; a file left behind (a power cut) is [`Mark::Stale`]
//! and never a reason not to start.
//!
//! Why a file and not a named mutex: the install root is writable only by
//! administrators (the installer locks it), so neither the service account nor
//! a user can plant or hold the mark; a mutex name could be squatted.
//!
//! The mark is never opened through a link, and never truncated. Uninstall
//! holds it in the registered executable's folder, which on an old
//! installation may be writable by others, and Setup runs elevated: a link
//! planted as `.setup-running` is opened as the link itself
//! (`FILE_FLAG_OPEN_REPARSE_POINT`), so delete-on-close removes the link and
//! never its target, and nothing is written into whatever it points at (the
//! content of the mark is irrelevant).
//!
//! A held mark counts only while it is fresh: last written at most
//! [`MAX_HELD_AGE`] ago. A file left by a power cut inherits the root's ACL
//! (users may read), so any local user could open it exclusively and make it
//! look held for ever; a user cannot refresh its time without write access to
//! the root. `hold` sets the time to now through its own handle (metadata
//! only, never content; with a planted link, the link's own time), so a
//! leftover Setup takes over is fresh; if that fails, `hold` still succeeds
//! and the hold-off is simply not in force for that run. The time is the
//! local clock's: a clock set far back keeps a fresh mark fresh for longer
//! (harmless, Setup releases it), one set far forward makes it stale at once
//! (the service starts: fail-open, harmless).

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

/// How long a held mark counts as Setup's (P17.2b round 3): longer than any
/// Setup run takes between its stop and its start.
pub const MAX_HELD_AGE: Duration = Duration::from_secs(30 * 60);

/// Whether a mark last written at `modified` is fresh at `now`. A time in the
/// future (a clock set back) counts as fresh.
fn fresh(modified: SystemTime, now: SystemTime) -> bool {
    now.duration_since(modified).map_or(true, |age| age <= MAX_HELD_AGE)
}

/// The mark's name in the install root.
pub const FILE_NAME: &str = ".setup-running";

/// The mark's path in `root`.
pub fn path(root: &Path) -> PathBuf {
    root.join(FILE_NAME)
}

/// What [`look`] found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mark {
    /// No mark: nobody is working on the installation.
    Absent,
    /// Setup holds the mark now.
    Held,
    /// A mark nobody holds (a Setup that was killed before the file went, a
    /// power cut), or one that could not be checked. Never a reason not to start.
    Stale,
}

/// The mark, held while this value lives. Dropping it closes the handle, and
/// Windows deletes the file.
#[derive(Debug)]
pub struct SetupMark {
    _file: std::fs::File,
    path: PathBuf,
}

impl SetupMark {
    /// Where the mark is.
    pub fn path(&self) -> &Path {
        &self.path
    }
}

#[cfg(windows)]
mod imp {
    use super::*;
    use std::os::windows::fs::OpenOptionsExt;

    const GENERIC_READ: u32 = 0x8000_0000;
    const GENERIC_WRITE: u32 = 0x4000_0000;
    const DELETE: u32 = 0x0001_0000;
    const FILE_SHARE_READ: u32 = 0x0000_0001;
    const FILE_FLAG_DELETE_ON_CLOSE: u32 = 0x0400_0000;
    const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    const ERROR_SHARING_VIOLATION: i32 = 32;

    pub(super) fn hold(root: &Path) -> std::io::Result<SetupMark> {
        let path = super::path(root);
        // Others may read its metadata, never open it exclusively; delete-on-
        // close needs DELETE access, and makes Windows remove the file when the
        // handle closes, also when this process is killed. A link is opened as
        // itself; `create` without `truncate` opens an existing file as it is.
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .access_mode(GENERIC_READ | GENERIC_WRITE | DELETE)
            .share_mode(FILE_SHARE_READ)
            .custom_flags(FILE_FLAG_DELETE_ON_CLOSE | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(&path)?;
        // A leftover taken over is made fresh; best effort (see the module doc).
        let _ = file.set_modified(SystemTime::now());
        Ok(SetupMark { _file: file, path })
    }

    pub(super) fn look(root: &Path) -> Mark {
        let path = super::path(root);
        // Read access only: the service account may read the root, never write it.
        match std::fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(&path)
        {
            Ok(_) => Mark::Stale,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Mark::Absent,
            // Held, and fresh: read without opening the file (the link's own time for a link).
            Err(e) if e.raw_os_error() == Some(ERROR_SHARING_VIOLATION) => {
                match std::fs::symlink_metadata(&path).and_then(|m| m.modified()) {
                    Ok(modified) if super::fresh(modified, SystemTime::now()) => Mark::Held,
                    _ => Mark::Stale,
                }
            }
            Err(_) => Mark::Stale,
        }
    }
}

#[cfg(not(windows))]
mod imp {
    use super::*;

    pub(super) fn hold(root: &Path) -> std::io::Result<SetupMark> {
        let path = super::path(root);
        let file = std::fs::OpenOptions::new().read(true).write(true).create(true).truncate(false).open(&path)?;
        let _ = file.set_modified(SystemTime::now());
        Ok(SetupMark { _file: file, path })
    }

    pub(super) fn look(_root: &Path) -> Mark {
        let _ = super::fresh;
        Mark::Absent
    }
}

/// Create (or take over a leftover) `<root>\.setup-running` and hold it open
/// for the life of the returned value.
pub fn hold(root: &Path) -> std::io::Result<SetupMark> {
    imp::hold(root)
}

/// Whether Setup holds the mark in `root`. Needs read access only.
pub fn look(root: &Path) -> Mark {
    imp::look(root)
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn a_held_mark_is_held_and_gone_once_released() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(look(dir.path()), Mark::Absent, "no file");

        let mark = hold(dir.path()).unwrap();
        assert_eq!(mark.path(), path(dir.path()));
        assert_eq!(look(dir.path()), Mark::Held, "held by this process");
        // A second Setup's hold over a held mark is refused, never shared.
        assert!(hold(dir.path()).is_err());
        drop(mark);
        assert_eq!(look(dir.path()), Mark::Absent, "delete-on-close removed it");
        assert!(!path(dir.path()).exists());
    }

    #[test]
    fn a_leftover_file_nobody_holds_is_stale_and_can_be_held_again() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(path(dir.path()), b"").unwrap();
        assert_eq!(look(dir.path()), Mark::Stale, "a power cut's leftover never blocks a start");

        let mark = hold(dir.path()).expect("a leftover is taken over");
        assert_eq!(look(dir.path()), Mark::Held);
        drop(mark);
        assert_eq!(look(dir.path()), Mark::Absent);
    }

    /// A link planted as the mark: held and let go as the link itself, its
    /// target neither written nor removed. Creating a file symlink needs a
    /// privilege (or Developer Mode); without it the test says so and passes.
    #[test]
    fn a_link_planted_as_the_mark_is_held_as_the_link_and_its_target_is_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let victim = dir.path().join("victim.txt");
        std::fs::write(&victim, b"keep me").unwrap();
        if let Err(e) = std::os::windows::fs::symlink_file(&victim, path(dir.path())) {
            eprintln!("WARNING: no file symlink can be created here ({e}); the link case is not tested");
            return;
        }
        let mark = hold(dir.path()).expect("the link itself is held");
        assert_eq!(look(dir.path()), Mark::Held);
        drop(mark);
        assert!(std::fs::symlink_metadata(path(dir.path())).is_err(), "the link went with the handle");
        assert_eq!(std::fs::read(&victim).unwrap(), b"keep me", "the target is neither truncated nor removed");
    }

    /// P17.2b round 3: a leftover a local user holds open cannot keep the
    /// service down for longer than [`MAX_HELD_AGE`]; Setup's own hold is fresh,
    /// also over an old leftover.
    #[test]
    fn only_a_fresh_held_mark_counts_as_held() {
        let back = || SystemTime::now() - MAX_HELD_AGE - Duration::from_secs(60);
        let dir = tempfile::tempdir().unwrap();
        let mark = hold(dir.path()).unwrap();
        assert_eq!(look(dir.path()), Mark::Held, "held and fresh");
        mark._file.set_modified(back()).unwrap();
        assert_eq!(look(dir.path()), Mark::Stale, "held, but last written 31 minutes ago");
        drop(mark);

        // An old leftover, taken over by Setup: fresh again.
        std::fs::write(path(dir.path()), b"").unwrap();
        std::fs::OpenOptions::new().write(true).open(path(dir.path())).unwrap().set_modified(back()).unwrap();
        let mark = hold(dir.path()).unwrap();
        assert_eq!(look(dir.path()), Mark::Held, "a leftover taken over is fresh");
        drop(mark);

        // A time in the future (a clock set back) counts as fresh.
        assert!(fresh(SystemTime::now() + Duration::from_secs(3600), SystemTime::now()));
    }

    #[test]
    fn a_missing_root_is_absent() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(look(&dir.path().join("not-there")), Mark::Absent);
    }
}
