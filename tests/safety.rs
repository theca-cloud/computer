//! What could lose a user's files (sprint 11): each test failed before its
//! fix (the real server, the real engines).

mod common;

use common::*;
use theca::local;
use theca::state::{Entry, Stop};
use uuid::Uuid;

/// A1: the server's database restored from a backup (the feed's `reset`) is a
/// resync with no base: a file created since the backup was never on the
/// restored server, so it goes up again instead of being deleted.
#[tokio::test(flavor = "multi_thread")]
async fn a_reset_forgets_the_base() {
    let w = world().await;
    let mut a = w.device("a").await;
    a.write("x.txt", "one");
    w.converge(&[&a]).await;
    a.stop().await;

    // What the base holds for a file the restored server never had, and a
    // position above the library's counter.
    a.write("ghost.txt", "created after the backup");
    let meta = std::fs::metadata(a.path("ghost.txt")).unwrap();
    let pair = a.pair();
    let ghost = Entry {
        node: Uuid::now_v7(),
        parent: pair.root,
        name: "ghost.txt".into(),
        is_file: true,
        version: Some(Uuid::now_v7()),
        size: meta.len() as i64,
        mtime: local::mtime(&meta),
        file_id: local::file_id(&a.path("ghost.txt")),
    };
    a.state()
        .synced(pair.id, &ghost, Some("ghost.txt"), &[])
        .unwrap();
    a.state()
        .record_remote(
            pair.id,
            &[],
            Some(theca_common::api::Position::Seq(1_000_000)),
        )
        .unwrap();

    a.restart();
    w.converge(&[&a]).await;
    assert_eq!(
        std::fs::read_to_string(a.path("ghost.txt")).unwrap(),
        "created after the backup"
    );
}

/// Whether a folder's disk tells `A` from `a` (ext4; not macOS's or Windows'
/// default): on the others, the tests needing it pass without running.
fn case_sensitive(dir: &std::path::Path) -> bool {
    let probe = dir.join("case-probe");
    std::fs::write(&probe, "").unwrap();
    let sensitive = !dir.join("CASE-PROBE").exists();
    std::fs::remove_file(probe).unwrap();
    if !sensitive {
        eprintln!("skipped: {} ignores case", dir.display());
    }
    sensitive
}

/// A3: a case-only rename on the server never replaces a local file that
/// differs from the synced one only by case (two files on ext4).
#[tokio::test(flavor = "multi_thread")]
async fn a_case_only_rename_never_replaces_a_case_variant() {
    let w = world().await;
    let a = w.device("a").await;
    if !case_sensitive(a.folder.parent().unwrap()) {
        return;
    }
    a.write("Report.txt", "synced");
    w.converge(&[&a]).await;
    a.write("report.txt", "mine");
    eventually("the variant reported", || async {
        a.notices().iter().any(|n| n.starts_with("report.txt"))
    })
    .await;

    let e = a
        .state()
        .entries(a.pair().id)
        .unwrap()
        .into_iter()
        .find(|e| e.name == "Report.txt")
        .unwrap();
    let rename = theca_common::api::UpdateNode {
        id: e.node,
        name: Some(theca_common::name::Name::new("report.txt").unwrap()),
        parent: Some(e.parent),
        replace: false,
    };
    w.admin
        .update_nodes(&[rename])
        .await
        .unwrap()
        .pop()
        .unwrap()
        .unwrap();
    eventually("the rename seen", || async {
        a.notices().iter().any(|n| n.contains("not moved here"))
            || a.state()
                .entries(a.pair().id)
                .unwrap()
                .iter()
                .any(|e| e.name == "report.txt")
    })
    .await;
    let contents: Vec<String> = ["Report.txt", "report.txt"]
        .iter()
        .filter_map(|n| std::fs::read_to_string(a.path(n)).ok())
        .collect();
    assert!(
        contents.iter().any(|c| c == "mine"),
        "the local variant is gone: {contents:?}"
    );
}

/// B1: a folder the scan can't read (permissions, a disk error) is not a
/// deletion: its files stay on the server.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn an_unreadable_folder_is_not_deleted() {
    use std::os::unix::fs::PermissionsExt;
    let w = world().await;
    let a = w.device("a").await;
    a.write("d/x.txt", "kept");
    w.converge(&[&a]).await;
    std::fs::set_permissions(a.path("d"), std::fs::Permissions::from_mode(0o000)).unwrap();
    // Root reads it anyway (CI's containers): nothing to test there.
    if std::fs::read_dir(a.path("d")).is_ok() {
        std::fs::set_permissions(a.path("d"), std::fs::Permissions::from_mode(0o755)).unwrap();
        eprintln!("skipped: an unreadable folder is readable to this user (root)");
        return;
    }
    // A round after it: another change, uploaded.
    a.write("y.txt", "a round");
    eventually("y.txt uploaded", || async {
        w.remote(&w.library).await.contains_key("y.txt")
    })
    .await;
    eventually("the folder reported", || async {
        a.notices().iter().any(|n| n.starts_with("d: not synced"))
    })
    .await;
    // Deletions wait for the folder to be quiet for 2 s (the chmod was an
    // event): past it, with a round to act.
    tokio::time::sleep(std::time::Duration::from_secs(3)).await;
    a.write("z.txt", "another round");
    eventually("z.txt uploaded", || async {
        w.remote(&w.library).await.contains_key("z.txt")
    })
    .await;
    tokio::time::sleep(std::time::Duration::from_secs(3)).await;
    let remote = w.remote(&w.library).await;
    std::fs::set_permissions(a.path("d"), std::fs::Permissions::from_mode(0o755)).unwrap();
    assert!(
        remote.contains_key("d/x.txt"),
        "trashed: {:?}",
        remote.keys()
    );
}

/// B6: a pair's folder is never inside another pair's, nor around one.
#[tokio::test(flavor = "multi_thread")]
async fn a_pair_is_never_inside_or_around_another() {
    let w = world().await;
    let a = w.device("a").await;
    let notes = w
        .admin
        .create_library(w.organization, "Notes")
        .await
        .unwrap();
    for path in [
        a.folder.join("inner"),
        a.folder.parent().unwrap().to_owned(),
    ] {
        let added = theca::ops::add(
            &a.state(),
            &a.account,
            &notes.id.to_string(),
            Some(path.clone()),
            true,
            theca::state::Mode::Sync,
        )
        .await;
        assert!(
            matches!(added, Err(theca::ops::OpError::Refused(_))),
            "{}: {added:?}",
            path.display()
        );
    }
}

/// B7: two accounts of one device, one library shared with both: auto-sync
/// never puts the second pair in the first one's folder.
#[tokio::test(flavor = "multi_thread")]
async fn two_accounts_never_share_a_folder() {
    let w = world().await;
    let a = w.device("a").await;
    w.converge(&[&a]).await;
    let (member, user) = w.member("m@test.theca").await;
    let created = member
        .create_app_password(&theca_common::api::CreateAppPassword {
            name: "a".into(),
            organization: None,
            library: None,
            read_only: false,
        })
        .await
        .unwrap();
    let state = a.state();
    let b = theca::ops::login(
        &state,
        &w.server.url,
        "a",
        Some(a.folder.parent().unwrap().to_owned()),
        Some(created.password),
        true,
        Some(theca::state::NewLibraries::Sync),
        theca::state::NewLibraries::Sync,
        |_| panic!("a token needs no browser"),
    )
    .await
    .unwrap();
    // Shared once it is logged in: new to it, synced by itself.
    w.set_member(&w.library, user, true).await;
    a.handle.wake();
    eventually("the second account's pair", || async {
        state.pairs().unwrap().iter().any(|p| p.account == b.id)
    })
    .await;
    let pairs = state.pairs().unwrap();
    assert_ne!(pairs[0].path, pairs[1].path, "one folder for two pairs");
}

/// B10: a local rename the server refuses (the name is taken there) doesn't
/// bring the old name back, nor merge the renamed file over the other one.
#[tokio::test(flavor = "multi_thread")]
async fn a_refused_rename_brings_nothing_back() {
    let w = world().await;
    let mut a = w.device("a").await;
    let b = w.device("b").await;
    a.write("a.txt", "one");
    w.converge(&[&a, &b]).await;
    a.stop().await;
    b.write("a.txt", "edited on b");
    b.write("b.txt", "b's own");
    w.converge(&[&b]).await;
    std::fs::rename(a.path("a.txt"), a.path("b.txt")).unwrap();
    a.restart();
    eventually("the rename refused", || async {
        a.notices()
            .iter()
            .any(|n| n.starts_with("b.txt: a file or folder with this name"))
    })
    .await;
    // A few rounds more: still nothing brought back.
    tokio::time::sleep(std::time::Duration::from_secs(3)).await;
    assert!(!a.path("a.txt").exists(), "the old name came back");
    let remote = w.remote(&w.library).await;
    assert_eq!(remote["b.txt"].as_deref(), Some(&b"b's own"[..]));
}

