//! A Linux drive's file being downloaded: the content is written straight into
//! the placeholder's own backing file, at each chunk's offset, so what has
//! landed is read while the rest arrives. The file stays marked a placeholder
//! until all of it is on the disk. Which parts are there is kept in memory
//! only: a crash leaves a placeholder, fetched again from nothing.
//!
//! What waits for a part (a read, a write-open) is a closure, run when the
//! part has landed: no thread waits.

use std::collections::{BTreeMap, HashMap};
use std::fs::File;
use std::io;
use std::ops::Range;
use std::os::unix::fs::{FileExt, MetadataExt};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use fuser::Errno;
use rustix::fs::FallocateFlags;
use theca_client::Sink;
use tokio::sync::mpsc;

use super::busy::Busy;
use super::fetch::Wish;
use super::{lock, placeholder};

/// The whole file: waited for until the download is over.
pub const WHOLE: Range<u64> = 0..u64::MAX;

type Then = Box<dyn FnOnce(Result<(), Errno>) + Send>;

/// A drive's downloads under way, by the backing file's inode number (which a
/// rename keeps).
pub type Downloads = Arc<Mutex<HashMap<u64, Arc<Download>>>>;

pub struct Download {
    /// The backing file's inode number.
    ino: u64,
    /// The placeholder's size.
    pub size: u64,
    all: Downloads,
    /// It counts as an open there: rounds and eviction leave the file.
    busy: Busy,
    wishes: mpsc::UnboundedSender<Wish>,
    inner: Mutex<Inner>,
}

struct Inner {
    /// Below the backing folder, as renamed since.
    path: PathBuf,
    landed: Landed,
    waiting: Vec<(Range<u64>, Then)>,
    cancelled: bool,
    over: Option<Result<(), Errno>>,
}

impl Download {
    /// Listed in `all` (the caller holds its lock as `listed`), and what its
    /// task hears.
    pub fn start(
        all: &Downloads,
        listed: &mut HashMap<u64, Arc<Download>>,
        busy: &Busy,
        path: PathBuf,
        ino: u64,
        size: u64,
    ) -> (Arc<Download>, mpsc::UnboundedReceiver<Wish>) {
        let (wishes, hears) = mpsc::unbounded_channel();
        busy.opened(&path);
        let download = Arc::new(Download {
            ino,
            size,
            all: all.clone(),
            busy: busy.clone(),
            wishes,
            inner: Mutex::new(Inner {
                path,
                landed: Landed::default(),
                waiting: Vec::new(),
                cancelled: false,
                over: None,
            }),
        });
        listed.insert(ino, download.clone());
        (download, hears)
    }

    /// `file` is the placeholder this download is for.
    pub fn is_for(&self, file: &File) -> bool {
        file.metadata().is_ok_and(|m| m.ino() == self.ino) && placeholder::is_marked(file)
    }

    pub fn path(&self) -> PathBuf {
        lock(&self.inner).path.clone()
    }

    /// `then` run once `part` is in the backing file (at once if it already
    /// is), or the download is over. A part that is there is read under the
    /// lock a failure drops its data with: never zeros. So `then`, for a part,
    /// only reads the file.
    pub fn when(&self, part: Range<u64>, then: impl FnOnce(Result<(), Errno>) + Send + 'static) {
        let mut inner = lock(&self.inner);
        let now = match inner.over {
            Some(result) => result,
            None if part != WHOLE && inner.landed.covers(&part) => {
                then(Ok(()));
                return;
            }
            None => {
                if part != WHOLE {
                    let _ = self.wishes.send(Wish::Want(part.clone()));
                }
                inner.waiting.push((part, Box::new(then)));
                return;
            }
        };
        drop(inner);
        then(now);
    }

    /// Nothing lands in the file any more: the caller truncates or deletes it,
    /// and `conclude`s it itself, once that is done.
    pub fn cancel(&self) {
        lock(&self.inner).cancelled = true;
        let _ = self.wishes.send(Wish::Cancel);
    }

    pub fn cancelled(&self) -> bool {
        lock(&self.inner).cancelled
    }

    /// It failed. Cancelled, its canceller says when it is over: out of the
    /// list before the file is truncated, a read would start another one, which
    /// would write the old content back.
    pub fn fail(&self) {
        self.end(Err(Errno::EIO), true);
    }

    /// Over (the first call counts): out of the list, what waited run, and
    /// given back to the rounds.
    pub fn conclude(&self, result: Result<(), Errno>) {
        self.end(result, false);
    }

