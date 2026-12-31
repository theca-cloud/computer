//! The engine: per account, one task following the event feed and running
//! rounds (scan, plan, execute) for each sync pair when something changed:
//! the feed, the watcher, a retry, the hourly full scan.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures::{Stream, StreamExt};
use notify::{RecommendedWatcher, RecursiveMode, Watcher};
use theca_client::{Cancel, Client, Error, FeedMessage};
use theca_common::api;
use tokio::sync::{broadcast, mpsc, watch};
use tracing::Instrument;
use uuid::Uuid;

use crate::drive;
use crate::exec::{Executor, remote_state};
use crate::keychain::{self, KeychainError};
use crate::local;
use crate::ops;
use crate::plan::{Action, Input, plan};
use crate::progress::{Counts, Tally};
use crate::state::{
    Account, Entry, Mode, NewLibraries, Offer, Pair, RemoteState, State, StateError, Stop, Update,
};

/// A full scan even without any sign of change: watchers drop events.
const FULL_SCAN: Duration = Duration::from_secs(3600);

/// How long a pair stopped for its folder waits before its folder is looked at
/// again when nothing there changed: what stopped it may have passed (a folder
/// unreadable for a moment, a mount that failed at boot), and only a hand
/// Resume would lift it.
const RECHECK: Duration = Duration::from_secs(60);

/// How often a running round says where its transfers stand to the window,
/// and how often it writes that to the state (for `theca status`).
const SAY_EVERY: Duration = Duration::from_millis(250);
const WRITE_EVERY: Duration = Duration::from_secs(1);
/// How many times in a row the feed's changes go unread before a notice says
/// so: their pairs wait for them (`rounds`, catching up). A blip stays in the
/// log.
const SAY_AFTER: u32 = 3;
/// A round asking for another (a file still being written, the network).
const RETRY: Duration = Duration::from_secs(5);
/// A node changed by this client is checked against the server before a
/// remote state about it is believed (it may predate the change): until the
/// feed has shown it as it was left, and at least this long.
const RECENT: Duration = Duration::from_secs(60);
/// Local deletions wait until they have been held this long (from the first
/// round that saw them) and the folder has been this quiet: `rm -rf` deletes
/// the files before their folder, and a round in between would trash them one
/// by one (or at all, when the folder is the pair's root). See `Holds`.
const QUIET: Duration = Duration::from_secs(2);
/// ... but no longer than this: a folder never quiet (a log written every
/// second) would hold them forever.
const QUIET_AT_MOST: Duration = Duration::from_secs(30);
/// How long a stop waits for the accounts' rounds to end: their transfers
/// are cancelled at once; a service manager kills after about 10 s.
const STOP: Duration = Duration::from_secs(5);

