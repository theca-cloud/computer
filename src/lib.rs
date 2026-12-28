//! The Theca sync client: local folders kept identical to libraries, both
//! ways (wiki: Sync client; ADR 0004).

#![cfg_attr(not(test), deny(clippy::print_stdout, clippy::print_stderr))]

#[cfg(feature = "gui")]
pub mod autostart;
pub mod drive;
pub mod engine;
pub mod errors;
pub mod exec;
#[cfg(feature = "gui")]
pub mod gui;
pub mod keychain;
pub mod local;
pub mod logs;
pub mod ops;
pub mod plan;
pub mod progress;
#[cfg(windows)]
pub mod service;
pub mod state;
pub mod stats;
pub mod update;

/// The CLI's exit codes besides 0, success. Indications only: what 1.x
/// promises is 0 or not (`USING.md` lists them).
pub mod exit {
    pub const ERROR: u8 = 1;
    /// Invalid arguments: clap's own.
    pub const USAGE: u8 = 2;
    /// `status`: a pair isn't syncing (stopped, or its account's engine on an
    /// error).
    pub const NOT_SYNCING: u8 = 3;
    /// An account is signed out, or its app password is gone from the
    /// keychain: log in again.
    pub const SIGNED_OUT: u8 = 4;
    pub const ALL: [u8; 4] = [ERROR, USAGE, NOT_SYNCING, SIGNED_OUT];
}

/// `1.2 MiB`: as the app and the web app show sizes.
pub fn size(bytes: i64) -> String {
    const UNITS: [&str; 6] = ["B", "KiB", "MiB", "GiB", "TiB", "PiB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 || value >= 10.0 {
        format!("{value:.0} {}", UNITS[unit])
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

/// Aborts the process at a named point when `THECA_CRASH_AT` names it
/// (`downloaded`, or `downloaded#2` for its second time): the crash tests'
/// `kill -9` (tests/crash.rs). Nothing without the `crash-points` feature.
#[inline]
pub fn crash_point(name: &str) {
    #[cfg(feature = "crash-points")]
    if let Ok(at) = std::env::var("THECA_CRASH_AT") {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static HITS: AtomicUsize = AtomicUsize::new(0);
        let (point, nth) = at
            .split_once('#')
            .map_or((at.as_str(), 1), |(p, n)| (p, n.parse().unwrap_or(1)));
        if point == name && HITS.fetch_add(1, Ordering::SeqCst) + 1 == nth {
            std::process::abort();
        }
    }
    let _ = name;
}

/// The engine runs alone on a state: the app and `theca run` both take this
/// lock, for as long as they run (ADR 0004). Named after the state's whole
/// file name (`state.sqlite.lock`): two states never share one.
pub fn lock(state: &std::path::Path) -> std::io::Result<std::fs::File> {
    let mut name = state.file_name().unwrap_or_default().to_owned();
    name.push(".lock");
    let lock = std::fs::File::create(state.with_file_name(name))?;
    match lock.try_lock() {
        Ok(()) => Ok(lock),
        // WouldBlock, told from the file that can't be made and from a
        // filesystem that can't lock: the app says a service holds the state
        // only for this one (gui.rs).
        Err(std::fs::TryLockError::WouldBlock) => Err(std::io::Error::new(
            std::io::ErrorKind::WouldBlock,
            "theca is already running on this state (the app, or `theca run`)",
        )),
        Err(std::fs::TryLockError::Error(e)) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    /// Each state has its own lock (`a.db` and `a.sqlite` shared `a.lock`),
    /// and a state named like a lock isn't truncated by taking it.
    #[test]
    fn a_lock_per_state() {
        let dir = tempfile::tempdir().unwrap();
        let _a = super::lock(&dir.path().join("a.db")).unwrap();
        assert!(super::lock(&dir.path().join("a.sqlite")).is_ok());
        let state = dir.path().join("x.lock");
        std::fs::write(&state, b"state").unwrap();
        let _x = super::lock(&state).unwrap();
        assert_eq!(std::fs::read(&state).unwrap(), b"state");
    }

    /// A state another process holds is `WouldBlock`; a lock file that can't
    /// be made is not: the app says "`theca run` is syncing this state" for
    /// the first only.
    #[test]
    fn a_held_state_is_told_from_a_lock_that_cant_be_made() {
        use std::io::ErrorKind;
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("state.sqlite");
        let _held = super::lock(&state).unwrap();
        let held = super::lock(&state).unwrap_err();
        assert_eq!(held.kind(), ErrorKind::WouldBlock, "{held}");
        assert!(held.to_string().contains("already running"), "{held}");
        // No folder to make the lock file in.
        let missing = super::lock(&dir.path().join("none/state.sqlite")).unwrap_err();
        assert_ne!(missing.kind(), ErrorKind::WouldBlock, "{missing}");
    }
}
