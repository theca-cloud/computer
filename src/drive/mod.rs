//! What drives share on every OS (sprint 16): the drive limit, and which
//! downloaded files leave first to keep under it.

use std::collections::HashSet;
use std::io;
use std::path::Path;

use crate::local::{self, Scan};
use crate::state::{self, State};

/// A mutex's guard, a poisoned one included: a thread that panicked holding it
/// left the data as it was, and a drive goes on (what it serves is rebuilt from
/// the state and the disk).
pub(crate) fn lock<T>(m: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// `lock`, for a read lock.
#[cfg(any(target_os = "linux", windows))]
pub(crate) fn lock_read<T>(m: &std::sync::RwLock<T>) -> std::sync::RwLockReadGuard<'_, T> {
    m.read().unwrap_or_else(|e| e.into_inner())
}

/// `lock`, for a write lock.
#[cfg(any(target_os = "linux", windows))]
pub(crate) fn lock_write<T>(m: &std::sync::RwLock<T>) -> std::sync::RwLockWriteGuard<'_, T> {
    m.write().unwrap_or_else(|e| e.into_inner())
}

pub mod busy;
#[cfg(windows)]
pub mod cloud;
pub mod fetch;
#[cfg(target_os = "linux")]
pub mod fuse;
#[cfg(target_os = "linux")]
mod landing;
#[cfg(target_os = "linux")]
pub mod placeholder;
pub mod preread;
pub mod provider;
#[cfg(any(target_os = "linux", windows, target_os = "macos"))]
pub mod relocate;
pub mod runs;

/// The default limit: at most this, and at most a tenth of the disk holding
/// the client state.
const DEFAULT_CAP: u64 = 10 * 1024 * 1024 * 1024;

/// The drive limit, in bytes: the one set (`theca drive-limit`), else the
/// default.
pub fn limit(state: &State) -> state::Result<u64> {
    Ok(state
        .drive_limit()?
        .unwrap_or_else(|| default_limit(state.path())))
}

/// 10 GiB or a tenth of the disk holding the state, the smaller; 10 GiB when
/// that disk can't be measured (an in-memory state).
pub fn default_limit(state: Option<&Path>) -> u64 {
    let disk = state
        .and_then(Path::parent)
        .and_then(|folder| fs4::total_space(folder).ok());
    disk.map_or(DEFAULT_CAP, |total| (total / 10).min(DEFAULT_CAP))
}

/// A FUSE drive's backing folder, `<data dir>/drives/<pair>/`, beside the
/// state (none for an in-memory one).
#[cfg(target_os = "linux")]
pub fn backing(state: &State, pair: i64) -> Option<std::path::PathBuf> {
    let data = state.path()?.parent()?;
    Some(data.join("drives").join(pair.to_string()))
}

/// The drives of a process, listed in one entry: the one mount of the drives
/// folder (FUSE), or its one connected sync root (Windows).
#[cfg(target_os = "linux")]
pub type Drives = fuse::Drives;
#[cfg(windows)]
pub type Drives = cloud::Drives;

/// A drive served while its engine runs; what it serves is busy for the
/// rounds.
#[cfg(target_os = "linux")]
pub type Served = fuse::Mount;
#[cfg(windows)]
pub type Served = cloud::Mount;

/// `pair` (as its rounds see it) served in its folder of the drives folder,
/// which is mounted (FUSE, once it is bare) or connected (Windows) with the
/// first drive. Why not, otherwise (the pair stops for its folder).
#[cfg(any(target_os = "linux", windows))]
pub fn serve(
    drives: &std::sync::Arc<Drives>,
    pair: &crate::state::Pair,
    folder: &Path,
    fetcher: fetch::Fetcher,
) -> Result<Served, String> {
    let place = folder.parent().unwrap_or(folder);
    drives.serve(pair, folder, fetcher).map_err(|e| {
        #[cfg(target_os = "linux")]
        {
            let fuse = if fuse::available() {
                ""
            } else {
                " (install fuse3)"
            };
            format!("{} can't be mounted{fuse}: {e}", place.display())
        }
        #[cfg(windows)]
        format!("{} can't be connected: {e}", place.display())
    })
}

/// Where a drive's rounds work: a FUSE drive's backing folder, a Windows
/// drive's own folder (its placeholders in place).
#[cfg(any(target_os = "linux", windows))]
pub fn root_of(state: &State, pair: &crate::state::Pair) -> Option<std::path::PathBuf> {
    #[cfg(target_os = "linux")]
    return backing(state, pair.id);
    #[cfg(windows)]
    {
        let _ = state;
        Some(pair.path.clone())
    }
}

/// A drive's file whose content isn't here: as the file itself says.
#[cfg(any(target_os = "linux", windows))]
pub fn is_placeholder(path: &Path) -> bool {
    #[cfg(target_os = "linux")]
    return placeholder::is(path);
    #[cfg(windows)]
    return cloud::is_placeholder(path);
}

/// A drive's downloaded file (`node`) evicted in place: it stays, its
/// content gone.
#[cfg(any(target_os = "linux", windows))]
fn evict(path: &Path, node: uuid::Uuid) -> io::Result<()> {
    #[cfg(target_os = "linux")]
    {
        let _ = node;
        placeholder::evict(path)
    }
    #[cfg(windows)]
    return cloud::evict(path, node);
}

/// A drive's file evicted if it is still as synced (`e`), checked here, once
/// the caller holds it from the mount (opens wait on that hold): an edit
/// saved after the caller looked is never evicted. False: not evicted, an
/// edit since.
#[cfg(any(target_os = "linux", windows))]
pub fn evict_synced(path: &Path, e: &state::Entry) -> io::Result<bool> {
    if !local::unchanged(path, e.size, e.mtime, e.file_id.as_deref()) {
        return Ok(false);
    }
    evict(path, e.node).map(|()| true)
}

