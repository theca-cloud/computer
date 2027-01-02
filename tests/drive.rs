//! Drives (sprint 16) on Linux (FUSE) and Windows (Cloud Files), against
//! the real server: a drive beside a sync device on one library. A drive's
//! rounds work where `Device::backing` says (Linux: its backing folder;
//! Windows: its own folder); opening a placeholder fetches it.
#![cfg(any(target_os = "linux", windows))]

mod common;

use std::collections::BTreeSet;
use std::path::Path;
#[cfg(target_os = "linux")]
use std::sync::Arc;

use common::*;
use theca::drive::is_placeholder;

/// The `theca` a test's script runs (`pid` its shell).
#[cfg(target_os = "linux")]
fn command_of(pid: u32, named: &str) -> u32 {
    let out = std::process::Command::new("pgrep")
        .args(["-P", &pid.to_string(), "-x", named])
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout).trim().parse().unwrap()
}

fn read(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap_or_default()
}

/// Drives are folders of the state's drives folder, named when added
/// (theca/computer#94): the library's, then with its organization when
/// another drive has the name. Two accounts of one state with the same
/// library; the first one removed and added again takes the plain name back,
/// the second keeps its own.
#[tokio::test(flavor = "multi_thread")]
async fn drives_are_named_in_the_drives_folder() {
    use theca::state::{Mode, State};
    let w = world().await;
    let (dir, state_path, first) = w.logged_in("names").await;
    let state = State::open(&state_path).unwrap();
    let drives = dir.path().join("theca-drives");
    // A second account on the same state, a member of the library.
    let second = w
        .second_account(&state, dir.path(), "second@test.theca", &w.library)
        .await;
    let library = w.library.name.clone();
    let id = w.library.id.to_string();
    let add = async |account: &theca::state::Account| {
        theca::ops::add(&state, account, &id, None, false, Mode::Drive)
            .await
            .unwrap()
    };
    let a = add(&first).await;
    let b = add(&second).await;
    let name = |p: &theca::state::Pair| {
        assert_eq!(
            p.path.parent(),
            Some(drives.as_path()),
            "in the drives folder"
        );
        p.path.file_name().unwrap().to_string_lossy().into_owned()
    };
    assert_eq!(name(&a), library);
    let other = name(&b);
    assert!(
        other != library && other.ends_with(&format!(" - {library}")),
        "{other}"
    );

    // The first removed and added again: the plain name is free again, and
    // the second's is not renamed.
    theca::ops::remove(&state, &a, false).unwrap();
    let again = add(&first).await;
    assert_eq!(name(&again), library);
    let b_now = state.pair(b.id).unwrap().unwrap();
    assert_eq!(name(&b_now), other);
}

/// Two drives of two accounts of one state (the same library in both) are
/// two folders of one sync root, the drives folder (theca/computer#94,
/// Windows): each fetches what is opened of its own; a drive's folder isn't
/// deleted nor renamed, nor a file moved across two drives; a file made at
/// the top stays a file of nobody's; removing one drive leaves the other and
/// the root, the last takes the sync root and the folder. (Run by GitHub's
/// Windows runner only.)
#[cfg(windows)]
#[tokio::test(flavor = "multi_thread")]
async fn drives_are_folders_of_one_sync_root() {
    use theca::state::Mode;
    let w = world().await;
    let notes = w
        .admin
        .create_library(w.organization, "Notes")
        .await
        .unwrap();
    w.upload(&notes, "n.txt", b"notes").await;
    let mut a = w.device_for("a", &w.library, false).await;
    let state = a.state();
    let first = state.accounts().unwrap().remove(0);
    let dir = state.path().unwrap().parent().unwrap().to_owned();
    // Windows takes no sync root in the temp folder (`UNABLE_TO_MASK_PATH`):
    // the drives folder in the user's profile, as a user's is.
    let profile = tempfile::Builder::new()
        .prefix("theca-drive-")
        .tempdir_in(std::env::var("USERPROFILE").unwrap())
        .unwrap();
    own_drives(&state, profile.path());
    let second = w
        .second_account(&state, &dir, "two@test.theca", &notes)
        .await;
    let id = notes.id.to_string();
    let one = theca::ops::add(&state, &first, &id, None, false, Mode::Drive)
        .await
        .unwrap();
    let two = theca::ops::add(&state, &second, &id, None, false, Mode::Drive)
        .await
        .unwrap();
    let drives = one.path.parent().unwrap().to_owned();
    let name = |p: &theca::state::Pair| p.path.file_name().unwrap().to_string_lossy().into_owned();
    let (n1, n2) = (name(&one), name(&two));
    assert_ne!(n1, n2);
    assert!(
        theca::drive::cloud::registered(&state),
        "one sync root, on the drives folder"
    );

    a.restart();
    // Each drive's own file, fetched when opened.
    for p in [&one, &two] {
        eventually("its own file", || async {
            listed(&p.path).await.contains("n.txt")
        })
        .await;
        let file = p.path.join("n.txt");
        let content = in_drive("a file opened", move || std::fs::read_to_string(file)).await;
        assert_eq!(content.unwrap(), "notes");
    }
    assert_eq!(top(&drives).await, BTreeSet::from([n1.clone(), n2.clone()]));

    // A drive's folder isn't the user's to delete nor to rename, and nothing
    // moves from a drive to another.
    let at = |name: &str| drives.join(name);
    // As Explorer does (`move`, `rmdir`): Rust's `rename` and `remove_dir_all`
    // go by POSIX semantics, which Windows doesn't tell the sync root about.
    let classic = |command: &str, args: &[&Path]| {
        let out = std::process::Command::new("cmd")
            .args(["/C", command])
            .args(args)
            .output()
            .unwrap();
        out.status.success()
    };
    assert!(
        !classic("move", &[&at(&n1), &at("renamed")]),
        "a drive was renamed"
    );
    assert!(one.path.exists() && !at("renamed").exists());
    assert!(
        !classic(
            "move",
            &[&one.path.join("n.txt"), &two.path.join("moved.txt")]
        ),
        "a file moved across two drives"
    );
    assert!(one.path.join("n.txt").exists() && !two.path.join("moved.txt").exists());
    // Inside a drive, what a drive does.
    assert_eq!(
        errno("a folder in a drive", {
            let p = one.path.join("sub");
            move || std::fs::create_dir(p)
        })
        .await,
        None
    );
    // A file made at the top can't be refused: it stays, belongs to no drive,
    // and nothing uploads it.
    let loose = at("loose.txt");
    std::fs::write(&loose, "nobody's").unwrap();
    tokio::time::sleep(std::time::Duration::from_secs(3)).await;
    assert!(loose.exists());
    assert!(!w.remote(&notes).await.contains_key("loose.txt"));

    // Last: `rmdir /S` first deletes what the drive holds.
    assert!(
        !classic("rmdir", &[Path::new("/S"), Path::new("/Q"), &at(&n1)]),
        "a drive's folder was deleted"
    );
    assert!(one.path.exists());

    // One drive removed: its folder goes, the other stays open, the root stays.
    theca::ops::remove(&state, &one, false).unwrap();
    eventually("the first drive withdrawn", || async {
        !one.path.exists() && top(&drives).await.contains(&n2)
    })
    .await;
    assert!(theca::drive::cloud::registered(&state));
    assert!(!listed(&two.path).await.is_empty());
    // The last takes the sync root and the folder.
    std::fs::remove_file(&loose).unwrap();
    theca::ops::remove(&state, &two, false).unwrap();
    // Once the engines have closed the connection (an engine that stopped on
    // a removal under its feet took 30 s: theca/computer#113).
    eventually("the sync root and the folder taken", || async {
        !theca::drive::cloud::registered(&state) && !drives.exists()
    })
    .await;
    a.stop().await;
}

/// What the drives folder lists, through the mount.
async fn top(drives: &Path) -> BTreeSet<String> {
    let drives = drives.to_owned();
    in_drive("the drives folder listed", move || {
        std::fs::read_dir(&drives)
            .map(|d| {
                d.flatten()
                    .map(|e| e.file_name().to_string_lossy().into_owned())
                    .collect()
            })
            .unwrap_or_default()
    })
    .await
}

/// The error number an operation in the drives folder failed with (none: it
/// worked).
async fn errno(
    what: &'static str,
    call: impl FnOnce() -> std::io::Result<()> + Send + 'static,
) -> Option<i32> {
    in_drive(what, move || {
        call().err().map(|e| e.raw_os_error().unwrap_or(-1))
    })
    .await
}

/// Two drives of two accounts of one state (the same library in both) are
/// two folders of one mount of the drives folder (theca/computer#94): each
/// opens its own files; the top level refuses what isn't Theca's to make,
/// and a move across two drives; removing one leaves the other, and the last
/// takes the mount and the folder with it.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread")]
async fn drives_are_folders_of_one_mount() {
    use theca::state::Mode;
    if !fuse() {
        return;
    }
    // The top folder is read-only: the kernel refuses what changes it, before
    // the mount is asked.
    const EACCES: i32 = 13;
    const EXDEV: i32 = 18;
    let w = world().await;
    let notes = w
        .admin
        .create_library(w.organization, "Notes")
        .await
        .unwrap();
    w.upload(&notes, "n.txt", b"notes").await;
    let mut a = w.device_in_a_child("a", false).await;
    let state = a.state();
    let first = state.accounts().unwrap().remove(0);
    let dir = state.path().unwrap().parent().unwrap().to_owned();
    let second = w
        .second_account(&state, &dir, "two@test.theca", &notes)
        .await;
    let id = notes.id.to_string();
    let one = theca::ops::add(&state, &first, &id, None, false, Mode::Drive)
        .await
        .unwrap();
    let two = theca::ops::add(&state, &second, &id, None, false, Mode::Drive)
        .await
        .unwrap();
    let drives = one.path.parent().unwrap().to_owned();
    assert!(
        !drives.exists(),
        "the drives folder exists while mounted only"
    );
    let name = |p: &theca::state::Pair| p.path.file_name().unwrap().to_string_lossy().into_owned();
    let (n1, n2) = (name(&one), name(&two));
    assert_ne!(n1, n2);

    a.restart();
    eventually("both drives listed", || async {
        top(&drives).await == BTreeSet::from([n1.clone(), n2.clone()])
    })
    .await;
    for p in [&one, &two] {
        eventually("its own files", || async {
            listed(&p.path).await.contains("n.txt")
        })
        .await;
        // Read back through the mount (the same node, in two drives: two inodes).
        let file = p.path.join("n.txt");
        let content = in_drive("a file opened", move || std::fs::read_to_string(file)).await;
        assert_eq!(content.unwrap(), "notes");
    }
    // One mount, on the drives folder: no drive has one of its own.
    assert!(theca::drive::fuse::mounted(&drives));
    assert!(!theca::drive::fuse::mounted(&one.path) && !theca::drive::fuse::mounted(&two.path));

    // The top level is Theca's.
    let at = |name: &str| drives.join(name);
    assert_eq!(
        errno("a file at the top", {
            let p = at("x.txt");
            move || std::fs::File::create(p).map(|_| ())
        })
        .await,
        Some(EACCES)
    );
    assert_eq!(
        errno("a folder at the top", {
            let p = at("x");
            move || std::fs::create_dir(p)
        })
        .await,
        Some(EACCES)
    );
    assert_eq!(
        errno("a drive renamed", {
            let (from, to) = (at(&n1), at("renamed"));
            move || std::fs::rename(from, to)
        })
        .await,
        Some(EACCES)
    );
    assert_eq!(
        errno("a drive deleted", {
            let p = at(&n1);
            move || std::fs::remove_dir(p)
        })
        .await,
        Some(EACCES)
    );
    assert_eq!(
        errno("a move across two drives", {
            let (from, to) = (one.path.join("n.txt"), two.path.join("moved.txt"));
            move || std::fs::rename(from, to)
        })
        .await,
        Some(EXDEV)
    );
    // Inside a drive, anything a drive does.
    assert_eq!(
        errno("a folder in a drive", {
            let p = one.path.join("sub");
            move || std::fs::create_dir(p)
        })
        .await,
        None
    );
    assert_eq!(
        errno("a file renamed in a drive", {
            let (from, to) = (one.path.join("n.txt"), one.path.join("sub/n.txt"));
            move || std::fs::rename(from, to)
        })
        .await,
        None
    );

    // One drive removed: it leaves the list, the other stays open.
    theca::ops::remove(&state, &one, false).unwrap();
    eventually("the first drive withdrawn", || async {
        top(&drives).await == BTreeSet::from([n2.clone()])
    })
    .await;
    // (Its own library's file, where the other drive's rename put it.)
    let still = listed(&two.path).await;
    assert!(
        still.contains("n.txt") || still.contains("sub/n.txt"),
        "{still:?}"
    );
    // The last one takes the mount, and the folder, with it.
    theca::ops::remove(&state, &two, false).unwrap();
    eventually("nothing mounted, no drives folder", || async {
        !theca::drive::fuse::mounted(&drives) && !drives.exists()
    })
    .await;
    a.stop().await;
}