/// B8: a file only touched (same bytes, a new time) while it changed on the
/// server stays the server's: the touch doesn't put the stale copy back.
#[tokio::test(flavor = "multi_thread")]
async fn a_touch_never_beats_a_remote_edit() {
    let w = world().await;
    let mut a = w.device("a").await;
    let b = w.device("b").await;
    a.write("x.txt", "one");
    w.converge(&[&a, &b]).await;
    a.stop().await;
    b.write("x.txt", "two, from b");
    w.converge(&[&b]).await;
    let touched = std::fs::File::options()
        .write(true)
        .open(a.path("x.txt"))
        .unwrap();
    touched
        .set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(60))
        .unwrap();
    drop(touched);
    a.restart();
    w.converge(&[&a, &b]).await;
    assert_eq!(
        std::fs::read_to_string(a.path("x.txt")).unwrap(),
        "two, from b"
    );
}

/// C9: a folder deleted on the server goes locally even when the OS left a
/// file in it (`.DS_Store`): nothing anybody synced.
#[tokio::test(flavor = "multi_thread")]
async fn a_folder_holding_what_the_os_leaves_is_deleted() {
    let w = world().await;
    let a = w.device("a").await;
    a.write("d/y.txt", "y");
    w.converge(&[&a]).await;
    a.write("d/.DS_Store", "finder");
    let d = a
        .state()
        .entries(a.pair().id)
        .unwrap()
        .into_iter()
        .find(|e| e.name == "d")
        .unwrap()
        .node;
    w.admin.trash_nodes(&[d], false).await.unwrap();
    eventually("d gone locally", || async { !a.path("d").exists() }).await;
}

/// C10: a file from the server where something local already has its name
/// (a synced file renamed onto it meanwhile) is listed, not fetched again
/// every few seconds.
#[tokio::test(flavor = "multi_thread")]
async fn a_download_onto_a_local_file_is_listed() {
    let w = world().await;
    let mut a = w.device("a").await;
    a.write("a.txt", "synced");
    w.converge(&[&a]).await;
    a.stop().await;
    w.upload(&w.library, "b.txt", b"the server's").await;
    std::fs::rename(a.path("a.txt"), a.path("b.txt")).unwrap();
    a.restart();
    eventually("listed", || async {
        a.notices()
            .iter()
            .any(|n| n.starts_with("b.txt: not downloaded"))
    })
    .await;
    assert_eq!(std::fs::read_to_string(a.path("b.txt")).unwrap(), "synced");
}

/// C7: moved into a new folder and edited on the server between two rounds:
/// the file comes down in its new place with its new content.
#[tokio::test(flavor = "multi_thread")]
async fn a_remote_move_and_edit_both_come_down() {
    let w = world().await;
    let mut a = w.device("a").await;
    a.write("d/x.txt", "one");
    w.converge(&[&a]).await;
    a.stop().await;
    let x = a
        .state()
        .entries(a.pair().id)
        .unwrap()
        .into_iter()
        .find(|e| e.name == "x.txt")
        .unwrap();
    let n = w
        .admin
        .create_folders(w.library.root, &["n".into()])
        .await
        .unwrap()
        .remove(0);
    let to_n = theca_common::api::UpdateNode {
        id: x.node,
        name: None,
        parent: Some(n.id),
        replace: false,
    };
    w.admin
        .update_nodes(&[to_n])
        .await
        .unwrap()
        .pop()
        .unwrap()
        .unwrap();
    theca_client::upload(
        &w.admin,
        &theca_client::MemorySource(b"two".to_vec()),
        theca_client::Target::Version {
            library: w.library.id,
            file: x.node,
            base: x.version,
        },
        &theca_client::UploadOptions::default(),
        |_| {},
        &theca_client::Cancel::default(),
    )
    .await
    .unwrap();
    a.restart();
    w.converge(&[&a]).await;
    assert_eq!(std::fs::read_to_string(a.path("n/x.txt")).unwrap(), "two");
}

/// C6: names swapped on the server (`a` ↔ `b`) come down swapped, instead of
/// each move waiting on the other forever.
#[tokio::test(flavor = "multi_thread")]
async fn a_remote_swap_comes_down() {
    let w = world().await;
    let mut a = w.device("a").await;
    a.write("a.txt", "A");
    a.write("b.txt", "B");
    w.converge(&[&a]).await;
    a.stop().await;
    let entries = a.state().entries(a.pair().id).unwrap();
    let node = |n: &str| entries.iter().find(|e| e.name == n).unwrap().node;
    let rename = |id, to: &str| theca_common::api::UpdateNode {
        id,
        name: Some(theca_common::name::Name::new(to).unwrap()),
        parent: None,
        replace: false,
    };
    for (id, to) in [
        (node("a.txt"), "t.txt"),
        (node("b.txt"), "a.txt"),
        (node("a.txt"), "b.txt"),
    ] {
        w.admin
            .update_nodes(&[rename(id, to)])
            .await
            .unwrap()
            .pop()
            .unwrap()
            .unwrap();
    }
    a.restart();
    w.converge(&[&a]).await;
    assert_eq!(std::fs::read_to_string(a.path("b.txt")).unwrap(), "A");
}

/// C12: a first sync of hundreds of files under macOS's default limit of 256
/// open files (an app started from the Finder): every file goes up. Run again
/// in a shell lowering the limit, which holds for the whole process.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn many_files_go_up_with_few_open_files() {
    if std::env::var_os("THECA_FEW_FILES").is_none() {
        let mut sh = std::process::Command::new("sh");
        sh.arg("-c")
            .arg("ulimit -n 256 && exec \"$0\" --exact many_files_go_up_with_few_open_files --nocapture")
            .arg(std::env::current_exe().unwrap())
            .env("THECA_FEW_FILES", "1");
        let status = tokio::task::spawn_blocking(move || sh.status())
            .await
            .unwrap()
            .unwrap();
        assert!(status.success());
        return;
    }
    let w = world().await;
    let mut a = w.device("a").await;
    w.converge(&[&a]).await;
    a.stop().await;
    // All there before a round: one batch.
    for i in 0..400 {
        a.write(&format!("f{i}.txt"), &format!("file {i}"));
    }
    a.restart();
    // Never "too many open files" on the way (retried, it would get there).
    let mut seen = Vec::new();
    while w.remote(&w.library).await.len() < 400 {
        seen.extend(a.notices().into_iter().filter(|n| n.contains("open files")));
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert!(seen.is_empty(), "{:?}", &seen[..1]);
}

/// C14: a folder copied in just before its library was trashed comes down
/// with its content once the library is restored.
#[tokio::test(flavor = "multi_thread")]
async fn a_folder_arriving_in_a_trashed_library_comes_down_on_restore() {
    let w = world().await;
    let mut a = w.device("a").await;
    a.write("src/y.txt", "y");
    w.converge(&[&a]).await;
    a.stop().await;
    let src = a
        .state()
        .entries(a.pair().id)
        .unwrap()
        .into_iter()
        .find(|e| e.name == "src")
        .unwrap()
        .node;
    let copy = theca_common::api::CopyNode {
        id: src,
        parent: w.library.root,
        name: Some(theca_common::name::Name::new("copy").unwrap()),
        replace: false,
    };
    w.admin
        .copy_nodes(&[copy])
        .await
        .unwrap()
        .pop()
        .unwrap()
        .unwrap();
    w.admin.delete_library(w.library.id, false).await.unwrap();
    a.restart();
    eventually("stopped", || async {
        a.pair().stop == Some(Stop::LibraryDeleted)
    })
    .await;
    w.admin.restore_library(w.library.id).await.unwrap();
    w.converge(&[&a]).await;
    assert!(a.path("copy/y.txt").exists());
}

