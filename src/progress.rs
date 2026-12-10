//! What a round has left to transfer (theca/computer#5, wiki: Sync executor):
//! the files whose content moves, with their bytes, counted from the plan
//! before the executor runs, and followed as `theca-client` reports. Only
//! counters in memory here: the engine writes them to the state a second at a
//! time (`engine::transferring`), so a transfer never waits on SQLite.

use std::collections::HashSet;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

use chrono::Utc;

use crate::local::Scan;
use crate::plan::{Action, Plan};

/// A pair's transfers at one moment, as the `progress` table holds them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub struct Counts {
    pub files: u64,
    pub bytes: u64,
    pub files_done: u64,
    pub bytes_done: u64,
    /// Milliseconds since the epoch: when the round began transferring.
    pub started_at: i64,
}

impl Counts {
    /// Files not done yet (never below 0: a file that grew, or one dropped
    /// from the plan, can leave more done than planned).
    pub fn files_left(&self) -> u64 {
        self.files.saturating_sub(self.files_done)
    }

    /// Bytes not done yet, likewise.
    pub fn bytes_left(&self) -> u64 {
        self.bytes.saturating_sub(self.bytes_done)
    }
}

/// The counters of one round's transfers.
#[derive(Debug)]
pub struct Tally {
    files: AtomicU64,
    bytes: AtomicU64,
    files_done: AtomicU64,
    bytes_done: AtomicU64,
    started_at: i64,
}

impl Tally {
    /// What `plan` transfers: its uploads and merges (the scan's size: what
    /// is on disk), its downloads (the server's); `None` when nothing moves.
    /// Placeholders, moves, folders and trashing are metadata, never counted.
    pub fn planned(plan: &Plan, scan: &Scan) -> Option<Self> {
        let (mut files, mut bytes) = (0_u64, 0_u64);
        let mut uploads: HashSet<&[String]> = HashSet::new();
        for action in &plan.actions {
            match action {
                Action::Upload { path, .. } | Action::Merge { path, .. } => {
                    uploads.insert(path);
                }
                Action::Download { state, .. } => {
                    files += 1;
                    bytes = bytes.saturating_add(u64::try_from(state.size).unwrap_or_default());
                }
                _ => {}
            }
        }
        // Sizes come from the server and the disk: sums that can't wrap.
        for item in &scan.items {
            if uploads.contains(item.path.as_slice()) {
                files += 1;
                bytes = bytes.saturating_add(u64::try_from(item.size).unwrap_or_default());
            }
        }
        (files > 0).then(|| Self {
            files: AtomicU64::new(files),
            bytes: AtomicU64::new(bytes),
            files_done: AtomicU64::new(0),
            bytes_done: AtomicU64::new(0),
            started_at: Utc::now().timestamp_millis(),
        })
    }

    pub fn counts(&self) -> Counts {
        Counts {
            files: self.files.load(Relaxed),
            bytes: self.bytes.load(Relaxed),
            files_done: self.files_done.load(Relaxed),
            bytes_done: self.bytes_done.load(Relaxed),
            started_at: self.started_at,
        }
    }

    /// `bytes` more went through: what `theca-client` reports, as the
    /// difference from its last report.
    pub fn add_bytes(&self, bytes: u64) {
        self.bytes_done.fetch_add(bytes, Relaxed);
    }

    /// A planned file that waits for the next round (still being written):
    /// no longer left to transfer in this one.
    pub fn dropped(&self, bytes: u64) {
        let less = |n: &AtomicU64, by: u64| {
            let _ = n.fetch_update(Relaxed, Relaxed, |v| Some(v.saturating_sub(by)));
        };
        less(&self.files, 1);
        less(&self.bytes, bytes);
    }

    /// `files` more are done.
    pub fn add_files(&self, files: u64) {
        self.files_done.fetch_add(files, Relaxed);
    }

    /// A file is recorded.
    pub fn file_done(&self) {
        self.add_files(1);
    }
}

/// One `theca-client` transfer engine's reports to a round's tally: each is
/// the engine's own running total, so only what it adds since the last one
/// counts.
pub struct Seen<'a> {
    tally: Option<&'a Tally>,
    bytes: u64,
    files: u64,
}

impl<'a> Seen<'a> {
    pub fn new(tally: Option<&'a Tally>) -> Self {
        Self {
            tally,
            bytes: 0,
            files: 0,
        }
    }