/// Where a drive's removal is journaled: `<data dir>/drives/<pair>.removal`.
#[cfg(any(target_os = "linux", windows))]
pub fn journal(state: &State, pair: i64) -> Option<std::path::PathBuf> {
    journal_beside(state.path()?, pair)
}

/// `journal`, from the path of the state's file.
#[cfg(any(target_os = "linux", windows))]
fn journal_beside(state: &Path, pair: i64) -> Option<std::path::PathBuf> {
    Some(
        state
            .parent()?
            .join("drives")
            .join(format!("{pair}.removal")),
    )
}

/// A drive's removal, journaled in Theca's data folder
/// (`drives/<pair>.removal`) before the pair leaves the state: what the server
/// has and where to move the rest, done again by whoever finds it after a
/// crash (the next add, remove, or engine start); which files are the rest is
/// decided by `finish`, when it walks the folder. Without it, edits not uploaded would stay
/// in an orphan folder nothing knows, and a later drive reusing the pair's
/// ID would start in it.
#[cfg(any(target_os = "linux", windows))]
#[derive(serde::Serialize, serde::Deserialize)]
pub struct Removal {
    pub pair: i64,
    /// Its library (a Windows drive's sync root is named after it).
    pub library: uuid::Uuid,
    pub journal: std::path::PathBuf,
    /// The drive's own folder (its mount cleared, its sync root
    /// unregistered).
    pub mount: std::path::PathBuf,
    /// Where its rounds worked (`root_of`): deleted last.
    pub backing: std::path::PathBuf,
    /// `<default folder>/<library> (not uploaded)`.
    pub aside: std::path::PathBuf,
    /// The account the drive belonged to, for the notice of what was kept (a
    /// 1.6.x journal has none: the notice is nobody's).
    #[serde(default)]
    pub account: Option<i64>,
    /// The files the server has, as it has them. A 1.6.x journal has none:
    /// nothing matches, so every file but a placeholder is moved out.
    #[serde(default)]
    pub synced: Vec<Synced>,
}

/// A file of a drive as the server has it: what `Removal::finish` compares
/// the file it finds with, so an edit saved after the removal began is never
/// taken for it.
#[cfg(any(target_os = "linux", windows))]
#[derive(serde::Serialize, serde::Deserialize)]
pub struct Synced {
    /// Below the drive's folder.
    pub path: std::path::PathBuf,
    pub size: i64,
    pub mtime: i64,
    pub file_id: Option<String>,
}

#[cfg(any(target_os = "linux", windows))]
impl Removal {
    /// Written (atomically) before the pair is forgotten.
    pub fn begin(&self) -> io::Result<()> {
        let journal = &self.journal;
        if let Some(folder) = journal.parent() {
            std::fs::create_dir_all(folder)?;
        }
        let part = journal.with_extension("removal.part");
        // Written and flushed through one handle: Windows flushes only one
        // with write access.
        let mut file = std::fs::File::create(&part)?;
        io::Write::write_all(
            &mut file,
            &serde_json::to_vec(self).map_err(io::Error::other)?,
        )?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&part, journal)
    }

    /// What the server doesn't have as it is here moved out (never over a
    /// file there), the mount cleared, the backing folder and the journal
    /// deleted: the files moved. The files are told apart now, not when the
    /// removal began: what a program saved meanwhile is moved, never deleted.
    pub fn finish(&self) -> io::Result<usize> {
        let step = |what: &'static str| {
            move |e: io::Error| io::Error::new(e.kind(), format!("{what}: {e}"))
        };
        // A drive made by 1.3.x has a mount of its own on its folder, cleared
        // here; one of the drives folder is only withdrawn by its engine.
        #[cfg(target_os = "linux")]
        if fuse::mounted(&self.mount) {
            fuse::clear(&self.mount);
        }
        // A drive made by 1.3.x had a sync root of its own: unregistered (Windows
        // deletes the placeholders not downloaded, leaves the others). A drive of
        // the drives folder is only deleted below, the root being the last one's.
        #[cfg(windows)]
        cloud::unregister(self.library).map_err(step("its sync root not removed"))?;
        let mut moved = 0;
        for rel in &self.not_on_server() {
            let (from, to) = (self.backing.join(rel), self.aside.join(rel));
            if from.symlink_metadata().is_err() {
                // Gone since the walk (a link checked itself, not its target).
                continue;
            }
            if let Some(parent) = to.parent() {
                std::fs::create_dir_all(parent).map_err(step("its edits' folder not made"))?;
            }
            match local::rename_new(&from, &to) {
                // Theca's data on another disk than the default folder.
                Err(e) if e.kind() == io::ErrorKind::CrossesDevices => {
                    std::fs::File::create_new(&to)
                        .and_then(|_| std::fs::copy(&from, &to))
                        .and_then(|_| std::fs::remove_file(&from))
                        .map_err(step("an edit not copied out"))?;
                }
                other => other.map_err(step("an edit not moved out"))?,
            }
            moved += 1;
        }
        crate::crash_point("drive-removal-moved");
        match std::fs::remove_dir_all(&self.backing) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => {
                return Err(step("its folder not deleted")(e));
            }
            _ => {}
        }
        std::fs::remove_file(&self.journal).map_err(step("its journal not deleted"))?;
        Ok(moved)
    }
}

/// How old a removal's journal is when the engine's process takes it up: a
/// process that removes a drive with no engine running finishes it itself,
/// within moments, and an engine run without the state's lock (the tests'
/// in-process ones) must not meet it halfway.
pub const HANDED_OVER_AFTER: std::time::Duration = std::time::Duration::from_secs(2);