/// C18: `theca add <name>` with that name in two organizations asks for the
/// library's ID instead of taking one of them.
#[tokio::test(flavor = "multi_thread")]
async fn an_ambiguous_library_name_is_refused() {
    let w = world().await;
    let a = w.device("a").await;
    let other: serde_json::Value = w
        .admin
        .call(
            reqwest::Method::POST,
            "/api/v1/organizations",
            Some(&serde_json::json!({ "name": "Other" })),
        )
        .await
        .unwrap();
    let other: uuid::Uuid = other["id"].as_str().unwrap().parse().unwrap();
    let ours = w
        .admin
        .create_library(w.organization, "Notes")
        .await
        .unwrap();
    w.admin.create_library(other, "Notes").await.unwrap();
    let folder = a.folder.parent().unwrap().join("Notes");
    let added = theca::ops::add(
        &a.state(),
        &a.account,
        "Notes",
        Some(folder.clone()),
        false,
        theca::state::Mode::Sync,
    )
    .await;
    assert!(
        matches!(&added, Err(theca::ops::OpError::Refused(why)) if why.contains("several")),
        "{added:?}"
    );
    theca::ops::add(
        &a.state(),
        &a.account,
        &ours.id.to_string(),
        Some(folder),
        false,
        theca::state::Mode::Sync,
    )
    .await
    .unwrap();
}

/// C4: an upload failing on the network (the server gone) is listed while it
/// is retried, never retried in silence.
#[tokio::test(flavor = "multi_thread")]
async fn a_failing_upload_is_listed() {
    let mut w = world().await;
    let a = w.device("a").await;
    // Following the feed (no round runs before it caught up).
    a.write("first.txt", "1");
    w.converge(&[&a]).await;
    w.server.kill();
    a.write("x.txt", "x");
    eventually("listed", || async {
        a.notices().iter().any(|n| n.starts_with("x.txt"))
    })
    .await;
}

// The guards that already worked, each with a test that fails without it.

/// The visible names in a folder (a download's part file is hidden).
fn visible(folder: &std::path::Path) -> Vec<String> {
    std::fs::read_dir(folder)
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| !n.starts_with('.'))
        .collect()
}

/// A download cut mid-stream leaves the synced file as it was, and the
/// state too; with the network back, the new version comes down whole.
#[tokio::test(flavor = "multi_thread")]
async fn a_cut_download_leaves_the_file_as_it_was() {
    let (w, wire) = world_cut().await;
    let mut a = w.device("a").await;
    let one = noise(4 * 1024 * 1024);
    std::fs::write(a.path("big.bin"), &one).unwrap();
    settle(&a.path("big.bin"));
    w.converge(&[&a]).await;
    a.stop().await;
    let before = a.state().entries(a.pair().id).unwrap();
    let e = before.iter().find(|e| e.name == "big.bin").unwrap().clone();
    let two: Vec<u8> = one.iter().rev().copied().collect();
    theca_client::upload(
        &w.admin,
        &theca_client::MemorySource(two.clone()),
        theca_client::Target::Version {
            library: w.library.id,
            file: e.node,
            base: e.version,
        },
        &theca_client::UploadOptions::default(),
        |_| {},
        &theca_client::Cancel::default(),
    )
    .await
    .unwrap();
    wire.cut.store(true, std::sync::atomic::Ordering::SeqCst);
    a.restart();
    tokio::time::sleep(std::time::Duration::from_secs(8)).await;
    a.stop().await;
    assert!(
        std::fs::read(a.path("big.bin")).unwrap() == one,
        "the synced content is gone"
    );
    assert_eq!(visible(&a.folder), ["big.bin"]);
    assert_eq!(a.state().entries(a.pair().id).unwrap(), before);
    wire.cut.store(false, std::sync::atomic::Ordering::SeqCst);
    a.restart();
    w.converge(&[&a]).await;
    assert!(std::fs::read(a.path("big.bin")).unwrap() == two);
}

/// An upload cut mid-stream makes no version; with the network back, it goes
/// up whole.
#[tokio::test(flavor = "multi_thread")]
async fn a_cut_upload_makes_no_version() {
    let (w, wire) = world_cut().await;
    let mut a = w.device("a").await;
    a.write("first.txt", "1");
    w.converge(&[&a]).await;
    wire.cut.store(true, std::sync::atomic::Ordering::SeqCst);
    let big = noise(4 * 1024 * 1024);
    std::fs::write(a.path("big.bin"), &big).unwrap();
    settle(&a.path("big.bin"));
    tokio::time::sleep(std::time::Duration::from_secs(8)).await;
    a.stop().await;
    wire.cut.store(false, std::sync::atomic::Ordering::SeqCst);
    assert!(!w.remote(&w.library).await.contains_key("big.bin"));
    a.restart();
    w.converge(&[&a]).await;
}

/// The pair's folder replaced by an empty one (a disk unmounted, its empty
/// mount point left): never read as everything deleted.
#[tokio::test(flavor = "multi_thread")]
async fn a_replaced_folder_is_never_read_as_deleted() {
    let w = world().await;
    let mut a = w.device("a").await;
    a.write("x.txt", "x");
    w.converge(&[&a]).await;
    a.stop().await;
    std::fs::rename(&a.folder, a.folder.with_file_name("unmounted")).unwrap();
    std::fs::create_dir(&a.folder).unwrap();
    a.restart();
    eventually("stopped", || async { a.pair().stop.is_some() }).await;
    tokio::time::sleep(std::time::Duration::from_secs(3)).await;
    assert!(w.remote(&w.library).await.contains_key("x.txt"));
    // Another folder (another inode) never resumes it.
    assert!(a.pair().stop.is_some());
    // Said where a script or a monitor looks: `theca status` fails.
    let status = std::process::Command::new(env!("CARGO_BIN_EXE_theca"))
        .arg("--state")
        .arg(&a.state_path)
        .arg("status")
        .output()
        .unwrap();
    assert!(!status.status.success());
    let said = String::from_utf8_lossy(&status.stderr);
    assert!(said.contains("stopped"), "{said}");
}

/// Two engines never run on one state: the second `theca run` refuses.
#[tokio::test(flavor = "multi_thread")]
async fn two_engines_never_share_a_state() {
    let w = world().await;
    let mut a = w.device_without_keychain("a").await;
    a.stop().await;
    let theca = || {
        let mut c = std::process::Command::new(env!("CARGO_BIN_EXE_theca"));
        c.arg("--state").arg(&a.state_path).arg("run");
        c
    };
    let mut first = theca().spawn().unwrap();
    // Not a sleep: a slow start (a cold debug binary, a scanner) would let
    // the second take the lock. The probe holds it for a moment itself.
    eventually("the first engine holds the state", || async {
        theca::lock(&a.state_path).is_err()
    })
    .await;
    let mut second = theca()
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    // Refused at once (a slow runner: within 20 s); still running then, it
    // wasn't.
    let mut ended = None;
    for _ in 0..200 {
        ended = second.try_wait().unwrap();
        if ended.is_some() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    for child in [&mut first, &mut second] {
        let _ = child.kill();
        let _ = child.wait();
    }
    assert!(ended.is_some_and(|s| !s.success()), "the second engine ran");
    let mut stderr = String::new();
    std::io::Read::read_to_string(&mut second.stderr.take().unwrap(), &mut stderr).unwrap();
    assert!(stderr.contains("already running"), "{stderr}");
}

/// Whether a folder's disk keeps NFC and NFD spellings of a name apart
/// (ext4; not APFS, nor NTFS).
fn normalization_sensitive(dir: &std::path::Path) -> bool {
    let probe = dir.join("caf\u{e9}-probe");
    std::fs::write(&probe, "").unwrap();
    let sensitive = !dir.join("cafe\u{301}-probe").exists();
    std::fs::remove_file(probe).unwrap();
    if !sensitive {
        eprintln!("skipped: {} ignores normalization", dir.display());
    }
    sensitive
}

/// NFC and NFD spellings side by side (ext4): the synced one stays itself,
/// the other is listed, never uploaded over it.
#[tokio::test(flavor = "multi_thread")]
async fn nfc_and_nfd_side_by_side() {
    let w = world().await;
    let a = w.device("a").await;
    if !normalization_sensitive(a.folder.parent().unwrap()) {
        return;
    }
    a.write("caf\u{e9}.txt", "synced");
    w.converge(&[&a]).await;
    a.write("cafe\u{301}.txt", "other");
    eventually("listed", || async {
        a.notices().iter().any(|n| n.starts_with("cafe\u{301}.txt"))
    })
    .await;
    let remote = w.remote(&w.library).await;
    assert_eq!(remote["caf\u{e9}.txt"].as_deref(), Some(&b"synced"[..]));
}

/// A file another program holds locked (Windows) is never replaced: its
/// download waits, listed, and comes once it's released.
#[cfg(windows)]
#[tokio::test(flavor = "multi_thread")]
async fn a_locked_file_waits() {
    use std::os::windows::fs::OpenOptionsExt;
    let w = world().await;
    let a = w.device("a").await;
    let b = w.device("b").await;
    a.write("x.txt", "one");
    w.converge(&[&a, &b]).await;
    let locked = std::fs::OpenOptions::new()
        .read(true)
        .share_mode(0)
        .open(b.path("x.txt"))
        .unwrap();
    a.write("x.txt", "two, longer");
    tokio::time::sleep(std::time::Duration::from_secs(6)).await;
    drop(locked);
    w.converge(&[&a, &b]).await;
    assert_eq!(
        std::fs::read_to_string(b.path("x.txt")).unwrap(),
        "two, longer"
    );
}

/// C9: a folder deleted on the server that still holds something the scan
/// doesn't sync (a symbolic link) stays, and says why.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_folder_left_not_empty_is_listed() {
    let w = world().await;
    let a = w.device("a").await;
    a.write("d/y.txt", "y");
    w.converge(&[&a]).await;
    std::os::unix::fs::symlink("/tmp", a.path("d/link")).unwrap();
    let d = a
        .state()
        .entries(a.pair().id)
        .unwrap()
        .into_iter()
        .find(|e| e.name == "d")
        .unwrap()
        .node;
    w.admin.trash_nodes(&[d], false).await.unwrap();
    eventually("listed", || async {
        a.notices().iter().any(|n| n.starts_with("d: not deleted"))
    })
    .await;
    assert!(!a.path("d/y.txt").exists());
}

