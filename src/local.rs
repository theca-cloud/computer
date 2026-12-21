//! The local side: scanning a pair's folder (one `stat` per entry, no reads),
//! names compared like the server's, file IDs (wiki: Sync client, Local
//! changes and Names).

use std::collections::HashSet;
use std::fs::Metadata;
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use theca_common::ignore::{self as ignore_file, Ignores, Problem};
use theca_common::name::is_ignored;
use uuid::Uuid;

/// What a download writes before moving it into place.
pub const PART_SUFFIX: &str = ".theca-part";

/// The file a pair's folder (a Linux drive's backing folder too) holds, by which
/// the app knows it is that pair's folder, whatever device or inode it has now
/// (wiki: Sync client, The root check). Never synced (`skipped`), never shown in a
/// drive.
pub const MARKER: &str = ".theca-pair";

/// A name as the server compares it (NFC, then PostgreSQL's `lower()`): two
/// local names with the same key can't both be synced.
pub use theca_common::name::key;

/// Names the scan skips: what operating systems leave, unfinished downloads,
/// the pair's marker.
pub fn skipped(name: &str) -> bool {
    is_ignored(name) || is_part(name) || name == MARKER
}

/// What a folder's marker says about a pair.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Marker {
    /// There is none.
    Missing,
    /// It is this pair's.
    Matches,
    /// Another pair's, or not a file we can read: it says nothing about this one.
    Other,
}

/// The marker's one line.
fn marker_line(pair: Uuid) -> String {
    format!("theca pair {pair}")
}

/// A folder's marker, read as the pair's: never read through a link, nor past
/// what a marker's size is (a file of the user's of that name).
pub fn marker(folder: &Path, pair: Uuid) -> Marker {
    let path = folder.join(MARKER);
    match std::fs::symlink_metadata(&path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Marker::Missing,
        Ok(meta) if meta.is_file() && meta.len() <= 256 => match std::fs::read_to_string(&path) {
            Ok(text) if text.trim() == marker_line(pair) => Marker::Matches,
            _ => Marker::Other,
        },
        _ => Marker::Other,
    }
}

/// The pair's marker written in its folder: whole or not at all (a part file
/// the scan skips, then moved into place), hidden on Windows. Never over a
/// link or a folder.
pub fn write_marker(folder: &Path, pair: Uuid) -> io::Result<()> {
    use std::io::Write;
    let path = folder.join(MARKER);
    if std::fs::symlink_metadata(&path).is_ok_and(|m| !m.is_file()) {
        return Err(io::Error::other(format!("{} isn't a file", path.display())));
    }
    // A name nobody can guess, made new: another user of a shared folder can't
    // have left a link there for the write to follow (as downloads' part files).
    let random = Uuid::new_v4().as_u128() as u32;
    let part = folder.join(format!(".{MARKER}.{random:08x}{PART_SUFFIX}"));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        // FILE_ATTRIBUTE_HIDDEN
        options.attributes(0x2);
    }
    let written = options
        .open(&part)
        .and_then(|mut file| {
            writeln!(file, "{}", marker_line(pair))?;
            file.sync_all()
        })
        .and_then(|()| std::fs::rename(&part, &path));
    if written.is_err() {
        let _ = std::fs::remove_file(&part);
    }
    written
}

/// The pair's marker deleted, when it is that pair's (a pair removed).
pub fn remove_marker(folder: &Path, pair: Uuid) {
    if marker(folder, pair) == Marker::Matches {
        let _ = std::fs::remove_file(folder.join(MARKER));
    }
}

/// Whether a pair's folder carries a marker: every sync pair, and a Linux
/// drive's backing folder (a Windows drive's folder is a sync root whose
/// volume keeps its identity, and a Mac's is the system's).
pub fn carries_marker(mode: crate::state::Mode) -> bool {
    mode == crate::state::Mode::Sync || cfg!(target_os = "linux")
}

/// A download's part file, as named (`.<name>.<8 hex>.theca-part`): never a
/// user's own `x.theca-part`, which is synced like any file (skipped, it
/// would be deleted with its folder, and it was never uploaded).
fn is_part(name: &str) -> bool {
    name.strip_suffix(PART_SUFFIX)
        .filter(|_| name.starts_with('.'))
        .and_then(|rest| rest.rsplit_once('.'))
        .is_some_and(|(_, random)| {
            random.len() == 8 && random.bytes().all(|b| b.is_ascii_hexdigit())
        })
}