/// Taken by whoever finishes removals in this process (the engine's finisher,
/// and a removal the process finishes by itself): two never walk one folder at
/// once.
#[cfg(any(target_os = "linux", windows))]
pub(crate) static FINISHING: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// The journals of the drive removals not finished (the drives folder beside
/// `state`), written at least `quiet` ago.
#[cfg(any(target_os = "linux", windows))]
fn journals(state: &State, quiet: std::time::Duration) -> Vec<std::path::PathBuf> {
    let Some(drives) = state
        .path()
        .and_then(Path::parent)
        .map(|d| d.join("drives"))
    else {
        return Vec::new();
    };
    let Ok(listed) = std::fs::read_dir(&drives) else {
        return Vec::new();
    };
    listed
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|e| e == "removal"))
        .filter(|p| {
            // Not known how old: taken up.
            std::fs::metadata(p)
                .and_then(|m| m.modified())
                .ok()
                .and_then(|written| written.elapsed().ok())
                .is_none_or(|age| age >= quiet)
        })
        .collect()
}

/// A drive removal is waiting to be finished (a removal handed over to the
/// running engine, or one a crash left half done), written `quiet` ago at
/// least.
#[cfg(any(target_os = "linux", windows))]
pub fn removals_waiting(state: &State, quiet: std::time::Duration) -> bool {
    !journals(state, quiet).is_empty()
}

/// Drive removals not finished yet, written `quiet` ago at least, finished (a
/// crash left them half done, or the process that removed the drive left them
/// to the engine that serves it): `drives`, the ones this process serves,
/// withdraws each drive first. What can't be finished stays, logged; false
/// then.
#[cfg(any(target_os = "linux", windows))]
pub fn finish_removals(state: &State, drives: Option<&Drives>, quiet: std::time::Duration) -> bool {
    // One at a time in this process, the journals listed once it is its
    // turn: a removal this very process finishes by itself isn't met halfway.
    let _one = FINISHING.lock().unwrap_or_else(|e| e.into_inner());
    let mut all = true;
    for path in journals(state, quiet) {
        let read = std::fs::read(&path)
            .and_then(|j| serde_json::from_slice::<Removal>(&j).map_err(io::Error::other));
        let removal = match read {
            Ok(removal) => removal,
            Err(e) => {
                tracing::warn!(journal = %path.display(), "a drive's removal not read: {e}");
                all = false;
                continue;
            }
        };
        if let Some(drives) = drives {
            drives.withdraw(removal.pair);
        }
        match removal.finish() {
            Ok(moved) => {
                tracing::info!(journal = %path.display(), moved, "a drive's removal finished");
                removal.tell(state, moved);
            }
            Err(e) => {
                // The disk's: a warning, not an error report; and the user,
                // who was told the files go to `aside`, is told they don't.
                tracing::warn!(journal = %path.display(), "a drive's removal not finished: {e}");
                removal.notify(
                    state,
                    "error",
                    &format!(
                        "A removed drive's files couldn't be moved out ({e}): they stay in {}, and Theca tries again",
                        removal.backing.display()
                    ),
                );
                all = false;
            }
        }
    }
    #[cfg(windows)]
    cloud::release(state);
    all
}

/// A drive's folder scanned: a sync pair's scan, each file saying whether
/// its content is here (a placeholder's isn't).
pub fn scan(root: &Path, known: &HashSet<Vec<String>>) -> io::Result<Scan> {
    #[allow(unused_mut)] // macOS has no scan of its drives.
    let mut scan = local::scan_entering(root, known)?;
    #[cfg(any(target_os = "linux", windows))]
    for item in scan.items.iter_mut() {
        let path = item.path.iter().fold(root.to_owned(), |p, n| p.join(n));
        if item.is_file {
            item.downloaded = !is_placeholder(&path);
        }
        // Windows keeps the pin on the file ("Always keep on this device").
        #[cfg(windows)]
        {
            item.kept = cloud::is_pinned(&path);
        }
    }
    Ok(scan)
}

/// A drive's downloaded files (Linux, Windows) the limit counts (by path below its
/// backing folder): not kept (nor below a folder kept), and as synced (an
/// edit not uploaded yet never leaves). `open`: open through its mount.
#[cfg(any(target_os = "linux", windows))]
pub fn downloaded(
    state: &State,
    pair: &crate::state::Pair,
    open: impl Fn(&Path) -> bool,
) -> state::Result<Vec<Downloaded<std::path::PathBuf>>> {
    use std::collections::HashMap;
    let Some(backing) = root_of(state, pair) else {
        return Ok(Vec::new());
    };
    let entries = state.entries(pair.id)?;
    let kept = state.kept(pair.id)?;
    let used = state.used(pair.id)?;
    let by_node: HashMap<_, _> = entries.iter().map(|e| (e.node, e)).collect();
    // A node's path below the root, and whether it or a folder above is kept.
    let place = |mut node| {
        let mut names = Vec::new();
        let mut is_kept = false;
        while node != pair.root {
            let e: &crate::state::Entry = by_node.get(&node)?;
            is_kept |= kept.contains(&node);
            names.push(e.name.clone());
            node = e.parent;
            if names.len() > crate::plan::MAX_DEPTH {
                return None;
            }
        }
        names.reverse();
        Some((names.iter().collect::<std::path::PathBuf>(), is_kept))
    };
    let mut files = Vec::new();
    for e in entries.iter().filter(|e| e.is_file) {
        let Some((rel, false)) = place(e.node) else {
            continue;
        };
        let abs = backing.join(&rel);
        if is_placeholder(&abs) || !local::unchanged(&abs, e.size, e.mtime, e.file_id.as_deref()) {
            continue;
        }
        // Windows' own keep (Explorer's "Always keep on this device") is the
        // pin on the file or a folder above, not in the state.
        #[cfg(windows)]
        if rel.ancestors().any(|a| cloud::is_pinned(&backing.join(a))) {
            continue;
        }
        files.push(Downloaded {
            size: u64::try_from(e.size).unwrap_or_default(),
            used: used.get(&e.node).copied().unwrap_or_default(),
            busy: open(&rel),
            file: rel,
        });
    }
    Ok(files)
}