/// B6: a pair's folder moved into another pair's is not followed there (one
/// library's files would land in the other): the pair stops.
#[tokio::test(flavor = "multi_thread")]
async fn a_folder_moved_into_another_pair_stops() {
    let w = world().await;
    let a = w.device("a").await;
    a.write("x.txt", "x");
    w.converge(&[&a]).await;
    let notes = w
        .admin
        .create_library(w.organization, "Notes")
        .await
        .unwrap();
    let other = a.folder.parent().unwrap().join("Notes");
    theca::ops::add(
        &a.state(),
        &a.account,
        &notes.id.to_string(),
        Some(other.clone()),
        false,
        theca::state::Mode::Sync,
    )
    .await
    .unwrap();
    a.handle.wake();
    std::fs::rename(&a.folder, other.join("Docs")).unwrap();
    eventually("stopped", || async { a.pair().stop.is_some() }).await;
    assert!(
        !a.pair().path.starts_with(&other),
        "followed into another pair"
    );
}

/// Two names the server keeps apart (`lower()`: σ and ς differ) that the disk
/// holds as one file (APFS and NTFS fold both to Σ), at a first sync into a
/// folder holding one of them: only its own name merges with it; the other is
/// listed, never merged nor downloaded over it, and stays as it was on the
/// server, rounds after. (The old key, Rust's `to_lowercase`, gave `ΟΔΟΣ` and
/// `οδος` one key: both merged with the local file.)
#[tokio::test(flavor = "multi_thread")]
async fn two_server_names_one_file_on_the_disk() {
    let w = world().await;
    let mut a = w.device_for("a", &w.library, false).await;
    let probe = a.folder.parent().unwrap().join("οδος");
    std::fs::write(&probe, "").unwrap();
    let folds = probe.with_file_name("οδοσ").exists();
    std::fs::remove_file(&probe).unwrap();
    if !folds {
        eprintln!("skipped: the disk tells σ from ς");
        return;
    }
    w.upload(&w.library, "ΟΔΟΣ", b"capital").await;
    w.upload(&w.library, "οδος", b"final").await;
    a.write("οδος", "mine");
    a.restart();
    eventually("the other listed", || async {
        a.notices()
            .iter()
            .any(|n| n.contains("not downloaded: something local has this name"))
    })
    .await;
    // Another round goes by.
    a.write("later.txt", "later");
    eventually("a round later", || async {
        w.remote(&w.library).await.contains_key("later.txt")
    })
    .await;
    let remote = w.remote(&w.library).await;
    assert_eq!(remote["ΟΔΟΣ"].as_deref(), Some(&b"capital"[..]));
    assert_eq!(remote["οδος"].as_deref(), Some(&b"mine"[..]));
    assert_eq!(std::fs::read(a.path("οδος")).unwrap(), b"mine");
}

/// A first sync matching `Docs/Report.txt` to the server's `docs/report.txt`
/// takes the server's spelling: the local folder and file are renamed to it,
/// and nothing is renamed on the server (every device would follow a rename
/// nobody made).
#[tokio::test(flavor = "multi_thread")]
async fn a_first_sync_takes_the_servers_spelling() {
    let w = world().await;
    let mut a = w.device_for("a", &w.library, false).await;
    let docs = w
        .admin
        .create_folders(w.library.root, &["docs".to_owned()])
        .await
        .unwrap()[0]
        .id;
    theca_client::upload(
        &w.admin,
        &theca_client::MemorySource(b"same".to_vec()),
        theca_client::Target::New {
            library: w.library.id,
            parent: docs,
            name: theca_common::name::Name::new("report.txt").unwrap(),
        },
        &theca_client::UploadOptions::default(),
        |_| {},
        &theca_client::Cancel::default(),
    )
    .await
    .unwrap();
    a.write("Docs/Report.txt", "same");
    a.restart();
    eventually("synced", || async {
        a.state()
            .entries(a.pair().id)
            .unwrap()
            .iter()
            .any(|e| e.is_file)
    })
    .await;
    // A round after the first sync.
    a.write("later.txt", "later");
    eventually("a round later", || async {
        w.remote(&w.library).await.contains_key("later.txt")
    })
    .await;
    let remote: Vec<String> = w.remote(&w.library).await.into_keys().collect();
    assert_eq!(remote, ["docs", "docs/report.txt", "later.txt"]);
    let on_disk: Vec<String> = local(&a.folder).into_keys().collect();
    assert_eq!(on_disk, ["docs", "docs/report.txt", "later.txt"]);
}

/// The pair's root with its inode, on another device number (an external
/// disk remounted: Unix numbers devices as they come).
#[cfg(unix)]
fn remount(a: &Device) {
    let pair = a.pair();
    let known = pair.root_file_id.clone().unwrap();
    let (_, inode) = known.rsplit_once(':').unwrap();
    a.state()
        .set_pair_path(pair.id, &pair.path, Some(&format!("424242:{inode}")))
        .unwrap();
}

/// An external disk remounted on another device number: the base's files,
/// found by inode with the size and time synced, vouch for it, and the pair
/// goes on.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_remounted_disk_goes_on() {
    let w = world().await;
    let mut a = w.device("a").await;
    a.write("x.txt", "x");
    w.converge(&[&a]).await;
    a.stop().await;
    remount(&a);
    a.restart();
    a.write("y.txt", "y");
    w.converge(&[&a]).await;
    let pair = a.pair();
    assert!(pair.stop.is_none(), "{:?}", pair.stop);
    assert!(
        !pair.root_file_id.unwrap().starts_with("424242:"),
        "the device recorded"
    );
}

/// A disk with the root's inode on another device whose synced file changed
/// meanwhile (edited on another computer, or another disk altogether): it
/// doesn't vouch, and the pair stops, saying so.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_remounted_disk_that_changed_stops() {
    let w = world().await;
    let mut a = w.device("a").await;
    a.write("x.txt", "x");
    w.converge(&[&a]).await;
    a.stop().await;
    remount(&a);
    a.write("x.txt", "edited elsewhere");
    a.restart();
    eventually("stopped", || async {
        a.pair()
            .stop
            .is_some_and(|s| s.reason().contains("doesn't match"))
    })
    .await;
    assert_eq!(
        w.remote(&w.library).await["x.txt"].as_deref(),
        Some(&b"x"[..])
    );
}

/// The pair's root, recorded as another device and another inode (a folder
/// copied or restored on another disk: nothing of its numbers is the old).
#[cfg(unix)]
fn renumber(a: &Device) {
    let pair = a.pair();
    a.state()
        .set_pair_path(pair.id, &pair.path, Some("424242:999999999"))
        .unwrap();
}

/// The pair's uuid, which its marker holds.
fn uuid_of(a: &Device) -> Uuid {
    a.state().pair_uuid(a.pair().id).unwrap().unwrap()
}