/// A file or folder found by a scan.
#[derive(Debug, Clone, PartialEq)]
pub struct Item {
    /// Below the pair's folder, each name spelled as on disk.
    pub path: Vec<String>,
    pub is_file: bool,
    pub size: i64,
    /// Nanoseconds since the epoch.
    pub mtime: i64,
    pub file_id: Option<String>,
    /// Named by an ignore file (`.thecaignore`): never uploaded, read-only
    /// for the plan.
    pub ignored: bool,
    /// Its content is here: false for a drive's file not downloaded, as the
    /// file itself says (a placeholder); always true in a sync pair.
    pub downloaded: bool,
    /// A Windows drive's file or folder pinned: kept, as Windows stores it.
    pub kept: bool,
}

impl Item {
    pub fn name(&self) -> &str {
        self.path.last().map_or("", String::as_str)
    }

    pub fn display(&self) -> String {
        self.path.join("/")
    }
}

/// What a scan found: items parents first, and what it skipped.
#[derive(Debug, Default)]
pub struct Scan {
    pub items: Vec<Item>,
    /// Symbolic links (never followed: they can leave the folder, or loop).
    pub links: Vec<String>,
    /// Folders that couldn't be read, with why.
    pub unreadable: Vec<(String, String)>,
    /// Folders on another disk than the pair's (a disk mounted inside it):
    /// skipped, so unmounting it deletes nothing.
    pub elsewhere: Vec<String>,
    /// Ignored folders not entered: nothing of the server's is there. Unseen,
    /// like an unreadable folder.
    pub not_entered: Vec<String>,
    /// The file IDs found in them, read only when a round would trash on the
    /// server (`ids_below`): a synced file moved in there is no deletion.
    pub hidden_ids: HashSet<String>,
    /// The ignore files read, by folder from the pair's root.
    pub ignores: Ignores,
    /// What in them doesn't apply, by the ignore file's path.
    pub ignore_problems: Vec<(String, Problem)>,
}

/// Walks the pair's folder, every ignored folder skipped.
pub fn scan(root: &Path) -> io::Result<Scan> {
    scan_entering(root, &HashSet::new())
}

