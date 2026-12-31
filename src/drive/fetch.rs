//! Fetching a drive's files, beside the account's rounds: one download engine
//! for the account, so that what is waited for goes first whichever file it
//! is, and its chunks in flight bound the connections however many files are
//! opened. The file system asks from its own threads and never waits here on
//! Linux (`landing`); Windows' transfer threads wait. A download gives up once
//! nothing at all has landed for a while (`STALL`): the server sends nothing,
//! and a program waits on the read.

#[cfg(target_os = "linux")]
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures::stream::{FuturesUnordered, StreamExt};
use theca_client::{Cancel, Client, DownloadOptions, Downloaded, Downloader, Fetched, Sink};
use tokio::sync::{mpsc, oneshot};
use tokio::time::Instant;
use tracing::Instrument;
use uuid::Uuid;

#[cfg(target_os = "linux")]
use super::landing::{Download, Landing};
#[cfg(target_os = "linux")]
use crate::state::Entry;
use crate::state::{Pair, State};
use std::ops::Range;

type Progress = fn(&theca_client::DownloadProgress);
type Engine<'a> = Downloader<'a, Progress>;

/// How long nothing may land, for any download of the account, before one that
/// waited as long gives up: under the client's read timeout (75 s), which it
/// would otherwise retry five times.
pub const STALL: Duration = Duration::from_secs(60);

/// What a download is told while it runs.
// Windows cancels none: a download there runs on.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub enum Wish {
    /// This part is waited for: its chunks first.
    Want(std::ops::Range<u64>),
    /// Not wanted any more (truncated, deleted).
    Cancel,
}

/// When anything last landed, for any download of the account. Not each file's
/// own: they share the chunks in flight, and one waiting for its turn lands
/// nothing while the others do.
#[derive(Clone)]
struct Landings(Arc<Mutex<Instant>>);

impl Landings {
    fn new() -> Self {
        Self(Arc::new(Mutex::new(Instant::now())))
    }

    fn landed(&self, at: Instant) {
        *super::lock(&self.0) = at;
    }

    /// When a download started at `started` gives up, if nothing lands until
    /// then.
    fn gives_up(&self, started: Instant, stall: Duration) -> Instant {
        started.max(*super::lock(&self.0)) + stall
    }

    /// Returns once a download started at `started` has stalled.
    async fn stalled(&self, started: Instant, stall: Duration) {
        loop {
            tokio::time::sleep_until(self.gives_up(started, stall)).await;
            // Something may have landed since the clock was read.
            if self.gives_up(started, stall) <= Instant::now() {
                return;
            }
        }
    }
}

/// A sink whose chunks are noted as they land.
struct Counted<S>(S, Landings);

impl<S: Sink> Sink for Counted<S> {
    fn write_at(&self, offset: u64, data: &[u8]) -> std::io::Result<()> {
        self.1.landed(Instant::now());
        self.0.write_at(offset, data)
    }

    fn receiving(&self) {
        self.1.landed(Instant::now());
        self.0.receiving();
    }

    fn finish(&self) -> std::io::Result<()> {
        self.0.finish()
    }

    fn abort(&self) {
        self.0.abort();
    }
}

/// `fetching` run to its end, hearing its wishes; cancelled if it stalls, and
/// then said so.
async fn finished(
    mut fetching: Fetched<'_, Progress>,
    mut wishes: mpsc::UnboundedReceiver<Wish>,
    landings: &Landings,
    stall: Duration,
) -> (Result<Downloaded, theca_client::Error>, bool) {
    let started = Instant::now();
    let mut stalled = false;
    loop {
        tokio::select! {
            result = &mut fetching => return (result, stalled),
            Some(wish) = wishes.recv() => match wish {
                Wish::Want(part) => {
                    tracing::debug!(?part, "wanted now");
                    fetching.want(part);
                }
                Wish::Cancel => fetching.cancel(),
            },
            () = landings.stalled(started, stall), if !stalled => {
                stalled = true;
                fetching.cancel();
            }
        }
    }
}

/// A download asked for: failed with this if nothing else ended it, so a read
/// never waits on one the service dropped (the engine restarting).
#[cfg(target_os = "linux")]
struct Ends(Arc<Download>);

#[cfg(target_os = "linux")]
impl Drop for Ends {
    fn drop(&mut self) {
        self.0.fail();
    }
}