/// What the pair's marker says about it now.
fn marker_of(a: &Device) -> local::Marker {
    local::marker(&a.pair().path, uuid_of(a))
}

/// A pair's folder holds its marker, with the pair's uuid and nothing else,
/// and the library never gets it.
#[tokio::test(flavor = "multi_thread")]
async fn a_pair_gets_its_marker() {
    let w = world().await;
    let a = w.device("a").await;
    a.write("x.txt", "x");
    w.converge(&[&a]).await;
    assert_eq!(marker_of(&a), local::Marker::Matches);
    assert_eq!(
        std::fs::read_to_string(a.path(".theca-pair")).unwrap(),
        format!("theca pair {}\n", uuid_of(&a))
    );
    assert!(!w.remote(&w.library).await.contains_key(".theca-pair"));
}

/// A marker deleted while the engine runs is not written back before its next
/// start: a user's `rm -rf` of the folder would meet it between its files and
/// its `rmdir` ("Directory not empty").
#[tokio::test(flavor = "multi_thread")]
async fn a_marker_deleted_while_the_engine_runs_stays_deleted() {
    let w = world().await;
    let a = w.device("a").await;
    a.write("x.txt", "x");
    w.converge(&[&a]).await;
    std::fs::remove_file(a.path(".theca-pair")).unwrap();
    // A round ran after the deletion: y.txt went up in it.
    a.write("y.txt", "y");
    w.converge(&[&a]).await;
    assert_eq!(marker_of(&a), local::Marker::Missing);
}

/// A pair added with no engine running (`theca add` without the app) has its
/// marker at once, not at some later round.
#[tokio::test(flavor = "multi_thread")]
async fn a_pair_has_its_marker_as_soon_as_it_is_added() {
    let w = world().await;
    let a = w.device_for("a", &w.library, false).await;
    assert_eq!(marker_of(&a), local::Marker::Matches);
}

/// A marker deleted (or never there: a pair from before markers) is written
/// again once the folder passes the root check.
#[tokio::test(flavor = "multi_thread")]
async fn a_deleted_marker_comes_back() {
    let w = world().await;
    let mut a = w.device("a").await;
    a.write("x.txt", "x");
    w.converge(&[&a]).await;
    a.stop().await;
    std::fs::remove_file(a.path(".theca-pair")).unwrap();
    a.restart();
    eventually("the marker is back", || async {
        marker_of(&a) == local::Marker::Matches
    })
    .await;
    assert!(a.pair().stop.is_none());
}

/// A file of that name on the server (an old client's upload of its marker)
/// is neither downloaded over the marker nor deleted by this pair, and what is
/// here is never uploaded.
#[tokio::test(flavor = "multi_thread")]
async fn the_marker_is_never_uploaded_nor_downloaded() {
    let w = world().await;
    // Its marker old enough for a round to act on it (the engine waits for a
    // file written in the last two seconds), as one left by an earlier run.
    let mut a = w.device_for("a", &w.library, false).await;
    settle(&a.path(".theca-pair"));
    a.restart();
    a.write("x.txt", "x");
    w.upload(&w.library, ".theca-pair", b"from an old client")
        .await;
    // Rounds run one after another: the one that brings last.txt began after
    // the one that saw .theca-pair ended.
    w.upload(&w.library, "after.txt", b"after").await;
    eventually("after.txt downloaded", || async {
        a.path("after.txt").exists()
    })
    .await;
    w.upload(&w.library, "last.txt", b"last").await;
    eventually("last.txt downloaded", || async {
        a.path("last.txt").exists()
    })
    .await;
    assert_eq!(marker_of(&a), local::Marker::Matches);
    let remote = w.remote(&w.library).await;
    assert_eq!(
        remote.keys().map(String::as_str).collect::<Vec<_>>(),
        [".theca-pair", "after.txt", "last.txt", "x.txt"],
        "nothing added on the server, nothing deleted"
    );
    assert_eq!(
        remote[".theca-pair"].as_deref(),
        Some(&b"from an old client"[..])
    );
    let mut here: Vec<String> = std::fs::read_dir(&a.folder)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    here.sort();
    assert_eq!(
        here,
        [".theca-pair", "after.txt", "last.txt", "x.txt"],
        "no copy of the marker beside it"
    );
}

/// A folder whose device and inode both changed (copied, restored, a new
/// disk) is followed when its marker is the pair's and its files vouch.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_marked_folder_whose_inode_changed_goes_on() {
    let w = world().await;
    let mut a = w.device("a").await;
    a.write("x.txt", "x");
    w.converge(&[&a]).await;
    a.stop().await;
    renumber(&a);
    a.restart();
    a.write("y.txt", "y");
    w.converge(&[&a]).await;
    let pair = a.pair();
    assert!(pair.stop.is_none(), "{:?}", pair.stop);
    assert!(
        !pair.root_file_id.unwrap().starts_with("424242:"),
        "its numbers recorded again"
    );
}

/// The marker says whose folder it is, not what is in it: a file of the base
/// changed meanwhile, and the pair stops.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_matching_marker_on_another_disk_still_needs_its_files() {
    let w = world().await;
    let mut a = w.device("a").await;
    a.write("x.txt", "x");
    w.converge(&[&a]).await;
    a.stop().await;
    renumber(&a);
    a.write("x.txt", "edited elsewhere");
    a.restart();
    eventually("stopped", || async {
        a.pair()
            .stop
            .is_some_and(|s| s.reason().contains("doesn't match"))
    })
    .await;
    assert_eq!(
        w.remote(&w.library).await["x.txt"].as_deref(),
        Some(&b"x"[..])
    );
}

/// A marker of another pair (a folder copied from one) vouches for nothing:
/// where the folder is the one recorded, it is written over; where its numbers
/// changed too, the pair stops as it did before markers.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_marker_of_another_pair_is_no_marker() {
    let w = world().await;
    let mut a = w.device("a").await;
    a.write("x.txt", "x");
    w.converge(&[&a]).await;
    a.stop().await;
    let other = format!("theca pair {}\n", Uuid::now_v7());
    std::fs::write(a.path(".theca-pair"), &other).unwrap();
    a.restart();
    eventually("its own marker written over", || async {
        marker_of(&a) == local::Marker::Matches
    })
    .await;
    a.stop().await;
    std::fs::write(a.path(".theca-pair"), &other).unwrap();
    renumber(&a);
    a.restart();
    eventually("stopped", || async { a.pair().stopped_for_its_folder() }).await;
    assert_eq!(
        std::fs::read_to_string(a.path(".theca-pair")).unwrap(),
        other,
        "not claimed"
    );
}

/// A folder that can't take a marker (something else is at its name) syncs
/// on the root check of before markers, and says nothing to the user.
#[tokio::test(flavor = "multi_thread")]
async fn a_pair_that_cannot_take_a_marker_syncs_without_one() {
    let w = world().await;
    let mut a = w.device("a").await;
    a.write("x.txt", "x");
    w.converge(&[&a]).await;
    a.stop().await;
    std::fs::remove_file(a.path(".theca-pair")).unwrap();
    std::fs::create_dir(a.path(".theca-pair")).unwrap();
    a.restart();
    a.write("y.txt", "y");
    w.converge(&[&a]).await;
    assert!(a.path(".theca-pair").is_dir(), "left alone");
    assert!(a.pair().stop.is_none());
    assert_eq!(a.notices(), Vec::<String>::new());
}

/// Locating the same folder after a remount keeps the base (the marker and its
/// files vouch for it), and writes the marker again.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn locate_of_the_same_folder_remounted_keeps_the_base() {
    let w = world().await;
    let mut a = w.device("a").await;
    a.write("x.txt", "x");
    w.converge(&[&a]).await;
    a.stop().await;
    renumber(&a);
    std::fs::remove_file(a.path(".theca-pair")).unwrap();
    // No marker and another inode: nothing vouches by itself.
    let state = a.state();
    let pair = a.pair();
    assert_eq!(
        theca::ops::locate(&state, &pair, &pair.path, false).unwrap(),
        theca::ops::Located::Different
    );
    let before = state.entries(pair.id).unwrap().len();
    // The marker back (a backup of the folder with it), the files as synced.
    local::write_marker(&pair.path, uuid_of(&a)).unwrap();
    assert_eq!(
        theca::ops::locate(&state, &pair, &pair.path, false).unwrap(),
        theca::ops::Located::Moved
    );
    assert_eq!(state.entries(pair.id).unwrap().len(), before, "base kept");
    assert_eq!(marker_of(&a), local::Marker::Matches);
}