/// A drive made by 1.3.x (a folder of its own outside the drives folder, its
/// own mount) moves into the drives folder at the first start of this
/// version (theca/computer#94): the same drive, its files and an edit not
/// uploaded kept, its old folder gone, said once.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread")]
async fn a_drive_made_by_1_3_moves_into_the_drives_folder() {
    use theca::state::Mode;
    if !fuse() {
        return;
    }
    let w = world().await;
    let notes = w
        .admin
        .create_library(w.organization, "Notes")
        .await
        .unwrap();
    w.upload(&notes, "n.txt", b"notes").await;
    let mut a = w.device_in_a_child("a", false).await;
    let state = a.state();
    let account = state.accounts().unwrap().remove(0);
    let dir = state.path().unwrap().parent().unwrap().to_owned();
    let made = theca::ops::add(
        &state,
        &account,
        &notes.id.to_string(),
        None,
        false,
        Mode::Drive,
    )
    .await
    .unwrap();
    let drives = made.path.parent().unwrap().to_owned();
    // Put back as 1.3.x had it: a folder of its own, outside the drives folder.
    let old = dir.join("elsewhere").join("Notes");
    std::fs::create_dir_all(&old).unwrap();
    let root_file_id = state.pair(made.id).unwrap().unwrap().root_file_id;
    state
        .set_pair_path(made.id, &old, root_file_id.as_deref())
        .unwrap();
    // An edit not uploaded, in the drive's files.
    let backing = theca::drive::backing(&state, made.id).unwrap();
    std::fs::write(backing.join("edit.txt"), "not uploaded").unwrap();

    a.restart();
    eventually("the drive in the drives folder", || async {
        state.pair(made.id).unwrap().unwrap().path == drives.join("Notes")
    })
    .await;
    assert!(!old.exists(), "the old folder is left behind");
    let moved = state.pair(made.id).unwrap().unwrap();
    assert_eq!(moved.library, notes.id, "the same drive");
    let folder = drives.join("Notes");
    eventually("its files in the one mount", || async {
        let listed = listed(&folder).await;
        listed.contains("n.txt") && listed.contains("edit.txt")
    })
    .await;
    eventually("the edit not uploaded went up", || async {
        w.remote(&notes).await.get("edit.txt") == Some(&Some(b"not uploaded".to_vec()))
    })
    .await;
    let said = |a: &Device| {
        a.notices()
            .iter()
            .filter(|n| n.contains("Your drives moved"))
            .count()
    };
    assert_eq!(said(&a), 1, "said once");
    // A second start has nothing to move, and says nothing more.
    a.stop().await;
    a.restart();
    tokio::time::sleep(std::time::Duration::from_secs(3)).await;
    assert_eq!(said(&a), 1);
    a.stop().await;
}

/// A drive paused stays listed, as a stopped sync pair's folder stays: what
/// is downloaded opens, a placeholder doesn't (and nothing is fetched for
/// it), a file saved there is uploaded once it resumes.
#[tokio::test(flavor = "multi_thread")]
async fn a_paused_drive_stays_listed() {
    if !fuse() {
        return;
    }
    let w = world().await;
    let s = w.device("sync").await;
    s.write("a.txt", "hello");
    s.write("b.txt", "world");
    w.converge(&[&s]).await;
    let mut d = w.drive("drive").await;
    let (folder, backing) = (d.folder.clone(), d.backing());
    eventually("listed", || async { listed(&folder).await.len() == 2 }).await;
    let opened = |name: &str| {
        let path = folder.join(name);
        in_drive("a file opened", move || std::fs::read_to_string(path))
    };
    assert_eq!(opened("a.txt").await.unwrap(), "hello");

    let (state, id) = (d.state(), d.pair().id);
    state.set_paused(id, true).unwrap();
    // The engine looks every second: once it has, it no longer serves the
    // drive, and a placeholder fails to open (opened before, it would be
    // fetched).
    tokio::time::sleep(std::time::Duration::from_secs(3)).await;
    let refused = opened("b.txt").await.expect_err("a placeholder opened");
    // (FUSE answers EIO; Windows says its own cloud error.)
    #[cfg(target_os = "linux")]
    assert_eq!(refused.raw_os_error(), Some(5), "EIO: {refused}");
    #[cfg(windows)]
    let _ = refused;
    assert!(
        is_placeholder(&backing.join("b.txt")),
        "nothing was fetched"
    );
    assert_eq!(opened("a.txt").await.unwrap(), "hello", "downloaded opens");
    assert!(listed(&folder).await.contains("b.txt"), "still listed");
    let saved = folder.join("saved.txt");
    in_drive("a file saved", move || std::fs::write(saved, "meanwhile"))
        .await
        .unwrap();

    state.set_paused(id, false).unwrap();
    eventually("uploaded on resume", || async {
        w.remote(&w.library).await.get("saved.txt") == Some(&Some(b"meanwhile".to_vec()))
    })
    .await;
    eventually("b.txt opens again", || async {
        opened("b.txt").await.is_ok_and(|c| c == "world")
    })
    .await;
    d.stop().await;
}

/// The file's download over: a read answers as its chunks land, and the
/// placeholder's mark goes a moment later.
async fn downloaded(backing: &Path) {
    eventually("downloaded", || async { !is_placeholder(backing) }).await;
}

/// Everything listed as placeholders; a file fetched when asked, recorded;
/// changed on the server, evicted again; kept (its folder), downloaded; an
/// edit in the drive uploaded.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread")]
async fn a_drive_shows_everything_and_fetches_what_is_opened() {
    if !fuse() {
        return;
    }
    let w = world().await;
    let s = w.device("sync").await;
    s.write("a.txt", "hello");
    s.write("d/b.txt", "inside");
    w.converge(&[&s]).await;
    let d = w.drive("drive").await;
    let backing = d.backing();
    let (a, b) = (backing.join("a.txt"), backing.join("d/b.txt"));
    eventually("everything as placeholders", || async {
        is_placeholder(&a)
            && is_placeholder(&b)
            && std::fs::metadata(&a).is_ok_and(|m| m.len() == 5)
    })
    .await;

    let state = Arc::new(d.state());
    let opened = d.folder.join("a.txt");
    in_drive("a.txt opened", move || std::fs::read_to_string(opened))
        .await
        .unwrap();
    assert_eq!(read(&a), "hello");
    downloaded(&a).await;

    s.write("a.txt", "hello again");
    eventually("evicted for the server's change", || async {
        is_placeholder(&a) && std::fs::metadata(&a).is_ok_and(|m| m.len() == 11)
    })
    .await;

    // As `theca keep` does it, from another process than the engine's: the
    // pair's counter tells it.
    theca::ops::keep(&state, &d.folder.join("d"), true).unwrap();
    eventually("a kept folder's file downloaded", || async {
        read(&b) == "inside"
    })
    .await;

    std::fs::write(&b, "edited in the drive").unwrap();
    settle(&b);
    eventually("the drive's edit synced", || async {
        read(&s.path("d/b.txt")) == "edited in the drive"
    })
    .await;
}

/// A kept folder's file downloading in a drive's round is what is left to
/// transfer there: counted by its size, while the placeholders beside it (a
/// name, a size, no content) are not.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread")]
async fn a_kept_folder_downloading_is_counted_and_the_placeholders_are_not() {
    if !fuse() {
        return;
    }
    const MIB: usize = 1024 * 1024;
    let (w, wire) = world_cut().await;
    let s = w.device("sync").await;
    s.write("other.txt", "listed, never opened");
    let big = noise(32 * MIB);
    std::fs::create_dir_all(s.path("k")).unwrap();
    std::fs::write(s.path("k/big.bin"), &big).unwrap();
    settle(&s.path("k/big.bin"));
    w.converge(&[&s]).await;
    let mut d = w.drive("drive").await;
    let backing = d.backing();
    eventually("everything as placeholders", || async {
        is_placeholder(&backing.join("other.txt")) && is_placeholder(&backing.join("k/big.bin"))
    })
    .await;
    assert_eq!(d.progress(), None, "listing placeholders transfers nothing");

    // A file arrives while the drive is off, and its folder is kept: the
    // drive's next round plans a placeholder and a download together.
    d.stop().await;
    s.write("late.txt", "arrived while the drive was off");
    w.converge(&[&s]).await;
    theca::ops::keep(&d.state(), &d.folder.join("k"), true).unwrap();
    // A few chunks through, then a stall.
    wire.budget
        .store(8 * MIB, std::sync::atomic::Ordering::SeqCst);
    d.restart();
    eventually("the kept file downloading", || async {
        d.progress()
            .is_some_and(|c| c.bytes_done > 0 && c.bytes_done < c.bytes)
    })
    .await;
    let held = d.progress().unwrap();
    assert_eq!((held.files, held.bytes), (1, big.len() as u64), "{held:?}");

    wire.budget
        .store(usize::MAX, std::sync::atomic::Ordering::SeqCst);
    eventually("the round ended", || async { d.progress().is_none() }).await;
    eventually("the kept file downloaded", || async {
        !is_placeholder(&backing.join("k/big.bin"))
    })
    .await;
    assert!(is_placeholder(&backing.join("other.txt")));
    assert!(is_placeholder(&backing.join("late.txt")), "it arrived");
}