enum Request {
    /// A downloaded file opened: its `used` stamped.
    Used { pair: Pair, path: PathBuf },
    /// A placeholder's content, into its own backing file (FUSE).
    #[cfg(target_os = "linux")]
    Land {
        pair: Pair,
        download: Ends,
        hears: mpsc::UnboundedReceiver<Wish>,
        wanted: Range<u64>,
    },
    /// A node's version into what Windows hands over, waited for.
    Node {
        pair: Pair,
        node: Uuid,
        /// Below the pair's backing folder.
        path: PathBuf,
        sink: Box<dyn Sink + Send>,
        hears: mpsc::UnboundedReceiver<Wish>,
        wanted: Option<Range<u64>>,
        done: oneshot::Sender<Result<(), String>>,
    },
}

/// What a drive's file system asks fetches of.
#[derive(Clone)]
pub struct Fetcher(mpsc::UnboundedSender<Request>);

impl Fetcher {
    /// A download started (`Download::start`), the chunks covering `wanted`
    /// first. Not waited for: `download` says when its parts are there.
    #[cfg(target_os = "linux")]
    pub fn land(
        &self,
        pair: &Pair,
        download: Arc<Download>,
        hears: mpsc::UnboundedReceiver<Wish>,
        wanted: Range<u64>,
    ) {
        let request = Request::Land {
            pair: pair.clone(),
            download: Ends(download),
            hears,
            wanted,
        };
        // Not sent, it is dropped here, and failed.
        let _ = self.0.send(request);
    }

    /// A node's version (the entry's, as its placeholder shows it) written
    /// into `sink` (Windows' transfer), waiting for it, the chunks covering
    /// `wanted` first and what `hears` says after; `path` for its notices and
    /// `used`.
    pub fn fetch_node(
        &self,
        pair: &Pair,
        node: Uuid,
        path: &Path,
        sink: Box<dyn Sink + Send>,
        hears: mpsc::UnboundedReceiver<Wish>,
        wanted: Option<Range<u64>>,
    ) -> Result<(), String> {
        let (done, fetched) = oneshot::channel();
        self.0
            .send(Request::Node {
                pair: pair.clone(),
                node,
                path: path.to_owned(),
                sink,
                hears,
                wanted,
                done,
            })
            .map_err(|_| "Theca is stopping".to_owned())?;
        fetched
            .blocking_recv()
            .unwrap_or_else(|_| Err("Theca is stopping".into()))
    }

    /// A downloaded file opened: its `used` stamped, not waited for.
    pub fn used(&self, pair: &Pair, path: &Path) {
        let _ = self.0.send(Request::Used {
            pair: pair.clone(),
            path: path.to_owned(),
        });
    }
}

/// The fetcher, and what serves it: run by the account's engine, until the
/// last fetcher is dropped.
/// `fetched` is raised after each fetch (the drive limit is checked then).
pub fn service(
    state: Arc<State>,
    client: Client,
    cancel: Cancel,
    fetched: Arc<AtomicBool>,
    stall: Duration,
) -> (Fetcher, impl Future<Output = ()>) {
    let (send, mut requests) = mpsc::unbounded_channel::<Request>();
    let serve = async move {
        let options = DownloadOptions::default();
        let progress: fn(&theca_client::DownloadProgress) = |_| {};
        let (engine, run) = Downloader::new(&client, &options, &cancel, progress);
        let landings = Landings::new();
        let accept = async {
            // Owned here: dropped once no more files come.
            let engine = engine;
            let serving = Serving {
                engine: &engine,
                state: &state,
                fetched: &fetched,
                landings: &landings,
                stall,
            };
            let mut going = FuturesUnordered::new();
            let mut open = true;
            loop {
                tokio::select! {
                    r = requests.recv(), if open => match r {
                        Some(Request::Used { pair, path }) => {
                            let _ = stamp(&state, &pair, &path);
                        }
                        Some(r) => going.push(serving.one(r)),
                        None => open = false,
                    },
                    Some(()) = going.next(), if !going.is_empty() => {}
                    else => break,
                }
            }
            drop(going);
            // No more files: the engine's run ends.
            drop(engine);
        };
        futures::join!(run, accept);
    };
    (Fetcher(send), serve)
}

/// What every request is served with.
struct Serving<'s, 'e> {
    engine: &'s Engine<'e>,
    state: &'s Arc<State>,
    fetched: &'s AtomicBool,
    landings: &'s Landings,
    stall: Duration,
}