/// A folder restored from an old backup carries the marker with stale files:
/// locating it merges, as any other folder (nothing trashed on the server),
/// and the marker is the pair's again.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn locate_of_a_restored_backup_merges() {
    let w = world().await;
    let mut a = w.device("a").await;
    a.write("x.txt", "x");
    w.converge(&[&a]).await;
    a.stop().await;
    renumber(&a);
    a.write("x.txt", "an older version, restored");
    let state = a.state();
    let pair = a.pair();
    assert_eq!(
        theca::ops::locate(&state, &pair, &pair.path, false).unwrap(),
        theca::ops::Located::Different
    );
    // Merged into a folder with none of ours (another disk's, the marker lost):
    // it is the pair's folder from now on.
    std::fs::remove_file(a.path(".theca-pair")).unwrap();
    theca::ops::locate(&state, &pair, &pair.path, true).unwrap();
    assert!(state.entries(pair.id).unwrap().is_empty(), "base forgotten");
    assert_eq!(marker_of(&a), local::Marker::Matches);
    assert!(
        w.admin
            .library_trash(w.library.id)
            .await
            .unwrap()
            .is_empty()
    );
}

/// Removing a pair takes its marker with it: a pair's folder emptied of what
/// was synced is removed, and one whose files are kept holds none of ours.
#[tokio::test(flavor = "multi_thread")]
async fn removing_a_pair_removes_its_marker() {
    let w = world().await;
    let mut a = w.device("a").await;
    a.write("x.txt", "x");
    w.converge(&[&a]).await;
    a.stop().await;
    let (state, pair) = (a.state(), a.pair());
    assert!(a.path(".theca-pair").exists());
    theca::ops::remove(&state, &pair, true).unwrap();
    assert!(!pair.path.exists(), "the folder went with its files");

    let mut b = w.device("b").await;
    b.write("y.txt", "y");
    w.converge(&[&b]).await;
    b.stop().await;
    let (state, pair) = (b.state(), b.pair());
    theca::ops::remove(&state, &pair, false).unwrap();
    assert!(b.path("y.txt").exists(), "kept");
    assert!(!b.path(".theca-pair").exists());
}

/// A snapshot made of hard links shares its files' inodes with the original, and
/// its marker comes with it: swapped in for the folder while Theca is stopped, it
/// is not the folder (a file made since is missing from it, and would be taken
/// for deleted and trashed on the server). Hard links never cross devices: a
/// folder on the same device with other inodes is another folder.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_hard_linked_snapshot_of_the_folder_is_not_the_folder() {
    let w = world().await;
    let mut a = w.device("a").await;
    a.write("x.txt", "x");
    w.converge(&[&a]).await;
    a.stop().await;
    let snapshot = a.folder.with_file_name("snapshot");
    std::fs::create_dir(&snapshot).unwrap();
    for name in ["x.txt", ".theca-pair"] {
        std::fs::hard_link(a.path(name), snapshot.join(name)).unwrap();
    }
    a.restart();
    a.write("y.txt", "made after the snapshot");
    w.converge(&[&a]).await;
    a.stop().await;
    std::fs::rename(&a.folder, a.folder.with_file_name("live")).unwrap();
    std::fs::rename(&snapshot, &a.folder).unwrap();
    let (state, pair) = (a.state(), a.pair());
    assert_eq!(
        theca::ops::locate(&state, &pair, &a.folder, false).unwrap(),
        theca::ops::Located::Different,
        "locate doesn't keep the base for it either"
    );
    a.restart();
    eventually("stopped", || async { a.pair().stopped_for_its_folder() }).await;
    assert!(
        w.remote(&w.library).await.contains_key("y.txt"),
        "nothing taken for deleted"
    );
}

/// A folder unreadable for a moment stops its pair ("can't be read"); nothing
/// at its path changes when it can be read again, and the pair resumes by itself
/// once the engine looks again (theca/computer#177), where only a hand Resume
/// lifted it.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_folder_unreadable_for_a_moment_resumes() {
    use std::os::unix::fs::PermissionsExt;
    let w = world().await;
    let mut a = w.device("a").await;
    a.recheck = Some(std::time::Duration::from_secs(1));
    a.write("x.txt", "x");
    w.converge(&[&a]).await;
    a.stop().await;
    let _unlock = Unlocked(a.folder.clone());
    std::fs::set_permissions(&a.folder, std::fs::Permissions::from_mode(0o000)).unwrap();
    // Root reads anywhere: the test means nothing there (Woodpecker's steps run
    // as root: it is run by a developer's machine and GitHub's runners).
    if std::fs::read_dir(&a.folder).is_ok() {
        eprintln!("skipped: this user reads a folder of mode 000 (root)");
        return;
    }
    a.restart();
    eventually("stopped, unreadable", || async {
        a.pair()
            .stop
            .is_some_and(|s| s.reason().contains("can't be read"))
    })
    .await;
    std::fs::set_permissions(&a.folder, std::fs::Permissions::from_mode(0o755)).unwrap();
    eventually("resumed by itself", || async { a.pair().stop.is_none() }).await;
    a.write("y.txt", "y");
    w.converge(&[&a]).await;
}

/// A disk image attached at a folder, detached when dropped (a failing test
/// included).
#[cfg(target_os = "macos")]
struct Mounted(std::path::PathBuf);

/// `hdiutil`, tried again every half second for 30 s while it says the
/// resource is busy (Spotlight and fseventsd open a volume just mounted or
/// written to; a detach that failed that way once left the image attached,
/// theca/computer#150). What it said if it fails.
#[cfg(target_os = "macos")]
fn try_hdiutil(args: &[&std::ffi::OsStr]) -> Result<(), String> {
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

#[cfg(target_os = "macos")]
fn hdiutil(args: &[&std::ffi::OsStr]) {
    if let Err(said) = try_hdiutil(args) {
        panic!("{said}");
    }
}

#[cfg(target_os = "macos")]
impl Mounted {
    fn attach(image: &std::path::Path, at: &std::path::Path) -> Self {
        hdiutil(&[
            "attach".as_ref(),
            "-nobrowse".as_ref(),
            "-mountpoint".as_ref(),
            at.as_os_str(),
            image.as_os_str(),
        ]);
        Self(at.to_owned())
    }
}

#[cfg(target_os = "macos")]
impl Drop for Mounted {
    fn drop(&mut self) {
        // Retried while busy: the next attach at this folder must not meet
        // an image still held.
        let _ = try_hdiutil(&["detach".as_ref(), "-force".as_ref(), self.0.as_os_str()]);
    }
}

/// The same with real disks (macOS: disk images, no root needed). Image A,
/// the pair's folder, detached while the client is stopped; image B attached
/// meanwhile is meant to take its device number. A attached again, on another
/// device (macOS may hand it the old number back: it is attached again until it
/// lands on another one): followed. B mounted in A's place instead (its root is
/// the same inode too): stopped.
#[cfg(target_os = "macos")]
#[tokio::test(flavor = "multi_thread")]
async fn a_disk_image_remounted() {
    let images = tempfile::tempdir().unwrap();
    let (a_image, b_image) = (images.path().join("a.dmg"), images.path().join("b.dmg"));
    let b_mount = images.path().join("b");
    std::fs::create_dir(&b_mount).unwrap();
    for image in [&a_image, &b_image] {
        hdiutil(&[
            "create".as_ref(),
            "-size".as_ref(),
            "2m".as_ref(),
            "-fs".as_ref(),
            "HFS+".as_ref(),
            image.as_os_str(),
        ]);
    }
    let device =
        |p: &std::path::Path| std::os::unix::fs::MetadataExt::dev(&std::fs::metadata(p).unwrap());

    let w = world().await;
    let mut a = w.device_for("a", &w.library, false).await;
    std::fs::create_dir_all(&a.folder).unwrap();
    let mounted = Mounted::attach(&a_image, &a.folder);
    // The pair's root is the image's, known from its first round.
    let pair = a.pair();
    a.state().set_pair_path(pair.id, &pair.path, None).unwrap();
    a.write("x.txt", "x");
    a.restart();
    w.converge(&[&a]).await;
    a.stop().await;
    let before = device(&a.folder);
    drop(mounted);
    let b = Mounted::attach(&b_image, &b_mount);
    // macOS can give A its old device back even with B attached
    // (theca/computer#31): attached again until it lands on another, three
    // tries at most.
    let mut same = 0;
    let mounted = loop {
        let mounted = Mounted::attach(&a_image, &a.folder);
        if device(&a.folder) != before {
            break mounted;
        }
        same += 1;
        assert!(
            same < 3,
            "A came back on device {before} each time ({same} tries)"
        );
        drop(mounted);
    };
    a.restart();
    a.write("y.txt", "y");
    w.converge(&[&a]).await;
    assert!(a.pair().stop.is_none(), "{:?}", a.pair().stop);

    // B in A's place.
    a.stop().await;
    drop((mounted, b));
    let _b = Mounted::attach(&b_image, &a.folder);
    a.restart();
    eventually("stopped", || async {
        a.pair()
            .stop
            .is_some_and(|s| s.reason().contains("doesn't match"))
    })
    .await;
    a.stop().await;
    let remote: Vec<String> = w.remote(&w.library).await.into_keys().collect();
    assert_eq!(remote, ["x.txt", "y.txt"]);
}

/// A stop in the middle of a download (Ctrl-C, SIGTERM, the app's Quit):
/// the engine returns within seconds and leaves no part file behind (an
/// aborted round left it, hidden, until its folder was deleted); the next
/// start converges.
#[tokio::test(flavor = "multi_thread")]
async fn a_stop_mid_download_leaves_no_part() {
    let (w, wire) = world_cut().await;
    let mut a = w.device("a").await;
    w.converge(&[&a]).await;
    a.stop().await;
    w.upload(&w.library, "big.bin", &noise(32 * 1024 * 1024))
        .await;
    // A few chunks through (written to the part file), then a stall.
    wire.budget
        .store(8 * 1024 * 1024, std::sync::atomic::Ordering::SeqCst);
    a.restart();
    let parts = |folder: &std::path::Path| -> Vec<String> {
        std::fs::read_dir(folder)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.ends_with(local::PART_SUFFIX))
            .collect()
    };
    eventually("downloading", || async { !parts(&a.folder).is_empty() }).await;
    let started = std::time::Instant::now();
    a.stop().await;
    // The engine's own deadline for a stop is 5 s (`engine::STOP`): a bound
    // of that much too would fail whenever the stop takes its full time.
    assert!(
        started.elapsed() < std::time::Duration::from_secs(8),
        "{:?}",
        started.elapsed()
    );
    assert_eq!(parts(&a.folder), Vec::<String>::new());
    wire.budget
        .store(usize::MAX, std::sync::atomic::Ordering::SeqCst);
    a.restart();
    w.converge(&[&a]).await;
}