#[derive(Debug, thiserror::Error)]
pub enum EngineError {
    #[error(transparent)]
    State(#[from] StateError),
    #[error(transparent)]
    Client(#[from] Error),
    #[error(transparent)]
    Keychain(#[from] KeychainError),
    #[error("{0}")]
    Server(String),
}

/// What the GUI and the CLI ask the running engine.
#[derive(Clone)]
pub struct Handle {
    /// Something changed in the state (an account or a pair added, resumed,
    /// settings changed): every account looks again. A watch, not a
    /// `Notify`: each task has its own receiver, so one wake-up reaches all.
    woken: watch::Sender<()>,
    /// What the engine changes, as it writes it (the GUI follows them).
    pub updates: broadcast::Sender<Update>,
    /// Per account, the libraries last offered (a window opening shows them
    /// without waiting for the next `Update::Offered`).
    pub offered: Arc<std::sync::Mutex<HashMap<i64, Vec<Offer>>>>,
    /// The macOS drives this process serves to the File Provider extension.
    pub provider: Arc<crate::drive::provider::Provider>,
    /// The Linux and Windows drives this process lists in one entry (the one
    /// mount, the one sync root, of the drives folder).
    #[cfg(any(target_os = "linux", windows))]
    pub drives: Arc<crate::drive::Drives>,
    /// How soon a pair stopped for its folder is looked at again when nothing
    /// there changed (`RECHECK`; the tests give theirs).
    pub recheck: Duration,
    /// How long, at least, what this client changed is checked against the
    /// server (`RECENT`; the tests give theirs).
    pub recent: Duration,
    /// How long a drive's downloads may land nothing before they give up
    /// (`drive::fetch::STALL`; the tests give theirs).
    #[cfg(any(target_os = "linux", windows))]
    pub stall: Duration,
}

impl Handle {
    /// Every account task looks at the state again.
    pub fn wake(&self) {
        self.woken.send_replace(());
    }
}

impl Default for Handle {
    fn default() -> Self {
        Self {
            woken: watch::channel(()).0,
            // A window that falls this far behind reloads the whole status.
            updates: broadcast::channel(256).0,
            offered: Arc::default(),
            provider: Arc::default(),
            #[cfg(any(target_os = "linux", windows))]
            drives: Arc::default(),
            recheck: RECHECK,
            recent: RECENT,
            #[cfg(any(target_os = "linux", windows))]
            stall: drive::fetch::STALL,
        }
    }
}

/// Whether a pair stopped for its folder is looked at again: it is not known
/// (the memo of what was at its path when last looked at), what is there has
/// changed, or `recheck` has passed since (what stopped it may have passed by
/// itself). The clock is given: the tests drive it.
fn recheck_due(
    memo: Option<&(Option<String>, Instant)>,
    here: &Option<String>,
    now: Instant,
    recheck: Duration,
) -> bool {
    memo.is_none_or(|(seen, at)| seen != here || now.saturating_duration_since(*at) >= recheck)
}

/// A node this client changed, still checked against the server.
#[derive(Debug, Clone, Copy)]
struct Changed {
    at: Instant,
    /// The feed has shown it as this client left it.
    shown: bool,
}

impl Changed {
    fn at(at: Instant) -> Self {
        Self { at, shown: false }
    }

    /// Both are needed to end it: a message may be read hours after the
    /// change (a long round before it), so time alone says nothing. The clock
    /// is given: the tests drive it.
    fn protects(&self, now: Instant, at_least: Duration) -> bool {
        !self.shown || now.saturating_duration_since(self.at) < at_least
    }
}

/// Nodes this client has just changed: protected anew, shown or not before.
fn note_changed(recent: &mut HashMap<Uuid, Changed>, nodes: &[Uuid], at: Instant) {
    recent.extend(nodes.iter().map(|node| (*node, Changed::at(at))));
}

/// Whether a failed question about a message is asked again: what is worth it
/// for any request, and an answer lost or unreadable (cut halfway, which
/// `transient` doesn't count).
fn ask_again(e: &Error) -> bool {
    e.transient() || matches!(e, Error::Http(_) | Error::Decode(_))
}

/// Whether a remote state shows a node as its entry has it (where, under which
/// name, at which version), or gone and no entry: as this client left it.
// ponytail: renamed `a` to `b` and back to `a`, both messages read later than
// `RECENT`, the first looks like the confirmation and `b` can come back for a
// moment. Closing it needs the event's number in the server's answers.
fn shows(state: Option<&RemoteState>, entry: Option<&Entry>) -> bool {
    match (state, entry) {
        (Some(s), Some(e)) => s.parent == e.parent && s.name == e.name && s.version == e.version,
        (None, None) => true,
        _ => false,
    }
}

/// What a library new to an account came to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Acted {
    /// Synced, or a drive.
    Added,
    /// Listed (notified or not): decided.
    Listed,
    /// Not yet (no room, a failure): tried again, still new.
    Again,
}

/// Runs every account until `shutdown`, picking up accounts added meanwhile:
/// one task per account.
pub async fn run(
    state_path: PathBuf,
    handle: Handle,
    mut shutdown: watch::Receiver<bool>,
) -> Result<(), EngineError> {
    let mut running: HashMap<i64, tokio::task::JoinHandle<()>> = HashMap::new();
    let mut woken = handle.woken.subscribe();
    // No round of an earlier engine runs: what it left (a crash, a kill) is
    // not a sync in progress.
    State::open(&state_path)?.clear_all_progress()?;
    // Drive removals a crash left half done, and the ones other processes
    // hand over from now on (`ops::remove` with this engine running).
    #[cfg(any(target_os = "linux", windows))]
    crate::drive::finish_removals(
        &State::open(&state_path)?,
        Some(&handle.drives),
        Duration::ZERO,
    );
    #[cfg(any(target_os = "linux", windows))]
    let finisher = tokio::spawn(finish_handed_over(
        state_path.clone(),
        handle.drives.clone(),
        handle.updates.clone(),
        shutdown.clone(),
    ));
    loop {
        let accounts = State::open(&state_path)?.accounts()?;
        running.retain(|id, task| {
            let keep = accounts.iter().any(|a| a.id == *id && !a.signed_out) && !task.is_finished();
            if !keep {
                task.abort();
            }
            keep
        });
        for account in accounts.into_iter().filter(|a| !a.signed_out) {
            if running.contains_key(&account.id) {
                continue;
            }
            let path = state_path.clone();
            let handle = handle.clone();
            let shutdown = shutdown.clone();
            // Every line of the account's engine says which account (inside
            // the caller's span: the tests name each device).
            let span =
                tracing::info_span!("account", id = account.id, instance = %account.instance);
            running.insert(
                account.id,
                tokio::spawn(
                    async move {
                        if let Err(e) = follow(&path, account.id, handle, shutdown).await {
                            // A server too old is its operator's to update, not our bug
                            if matches!(e, EngineError::Server(_)) {
                                tracing::warn!(
                                    account = account.id,
                                    "the account's engine stopped: {e}"
                                );
                            } else {
                                tracing::error!(
                                    account = account.id,
                                    "the account's engine stopped: {e}"
                                );
                            }
                            let _ = stopped(&path, account.id, &e);
                        }
                    }
                    .instrument(span),
                ),
            );
        }
        tokio::select! {
            _ = woken.changed() => {}
            _ = tokio::time::sleep(Duration::from_secs(30)) => {}
            _ = shutdown.changed() => break,
        }
    }
    // Each account's round ends at once (its transfers cancelled, what
    // finished already recorded); one that doesn't in time is aborted.
    let deadline = tokio::time::Instant::now() + STOP;
    for (_, mut task) in running {
        if tokio::time::timeout_at(deadline, &mut task).await.is_err() {
            task.abort();
            let _ = task.await;
        }
    }
    // The drives' entry ends with the engine: the mount unmounted, the sync
    // root disconnected (it stays registered).
    #[cfg(any(target_os = "linux", windows))]
    {
        let _ = tokio::time::timeout_at(deadline, finisher).await;
        handle.drives.shutdown();
    }
    // macOS keeps the domain listed whatever happens to Theca: said so, by
    // disconnecting it, once nothing answers for it (a crash leaves it
    // connected, as before).
    #[cfg(target_os = "macos")]
    {
        handle.provider.stopping();
        let state = State::open(&state_path)?;
        let (done, disconnected) = tokio::sync::oneshot::channel();
        // A thread of our own, not `spawn_blocking`: a runtime being dropped
        // waits for its blocking tasks, however long the system takes.
        std::thread::spawn(move || {
            let _ = done.send(crate::drive::provider::set_connected(&state, false));
        });
        // A quit doesn't wait for a system that doesn't answer.
        let _ = tokio::time::timeout(Duration::from_secs(15), disconnected).await;
    }
    Ok(())
}

/// The drive removals other processes hand over (`ops::remove` while this
/// engine runs, which only journals them), finished by the process that serves
/// the drives, the one place that can stop serving one: a look at the journal
/// folder every second, which costs one `read_dir`; a removal that can't be
/// finished (the disk's) is tried again after a minute, not every second.
#[cfg(any(target_os = "linux", windows))]
async fn finish_handed_over(
    state_path: PathBuf,
    drives: Arc<drive::Drives>,
    updates: broadcast::Sender<Update>,
    mut shutdown: watch::Receiver<bool>,
) {
    // Its notices reach the app as the engines' do.
    let state = match State::open(&state_path) {
        Ok(state) => Arc::new(state.with_updates(updates)),
        Err(e) => {
            tracing::warn!("drive removals handed over won't be finished: {e}");
            return;
        }
    };
    loop {
        let mut wait = Duration::from_secs(1);
        if drive::removals_waiting(&state, drive::HANDED_OVER_AFTER) {
            let (state, drives) = (state.clone(), drives.clone());
            let all = tokio::task::spawn_blocking(move || {
                drive::finish_removals(&state, Some(&drives), drive::HANDED_OVER_AFTER)
            })
            .await
            .unwrap_or(false);
            if !all {
                wait = Duration::from_secs(60);
            }
        }
        tokio::select! {
            _ = tokio::time::sleep(wait) => {}
            _ = shutdown.changed() => break,
        }
    }
}

/// The account's engine stopped on an error (started again within 30 s):
/// said, so that pairs don't look up to date while nothing syncs (an error
/// coming back every time would otherwise never show).
fn stopped(state_path: &Path, account: i64, e: &EngineError) -> Result<(), StateError> {
    let state = State::open(state_path)?;
    let message = format!("syncing stopped, tried again every 30 s: {e}");
    state.notify_feed(account, &message)?;
    for p in state.pairs()?.iter().filter(|p| p.account == account) {
        state.set_error(p.id, &e.to_string())?;
    }
    Ok(())
}

/// The account's app password was refused, or is gone from the keychain:
/// nothing runs until a new login.
fn sign_out(state: &State, account: &Account, why: &str) -> Result<(), StateError> {
    // The notice first: a signed-out account with no notice is the silent
    // failure `Sync client` warns about, and something reading the flag then
    // the notices (the app, a test) could meet exactly that between the two
    // writes (theca/computer#99).
    state.notify(
        Some(account.id),
        None,
        "error",
        None,
        &format!(
            "This device was signed out of {} ({why}): sign in again, or remove the account",
            account.instance
        ),
        None,
    )?;
    state.set_signed_out(account.id)?;
    for p in state.pairs()?.iter().filter(|p| p.account == account.id) {
        state.set_activity(p.id, "signed out", false)?;
    }
    Ok(())
}

/// One account's engine.
struct Follower {
    state: State,
    account: Account,
    client: Client,
    /// The last position the feed announced, per library.
    positions: HashMap<Uuid, api::Position>,
    /// The last `libraries` message.
    libraries: Vec<api::FeedLibrary>,
    /// The positions the last `libraries` message announced: a pair runs no
    /// round before its position reaches it (the feed's catch-up), or it would
    /// act on a past it hasn't seen (deleting what changed meanwhile).
    announced: HashMap<Uuid, i64>,
    /// Pairs to run a round for.
    dirty: HashSet<i64>,
    retry_at: Option<Instant>,
    full_at: HashMap<i64, Instant>,
    /// The last watcher event, per pair: stamped by the watcher itself, so a
    /// round deciding whether to trash sees the events that came during it
    /// (an `rm -rf` started mid-scan), not only those before it.
    heard_at: Heard,
    /// The ignored folders each pair's last scan skipped: what the watcher
    /// hears below them starts no round.
    skipped: Skipped,
    /// The local deletions each pair's rounds hold back before trashing them.
    holds: Holds,
    /// Nodes this client changed lately, per pair.
    recent: HashMap<i64, HashMap<Uuid, Changed>>,
    /// Each running pair's folder held open (its rename is followed) and its
    /// watcher.
    roots: HashMap<i64, std::fs::File>,
    /// `None`: the folder can't be watched (the hourly scan only).
    /// Keyed by the folder too: a pair pointed elsewhere (Locate, from this
    /// process or another) is watched, held and synced there anew.
    watchers: HashMap<i64, (PathBuf, Option<RecommendedWatcher>)>,
    events: mpsc::UnboundedSender<i64>,
    offered: Arc<std::sync::Mutex<HashMap<i64, Vec<Offer>>>>,
    /// Pairs stopped for their folder, and what was at its path when last
    /// checked: checked again once that changes (a remount's check scans).
    stopped_at: HashMap<i64, (Option<String>, Instant)>,
    /// How long a stopped pair's memo holds before it is looked at again.
    recheck: Duration,
    /// How long, at least, a node stays in `recent` (`Handle::recent`).
    recent_for: Duration,
    /// Pairs whose marker was looked at since this engine started: once each,
    /// never again while it runs.
    marked: HashSet<i64>,
    /// Set when the process stops: no round starts, a running one ends.
    stopping: watch::Receiver<bool>,
    /// Cancels the round's transfers when it stops.
    cancel: Cancel,
    /// Each running drive's mount (FUSE) or sync root (Windows), and what fetches for them.
    #[cfg(any(target_os = "linux", windows))]
    mounts: HashMap<i64, drive::Served>,
    /// The drives listed in the one entry, served or not.
    #[cfg(any(target_os = "linux", windows))]
    drives: Arc<drive::Drives>,
    /// The drives this account listed in it.
    #[cfg(any(target_os = "linux", windows))]
    listed: HashSet<i64>,
    #[cfg(any(target_os = "linux", windows))]
    listed_once: bool,
    #[cfg(any(target_os = "linux", windows))]
    fetcher: drive::fetch::Fetcher,
    /// The macOS drives served to the extension, and the state they read
    /// (a connection of their own).
    #[cfg(target_os = "macos")]
    provider: Arc<crate::drive::provider::Provider>,
    #[cfg(target_os = "macos")]
    provider_state: Arc<State>,
    #[cfg(target_os = "macos")]
    served: HashMap<i64, (Uuid, bool)>,
    /// Per macOS drive, the system's last answer when it couldn't be asked
    /// (said once, not every round).
    #[cfg(target_os = "macos")]
    unchecked: HashMap<i64, String>,
    /// When the system was last told of the drives, and how many times since
    /// they last changed (`serve`).
    #[cfg(target_os = "macos")]
    told: (Instant, u32),
    /// The macOS drives whose own folder was read ahead, this run.
    #[cfg(target_os = "macos")]
    read_ahead: HashSet<i64>,
    /// The macOS drives whose kept files are being downloaded (a thread
    /// each, at most).
    #[cfg(target_os = "macos")]
    materializing: Arc<std::sync::Mutex<HashSet<i64>>>,
    /// Each pair's counter of changes to its entries, as last seen: a drive
    /// whose counter moved (a node kept, from another process) runs a round.
    seqs: HashMap<i64, i64>,
    /// Drives with nodes freed (`theca free`) to evict: as soon as possible,
    /// tried every pass while a file of theirs is open.
    #[cfg(any(target_os = "linux", windows))]
    freeing: HashSet<i64>,
    /// When the drive limit is next checked: every minute, and after a fetch.
    limit_at: Instant,
    #[cfg(any(target_os = "linux", windows))]
    fetched: Arc<std::sync::atomic::AtomicBool>,
}

async fn follow(
    state_path: &Path,
    account: i64,
    handle: Handle,
    mut shutdown: watch::Receiver<bool>,
) -> Result<(), EngineError> {
    let state = State::open(state_path)?.with_updates(handle.updates.clone());
    let Some(account) = state.account(account)? else {
        return Ok(());
    };
    // Gone from the keychain: signed out. The keychain locked, or not up yet:
    // an error, tried again within 30 s.
    let password = match keychain::password(&account) {
        Err(KeychainError::Missing) => {
            sign_out(
                &state,
                &account,
                "its app password is missing from the keychain",
            )?;
            return Ok(());
        }
        password => password?,
    };
    let client = ops::new_client(&account.instance)?.with_token(password);
    // A server older than this client works with (or rolled back since the
    // login): stopped, saying to update it. Unreachable: the feed retries.
    if let Ok(version) = client.check_version().await
        && let Some(why) = ops::too_old(&version)
    {
        return Err(EngineError::Server(why));
    }
    // Drives made by an earlier version move into the one entry (once).
    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    if let Err(e) = drive::relocate::run(&state, &account).await {
        tracing::warn!("the earlier drives not moved: {e}");
        state.notify(
            Some(account.id),
            None,
            "error",
            None,
            &format!("Your drives couldn't be moved: {e}"),
            None,
        )?;
    }
    let (events, mut changed) = mpsc::unbounded_channel();
    let cancel = Cancel::default();
    // Fetches for the drives' mounts, beside the rounds, on a connection of
    // their own; aborted with this task.
    let mut cancelling = tokio::task::JoinSet::new();
    #[cfg(any(target_os = "linux", windows))]
    let fetched = Arc::new(std::sync::atomic::AtomicBool::new(false));
    #[cfg(any(target_os = "linux", windows))]
    let fetcher = {
        let state = Arc::new(State::open(state_path)?);
        let (fetcher, serve) = drive::fetch::service(
            state,
            client.clone(),
            cancel.clone(),
            fetched.clone(),
            handle.stall,
        );
        // In the account's span: a fetch's lines say which account.
        cancelling.spawn(serve.in_current_span());
        fetcher
    };
    let mut f = Follower {
        state,
        account,
        client,
        positions: HashMap::new(),
        libraries: Vec::new(),
        announced: HashMap::new(),
        dirty: HashSet::new(),
        retry_at: None,
        full_at: HashMap::new(),
        heard_at: Heard::default(),
        skipped: Skipped::default(),
        holds: Holds::default(),
        recent: HashMap::new(),
        roots: HashMap::new(),
        watchers: HashMap::new(),
        events,
        offered: handle.offered.clone(),
        #[cfg(target_os = "macos")]
        provider: handle.provider.clone(),
        #[cfg(target_os = "macos")]
        provider_state: Arc::new(State::open(state_path)?),
        #[cfg(target_os = "macos")]
        served: HashMap::new(),
        #[cfg(target_os = "macos")]
        unchecked: HashMap::new(),
        #[cfg(target_os = "macos")]
        told: (Instant::now(), 0),
        #[cfg(target_os = "macos")]
        read_ahead: HashSet::new(),
        #[cfg(target_os = "macos")]
        materializing: Default::default(),
        stopped_at: HashMap::new(),
        recheck: handle.recheck,
        recent_for: handle.recent,
        marked: HashSet::new(),
        stopping: shutdown.clone(),
        cancel,
        #[cfg(any(target_os = "linux", windows))]
        mounts: HashMap::new(),
        #[cfg(any(target_os = "linux", windows))]
        drives: handle.drives.clone(),
        #[cfg(any(target_os = "linux", windows))]
        listed: HashSet::new(),
        #[cfg(any(target_os = "linux", windows))]
        listed_once: false,
        #[cfg(any(target_os = "linux", windows))]
        fetcher,
        seqs: HashMap::new(),
        #[cfg(any(target_os = "linux", windows))]
        freeing: HashSet::new(),
        limit_at: Instant::now(),
        #[cfg(any(target_os = "linux", windows))]
        fetched,
    };
    // The stop cancels the transfers in flight (aborted with this task).
    {
        let (mut stopping, cancel) = (shutdown.clone(), f.cancel.clone());
        cancelling.spawn(async move {
            if stopping.wait_for(|stop| *stop).await.is_ok() {
                cancel.cancel();
            }
        });
    }
    let mut feed = Box::pin(f.feed(Duration::ZERO)?);
    let mut woken = handle.woken.subscribe();
    // The feed's notices of an earlier attempt end with its first message.
    let mut answered = false;
    // Messages of changes that couldn't be read, in a row.
    let mut unread = 0;
    loop {
        f.watch()?;
        tokio::select! {
            message = feed.next() => match message {
                Some(Ok(FeedMessage::Libraries(libraries))) => {
                    tracing::debug!(libraries = libraries.len(), "the feed: libraries");
                    if !std::mem::replace(&mut answered, true) {
                        f.state.clear_feed_notices(f.account.id)?;
                    }
                    f.libraries(libraries).await?
                }
                Some(Ok(FeedMessage::Changes(changes))) => {
                    tracing::debug!(?changes, "the feed: changes");
                    if !std::mem::replace(&mut answered, true) {
                        f.state.clear_feed_notices(f.account.id)?;
                    }
                    match f.changes(changes).await {
                        // The server couldn't be asked about a node, or a
                        // folder's tree: this message isn't recorded. The feed
                        // is opened again from the recorded positions, and the
                        // server sends the changes again, as they are then.
                        Err(EngineError::Client(e)) if ask_again(&e) => {
                            tracing::warn!("the feed's changes not read, asked again: {e}");
                            unread += 1;
                            if unread == SAY_AFTER {
                                let said = format!(
                                    "the server's changes couldn't be read, asked again every 5 s: {e}"
                                );
                                f.state.notify_feed(f.account.id, &said)?;
                            }
                            feed.set(f.feed(RETRY)?);
                        }
                        done => {
                            done?;
                            if unread >= SAY_AFTER {
                                f.state.clear_feed_notices(f.account.id)?;
                            }
                            unread = 0;
                        }
                    }
                }
                Some(Err(e)) => {
                    if matches!(e.code(), Some("unauthenticated")) {
                        sign_out(&f.state, &f.account, "the server refused its app password")?;
                    } else {
                        // Said until the feed answers again: a redeploy's
                        // blip no longer stays on the screen.
                        f.state.notify_feed(f.account.id, &e.to_string())?;
                    }
                    return Ok(());
                }
                None => return Ok(()),
            },
            Some(pair) = changed.recv() => f.heard(pair),
            _ = woken.changed() => {
                // Settings may have changed (the limit, the default folder):
                // libraries offered are looked at again; every pair runs.
                f.account = f.state.account(f.account.id)?.unwrap_or(f.account);
                f.auto_sync().await?;
                for p in f.pairs()? {
                    f.dirty.insert(p.id);
                }
            }
            _ = tokio::time::sleep(Duration::from_secs(1)) => {}
            _ = shutdown.changed() => return Ok(()),
        }
        while let Ok(pair) = changed.try_recv() {
            f.heard(pair);
        }
        f.rounds().await?;
        #[cfg(any(target_os = "linux", windows))]
        f.free()?;
        f.keep_under_limit()?;
    }
}

impl Follower {
    /// The event feed from the pairs' recorded positions (and, read again,
    /// from where it announced every other library: one paired meanwhile must
    /// not start at its latest event), asked for after `wait`: inside the stream, so the engine's loop goes on meanwhile.
    fn feed(
        &self,
        wait: Duration,
    ) -> Result<impl Stream<Item = Result<FeedMessage, Error>> + use<>, StateError> {
        let mut after: BTreeMap<Uuid, api::Position> = self
            .positions
            .iter()
            .map(|(library, position)| (*library, *position))
            .collect();
        after.extend(self.pairs()?.iter().filter_map(|p| {
            p.position.map(|seq| {
                let event = p.position_event;
                (p.library, api::Position::Event { seq, event })
            })
        }));
        let events = self.client.events(after);
        Ok(futures::stream::once(async move {
            tokio::time::sleep(wait).await;
            events
        })
        .flatten())
    }

    fn heard(&mut self, pair: i64) {
        self.dirty.insert(pair);
    }

    /// How long ago the pair's watcher last reported a change (`None`: never).
    fn quiet(&self, pair: i64) -> Option<Duration> {
        self.heard_at
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&pair)
            .map(Instant::elapsed)
    }

    /// A pair's library is there (again): a pair its absence stopped runs,
    /// and its name and access are kept.
    fn library_there(&mut self, p: &Pair, name: &str, writable: bool) -> Result<(), StateError> {
        let for_its_library = matches!(p.stop, Some(Stop::AccessRemoved | Stop::LibraryDeleted));
        if for_its_library {
            self.state.set_stopped(p.id, None)?;
        }
        // Access given back: the stream doesn't replay what happened
        // meanwhile (a library gained follows from its last event), so the
        // pair would wait forever to catch up: it lists the library again. A
        // trashed library stayed in the feed, but a folder that arrived while
        // it was there couldn't be listed (its tree answers 404 in the trash):
        // listed again too.
        if for_its_library {
            self.state.reset_position(p.id)?;
        }
        self.state.set_library(p.id, name, writable)?;
        self.dirty.insert(p.id);
        Ok(())
    }

    fn pairs(&self) -> Result<Vec<Pair>, StateError> {
        Ok(self
            .state
            .pairs()?
            .into_iter()
            .filter(|p| p.account == self.account.id)
            .map(|p| self.local_side(p))
            .collect())
    }

    /// Each running drive served in the one entry of the drives folder (the
    /// FUSE mount, once the folder is bare, or the sync root's connection:
    /// made with the first, the root check stops the drives otherwise); one
    /// that stops stays listed, as a stopped sync pair's folder stays, and one
    /// removed leaves the list.
    #[cfg(any(target_os = "linux", windows))]
    fn mount(&mut self, pairs: &[Pair], running: &HashSet<i64>) -> Result<(), EngineError> {
        // Windows' callbacks tell a drive being removed from one a user deletes
        // by the state.
        #[cfg(windows)]
        self.drives.in_state(&self.state);
        // Dropped, a drive is no longer served: listed, its fetches refused.
        self.mounts.retain(|p, _| running.contains(p));
        let mine: HashSet<i64> = pairs
            .iter()
            .filter(|p| p.mode == Mode::Drive)
            .map(|p| p.id)
            .collect();
        for gone in self
            .listed
            .iter()
            .copied()
            .filter(|id| !mine.contains(id))
            .collect::<Vec<_>>()
        {
            self.drives.withdraw(gone);
            self.listed.remove(&gone);
        }
        // Drives not running are listed once the mount exists; with none
        // running, once at the start (a drive paused then is listed too).
        let first = !std::mem::replace(&mut self.listed_once, true);
        let drives_folder = self.state.drives_folder()?;
        for p in pairs.iter().filter(|p| p.mode == Mode::Drive) {
            let Some(folder) = self.state.pair(p.id)?.map(|p| p.path) else {
                continue;
            };
            // A drive made by 1.3.x is in a folder of its own, not in the
            // drives folder: not mounted over whatever that folder is.
            if folder.parent() != drives_folder.as_deref() {
                if running.contains(&p.id) {
                    self.stop(
                        p,
                        Stop::Folder(format!(
                            "{} isn't in the drives folder: it moves there when Theca starts again",
                            folder.display()
                        )),
                    )?;
                }
                continue;
            }
            if running.contains(&p.id) {
                if self.mounts.contains_key(&p.id) {
                    continue;
                }
                match drive::serve(&self.drives, p, &folder, self.fetcher.clone()) {
                    Ok(m) => {
                        self.mounts.insert(p.id, m);
                        self.listed.insert(p.id);
                    }
                    Err(why) => self.stop(p, Stop::Folder(why))?,
                }
            } else if !self.listed.contains(&p.id)
                && (first || self.drives.mounted())
                && self.drives.list(p, &folder).is_ok()
            {
                self.listed.insert(p.id);
            }
        }
        Ok(())
    }

    /// What a drive serves, busy for the rounds: a drive listed in the entry
    /// (of any account, running or not).
    #[cfg(any(target_os = "linux", windows))]
    fn busy_of(&self, pair: i64) -> Option<drive::busy::Busy> {
        self.drives.busy(pair)
    }

    /// What `theca free` asked, evicted now: a file open waits for the next
    /// pass (every second).
    #[cfg(any(target_os = "linux", windows))]
    fn free(&mut self) -> Result<(), EngineError> {
        let pairs: Vec<i64> = self.freeing.iter().copied().collect();
        for id in pairs {
            let (Some(p), Some(busy)) = (self.state.pair(id)?, self.busy_of(id)) else {
                self.freeing.remove(&id);
                continue;
            };
            if drive::free_now(&self.state, &p, Some(&busy))? == 0 {
                self.freeing.remove(&id);
            }
        }
        Ok(())
    }

    /// Drives' downloads kept under the drive limit (one per computer): the
    /// same choice over every drive in each account's engine, each evicting
    /// its own drives' files, least recently used first, never one open.
    #[cfg(any(target_os = "linux", windows))]
    fn keep_under_limit(&mut self) -> Result<(), EngineError> {
        use std::sync::atomic::Ordering;
        let now = Instant::now();
        if now < self.limit_at && !self.fetched.swap(false, Ordering::Relaxed) {
            return Ok(());
        }
        self.limit_at = now + Duration::from_secs(60);
        let limit = drive::limit(&self.state)?;
        let mut files = Vec::new();
        for p in self.state.pairs()? {
            if p.mode != Mode::Drive {
                continue;
            }
            let busy = self.busy_of(p.id);
            let own = p.account == self.account.id;
            for f in drive::downloaded(&self.state, &p, |rel| {
                busy.as_ref().is_some_and(|b| b.is_open(rel))
            })? {
                files.push(drive::Downloaded {
                    file: (own.then_some(p.id), f.file),
                    size: f.size,
                    used: f.used,
                    busy: f.busy,
                });
            }
        }
        for (pair, rel) in drive::evictions(files, limit) {
            let Some(pair) = pair else {
                continue;
            };
            let Some(busy) = self.busy_of(pair) else {
                continue;
            };
            let Some(_taken) = busy.try_take(&rel) else {
                continue;
            };
            let Some(p) = self.state.pair(pair)? else {
                continue;
            };
            let names: Vec<String> = rel
                .iter()
                .map(|n| n.to_string_lossy().into_owned())
                .collect();
            let (Some(root), Some(entry)) = (
                drive::root_of(&self.state, &p),
                self.state.entry_at(pair, p.root, &names)?,
            ) else {
                continue;
            };
            match drive::evict_synced(&root.join(&rel), &entry) {
                Ok(true) => tracing::debug!(pair, path = %rel.display(), "evicted"),
                Ok(false) => tracing::debug!(pair, path = %rel.display(), "edited since: kept"),
                Err(e) => tracing::warn!(pair, path = %rel.display(), "not evicted: {e}"),
            }
        }
        Ok(())
    }

    /// A macOS drive's round: no scan, no plan (the system holds the local
    /// side). The feed's states applied to its entries, the system told; its
    /// domain removed (System Settings, by hand): stopped.
    #[cfg(target_os = "macos")]
    async fn provider_round(&mut self, p: &Pair) -> Result<(), EngineError> {
        let domain = drive::provider::domain_of(&self.state)?;
        let enabled = theca_fileprovider::host::enabled(&domain.id);
        match &enabled {
            Err(e) if self.unchecked.get(&p.id) != Some(e) => {
                tracing::warn!(pair = p.id, "the drive not checked: {e}");
                self.unchecked.insert(p.id, e.clone());
            }
            Err(_) => {}
            Ok(_) => {
                if self.unchecked.remove(&p.id).is_some() {
                    tracing::info!(pair = p.id, "the drive checked again");
                }
            }
        }
        match enabled {
            Ok(None) => {
                let why = "the drive was removed from this Mac".to_owned();
                self.stop(p, Stop::Folder(why))?;
                return Ok(());
            }
            // Switched on: its folder is in the domain's, where the system put
            // it (`add` guessed it while it was off).
            Ok(Some(true)) => {
                if let Ok(folder) = theca_fileprovider::host::folder(&domain)
                    && let Some(name) = p.path.file_name()
                    && folder.join(name) != p.path
                {
                    self.state.set_pair_path(p.id, &folder.join(name), None)?;
                }
            }
            Ok(Some(false)) | Err(_) => {}
        }
        // A fresh listing wrote its own activity since `p` was read.
        let listed = p.position.is_none();
        if listed && !self.resync(p).await? {
            return Ok(());
        }
        self.materialize(p)?;
        let changed = drive::provider::apply_remote(&self.state, p)?;
        if changed && let Err(e) = theca_fileprovider::host::signal(&domain) {
            tracing::debug!(pair = p.id, "the system not told: {e}");
        }
        // Said when it changes (every Activity redraws the window and
        // tray), which also ends an error the pair stopped on.
        if p.activity != "up to date" || p.error.is_some() || listed || changed {
            self.state.set_activity(p.id, "up to date", true)?;
        }
        Ok(())
    }

    /// A macOS drive's files kept and not downloaded (a keep from Finder or
    /// `theca keep`, a file new in a kept folder): downloaded now by a read,
    /// on a thread of the drive's own (macOS's own eager download is a
    /// background task, which may wait long). Each file is tried once: one
    /// kept meanwhile joins, one freed meanwhile is left; a failed one waits
    /// for the drive's next round.
    #[cfg(target_os = "macos")]
    fn materialize(&self, p: &Pair) -> Result<(), EngineError> {
        use drive::provider::{kept_files, still_kept};
        fn locked(
            busy: &std::sync::Mutex<HashSet<i64>>,
        ) -> std::sync::MutexGuard<'_, HashSet<i64>> {
            busy.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
        }
        let Some(uuid) = self.state.pair_uuid(p.id)? else {
            return Ok(());
        };
        let materialized = self.provider.materialized(uuid);
        let mut wanted: Vec<_> = kept_files(&self.state, p)?
            .into_iter()
            .filter(|(node, _)| !materialized.contains(node))
            .collect();
        if wanted.is_empty() || !locked(&self.materializing).insert(p.id) {
            return Ok(());
        }
        let (state, provider, pair) = (
            self.provider_state.clone(),
            self.provider.clone(),
            p.clone(),
        );
        let busy = self.materializing.clone();
        let span = tracing::Span::current();
        std::thread::spawn(move || {
            let _in = span.enter();
            let mut tried = HashSet::new();
            loop {
                for (node, path) in wanted {
                    tried.insert(node);
                    if !matches!(still_kept(&state, &pair, node), Ok(true)) {
                        continue;
                    }
                    match theca_fileprovider::host::materialize(&path) {
                        Ok(()) => tracing::debug!(%node, "a kept file downloaded"),
                        Err(e) => tracing::warn!(%node, "a kept file not downloaded: {e}"),
                    }
                }
                // Looked at again with the drive still marked busy: a keep
                // made now either is in this listing or starts a thread.
                let mut busy = locked(&busy);
                let materialized = provider.materialized(uuid);
                wanted = kept_files(&state, &pair)
                    .unwrap_or_default()
                    .into_iter()
                    .filter(|(node, _)| !materialized.contains(node) && !tried.contains(node))
                    .collect();
                if wanted.is_empty() {
                    busy.remove(&pair.id);
                    return;
                }
            }
        });
        Ok(())
    }