/// What the drive's folder lists, through the mount.
async fn listed(folder: &Path) -> BTreeSet<String> {
    let folder = folder.to_owned();
    in_drive("the drive listed", move || {
        theca::local::scan(&folder)
            .map(|s| s.items.into_iter().map(|i| i.path.join("/")).collect())
            .unwrap_or_default()
    })
    .await
}

/// A placeholder renamed over another, opened before a round records it:
/// it opens with its own content, never the one it replaced; and the
/// server ends as the rename says.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread")]
async fn a_placeholder_renamed_over_another_opens_as_itself() {
    if !fuse() {
        return;
    }
    let w = world().await;
    let s = w.device("sync").await;
    s.write("a.txt", "aaa");
    s.write("b.txt", "bbb");
    w.converge(&[&s]).await;
    let d = w.drive("drive").await;
    let folder = d.folder.clone();
    eventually("listed", || async { listed(&folder).await.len() == 2 }).await;
    let (a, b) = (folder.join("a.txt"), folder.join("b.txt"));
    let opened = in_drive("b.txt renamed over a.txt, then opened", move || {
        std::fs::rename(&b, &a).unwrap();
        std::fs::read_to_string(&a).unwrap()
    })
    .await;
    assert_eq!(opened, "bbb");
    eventually("the rename on the server", || async {
        read(&s.path("a.txt")) == "bbb" && !s.path("b.txt").exists()
    })
    .await;
}

/// Through the mount: the library listed, a file opened fetched; a file
/// created, renamed, deleted there reaches the other device.
#[tokio::test(flavor = "multi_thread")]
async fn a_mounted_drive_is_the_library() {
    if !fuse() {
        return;
    }
    let w = world().await;
    let s = w.device("sync").await;
    s.write("a.txt", "hello");
    s.write("d/b.txt", "inside");
    w.converge(&[&s]).await;
    let mut d = w.drive("drive").await;
    let folder = d.folder.clone();
    eventually("the library listed in the drive", || async {
        listed(&folder).await == ["a.txt", "d", "d/b.txt"].map(String::from).into()
    })
    .await;
    let a = folder.join("a.txt");
    assert_eq!(
        in_drive("a.txt opened", move || std::fs::read_to_string(a))
            .await
            .unwrap(),
        "hello"
    );
    let a_backing = d.backing().join("a.txt");
    downloaded(&a_backing).await;

    let new = folder.join("d/new.txt");
    in_drive("d/new.txt written", move || {
        std::fs::write(&new, "made in the drive")
    })
    .await
    .unwrap();
    eventually("a file made in the drive uploaded", || async {
        read(&s.path("d/new.txt")) == "made in the drive"
    })
    .await;
    // Only read: no new version on the server.
    let fetched = d
        .state()
        .entries(d.pair().id)
        .unwrap()
        .into_iter()
        .find(|e| e.name == "a.txt")
        .unwrap();
    assert_eq!(w.admin.versions(fetched.node).await.unwrap().len(), 1);
    let (from, to) = (folder.join("d/b.txt"), folder.join("renamed.txt"));
    in_drive("d/b.txt renamed", move || std::fs::rename(from, to))
        .await
        .unwrap();
    let gone = folder.join("a.txt");
    in_drive("a.txt deleted", move || std::fs::remove_file(gone))
        .await
        .unwrap();
    eventually("a rename and a delete in the drive synced", || async {
        read(&s.path("renamed.txt")) == "inside"
            && !s.path("d/b.txt").exists()
            && !s.path("a.txt").exists()
    })
    .await;
    d.stop().await;
}

/// An open that fetches says, at debug, how long it waited for a slot and how
/// long the download took (theca/computer#116): what a trace of a slow drive
/// reads.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread")]
async fn a_fetch_says_how_long_it_waited_and_took() {
    if !fuse() {
        return;
    }
    let w = world().await;
    let s = w.device("sync").await;
    s.write("a.txt", "hello");
    w.converge(&[&s]).await;
    let mut d = w.drive("drive").await;
    let folder = d.folder.clone();
    eventually("the library listed in the drive", || async {
        listed(&folder).await == ["a.txt"].map(String::from).into()
    })
    .await;
    assert!(!d.said().contains("fetch timed"), "nothing fetched yet");
    let a = folder.join("a.txt");
    in_drive("a.txt opened", move || std::fs::read_to_string(a))
        .await
        .unwrap();
    eventually("the fetch's timing in the engine's log", || async {
        d.said()
            .lines()
            .any(|l| l.contains("fetch timed") && l.contains("waited") && l.contains("took"))
    })
    .await;
    d.stop().await;
}

/// Files saved in a drive's folder while Theca wasn't running block its
/// mount, said; moved out, it mounts by itself.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread")]
async fn files_saved_while_stopped_block_the_mount() {
    if !fuse() {
        return;
    }
    let w = world().await;
    let s = w.device("sync").await;
    s.write("a.txt", "hello");
    w.converge(&[&s]).await;
    let mut d = w.drive("drive").await;
    let folder = d.folder.clone();
    let drives = folder.parent().unwrap().to_owned();
    eventually("mounted", || async {
        listed(&folder).await.contains("a.txt")
    })
    .await;
    d.stop().await;
    // The drives folder is Theca's while mounted only: gone with the engine.
    assert!(!drives.exists(), "the drives folder outlives its mount");
    std::fs::create_dir_all(&drives).unwrap();
    std::fs::write(drives.join("saved.txt"), "while stopped").unwrap();
    d.restart();
    eventually("stopped, saying why", || async {
        d.pair().stop.is_some()
            && d.notices()
                .iter()
                .any(|n| n.contains("while Theca wasn't running"))
    })
    .await;
    assert_eq!(
        read(&drives.join("saved.txt")),
        "while stopped",
        "never hidden"
    );
    std::fs::remove_file(drives.join("saved.txt")).unwrap();
    eventually("mounted again", || async {
        listed(&folder).await.contains("a.txt")
    })
    .await;
    assert!(d.pair().stop.is_none());
    d.stop().await;
    assert!(!drives.exists(), "the drives folder outlives its mount");
}

/// Over the drive limit after a fetch, the least recently used leave first,
/// back to placeholders; a file kept (from another process: the pair's
/// counter) is downloaded, and never counted.
#[tokio::test(flavor = "multi_thread")]
async fn the_limit_evicts_the_least_recently_used() {
    if !fuse() {
        return;
    }
    let w = world().await;
    let s = w.device("sync").await;
    for name in ["a.txt", "b.txt", "c.txt", "d.txt"] {
        s.write(name, &name[..1].repeat(1000));
    }
    w.converge(&[&s]).await;
    let mut d = w.drive("drive").await;
    let (folder, backing) = (d.folder.clone(), d.backing());
    eventually("listed", || async { listed(&folder).await.len() == 4 }).await;
    let open = |name: &str| {
        let path = folder.join(name);
        in_drive("a file opened", move || {
            std::fs::read_to_string(path).unwrap()
        })
    };
    let state = d.state();
    let pair = d.pair();
    let used = |name: &str| {
        let e = state
            .entry_at(pair.id, pair.root, &[name.to_owned()])
            .unwrap()
            .unwrap();
        state.used(pair.id).unwrap().get(&e.node).copied()
    };
    // Their uses, apart: stamps are in seconds, and each open also queues
    // one that nothing waits for, which landing after a `set_used` of the
    // test would undo it (the order is the opens', not forced).
    for name in ["a.txt", "b.txt", "c.txt"] {
        assert_eq!(open(name).await.len(), 1000);
        tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
    }
    eventually("their uses stamped, in the order of the opens", || async {
        matches!(
            (used("a.txt"), used("b.txt"), used("c.txt")),
            (Some(a), Some(b), Some(c)) if a < b && b < c
        )
    })
    .await;
    state.set_drive_limit(2500).unwrap();
    // A fetch checks the limit: four files, 4000 bytes; the two oldest go.
    assert_eq!(open("d.txt").await.len(), 1000);
    let evicted = |name: &str| is_placeholder(&backing.join(name));
    eventually("the two least recently used evicted", || async {
        evicted("a.txt") && evicted("b.txt")
    })
    .await;
    assert!(!evicted("c.txt") && !evicted("d.txt"));
    assert_eq!(open("a.txt").await.len(), 1000, "fetched again when opened");

    // The rounds that fetch woke ended, and their retry (5 s): only the
    // keep can bring one.
    eventually("up to date", || async { d.pair().activity == "up to date" }).await;
    tokio::time::sleep(std::time::Duration::from_secs(6)).await;
    theca::ops::keep(&state, &folder.join("b.txt"), true).unwrap();
    eventually("a file kept downloaded", || async { !evicted("b.txt") }).await;
    let usage = theca::drive::usage(&state, &pair).unwrap();
    assert_eq!((usage.kept, usage.waiting), (1, 0));

    // Kept through Explorer (only Windows' pin): never counted either.
    #[cfg(windows)]
    {
        theca::drive::cloud::pin(&folder.join("c.txt"), true).unwrap();
        state.set_drive_limit(1).unwrap();
        eventually("what isn't kept evicted", || async {
            evicted("a.txt") && evicted("d.txt")
        })
        .await;
        tokio::time::sleep(std::time::Duration::from_secs(3)).await;
        assert!(!evicted("c.txt") && !evicted("b.txt"));
    }
    d.stop().await;
}

/// A drive removed: an edit not uploaded yet is moved out to
/// `<default folder>/<library> (not uploaded)`, and so is what the server
/// never gets (an ignored folder, a name the scan skips, a link);
/// everything else goes.
#[tokio::test(flavor = "multi_thread")]
async fn removing_a_drive_keeps_only_what_isnt_uploaded() {
    if !fuse() {
        return;
    }
    let w = world().await;
    let s = w.device("sync").await;
    s.write("a.txt", "hello");
    w.converge(&[&s]).await;
    let mut d = w.drive("drive").await;
    let (folder, backing) = (d.folder.clone(), d.backing());
    eventually("listed", || async {
        listed(&folder).await.contains("a.txt")
    })
    .await;
    d.stop().await;
    // Saved, and Theca stopped before it went up.
    std::fs::create_dir(backing.join("new")).unwrap();
    std::fs::write(backing.join("new/edit.txt"), "not uploaded").unwrap();
    std::fs::write(backing.join(".thecaignore"), "build/\n").unwrap();
    std::fs::create_dir(backing.join("build")).unwrap();
    std::fs::write(backing.join("build/out.bin"), "ignored").unwrap();
    std::fs::write(backing.join(".DS_Store"), "skipped").unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink("a.txt", backing.join("link")).unwrap();
    let state = d.state();
    let kept = theca::ops::remove(&state, &d.pair(), false).unwrap();
    let aside = d.account.default_folder.join("Docs (not uploaded)");
    assert_eq!(read(&aside.join("new/edit.txt")), "not uploaded");
    assert_eq!(read(&aside.join("build/out.bin")), "ignored");
    assert_eq!(read(&aside.join(".DS_Store")), "skipped");
    assert_eq!(read(&aside.join(".thecaignore")), "build/\n");
    #[cfg(unix)]
    assert!(aside.join("link").symlink_metadata().unwrap().is_symlink());
    // No engine ran: finished here, not handed over.
    assert_eq!(
        kept,
        theca::ops::Removed::Done(if cfg!(unix) { 5 } else { 4 })
    );
    assert!(!backing.exists());
    assert!(state.pairs().unwrap().is_empty());
}