    fn end(&self, result: Result<(), Errno>, unless_cancelled: bool) {
        let waiting = {
            let mut inner = lock(&self.inner);
            if inner.over.is_some() || (unless_cancelled && inner.cancelled) {
                return;
            }
            inner.over = Some(result);
            std::mem::take(&mut inner.waiting)
        };
        lock(&self.all).remove(&self.ino);
        // Run first: a write-open counts itself before this one is given back.
        for (_, then) in waiting {
            then(result);
        }
        // Under the list's lock, as a rename moves the opens and this path.
        let _all = lock(&self.all);
        self.busy.closed(&self.path());
    }

    /// Renamed through the mount (the caller holds the list's lock).
    pub fn moved(&self, from: &std::path::Path, to: &std::path::Path) {
        let mut inner = lock(&self.inner);
        if let Ok(rest) = inner.path.strip_prefix(from) {
            inner.path = if rest.as_os_str().is_empty() {
                to.to_owned()
            } else {
                to.join(rest)
            };
        }
    }
}

/// The engine's sink for a download: into the placeholder's own file.
pub struct Landing {
    download: Arc<Download>,
    file: File,
    /// The server's, which the placeholder shows.
    modified: SystemTime,
    /// Records the file as downloaded, once it is.
    record: Box<dyn Fn() -> io::Result<()> + Send + Sync>,
}

impl Landing {
    pub fn new(
        download: Arc<Download>,
        file: File,
        modified: SystemTime,
        record: impl Fn() -> io::Result<()> + Send + Sync + 'static,
    ) -> Self {
        // Before anything is written: the times the mount goes on showing.
        let mtime = chrono::DateTime::<chrono::Utc>::from(modified);
        placeholder::keep_shown(&file, mtime.timestamp_nanos_opt().unwrap_or_default());
        Self {
            download,
            file,
            modified,
            record: Box::new(record),
        }
    }

    fn cancelled() -> io::Error {
        io::Error::other("no longer wanted")
    }

    fn wrong_size() -> io::Error {
        io::Error::other("the server's content isn't the file's size")
    }
}

impl Sink for Landing {
    fn write_at(&self, offset: u64, data: &[u8]) -> io::Result<()> {
        {
            let mut inner = lock(&self.download.inner);
            // Under the lock a truncation cancels with: never written after.
            if inner.cancelled {
                return Err(Self::cancelled());
            }
            let end = offset + data.len() as u64;
            // The server's manifest against the size the placeholder shows.
            if end > self.download.size {
                return Err(Self::wrong_size());
            }
            self.file.write_all_at(data, offset)?;
            crate::crash_point("landing");
            inner.landed.add(offset..end);
            let inner = &mut *inner;
            let (ready, waiting) = std::mem::take(&mut inner.waiting)
                .into_iter()
                .partition::<Vec<_>, _>(|(part, _)| *part != WHOLE && inner.landed.covers(part));
            inner.waiting = waiting;
            for (_, then) in ready {
                then(Ok(()));
            }
        }
        Ok(())
    }

    fn finish(&self) -> io::Result<()> {
        {
            let inner = lock(&self.download.inner);
            if inner.cancelled {
                return Err(Self::cancelled());
            }
            // A hole left would be recorded as content, and uploaded.
            if !inner.landed.covers(&(0..self.download.size)) {
                return Err(Self::wrong_size());
            }
            self.file.set_modified(self.modified)?;
        }
        // On the disk before the mark goes: after a power loss, zeros
        // unmarked would go up as the current version.
        self.file.sync_all()?;
        {
            let inner = lock(&self.download.inner);
            if inner.cancelled {
                return Err(Self::cancelled());
            }
            placeholder::unmark(&self.file)?;
        }
        crate::crash_point("downloaded-unrecorded");
        (self.record)()?;
        self.download.conclude(Ok(()));
        Ok(())
    }

    /// Failed: still a placeholder, its data dropped (a truncated or deleted
    /// file is left alone).
    fn abort(&self) {
        {
            let mut inner = lock(&self.download.inner);
            if !inner.cancelled && placeholder::is_marked(&self.file) && self.download.size > 0 {
                // Under the same lock: a read from here on waits, and is
                // answered by the failure.
                inner.landed = Landed::default();
                let punched = rustix::fs::fallocate(
                    &self.file,
                    FallocateFlags::PUNCH_HOLE | FallocateFlags::KEEP_SIZE,
                    0,
                    self.download.size,
                )
                .map_err(io::Error::from)
                .and_then(|()| self.file.set_modified(self.modified));
                if let Err(e) = punched {
                    tracing::warn!("a failed download's data not dropped: {e}");
                }
            }
        }
        self.download.fail();
    }
}

impl Drop for Landing {
    /// Dropped unfinished (the engine stopped): what waits is answered.
    fn drop(&mut self) {
        self.download.fail();
    }
}

