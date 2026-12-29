//! macOS's drive, the app's side, on every OS: the extension's calls
//! (`protocol::Request`) answered as the socket answers them, against the
//! real server. A drive's entries come from the feed (here a listing,
//! applied as a macOS drive's round is).

mod common;

use std::collections::BTreeSet;
use std::sync::Arc;

use common::*;
use theca::drive::preread::{folders_below, paths_below};
use theca::drive::provider::{Provider, apply_remote, domain_of, item_id, kept_files, still_kept};
use theca_common::api;
use theca_fileprovider::protocol::{Item, ROOT, Reply, Request};

fn names(items: &[Item]) -> BTreeSet<String> {
    items.iter().map(|i| i.name.clone()).collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn the_app_answers_the_extension() {
    let w = world().await;
    let s = w.device("sync").await;
    s.write("a.txt", "hello");
    s.write("d/b.txt", "inside");
    w.converge(&[&s]).await;

    // A Mac's drive: no engine of its own here, its entries from a listing.
    let (dir, state_path, account) = w.logged_in("mac").await;
    let state = Arc::new(theca::state::State::open(&state_path).unwrap());
    let provider = Provider::default();
    let domain = domain_of(&state).unwrap().id;
    let (pair, uuid) = drive_of(
        &w,
        &state,
        &account,
        &w.library,
        dir.path().join("Docs"),
        &provider,
    )
    .await;
    let ask = |r: Request| provider.answer(r);

    // The domain's root lists the drives, each a folder named as its own.
    let Reply::Items { items: drives, .. } = ask(Request::List {
        domain: domain.clone(),
        container: ROOT.into(),
        page: None,
        limit: None,
    })
    .await
    else {
        panic!("no drives listed");
    };
    assert_eq!(drives.len(), 1);
    let drive = drives[0].clone();
    assert_eq!(drive.id, item_id(uuid, None));
    assert_eq!(drive.name, pair.path.file_name().unwrap().to_string_lossy());
    assert!(drive.folder && drive.fixed && drive.parent == ROOT);
    let Reply::Items { items: root, .. } = ask(Request::List {
        domain: domain.clone(),
        container: drive.id.clone(),
        page: None,
        limit: None,
    })
    .await
    else {
        panic!("no listing");
    };
    assert_eq!(names(&root), ["a.txt", "d"].map(String::from).into());
    assert!(
        root.iter()
            .all(|i| !i.fixed && i.id.starts_with(&format!("{uuid}/")))
    );
    let a = root.iter().find(|i| i.name == "a.txt").unwrap().clone();
    let folder = root.iter().find(|i| i.name == "d").unwrap().clone();
    assert!(!a.folder && a.size == 5 && folder.folder);
    // The system's first changes: the drive and all it holds.
    let (updated, _, anchor) = changes(&provider, &domain, "", 200).await;
    assert_eq!(updated.len(), 4, "{updated:?}");

    // Finder's Always Keep on This Mac on a folder: kept itself, what is below kept;
    // the drive itself, or an item not in the library, refused, and then
    // nothing is kept.
    let keep = |ids: Vec<String>, kept: bool| {
        let domain = domain.clone();
        if kept {
            ask(Request::Keep { domain, ids })
        } else {
            ask(Request::Free { domain, ids })
        }
    };
    let listed = |container: String| {
        let ask = &ask;
        let domain = domain.clone();
        async move {
            match ask(list_all(domain, container)).await {
                Reply::Items { items, .. } => items,
                other => panic!("no listing: {other:?}"),
            }
        }
    };
    for (refused, why) in [
        (drive.id.clone(), "not the drive itself"),
        (ROOT.to_owned(), "no item"),
        (uuid::Uuid::now_v7().to_string(), "no item"),
    ] {
        let reply = keep(vec![a.id.clone(), refused.clone()], true).await;
        assert!(
            matches!(&reply, Reply::Error { message, .. } if message.contains(why)),
            "{refused}: {reply:?}"
        );
    }
    assert!(
        listed(drive.id.clone())
            .await
            .iter()
            .all(|i| !i.kept && !i.kept_itself)
    );
    assert_eq!(keep(vec![folder.id.clone()], true).await, Reply::Done);
    let shown = listed(drive.id.clone()).await;
    let d = shown.iter().find(|i| i.name == "d").unwrap();
    assert!(d.kept && d.kept_itself, "{d:?}");
    assert!(shown.iter().any(|i| i.name == "a.txt" && !i.kept));
    let below = listed(folder.id.clone()).await;
    assert!(below[0].kept && !below[0].kept_itself, "{below:?}");
    let Reply::Changes { updated, .. } = ask(Request::Changes {
        domain: domain.clone(),
        anchor: anchor.clone(),
        limit: None,
    })
    .await
    else {
        panic!("no changes");
    };
    assert_eq!(names(&updated), ["d".to_owned()].into());
    // What the engine downloads then: the kept folder's file, by its path in
    // the drive; not once freed.
    let b: uuid::Uuid = below[0].id.split_once('/').unwrap().1.parse().unwrap();
    assert_eq!(
        kept_files(&state, &pair).unwrap(),
        [(b, pair.path.join("d").join("b.txt"))]
    );
    assert!(still_kept(&state, &pair, b).unwrap());
    assert_eq!(keep(vec![folder.id.clone()], false).await, Reply::Done);
    assert!(kept_files(&state, &pair).unwrap().is_empty());
    assert!(!still_kept(&state, &pair, b).unwrap());
    assert!(listed(folder.id.clone()).await.iter().all(|i| !i.kept));

    // Fetched into the file the extension names.
    let dir = tempfile::tempdir().unwrap();
    let into = dir.path().join("a.fetched");
    let fetched = ask(Request::Fetch {
        domain: domain.clone(),
        id: a.id.clone(),
        into: into.clone(),
    })
    .await;
    assert!(matches!(fetched, Reply::Item(_)), "{fetched:?}");
    assert_eq!(std::fs::read_to_string(&into).unwrap(), "hello");

    // Made, edited, renamed, deleted on the Mac: on the server.
    let made = dir.path().join("new.txt");
    std::fs::write(&made, "made on a Mac").unwrap();
    let created = ask(Request::Create {
        domain: domain.clone(),
        parent: drive.id.clone(),
        name: "new.txt".into(),
        folder: false,
        contents: Some(made),
    })
    .await;
    let Reply::Item(new) = created else {
        panic!("not created: {created:?}");
    };
    let edit = dir.path().join("a.edited");
    std::fs::write(&edit, "hello, edited").unwrap();
    let modified = ask(Request::Modify {
        domain: domain.clone(),
        id: a.id.clone(),
        base: Some(a.version.clone()),
        name: None,
        parent: None,
        contents: Some(edit),
        used: None,
    })
    .await;
    assert!(matches!(modified, Reply::Item(_)), "{modified:?}");
    let Reply::Items { items: inside, .. } = ask(Request::List {
        domain: domain.clone(),
        container: folder.id.clone(),
        page: None,
        limit: None,
    })
    .await
    else {
        panic!("no listing");
    };
    let b = inside[0].clone();
    let renamed = ask(Request::Modify {
        domain: domain.clone(),
        id: b.id.clone(),
        base: None,
        name: Some("c.txt".into()),
        parent: Some(drive.id.clone()),
        contents: None,
        used: Some(1_800_000_000),
    })
    .await;
    assert!(
        matches!(&renamed, Reply::Item(i) if i.name == "c.txt" && i.parent == drive.id),
        "{renamed:?}"
    );
    let deleted = ask(Request::Delete {
        domain: domain.clone(),
        id: new.id.clone(),
    })
    .await;
    assert_eq!(deleted, Reply::Done);
    eventually("the Mac's changes on the server", || async {
        read(&s.path("a.txt")) == "hello, edited"
            && read(&s.path("c.txt")) == "inside"
            && !s.path("d/b.txt").exists()
            && !s.path("new.txt").exists()
    })
    .await;

    // What changed past the first anchor, as the system asks.
    let Reply::Changes {
        updated,
        deleted,
        anchor: now,
        ..
    } = ask(Request::Changes {
        domain: domain.clone(),
        anchor: anchor.clone(),
        limit: None,
    })
    .await
    else {
        panic!("no changes");
    };
    assert_ne!(now, anchor);
    assert_eq!(
        names(&updated),
        ["a.txt", "c.txt", "d"].map(String::from).into()
    );
    assert_eq!(deleted, [new.id]);
}

fn list_all(domain: String, container: String) -> Request {
    Request::List {
        domain,
        container,
        page: None,
        limit: None,
    }
}

/// The changes past `anchor` asked `limit` at a time until no more follow, as
/// the system asks: what was updated and deleted, and the last anchor. No page
/// is over its limit, and no anchor over the system's 500 bytes.
async fn changes(
    provider: &Provider,
    domain: &str,
    anchor: &str,
    limit: usize,
) -> (Vec<Item>, Vec<String>, String) {
    let mut anchor = anchor.to_owned();
    let (mut updated, mut deleted) = (Vec::new(), Vec::new());
    loop {
        let reply = provider
            .answer(Request::Changes {
                domain: domain.to_owned(),
                anchor: anchor.clone(),
                limit: Some(limit),
            })
            .await;
        let Reply::Changes {
            updated: u,
            deleted: d,
            anchor: next,
            more,
        } = reply
        else {
            panic!("no changes: {reply:?}");
        };
        assert!(u.len() + d.len() <= limit, "{u:?} {d:?}");
        assert!(next.len() <= 500, "{next}");
        assert!(!more || next != anchor, "no progress past {anchor}");
        updated.extend(u);
        deleted.extend(d);
        anchor = next;
        if !more {
            return (updated, deleted, anchor);
        }
    }
}

/// A folder listed `limit` at a time: its items, and how many pages.
async fn listing(
    provider: &Provider,
    domain: &str,
    container: &str,
    limit: usize,
) -> (Vec<Item>, usize) {
    let (mut page, mut items, mut pages) = (None, Vec::new(), 0);
    loop {
        let reply = provider
            .answer(Request::List {
                domain: domain.to_owned(),
                container: container.to_owned(),
                page: page.clone(),
                limit: Some(limit),
            })
            .await;
        let Reply::Items { items: some, next } = reply else {
            panic!("no listing: {reply:?}");
        };
        assert!(some.len() <= limit, "{some:?}");
        items.extend(some);
        pages += 1;
        match next {
            Some(next) => page = Some(next),
            None => return (items, pages),
        }
    }
}

/// A Mac's drives handed to the system a page at a time (theca/computer#200):
/// changes and listings, everything once; what changes or goes between two
/// pages isn't lost; a deleted folder larger than a page is all reported.
#[tokio::test(flavor = "multi_thread")]
async fn a_drive_is_handed_over_in_pages() {
    let w = world().await;
    let s = w.device("sync").await;
    for n in 0..5 {
        s.write(&format!("d/{n}.txt"), "inside");
    }
    s.write("a.txt", "a");
    s.write("b.txt", "b");
    w.converge(&[&s]).await;

    let (dir, state_path, account) = w.logged_in("pages").await;
    let state = Arc::new(theca::state::State::open(&state_path).unwrap());
    let provider = Provider::default();
    let domain = domain_of(&state).unwrap().id;
    let (pair, uuid) = drive_of(
        &w,
        &state,
        &account,
        &w.library,
        dir.path().join("Docs"),
        &provider,
    )
    .await;
    let drive = item_id(uuid, None);

    // The drive's folder, d, its five, and two files.
    let (updated, deleted, anchor) = changes(&provider, &domain, "", 3).await;
    assert_eq!(updated.len(), 9, "{updated:?}");
    let ids: BTreeSet<&str> = updated.iter().map(|i| i.id.as_str()).collect();
    assert_eq!(ids.len(), 9, "once each: {updated:?}");
    assert!(ids.contains(drive.as_str()));
    assert!(deleted.is_empty(), "{deleted:?}");
    assert_eq!(
        changes(&provider, &domain, &anchor, 3).await,
        (Vec::new(), Vec::new(), anchor.clone())
    );

    let (top, pages) = listing(&provider, &domain, &drive, 2).await;
    assert_eq!(pages, 2);
    assert_eq!(
        names(&top),
        ["a.txt", "b.txt", "d"].map(String::from).into()
    );
    let folder = top.iter().find(|i| i.name == "d").unwrap().id.clone();
    let (inside, pages) = listing(&provider, &domain, &folder, 2).await;
    assert_eq!((inside.len(), names(&inside).len(), pages), (5, 5, 3));

    // Two new files, then changed between the first page and the next: one
    // renamed comes again, one deleted is reported.
    let make = |name: &str| {
        provider.answer(Request::Create {
            domain: domain.clone(),
            parent: drive.clone(),
            name: name.into(),
            folder: true,
            contents: None,
        })
    };
    let (Reply::Item(one), Reply::Item(two)) = (make("one").await, make("two").await) else {
        panic!("not made");
    };
    let reply = provider
        .answer(Request::Changes {
            domain: domain.clone(),
            anchor: anchor.clone(),
            limit: Some(1),
        })
        .await;
    let Reply::Changes {
        updated,
        anchor: between,
        more: true,
        ..
    } = reply
    else {
        panic!("no first page: {reply:?}");
    };
    assert_eq!(updated[0].id, one.id);
    let renamed = provider
        .answer(Request::Modify {
            domain: domain.clone(),
            id: one.id.clone(),
            base: None,
            name: Some("renamed".into()),
            parent: None,
            contents: None,
            used: None,
        })
        .await;
    assert!(matches!(renamed, Reply::Item(_)), "{renamed:?}");
    let gone = provider
        .answer(Request::Delete {
            domain: domain.clone(),
            id: two.id.clone(),
        })
        .await;
    assert_eq!(gone, Reply::Done);
    let (updated, deleted, anchor) = changes(&provider, &domain, &between, 1).await;
    assert_eq!(names(&updated), ["renamed".to_owned()].into());
    assert_eq!(deleted, [two.id]);

    // The folder deleted, larger than a page: all of it reported, over pages,
    // every row of one number.
    let gone = provider
        .answer(Request::Delete {
            domain: domain.clone(),
            id: folder.clone(),
        })
        .await;
    assert_eq!(gone, Reply::Done);
    let (updated, deleted, anchor) = changes(&provider, &domain, &anchor, 2).await;
    assert!(updated.is_empty(), "{updated:?}");
    let expected: BTreeSet<String> = inside
        .iter()
        .map(|i| i.id.clone())
        .chain([folder])
        .collect();
    assert_eq!(deleted.into_iter().collect::<BTreeSet<_>>(), expected);

    // An old anchor, naming a drive that is none anymore: everything again,
    // and that one said gone.
    let old = uuid::Uuid::now_v7();
    let (updated, deleted, _) =
        changes(&provider, &domain, &format!("{uuid}:9,{old}:4"), 200).await;
    assert_eq!(updated.len(), 4, "the drive and what is left: {updated:?}");
    assert!(deleted.contains(&item_id(old, None)), "{deleted:?}");
    assert!(!deleted.contains(&drive), "{deleted:?}");

    // Not served anymore (signed out): what the state has of it still comes,
    // as long as this process serves a drive; with none, it says so.
    let other = w
        .admin
        .create_library(w.organization, "Other")
        .await
        .unwrap();
    w.upload(&other, "o.txt", b"other").await;
    let (_, other_uuid) = drive_of(
        &w,
        &state,
        &account,
        &other,
        dir.path().join("Other"),
        &provider,
    )
    .await;
    let (.., anchor) = changes(&provider, &domain, &anchor, 200).await;
    provider.forget(uuid);
    let mut entry = state.entries(pair.id).unwrap()[0].clone();
    entry.name = "while-away".into();
    state.stamp(pair.id, &entry).unwrap();
    let (updated, ..) = changes(&provider, &domain, &anchor, 200).await;
    assert_eq!(names(&updated), ["while-away".to_owned()].into());
    provider.forget(other_uuid);
    for request in [
        Request::Anchor {
            domain: domain.clone(),
        },
        Request::Changes {
            domain: domain.clone(),
            anchor: anchor.clone(),
            limit: None,
        },
    ] {
        let reply = provider.answer(request).await;
        assert!(
            matches!(
                &reply,
                Reply::Error {
                    code: theca_fileprovider::protocol::Code::ServerUnreachable,
                    ..
                }
            ),
            "{reply:?}"
        );
    }
}

/// More drives than an anchor naming each could hold (the system takes 500
/// bytes, eleven of them): every one still receives its changes, and the
/// drives folder itself comes in pages.
#[tokio::test(flavor = "multi_thread")]
async fn thirty_drives_each_receive_their_changes() {
    const DRIVES: usize = 30;
    let w = world().await;
    let (dir, state_path, account) = w.logged_in("many").await;
    let state = Arc::new(theca::state::State::open(&state_path).unwrap());
    let provider = Provider::default();
    let domain = domain_of(&state).unwrap().id;
    let mut drives = Vec::new();
    for n in 0..DRIVES {
        let library = w
            .admin
            .create_library(w.organization, &format!("Lib{n:02}"))
            .await
            .unwrap();
        w.upload(&library, "f.txt", b"x").await;
        let path = dir.path().join(&library.name);
        drives.push(drive_of(&w, &state, &account, &library, path, &provider).await);
    }
    let (items, pages) = listing(&provider, &domain, ROOT, 7).await;
    assert_eq!(
        (items.len(), names(&items).len(), pages),
        (DRIVES, DRIVES, 5)
    );
    let (updated, _, anchor) = changes(&provider, &domain, "", 7).await;
    assert_eq!(updated.len(), 2 * DRIVES, "each drive's folder and file");

    for (n, (_, uuid)) in drives.iter().enumerate() {
        let reply = provider
            .answer(Request::Create {
                domain: domain.clone(),
                parent: item_id(*uuid, None),
                name: format!("in{n:02}"),
                folder: true,
                contents: None,
            })
            .await;
        assert!(matches!(reply, Reply::Item(_)), "{reply:?}");
    }
    let (updated, ..) = changes(&provider, &domain, &anchor, 7).await;
    assert_eq!(
        names(&updated),
        (0..DRIVES).map(|n| format!("in{n:02}")).collect()
    );
}

/// An extension still running from before the update names no page nor limit;
/// and a limit no process of ours would give is no more than a large one.
#[tokio::test(flavor = "multi_thread")]
async fn a_request_without_pages_is_answered() {
    const ITEMS: usize = 201;
    let w = world().await;
    let names: Vec<String> = (0..ITEMS).map(|n| format!("{n:03}")).collect();
    w.admin
        .create_folders(w.library.root, &names)
        .await
        .unwrap();
    let (dir, state_path, account) = w.logged_in("old").await;
    let state = Arc::new(theca::state::State::open(&state_path).unwrap());
    let provider = Provider::default();
    let domain = domain_of(&state).unwrap().id;
    let (_pair, uuid) = drive_of(
        &w,
        &state,
        &account,
        &w.library,
        dir.path().join("Docs"),
        &provider,
    )
    .await;

    for limit in [None, Some(usize::MAX)] {
        let reply = provider
            .answer(Request::List {
                domain: domain.clone(),
                container: item_id(uuid, None),
                page: None,
                limit,
            })
            .await;
        let Reply::Items { items, next: None } = reply else {
            panic!("{limit:?}: not listed whole: {reply:?}");
        };
        assert_eq!(items.len(), ITEMS, "{limit:?}");
    }
    let reply = provider
        .answer(Request::Changes {
            domain,
            anchor: String::new(),
            limit: None,
        })
        .await;
    let Reply::Changes {
        updated,
        more: true,
        ..
    } = reply
    else {
        panic!("no first page: {reply:?}");
    };
    assert_eq!(updated.len(), 200);
}

/// An anchor just past what this state gave (a state put back) expires, even
/// when a drive still to be shown would take the numbers up to it.
#[tokio::test(flavor = "multi_thread")]
async fn an_anchor_past_the_state_expires_before_a_drive_is_shown() {
    let w = world().await;
    w.upload(&w.library, "a.txt", b"a").await;
    let (dir, state_path, account) = w.logged_in("lost").await;
    let state = Arc::new(theca::state::State::open(&state_path).unwrap());
    let provider = Provider::default();
    let domain = domain_of(&state).unwrap().id;
    drive_of(
        &w,
        &state,
        &account,
        &w.library,
        dir.path().join("Docs"),
        &provider,
    )
    .await;

    let past = state.drive_counter().unwrap() + 1;
    let reply = provider
        .answer(Request::Changes {
            domain,
            anchor: format!("2:{past}"),
            limit: None,
        })
        .await;
    assert!(
        matches!(
            &reply,
            Reply::Error {
                code: theca_fileprovider::protocol::Code::SyncAnchorExpired,
                ..
            }
        ),
        "{reply:?}"
    );
}

fn read(path: &std::path::Path) -> String {
    std::fs::read_to_string(path).unwrap_or_default()
}

/// A Mac's drive of the state, its entries from a listing (as a macOS drive's
/// round applies them), served by `provider`: its pair and UUID.
async fn drive_of(
    w: &World,
    state: &Arc<theca::state::State>,
    account: &theca::state::Account,
    library: &api::Library,
    path: std::path::PathBuf,
    provider: &Provider,
) -> (theca::state::Pair, uuid::Uuid) {
    let client = theca::ops::client(account).unwrap();
    let listed = theca::engine::tree(&client, library.root).await.unwrap();
    let mut pair = theca::state::Pair {
        id: 0,
        account: account.id,
        library: library.id,
        root: library.root,
        library_name: library.name.clone(),
        path,
        root_file_id: None,
        position: None,
        position_event: None,
        paused: false,
        stop: None,
        writable: true,
        activity: String::new(),
        error: None,
        synced_at: None,
        mode: theca::state::Mode::Drive,
    };
    pair.id = state.add_pair(&pair).unwrap();
    state
        .record_remote(pair.id, &listed, Some(api::Position::Seq(1)))
        .unwrap();
    assert!(apply_remote(state, &pair).unwrap());
    let uuid = state.pair_uuid(pair.id).unwrap().unwrap();
    provider.serve(&pair, uuid, client, state.clone(), Default::default(), true);
    let _ = w;
    (pair, uuid)
}

/// Two drives in one domain (theca/computer#94): the same library under two
/// accounts, each its own folder of the drives folder, its items' identifiers
/// its own; the drives folder and a drive's folder take no keep, free,
/// rename nor delete; an item doesn't leave its drive; a drive added after the
/// anchor comes whole, one removed leaves its folder deleted; a drive paused
/// still lists but fetches nothing.
#[tokio::test(flavor = "multi_thread")]
async fn two_drives_are_folders_of_one_domain() {
    let w = world().await;
    let notes = w
        .admin
        .create_library(w.organization, "Notes")
        .await
        .unwrap();
    w.upload(&notes, "n.txt", b"notes").await;
    let (dir, state_path, first) = w.logged_in("provider").await;
    let state = Arc::new(theca::state::State::open(&state_path).unwrap());
    let second = w
        .second_account(&state, dir.path(), "two@test.theca", &notes)
        .await;
    let provider = Provider::default();
    let domain = domain_of(&state).unwrap().id;
    let ask = |r: Request| provider.answer(r);
    let (one, one_id) = drive_of(
        &w,
        &state,
        &first,
        &notes,
        dir.path().join("Notes"),
        &provider,
    )
    .await;
    // The first changes the system asks for bring the drive's folder, past
    // any anchor it got before (a system that doesn't list the domain gets
    // the drive that way).
    let first_anchor = match ask(Request::Anchor {
        domain: domain.clone(),
    })
    .await
    {
        Reply::Anchor { anchor } => anchor,
        other => panic!("no anchor: {other:?}"),
    };
    let Reply::Changes { updated, .. } = ask(Request::Changes {
        domain: domain.clone(),
        anchor: first_anchor,
        limit: None,
    })
    .await
    else {
        panic!("no changes");
    };
    assert!(names(&updated).contains("Notes"), "{:?}", names(&updated));
    let anchor_with_one = match ask(Request::Anchor {
        domain: domain.clone(),
    })
    .await
    {
        Reply::Anchor { anchor } => anchor,
        other => panic!("no anchor: {other:?}"),
    };
    // A second drive, after the anchor: whole, with its folder.
    let (two, two_id) = drive_of(
        &w,
        &state,
        &second,
        &notes,
        dir.path().join("Acme - Notes"),
        &provider,
    )
    .await;
    assert_ne!(one_id, two_id);
    let Reply::Items { items: drives, .. } = ask(Request::List {
        domain: domain.clone(),
        container: ROOT.into(),
        page: None,
        limit: None,
    })
    .await
    else {
        panic!("no drives");
    };
    assert_eq!(
        names(&drives),
        ["Notes", "Acme - Notes"].map(String::from).into()
    );
    let Reply::Changes {
        updated, deleted, ..
    } = ask(Request::Changes {
        domain: domain.clone(),
        anchor: anchor_with_one.clone(),
        limit: None,
    })
    .await
    else {
        panic!("no changes");
    };
    assert_eq!(
        names(&updated),
        ["Acme - Notes", "n.txt"].map(String::from).into()
    );
    assert!(deleted.is_empty(), "{deleted:?}");
    // The system touching a drive's folder (no change) is told it is as it is.
    let touched = ask(Request::Modify {
        domain: domain.clone(),
        id: format!("{one_id}/"),
        base: None,
        name: None,
        parent: None,
        contents: None,
        used: None,
    })
    .await;
    assert!(
        matches!(&touched, Reply::Item(item) if item.id == format!("{one_id}/")),
        "{touched:?}"
    );
    // The same node in both: each answers its own.
    let node = state.entries(one.id).unwrap()[0].node;
    for (id, pair) in [(one_id, &one), (two_id, &two)] {
        let reply = ask(Request::Item {
            domain: domain.clone(),
            id: item_id(id, Some(node)),
        })
        .await;
        assert!(
            matches!(&reply, Reply::Item(i) if i.id == item_id(id, Some(node)) && i.name == "n.txt"),
            "{} {reply:?}",
            pair.library_name
        );
    }

    // What isn't Theca's to do: nothing is made at the top; a drive isn't
    // renamed, moved, deleted nor kept; an item doesn't leave its drive.
    let refused = |reply: Reply| matches!(reply, Reply::Error { .. });
    assert!(refused(
        ask(Request::Create {
            domain: domain.clone(),
            parent: ROOT.into(),
            name: "x".into(),
            folder: true,
            contents: None,
        })
        .await
    ));
    for call in [
        Request::Modify {
            domain: domain.clone(),
            id: item_id(one_id, None),
            base: None,
            name: Some("renamed".into()),
            parent: None,
            contents: None,
            used: None,
        },
        Request::Delete {
            domain: domain.clone(),
            id: item_id(one_id, None),
        },
        Request::Keep {
            domain: domain.clone(),
            ids: vec![item_id(one_id, None)],
        },
        Request::Free {
            domain: domain.clone(),
            ids: vec![item_id(one_id, None)],
        },
        Request::Modify {
            domain: domain.clone(),
            id: item_id(one_id, Some(node)),
            base: None,
            name: None,
            parent: Some(item_id(two_id, None)),
            contents: None,
            used: None,
        },
        Request::Keep {
            domain: domain.clone(),
            ids: vec![item_id(one_id, Some(node)), item_id(two_id, Some(node))],
        },
    ] {
        let reply = ask(call.clone()).await;
        assert!(refused(reply.clone()), "{call:?} -> {reply:?}");
    }

    // A drive paused still lists, and fetches nothing.
    provider.serve(
        &one,
        one_id,
        theca::ops::client(&first).unwrap(),
        state.clone(),
        Default::default(),
        false,
    );
    let listed = ask(Request::List {
        domain: domain.clone(),
        container: item_id(one_id, None),
        page: None,
        limit: None,
    })
    .await;
    assert!(
        matches!(&listed, Reply::Items { items, .. } if items.len() == 1),
        "{listed:?}"
    );
    let into = dir.path().join("n.fetched");
    let fetched = ask(Request::Fetch {
        domain: domain.clone(),
        id: item_id(one_id, Some(node)),
        into: into.clone(),
    })
    .await;
    assert!(
        matches!(
            &fetched,
            Reply::Error {
                code: theca_fileprovider::protocol::Code::ServerUnreachable,
                ..
            }
        ),
        "{fetched:?}"
    );
    assert!(!into.exists());

    // A drive removed (no longer listed): its folder reported deleted.
    let Reply::Anchor { anchor: both } = ask(Request::Anchor {
        domain: domain.clone(),
    })
    .await
    else {
        panic!("no anchor");
    };
    // Not listed any more by this process, but still a drive of the state (its
    // account signed out, its engine not started yet): nothing is deleted.
    provider.forget(two_id);
    let Reply::Changes { deleted, .. } = ask(Request::Changes {
        domain: domain.clone(),
        anchor: both.clone(),
        limit: None,
    })
    .await
    else {
        panic!("no changes");
    };
    assert!(deleted.is_empty(), "{deleted:?}");
    // Out of the state: its folder is gone.
    state.remove_pair(&two).unwrap();
    let Reply::Changes { deleted, .. } = ask(Request::Changes {
        domain: domain.clone(),
        anchor: both.clone(),
        limit: None,
    })
    .await
    else {
        panic!("no changes");
    };
    assert_eq!(deleted, [item_id(two_id, None)]);
    // What the system still asks of it: no such item (so it drops it), not
    // "unreachable" (which it asks again for ever).
    let asked = ask(Request::Item {
        domain: domain.clone(),
        id: item_id(two_id, None),
    })
    .await;
    assert!(
        matches!(
            &asked,
            Reply::Error {
                code: theca_fileprovider::protocol::Code::NoSuchItem,
                ..
            }
        ),
        "{asked:?}"
    );

    // An anchor this app never gave, or from past this state's: the system
    // lists again.
    for anchor in ["nonsense".to_owned(), "2:999999".to_owned()] {
        let reply = ask(Request::Changes {
            domain: domain.clone(),
            anchor,
            limit: None,
        })
        .await;
        assert!(
            matches!(
                &reply,
                Reply::Error {
                    code: theca_fileprovider::protocol::Code::SyncAnchorExpired,
                    ..
                }
            ),
            "{reply:?}"
        );
    }

    // Out of the state while this process still lists it (its engine hasn't
    // looked yet): its folder is gone, and the call goes through (it failed,
    // and the system never heard of the removal).
    state.remove_pair(&one).unwrap();
    let (_, deleted, _) = changes(&provider, &domain, &both, 200).await;
    assert_eq!(deleted, [item_id(two_id, None), item_id(one_id, None)]);
}

/// The folders to read ahead below a folder (theca/computer#124): breadth
/// first, folders only, as deep as asked and no more than the cap, each with
/// its names from the folder.
#[tokio::test(flavor = "multi_thread")]
async fn the_folders_to_read_ahead_are_found_breadth_first() {
    let w = world().await;
    let s = w.device("sync").await;
    s.write("a/b/c/d/e/f.txt", "deep");
    s.write("a/b2/c2.txt", "a file below a folder with no folder");
    s.write("a/x.txt", "a file");
    s.write("g/h.txt", "a folder with no folder");
    s.write("top.txt", "a file");
    w.converge(&[&s]).await;

    let d = w.device_for("mac", &w.library, false).await;
    let state = Arc::new(d.state());
    let pair = d.pair();
    let client = theca::ops::client(&d.account).unwrap();
    let listed = theca::engine::tree(&client, pair.root).await.unwrap();
    state
        .record_remote(pair.id, &listed, Some(api::Position::Seq(1)))
        .unwrap();
    assert!(apply_remote(&state, &pair).unwrap());

    let below = |depth, cap| {
        folders_below(&state, pair.id, pair.root, depth, cap)
            .unwrap()
            .into_iter()
            .map(|(_, names)| names.join("/"))
            .collect::<Vec<_>>()
    };
    // Three levels: a and g, then a's two, then b's one; d and e are deeper,
    // the files aren't folders.
    assert_eq!(below(3, 300), ["a", "g", "a/b", "a/b2", "a/b/c"]);
    assert_eq!(below(1, 300), ["a", "g"]);
    // The cap cuts the breadth first order where it falls.
    assert_eq!(below(3, 3), ["a", "g", "a/b"]);
    // From a folder: its names start there.
    let a = listed_node(&state, pair.id, pair.root, "a");
    let from_a: Vec<_> = folders_below(&state, pair.id, a, 3, 300)
        .unwrap()
        .into_iter()
        .map(|(_, names)| names.join("/"))
        .collect();
    assert_eq!(from_a, ["b", "b2", "b/c", "b/c/d"]);

    // Their paths in the drive's folder start at the listed folder's own: a
    // click into a/b reads below a/b, never below the drive's folder (found on
    // a runner, where a folder was looked for in the wrong place).
    let b = listed_node(&state, pair.id, a, "b");
    let uuid = state.pair_uuid(pair.id).unwrap().unwrap();
    let relative = |from| {
        paths_below(&state, &pair, uuid, from)
            .unwrap()
            .unwrap()
            .into_iter()
            .map(|(_, path)| {
                path.strip_prefix(&pair.path)
                    .unwrap()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(relative(b), ["a/b/c", "a/b/c/d", "a/b/c/d/e"].map(sep));
    assert_eq!(
        relative(pair.root),
        ["a", "g", "a/b", "a/b2", "a/b/c"].map(sep)
    );
    // Not below the pair's root: nothing.
    assert!(
        paths_below(&state, &pair, uuid, uuid::Uuid::now_v7())
            .unwrap()
            .is_none()
    );

    // Names the server gave that climb out of the drive's folder (`..`, an
    // absolute path) are never read: the other folders still are.
    let mut hostile = listed.clone();
    for (_, remote) in hostile.iter_mut() {
        let Some(remote) = remote else { continue };
        match remote.name.as_str() {
            "g" => remote.name = "..".into(),
            "b2" => remote.name = "/etc".into(),
            _ => {}
        }
    }
    state
        .record_remote(pair.id, &hostile, Some(api::Position::Seq(2)))
        .unwrap();
    assert!(apply_remote(&state, &pair).unwrap());
    assert_eq!(relative(pair.root), ["a", "a/b", "a/b/c"].map(sep));
}

/// A path as this OS spells it.
fn sep(path: &str) -> String {
    path.replace('/', std::path::MAIN_SEPARATOR_STR)
}

/// The node of a folder named `name` below `parent`.
fn listed_node(
    state: &theca::state::State,
    pair: i64,
    parent: uuid::Uuid,
    name: &str,
) -> uuid::Uuid {
    state
        .children(pair, parent)
        .unwrap()
        .into_iter()
        .find(|e| e.name == name)
        .unwrap()
        .node
}