/// A drive's numbers, for status.
#[derive(Debug, Default, PartialEq)]
pub struct Usage {
    /// Bytes downloaded, kept or not.
    pub downloaded: u64,
    /// Files and folders kept (each counts once, with what is below it).
    pub kept: usize,
    /// Files edited or made here, not uploaded yet.
    pub waiting: usize,
}

/// What a drive holds (Linux, Windows) on this computer.
#[cfg(any(target_os = "linux", windows))]
pub fn usage(state: &State, pair: &crate::state::Pair) -> state::Result<Usage> {
    let Some(backing) = root_of(state, pair) else {
        return Ok(Usage::default());
    };
    let (downloaded, waiting) = local_content(state, pair, &backing)?;
    Ok(Usage {
        downloaded,
        kept: state.kept(pair.id)?.len(),
        waiting: waiting.len(),
    })
}

/// A drive's downloaded bytes (Linux, Windows), and its files not uploaded yet (edited,
/// or made here), by path below `backing`.
#[cfg(any(target_os = "linux", windows))]
pub fn local_content(
    state: &State,
    pair: &crate::state::Pair,
    backing: &Path,
) -> state::Result<(u64, Vec<std::path::PathBuf>)> {
    let entries = state.entries(pair.id)?;
    let synced = paths(&entries, pair.root);
    let Ok(scan) = scan(backing, &Default::default()) else {
        return Ok((0, Vec::new()));
    };
    let mut downloaded = 0;
    let mut waiting = Vec::new();
    for item in scan.items.iter().filter(|i| i.is_file && i.downloaded) {
        downloaded += u64::try_from(item.size).unwrap_or_default();
        let rel: std::path::PathBuf = item.path.iter().collect();
        let as_synced = synced.get(&rel).is_some_and(|e| {
            e.size == item.size && e.mtime == item.mtime && e.file_id == item.file_id
        });
        if !as_synced {
            waiting.push(rel);
        }
    }
    Ok((downloaded, waiting))
}

/// A drive's files as the server has them (Linux, Windows): what its removal
/// journals, read before the pair leaves the state.
#[cfg(any(target_os = "linux", windows))]
pub fn synced_files(state: &State, pair: &crate::state::Pair) -> state::Result<Vec<Synced>> {
    let entries = state.entries(pair.id)?;
    Ok(paths(&entries, pair.root)
        .into_iter()
        .filter(|(_, e)| e.is_file)
        .map(|(path, e)| Synced {
            path,
            size: e.size,
            mtime: e.mtime,
            file_id: e.file_id.clone(),
        })
        .collect())
}

#[cfg(any(target_os = "linux", windows))]
impl Removal {
    /// Said to the user once the removal was finished by someone but the user
    /// who asked for it (the engine's process, after a hand-over or a crash):
    /// what was kept, and where.
    fn tell(&self, state: &State, moved: usize) {
        if moved == 0 {
            return;
        }
        let message = format!(
            "A removed drive had {} the server didn't have: kept in {}",
            crate::engine::plural(moved, "file"),
            self.aside.display()
        );
        self.notify(state, "info", &message);
    }

    /// A notice about the removal, the account's: nobody's once the account
    /// is gone too (`remove-account`, whose notice would fail its foreign
    /// key and say nothing).
    fn notify(&self, state: &State, level: &str, message: &str) {
        let account = self
            .account
            .filter(|a| state.account(*a).ok().flatten().is_some());
        if let Err(e) = state.notify(account, None, level, None, message, None) {
            tracing::warn!("a removal's notice not made: {e}");
        }
    }

    /// What the removal moves out, by path below the backing folder: all but
    /// what the server has as it is here (a placeholder, a file downloaded
    /// and as synced). The whole folder is walked, not scanned: ignored
    /// folders, the names the scan skips, links, and a folder that can't be
    /// read (moved whole) are the user's, never deleted unseen.
    fn not_on_server(&self) -> Vec<std::path::PathBuf> {
        let backing = self.backing.as_path();
        let synced: std::collections::HashMap<&Path, &Synced> =
            self.synced.iter().map(|s| (s.path.as_path(), s)).collect();
        let mut out = Vec::new();
        let mut folders = vec![std::path::PathBuf::new()];
        while let Some(rel) = folders.pop() {
            let listed = std::fs::read_dir(backing.join(&rel)).and_then(|dir| {
                dir.map(|e| e.map(|e| e.file_name()))
                    .collect::<io::Result<Vec<_>>>()
            });
            let Ok(names) = listed else {
                // The drive's folder itself unreadable: its removal fails there.
                if !rel.as_os_str().is_empty() {
                    out.push(rel);
                }
                continue;
            };
            for name in names {
                // The drive's own marker: deleted with the folder, never an edit.
                if rel.as_os_str().is_empty() && name == local::MARKER {
                    continue;
                }
                let child = rel.join(name);
                let abs = backing.join(&child);
                match std::fs::symlink_metadata(&abs) {
                    Ok(m) if m.is_dir() => folders.push(child),
                    Ok(m) if m.is_file() => {
                        let on_server = is_placeholder(&abs)
                            || synced.get(child.as_path()).is_some_and(|e| {
                                local::unchanged(&abs, e.size, e.mtime, e.file_id.as_deref())
                            });
                        if !on_server {
                            out.push(child);
                        }
                    }
                    _ => out.push(child),
                }
            }
        }
        out
    }
}