/// `theca run` stopped by SIGTERM (systemd, launchd, `kill`) mid-download: it
/// exits cleanly within seconds, leaving no part file (the signal's default
/// killed it on the spot).
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn sigterm_stops_theca_run_cleanly() {
    let (w, wire) = world_cut().await;
    let mut a = w.device_without_keychain("a").await;
    w.converge(&[&a]).await;
    a.stop().await;
    w.upload(&w.library, "big.bin", &noise(32 * 1024 * 1024))
        .await;
    wire.budget
        .store(8 * 1024 * 1024, std::sync::atomic::Ordering::SeqCst);
    let mut run = std::process::Command::new(env!("CARGO_BIN_EXE_theca"))
        .arg("--state")
        .arg(&a.state_path)
        .arg("run")
        .spawn()
        .unwrap();
    let parts = || -> usize {
        std::fs::read_dir(&a.folder)
            .unwrap()
            .flatten()
            .filter(|e| {
                e.file_name()
                    .to_string_lossy()
                    .ends_with(local::PART_SUFFIX)
            })
            .count()
    };
    eventually("downloading", || async { parts() > 0 }).await;
    let started = std::time::Instant::now();
    let killed = std::process::Command::new("kill")
        .args(["-TERM", &run.id().to_string()])
        .status()
        .unwrap();
    assert!(killed.success());
    let status = tokio::task::spawn_blocking(move || run.wait())
        .await
        .unwrap()
        .unwrap();
    assert!(status.success(), "{status}");
    assert!(started.elapsed() < std::time::Duration::from_secs(8));
    assert_eq!(parts(), 0);
}

/// A pair stopped for its folder (a disk unplugged with the client running:
/// an empty mount point left) resumes by itself once the folder is back and
/// passes the root check: nothing to Resume by hand.
#[tokio::test(flavor = "multi_thread")]
async fn a_folder_back_resumes_its_pair() {
    let w = world().await;
    let mut a = w.device("a").await;
    a.write("x.txt", "x");
    w.converge(&[&a]).await;
    // Unplugged (an empty mount point left), seen once the client runs.
    a.stop().await;
    let away = a.folder.with_file_name("unplugged");
    std::fs::rename(&a.folder, &away).unwrap();
    std::fs::create_dir(&a.folder).unwrap();
    a.restart();
    eventually("stopped", || async { a.pair().stop.is_some() }).await;
    std::fs::remove_dir(&a.folder).unwrap();
    std::fs::rename(&away, &a.folder).unwrap();
    eventually("resumed", || async { a.pair().stop.is_none() }).await;
    a.write("y.txt", "y");
    w.converge(&[&a]).await;
}

/// A pair stopped for a reason the folder's return can't lift (moved to the
/// trash) keeps that reason: checking whether it can resume never rewrites
/// it (it became "missing", with a second notice).
#[tokio::test(flavor = "multi_thread")]
async fn a_stop_keeps_its_reason() {
    let w = world().await;
    let a = w.device("a").await;
    a.write("x.txt", "x");
    w.converge(&[&a]).await;
    let trash = a.folder.parent().unwrap().join(".Trash");
    std::fs::create_dir(&trash).unwrap();
    std::fs::rename(&a.folder, trash.join("Docs")).unwrap();
    eventually("stopped", || async {
        a.pair().stop.is_some_and(|s| s.reason().contains("trash"))
    })
    .await;
    tokio::time::sleep(std::time::Duration::from_secs(3)).await;
    let why = a.pair().stop.unwrap();
    assert!(why.reason().contains("trash"), "{why:?}");
    let stops = a.notices().iter().filter(|n| n.contains("stopped")).count();
    assert_eq!(stops, 1, "{:?}", a.notices());
}

/// theca/computer#194: a message of the feed that predates a change made here,
/// read after it (a long round before it), never undoes it.
#[tokio::test(flavor = "multi_thread")]
async fn an_old_message_never_undoes_a_rename() {
    let (w, wire) = world_cut().await;
    let a = w.device_with_a_held_feed(&wire, false).await;
    a.write("x.txt", "one");
    wire.message_held().await;
    a.records("x.txt").await;
    std::fs::rename(a.path("x.txt"), a.path("y.txt")).unwrap();
    eventually("renamed on the server", || async {
        w.remote(&w.library).await.contains_key("y.txt")
    })
    .await;
    w.let_one_through(&wire, &a).await;
    assert_eq!(a.read("y.txt").await.as_deref(), Some("one"));
    assert!(!a.has("x.txt").await, "the old name came back");
}

/// The same for an edit: the old content never comes back.
#[tokio::test(flavor = "multi_thread")]
async fn an_old_message_never_undoes_an_edit() {
    let (w, wire) = world_cut().await;
    let a = w.device_with_a_held_feed(&wire, false).await;
    a.write("x.txt", "one");
    wire.message_held().await;
    a.records("x.txt").await;
    a.write("x.txt", "two two");
    eventually("edited on the server", || async {
        w.remote(&w.library).await["x.txt"].as_deref() == Some(b"two two")
    })
    .await;
    w.let_one_through(&wire, &a).await;
    assert_eq!(a.read("x.txt").await.as_deref(), Some("two two"));
}

/// A file protected here still takes what another device did to it: the
/// message that says so differs from what was left, and the server is asked.
#[tokio::test(flavor = "multi_thread")]
async fn another_device_s_change_of_a_protected_file_arrives() {
    let (w, wire) = world_cut().await;
    w.upload(&w.library, "keep.txt", b"k").await;
    let a = w.device("a").await;
    a.arrives("keep.txt").await;
    wire.hold_feed
        .store(true, std::sync::atomic::Ordering::SeqCst);
    a.write("x.txt", "one");
    wire.message_held().await;
    a.records("x.txt").await;
    let entries = a.state().entries(a.pair().id).unwrap();
    let e = entries.iter().find(|e| e.name == "x.txt").unwrap();
    theca_client::upload(
        &w.admin,
        &theca_client::MemorySource(b"theirs".to_vec()),
        theca_client::Target::Version {
            library: w.library.id,
            file: e.node,
            base: e.version,
        },
        &theca_client::UploadOptions::default(),
        |_| {},
        &theca_client::Cancel::default(),
    )
    .await
    .unwrap();
    wire.hold_feed
        .store(false, std::sync::atomic::Ordering::SeqCst);
    eventually("their version", || async {
        a.read("x.txt").await.as_deref() == Some("theirs")
    })
    .await;
}