    /// Each macOS drive listed to the extension, in the one domain: served
    /// while it runs, listed without fetching or uploading while it is paused or
    /// stopped; one removed leaves it.
    #[cfg(target_os = "macos")]
    fn serve(&mut self, pairs: &[Pair], running: &HashSet<i64>) {
        let mine: HashSet<i64> = pairs
            .iter()
            .filter(|p| p.mode == Mode::Drive)
            .map(|p| p.id)
            .collect();
        // A drive joining or leaving the list is something to show: the system
        // is told.
        let mut changed = false;
        for gone in self
            .served
            .keys()
            .copied()
            .filter(|id| !mine.contains(id))
            .collect::<Vec<_>>()
        {
            if let Some((uuid, _)) = self.served.remove(&gone) {
                self.provider.forget(uuid);
                changed = true;
            }
        }
        for p in pairs.iter().filter(|p| p.mode == Mode::Drive) {
            let active = running.contains(&p.id);
            let Ok(Some(uuid)) = self.state.pair_uuid(p.id) else {
                continue;
            };
            if self.served.get(&p.id) != Some(&(uuid, active)) {
                // The extension's socket, for every macOS drive of this
                // process: answered from the first one served, never by a
                // process with none.
                if self.provider.first_served() {
                    drive::provider::listen(
                        self.provider.clone(),
                        tokio::runtime::Handle::current(),
                    );
                    // Left disconnected by the last stop
                    // (theca/computer#120): served again, now that there is a
                    // socket to answer on (the extension retries its
                    // connection for a few seconds). In the background: the
                    // system's answers can take their time, and the engine
                    // doesn't wait for them.
                    #[cfg(target_os = "macos")]
                    drive::provider::reconnect_until_served(
                        self.provider.clone(),
                        self.provider_state.clone(),
                    );
                }
                self.provider.serve(
                    p,
                    uuid,
                    self.client.clone(),
                    self.provider_state.clone(),
                    self.cancel.clone(),
                    active,
                );
                changed |= !self.served.contains_key(&p.id);
                self.served.insert(p.id, (uuid, active));
            }
            // The drive's own folder read ahead once it is in the domain
            // (asked again every tick until the read-ahead is over, a burst
            // that left folders unread included): the first clicks.
            if active && !self.read_ahead.contains(&p.id) && self.provider.read_ahead_drive(uuid) {
                self.read_ahead.insert(p.id);
            }
        }
        // The system listed the domain before a drive was served, and the
        // signal that told it came to nothing (found on a runner: the drive's
        // folder never appeared): told again every 2 s until it has listed
        // the drive, 20 times at most (a domain switched off never will).
        if changed {
            self.told = (Instant::now() - Duration::from_secs(2), 0);
        }
        let again = self.told.1 < 20
            && self.told.0.elapsed() >= Duration::from_secs(2)
            && self.provider.unannounced();
        if (changed || again)
            && let Ok(domain) = drive::provider::domain_of(&self.state)
        {
            self.told = (Instant::now(), self.told.1 + 1);
            if let Err(e) = theca_fileprovider::host::signal(&domain) {
                tracing::debug!("the system not told of the drives: {e}");
            }
        }
    }