/// A drive's freed nodes (Linux, Windows) evicted (`theca free`): each downloaded file
/// at or below one, as synced and not kept, goes. `busy`: the mount's, when
/// mounted (an open file waits); none: not mounted, nothing can be open. A
/// node is cleared once nothing of it is left to evict (an edit made since
/// stays); the number still waiting on an open file is returned.
#[cfg(any(target_os = "linux", windows))]
pub fn free_now(
    state: &State,
    pair: &crate::state::Pair,
    busy: Option<&busy::Busy>,
) -> state::Result<usize> {
    let freed = state.freed(pair.id)?;
    if freed.is_empty() {
        return Ok(0);
    }
    let Some(backing) = root_of(state, pair) else {
        return Ok(0);
    };
    let entries = state.entries(pair.id)?;
    let kept = state.kept(pair.id)?;
    let by_path = paths(&entries, pair.root);
    let by_node: std::collections::HashMap<_, _> =
        by_path.iter().map(|(p, e)| (e.node, p.clone())).collect();
    let parents: std::collections::HashMap<_, _> =
        entries.iter().map(|e| (e.node, e.parent)).collect();
    // Kept, or below a folder kept, up to the freed node.
    let kept_below = |mut node, top| {
        for _ in 0..crate::plan::MAX_DEPTH {
            if kept.contains(&node) {
                return true;
            }
            if node == top {
                return false;
            }
            match parents.get(&node) {
                Some(p) => node = *p,
                None => return false,
            }
        }
        false
    };
    let mut waiting = 0;
    for node in freed {
        let mut open = false;
        if let Some(top) = by_node.get(&node) {
            for (rel, e) in by_path
                .iter()
                .filter(|(p, e)| e.is_file && p.starts_with(top))
            {
                let abs = backing.join(rel);
                if is_placeholder(&abs)
                    || kept_below(e.node, node)
                    || !local::unchanged(&abs, e.size, e.mtime, e.file_id.as_deref())
                {
                    continue;
                }
                let taken = match busy.map(|b| b.try_take(rel)) {
                    Some(None) => {
                        open = true;
                        continue;
                    }
                    taken => taken,
                };
                // Refused (Windows: open elsewhere): tried again.
                if let Err(err) = evict_synced(&abs, e) {
                    tracing::debug!(pair = pair.id, path = %rel.display(), "not freed yet: {err}");
                    open = true;
                }
                drop(taken);
            }
        }
        if open {
            waiting += 1;
        } else {
            state.clear_free(pair.id, node)?;
        }
    }
    Ok(waiting)
}

/// The entries by their path below the root (none for a node whose parents
/// aren't all known).
pub(crate) fn paths(
    entries: &[crate::state::Entry],
    root: uuid::Uuid,
) -> std::collections::HashMap<std::path::PathBuf, &crate::state::Entry> {
    let by_node: std::collections::HashMap<_, _> = entries.iter().map(|e| (e.node, e)).collect();
    let path = |mut node| {
        let mut names = Vec::new();
        while node != root {
            let e: &crate::state::Entry = by_node.get(&node)?;
            names.push(e.name.as_str());
            node = e.parent;
            if names.len() > crate::plan::MAX_DEPTH {
                return None;
            }
        }
        names.reverse();
        Some(names.iter().collect::<std::path::PathBuf>())
    };
    entries
        .iter()
        .filter_map(|e| Some((path(e.node)?, e)))
        .collect()
}

/// Why this computer can't hold a drive, if it can't (the window greys its
/// Drive tick with it): Linux needs FUSE. Windows' NTFS and Linux's
/// extended attributes are checked when one is added.
pub fn unavailable() -> Option<String> {
    #[cfg(target_os = "linux")]
    {
        if !Path::new("/dev/fuse").exists() {
            return Some("this computer has no FUSE (/dev/fuse)".into());
        }
        if !fuse::available() {
            return Some("install fuse3 (fusermount3) for drives".into());
        }
    }
    // App Translocation: Gatekeeper runs a quarantined app moved by anything
    // but Finder from a temporary copy, and macOS disables its File Provider.
    #[cfg(target_os = "macos")]
    if std::env::current_exe().is_ok_and(|e| e.to_string_lossy().contains("/AppTranslocation/")) {
        return Some(
            "macOS runs Theca from a temporary copy: move Theca.app to Applications in Finder, then open it again"
                .into(),
        );
    }
    None
}

/// What a drive keeps on this computer, by path below its folder.
pub fn kept_paths(
    state: &State,
    pair: &crate::state::Pair,
) -> state::Result<Vec<std::path::PathBuf>> {
    let mut paths = Vec::new();
    for node in state.kept(pair.id)? {
        let mut names = Vec::new();
        let mut at = Some(node);
        while let Some(n) = at.filter(|n| *n != pair.root) {
            let Some(e) = state.entry(pair.id, n)? else {
                break;
            };
            names.push(e.name);
            at = Some(e.parent);
            if names.len() > crate::plan::MAX_DEPTH {
                break;
            }
        }
        names.reverse();
        paths.push(names.iter().collect());
    }
    paths.sort();
    Ok(paths)
}

/// A downloaded file the limit counts: not kept, uploaded.
#[derive(Debug, Clone, PartialEq)]
pub struct Downloaded<T> {
    pub file: T,
    pub size: u64,
    /// The last open seen, else the download (Unix seconds).
    pub used: i64,
    /// Open or busy: counted, never evicted this time.
    pub busy: bool,
}