/// Walks the pair's folder. What operating systems leave and unfinished
/// downloads are skipped; each folder's ignore file is read as the
/// walk enters it, its items marked ignored, and an ignored folder entered
/// only when `known` has its path (by key: the server has something there,
/// to download or delete), skipped whole otherwise.
pub fn scan_entering(root: &Path, known: &HashSet<Vec<String>>) -> io::Result<Scan> {
    let mut scan = Scan::default();
    #[cfg(unix)]
    let device = std::os::unix::fs::MetadataExt::dev(&std::fs::metadata(root)?);
    // Each folder opened when its turn comes, one at a time: a folder of
    // hundreds of subfolders would otherwise hold as many open at once, past
    // macOS's 256.
    let mut pending = vec![(Vec::<String>::new(), root.to_owned())];
    while let Some((prefix, full)) = pending.pop() {
        let dir = match std::fs::read_dir(&full) {
            Ok(dir) => dir,
            // The root itself must be readable: otherwise the pair stops.
            Err(e) if prefix.is_empty() => return Err(e),
            Err(e) => {
                scan.unreadable.push((prefix.join("/"), e.to_string()));
                continue;
            }
        };
        let mut children = Vec::new();
        for entry in dir {
            let entry = match entry {
                Ok(entry) => entry,
                Err(e) => {
                    scan.unreadable.push((prefix.join("/"), e.to_string()));
                    continue;
                }
            };
            let Ok(name) = entry.file_name().into_string() else {
                // Not UTF-8: no name on the server can match it (listed under
                // its own path, which no base node has, not its folder's).
                let mut path = prefix.clone();
                path.push(entry.file_name().to_string_lossy().into_owned());
                scan.unreadable
                    .push((path.join("/"), "not a UTF-8 name".into()));
                continue;
            };
            if skipped(&name) {
                continue;
            }
            let mut path = prefix.clone();
            path.push(name);
            let meta = match entry.metadata() {
                Ok(meta) => meta,
                Err(e) => {
                    scan.unreadable.push((path.join("/"), e.to_string()));
                    continue;
                }
            };
            if meta.is_symlink() {
                scan.links.push(path.join("/"));
                continue;
            }
            children.push((path, meta, entry.path()));
        }
        // Parents first, and a stable order.
        children.sort_by(|a, b| a.0.cmp(&b.0));
        // The folder's ignore file first: it applies to its siblings.
        if let Some((path, _, full)) = children.iter().find(|(path, meta, _)| {
            meta.is_file() && ignore_file::is_ignore_file(&path[path.len() - 1])
        }) {
            match read_ignore_file(full) {
                Ok(content) => {
                    for problem in scan.ignores.add(&prefix, &content) {
                        scan.ignore_problems.push((path.join("/"), problem));
                    }
                }
                Err(e) => scan.unreadable.push((path.join("/"), e.to_string())),
            }
        }
        for (path, meta, full) in children {
            let is_file = meta.is_file();
            // ponytail: Unix only; on Windows a volume mounted in a folder is a
            // reparse point, not told apart yet.
            #[cfg(unix)]
            if !is_file && std::os::unix::fs::MetadataExt::dev(&meta) != device {
                scan.elsewhere.push(path.join("/"));
                continue;
            }
            let ignored = scan.ignores.is_ignored(&path, !is_file);
            if ignored
                && !is_file
                && !known.contains(&path.iter().map(|n| key(n)).collect::<Vec<_>>())
            {
                scan.not_entered.push(path.join("/"));
                continue;
            }
            let mut item = item(path.clone(), &meta, &full, is_file);
            item.ignored = ignored;
            tracing::trace!(?item, "scanned");
            scan.items.push(item);
            if !is_file {
                pending.push((path, full));
            }
        }
    }
    // A depth-first walk with a stack: sort so parents still come first.
    scan.items.sort_by(|a, b| a.path.cmp(&b.path));
    scan.not_entered.sort();
    Ok(scan)
}

fn item(path: Vec<String>, meta: &Metadata, full: &Path, is_file: bool) -> Item {
    Item {
        path,
        is_file,
        size: if is_file { meta.len() as i64 } else { 0 },
        mtime: mtime(meta),
        file_id: file_id(full),
        ignored: false,
        downloaded: true,
        kept: false,
    }
}

/// The file IDs of everything below `folders` (paths below `root`), links
/// not followed, nothing read: where a synced file moved into an ignored
/// folder the scan didn't enter is found.
pub fn ids_below(root: &Path, folders: &[String]) -> HashSet<String> {
    let mut ids = HashSet::new();
    let mut pending: Vec<PathBuf> = folders
        .iter()
        .map(|f| f.split('/').fold(root.to_path_buf(), |p, n| p.join(n)))
        .collect();
    while let Some(folder) = pending.pop() {
        for entry in std::fs::read_dir(&folder).into_iter().flatten().flatten() {
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_symlink() {
                continue;
            }
            ids.extend(file_id(&entry.path()));
            if kind.is_dir() {
                pending.push(entry.path());
            }
        }
    }
    ids
}

/// An ignore file's content, as much as applies (and a byte more, which tells
/// it was longer).
fn read_ignore_file(path: &Path) -> io::Result<Vec<u8>> {
    let mut content = Vec::new();
    std::fs::File::open(path)?
        .take(ignore_file::MAX_LEN as u64 + 1)
        .read_to_end(&mut content)?;
    Ok(content)
}

pub fn mtime(meta: &Metadata) -> i64 {
    meta.modified()
        .ok()
        .and_then(|t| chrono::DateTime::<chrono::Utc>::from(t).timestamp_nanos_opt())
        .unwrap_or_default()
}

/// A file's identity in its pair (the inode, or the volume serial and NTFS's
/// file ID): what tells a move from a delete and a create. Without the device
/// on Unix: every file of a pair is on its root's (another disk inside is
/// skipped), and a disk remounted takes another device number.
pub fn file_id(path: &Path) -> Option<String> {
    file_id::get_file_id(path).ok().map(|id| match id {
        file_id::FileId::Inode { inode_number, .. } => inode_number.to_string(),
        file_id::FileId::LowRes {
            volume_serial_number,
            file_index,
        } => format!("{volume_serial_number}:{file_index}"),
        file_id::FileId::HighRes {
            volume_serial_number,
            file_id,
        } => format!("{volume_serial_number}:{file_id}"),
    })
}