    /// macOS's drives kept under the drive limit, every minute: what the
    /// system says is downloaded, not kept, least recently used first,
    /// evicted by the system (it refuses an edit not uploaded, a file in use).
    #[cfg(target_os = "macos")]
    fn keep_under_limit(&mut self) -> Result<(), EngineError> {
        let now = Instant::now();
        if now < self.limit_at {
            return Ok(());
        }
        self.limit_at = now + Duration::from_secs(60);
        let limit = drive::limit(&self.state)?;
        let domain = drive::provider::domain_of(&self.state)?;
        let mut files = Vec::new();
        for p in self.pairs()?.into_iter().filter(|p| p.mode == Mode::Drive) {
            let Some(uuid) = self.state.pair_uuid(p.id)? else {
                continue;
            };
            let kept = self.state.kept(p.id)?;
            let used = self.state.used(p.id)?;
            for node in self.provider.materialized(uuid) {
                let Some(e) = self.state.entry(p.id, node)? else {
                    continue;
                };
                if !e.is_file || drive::provider::kept_here(&self.state, &p, &e, &kept)? {
                    continue;
                }
                files.push(drive::Downloaded {
                    file: (uuid, node),
                    size: u64::try_from(e.size).unwrap_or_default(),
                    used: used.get(&node).copied().unwrap_or_default(),
                    busy: false,
                });
            }
        }
        for (uuid, node) in drive::evictions(files, limit) {
            let item = drive::provider::item_id(uuid, Some(node));
            if let Err(e) = theca_fileprovider::host::evict(&domain, &item) {
                tracing::debug!(%node, "not evicted: {}", e.why);
            }
        }
        Ok(())
    }

    /// No drive limit to keep elsewhere (no drives).
    #[cfg(not(any(target_os = "linux", windows, target_os = "macos")))]
    fn keep_under_limit(&mut self) -> Result<(), EngineError> {
        Ok(())
    }

    /// A pair as its rounds see it: a FUSE drive's path is its backing
    /// folder (its own folder is the mount, served from it).
    fn local_side(&self, p: Pair) -> Pair {
        #[cfg(target_os = "linux")]
        if p.mode == Mode::Drive
            && let Some(path) = drive::backing(&self.state, p.id)
        {
            return Pair { path, ..p };
        }
        p
    }

    /// A watcher and an open handle for each running pair; none for the others.
    fn watch(&mut self) -> Result<(), EngineError> {
        let pairs = self.pairs()?;
        let running: HashSet<i64> = pairs
            .iter()
            .filter(|p| !p.paused && p.stop.is_none())
            .map(|p| p.id)
            .collect();
        let paths: HashMap<i64, &PathBuf> = pairs.iter().map(|p| (p.id, &p.path)).collect();
        let moved: Vec<i64> = self
            .watchers
            .iter()
            .filter(|(id, (path, _))| paths.get(id).is_some_and(|now| *now != path))
            .map(|(id, _)| *id)
            .collect();
        for id in moved {
            self.watchers.remove(&id);
            self.roots.remove(&id);
        }
        self.watchers.retain(|p, _| running.contains(p));
        self.roots.retain(|p, _| running.contains(p));
        #[cfg(any(target_os = "linux", windows))]
        self.mount(&pairs, &running)?;
        #[cfg(target_os = "macos")]
        self.serve(&pairs, &running);
        for p in pairs.iter().filter(|p| running.contains(&p.id)) {
            if !self.roots.contains_key(&p.id)
                && let Ok(file) = open_dir(&p.path)
            {
                self.roots.insert(p.id, file);
            }
            if !self.watchers.contains_key(&p.id) {
                let events = self.events.clone();
                let heard_at = self.heard_at.clone();
                let skipped = self.skipped.clone();
                let id = p.id;
                // Events only mark the pair dirty: the next round (within a
                // second) scans, and files still being written wait for it.
                // No debouncer: notify-debouncer-full drops a file created
                // then deleted, which FSEvents reports in one event. Reads
                // aren't changes (a file closed after writing is): on Linux,
                // a round's own scan opens every folder (inotify's OPEN), and
                // would wake the pair again.
                let watcher =
                    notify::recommended_watcher(move |e: notify::Result<notify::Event>| {
                        let relevant = match &e {
                            Err(_) => true,
                            Ok(e) => changes(&e.kind) && !below_skipped(&skipped, id, &e.paths),
                        };
                        if relevant {
                            heard(&heard_at, id);
                            let _ = events.send(id);
                        }
                    });
                let watched = watcher.and_then(|mut w| {
                    // The real path: FSEvents reports events under it, and
                    // a folder reached through a symlink (macOS's /var is
                    // /private/var) would otherwise hear nothing.
                    let real = p.path.canonicalize().unwrap_or_else(|_| p.path.clone());
                    w.watch(&real, RecursiveMode::Recursive)?;
                    Ok(w)
                });
                if watched.is_err() {
                    self.state.notify(Some(p.account), Some(p.id), "info", None,
                        "changes are noticed by a full scan every hour (the folder can't be watched)", None)?;
                }
                self.watchers.insert(p.id, (p.path.clone(), watched.ok()));
                self.dirty.insert(p.id);
            }
        }
        Ok(())
    }

    async fn libraries(&mut self, libraries: Vec<api::FeedLibrary>) -> Result<(), EngineError> {
        for l in &libraries {
            let (seq, event) = (l.position, l.event);
            self.positions
                .insert(l.id, api::Position::Event { seq, event });
            self.announced.insert(l.id, l.position);
        }
        for p in self.pairs()? {
            match libraries.iter().find(|l| l.id == p.library) {
                None => self.stop(&p, Stop::AccessRemoved)?,
                Some(l) if l.trashed => self.stop(&p, Stop::LibraryDeleted)?,
                Some(l) => {
                    self.library_there(&p, &l.name, l.writable)?;
                    // A server restored from a backup: its tree is older than
                    // the base, so the resync has no base (wiki: Sync client,
                    // Reconciliation).
                    if l.reset {
                        self.state.forget_base(p.id)?;
                    }
                }
            }
        }
        self.libraries = libraries;
        self.auto_sync().await?;
        Ok(())
    }

    /// What is at a pair's path, to tell whether it changed since it stopped:
    /// its root's ID and, for a FUSE drive, what its own folder holds (emptied,
    /// it mounts).
    fn at_path(&self, p: &Pair) -> Result<Option<String>, StateError> {
        let here = local::root_id(&p.path);
        #[cfg(target_os = "linux")]
        let here = match (p.mode, self.state.pair(p.id)?) {
            (Mode::Drive, Some(own)) => Some(format!(
                "{here:?} {:?}",
                own.path.parent().and_then(drive::fuse::listing)
            )),
            _ => here,
        };
        Ok(here)
    }