/// The server can't be asked about a protected node (theca/computer#194):
/// nothing is undone and no notice is written, and once it can, nothing that
/// happened meanwhile was lost.
#[tokio::test(flavor = "multi_thread")]
async fn a_check_that_fails_undoes_nothing_and_loses_nothing() {
    let (w, wire) = world_cut().await;
    let a = w.device_with_a_held_feed(&wire, false).await;
    a.write("x.txt", "one");
    wire.message_held().await;
    a.records("x.txt").await;
    let entries = a.state().entries(a.pair().id).unwrap();
    let x = entries.iter().find(|e| e.name == "x.txt").unwrap().node;
    std::fs::rename(a.path("x.txt"), a.path("y.txt")).unwrap();
    eventually("renamed on the server", || async {
        w.remote(&w.library).await.contains_key("y.txt")
    })
    .await;
    let feeds = wire.feeds.load(std::sync::atomic::Ordering::SeqCst);
    wire.refuse_node(Some(x));
    wire.permits
        .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    // Read again (or, the old state believed, the old name back).
    eventually("the feed read again", || async {
        wire.feeds.load(std::sync::atomic::Ordering::SeqCst) > feeds || a.has("x.txt").await
    })
    .await;
    assert_eq!(a.read("y.txt").await.as_deref(), Some("one"));
    assert!(!a.has("x.txt").await, "the old name came back");
    assert!(a.notices().is_empty(), "{:?}", a.notices());

    wire.refuse_node(None);
    w.upload(&w.library, "other.txt", b"o").await;
    wire.hold_feed
        .store(false, std::sync::atomic::Ordering::SeqCst);
    a.arrives("other.txt").await;
    assert!(!a.has("x.txt").await, "the old name came back");
}

/// The listing of a folder the pair doesn't know fails: no stop and no
/// notice, and the folder arrives once the feed is read again.
#[tokio::test(flavor = "multi_thread")]
async fn a_folder_whose_listing_fails_arrives_later() {
    let (w, wire) = world_cut().await;
    let a = w.device_with_a_held_feed(&wire, false).await;
    let made = w
        .admin
        .create_folders(w.library.root, &["f".into()])
        .await
        .unwrap();
    theca_client::upload(
        &w.admin,
        &theca_client::MemorySource(b"in".to_vec()),
        theca_client::Target::New {
            library: w.library.id,
            parent: made[0].id,
            name: theca_common::name::Name::new("in.txt").unwrap(),
        },
        &theca_client::UploadOptions::default(),
        |_| {},
        &theca_client::Cancel::default(),
    )
    .await
    .unwrap();
    wire.refuse_listing(Some(made[0].id));
    wire.hold_feed
        .store(false, std::sync::atomic::Ordering::SeqCst);
    eventually("the listing cut", || async {
        wire.refused.load(std::sync::atomic::Ordering::SeqCst) > 0
    })
    .await;
    wire.refuse_listing(None);
    // An engine stopped by it would say so until it is started again.
    eventually("the folder's file", || async {
        assert!(a.notices().is_empty(), "{:?}", a.notices());
        a.has("f/in.txt").await
    })
    .await;
}

/// A library added while the feed waits to be read again (theca/computer#194):
/// read from where it was announced, or its new pair would look behind for good.
#[tokio::test(flavor = "multi_thread")]
async fn a_library_added_while_the_feed_waits_goes_on() {
    let (w, wire) = world_cut().await;
    let admin = w.admin.clone();
    let two = admin.create_library(w.organization, "Two").await.unwrap();
    let a = w.device_with_a_held_feed(&wire, false).await;
    let made = w
        .admin
        .create_folders(w.library.root, &["f".into()])
        .await
        .unwrap();
    wire.refuse_listing(Some(made[0].id));
    wire.hold_feed
        .store(false, std::sync::atomic::Ordering::SeqCst);
    eventually("the listing cut", || async {
        wire.refused.load(std::sync::atomic::Ordering::SeqCst) > 0
    })
    .await;
    let folder = a.folder.with_file_name("Two");
    theca::ops::add(
        &a.state(),
        &a.account,
        &two.id.to_string(),
        Some(folder.clone()),
        false,
        theca::state::Mode::Sync,
    )
    .await
    .unwrap();
    std::fs::write(folder.join("first.txt"), "1").unwrap();
    settle(&folder.join("first.txt"));
    a.handle.wake();
    eventually("the new pair's first file", || async {
        w.remote(&two).await.contains_key("first.txt")
    })
    .await;
    wire.refuse_listing(None);
    a.arrives("f").await;
    std::fs::write(folder.join("second.txt"), "2").unwrap();
    settle(&folder.join("second.txt"));
    eventually("a file saved later", || async {
        w.remote(&two).await.contains_key("second.txt")
    })
    .await;
}

/// An answer lost halfway (theca/computer#194), a node's or a folder's
/// listing, is asked again like one that never came: nothing stops.
#[tokio::test(flavor = "multi_thread")]
async fn an_answer_cut_halfway_is_asked_again() {
    use std::sync::atomic::Ordering::SeqCst;
    let (w, wire) = world_cut().await;
    let a = w.device_with_a_held_feed(&wire, false).await;
    wire.halve.store(true, SeqCst);

    // A folder's listing.
    let made = w
        .admin
        .create_folders(w.library.root, &["f".into()])
        .await
        .unwrap();
    wire.refuse_listing(Some(made[0].id));
    wire.permits.fetch_add(1, SeqCst);
    eventually("the listing cut", || async {
        wire.refused.load(SeqCst) > 0
    })
    .await;
    wire.refuse_listing(None);
    wire.hold_feed.store(false, SeqCst);
    eventually("the folder", || async {
        assert!(a.notices().is_empty(), "{:?}", a.notices());
        a.has("f").await
    })
    .await;

    // The question about a protected node.
    wire.arrived.store(0, SeqCst);
    wire.hold_feed.store(true, SeqCst);
    a.write("x.txt", "one");
    wire.message_held().await;
    a.records("x.txt").await;
    let entries = a.state().entries(a.pair().id).unwrap();
    let x = entries.iter().find(|e| e.name == "x.txt").unwrap().node;
    std::fs::rename(a.path("x.txt"), a.path("y.txt")).unwrap();
    eventually("renamed on the server", || async {
        w.remote(&w.library).await.contains_key("y.txt")
    })
    .await;
    let cuts = wire.refused.load(SeqCst);
    wire.refuse_node(Some(x));
    wire.permits.fetch_add(1, SeqCst);
    eventually("the answer cut", || async {
        wire.refused.load(SeqCst) > cuts
    })
    .await;
    wire.refuse_node(None);
    wire.hold_feed.store(false, SeqCst);
    w.upload(&w.library, "other.txt", b"o").await;
    eventually("another's file", || async {
        assert!(a.notices().is_empty(), "{:?}", a.notices());
        a.has("other.txt").await
    })
    .await;
}

/// A question that keeps failing holds the pair back, so it is said after a
/// few tries, until the message is read (theca/computer#194).
#[tokio::test(flavor = "multi_thread")]
async fn a_check_that_keeps_failing_is_said() {
    use std::sync::atomic::Ordering::SeqCst;
    let (w, wire) = world_cut().await;
    let a = w.device_with_a_held_feed(&wire, false).await;
    let made = w
        .admin
        .create_folders(w.library.root, &["f".into()])
        .await
        .unwrap();
    wire.refuse_listing(Some(made[0].id));
    wire.hold_feed.store(false, SeqCst);
    // Three tries, `RETRY` apart.
    eventually_within(60, "said", || async {
        a.notices().iter().any(|n| n.contains("couldn't be read"))
    })
    .await;
    assert!(wire.refused.load(SeqCst) >= 3, "said too soon");
    wire.refuse_listing(None);
    a.arrives("f").await;
    eventually("no longer said", || async { a.notices().is_empty() }).await;
}