/// The parts of a file that have landed: disjoint ranges, start to end.
#[derive(Default)]
struct Landed(BTreeMap<u64, u64>);

impl Landed {
    fn add(&mut self, part: Range<u64>) {
        let (mut start, mut end) = (part.start, part.end);
        // The one it follows or overlaps, then every one it reaches.
        if let Some((&s, &e)) = self.0.range(..=start).next_back()
            && e >= start
        {
            start = s;
            end = end.max(e);
        }
        while let Some((&s, &e)) = self.0.range(start..=end).next() {
            self.0.remove(&s);
            end = end.max(e);
        }
        self.0.insert(start, end);
    }

    fn covers(&self, part: &Range<u64>) -> bool {
        part.is_empty()
            || self
                .0
                .range(..=part.start)
                .next_back()
                .is_some_and(|(_, &e)| e >= part.end)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A cancelled download stays listed until its canceller is done with the
    /// file: its sink, aborted meanwhile by the engine, doesn't end it.
    #[test]
    fn a_cancelled_download_is_ended_by_its_canceller() {
        let all = Downloads::default();
        let busy = Busy::default();
        let file = tempfile::tempfile().unwrap();
        let (download, _hears) =
            Download::start(&all, &mut lock(&all), &busy, PathBuf::from("a"), 1, 0);
        download.cancel();
        let sink = Landing::new(download.clone(), file, SystemTime::now(), || Ok(()));
        sink.abort();
        drop(sink);
        assert!(lock(&all).contains_key(&1) && busy.is_open(&PathBuf::from("a")));
        download.conclude(Ok(()));
        assert!(lock(&all).is_empty() && !busy.is_open(&PathBuf::from("a")));
    }

    /// A download of `size` bytes and its sink, on a placeholder of its own.
    fn landing(size: u64) -> (Arc<Download>, Landing, File) {
        let file = tempfile::tempfile_in(env!("CARGO_MANIFEST_DIR")).unwrap();
        placeholder::write(&file, size).unwrap();
        let all = Downloads::default();
        let (download, _hears) = Download::start(
            &all,
            &mut lock(&all),
            &Busy::default(),
            PathBuf::from("a"),
            file.metadata().unwrap().ino(),
            size,
        );
        let handle = file.try_clone().unwrap();
        let sink = Landing::new(download.clone(), handle, SystemTime::now(), || Ok(()));
        (download, sink, file)
    }

    /// A failure drops the data under the download's lock: a read of a landed
    /// part holds it, whether it waited for the part or not.
    #[test]
    fn a_landed_part_is_read_under_the_lock() {
        let (download, sink, _file) = landing(8);
        let reads = Arc::new(Mutex::new(Vec::new()));
        let read = |part| {
            let (download, reads) = (download.clone(), reads.clone());
            move |_| {
                let held = download.inner.try_lock().is_err();
                lock(&reads).push((part, held));
            }
        };
        download.when(0..4, read("waited"));
        sink.write_at(0, b"abcd").unwrap();
        download.when(0..4, read("there"));
        assert_eq!(*lock(&reads), [("waited", true), ("there", true)]);
    }

    /// A manifest that isn't the placeholder's size leaves it a placeholder.
    #[test]
    fn content_of_another_size_is_refused() {
        let (_download, sink, file) = landing(10);
        assert!(sink.write_at(8, b"abcd").is_err(), "past the end");
        sink.write_at(0, b"abcd").unwrap();
        assert!(sink.finish().is_err(), "short");
        assert!(placeholder::is_marked(&file));
    }

    /// Only its own placeholder is written: not another file at its path, nor
    /// one no longer marked.
    #[test]
    fn a_download_is_for_its_own_placeholder() {
        let (download, _sink, file) = landing(8);
        assert!(download.is_for(&file));
        let (_other, _sink, another) = landing(8);
        assert!(!download.is_for(&another));
        placeholder::unmark(&file).unwrap();
        assert!(!download.is_for(&file));
    }

    /// Chunks land in any order: a part is there only once every byte of it is.
    #[test]
    fn landed_parts_join() {
        let mut l = Landed::default();
        l.add(10..20);
        l.add(30..40);
        assert!(l.covers(&(10..20)) && l.covers(&(12..18)) && l.covers(&(50..50)));
        assert!(!l.covers(&(5..11)) && !l.covers(&(19..31)) && !l.covers(&(0..1)));
        l.add(20..30);
        assert!(l.covers(&(10..40)) && !l.covers(&(10..41)));
        l.add(0..10);
        l.add(5..15);
        assert_eq!(l.0.len(), 1);
        assert!(l.covers(&(0..40)));
    }
}