    /// The engine has moved `total` bytes in all (sent and skipped, or
    /// written and skipped).
    pub fn reached(&mut self, total: u64) {
        if let Some(tally) = self.tally {
            tally.add_bytes(total.saturating_sub(self.bytes));
        }
        self.bytes = self.bytes.max(total);
    }

    /// The engine has finished `total` files in all (a download's count: its
    /// files land together in one batch, the executor sees them after it).
    pub fn files(&mut self, total: u64) {
        if let Some(tally) = self.tally {
            tally.add_files(total.saturating_sub(self.files));
        }
        self.files = self.files.max(total);
    }
}

/// A stretch this long (milliseconds) is worth telling the user about.
pub const LONG: i64 = 60_000;

/// A stretch of syncing, from the first round that transfers to the moment
/// nothing syncs any more: what the app tells the user when it was long and
/// everything it synced is up to date. Kept in memory, by the app only; a
/// quit midway tells nothing.
#[derive(Debug, Default)]
pub struct Stretch {
    /// When (milliseconds since the epoch) its first round was seen.
    started: Option<i64>,
    /// Each round's last counts, by pair and when it began (a pair runs
    /// several rounds in a stretch), with the library's name.
    rounds: std::collections::BTreeMap<(i64, i64), (String, Counts)>,
}

impl Stretch {
    /// A round of `pair` says where it stands. `library`, the library's
    /// name, is asked for only the first time a round is seen (it costs a
    /// look in the state, and a round says where it stands four times a
    /// second).
    pub fn record(
        &mut self,
        now: i64,
        pair: i64,
        library: impl FnOnce() -> String,
        counts: Counts,
    ) {
        use std::collections::btree_map::Entry;
        self.started.get_or_insert(now);
        match self.rounds.entry((pair, counts.started_at)) {
            Entry::Occupied(mut round) => round.get_mut().1 = counts,
            Entry::Vacant(round) => {
                round.insert((library(), counts));
            }
        }
    }