impl Serving<'_, '_> {
    /// One request served, its lines saying which drive and file (in the
    /// account's span).
    async fn one(&self, request: Request) {
        match request {
            Request::Used { .. } => {}
            #[cfg(target_os = "linux")]
            Request::Land {
                pair,
                download,
                hears,
                wanted,
            } => {
                let path = download.0.path();
                let span = tracing::info_span!("fetch", pair = pair.id, path = %path.display());
                self.land(pair, download, hears, wanted)
                    .instrument(span)
                    .await;
            }
            Request::Node {
                pair,
                node,
                path,
                sink,
                hears,
                wanted,
                done,
            } => {
                let span = tracing::info_span!("fetch", pair = pair.id, path = %path.display());
                let result = self
                    .fetch_into(&pair, node, &path, sink, hears, wanted)
                    .instrument(span.clone())
                    .await;
                if let Err(why) = &result {
                    span.in_scope(|| tracing::warn!("not fetched: {why}"));
                }
                let _ = done.send(result);
            }
        }
        self.fetched.store(true, Ordering::Relaxed);
    }

    /// A placeholder's content downloaded into its backing file: its entry's
    /// version, recorded once all of it is there.
    #[cfg(target_os = "linux")]
    async fn land(
        &self,
        pair: Pair,
        ends: Ends,
        hears: mpsc::UnboundedReceiver<Wish>,
        wanted: Range<u64>,
    ) {
        let download = ends.0.clone();
        let state = self.state;
        let asked = std::time::Instant::now();
        let path = download.path();
        let (entry, sink) = match prepare(state, &pair, &download).await {
            Ok(ready) => ready,
            Err(why) => {
                if !download.cancelled() {
                    tracing::warn!("not fetched: {why}");
                }
                return;
            }
        };
        let waited = asked.elapsed();
        let started = std::time::Instant::now();
        let wanted = (wanted != crate::drive::landing::WHOLE).then_some(wanted);
        let sink = Counted(sink, self.landings.clone());
        let fetching = self.engine.submit(entry.node, entry.version, sink, wanted);
        let (result, stalled) = finished(fetching, hears, self.landings, self.stall).await;
        // The time before the download is what a user waits too: a trace of a
        // slow open says which part it was.
        tracing::debug!(?waited, took = ?started.elapsed(), "fetch timed");
        match result {
            Ok(_) => {
                tracing::info!(took = ?started.elapsed(), "fetched");
                let _ = state.set_used(pair.id, entry.node, chrono::Utc::now().timestamp());
            }
            Err(_) if download.cancelled() => {}
            Err(e) => {
                let why = not_opened(state, &pair, &names(&path).join("/"), &e, stalled);
                tracing::warn!("not fetched: {why}");
            }
        }
    }

    /// A node's version, as its entry has it, downloaded into `sink`.
    async fn fetch_into(
        &self,
        pair: &Pair,
        node: Uuid,
        path: &Path,
        sink: Box<dyn Sink + Send>,
        hears: mpsc::UnboundedReceiver<Wish>,
        wanted: Option<Range<u64>>,
    ) -> Result<(), String> {
        let state = self.state;
        let display = names(path).join("/");
        // A placeholder shows a moment before its round records its entry: an
        // open right then waits for it.
        let mut entry = None;
        for _ in 0..50 {
            entry = state.entry(pair.id, node).map_err(|e| e.to_string())?;
            if entry.is_some() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        let entry = entry.ok_or_else(|| format!("{display}: not in the library (yet)"))?;
        let sink = Counted(Owned(sink), self.landings.clone());
        let fetching = self.engine.submit(node, entry.version, sink, wanted);
        match finished(fetching, hears, self.landings, self.stall).await {
            (Ok(_), _) => state
                .set_used(pair.id, node, chrono::Utc::now().timestamp())
                .map_err(|e| e.to_string()),
            (Err(e), stalled) => Err(not_opened(state, pair, &display, &e, stalled)),
        }
    }
}

/// The entry a download is for, and its sink.
#[cfg(target_os = "linux")]
async fn prepare(
    state: &Arc<State>,
    pair: &Pair,
    download: &Arc<Download>,
) -> Result<(Entry, Landing), String> {
    // The entry at its path, if the placeholder there is its own file: one
    // renamed over it waits for the round recording that (a moment), as a
    // placeholder shown before its entry does.
    let mut waited = 0;
    let (entry, target, display) = loop {
        // As renamed since.
        let path = download.path();
        let names = names(&path);
        let target = pair.path.join(&path);
        let here = crate::local::file_id(&target);
        let entry = state
            .entry_at(pair.id, pair.root, &names)
            .map_err(|e| e.to_string())?
            .filter(|e| e.is_file && (e.file_id.is_none() || e.file_id == here));
        let display = names.join("/");
        match entry {
            Some(entry) => break (entry, target, display),
            None if waited == 50 => return Err(format!("{display}: not in the library (yet)")),
            None => {}
        }
        waited += 1;
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    };
    let file = std::fs::OpenOptions::new()
        .write(true)
        .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32)
        .open(&target)
        .map_err(|e| format!("{display}: {e}"))?;
    // Another file may have taken its path meanwhile.
    if !download.is_for(&file) {
        return Err(format!("{display}: replaced before it was downloaded"));
    }
    let modified = chrono::DateTime::<chrono::Utc>::from_timestamp_nanos(entry.mtime).into();
    let (state, pair, node) = (state.clone(), pair.clone(), entry.node);
    let record = move || crate::exec::landed(&state, &pair, node, &display);
    Ok((
        entry,
        Landing::new(download.clone(), file, modified, record),
    ))
}