/// What to evict to get under the limit: the oldest `used` first, busy files
/// skipped. Short of the limit still when only busy files are left.
pub fn evictions<T>(mut files: Vec<Downloaded<T>>, limit: u64) -> Vec<T> {
    let mut total: u64 = files.iter().map(|f| f.size).sum();
    files.sort_by_key(|f| f.used);
    let mut out = Vec::new();
    for f in files {
        if total <= limit {
            break;
        }
        if !f.busy {
            total -= f.size;
            out.push(f.file);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    #[cfg(target_os = "linux")]
    use std::time::Duration;

    use super::*;

    /// A file edited after the caller saw it as synced isn't evicted: the
    /// edit stays; as synced, it is.
    #[cfg(target_os = "linux")]
    #[test]
    fn an_edit_since_is_never_evicted() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.txt");
        std::fs::write(&path, "synced").unwrap();
        let meta = std::fs::metadata(&path).unwrap();
        let entry = state::Entry {
            node: uuid::Uuid::nil(),
            parent: uuid::Uuid::nil(),
            name: "a.txt".into(),
            is_file: true,
            version: None,
            size: meta.len() as i64,
            mtime: local::mtime(&meta),
            file_id: local::file_id(&path),
        };
        std::thread::sleep(std::time::Duration::from_millis(20));
        std::fs::write(&path, "edited").unwrap();
        assert!(!evict_synced(&path, &entry).unwrap());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "edited");
        let meta = std::fs::metadata(&path).unwrap();
        let synced = state::Entry {
            mtime: local::mtime(&meta),
            ..entry
        };
        assert!(evict_synced(&path, &synced).unwrap());
        assert!(is_placeholder(&path));
    }

    /// A drive's removal on disk: a backing folder under `dir`, the journal
    /// and the folder its edits go to, nothing synced yet.
    #[cfg(target_os = "linux")]
    fn removal(dir: &Path) -> Removal {
        std::fs::create_dir_all(dir.join("backing")).unwrap();
        Removal {
            pair: 1,
            library: uuid::Uuid::nil(),
            journal: dir.join("drives/1.removal"),
            mount: dir.join("mount"),
            backing: dir.join("backing"),
            aside: dir.join("aside"),
            account: None,
            synced: Vec::new(),
        }
    }

    /// A file written below the backing folder, and recorded as the server
    /// has it.
    #[cfg(target_os = "linux")]
    fn synced_file(removal: &mut Removal, rel: &str, content: &str) {
        let path = removal.backing.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, content).unwrap();
        let meta = std::fs::metadata(&path).unwrap();
        removal.synced.push(Synced {
            path: rel.into(),
            size: meta.len() as i64,
            mtime: local::mtime(&meta),
            file_id: local::file_id(&path),
        });
    }

    #[cfg(target_os = "linux")]
    fn placeholder_file(removal: &Removal, rel: &str) {
        let file = std::fs::File::create_new(removal.backing.join(rel)).unwrap();
        placeholder::write(&file, 1000).unwrap();
    }

    /// What the server has as it is here goes with the folder, a placeholder
    /// too, and nothing is kept of them.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_removal_deletes_what_the_server_has_as_it_is() {
        let dir = tempfile::tempdir().unwrap();
        let mut r = removal(dir.path());
        synced_file(&mut r, "a.txt", "synced");
        synced_file(&mut r, "sub/b.txt", "synced too");
        placeholder_file(&r, "p.bin");
        r.begin().unwrap();
        assert_eq!(r.finish().unwrap(), 0);
        assert!(!r.backing.exists());
        assert!(!r.journal.exists());
        assert!(!r.aside.exists(), "nothing kept");
    }

    /// Everything else is moved out, never deleted: a file changed since it
    /// was synced, a new one (in a folder too), an ignored name, a link, a
    /// folder it can't read.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_removal_moves_aside_what_the_server_lacks() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let mut r = removal(dir.path());
        synced_file(&mut r, "kept.txt", "synced");
        synced_file(&mut r, "changed.txt", "synced");
        std::fs::write(r.backing.join("changed.txt"), "edited, and longer").unwrap();
        // The same size, a later time: the fingerprint's mtime tells.
        synced_file(&mut r, "same.txt", "synced");
        std::thread::sleep(Duration::from_millis(20));
        std::fs::write(r.backing.join("same.txt"), "SYNCED").unwrap();
        std::fs::write(r.backing.join("new.txt"), "new").unwrap();
        std::fs::create_dir_all(r.backing.join("sub/deeper")).unwrap();
        std::fs::write(r.backing.join("sub/deeper/new.txt"), "new below").unwrap();
        std::fs::create_dir_all(r.backing.join("node_modules")).unwrap();
        std::fs::write(r.backing.join("node_modules/x.js"), "ignored folder").unwrap();
        std::fs::write(r.backing.join(".DS_Store"), "ignored name").unwrap();
        std::os::unix::fs::symlink("kept.txt", r.backing.join("link")).unwrap();
        std::fs::create_dir_all(r.backing.join("locked")).unwrap();
        std::fs::write(r.backing.join("locked/f.txt"), "unreadable folder").unwrap();
        std::fs::set_permissions(
            r.backing.join("locked"),
            // Not readable, but movable (a folder with no mode at all can't
            // be renamed to another parent).
            std::fs::Permissions::from_mode(0o300),
        )
        .unwrap();
        r.begin().unwrap();
        let moved = r.finish();
        // Given back, wherever it is, so the test's folder can be deleted.
        for folder in [r.backing.join("locked"), r.aside.join("locked")] {
            let _ = std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o755));
        }
        assert_eq!(moved.unwrap(), 8);
        let read = |rel: &str| std::fs::read_to_string(r.aside.join(rel)).unwrap();
        assert_eq!(read("changed.txt"), "edited, and longer");
        assert_eq!(read("same.txt"), "SYNCED");
        assert_eq!(read("new.txt"), "new");
        assert_eq!(read("sub/deeper/new.txt"), "new below");
        assert_eq!(read("node_modules/x.js"), "ignored folder");
        assert_eq!(read(".DS_Store"), "ignored name");
        assert_eq!(read("locked/f.txt"), "unreadable folder");
        assert!(r.aside.join("link").is_symlink());
        assert!(!r.aside.join("kept.txt").exists(), "what the server has");
        assert!(!r.backing.exists());
    }

    /// The case of theca/computer#53: a file saved after the removal began
    /// (a new one, an edit of a synced one) is moved out, not deleted with
    /// the folder.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_file_saved_after_the_removal_began_is_kept() {
        let dir = tempfile::tempdir().unwrap();
        let mut r = removal(dir.path());
        synced_file(&mut r, "a.txt", "synced");
        synced_file(&mut r, "b.txt", "synced");
        r.begin().unwrap();
        // The pair is out of the state, the drive still served: a program
        // saves into it.
        std::fs::write(r.backing.join("a.txt"), "edited meanwhile").unwrap();
        std::fs::write(r.backing.join("saved.txt"), "made meanwhile").unwrap();
        assert_eq!(r.finish().unwrap(), 2);
        let read = |rel: &str| std::fs::read_to_string(r.aside.join(rel)).unwrap();
        assert_eq!(read("a.txt"), "edited meanwhile");
        assert_eq!(read("saved.txt"), "made meanwhile");
        assert!(!r.aside.join("b.txt").exists());
    }

    /// A removal handed over is finished by the process that serves the
    /// drive, which withdraws it first, whether or not an account's engine
    /// runs for it (a signed-out account has none): nothing is answered for
    /// the drive once its files are moved, and the last one ends the mount.
    /// Nothing ever reads the mount here: a process calling into the mount it
    /// serves can't be killed (theca/computer#1).
    #[cfg(target_os = "linux")]
    #[test]
    fn finishing_a_removal_withdraws_its_drive_first() {
        if !fuse::available() || !Path::new("/dev/fuse").exists() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let state = State::open(&dir.path().join("state.sqlite")).unwrap();
        let mut r = removal(dir.path());
        r.pair = 7;
        r.backing = dir.path().join("drives/7");
        r.journal = dir.path().join("drives/7.removal");
        std::fs::create_dir_all(&r.backing).unwrap();
        std::fs::write(r.backing.join("edit.txt"), "not uploaded").unwrap();
        let pair = state::Pair {
            id: 7,
            account: 1,
            library: uuid::Uuid::nil(),
            root: uuid::Uuid::nil(),
            library_name: "Docs".into(),
            path: r.backing.clone(),
            root_file_id: None,
            position: None,
            position_event: None,
            paused: false,
            stop: None,
            writable: true,
            activity: "waiting".into(),
            error: None,
            synced_at: None,
            mode: state::Mode::Drive,
        };
        let drives = Drives::default();
        drives
            .list(&pair, &dir.path().join("theca-drives/Docs"))
            .unwrap();
        assert!(drives.mounted() && drives.busy(7).is_some(), "listed");
        r.begin().unwrap();
        assert!(finish_removals(&state, Some(&drives), Duration::ZERO));
        assert!(drives.busy(7).is_none(), "the drive is still listed");
        assert!(!drives.mounted(), "the last drive left the mount up");
        assert!(r.aside.join("edit.txt").exists());
        assert!(!r.backing.exists() && !r.journal.exists());
    }

    /// A removal finished by the engine's process (handed over, or left by a
    /// crash) says what it kept and where, to its account; nothing kept says
    /// nothing; one that can't be finished stays, and says so by its result.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_finished_removal_tells_what_it_kept() {
        let dir = tempfile::tempdir().unwrap();
        let state = State::open(&dir.path().join("state.sqlite")).unwrap();
        let mut r = removal(dir.path());
        // Its account is gone (`remove-account`): the notice is nobody's, not
        // lost on the foreign key.
        r.account = Some(99);
        synced_file(&mut r, "a.txt", "synced");
        std::fs::write(r.backing.join("edit.txt"), "not uploaded").unwrap();
        std::fs::write(r.backing.join("other.txt"), "not uploaded either").unwrap();
        r.begin().unwrap();
        assert!(removals_waiting(&state, Duration::ZERO));
        assert!(finish_removals(&state, None, Duration::ZERO));
        assert!(!removals_waiting(&state, Duration::ZERO));
        let said: Vec<String> = state
            .notices()
            .unwrap()
            .into_iter()
            .map(|n| n.message)
            .collect();
        assert_eq!(
            said,
            [format!(
                "A removed drive had 2 files the server didn't have: kept in {}",
                r.aside.display()
            )]
        );

        // Nothing kept, nothing said.
        let dir = tempfile::tempdir().unwrap();
        let state = State::open(&dir.path().join("state.sqlite")).unwrap();
        let mut r = removal(dir.path());
        synced_file(&mut r, "a.txt", "synced");
        r.begin().unwrap();
        assert!(finish_removals(&state, None, Duration::ZERO));
        assert!(state.notices().unwrap().is_empty());

        // A file already where an edit goes: not finished, the journal stays
        // for the next try, the edit where it was.
        let dir = tempfile::tempdir().unwrap();
        let state = State::open(&dir.path().join("state.sqlite")).unwrap();
        let r = removal(dir.path());
        std::fs::create_dir_all(&r.aside).unwrap();
        std::fs::write(r.aside.join("a.txt"), "from before").unwrap();
        std::fs::write(r.backing.join("a.txt"), "from now").unwrap();
        r.begin().unwrap();
        assert!(!finish_removals(&state, None, Duration::ZERO));
        assert!(removals_waiting(&state, Duration::ZERO));
        assert_eq!(read_to_string(&r.backing.join("a.txt")), "from now");
        // The user was told the files go to the aside folder: told they don't.
        let said = state.notices().unwrap();
        assert_eq!(said.len(), 1, "{said:?}");
        assert_eq!(said[0].level, "error");
        assert!(
            said[0].message.contains("couldn't be moved out")
                && said[0].message.contains(&r.backing.display().to_string()),
            "{}",
            said[0].message
        );
    }

    /// The engine's process takes up a journal only once it is a moment old:
    /// one a process writes to finish it itself (no engine on the state) is
    /// never met halfway.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_journal_just_written_is_left_to_its_remover() {
        let dir = tempfile::tempdir().unwrap();
        let state = State::open(&dir.path().join("state.sqlite")).unwrap();
        let mut r = removal(dir.path());
        synced_file(&mut r, "a.txt", "synced");
        std::fs::write(r.backing.join("edit.txt"), "not uploaded").unwrap();
        r.begin().unwrap();
        assert!(!removals_waiting(&state, HANDED_OVER_AFTER));
        assert!(finish_removals(&state, None, HANDED_OVER_AFTER));
        assert!(r.backing.exists(), "touched before its time");
        // Written a while ago (a handed-over removal, or a crash's): taken up.
        let old = std::time::SystemTime::now() - HANDED_OVER_AFTER * 2;
        std::fs::File::options()
            .write(true)
            .open(&r.journal)
            .unwrap()
            .set_modified(old)
            .unwrap();
        assert!(removals_waiting(&state, HANDED_OVER_AFTER));
        assert!(finish_removals(&state, None, HANDED_OVER_AFTER));
        assert!(!r.backing.exists());
        assert!(r.aside.join("edit.txt").exists());
    }

    #[cfg(target_os = "linux")]
    fn read_to_string(path: &Path) -> String {
        std::fs::read_to_string(path).unwrap()
    }

    /// A journal of 1.6.x (a list of files to keep, nothing synced) is
    /// finished the cautious way: every file but a placeholder is moved out.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_1_6_journal_moves_every_file_but_the_placeholders() {
        let dir = tempfile::tempdir().unwrap();
        let r = removal(dir.path());
        std::fs::write(r.backing.join("a.txt"), "was synced").unwrap();
        std::fs::write(r.backing.join("b.txt"), "was an edit").unwrap();
        placeholder_file(&r, "p.bin");
        let old = serde_json::json!({
            "pair": 1,
            "library": uuid::Uuid::nil(),
            "journal": r.journal,
            "mount": r.mount,
            "backing": r.backing,
            "aside": r.aside,
            "waiting": ["b.txt"],
        });
        std::fs::create_dir_all(r.journal.parent().unwrap()).unwrap();
        std::fs::write(&r.journal, old.to_string()).unwrap();
        let read: Removal = serde_json::from_slice(&std::fs::read(&r.journal).unwrap()).unwrap();
        assert_eq!(read.finish().unwrap(), 2);
        assert!(r.aside.join("a.txt").exists());
        assert!(r.aside.join("b.txt").exists());
        assert!(!r.aside.join("p.bin").exists());
        assert!(!r.backing.exists() && !r.journal.exists());
    }

    /// A file already where an edit goes (an earlier removal of the same
    /// library) is never written over: the removal stops there, the edit
    /// stays in its folder.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_removal_never_replaces_a_file_already_aside() {
        let dir = tempfile::tempdir().unwrap();
        let r = removal(dir.path());
        std::fs::create_dir_all(&r.aside).unwrap();
        std::fs::write(r.aside.join("a.txt"), "from before").unwrap();
        std::fs::write(r.backing.join("a.txt"), "from now").unwrap();
        r.begin().unwrap();
        let refused = r.finish().unwrap_err();
        assert!(refused.to_string().contains("not moved out"), "{refused}");
        assert_eq!(
            std::fs::read_to_string(r.aside.join("a.txt")).unwrap(),
            "from before"
        );
        assert_eq!(
            std::fs::read_to_string(r.backing.join("a.txt")).unwrap(),
            "from now"
        );
        assert!(r.journal.exists(), "finished by the next start");
    }

    fn file(file: &'static str, size: u64, used: i64) -> Downloaded<&'static str> {
        Downloaded {
            file,
            size,
            used,
            busy: false,
        }
    }

    /// Under the limit, or at it, nothing leaves; over it, the oldest used
    /// first, only as many as it takes; a busy file stays, the next one
    /// leaves in its place.
    #[test]
    fn the_least_recently_used_leave_first() {
        let files = vec![file("new", 4, 30), file("old", 4, 10), file("mid", 4, 20)];
        assert_eq!(evictions(files.clone(), 12), Vec::<&str>::new());
        assert_eq!(evictions(files.clone(), 8), ["old"]);
        assert_eq!(evictions(files.clone(), 7), ["old", "mid"]);
        assert_eq!(evictions(files.clone(), 0), ["old", "mid", "new"]);
        let mut busy = files.clone();
        busy[1].busy = true;
        assert_eq!(evictions(busy.clone(), 8), ["mid"]);
        // Only busy files left: short of the limit, this time.
        assert_eq!(evictions(busy, 0), ["mid", "new"]);
    }

    /// The default: a tenth of a small disk, 10 GiB on a big one, 10 GiB
    /// with no disk to measure.
    #[test]
    fn the_default_limit_is_a_tenth_of_the_disk_at_most_10_gib() {
        assert_eq!(default_limit(None), DEFAULT_CAP);
        let dir = std::env::temp_dir().join("state.sqlite");
        let total = fs4::total_space(std::env::temp_dir()).unwrap();
        assert_eq!(default_limit(Some(&dir)), (total / 10).min(DEFAULT_CAP));
    }
}