/// A drive removed by `theca remove` while Theca runs (theca/computer#53): the
/// CLI hands the removal over and waits, and the engine withdraws the drive
/// before it finishes the removal. A program that has a file of the drive
/// open and writes through it meanwhile (or saves a new file) either gets an
/// error, or finds what it wrote in `<library> (not uploaded)`; after the
/// withdrawal it always gets an error, never a silent loss into a file
/// already deleted.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread")]
async fn removing_a_drive_while_theca_runs_loses_no_edit_saved_meanwhile() {
    use std::os::unix::fs::FileExt;
    if !fuse() {
        return;
    }
    let w = world().await;
    let s = w.device("sync").await;
    s.write("a.txt", "hello");
    w.converge(&[&s]).await;
    let mut d = w.drive_without_keychain("drive").await;
    let (folder, backing) = (d.folder.clone(), d.backing());
    eventually("listed", || async {
        listed(&folder).await.contains("a.txt")
    })
    .await;
    // A program has the file open for writing (the mount downloads it).
    let path = folder.join("a.txt");
    let open = Arc::new(
        in_drive("a.txt opened", move || {
            std::fs::OpenOptions::new().write(true).open(&path)
        })
        .await
        .unwrap(),
    );
    // `theca remove` beside the running engine: it hands the removal over and
    // waits for it to finish, and the program goes on writing meanwhile.
    let cli = std::process::Command::new(env!("CARGO_BIN_EXE_theca"))
        .arg("--state")
        .arg(&d.state_path)
        .args(["remove", "Docs"])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    // The program writes through its handle, and saves a new file (a
    // temporary name renamed over), as soon as it can: the drive is still
    // served (what it wrote is kept) or already withdrawn (it is refused).
    let (handle, save) = (open.clone(), folder.clone());
    let (wrote, saved) = in_drive("written through the open file", move || {
        let wrote = handle.write_all_at(b"edited, longer", 0);
        let saved = std::fs::write(save.join(".saved.tmp"), "saved")
            .and_then(|()| std::fs::rename(save.join(".saved.tmp"), save.join("saved.txt")));
        (wrote, saved)
    })
    .await;
    let out = tokio::task::spawn_blocking(move || cli.wait_with_output())
        .await
        .unwrap()
        .unwrap();
    let said = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(
        out.status.success(),
        "{said}{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let aside = d.account.default_folder.join("Docs (not uploaded)");
    // Waited for: the drive is gone when the command returns.
    assert!(
        said.contains("Removed;") && said.contains(&aside.display().to_string()),
        "{said}"
    );
    eventually("the removal finished by the engine", || async {
        !backing.exists() && !backing.with_extension("removal").exists()
    })
    .await;
    if wrote.is_ok() {
        assert_eq!(read(&aside.join("a.txt")), "edited, longer");
    }
    if saved.is_ok() {
        assert_eq!(read(&aside.join("saved.txt")), "saved");
    }
    if wrote.is_ok() || saved.is_ok() {
        assert!(
            d.notices()
                .iter()
                .any(|n| n.contains("A removed drive had")),
            "{:?}",
            d.notices()
        );
    }
    // Withdrawn now: the folder is gone from the drives folder, and a write
    // through the handle is refused instead of lost.
    let handle = open.clone();
    let late = in_drive("written after the removal", move || {
        handle.write_all_at(b"late", 0)
    })
    .await;
    assert!(late.is_err(), "a write after the removal was accepted");
    let gone = folder.clone();
    assert!(!in_drive("the folder looked for", move || gone.exists()).await);
    d.stop().await;
}

/// A drive added again while an engine still has the removal of the one before
/// to finish: the pair table gives the highest ID back, and the new drive
/// would be served from the folder the engine is emptying, its files moved out
/// as the old drive's (theca/computer#53). Refused while an engine holds the
/// state (its lock stands in for one that isn't visible here, as the engine
/// of a service is); once none does, `add` finishes the removal first.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread")]
async fn a_drive_isnt_added_over_the_removal_of_the_one_before() {
    use theca::state::Mode;
    if !fuse() {
        return;
    }
    let w = world().await;
    let s = w.device("sync").await;
    s.write("a.txt", "hello");
    w.converge(&[&s]).await;
    let mut d = w.drive_without_keychain("drive").await;
    let (folder, backing) = (d.folder.clone(), d.backing());
    eventually("listed", || async {
        listed(&folder).await.contains("a.txt")
    })
    .await;
    d.stop().await;
    let (state, pair) = (d.state(), d.pair());
    let journal = backing.with_extension("removal");
    let engine = theca::lock(&d.state_path).unwrap();
    let removed = theca::ops::remove(&state, &pair, false).unwrap();
    assert!(
        matches!(removed, theca::ops::Removed::Handed { .. }),
        "{removed:?}"
    );
    assert!(
        journal.exists() && backing.exists(),
        "waiting for its engine"
    );
    let library = w.library.id.to_string();
    let add = || theca::ops::add(&state, &d.account, &library, None, false, Mode::Drive);
    let refused = add().await.unwrap_err();
    assert!(
        refused.to_string().contains("removal of an earlier drive"),
        "{refused}"
    );
    assert!(state.pairs().unwrap().is_empty(), "left behind: {refused}");
    assert!(journal.exists() && backing.exists(), "not its to finish");
    // Nobody runs: the removal is finished first, and the drive is added.
    drop(engine);
    add().await.unwrap();
    assert_eq!(state.pairs().unwrap().len(), 1);
    assert!(!journal.exists());
}

/// `theca free`: a running engine evicts at once (within seconds), a file
/// open right after it closes; with no engine, it goes here and now; an
/// edit not uploaded yet is refused.
#[tokio::test(flavor = "multi_thread")]
async fn free_frees_now() {
    if !fuse() {
        return;
    }
    let w = world().await;
    let s = w.device("sync").await;
    s.write("a.txt", "hello");
    s.write("b.txt", "world");
    w.converge(&[&s]).await;
    let mut d = w.drive("drive").await;
    let (folder, backing) = (d.folder.clone(), d.backing());
    eventually("listed", || async { listed(&folder).await.len() == 2 }).await;
    let evicted = |name: &str| is_placeholder(&backing.join(name));
    for name in ["a.txt", "b.txt"] {
        let path = folder.join(name);
        in_drive("a file opened", move || {
            std::fs::read_to_string(path).unwrap()
        })
        .await;
        downloaded(&backing.join(name)).await;
    }
    let state = d.state();

    let freed = std::time::Instant::now();
    theca::ops::free(&state, &folder.join("a.txt")).unwrap();
    eventually("freed", || async { evicted("a.txt") }).await;
    // At once, not on some later round of the engine: a bound for a loaded
    // runner, not for this machine.
    assert!(
        freed.elapsed() < std::time::Duration::from_secs(15),
        "{:?}",
        freed.elapsed()
    );

    // Held open through the mount: it waits for the close.
    let path = folder.join("b.txt");
    let held = in_drive("b.txt opened", move || std::fs::File::open(path).unwrap()).await;
    theca::ops::free(&state, &folder.join("b.txt")).unwrap();
    tokio::time::sleep(std::time::Duration::from_secs(3)).await;
    assert!(!evicted("b.txt"), "never under an open file");
    in_drive("b.txt closed", move || drop(held)).await;
    eventually("freed once closed", || async { evicted("b.txt") }).await;

    // Stopped: nothing mounted, so it goes here; an edit waits for its upload.
    let a = folder.join("a.txt");
    in_drive("a.txt opened", move || std::fs::read_to_string(a).unwrap()).await;
    d.stop().await;
    theca::ops::free(&state, &folder.join("a.txt")).unwrap();
    assert!(evicted("a.txt"), "at once, with no engine");
    // Saved through the mount before Theca stopped (a placeholder's mark
    // goes with a truncating open): a plain file.
    std::fs::remove_file(backing.join("b.txt")).unwrap();
    std::fs::write(backing.join("b.txt"), "edited, not uploaded").unwrap();
    let refused = theca::ops::free(&state, &folder.join("b.txt")).unwrap_err();
    assert!(
        refused.to_string().contains("isn't uploaded yet"),
        "{refused}"
    );
    assert_eq!(read(&backing.join("b.txt")), "edited, not uploaded");
}

/// `theca free` tells a running engine by its lock on the state, not by the
/// mount it can see: one in another mount namespace (a service with
/// `PrivateMounts`) serves files this process sees none of, and evicting from
/// here would pull them from under it (theca/computer#53). The file is left
/// to it, marked freed; with no engine, it goes at once.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread")]
async fn free_leaves_the_eviction_to_an_engine_whose_mount_it_cant_see() {
    if !fuse() {
        return;
    }
    let w = world().await;
    let s = w.device("sync").await;
    s.write("a.txt", "hello");
    w.converge(&[&s]).await;
    let mut d = w.drive("drive").await;
    let (folder, backing) = (d.folder.clone(), d.backing());
    eventually("listed", || async {
        listed(&folder).await.contains("a.txt")
    })
    .await;
    let path = folder.join("a.txt");
    in_drive("a.txt opened", move || {
        std::fs::read_to_string(path).unwrap()
    })
    .await;
    downloaded(&backing.join("a.txt")).await;
    d.stop().await;
    let (state, pair) = (d.state(), d.pair());
    // An engine on this state, with no mount here to be seen: its lock.
    let engine = theca::lock(&d.state_path).unwrap();
    theca::ops::free(&state, &folder.join("a.txt")).unwrap();
    assert!(
        !is_placeholder(&backing.join("a.txt")),
        "evicted from under a running engine"
    );
    assert_eq!(state.freed(pair.id).unwrap().len(), 1, "left to the engine");
    drop(engine);
    // Nobody runs: here and now.
    theca::ops::free(&state, &folder.join("a.txt")).unwrap();
    assert!(is_placeholder(&backing.join("a.txt")));
    assert!(state.freed(pair.id).unwrap().is_empty());
}

/// A file made in the drive, uploaded, kept, then freed: it stays freed
/// (Windows' pin gone with it), and opens again with its content (a
/// placeholder knowing its node).
#[tokio::test(flavor = "multi_thread")]
async fn a_file_made_here_and_freed_opens_again() {
    if !fuse() {
        return;
    }
    let w = world().await;
    let s = w.device("sync").await;
    s.write("a.txt", "hello");
    w.converge(&[&s]).await;
    let d = w.drive("drive").await;
    let (folder, backing) = (d.folder.clone(), d.backing());
    eventually("listed", || async { listed(&folder).await.len() == 1 }).await;
    let made = folder.join("made.txt");
    let path = made.clone();
    in_drive("made.txt written", move || {
        std::fs::write(path, "made here").unwrap()
    })
    .await;
    let state = d.state();
    let pair = d.pair();
    eventually("uploaded and recorded", || async {
        read(&s.path("made.txt")) == "made here"
            && state
                .entry_at(pair.id, pair.root, &["made.txt".to_owned()])
                .unwrap()
                .is_some()
    })
    .await;
    eventually("up to date", || async { d.pair().activity == "up to date" }).await;
    theca::ops::keep(&state, &made, true).unwrap();
    theca::ops::free(&state, &made).unwrap();
    let evicted = || is_placeholder(&backing.join("made.txt"));
    eventually("freed", || async { evicted() }).await;
    #[cfg(windows)]
    assert!(!theca::drive::cloud::is_pinned(&made), "its pin gone");
    tokio::time::sleep(std::time::Duration::from_secs(3)).await;
    assert!(evicted(), "not downloaded again");
    let path = made.clone();
    let opened = in_drive("made.txt opened", move || {
        std::fs::read_to_string(path).unwrap()
    })
    .await;
    assert_eq!(opened, "made here");
    // A drive's folder can't be located elsewhere: it is the system's.
    let refused = theca::ops::locate(&state, &d.pair(), &folder, true).unwrap_err();
    assert!(refused.to_string().contains("is a drive"), "{refused}");
}

/// An open by another program is a use: its `used` moves (every open
/// through the mount on Linux; Windows' open notice, which ignores this
/// process's own).
#[tokio::test(flavor = "multi_thread")]
async fn an_open_is_a_use() {
    if !fuse() {
        return;
    }
    let w = world().await;
    let s = w.device("sync").await;
    s.write("a.txt", "hello");
    w.converge(&[&s]).await;
    let mut d = w.drive("drive").await;
    let folder = d.folder.clone();
    eventually("listed", || async {
        listed(&folder).await.contains("a.txt")
    })
    .await;
    let path = folder.join("a.txt");
    let fetched = path.clone();
    assert_eq!(
        in_drive("a.txt opened", move || read(&fetched)).await,
        "hello"
    );
    let (state, pair) = (d.state(), d.pair());
    let node = state
        .entry_at(pair.id, pair.root, &["a.txt".to_owned()])
        .unwrap()
        .unwrap()
        .node;
    state.set_used(pair.id, node, 100).unwrap();
    let out = in_drive("a.txt read by another program", move || {
        #[cfg(windows)]
        let mut program = {
            let mut c = std::process::Command::new("cmd");
            c.args(["/C", "type"]);
            c
        };
        #[cfg(not(windows))]
        let mut program = std::process::Command::new("cat");
        program.arg(&path).output().unwrap()
    })
    .await;
    assert_eq!(
        out.stdout,
        b"hello",
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    eventually("its use stamped", || async {
        state
            .used(pair.id)
            .unwrap()
            .get(&node)
            .is_some_and(|u| *u > 100)
    })
    .await;
    d.stop().await;
}

/// A Linux drive's backing folder holds its marker, like a sync pair's, and the
/// mount never shows it: not in a listing, not to a lookup.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread")]
async fn the_drive_doesnt_show_its_marker() {
    if !fuse() {
        return;
    }
    let w = world().await;
    let s = w.device("sync").await;
    s.write("a.txt", "hello");
    w.converge(&[&s]).await;
    let d = w.drive("drive").await;
    let (folder, backing) = (d.folder.clone(), d.backing());
    let uuid = d.state().pair_uuid(d.pair().id).unwrap().unwrap();
    eventually("its marker in the backing folder", || async {
        theca::local::marker(&backing, uuid) == theca::local::Marker::Matches
    })
    .await;
    eventually("listed", || async {
        listed(&folder).await.contains("a.txt")
    })
    .await;
    let through_the_mount = folder.clone();
    let (names, lookup) = in_drive("the mount's raw listing", move || {
        let names: Vec<String> = std::fs::read_dir(&through_the_mount)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        let lookup = std::fs::symlink_metadata(through_the_mount.join(".theca-pair"));
        (names, lookup.map_err(|e| e.kind()))
    })
    .await;
    assert!(names.contains(&"a.txt".to_owned()), "{names:?}");
    assert!(!names.contains(&".theca-pair".to_owned()), "{names:?}");
    assert_eq!(lookup.unwrap_err(), std::io::ErrorKind::NotFound);
}

/// A drive's file stored as zstd opens with its content (theca/core#84).
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread")]
async fn a_drive_opens_a_zstd_file() {
    if !fuse() {
        return;
    }
    let w = world().await;
    let s = w.device("sync").await;
    let text = "Theca stores files as chunks. ".repeat(1000);
    s.write("a.txt", &text);
    w.converge(&[&s]).await;
    w.assert_stored_as_zstd(&s, "a.txt").await;
    let mut d = w.drive("drive").await;
    let folder = d.folder.clone();
    eventually("listed", || async {
        listed(&folder).await.contains("a.txt")
    })
    .await;
    let a = folder.join("a.txt");
    let opened = in_drive("a.txt opened", move || std::fs::read_to_string(a))
        .await
        .unwrap();
    assert_eq!(opened, text);
    d.stop().await;
}

/// A drive removed doesn't hand its marker back as an edit not uploaded.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread")]
async fn removing_a_drive_leaves_no_marker_behind() {
    if !fuse() {
        return;
    }
    let w = world().await;
    let s = w.device("sync").await;
    s.write("a.txt", "hello");
    w.converge(&[&s]).await;
    let mut d = w.drive("drive").await;
    let (folder, backing) = (d.folder.clone(), d.backing());
    let uuid = d.state().pair_uuid(d.pair().id).unwrap().unwrap();
    eventually("listed, marked", || async {
        listed(&folder).await.contains("a.txt")
            && theca::local::marker(&backing, uuid) == theca::local::Marker::Matches
    })
    .await;
    d.stop().await;
    let kept = theca::ops::remove(&d.state(), &d.pair(), false).unwrap();
    assert_eq!(kept, theca::ops::Removed::Done(0));
    assert!(
        !d.account
            .default_folder
            .join("Docs (not uploaded)")
            .exists()
    );
    assert!(!backing.exists());
}

/// Waits until the drive is mounted: its folder exists in the drives folder
/// only then, and an engine stopped before it is mounted is killed, not ended.
#[cfg(target_os = "linux")]
async fn mounted(folder: &Path) {
    eventually("mounted", || async {
        let folder = folder.to_owned();
        in_drive("the drive's folder looked up", move || folder.exists()).await
    })
    .await;
}

/// A drive's backing folder recorded as it was on another disk: the same inode
/// under another device number (a reboot renumbers NVMe partitions), or
/// numbers that share nothing with the folder's (a copy, a restored backup).
#[cfg(target_os = "linux")]
fn on_another_disk(d: &Device, same_inode: bool) {
    let pair = d.pair();
    let known = pair.root_file_id.clone().unwrap();
    let (_, inode) = known.rsplit_once(':').unwrap();
    let id = if same_inode {
        format!("424242:{inode}")
    } else {
        "424242:999999999".to_owned()
    };
    d.state()
        .set_pair_path(pair.id, &pair.path, Some(&id))
        .unwrap();
}

/// A drive's backing folder under another device number (theca/computer#176):
/// its marker says it is the drive's, and it goes on with what it had
/// downloaded, nothing fetched again.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread")]
async fn a_remounted_drive_goes_on() {
    if !fuse() {
        return;
    }
    let w = world().await;
    let s = w.device("sync").await;
    s.write("a.txt", "hello");
    w.converge(&[&s]).await;
    let mut d = w.drive("drive").await;
    let (folder, backing) = (d.folder.clone(), d.backing());
    eventually("listed", || async {
        listed(&folder).await.contains("a.txt")
    })
    .await;
    let opened = folder.join("a.txt");
    assert_eq!(
        in_drive("a file opened", move || std::fs::read_to_string(opened))
            .await
            .unwrap(),
        "hello"
    );
    downloaded(&d.backing().join("a.txt")).await;
    d.stop().await;
    on_another_disk(&d, true);
    d.restart();
    // A file arriving shows a round ran on the folder, not only a start.
    s.write("b.txt", "world");
    eventually("b.txt listed", || async {
        listed(&folder).await.contains("b.txt")
    })
    .await;
    let pair = d.pair();
    assert!(pair.stop.is_none(), "{:?}", pair.stop);
    assert!(
        !pair.root_file_id.unwrap().starts_with("424242:"),
        "its numbers recorded again"
    );
    assert!(!is_placeholder(&backing.join("a.txt")), "still downloaded");
    assert_eq!(read(&backing.join("a.txt")), "hello");
    d.stop().await;
}

/// Its marker is enough where the folder's numbers share nothing with the
/// recorded (a data folder copied to a new disk, restored with the state).
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread")]
async fn a_drive_whose_inode_changed_goes_on_by_its_marker() {
    if !fuse() {
        return;
    }
    let w = world().await;
    let s = w.device("sync").await;
    s.write("a.txt", "hello");
    w.converge(&[&s]).await;
    let mut d = w.drive("drive").await;
    let (folder, backing) = (d.folder.clone(), d.backing());
    eventually("listed", || async {
        listed(&folder).await.contains("a.txt")
    })
    .await;
    d.stop().await;
    on_another_disk(&d, false);
    d.restart();
    s.write("b.txt", "world");
    eventually("b.txt listed", || async {
        listed(&folder).await.contains("b.txt")
    })
    .await;
    assert!(d.pair().stop.is_none(), "{:?}", d.pair().stop);
    assert_eq!(read(&backing.join(".theca-pair")).lines().count(), 1);
    d.stop().await;
}

/// A drive 1.6.2 or 1.7.0 stopped for its folder's device number (its stop
/// recorded, no marker in the folder) resumes by itself with this version,
/// and gets its marker.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread")]
async fn a_drive_stopped_by_1_7_resumes() {
    if !fuse() {
        return;
    }
    let w = world().await;
    let s = w.device("sync").await;
    s.write("a.txt", "hello");
    w.converge(&[&s]).await;
    let mut d = w.drive("drive").await;
    let (folder, backing) = (d.folder.clone(), d.backing());
    eventually("listed", || async {
        listed(&folder).await.contains("a.txt")
    })
    .await;
    d.stop().await;
    std::fs::remove_file(backing.join(".theca-pair")).unwrap();
    on_another_disk(&d, true);
    let stop = theca::state::Stop::Folder(format!(
        "its files kept by Theca ({}) are missing or replaced",
        backing.display()
    ));
    d.state().set_stopped(d.pair().id, Some(&stop)).unwrap();
    d.restart();
    let uuid = d.state().pair_uuid(d.pair().id).unwrap().unwrap();
    eventually("resumed, marked", || async {
        d.pair().stop.is_none()
            && theca::local::marker(&backing, uuid) == theca::local::Marker::Matches
    })
    .await;
    eventually("listed", || async {
        listed(&folder).await.contains("a.txt")
    })
    .await;
    d.stop().await;
}

/// A drive with nothing synced has no file to vouch for its folder: it goes on
/// all the same, its own folder under another device number.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread")]
async fn an_empty_remounted_drive_goes_on() {
    if !fuse() {
        return;
    }
    let w = world().await;
    let mut d = w.drive("drive").await;
    let backing = d.backing();
    let uuid = d.state().pair_uuid(d.pair().id).unwrap().unwrap();
    eventually("marked", || async {
        theca::local::marker(&backing, uuid) == theca::local::Marker::Matches
    })
    .await;
    mounted(&d.folder).await;
    d.stop().await;
    std::fs::remove_file(backing.join(".theca-pair")).unwrap();
    on_another_disk(&d, true);
    d.restart();
    eventually("marked again, running", || async {
        d.pair().stop.is_none()
            && theca::local::marker(&backing, uuid) == theca::local::Marker::Matches
    })
    .await;
    d.stop().await;
}

/// What isn't this drive's folder stops it, as before: a marker of another
/// drive, and a folder with no marker whose inode changed too.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread")]
async fn a_drive_with_another_marker_stops() {
    if !fuse() {
        return;
    }
    let w = world().await;
    let mut d = w.drive("drive").await;
    let backing = d.backing();
    let uuid = d.state().pair_uuid(d.pair().id).unwrap().unwrap();
    eventually("marked", || async {
        theca::local::marker(&backing, uuid) == theca::local::Marker::Matches
    })
    .await;
    mounted(&d.folder).await;
    d.stop().await;
    // Another drive's marker, though the inode is the one recorded.
    let other = format!("theca pair {}\n", uuid::Uuid::now_v7());
    std::fs::write(backing.join(".theca-pair"), &other).unwrap();
    on_another_disk(&d, true);
    d.restart();
    eventually("stopped", || async { d.pair().stopped_for_its_folder() }).await;
    assert_eq!(read(&backing.join(".theca-pair")), other, "not claimed");
    d.stop().await;
    // No marker, and nothing of the numbers is the folder's.
    std::fs::remove_file(backing.join(".theca-pair")).unwrap();
    on_another_disk(&d, false);
    d.state().set_stopped(d.pair().id, None).unwrap();
    d.restart();
    eventually("stopped again", || async {
        d.pair().stopped_for_its_folder()
    })
    .await;
    assert!(!backing.join(".theca-pair").exists());
    d.stop().await;
}

/// A drive's backing folder unreadable for a moment stops it, and it goes on by
/// itself once the engine looks again (theca/computer#177): the same stop as a
/// mount that failed at boot, which no test can make on demand.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread")]
async fn a_drive_unreadable_for_a_moment_resumes() {
    use std::os::unix::fs::PermissionsExt;
    if !fuse() {
        return;
    }
    let w = world().await;
    let s = w.device("sync").await;
    s.write("a.txt", "hello");
    w.converge(&[&s]).await;
    let mut d = w.drive("drive").await;
    d.recheck = Some(std::time::Duration::from_secs(1));
    let (folder, backing) = (d.folder.clone(), d.backing());
    eventually("listed", || async {
        listed(&folder).await.contains("a.txt")
    })
    .await;
    d.stop().await;
    let _unlock = Unlocked(backing.clone());
    std::fs::set_permissions(&backing, std::fs::Permissions::from_mode(0o000)).unwrap();
    // Root reads anywhere: the test means nothing there (Woodpecker's steps run
    // as root: it is run by a developer's machine and GitHub's runners).
    if std::fs::read_dir(&backing).is_ok() {
        eprintln!("skipped: this user reads a folder of mode 000 (root)");
        return;
    }
    d.restart();
    eventually("stopped, unreadable", || async {
        d.pair()
            .stop
            .is_some_and(|s| s.reason().contains("can't be read"))
    })
    .await;
    std::fs::set_permissions(&backing, std::fs::Permissions::from_mode(0o755)).unwrap();
    eventually("resumed by itself", || async { d.pair().stop.is_none() }).await;
    eventually("listed again", || async {
        listed(&folder).await.contains("a.txt")
    })
    .await;
    d.stop().await;
}

/// theca/computer#194: a message of the feed that predates a deletion made
/// here, read after it, never brings the file back.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread")]
async fn an_old_message_never_brings_a_deleted_file_back() {
    if !fuse() {
        return;
    }
    let (w, wire) = world_cut().await;
    let a = w.device_with_a_held_feed(&wire, true).await;
    a.write_to("x.txt", "one").await;
    wire.message_held().await;
    a.records("x.txt").await;
    let x = a.path("x.txt");
    in_drive("deleted", move || std::fs::remove_file(x).unwrap()).await;
    eventually("trashed on the server", || async {
        !w.remote(&w.library).await.contains_key("x.txt")
    })
    .await;
    w.let_one_through(&wire, &a).await;
    assert!(!a.has("x.txt").await, "the deleted file came back");
}

/// The requests for each chunk of `name`'s current content, in file order, as
/// `Wire::held` matches them.
async fn chunk_requests(w: &World, d: &Device, name: &str) -> Vec<String> {
    let entry = d
        .state()
        .entries(d.pair().id)
        .unwrap()
        .into_iter()
        .find(|e| e.name == name)
        .unwrap();
    let asked = theca_common::api::DownloadFile {
        file: entry.node,
        version: None,
    };
    let manifest = w
        .admin
        .manifests(&[asked])
        .await
        .unwrap()
        .remove(0)
        .unwrap();
    manifest
        .chunks
        .iter()
        .map(|c| {
            let path = c.url.split_once("//").unwrap().1;
            let path = path.split_once('/').unwrap().1;
            // Its signature is the manifest's own: left out.
            let (path, _) = path.split_once('?').expect("a signed URL");
            format!("GET /{path}?")
        })
        .collect()
}

/// A drive holding `files` as placeholders, behind the proxy.
async fn a_drive_of(files: &[(&str, &[u8])]) -> (World, std::sync::Arc<Wire>, Device, Device) {
    let (w, wire) = world_cut().await;
    let s = w.device("sync").await;
    for (name, content) in files {
        std::fs::write(s.path(name), content).unwrap();
        settle(&s.path(name));
    }
    w.converge(&[&s]).await;
    let d = w.drive("drive").await;
    let backing = d.backing();
    eventually("everything as placeholders", || async {
        files.iter().all(|(name, content)| {
            is_placeholder(&backing.join(name))
                && std::fs::metadata(backing.join(name))
                    .is_ok_and(|m| m.len() == content.len() as u64)
                && d.state()
                    .entries(d.pair().id)
                    .unwrap()
                    .iter()
                    .any(|e| e.name == *name)
        })
    })
    .await;
    (w, wire, s, d)
}

/// `len` bytes of `path` from `offset`, read through the mount.
fn part(path: std::path::PathBuf, offset: usize, len: usize) -> tokio::task::JoinHandle<Vec<u8>> {
    use std::io::{Read, Seek, SeekFrom};
    tokio::spawn(in_drive("a part read", move || {
        let mut buffer = vec![0; len];
        let mut file = std::fs::File::open(path).unwrap();
        file.seek(SeekFrom::Start(offset as u64)).unwrap();
        let n = file.read(&mut buffer).unwrap();
        buffer.truncate(n);
        buffer
    }))
}

const BIG: usize = 32 * 1024 * 1024;

/// A read answers as soon as its chunks land, wherever it is in the file,
/// the file still a placeholder; a read of a part not there waits for it.
#[tokio::test(flavor = "multi_thread")]
async fn a_read_answers_as_its_chunks_land() {
    if !fuse() {
        return;
    }
    let content = noise(BIG);
    let (w, wire, _s, d) = a_drive_of(&[("big.bin", &content)]).await;
    let chunks = chunk_requests(&w, &d, "big.bin").await;
    assert!(chunks.len() > 2, "{} chunks", chunks.len());
    *wire.held.lock().unwrap() = chunks[..chunks.len() - 1].to_vec();
    let (file, backing) = (d.folder.join("big.bin"), d.backing().join("big.bin"));
    let end = part(file.clone(), BIG - 4096, 4096).await.unwrap();
    assert_eq!(end, content[BIG - 4096..]);
    assert!(is_placeholder(&backing), "not all of it is there");
    let start = part(file.clone(), 0, 4096);
    eventually("the other chunks asked for", || async {
        wire.waiting.load(std::sync::atomic::Ordering::SeqCst) > 0
    })
    .await;
    assert!(!start.is_finished(), "answered before its chunk landed");
    wire.held.lock().unwrap().clear();
    assert_eq!(start.await.unwrap(), content[..4096]);
    downloaded(&backing).await;
    assert!(std::fs::read(&backing).unwrap() == content);
}

/// More chunks than the engine has in flight at once, with a few to spare.
#[cfg(target_os = "linux")]
const LONG: usize = 48 * 1024 * 1024;

/// A seek during a download: the part read next is the next chunk asked for.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread")]
async fn a_later_read_goes_before_the_rest() {
    if !fuse() {
        return;
    }
    let content = noise(LONG);
    let (w, wire, _s, d) = a_drive_of(&[("big.bin", &content)]).await;
    let chunks = chunk_requests(&w, &d, "big.bin").await;
    let last = chunks.len() - 1;
    assert!(last > 17, "{} chunks", chunks.len());
    *wire.held.lock().unwrap() = chunks[..last].to_vec();
    // One open, as a player seeking: a second one would wait for the pages
    // of the first read.
    let path = d.folder.join("big.bin");
    let file = in_drive("opened", move || std::fs::File::open(path).unwrap()).await;
    let file = std::sync::Arc::new(file);
    let read = |offset: usize| {
        let file = file.clone();
        tokio::spawn(in_drive("a part read", move || {
            let mut buffer = vec![0; 4096];
            std::os::unix::fs::FileExt::read_exact_at(&*file, &mut buffer, offset as u64).unwrap();
            buffer
        }))
    };
    let start = read(0);
    eventually("the engine at its bound", || async {
        wire.waiting.load(std::sync::atomic::Ordering::SeqCst) >= 16
    })
    .await;
    let end = read(LONG - 4096);
    eventually("the end wanted", || async {
        d.said().contains(&format!("..{LONG}"))
    })
    .await;
    // One place freed: it goes to the end, not to the next in file order.
    wire.held.lock().unwrap().retain(|c| *c != chunks[1]);
    assert_eq!(end.await.unwrap(), content[LONG - 4096..]);
    assert!(!start.is_finished());
    wire.held.lock().unwrap().clear();
    assert_eq!(start.await.unwrap(), content[..4096]);
}

/// A file deleted, or renamed over, while it downloads: nothing more of it is
/// asked for.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread")]
async fn a_deleted_or_replaced_file_asks_for_no_more() {
    use std::sync::atomic::Ordering::SeqCst;
    if !fuse() {
        return;
    }
    let content = noise(LONG);
    let other = noise(LONG + 1024);
    let (w, wire, _s, d) = a_drive_of(&[
        ("deleted.bin", &content),
        ("replaced.bin", &other),
        ("new.txt", b"new"),
        ("next.txt", b"next"),
        ("last.txt", b"last"),
    ])
    .await;
    for (name, after) in [("deleted.bin", "next.txt"), ("replaced.bin", "last.txt")] {
        let chunks = chunk_requests(&w, &d, name).await;
        assert!(chunks.len() > 18, "{} chunks", chunks.len());
        *wire.held.lock().unwrap() = chunks[1..].to_vec();
        let file = d.folder.join(name);
        part(file.clone(), 0, 4096).await.unwrap();
        eventually("the engine at its bound", || async {
            wire.waiting.load(SeqCst) >= 16
        })
        .await;
        let new = d.folder.join("new.txt");
        in_drive("gone", move || {
            if name == "deleted.bin" {
                std::fs::remove_file(file).unwrap();
            } else {
                std::fs::rename(new, file).unwrap();
            }
        })
        .await;
        // Those in flight go on; the rest stay held, were they asked for.
        wire.held
            .lock()
            .unwrap()
            .retain(|c| chunks[17..].contains(c));
        // Another file's chunks are queued behind them.
        let after = d.folder.join(after);
        in_drive("the next read", move || std::fs::read(after).unwrap()).await;
        eventually("none of them waits", || async {
            wire.waiting.load(SeqCst) == 0
        })
        .await;
    }
}

/// A download that stalls after part of it landed drops that part: still a
/// placeholder, with no data and the times it had.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread")]
async fn a_failed_download_drops_what_landed() {
    use std::os::unix::fs::MetadataExt;
    if !fuse() {
        return;
    }
    let content = noise(6 * 1024 * 1024);
    let (w, wire, _s, mut d) = a_drive_of(&[("a.bin", &content)]).await;
    let chunks = chunk_requests(&w, &d, "a.bin").await;
    d.stop().await;
    d.stall = Some(std::time::Duration::from_secs(5));
    d.restart();
    d.arrives("a.bin").await;
    *wire.held.lock().unwrap() = chunks[1..].to_vec();
    let (file, backing) = (d.folder.join("a.bin"), d.backing().join("a.bin"));
    let modified = std::fs::metadata(&backing).unwrap().mtime();
    assert_eq!(part(file.clone(), 0, 4096).await.unwrap(), content[..4096]);
    let end = file.clone();
    let failed = in_drive("the end read", move || {
        let file = std::fs::File::open(end).unwrap();
        std::os::unix::fs::FileExt::read_at(&file, &mut [0; 4096], 6 * 1024 * 1024 - 4096).is_err()
    })
    .await;
    assert!(failed);
    let m = std::fs::metadata(&backing).unwrap();
    assert!(is_placeholder(&backing));
    assert!(m.blocks() * 512 < 64 * 1024, "{} blocks", m.blocks());
    assert_eq!(m.mtime(), modified);
    wire.held.lock().unwrap().clear();
    assert_eq!(part(file, 0, 4096).await.unwrap(), content[..4096]);
    downloaded(&backing).await;
}

/// A placeholder resized is downloaded first: what is kept is its content, not
/// zeros.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread")]
async fn a_resized_placeholder_keeps_its_content() {
    if !fuse() {
        return;
    }
    let content = noise(6 * 1024 * 1024);
    let (_w, _wire, s, d) = a_drive_of(&[("a.bin", &content)]).await;
    let file = d.folder.join("a.bin");
    let kept = content.len() - 10;
    // By its path: an open to write would wait for the download by itself.
    let resized = in_drive("resized", move || {
        std::process::Command::new("perl")
            .args(["-e", "truncate($ARGV[0], $ARGV[1]) or die $!"])
            .arg(file)
            .arg(kept.to_string())
            .status()
            .unwrap()
    })
    .await;
    assert!(resized.success());
    eventually("the shorter file synced", || async {
        std::fs::metadata(s.path("a.bin")).is_ok_and(|m| m.len() == kept as u64)
    })
    .await;
    assert!(std::fs::read(s.path("a.bin")).unwrap() == content[..kept]);
}

/// A file whose program read a part and closed it is downloaded whole all
/// the same.
#[tokio::test(flavor = "multi_thread")]
async fn a_file_read_in_part_is_downloaded_whole() {
    if !fuse() {
        return;
    }
    let content = noise(BIG);
    let (w, wire, _s, d) = a_drive_of(&[("big.bin", &content)]).await;
    let chunks = chunk_requests(&w, &d, "big.bin").await;
    *wire.held.lock().unwrap() = chunks[1..].to_vec();
    let backing = d.backing().join("big.bin");
    let start = part(d.folder.join("big.bin"), 0, 4096).await.unwrap();
    assert_eq!(start, content[..4096]);
    assert!(is_placeholder(&backing), "closed with most of it to come");
    wire.held.lock().unwrap().clear();
    downloaded(&backing).await;
    assert!(std::fs::read(&backing).unwrap() == content);
}

/// A sync root an older version registered, for whole files, takes this
/// one's parts at the next start, its placeholders kept.
#[cfg(windows)]
#[tokio::test(flavor = "multi_thread")]
async fn a_sync_root_registered_for_whole_files_is_switched() {
    use theca::drive::cloud;
    if !fuse() {
        return;
    }
    let content = noise(BIG);
    let (w, wire, s, mut d) = a_drive_of(&[("big.bin", &content)]).await;
    d.stop().await;
    let drives = d.folder.parent().unwrap();
    cloud::register_with(&d.state(), drives, cloud_filter::root::HydrationType::Full).unwrap();
    d.restart();
    s.write("later.txt", "arrived");
    w.converge(&[&s]).await;
    let later = d.backing().join("later.txt");
    eventually("served again", || async { is_placeholder(&later) }).await;
    let chunks = chunk_requests(&w, &d, "big.bin").await;
    *wire.held.lock().unwrap() = chunks[..chunks.len() - 1].to_vec();
    let end = part(d.folder.join("big.bin"), BIG - 4096, 4096)
        .await
        .unwrap();
    assert_eq!(end, content[BIG - 4096..]);
    wire.held.lock().unwrap().clear();
    downloaded(&d.backing().join("big.bin")).await;
}

/// A placeholder opened to be written waits for the whole file, then takes
/// the write, which syncs.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread")]
async fn a_write_waits_for_the_whole_file() {
    if !fuse() {
        return;
    }
    let content = noise(BIG);
    let (w, wire, s, d) = a_drive_of(&[("big.bin", &content)]).await;
    let chunks = chunk_requests(&w, &d, "big.bin").await;
    *wire.held.lock().unwrap() = chunks[1..].to_vec();
    let file = d.folder.join("big.bin");
    let write = {
        let file = file.clone();
        tokio::spawn(in_drive("opened to be written", move || {
            use std::os::unix::fs::FileExt;
            let file = std::fs::File::options().write(true).open(file).unwrap();
            file.write_all_at(b"edited", 0).unwrap();
        }))
    };
    eventually("its download under way", || async {
        wire.waiting.load(std::sync::atomic::Ordering::SeqCst) > 0
    })
    .await;
    assert_eq!(part(file, 0, 6).await.unwrap(), content[..6]);
    assert!(!write.is_finished(), "opened before the file was whole");
    wire.held.lock().unwrap().clear();
    write.await.unwrap();
    let mut edited = content.clone();
    edited[..6].copy_from_slice(b"edited");
    eventually("the edit synced", || async {
        std::fs::read(s.path("big.bin")).is_ok_and(|c| c == edited)
    })
    .await;
}

/// A file emptied while it downloads: the download goes, nothing more of it
/// is written, and the read that waited finds the end of the file.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread")]
async fn emptying_a_downloading_file_cancels_its_download() {
    if !fuse() {
        return;
    }
    let content = noise(BIG);
    let (w, wire, s, d) = a_drive_of(&[("big.bin", &content)]).await;
    let chunks = chunk_requests(&w, &d, "big.bin").await;
    *wire.held.lock().unwrap() = chunks[1..].to_vec();
    let (file, backing) = (d.folder.join("big.bin"), d.backing().join("big.bin"));
    assert_eq!(part(file.clone(), 0, 4096).await.unwrap(), content[..4096]);
    let parked = part(file.clone(), BIG - 4096, 4096);
    eventually("its download under way", || async {
        wire.waiting.load(std::sync::atomic::Ordering::SeqCst) > 0
    })
    .await;
    let emptied = file.clone();
    in_drive("emptied", move || std::fs::File::create(emptied).map(drop))
        .await
        .unwrap();
    assert_eq!(parked.await.unwrap(), b"");
    wire.held.lock().unwrap().clear();
    eventually("the empty file synced", || async {
        std::fs::metadata(s.path("big.bin")).is_ok_and(|m| m.len() == 0)
    })
    .await;
    assert!(!is_placeholder(&backing));
    assert_eq!(std::fs::metadata(&backing).unwrap().len(), 0);
}

/// Renamed or deleted while they download: the one lands whole under its new
/// name, the other's download goes, and both changes sync.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread")]
async fn a_rename_and_a_delete_go_through_a_download() {
    if !fuse() {
        return;
    }
    // Few chunks: what is held of both together stays under the engine's 16
    // in flight, or the second file's first chunk would wait for them.
    let a = noise(6 * 1024 * 1024);
    let b: Vec<u8> = a.iter().rev().copied().collect();
    let (w, wire, s, d) = a_drive_of(&[("a.bin", &a), ("b.bin", &b)]).await;
    let mut held = chunk_requests(&w, &d, "a.bin").await.split_off(1);
    held.extend(chunk_requests(&w, &d, "b.bin").await.split_off(1));
    *wire.held.lock().unwrap() = held;
    let (folder, backing) = (d.folder.clone(), d.backing());
    assert_eq!(
        part(folder.join("a.bin"), 0, 4096).await.unwrap(),
        a[..4096]
    );
    assert_eq!(
        part(folder.join("b.bin"), 0, 4096).await.unwrap(),
        b[..4096]
    );
    // Held open, a read of what isn't there waiting.
    let parked = {
        use std::os::unix::fs::FileExt;
        let path = folder.join("b.bin");
        let file = in_drive("b.bin opened", move || std::fs::File::open(path).unwrap()).await;
        tokio::spawn(in_drive("b.bin's end read", move || {
            file.read_at(&mut [0; 4096], (BIG / 8) as u64).is_err()
        }))
    };
    let (from, to, gone) = (
        folder.join("a.bin"),
        folder.join("c.bin"),
        folder.join("b.bin"),
    );
    in_drive("renamed and deleted", move || {
        std::fs::rename(from, to).unwrap();
        std::fs::remove_file(gone).unwrap();
    })
    .await;
    assert!(parked.await.unwrap(), "its download went with it");
    wire.held.lock().unwrap().clear();
    downloaded(&backing.join("c.bin")).await;
    assert!(std::fs::read(backing.join("c.bin")).unwrap() == a);
    eventually("the rename and the delete synced", || async {
        std::fs::read(s.path("c.bin")).is_ok_and(|c| c == a)
            && !s.path("a.bin").exists()
            && !s.path("b.bin").exists()
    })
    .await;
    assert!(!backing.join("b.bin").exists());
    // Its download gave it back under its new name: a change evicts it.
    s.write("c.bin", "changed on the server");
    eventually("evicted for the server's change", || async {
        is_placeholder(&backing.join("c.bin"))
    })
    .await;
}

/// A round leaves a file that downloads; its turn comes once it has landed.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread")]
async fn a_round_leaves_a_downloading_file() {
    if !fuse() {
        return;
    }
    let content = noise(BIG);
    let (w, wire, s, d) = a_drive_of(&[("big.bin", &content)]).await;
    let chunks = chunk_requests(&w, &d, "big.bin").await;
    *wire.held.lock().unwrap() = chunks[1..].to_vec();
    let (file, backing) = (d.folder.join("big.bin"), d.backing().join("big.bin"));
    assert_eq!(part(file.clone(), 0, 4096).await.unwrap(), content[..4096]);
    // Not `converge`: it downloads the library, the held chunks with it.
    let version = || {
        let entries = s.state().entries(s.pair().id).unwrap();
        entries
            .into_iter()
            .find(|e| e.name == "big.bin")
            .unwrap()
            .version
    };
    let before = version();
    s.write("big.bin", "changed on the server");
    eventually("the change uploaded", || async { version() != before }).await;
    s.write("after.txt", "a later round");
    eventually("a round past the change", || async {
        d.backing().join("after.txt").exists()
    })
    .await;
    assert_eq!(
        std::fs::metadata(&backing).unwrap().len(),
        BIG as u64,
        "replaced under its download"
    );
    wire.held.lock().unwrap().clear();
    eventually("evicted for the change once landed", || async {
        is_placeholder(&backing) && std::fs::metadata(&backing).is_ok_and(|m| m.len() == 21)
    })
    .await;
}

/// A hundred placeholders opened and read at once: no thread for each, and
/// every read answers (theca/computer#51).
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread")]
async fn a_hundred_files_at_once_take_no_thread_each() {
    use std::io::Read;
    use std::sync::atomic::Ordering;
    if !fuse() {
        return;
    }
    let names: Vec<String> = (0..100).map(|i| format!("{i:03}.txt")).collect();
    let files: Vec<(&str, &[u8])> = names.iter().map(|n| (n.as_str(), n.as_bytes())).collect();
    let (w, wire, _s, d) = a_drive_of(&files).await;
    let mut held = Vec::new();
    for name in &names {
        held.extend(chunk_requests(&w, &d, name).await);
    }
    *wire.held.lock().unwrap() = held;
    let (opened, mut opens) = tokio::sync::mpsc::unbounded_channel();
    let reads: Vec<_> = names
        .iter()
        .map(|name| {
            let (path, opened) = (d.folder.join(name), opened.clone());
            tokio::spawn(in_drive("a file opened and read", move || {
                let mut file = std::fs::File::open(path).unwrap();
                opened.send(()).unwrap();
                let mut content = String::new();
                file.read_to_string(&mut content).unwrap();
                content
            }))
        })
        .collect();
    // Every open answers while nothing has landed.
    for _ in &names {
        opens.recv().await.unwrap();
    }
    eventually("the engine at its bound", || async {
        wire.waiting.load(Ordering::SeqCst) >= 16
    })
    .await;
    let daemon = command_of(d.script_pid().unwrap(), "theca");
    let threads = std::fs::read_dir(format!("/proc/{daemon}/task"))
        .unwrap()
        .count();
    assert!(threads < 60, "{threads} threads");
    assert!(wire.waiting.load(Ordering::SeqCst) <= 16);
    wire.held.lock().unwrap().clear();
    for (name, read) in names.iter().zip(reads) {
        assert_eq!(read.await.unwrap(), *name);
    }
}

/// The times the mount shows for a file: its mtime and ctime.
#[cfg(target_os = "linux")]
async fn times(path: std::path::PathBuf) -> ((i64, i64), (i64, i64)) {
    use std::os::unix::fs::MetadataExt;
    in_drive("its times read", move || {
        // Past what the kernel holds them for (`TTL`, a second).
        std::thread::sleep(std::time::Duration::from_millis(1100));
        let m = std::fs::metadata(path).unwrap();
        ((m.mtime(), m.mtime_nsec()), (m.ctime(), m.ctime_nsec()))
    })
    .await
}

/// `tar` of a folder of placeholders says nothing: downloading a file, and
/// freeing it, don't make it look changed (theca/computer#193).
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread")]
async fn downloading_a_file_doesnt_make_it_look_changed() {
    if !fuse() {
        return;
    }
    let w = world().await;
    let s = w.device("sync").await;
    for i in 0..5 {
        s.write(&format!("d/{i}.txt"), "content");
    }
    w.converge(&[&s]).await;
    let d = w.drive("drive").await;
    let (folder, backing) = (d.folder.clone(), d.backing());
    eventually("listed", || async { listed(&folder).await.len() == 6 }).await;
    let file = folder.join("d/0.txt");
    let before = times(file.clone()).await;
    let out = tempfile::tempdir().unwrap();
    let (from, to) = (folder.join("d"), out.path().join("d.tar"));
    let tar = in_drive("tar", move || {
        std::process::Command::new("tar")
            .arg("-cf")
            .arg(to)
            .arg("-C")
            .arg(from)
            .arg(".")
            .output()
            .unwrap()
    })
    .await;
    assert_eq!(String::from_utf8_lossy(&tar.stderr), "");
    assert!(tar.status.success());
    downloaded(&backing.join("d/0.txt")).await;
    assert_eq!(times(file.clone()).await, before, "downloaded");

    theca::ops::free(&d.state(), &file).unwrap();
    eventually("freed", || async {
        is_placeholder(&backing.join("d/0.txt"))
    })
    .await;
    assert_eq!(times(file).await, before, "freed");
}

/// While a file downloads, the mount shows the times it had.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread")]
async fn a_downloading_file_shows_its_times() {
    if !fuse() {
        return;
    }
    let content = noise(BIG);
    let (w, wire, _s, d) = a_drive_of(&[("big.bin", &content)]).await;
    let chunks = chunk_requests(&w, &d, "big.bin").await;
    *wire.held.lock().unwrap() = chunks[1..].to_vec();
    let file = d.folder.join("big.bin");
    let before = times(file.clone()).await;
    assert_eq!(part(file.clone(), 0, 4096).await.unwrap(), content[..4096]);
    assert_eq!(times(file).await, before);
    wire.held.lock().unwrap().clear();
}

/// A real change still moves the ctime: a write, attributes set, a rename, and
/// one made to the backing file, as by a Theca that knows nothing of the kept
/// times.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread")]
async fn a_real_change_moves_the_ctime() {
    use std::os::unix::fs::PermissionsExt;
    if !fuse() {
        return;
    }
    let w = world().await;
    let s = w.device("sync").await;
    for name in ["write", "chmod", "rename", "behind"] {
        s.write(name, "content");
    }
    w.converge(&[&s]).await;
    let d = w.drive("drive").await;
    let (folder, backing) = (d.folder.clone(), d.backing());
    eventually("listed", || async { listed(&folder).await.len() == 4 }).await;
    let mut before = std::collections::HashMap::new();
    for name in ["write", "chmod", "rename", "behind"] {
        let path = folder.join(name);
        before.insert(name, times(path.clone()).await.1);
        in_drive("a file opened", move || std::fs::read(path).unwrap()).await;
        downloaded(&backing.join(name)).await;
        assert_eq!(times(folder.join(name)).await.1, before[name], "{name}");
    }
    let at = folder.clone();
    in_drive("changed through the mount", move || {
        std::fs::write(at.join("write"), "CONTENT").unwrap();
        let mode = std::fs::Permissions::from_mode(0o600);
        std::fs::set_permissions(at.join("chmod"), mode).unwrap();
        std::fs::rename(at.join("rename"), at.join("renamed")).unwrap();
    })
    .await;
    std::fs::write(backing.join("behind"), "another").unwrap();
    for (was, is) in [
        ("write", "write"),
        ("chmod", "chmod"),
        ("rename", "renamed"),
        ("behind", "behind"),
    ] {
        assert!(times(folder.join(is)).await.1 > before[was], "{was}");
    }
}

/// A server that sends nothing: a read and a write-open waiting on it fail,
/// the file stays a placeholder, and the next read starts again
/// (theca/computer#50).
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread")]
async fn a_download_that_lands_nothing_fails() {
    use std::os::unix::fs::FileExt;
    if !fuse() {
        return;
    }
    let content = noise(6 * 1024 * 1024);
    let (w, wire, _s, mut d) = a_drive_of(&[("a.bin", &content)]).await;
    let chunks = chunk_requests(&w, &d, "a.bin").await;
    d.stop().await;
    d.stall = Some(std::time::Duration::from_secs(5));
    d.restart();
    d.arrives("a.bin").await;
    *wire.held.lock().unwrap() = chunks;
    let (file, backing) = (d.folder.join("a.bin"), d.backing().join("a.bin"));
    let (read, written) = (file.clone(), file.clone());
    let read = tokio::spawn(in_drive("read", move || {
        let file = std::fs::File::open(read).unwrap();
        file.read_at(&mut [0; 4096], 0)
            .map_err(|e| e.raw_os_error())
    }));
    let write = tokio::spawn(in_drive("opened to be written", move || {
        let opened = std::fs::File::options().write(true).open(written);
        opened.map(drop).map_err(|e| e.raw_os_error())
    }));
    let eio = Err(Some(rustix::io::Errno::IO.raw_os_error()));
    assert_eq!(read.await.unwrap().map(drop), eio);
    assert_eq!(write.await.unwrap(), eio);
    assert!(is_placeholder(&backing));
    assert!(
        d.said().contains("the server sends nothing"),
        "{}",
        d.said()
    );
    wire.held.lock().unwrap().clear();
    assert_eq!(part(file, 0, 4096).await.unwrap(), content[..4096]);
    downloaded(&backing).await;
}