fn names(path: &Path) -> Vec<String> {
    path.iter()
        .map(|n| n.to_string_lossy().into_owned())
        .collect()
}

/// A drive's file used now.
fn stamp(state: &State, pair: &Pair, path: &Path) -> crate::state::Result<()> {
    if let Some(e) = state.entry_at(pair.id, pair.root, &names(path))? {
        state.set_used(pair.id, e.node, chrono::Utc::now().timestamp())?;
    }
    Ok(())
}

/// A boxed sink, as the engine takes one.
struct Owned(Box<dyn Sink + Send>);

impl Sink for Owned {
    fn write_at(&self, offset: u64, data: &[u8]) -> std::io::Result<()> {
        self.0.write_at(offset, data)
    }

    fn receiving(&self) {
        self.0.receiving();
    }

    fn finish(&self) -> std::io::Result<()> {
        self.0.finish()
    }

    fn abort(&self) {
        self.0.abort();
    }
}

/// Why a file didn't open, said in a notice.
fn not_opened(
    state: &State,
    pair: &Pair,
    display: &str,
    e: &theca_client::Error,
    stalled: bool,
) -> String {
    let message = if stalled {
        "not opened: it isn't downloaded, and the server sends nothing".to_owned()
    } else if e.transient() {
        "not opened: it isn't downloaded, and the server can't be reached".to_owned()
    } else {
        format!("not opened: {e}")
    };
    let _ = state.notify(
        Some(pair.account),
        Some(pair.id),
        "error",
        Some(display),
        &message,
        None,
    );
    message
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A download gives up once nothing has landed for the delay, counted from
    /// its start at the earliest, and from what any download landed since.
    #[test]
    fn a_stall_is_counted_across_downloads() {
        let landings = Landings::new();
        let (start, stall) = (Instant::now(), Duration::from_secs(60));
        let at = |secs| start + Duration::from_secs(secs);
        landings.landed(at(0));
        assert_eq!(landings.gives_up(at(10), stall), at(70), "from its start");
        landings.landed(at(100));
        assert_eq!(landings.gives_up(at(10), stall), at(160), "another landed");
        // A chunk written is noted as it lands: a fresh clock, set in the past.
        let landings = Landings::new();
        landings.landed(start - stall);
        let sink = Counted(theca_client::MemorySink::default(), landings.clone());
        let before = Instant::now();
        sink.write_at(0, b"chunk").unwrap();
        assert!(landings.gives_up(start - stall, stall) >= before + stall);
        // So are the bytes of a chunk still on its way.
        landings.landed(start - stall);
        let before = Instant::now();
        sink.receiving();
        assert!(landings.gives_up(start - stall, stall) >= before + stall);
    }

    /// A request the service never took, or dropped unserved, fails its
    /// download: a read waiting on it is answered.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_dropped_request_fails_its_download() {
        use crate::drive::{busy::Busy, landing::Downloads};
        let all = Downloads::default();
        let (download, _hears) = Download::start(
            &all,
            &mut super::super::lock(&all),
            &Busy::default(),
            PathBuf::from("a"),
            1,
            8,
        );
        let answered = Arc::new(Mutex::new(None));
        let answer = answered.clone();
        download.when(0..8, move |r| {
            *super::super::lock(&answer) = Some(r.is_err())
        });
        // As a request holds it, dropped with the queue or with its task.
        drop(Ends(download));
        assert_eq!(*super::super::lock(&answered), Some(true));
    }

    /// A download that goes on landing isn't stalled, however long it takes.
    #[tokio::test(start_paused = true)]
    async fn landing_puts_the_stall_off() {
        let landings = Landings::new();
        let (started, stall) = (Instant::now(), Duration::from_secs(60));
        let mut stalled = std::pin::pin!(landings.stalled(started, stall));
        for _ in 0..3 {
            assert!(futures::poll!(&mut stalled).is_pending());
            tokio::time::advance(Duration::from_secs(50)).await;
            landings.landed(Instant::now());
        }
        assert!(futures::poll!(&mut stalled).is_pending());
        tokio::time::advance(stall + Duration::from_millis(1)).await;
        assert!(futures::poll!(&mut stalled).is_ready());
    }
}