/// A pair's root's identity: its file ID, and on Unix its device too
/// (`device:inode`), so that another disk mounted at the same place (every
/// ext4 root is inode 2) isn't taken for it.
pub fn root_id(path: &Path) -> Option<String> {
    match file_id::get_file_id(path).ok()? {
        file_id::FileId::Inode {
            device_id,
            inode_number,
        } => Some(format!("{device_id}:{inode_number}")),
        _ => file_id(path),
    }
}

/// Two root IDs of the same inode on different devices (`device:inode`): the
/// same disk remounted, or another one mounted at the same place.
pub fn remounted(known: &str, now: &str) -> bool {
    // Windows' IDs are `serial:index`: a volume serial stays with its volume.
    if cfg!(windows) {
        return false;
    }
    match (known.split_once(':'), now.split_once(':')) {
        (Some((d1, i1)), Some((d2, i2))) => i1 == i2 && d1 != d2,
        _ => false,
    }
}

/// Whether a sync pair's folder, its root ID (`device:inode`) not the recorded
/// one, may be the same folder on another disk: the same inode on another
/// device (a disk numbered afresh), or, its marker the pair's, another device
/// altogether. Never on the same device: a folder there with other inodes is
/// another folder (a hard-linked snapshot shares its files' inodes with the
/// original, and hard links don't cross devices). Its files must still vouch.
pub fn moved_disk(known: &str, now: &str, marked: bool) -> bool {
    // Windows' IDs are `serial:index`: a volume serial stays with its volume.
    if cfg!(windows) {
        return false;
    }
    match (known.split_once(':'), now.split_once(':')) {
        (Some((d1, i1)), Some((d2, i2))) => d1 != d2 && (marked || i1 == i2),
        _ => false,
    }
}

/// The local path of `steps` below `root`: each a name as the server spells
/// it, and the file ID the base has for it. Found as the plan claims (`plan.rs`,
/// `match_local`): among the spellings of the name on disk (NFC/NFD, case),
/// the one with the base's file ID, else the exact name, else the only one.
/// Anything else is absent: the path as spelled, where nothing is. Never the
/// first spelling listed, which on a disk telling case apart (ext4) could be an
/// unsynced variant beside the synced file.
pub fn resolve(root: &Path, steps: &[(&str, Option<&str>)]) -> PathBuf {
    let mut path = root.to_path_buf();
    for &(name, id) in steps {
        let exact = path.join(name);
        let here = exact.symlink_metadata().is_ok();
        // The common case, without listing the folder.
        if here && id.is_none_or(|id| file_id(&exact).as_deref() == Some(id)) {
            path = exact;
            continue;
        }
        let wanted = key(name);
        let spellings: Vec<std::ffi::OsString> = std::fs::read_dir(&path)
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.file_name())
            .filter(|n| n.to_str().is_some_and(|n| key(n) == wanted))
            .collect();
        let by_id = id.and_then(|id| {
            spellings
                .iter()
                .find(|n| file_id(&path.join(n)).as_deref() == Some(id))
        });
        path = match (by_id, spellings.as_slice()) {
            (Some(on_disk), _) => path.join(on_disk),
            (None, _) if here => exact,
            (None, [only]) => path.join(only),
            (None, _) => exact,
        };
    }
    path
}

/// Renames `from` to `to` only if nothing is at `to` (`AlreadyExists`
/// otherwise): atomic where the OS and the disk can, so a file put there a
/// moment before is never replaced. ponytail: a disk that can't (some network
/// and FUSE file systems) checks, then renames.
pub fn rename_new(from: &Path, to: &Path) -> io::Result<()> {
    renamore::rename_exclusive_fallback(from, to).map(|_| ())
}