    fn stop(&mut self, p: &Pair, stop: Stop) -> Result<(), StateError> {
        // Checked again for a resume once what is at its path changes, or
        // after a while.
        let here = self.at_path(p)?;
        self.stopped_at.insert(p.id, (here, Instant::now()));
        if p.stop.as_ref() != Some(&stop) {
            let why = stop.reason();
            // Headless, the log is where it shows. What stops a pair is its folder or its
            // library (gone, unreadable, renamed): the user's, not an error report.
            tracing::warn!(pair = p.id, path = %p.path.display(), "stopped syncing: {why}");
            self.state.set_stopped(p.id, Some(&stop))?;
            self.state
                .set_activity(p.id, &format!("stopped: {why}"), false)?;
            self.state.notify(
                Some(p.account),
                Some(p.id),
                "error",
                Some(&p.path.to_string_lossy()),
                &format!("stopped: {why} (the local files stay)"),
                None,
            )?;
        }
        Ok(())
    }

    /// The libraries the account sees and doesn't sync or mount: listed
    /// (`Update::Offered`, the window; `libraries`, the CLI). One new to the
    /// account (not in `seen`) gets its `new_libraries` once, then is seen:
    /// synced into the default folder (up to the size limit: notified above
    /// it), a drive (where one can't be: an error notice), notified, or only
    /// listed.
    async fn auto_sync(&mut self) -> Result<(), EngineError> {
        // The account as it is now: its choice and folder are settings.
        if let Some(account) = self.state.account(self.account.id)? {
            self.account = account;
        }
        let pairs = self.pairs()?;
        let seen = self.state.seen(self.account.id)?;
        let candidates: Vec<api::FeedLibrary> = self
            .libraries
            .iter()
            .filter(|l| !l.trashed && !pairs.iter().any(|p| p.library == l.id))
            .cloned()
            .collect();
        let others: Vec<(Uuid, String)> = self
            .libraries
            .iter()
            .map(|o| (o.id, o.name.clone()))
            .collect();
        // Every account's folders: two accounts may share a default folder.
        let mut taken: Vec<PathBuf> = self.state.pairs()?.iter().map(|p| p.path.clone()).collect();
        let mut offered = Vec::new();
        for l in candidates {
            let Ok(info) = self.client.library(l.id).await else {
                continue;
            };
            let new = !seen.contains(&l.id);
            let acted = match (new, self.account.new_libraries) {
                (false, _) => Acted::Listed,
                (true, NewLibraries::Silent) => Acted::Listed,
                (true, NewLibraries::Notify) => {
                    self.notify_new(&l.name);
                    Acted::Listed
                }
                (true, NewLibraries::Sync) => {
                    let acted = self.sync_new(&l, info.size, &others, &mut taken).await?;
                    if acted == Acted::Listed {
                        self.notify_new(&l.name);
                    }
                    acted
                }
                (true, NewLibraries::Drive) => self.drive_new(&l).await?,
            };
            // Seen once decided: a disk full, a network failure, is tried
            // again the next time (1.1.0 retried every pass too).
            if new && acted != Acted::Again {
                self.state.see(self.account.id, &[l.id])?;
            }
            if acted != Acted::Added {
                offered.push(Offer {
                    library: l.id,
                    name: l.name.clone(),
                    size: info.size,
                });
            }
        }
        self.offered
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(self.account.id, offered.clone());
        self.state.publish(Update::Offered {
            account: self.account.id,
            libraries: offered,
        });
        Ok(())
    }

    /// A new library said (the window shows an OS notification).
    fn notify_new(&self, name: &str) {
        tracing::info!(library = name, "a new library, listed");
        self.state.publish(Update::NewLibrary {
            account: self.account.id,
            name: name.to_owned(),
        });
    }

    /// A new library synced into the default folder: added; listed (to be
    /// notified) when it is over the size limit (0: any), its folder holds
    /// files or isn't one a pair may have; again later when the disk has no
    /// room or the folder can't be made.
    async fn sync_new(
        &mut self,
        l: &api::FeedLibrary,
        size: i64,
        others: &[(Uuid, String)],
        taken: &mut Vec<PathBuf>,
    ) -> Result<Acted, EngineError> {
        let limit = self.account.auto_sync_limit;
        let path = ops::default_path(
            &self.client,
            &self.account.default_folder,
            (l.id, &l.name, l.organization),
            others,
            taken,
        )
        .await;
        let fits = limit == 0 || size <= limit;
        // A folder already there with content: listed, never merged unasked.
        let occupied = std::fs::read_dir(&path).is_ok_and(|mut d| d.next().is_some());
        if !fits || occupied || ops::check_path(&self.state, &path, None).is_err() {
            return Ok(Acted::Listed);
        }
        // Created here, last: the pair's folder must exist before its first
        // round (it would stop as missing otherwise).
        if !ops::has_room(&path, size) || std::fs::create_dir_all(&path).is_err() {
            tracing::info!(library = l.name, path = %path.display(), "not synced yet: no room, or no folder");
            return Ok(Acted::Again);
        }
        let id = self.state.add_pair(&Pair {
            id: 0,
            account: self.account.id,
            library: l.id,
            root: l.root,
            library_name: l.name.clone(),
            path: path.clone(),
            root_file_id: None,
            position: None,
            position_event: None,
            paused: false,
            stop: None,
            writable: l.writable,
            activity: String::new(),
            error: None,
            synced_at: None,
            mode: Mode::Sync,
        })?;
        self.state.notify(
            Some(self.account.id),
            Some(id),
            "info",
            Some(&path.to_string_lossy()),
            &format!("{} is now synced here", l.name),
            None,
        )?;
        self.state
            .set_pair_path(id, &path, local::root_id(&path).as_deref())?;
        taken.push(path);
        self.dirty.insert(id);
        Ok(Acted::Added)
    }

    /// A new library added as a drive; where one can't be, an error notice
    /// naming it and why, never synced instead; the add failing (the
    /// server, the keychain), the notice too, and again later.
    async fn drive_new(&mut self, l: &api::FeedLibrary) -> Result<Acted, EngineError> {
        let (refused, acted) = match crate::drive::unavailable() {
            Some(why) => (why, Acted::Listed),
            None => match ops::add(
                &self.state,
                &self.account,
                &l.id.to_string(),
                None,
                false,
                Mode::Drive,
            )
            .await
            {
                Ok(pair) => {
                    self.state.notify(
                        Some(self.account.id),
                        Some(pair.id),
                        "info",
                        Some(&pair.path.to_string_lossy()),
                        &format!("{} is now a drive here", l.name),
                        None,
                    )?;
                    self.dirty.insert(pair.id);
                    return Ok(Acted::Added);
                }
                Err(e) => (e.to_string(), Acted::Again),
            },
        };
        self.state.notify(
            Some(self.account.id),
            None,
            "error",
            None,
            &format!("{} not added as a drive: {refused}", l.name),
            None,
        )?;
        Ok(acted)
    }

    async fn changes(&mut self, changes: api::Changes) -> Result<(), EngineError> {
        let pairs = self.pairs()?;
        // States per pair.
        let mut states: HashMap<i64, Vec<(Uuid, Option<RemoteState>)>> = HashMap::new();
        for change in changes.entries {
            match change.kind {
                api::ResourceKind::Library => {
                    let Some(p) = pairs.iter().find(|p| p.library == change.id) else {
                        continue;
                    };
                    match &change.state {
                        None => self.stop(p, Stop::AccessRemoved)?,
                        Some(s) if s.trashed => self.stop(p, Stop::LibraryDeleted)?,
                        Some(s) => self.library_there(p, &s.name, p.writable)?,
                    }
                }
                api::ResourceKind::Node => {
                    let mut targets: Vec<i64> = match &change.state {
                        Some(s) => pairs
                            .iter()
                            .filter(|p| p.library == s.library)
                            .map(|p| p.id)
                            .collect(),
                        None => Vec::new(),
                    };
                    // Gone (or moved to another library): the pairs that knew it.
                    for p in self.state.pairs_of_node(change.id)? {
                        if pairs.iter().any(|x| x.id == p) && !targets.contains(&p) {
                            targets.push(p);
                        }
                    }
                    for pair in targets {
                        let p = pairs.iter().find(|p| p.id == pair).expect("filtered");
                        let state = change
                            .state
                            .as_ref()
                            .filter(|s| s.library == p.library)
                            .map(|s| {
                                remote_state(
                                    s.parent.unwrap_or_default(),
                                    s.name.clone(),
                                    s.is_file,
                                    s.current_version,
                                    s.size,
                                    s.modified,
                                )
                            });
                        states.entry(pair).or_default().push((change.id, state));
                    }
                }
                api::ResourceKind::Unknown => {}
            }
        }
        let position = |library: &Uuid| {
            changes.positions.get(library).map(|&seq| {
                let event = changes.events.get(library).copied();
                api::Position::Event { seq, event }
            })
        };
        for library in changes.positions.keys() {
            self.positions
                .insert(*library, position(library).expect("listed"));
        }
        for p in pairs.iter().filter(|p| p.position.is_some()) {
            let mut list = states.remove(&p.id).unwrap_or_default();
            let position = position(&p.library);
            if list.is_empty() && position.is_none() {
                continue;
            }
            self.check_recent(p.id, &mut list).await?;
            // A folder this pair doesn't know: its content isn't in the feed
            // (a copy, a restore, an arrival): its tree is listed.
            let mut listed = Vec::new();
            for (node, state) in &list {
                if let Some(s) = state
                    && !s.is_file
                    && !self.state.knows(p.id, *node)?
                {
                    match self.tree(*node).await {
                        Ok(below) => listed.extend(below),
                        // Gone since: a later message says so.
                        Err(Error::Api { status: 404, .. }) => {}
                        Err(e) => return Err(e.into()),
                    }
                }
            }
            list.extend(listed);
            self.state.record_feed(p.id, &list, position)?;
            self.dirty.insert(p.id);
        }
        Ok(())
    }

    /// Remote states about nodes this client changed may predate the change:
    /// one that shows the node as it was left is that change's own message,
    /// and for any other the server is asked for the node as it is now (an
    /// error fails the message: neither state is believed). Not found while
    /// the feed said it exists: no state at all, neither the old one nor
    /// "gone" (its library may only be in the trash, a deleted file would be
    /// deleted locally): a later message says what became of it.
    async fn check_recent(
        &mut self,
        pair: i64,
        list: &mut Vec<(Uuid, Option<RemoteState>)>,
    ) -> Result<(), EngineError> {
        let (now, at_least) = (Instant::now(), self.recent_for);
        let recent = self.recent.entry(pair).or_default();
        recent.retain(|_, changed| changed.protects(now, at_least));
        let mut unknown = HashSet::new();
        for (node, state) in list.iter_mut() {
            let Some(changed) = recent.get_mut(node) else {
                continue;
            };
            if shows(state.as_ref(), self.state.entry(pair, *node)?.as_ref()) {
                changed.shown = true;
                continue;
            }
            match self.client.node(*node).await {
                Ok(info) => {
                    *state = Some(remote_state(
                        info.parent.unwrap_or_default(),
                        info.name,
                        info.is_file,
                        info.current_version,
                        info.size,
                        info.modified,
                    ));
                }
                Err(Error::Api { status: 404, .. }) if state.is_some() => {
                    unknown.insert(*node);
                }
                Err(Error::Api { status: 404, .. }) => {}
                Err(e) => return Err(e.into()),
            }
        }
        list.retain(|(node, _)| !unknown.contains(node));
        Ok(())
    }

    /// A folder's tree, as remote states.
    async fn tree(&self, folder: Uuid) -> Result<Vec<(Uuid, Option<RemoteState>)>, Error> {
        tree(&self.client, folder).await
    }