    /// Nothing syncs any more: the stretch ends, and says what it did if it
    /// was long, and every pair that took part is up to date now
    /// (`up_to_date`: a stopped, paused or offline one isn't), and something
    /// was transferred. The next `record` begins another.
    pub fn finish(&mut self, now: i64, up_to_date: impl Fn(i64) -> bool) -> Option<String> {
        let started = self.started.take()?;
        let rounds = std::mem::take(&mut self.rounds);
        if now - started < LONG || rounds.keys().any(|(pair, _)| !up_to_date(*pair)) {
            return None;
        }
        let total = |of: fn(&Counts) -> u64| {
            rounds
                .values()
                .fold(0_u64, |sum, (_, c)| sum.saturating_add(of(c)))
        };
        let (files, bytes) = (total(|c| c.files_done), total(|c| c.bytes_done));
        if files == 0 {
            return None;
        }
        let libraries: std::collections::BTreeMap<i64, &str> = rounds
            .iter()
            .map(|((pair, _), (library, _))| (*pair, library.as_str()))
            .collect();
        let synced = format!(
            "{}, {} synced",
            crate::engine::plural(files as usize, "file"),
            crate::size(i64::try_from(bytes).unwrap_or(i64::MAX)),
        );
        Some(match libraries.values().next() {
            Some(library) if libraries.len() == 1 => format!("{library} is up to date: {synced}"),
            _ => format!("{} libraries are up to date: {synced}", libraries.len()),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MIB: u64 = 1024 * 1024;

    /// A round that began at `started`, with `done` of its files and bytes.
    fn round(started: i64, files_done: u64, bytes_done: u64) -> Counts {
        Counts {
            files: files_done + 5,
            bytes: bytes_done + 5 * MIB,
            files_done,
            bytes_done,
            started_at: started,
        }
    }

    /// A stretch of a minute or more, every pair up to date: one text, with what
    /// the rounds' last counts add up to.
    #[test]
    fn a_long_sync_that_ends_up_to_date_is_told_once() {
        let mut stretch = Stretch::default();
        stretch.record(1_000, 1, || "Photos".into(), round(1_000, 10, 10 * MIB));
        stretch.record(
            40_000,
            1,
            || "Photos".into(),
            round(1_000, 1204, 3 * 1024 * MIB),
        );
        assert_eq!(
            stretch.finish(61_000, |_| true).as_deref(),
            Some("Photos is up to date: 1204 files, 3.0 GiB synced")
        );
        // It ended: the next call has no stretch.
        assert_eq!(stretch.finish(200_000, |_| true), None);
    }

    /// Under a minute is nothing to tell; a minute is.
    #[test]
    fn a_short_sync_is_not_told() {
        let told = |end| {
            let mut stretch = Stretch::default();
            stretch.record(1_000, 1, || "Photos".into(), round(1_000, 3, MIB));
            stretch.finish(end, |_| true)
        };
        assert_eq!(told(1_000 + LONG - 1), None);
        assert!(told(1_000 + LONG).is_some());
    }

    /// A pair that took part and isn't up to date (stopped, paused, offline),
    /// or no round at all: nothing to tell.
    #[test]
    fn a_stretch_that_never_got_up_to_date_is_not_told() {
        let mut stretch = Stretch::default();
        stretch.record(0, 1, || "Photos".into(), round(0, 3, MIB));
        stretch.record(0, 2, || "Docs".into(), round(0, 3, MIB));
        assert_eq!(stretch.finish(LONG, |pair| pair != 2), None);
        assert_eq!(Stretch::default().finish(LONG, |_| true), None);
    }

    /// Several libraries, and a library's several rounds, are one text.
    #[test]
    fn several_libraries_are_told_together() {
        let mut stretch = Stretch::default();
        stretch.record(0, 1, || "Photos".into(), round(0, 100, 20 * MIB));
        stretch.record(20_000, 1, || "Photos".into(), round(20_000, 50, 10 * MIB));
        stretch.record(30_000, 2, || "Docs".into(), round(30_000, 1, 2 * MIB));
        assert_eq!(
            stretch.finish(LONG, |_| true).as_deref(),
            Some("2 libraries are up to date: 151 files, 32 MiB synced")
        );
        // A single file: singular.
        stretch.record(0, 3, || "Notes".into(), round(0, 1, 2 * MIB));
        assert_eq!(
            stretch.finish(LONG, |_| true).as_deref(),
            Some("Notes is up to date: 1 file, 2.0 MiB synced")
        );
    }

    /// A round says where it stands four times a second: its library's name
    /// is looked up the first time only, and the last counts are kept.
    #[test]
    fn a_rounds_name_is_asked_once() {
        let asked = std::cell::Cell::new(0);
        let name = || {
            asked.set(asked.get() + 1);
            "Photos".to_owned()
        };
        let mut stretch = Stretch::default();
        for done in [1, 2, 3] {
            stretch.record(0, 1, name, round(0, done, MIB));
        }
        assert_eq!(asked.get(), 1);
        assert_eq!(
            stretch.finish(LONG, |_| true).as_deref(),
            Some("Photos is up to date: 3 files, 1.0 MiB synced")
        );
    }

    /// A transfer engine reports its own running totals, bytes and files:
    /// the tally takes what each adds to the last one, and a total that goes
    /// back (a retried chunk) takes nothing away.
    #[test]
    fn a_transfer_engines_running_totals_count_only_what_they_add() {
        let tally = Tally {
            files: AtomicU64::new(5),
            bytes: AtomicU64::new(1000),
            files_done: AtomicU64::new(0),
            bytes_done: AtomicU64::new(0),
            started_at: 0,
        };
        let mut seen = Seen::new(Some(&tally));
        for (bytes, files) in [(100, 0), (250, 1), (200, 1), (250, 3)] {
            seen.reached(bytes);
            seen.files(files);
        }
        let counts = tally.counts();
        assert_eq!((counts.bytes_done, counts.files_done), (250, 3));
        // Another engine of the same round adds to it.
        let mut other = Seen::new(Some(&tally));
        other.reached(50);
        other.files(1);
        let counts = tally.counts();
        assert_eq!((counts.bytes_done, counts.files_done), (300, 4));
    }

    /// More done than planned (a file grew, one was dropped from the plan)
    /// is nothing left, never a negative or a wrapped number.
    #[test]
    fn what_is_left_is_never_below_nothing() {
        let more_than_planned = Counts {
            files: 2,
            bytes: 10,
            files_done: 3,
            bytes_done: 40,
            started_at: 0,
        };
        assert_eq!(
            (
                more_than_planned.files_left(),
                more_than_planned.bytes_left()
            ),
            (0, 0)
        );
        let planned = Counts {
            files_done: 1,
            bytes_done: 4,
            ..more_than_planned
        };
        assert_eq!((planned.files_left(), planned.bytes_left()), (1, 6));
    }
}