/// Whether the file at `path` is still the one the base recorded, by the
/// plan's fingerprint: size, mtime, and the file ID when the base has one. A
/// file is deleted or written over only then: the file the plan saw, never one
/// put there since.
pub fn unchanged(path: &Path, size: i64, mtime: i64, id: Option<&str>) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|m| {
        m.len() as i64 == size
            && self::mtime(&m) == mtime
            && id.is_none_or(|id| file_id(path).as_deref() == Some(id))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A marker is read as the pair's, another's, or missing; written whole
    /// (nothing left beside it), and its name is skipped at every level.
    #[test]
    fn a_marker_is_read_and_written() {
        let dir = tempfile::tempdir().unwrap();
        let (mine, other) = (Uuid::now_v7(), Uuid::now_v7());
        assert_eq!(marker(dir.path(), mine), Marker::Missing);
        write_marker(dir.path(), mine).unwrap();
        assert_eq!(marker(dir.path(), mine), Marker::Matches);
        assert_eq!(marker(dir.path(), other), Marker::Other);
        assert_eq!(
            std::fs::read_to_string(dir.path().join(MARKER)).unwrap(),
            format!("theca pair {mine}\n")
        );
        // Over another's, and nothing else made.
        write_marker(dir.path(), other).unwrap();
        assert_eq!(marker(dir.path(), other), Marker::Matches);
        let names: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names, [MARKER]);
        // Only its owner's is deleted.
        remove_marker(dir.path(), mine);
        assert_eq!(marker(dir.path(), other), Marker::Matches);
        remove_marker(dir.path(), other);
        assert_eq!(marker(dir.path(), other), Marker::Missing);
    }

    /// Never through a link (it could point anywhere), nor over a folder; what
    /// isn't a marker's shape is another's, whatever it holds.
    #[cfg(unix)]
    #[test]
    fn a_marker_is_never_written_through_a_link() {
        let dir = tempfile::tempdir().unwrap();
        let (pair, target) = (Uuid::now_v7(), dir.path().join("target"));
        std::fs::write(&target, "mine").unwrap();
        std::os::unix::fs::symlink(&target, dir.path().join(MARKER)).unwrap();
        assert!(write_marker(dir.path(), pair).is_err());
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "mine");
        assert_eq!(marker(dir.path(), pair), Marker::Other);
        std::fs::remove_file(dir.path().join(MARKER)).unwrap();
        std::fs::create_dir(dir.path().join(MARKER)).unwrap();
        assert!(write_marker(dir.path(), pair).is_err());
        assert_eq!(marker(dir.path(), pair), Marker::Other);
        std::fs::remove_dir(dir.path().join(MARKER)).unwrap();
        std::fs::write(dir.path().join(MARKER), vec![b'x'; 10_000]).unwrap();
        assert_eq!(marker(dir.path(), pair), Marker::Other);
    }

    /// A folder that may be the pair's on another disk: another device with the
    /// same inode, or with its marker; never the same device (a hard-linked
    /// snapshot shares inodes), nor a Windows volume.
    #[test]
    fn a_folder_moved_to_another_disk_is_told_from_a_copy_on_the_same_one() {
        let moved = moved_disk;
        let unix = !cfg!(windows);
        assert_eq!(moved("1:5", "2:5", false), unix, "numbered afresh");
        assert_eq!(moved("1:5", "2:9", true), unix, "marked, another disk");
        assert!(!moved("1:5", "2:9", false), "nothing says it is the folder");
        assert!(!moved("1:5", "1:9", true), "same device, other inode");
        assert!(!moved("1:5", "1:5", true), "the same: nothing moved");
        assert!(!moved("nonsense", "2:5", true));
    }

    /// A link planted where the part file used to be named (the process's id,
    /// which anyone can read) is never written through.
    #[cfg(unix)]
    #[test]
    fn a_marker_is_never_written_through_a_planted_link() {
        let dir = tempfile::tempdir().unwrap();
        let (pair, target) = (Uuid::now_v7(), dir.path().join("target"));
        std::fs::write(&target, "the user's").unwrap();
        let old_name = format!(".{MARKER}.{:08x}{PART_SUFFIX}", std::process::id());
        std::os::unix::fs::symlink(&target, dir.path().join(old_name)).unwrap();
        write_marker(dir.path(), pair).unwrap();
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "the user's");
        assert_eq!(marker(dir.path(), pair), Marker::Matches);
    }

    /// A folder that can't be written to says so (the engine goes on without).
    #[cfg(unix)]
    #[test]
    fn a_read_only_folder_takes_no_marker() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o555)).unwrap();
        // Root writes anywhere: the test means nothing there.
        let root = std::fs::File::create(dir.path().join("probe")).is_ok();
        let written = write_marker(dir.path(), Uuid::now_v7());
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
        if root {
            return;
        }
        assert!(written.is_err());
        assert!(!dir.path().join(MARKER).exists());
    }

    /// The marker is never scanned, at the root or below, so it is never
    /// uploaded, and what the server has under that name is never trashed.
    #[test]
    fn the_scan_skips_the_marker() {
        let dir = tempfile::tempdir().unwrap();
        write_marker(dir.path(), Uuid::now_v7()).unwrap();
        std::fs::create_dir(dir.path().join("d")).unwrap();
        std::fs::write(dir.path().join("d").join(MARKER), "x").unwrap();
        std::fs::write(dir.path().join("a.txt"), "a").unwrap();
        let found: Vec<_> = scan(dir.path())
            .unwrap()
            .items
            .into_iter()
            .map(|i| i.display())
            .collect();
        assert_eq!(found, ["a.txt", "d"]);
        assert!(skipped(MARKER));
        assert!(!skipped("x.theca-pair"));
    }

    /// Windows: hidden, and written again over itself (a hidden file refuses a
    /// plain truncating open).
    #[cfg(windows)]
    #[test]
    fn the_marker_is_hidden_on_windows() {
        use std::os::windows::fs::MetadataExt;
        let dir = tempfile::tempdir().unwrap();
        let pair = Uuid::now_v7();
        for _ in 0..2 {
            write_marker(dir.path(), pair).unwrap();
            let meta = std::fs::metadata(dir.path().join(MARKER)).unwrap();
            assert_ne!(meta.file_attributes() & 0x2, 0, "hidden");
        }
        assert_eq!(marker(dir.path(), pair), Marker::Matches);
    }

    #[test]
    fn keys_ignore_case_and_normalization() {
        assert_eq!(key("Café.TXT"), key("cafe\u{301}.txt"));
        assert_ne!(key("a.txt"), key("b.txt"));
    }

    /// Each folder's ignore file read as the scan enters it: its items and
    /// those below marked ignored (a deeper file adding its own); an ignored
    /// folder skipped whole unless the server has something there; a
    /// malformed line said, the rest applied.
    #[test]
    fn scan_reads_ignore_files() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("build/deep")).unwrap();
        std::fs::create_dir_all(root.join("src/gen")).unwrap();
        std::fs::write(root.join(".thecaignore"), b"build/\n*.log\n\xff\n").unwrap();
        std::fs::write(root.join("build/deep/x.o"), "x").unwrap();
        std::fs::write(root.join("a.log"), "l").unwrap();
        std::fs::write(root.join("a.txt"), "a").unwrap();
        std::fs::write(root.join("src/.thecaignore"), "gen/\n").unwrap();
        std::fs::write(root.join("src/gen/y.rs"), "y").unwrap();
        std::fs::write(root.join("src/main.rs"), "m").unwrap();

        let scan = scan(root).unwrap();
        let items: Vec<(String, bool)> = scan
            .items
            .iter()
            .map(|i| (i.display(), i.ignored))
            .collect();
        let expected = [
            (".thecaignore", false),
            ("a.log", true),
            ("a.txt", false),
            ("src", false),
            ("src/.thecaignore", false),
            ("src/main.rs", false),
        ];
        assert_eq!(items, expected.map(|(p, i)| (p.to_owned(), i)));
        assert_eq!(scan.not_entered, ["build", "src/gen"]);
        assert_eq!(scan.ignore_problems.len(), 1, "{:?}", scan.ignore_problems);
        assert_eq!(scan.ignore_problems[0].0, ".thecaignore");

        // The server has `build`, and something in `build/deep`: both entered,
        // their content marked; `build/deep`'s own folders only if known too.
        let known = HashSet::from([
            vec!["build".to_owned()],
            vec!["build".to_owned(), "deep".to_owned()],
        ]);
        let scan = scan_entering(root, &known).unwrap();
        let ignored: Vec<String> = scan
            .items
            .iter()
            .filter(|i| i.ignored)
            .map(Item::display)
            .collect();
        assert_eq!(ignored, ["a.log", "build", "build/deep", "build/deep/x.o"]);
        assert_eq!(scan.not_entered, ["src/gen"]);
        let known = HashSet::from([vec!["build".to_owned()]]);
        assert_eq!(
            scan_entering(root, &known).unwrap().not_entered,
            ["build/deep", "src/gen"]
        );
    }

    /// The file IDs below folders, links not followed: where a synced file
    /// moved into a folder the scan didn't enter is found.
    #[test]
    fn ids_below_folders() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("build/deep")).unwrap();
        std::fs::write(root.join("build/deep/a.txt"), "a").unwrap();
        std::fs::write(root.join("b.txt"), "b").unwrap();
        let ids = ids_below(root, &["build".into()]);
        assert!(ids.contains(&file_id(&root.join("build/deep/a.txt")).unwrap()));
        assert!(ids.contains(&file_id(&root.join("build/deep")).unwrap()));
        assert!(!ids.contains(&file_id(&root.join("b.txt")).unwrap()));
    }

    #[test]
    fn scan_skips_what_isnt_synced() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("a/b")).unwrap();
        std::fs::write(root.join("a/b/c.txt"), "c").unwrap();
        std::fs::write(root.join("a/.DS_Store"), "x").unwrap();
        std::fs::write(root.join(format!(".d.txt.0123abcd{PART_SUFFIX}")), "x").unwrap();
        // A user's own file of that suffix is theirs: synced.
        std::fs::write(root.join(format!("mine{PART_SUFFIX}")), "x").unwrap();
        std::fs::write(root.join(".hidden"), "h").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(root.join("a"), root.join("link")).unwrap();
        let scan = scan(root).unwrap();
        let paths: Vec<String> = scan.items.iter().map(Item::display).collect();
        assert_eq!(
            paths,
            [".hidden", "a", "a/b", "a/b/c.txt", "mine.theca-part"]
        );
        #[cfg(unix)]
        assert_eq!(scan.links, ["link"]);
        let c = &scan.items[3];
        assert!(c.is_file && c.size == 1 && c.mtime > 0 && c.file_id.is_some());
    }

    #[test]
    fn resolve_finds_the_spelling_on_disk() {
        let dir = tempfile::tempdir().unwrap();
        let nfd = "cafe\u{301}";
        std::fs::create_dir(dir.path().join(nfd)).unwrap();
        std::fs::write(dir.path().join(nfd).join("A.txt"), "a").unwrap();
        let found = resolve(dir.path(), &[("café", None), ("a.txt", None)]);
        assert_eq!(std::fs::read(&found).unwrap(), b"a");
        // Missing: the server's spelling.
        let missing = resolve(dir.path(), &[("new", None)]);
        assert_eq!(missing, dir.path().join("new"));
    }

    /// Two spellings of a node's name on disk, neither exact: the base's file
    /// ID tells which is the synced file, and without one neither is taken.
    /// The first one listed was, and could be an unsynced file a remote
    /// delete then removed (a disk telling case and normalization apart: ext4).
    #[test]
    fn two_spellings_are_told_by_file_id_or_neither() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("Cafe\u{301}.txt"), "").unwrap();
        std::fs::write(dir.path().join("CAFE\u{301}.txt"), "").unwrap();
        if std::fs::read_dir(dir.path()).unwrap().count() < 2 {
            eprintln!("skipped: {} ignores case", dir.path().display());
            return;
        }
        let found = resolve(dir.path(), &[("café.txt", None)]);
        assert!(!found.exists(), "{found:?}");
        // The base's file ID tells, whichever is listed first.
        let synced = dir.path().join("CAFE\u{301}.txt");
        let id = file_id(&synced);
        assert_eq!(resolve(dir.path(), &[("café.txt", id.as_deref())]), synced);
    }

    /// A file replaced by another of the same size and mtime (an atomic save,
    /// a copy restoring times) is not the synced one: only its file ID says.
    #[test]
    fn a_replaced_file_is_not_unchanged() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.txt");
        std::fs::write(&path, "a").unwrap();
        let meta = std::fs::metadata(&path).unwrap();
        let (size, at) = (meta.len() as i64, mtime(&meta));
        let id = file_id(&path);
        assert!(unchanged(&path, size, at, id.as_deref()));
        let other = dir.path().join("b.txt");
        std::fs::write(&other, "b").unwrap();
        std::fs::File::options()
            .write(true)
            .open(&other)
            .unwrap()
            .set_modified(meta.modified().unwrap())
            .unwrap();
        std::fs::rename(&other, &path).unwrap();
        assert!(!unchanged(&path, size, at, id.as_deref()));
        // Without a file ID in the base, size and mtime decide.
        assert!(unchanged(&path, size, at, None));
    }

    /// B2: a folder of many subfolders is scanned with few files open (run
    /// again in a shell lowering the limit: it holds for the whole process).
    #[cfg(unix)]
    #[test]
    fn a_wide_folder_scans_with_few_open_files() {
        if std::env::var_os("THECA_FEW_FILES").is_none() {
            let status = std::process::Command::new("sh")
                .arg("-c")
                .arg("ulimit -n 64 && exec \"$0\" --exact local::tests::a_wide_folder_scans_with_few_open_files")
                .arg(std::env::current_exe().unwrap())
                .env("THECA_FEW_FILES", "1")
                .status()
                .unwrap();
            assert!(status.success());
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        for i in 0..200 {
            std::fs::create_dir(dir.path().join(format!("d{i}"))).unwrap();
            std::fs::write(dir.path().join(format!("d{i}/f")), "x").unwrap();
        }
        let scan = scan(dir.path()).unwrap();
        assert_eq!(scan.unreadable, []);
        assert_eq!(scan.items.len(), 400);
    }

    /// `hdiutil`, tried again every half second for 30 s while it says the
    /// resource is busy (Spotlight and fseventsd open a volume just mounted
    /// or written to: `couldn't eject "disk5" - Resource busy` failed this
    /// test on a runner, theca/computer#150). What it said if it fails.
    #[cfg(target_os = "macos")]
    fn hdiutil(args: &[&std::ffi::OsStr]) -> Result<(), String> {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        loop {
            let out = std::process::Command::new("hdiutil")
                .args(args)
                .output()
                .unwrap();
            if out.status.success() {
                return Ok(());
            }
            let said = format!(
                "hdiutil {args:?}: {}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            let busy = said.contains("Resource busy") || said.contains("temporarily unavailable");
            if !busy || std::time::Instant::now() > deadline {
                return Err(said);
            }
            std::thread::sleep(std::time::Duration::from_millis(500));
        }
    }

    /// A disk image attached at a folder, force-detached when dropped (a
    /// failing assert included: the image would stay attached).
    #[cfg(target_os = "macos")]
    struct Attached(std::path::PathBuf);

    #[cfg(target_os = "macos")]
    impl Drop for Attached {
        fn drop(&mut self) {
            let _ = hdiutil(&["detach".as_ref(), "-force".as_ref(), self.0.as_os_str()]);
        }
    }

    /// B3: a disk mounted inside the folder is listed, not walked: unmounting
    /// it then deletes nothing (macOS: a disk image, no root needed).
    #[cfg(target_os = "macos")]
    #[test]
    fn another_disk_inside_is_not_walked() {
        let dir = tempfile::tempdir().unwrap();
        let image = dir.path().join("disk.dmg");
        let mount = dir.path().join("pair/mounted");
        std::fs::create_dir_all(&mount).unwrap();
        hdiutil(&[
            "create".as_ref(),
            "-size".as_ref(),
            "2m".as_ref(),
            "-fs".as_ref(),
            "HFS+".as_ref(),
            image.as_os_str(),
        ])
        .unwrap();
        hdiutil(&[
            "attach".as_ref(),
            "-nobrowse".as_ref(),
            "-mountpoint".as_ref(),
            mount.as_os_str(),
            image.as_os_str(),
        ])
        .unwrap();
        let _attached = Attached(mount.clone());
        std::fs::write(mount.join("a.txt"), "on the other disk").unwrap();
        let scan = scan(&dir.path().join("pair")).unwrap();
        assert_eq!(scan.elsewhere, ["mounted"]);
        assert!(scan.items.is_empty(), "{:?}", scan.items);
    }
}