    /// Rounds for the pairs that need one.
    async fn rounds(&mut self) -> Result<(), EngineError> {
        let now = Instant::now();
        if self.retry_at.is_some_and(|at| at <= now) {
            self.retry_at = None;
            for p in self.pairs()? {
                self.dirty.insert(p.id);
            }
        }
        for p in self.pairs()? {
            // A macOS drive: no scan (the system holds its folder), its
            // rounds when something changes.
            #[cfg(target_os = "macos")]
            if p.mode == Mode::Drive {
                continue;
            }
            // The hourly full scan; and a folder gone (renamed: followed)
            // without the watcher, which watches its old path, telling.
            if self.full_at.get(&p.id).is_none_or(|at| *at <= now) || !p.path.is_dir() {
                self.dirty.insert(p.id);
            }
        }
        let seqs = self.state.seqs()?;
        for p in self.pairs()? {
            if self
                .seqs
                .get(&p.id)
                .is_some_and(|seen| Some(seen) != seqs.get(&p.id))
            {
                self.dirty.insert(p.id);
                #[cfg(any(target_os = "linux", windows))]
                self.freeing.insert(p.id);
            }
        }
        self.seqs = seqs;
        // A pair stopped for its folder resumes once the folder passes the
        // root check again: what a Resume by hand did.
        for p in self.pairs()? {
            if p.paused || !p.stopped_for_its_folder() {
                self.stopped_at.remove(&p.id);
                continue;
            }
            let here = self.at_path(&p)?;
            // Looked at again once what is there changed, or after a while: a
            // stop that passes by itself changes nothing there.
            if !recheck_due(
                self.stopped_at.get(&p.id),
                &here,
                Instant::now(),
                self.recheck,
            ) {
                continue;
            }
            self.stopped_at.insert(p.id, (here, Instant::now()));
            // A folder that passes the root check but can't be listed would
            // stop again at once: it stays stopped, and nothing is said.
            if let Ok(back) = self.root(&p).await?
                && (!local::carries_marker(p.mode) || std::fs::read_dir(&back.path).is_ok())
            {
                self.state.set_stopped(back.id, None)?;
                self.state.notify(
                    Some(back.account),
                    Some(back.id),
                    "info",
                    Some(&back.path.to_string_lossy()),
                    "the folder is back: syncing again",
                    None,
                )?;
                self.dirty.insert(back.id);
            }
        }
        let due = self.holds.due(Instant::now(), |pair| self.quiet(pair));
        self.dirty.extend(due);
        let dirty: Vec<i64> = self.dirty.drain().collect();
        for id in dirty {
            if *self.stopping.borrow() {
                break;
            }
            let Some(p) = self.state.pair(id)?.map(|p| self.local_side(p)) else {
                // A pair removed holds nothing.
                self.holds.forget(id);
                continue;
            };
            if p.paused || p.stop.is_some() {
                self.holds.forget(id);
                continue;
            }
            let Some(&announced) = self.announced.get(&p.library) else {
                // Not connected yet: nothing known of the remote side.
                continue;
            };
            if p.position.is_some_and(|pos| pos < announced) {
                // Catching up: the feed's next batches bring it.
                continue;
            }
            let pair = tracing::info_span!("pair", id = p.id, library = %p.library_name);
            let round = tracing::info_span!(parent: &pair, "round");
            match self.round(&p).instrument(round).await {
                Ok(()) => {}
                Err(EngineError::Client(e)) if matches!(e.code(), Some("unauthenticated")) => {
                    return Err(EngineError::Client(e));
                }
                Err(EngineError::Client(e)) => {
                    self.state.set_activity(p.id, "offline", false)?;
                    tracing::warn!(pair = p.id, "round failed: {e}");
                    self.retry_at = Some(Instant::now() + RETRY);
                }
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    async fn round(&mut self, p: &Pair) -> Result<(), EngineError> {
        tracing::debug!("round");
        #[cfg(target_os = "macos")]
        if p.mode == Mode::Drive {
            return self.provider_round(p).await;
        }
        let p = match self.root(p).await? {
            Ok(p) => p,
            Err(why) => {
                self.stop(p, Stop::Folder(why))?;
                return Ok(());
            }
        };
        self.mark(&p)?;
        if p.position.is_none() && !self.resync(&p).await? {
            return Ok(());
        }
        self.full_at.insert(p.id, Instant::now() + FULL_SCAN);
        self.state.set_activity(p.id, "syncing", false)?;
        let base = self.state.entries(p.id)?;
        let remote = self.state.remote(p.id)?;
        let drive = p.mode == Mode::Drive;
        let kept = if drive {
            self.state.kept(p.id)?
        } else {
            HashSet::new()
        };
        let path = p.path.clone();
        // An ignored folder is scanned only where the server has something.
        let known = crate::plan::known_paths(p.root, &base, &remote);
        let mut scan = match tokio::task::spawn_blocking(move || {
            if drive {
                crate::drive::scan(&path, &known)
            } else {
                local::scan_entering(&path, &known)
            }
        })
        .await
        {
            Ok(Ok(scan)) => scan,
            _ => {
                // Renamed or removed during this round: the root check says
                // which (followed, or stopped as missing); the next round
                // runs from there. Unreadable where it is: stopped as such.
                match self.root(&p).await? {
                    Ok(now) if now.path != p.path => {
                        self.dirty.insert(p.id);
                    }
                    Ok(_) => self.stop(&p, Stop::Folder("the folder can't be read".into()))?,
                    Err(why) => self.stop(&p, Stop::Folder(why))?,
                }
                return Ok(());
            }
        };
        // A drive's fetch recorded between the base and the scan: the scan
        // shows the file downloaded, the base still a placeholder, and the
        // plan would read that as an edit (sent up, a pending remote delete
        // undone). The next round plans from both after it.
        if drive && self.state.entries(p.id)? != base {
            self.dirty.insert(p.id);
            return Ok(());
        }
        let real = p.path.canonicalize().unwrap_or_else(|_| p.path.clone());
        self.skipped
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(
                p.id,
                scan.not_entered
                    .iter()
                    .map(|path| real.join(path.replace('/', std::path::MAIN_SEPARATOR_STR)))
                    .collect(),
            );
        let planned = |scan: &local::Scan| {
            plan(&Input {
                root: p.root,
                base: &base,
                scan,
                remote: &remote,
                writable: p.writable,
                drive,
                kept: &kept,
            })
        };
        let mut plan = planned(&scan);
        // Something to trash, and ignored folders the scan didn't enter: what
        // was synced may have moved in there (no deletion). Their file IDs,
        // read now only.
        let trashes = |plan: &crate::plan::Plan| {
            plan.actions
                .iter()
                .any(|a| matches!(a, Action::RemoteTrash { .. }))
        };
        if trashes(&plan) && !scan.not_entered.is_empty() {
            let (root, folders) = (p.path.clone(), scan.not_entered.clone());
            if let Ok(ids) =
                tokio::task::spawn_blocking(move || local::ids_below(&root, &folders)).await
            {
                scan.hidden_ids = ids;
                plan = planned(&scan);
            }
        }
        let trashes: HashSet<Uuid> = plan
            .actions
            .iter()
            .filter_map(|a| match a {
                Action::RemoteTrash { node } => Some(*node),
                _ => None,
            })
            .collect();
        let held = self
            .holds
            .hold(p.id, trashes, self.quiet(p.id), Instant::now());
        if held {
            plan.actions
                .retain(|a| !matches!(a, Action::RemoteTrash { .. }));
        }
        #[cfg(any(target_os = "linux", windows))]
        let busy = self.mounts.get(&p.id).map(|m| &m.busy);
        #[cfg(not(any(target_os = "linux", windows)))]
        let busy = None;
        let tally = Tally::planned(&plan, &scan);
        let executor = Executor::new(&self.client, &self.state, &p, &self.cancel, &self.stopping)?
            .with_busy(busy)
            .with_progress(tally.as_ref());
        let outcome =
            transferring(&self.state, p.id, tally.as_ref(), executor.run(plan, &scan)).await?;
        let recent = self.recent.entry(p.id).or_default();
        note_changed(recent, &outcome.touched, Instant::now());
        if !outcome.trashed.is_empty() {
            let undo: Vec<String> = outcome.trashed.iter().map(Uuid::to_string).collect();
            self.state.notify(
                Some(p.account),
                Some(p.id),
                "info",
                None,
                &format!(
                    "{} moved to the trash of {}",
                    plural(outcome.trashed.len(), "item"),
                    p.library_name
                ),
                Some(&undo.join(" ")),
            )?;
        }
        if outcome.again {
            self.retry_at = Some(Instant::now() + RETRY);
            self.state.set_activity(p.id, "syncing", false)?;
        } else if held {
            self.state.set_activity(p.id, "syncing", false)?;
        } else {
            self.state.set_activity(p.id, "up to date", true)?;
        }
        // A moved drive's kept files, kept again once their placeholders are.
        #[cfg(windows)]
        if p.mode == Mode::Drive {
            drive::relocate::repin(&self.state, &p);
        }
        Ok(())
    }

    /// The pair's folder, checked: the same folder as before (its file ID),
    /// followed if renamed while watched, or its disk remounted on another
    /// device number if its files vouch for it; otherwise why not (the caller
    /// stops the pair, or leaves a stopped one as it is).
    async fn root(&mut self, p: &Pair) -> Result<Result<Pair, String>, StateError> {
        // FUSE drives with nothing mounted: the drives folder must be bare.
        #[cfg(target_os = "linux")]
        if p.mode == Mode::Drive
            && let Some(folder) = self.state.drives_folder()?
            && let Err(why) = self.drives.bare_unless_mounted(&folder)
        {
            return Ok(Err(why));
        }
        // A Windows drive whose sync root was unregistered (an uninstall, by
        // hand): every placeholder would read as deleted.
        #[cfg(windows)]
        if p.mode == Mode::Drive && !drive::cloud::registered(&self.state) {
            return Ok(Err(format!(
                "{} isn't a drive for Windows anymore (its sync root was removed)",
                p.path.display()
            )));
        }
        let here = local::root_id(&p.path);
        let same = match (&here, &p.root_file_id) {
            (Some(here), Some(known)) => here == known,
            (Some(_), None) => true,
            (None, _) => false,
        };
        if same && p.path.is_dir() {
            return Ok(Ok(p.clone()));
        }
        // A FUSE drive's backing folder is Theca's own, a Windows drive's
        // folder its sync root: never followed.
        #[cfg(target_os = "linux")]
        if p.mode == Mode::Drive {
            return self.backing_root(p, here.as_deref());
        }
        #[cfg(windows)]
        if p.mode == Mode::Drive {
            return Ok(Err(format!("{} is missing or replaced", p.path.display())));
        }
        // Its marker says it is this pair's folder, whatever device or inode it
        // has now; a remount (the same inode on another device) is the fallback
        // for a folder with none. Neither says its files are the ones synced.
        let marked = match (local::carries_marker(p.mode), self.state.pair_uuid(p.id)?) {
            (true, Some(uuid)) => local::marker(&p.path, uuid) == local::Marker::Matches,
            _ => false,
        };
        tracing::debug!(pair = p.id, path = %p.path.display(), ?here, known = ?p.root_file_id, marked,
            held = ?self.roots.get(&p.id).map(filepath::FilePath::path), "root changed");
        if let (Some(here), Some(known)) = (&here, &p.root_file_id)
            && local::moved_disk(known, here, marked)
            && p.path.is_dir()
        {
            let path = p.path.clone();
            let scan = tokio::task::spawn_blocking(move || local::scan(&path)).await;
            let base = self.state.entries(p.id)?;
            if let Ok(Ok(scan)) = scan
                && crate::plan::same_disk(&base, &scan)
            {
                self.state.set_pair_path(p.id, &p.path, Some(here))?;
                // Said to the log, not the user: on a machine whose disks are
                // numbered at each boot, it would be a notice at every start.
                tracing::info!(pair = p.id, path = %p.path.display(), marked,
                    "the folder's disk was mounted again: followed");
                // Watched and held anew: the old ones were on the gone mount.
                self.watchers.remove(&p.id);
                self.roots.remove(&p.id);
                return Ok(self.state.pair(p.id)?.ok_or_else(String::new));
            }
            return Ok(Err(format!(
                "the disk at {} doesn't match the one synced: if it is that one, locate it",
                p.path.display()
            )));
        }
        // Renamed or moved while held open: where is it now?
        if let Some(moved) = self
            .roots
            .get(&p.id)
            .and_then(|f| filepath::FilePath::path(f).ok())
            && moved != p.path
            && moved.is_dir()
            && local::root_id(&moved) == p.root_file_id
        {
            if in_trash(&moved) {
                return Ok(Err("the folder was moved to the trash".into()));
            }
            // Never into or around another pair's folder, as when added.
            if let Err(e) = ops::check_path(&self.state, &moved, Some(p.id)) {
                return Ok(Err(format!("moved to {}: {e}", moved.display())));
            }
            self.state
                .set_pair_path(p.id, &moved, p.root_file_id.as_deref())?;
            self.state.notify(
                Some(p.account),
                Some(p.id),
                "info",
                Some(&moved.to_string_lossy()),
                &format!("the folder moved from {}: followed", p.path.display()),
                None,
            )?;
            self.watchers.remove(&p.id);
            return Ok(self.state.pair(p.id)?.ok_or_else(String::new));
        }
        Ok(Err(format!("{} is missing", p.path.display())))
    }

    /// A FUSE drive's backing folder, whose root ID isn't the one recorded
    /// (`here`: its ID now, none when it is gone). It is Theca's own, in the
    /// data folder beside the state: never the user's, never moved by them. Its
    /// own marker, or the same inode on another device (the disk's numbers
    /// change at a boot: NVMe, btrfs), is that folder, and nothing more is asked
    /// of its files, an empty drive's included; a marker of another drive, or
    /// anything else, stops it.
    #[cfg(target_os = "linux")]
    fn backing_root(
        &mut self,
        p: &Pair,
        here: Option<&str>,
    ) -> Result<Result<Pair, String>, StateError> {
        let gone = || {
            Ok(Err(format!(
                "its files kept by Theca ({}) are missing or replaced",
                p.path.display()
            )))
        };
        let (Some(here), Some(stored), Some(uuid)) =
            (here, self.state.pair(p.id)?, self.state.pair_uuid(p.id)?)
        else {
            return gone();
        };
        if !p.path.is_dir() {
            return gone();
        }
        let marker = local::marker(&p.path, uuid);
        let remounted = p
            .root_file_id
            .as_deref()
            .is_some_and(|known| local::remounted(known, here));
        if marker == local::Marker::Other || (marker == local::Marker::Missing && !remounted) {
            return gone();
        }
        // The stored path is the mount's: only the folder's ID changes.
        self.state.set_pair_path(p.id, &stored.path, Some(here))?;
        tracing::info!(pair = p.id, path = %p.path.display(), ?marker,
            "the drive's folder is on another device: followed");
        // Held anew: the old handle was on the folder as it was numbered.
        self.watchers.remove(&p.id);
        self.roots.remove(&p.id);
        Ok(self
            .state
            .pair(p.id)?
            .map(|p| self.local_side(p))
            .ok_or_else(String::new))
    }

    /// The pair's marker written in its folder when it isn't there or isn't
    /// its own (a pair from before markers, one the user deleted it from, a
    /// folder copied from another pair's), once the root check passed: **once
    /// for each pair while this engine runs**, never again. It is for the next
    /// start, a reboot's: written back at each round it would meet a user's
    /// `rm -rf` of the folder between its files and its `rmdir` ("Directory not
    /// empty"). A folder that can't take it (read-only) goes on without, said
    /// once (once is all it is tried).
    fn mark(&mut self, p: &Pair) -> Result<(), StateError> {
        if !local::carries_marker(p.mode) || !self.marked.insert(p.id) {
            return Ok(());
        }
        let Some(uuid) = self.state.pair_uuid(p.id)? else {
            return Ok(());
        };
        if local::marker(&p.path, uuid) == local::Marker::Matches {
            return Ok(());
        }
        match local::write_marker(&p.path, uuid) {
            Ok(()) => tracing::info!(pair = p.id, path = %p.path.display(), "marker written"),
            Err(e) => {
                tracing::info!(pair = p.id, path = %p.path.display(), "no marker written: {e}");
            }
        }
        Ok(())
    }

    /// Lists the library's tree as its remote state (a reset, a lost state, a
    /// first sync), from the position the feed announced before the listing.
    /// False: no position known yet.
    async fn resync(&mut self, p: &Pair) -> Result<bool, EngineError> {
        let Some(&position) = self.positions.get(&p.library) else {
            return Ok(false);
        };
        self.state
            .set_activity(p.id, "listing the library", false)?;
        let listed = self.tree(p.root).await?;
        let present: HashSet<Uuid> = listed.iter().map(|(n, _)| *n).collect();
        let mut states = listed;
        for e in self.state.entries(p.id)? {
            if !present.contains(&e.node) {
                states.push((e.node, None));
            }
        }
        self.state.record_remote(p.id, &states, Some(position))?;
        Ok(true)
    }
}

/// A folder's whole tree on the server, as remote states (a resync's listing).
pub async fn tree(
    client: &Client,
    folder: Uuid,
) -> Result<Vec<(Uuid, Option<RemoteState>)>, Error> {
    let mut lines = Box::pin(client.tree(folder).await?);
    let mut ids: HashMap<String, Uuid> = HashMap::new();
    let mut states = Vec::new();
    while let Some(node) = lines.next().await {
        let node = node?;
        let (parent, name) = match node.path.rsplit_once('/') {
            Some((up, name)) => (ids.get(up).copied().unwrap_or(folder), name.to_owned()),
            None => (folder, node.path.clone()),
        };
        ids.insert(node.path.clone(), node.id);
        states.push((
            node.id,
            Some(remote_state(
                parent,
                name,
                node.is_file,
                node.current_version,
                node.size,
                node.modified,
            )),
        ));
    }
    Ok(states)
}

/// When each pair's watcher last reported a change.
type Heard = Arc<std::sync::Mutex<HashMap<i64, Instant>>>;

/// Each pair's ignored folders its last scan skipped, as the watcher reports
/// paths (below the folder's real path).
type Skipped = Arc<std::sync::Mutex<HashMap<i64, Vec<PathBuf>>>>;

/// Whether every path of an event is at or below an ignored folder the
/// pair's last scan skipped: nothing there is synced.
fn below_skipped(skipped: &Skipped, pair: i64, paths: &[PathBuf]) -> bool {
    let skipped = skipped.lock().unwrap_or_else(|e| e.into_inner());
    let Some(folders) = skipped.get(&pair) else {
        return false;
    };
    !paths.is_empty()
        && paths
            .iter()
            .all(|p| folders.iter().any(|f| p.starts_with(f)))
}

fn heard(heard_at: &Heard, pair: i64) {
    heard_at
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(pair, Instant::now());
}

/// The deletions a pair's rounds hold back before they trash them
/// (theca/computer#152): `rm -rf` deletes the files before their folder, and
/// on macOS the watcher reports it late, so a round started by something
/// else (the feed) found the folder quiet while the delete was still going,
/// and trashed the files it saw gone one by one, then the folder.
#[derive(Default)]
struct Holds(HashMap<i64, Hold>);

struct Hold {
    /// When a round first held one of them: `QUIET_AT_MOST` counts from here.
    first: Instant,
    /// When a round last saw a deletion it hadn't held yet: `QUIET` counts
    /// from here.
    since: Instant,
    /// What the last round planned to trash.
    nodes: HashSet<Uuid>,
}

impl Holds {
    /// Whether a round that plans to trash `nodes` of `pair` must hold them
    /// back (`quiet`: how long ago the watcher last reported a change, `None`
    /// when never). The round that first sees a deletion always holds it,
    /// whatever the watcher has said, and so does one that sees a deletion
    /// the hold hasn't held yet, whatever the age of the hold: that one may
    /// be half done. Held back until `trash_due`.
    fn hold(
        &mut self,
        pair: i64,
        nodes: HashSet<Uuid>,
        quiet: Option<Duration>,
        now: Instant,
    ) -> bool {
        if nodes.is_empty() {
            self.0.remove(&pair);
            return false;
        }
        let Some(hold) = self.0.get_mut(&pair) else {
            let hold = Hold {
                first: now,
                since: now,
                nodes,
            };
            self.0.insert(pair, hold);
            return true;
        };
        if !nodes.is_subset(&hold.nodes) {
            hold.since = now;
        }
        hold.nodes = nodes;
        if trash_due(now - hold.since, now - hold.first, quiet) {
            self.0.remove(&pair);
            false
        } else {
            true
        }
    }

    /// The pairs whose hold has run its time: a round for each trashes.
    fn due(&self, now: Instant, quiet: impl Fn(i64) -> Option<Duration>) -> Vec<i64> {
        self.0
            .iter()
            .filter(|(pair, h)| trash_due(now - h.since, now - h.first, quiet(**pair)))
            .map(|(pair, _)| *pair)
            .collect()
    }

    /// A pair removed, paused or stopped holds nothing.
    fn forget(&mut self, pair: i64) {
        self.0.remove(&pair);
    }
}

/// Whether a hold has run its time: `QUIET` since its last new deletion and
/// the folder `QUIET` quiet (`quiet`: `None` when the watcher never said
/// anything), or `QUIET_AT_MOST` since its first: a folder never quiet (a log
/// written every second) doesn't hold them for ever.
fn trash_due(since: Duration, first: Duration, quiet: Option<Duration>) -> bool {
    first >= QUIET_AT_MOST || (since >= QUIET && quiet.is_none_or(|q| q >= QUIET))
}

/// `1 item`, `3 items`.
pub fn plural(n: usize, what: &str) -> String {
    if n == 1 {
        format!("1 {what}")
    } else {
        format!("{n} {what}s")
    }
}

/// The OS's trash folders (`.Trash`, `.local/share/Trash`, `$Recycle.Bin`).
fn in_trash(path: &Path) -> bool {
    path.components().any(|c| {
        let c = c.as_os_str().to_string_lossy().to_lowercase();
        c == ".trash" || c == "trash" || c == "$recycle.bin" || c.starts_with(".trash-")
    })
}

/// What says a round no longer transfers, however it ends: the window is told
/// and the row goes. It is a guard because the engine's task may be aborted
/// (its account signed out or removed) with the round in the middle, which no
/// code after the round's end would see; only a crash or a kill leaves a row
/// behind, for the next engine to clear.
struct Transferring<'a> {
    state: &'a State,
    pair: i64,
}

impl Drop for Transferring<'_> {
    fn drop(&mut self) {
        self.state.publish(Update::Progress {
            pair: self.pair,
            progress: None,
        });
        if let Err(e) = self.state.clear_progress(self.pair) {
            tracing::warn!(pair = self.pair, "the progress wasn't cleared: {e}");
        }
    }
}

/// Runs a round's executor, saying where its transfers stand while it does
/// (`tally`, none when nothing transfers): to the window every 250 ms when
/// it moved, to the state every second (for `theca status`), and that it is
/// over when it ends, however it ends (`Transferring`).
async fn transferring(
    state: &State,
    pair: i64,
    tally: Option<&Tally>,
    run: impl std::future::Future<Output = crate::state::Result<crate::exec::Outcome>>,
) -> crate::state::Result<crate::exec::Outcome> {
    let Some(tally) = tally else {
        return run.await;
    };
    let write = |counts: &Counts| {
        if let Err(e) = state.set_progress(pair, counts) {
            tracing::warn!(pair, "the progress wasn't written: {e}");
        }
    };
    let mut said = tally.counts();
    write(&said);
    let _over = Transferring { state, pair };
    state.publish(Update::Progress {
        pair,
        progress: Some(said),
    });
    let (mut stored, mut stored_at) = (said, Instant::now());
    let mut tick = tokio::time::interval(SAY_EVERY);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    tokio::pin!(run);
    let outcome = loop {
        tokio::select! {
            outcome = &mut run => break outcome,
            _ = tick.tick() => {
                let now = tally.counts();
                if now != said {
                    state.publish(Update::Progress { pair, progress: Some(now) });
                    said = now;
                }
                if now != stored && stored_at.elapsed() >= WRITE_EVERY {
                    write(&now);
                    (stored, stored_at) = (now, Instant::now());
                }
            }
        }
    };
    // Where it ended, then (`_over`, as it goes) that it is over, then the row
    // goes: whoever sees the row gone has been told. A last tick may not have
    // said where it ended.
    let last = tally.counts();
    if last != said {
        state.publish(Update::Progress {
            pair,
            progress: Some(last),
        });
    }
    outcome
}

/// Whether a watcher event may mean a change: reads don't, a file closed
/// after writing does.
fn changes(kind: &notify::EventKind) -> bool {
    use notify::event::{AccessKind, AccessMode, EventKind};
    match kind {
        EventKind::Access(access) => *access == AccessKind::Close(AccessMode::Write),
        _ => true,
    }
}

/// A folder held open without stopping anyone renaming or deleting it.
fn open_dir(path: &Path) -> std::io::Result<std::fs::File> {
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        // FILE_FLAG_BACKUP_SEMANTICS opens a folder; every share mode, so it
        // can still be renamed (FILE_SHARE_DELETE) while held.
        std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(0x0200_0000)
            .share_mode(0x1 | 0x2 | 0x4)
            .open(path)
    }
    #[cfg(not(windows))]
    std::fs::File::open(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A pair stopped for its folder is looked at again when nothing is known of
    /// it, when what is at its path changed, and once `recheck` has passed: not
    /// before, whatever the clock's start (the tests give theirs).
    #[test]
    fn a_stopped_pair_is_looked_at_again_when_it_is_due() {
        let (start, recheck) = (Instant::now(), Duration::from_secs(60));
        let here = Some("1:2".to_owned());
        let memo = (here.clone(), start);
        let due = |memo, here: &Option<String>, after: u64| {
            recheck_due(memo, here, start + Duration::from_secs(after), recheck)
        };
        assert!(due(None, &here, 0), "nothing known of it");
        assert!(!due(Some(&memo), &here, 0));
        assert!(!due(Some(&memo), &here, 59));
        assert!(due(Some(&memo), &here, 60), "the delay passed");
        assert!(due(Some(&memo), &Some("1:3".to_owned()), 0), "it changed");
        assert!(due(Some(&memo), &None, 0), "it is gone");
        // A clock that runs back is never due on its own.
        assert!(!recheck_due(Some(&memo), &here, start, recheck));
    }

    /// A node this client changed stays checked until the feed has shown it
    /// and the delay has passed, both; changed again, it starts over
    /// (theca/computer#194).
    #[test]
    fn a_change_is_protected_until_shown_and_old_enough() {
        let (t, s) = (Instant::now(), Duration::from_secs);
        let (delay, node) = (s(60), Uuid::from_u128(1));
        let mut recent = HashMap::new();
        note_changed(&mut recent, &[node], t);
        assert!(recent[&node].protects(t + s(3600), delay), "never shown");
        recent.get_mut(&node).unwrap().shown = true;
        assert!(recent[&node].protects(t + s(59), delay), "shown, still new");
        assert!(!recent[&node].protects(t + s(60), delay));
        note_changed(&mut recent, &[node], t + s(100));
        let again = recent[&node];
        assert!(
            again.protects(t + s(3600), delay),
            "shown before, not since"
        );
    }

    /// What shows a node as this client left it: where, under which name and at
    /// which version its entry has it, or gone and no entry.
    #[test]
    fn a_node_is_shown_only_as_it_was_left() {
        let id = Uuid::from_u128;
        let entry = Entry {
            node: id(1),
            parent: id(2),
            name: "a".into(),
            is_file: true,
            version: Some(id(3)),
            size: 1,
            mtime: 1,
            file_id: None,
        };
        let left = RemoteState {
            parent: id(2),
            name: "a".into(),
            is_file: true,
            version: Some(id(3)),
            size: 1,
            modified: None,
        };
        assert!(shows(Some(&left), Some(&entry)));
        assert!(shows(None, None), "deleted here, gone there");
        let moved = RemoteState {
            parent: id(4),
            ..left.clone()
        };
        let renamed = RemoteState {
            name: "b".into(),
            ..left.clone()
        };
        let edited = RemoteState {
            version: Some(id(5)),
            ..left.clone()
        };
        for other in [&moved, &renamed, &edited] {
            assert!(!shows(Some(other), Some(&entry)), "{other:?}");
        }
        assert!(!shows(Some(&left), None), "deleted here, there still");
        assert!(!shows(None, Some(&entry)), "here, gone there");
    }

    /// Watcher events below an ignored folder the last scan skipped start no
    /// round; one with any path elsewhere does, and so does any before a scan.
    #[test]
    fn events_below_skipped_folders_start_no_round() {
        let skipped = Skipped::default();
        let root = PathBuf::from("/pair");
        let paths = |ps: &[&str]| ps.iter().map(|p| root.join(p)).collect::<Vec<_>>();
        assert!(!below_skipped(&skipped, 1, &paths(&["node_modules/x.js"])));
        skipped
            .lock()
            .unwrap()
            .insert(1, vec![root.join("node_modules")]);
        assert!(below_skipped(&skipped, 1, &paths(&["node_modules/x.js"])));
        assert!(below_skipped(&skipped, 1, &paths(&["node_modules"])));
        assert!(!below_skipped(
            &skipped,
            1,
            &paths(&["node_modules/x.js", "a.txt"])
        ));
        assert!(!below_skipped(&skipped, 1, &paths(&["node_modules2/x.js"])));
        assert!(!below_skipped(&skipped, 1, &[]));
        assert!(!below_skipped(&skipped, 2, &paths(&["node_modules/x.js"])));
    }

    fn nodes(ids: &[u128]) -> HashSet<Uuid> {
        ids.iter().map(|n| Uuid::from_u128(*n)).collect()
    }

    /// A deletion is trashed only once a round has held it for `QUIET` and the
    /// folder was quiet that long, or the hold reached `QUIET_AT_MOST`
    /// (theca/computer#152): the first round that sees it never trashes, even
    /// when the watcher has said nothing (macOS reports a delete late, and a
    /// round started by the feed found the folder quiet in the middle of an
    /// `rm -rf`).
    #[test]
    fn a_deletion_is_held_by_the_first_round_that_sees_it() {
        let s = Duration::from_secs;
        let t = Instant::now();
        // Seen for the first time: held, whether the watcher said something
        // long ago, just now, or never.
        for quiet in [None, Some(s(60)), Some(s(0))] {
            assert!(Holds::default().hold(1, nodes(&[1]), quiet, t));
        }
        let mut holds = Holds::default();
        assert!(holds.hold(1, nodes(&[1]), None, t));
        // Held, but not for long enough, or the folder isn't quiet yet.
        assert!(holds.hold(1, nodes(&[1]), None, t + s(1)));
        assert!(holds.hold(1, nodes(&[1]), Some(s(1)), t + s(10)));
        // Held long enough, and quiet (or the watcher said nothing at all):
        // trashed, and the hold is over.
        assert!(!holds.hold(1, nodes(&[1]), Some(s(2)), t + s(10)));
        assert!(holds.due(t + s(10), |_| None).is_empty());
        // Never quiet: the hold ends at its limit.
        let mut holds = Holds::default();
        assert!(holds.hold(1, nodes(&[1]), Some(s(0)), t));
        assert!(holds.hold(1, nodes(&[1]), Some(s(0)), t + s(29)));
        assert!(!holds.hold(1, nodes(&[1]), Some(s(0)), t + s(30)));
    }

    /// A deletion first seen by a round the hold of another woke is held
    /// too, whatever the age of that hold: it may be half done (`a.txt`
    /// deleted, then `rm -rf big/` two seconds later).
    #[test]
    fn a_deletion_the_hold_hasnt_held_yet_starts_its_clock() {
        let s = Duration::from_secs;
        let t = Instant::now();
        let mut holds = Holds::default();
        assert!(holds.hold(1, nodes(&[1]), None, t));
        // The hold of `1` is due, and the round it wakes sees `2`, new.
        assert_eq!(holds.due(t + s(2), |_| None), [1]);
        assert!(holds.hold(1, nodes(&[1, 2]), None, t + s(2)));
        // `2` isn't done being deleted: a third, new, again.
        assert!(holds.hold(1, nodes(&[1, 2, 3]), None, t + s(3)));
        assert!(holds.due(t + s(4), |_| None).is_empty());
        assert!(holds.hold(1, nodes(&[1, 2, 3]), None, t + s(4)));
        // Two seconds without a new one: all go.
        assert_eq!(holds.due(t + s(5), |_| None), [1]);
        assert!(!holds.hold(1, nodes(&[1, 2, 3]), None, t + s(5)));
        // The cap still counts from the first, however many were new.
        let mut holds = Holds::default();
        assert!(holds.hold(1, nodes(&[1]), Some(s(0)), t));
        for n in 1..=14 {
            assert!(holds.hold(1, nodes(&[1, 100 + n]), Some(s(0)), t + s(2 * n as u64)));
        }
        assert!(!holds.hold(1, nodes(&[1, 200]), Some(s(0)), t + s(30)));
    }

    /// What is no longer to be trashed (a file restored) doesn't restart the
    /// clock, and a pair with nothing to trash, or gone, holds nothing.
    #[test]
    fn a_hold_ends_with_its_deletions_or_its_pair() {
        let s = Duration::from_secs;
        let t = Instant::now();
        let mut holds = Holds::default();
        assert!(holds.hold(1, nodes(&[1, 2]), None, t));
        // `2` restored: `1` alone is no new deletion.
        assert!(!holds.hold(1, nodes(&[1]), None, t + s(2)));
        // Nothing left to trash: the hold is gone, a later deletion is new.
        assert!(holds.hold(1, nodes(&[1]), None, t + s(3)));
        assert!(!holds.hold(1, HashSet::new(), None, t + s(4)));
        assert!(holds.hold(1, nodes(&[1]), None, t + s(5)));
        // A pair removed, paused or stopped is forgotten, and wakes nothing.
        holds.forget(1);
        assert!(holds.due(t + s(60), |_| None).is_empty());
        // Pairs are held apart.
        assert!(holds.hold(1, nodes(&[1]), None, t));
        assert!(holds.hold(2, nodes(&[1]), None, t + s(1)));
        assert_eq!(holds.due(t + s(2), |_| None), [1]);
    }

    /// An account seen signed out always has its notice (theca/computer#99):
    /// the flag was written before the notice, and whoever read the flag
    /// then the notices (the app's tray, tests/keychain.rs) could find none.
    /// A race, so a sweep: a reader polling the flag against `sign_out`.
    #[test]
    fn a_signed_out_account_always_has_its_notice() {
        for round in 0..2000 {
            let state = std::sync::Arc::new(State::memory().unwrap());
            let id = state
                .save_account(&Account {
                    id: 0,
                    instance: "https://x".into(),
                    uuid: Uuid::now_v7(),
                    email: "a@x".into(),
                    device: "d".into(),
                    password: crate::state::Password::InState("p".into()),
                    default_folder: "/tmp".into(),
                    new_libraries: Default::default(),
                    auto_sync_limit: 0,
                    signed_out: false,
                })
                .unwrap();
            let account = state.accounts().unwrap().remove(0);
            assert_eq!(account.id, id);
            let signing = {
                let state = state.clone();
                std::thread::spawn(move || sign_out(&state, &account, "refused").unwrap())
            };
            while !state.accounts().unwrap()[0].signed_out {
                std::thread::yield_now();
            }
            assert!(
                !state.notices().unwrap().is_empty(),
                "round {round}: signed out, with no notice"
            );
            signing.join().unwrap();
        }
    }

    /// C16: an engine stopped by an error says so, once however often.
    #[test]
    fn a_stopped_engine_says_so() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.sqlite");
        let state = State::open(&path).unwrap();
        let account = state
            .save_account(&Account {
                id: 0,
                instance: "https://x".into(),
                uuid: Uuid::now_v7(),
                email: "a@x".into(),
                device: "d".into(),
                password: crate::state::Password::InState("p".into()),
                default_folder: dir.path().to_owned(),
                new_libraries: Default::default(),
                auto_sync_limit: 0,
                signed_out: false,
            })
            .unwrap();
        let e = EngineError::Client(Error::Decode("a cut listing".into()));
        stopped(&path, account, &e).unwrap();
        stopped(&path, account, &e).unwrap();
        let notices = state.notices().unwrap();
        assert_eq!(notices.len(), 1);
        assert!(notices[0].message.contains("a cut listing"));
    }
}
