//! What a round has left to transfer (theca/computer#5): the `progress` table
//! the engine writes while a round transfers, for `theca status` and the
//! window. The proxy's budget holds a transfer partway, so each test looks at
//! a round that is running, never at a race.

mod common;

use std::sync::Mutex;
use std::sync::atomic::Ordering;

use common::*;
use theca::progress::Counts;
use theca::state::Update;

const MIB: usize = 1024 * 1024;

/// Samples of the rows, taken while a transfer ends: none may go backwards.
fn grows(samples: &[Counts]) {
    for pair in samples.windows(2) {
        assert!(
            pair[1].bytes_done >= pair[0].bytes_done && pair[1].files_done >= pair[0].files_done,
            "went backwards: {pair:?}"
        );
    }
    for c in samples {
        assert!(c.bytes_done <= c.bytes && c.files_done <= c.files, "{c:?}");
    }
}

/// Where the round said its transfers ended: the last counts the window was
/// told before it was told the round is over.
fn ended_at(updates: &mut tokio::sync::broadcast::Receiver<Update>) -> Counts {
    let mut last = None;
    loop {
        match updates.try_recv() {
            Ok(Update::Progress {
                progress: Some(counts),
                ..
            }) => last = Some(counts),
            Ok(Update::Progress { progress: None, .. }) => {
                return last.expect("the window was told where the round stood");
            }
            Ok(_) | Err(tokio::sync::broadcast::error::TryRecvError::Lagged(_)) => {}
            Err(e) => panic!("the window was never told the round is over: {e}"),
        }
    }
}

/// An upload held partway says what it holds: the planned files and bytes,
/// part of them done, and only more of them as it goes on; when the sync is
/// over the row is gone.
#[tokio::test(flavor = "multi_thread")]
async fn an_upload_says_what_is_left_while_it_runs() {
    let (w, wire) = world_cut().await;
    let mut a = w.device("a").await;
    w.converge(&[&a]).await;
    a.stop().await;
    let big = noise(32 * MIB);
    std::fs::write(a.path("big.bin"), &big).unwrap();
    settle(&a.path("big.bin"));
    a.write("small.txt", "hello");
    // A folder with nothing in it: made on the server, but no file to transfer.
    std::fs::create_dir(a.path("empty")).unwrap();
    // Most of it through, then a stall: the client counts a chunk once the
    // server has confirmed it, and sends sixteen at a time, so a smaller
    // budget would stall every one of them before any is confirmed.
    wire.budget.store(24 * MIB, Ordering::SeqCst);
    let mut updates = a.handle.updates.subscribe();
    a.restart();
    eventually("the upload went partway", || async {
        a.progress()
            .is_some_and(|c| c.bytes_done > 0 && c.bytes_done < c.bytes)
    })
    .await;
    let held = a.progress().unwrap();
    assert_eq!((held.files, held.bytes), (2, (big.len() + 5) as u64));
    assert!(held.files_done < held.files, "{held:?}");
    // Still held: the numbers don't move back.
    tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
    let later = a.progress().unwrap();
    assert!(
        later.bytes_done >= held.bytes_done,
        "{held:?} then {later:?}"
    );

    // Let it through: the row follows it to its end, then goes.
    wire.budget.store(usize::MAX, Ordering::SeqCst);
    let samples = Mutex::new(vec![held, later]);
    eventually("the round ended", || async {
        match a.progress() {
            Some(c) => {
                samples.lock().unwrap().push(c);
                false
            }
            None => true,
        }
    })
    .await;
    grows(&samples.lock().unwrap());
    // Both files were recorded, and every byte of them went through.
    let ended = ended_at(&mut updates);
    assert_eq!((ended.files_done, ended.bytes_done), (2, ended.bytes));
    w.converge(&[&a]).await;
    assert_eq!(a.progress(), None);
}

/// The same for a download: its files and bytes are the server's, its done
/// bytes what has been written.
#[tokio::test(flavor = "multi_thread")]
async fn a_download_says_what_is_left_while_it_runs() {
    let (w, wire) = world_cut().await;
    let mut a = w.device("a").await;
    w.converge(&[&a]).await;
    a.stop().await;
    let big = noise(32 * MIB);
    w.upload(&w.library, "big.bin", &big).await;
    w.upload(&w.library, "small.txt", b"hello").await;
    wire.budget.store(8 * MIB, Ordering::SeqCst);
    let mut updates = a.handle.updates.subscribe();
    a.restart();
    eventually("the download went partway", || async {
        a.progress()
            .is_some_and(|c| c.bytes_done > 0 && c.bytes_done < c.bytes)
    })
    .await;
    let held = a.progress().unwrap();
    assert_eq!((held.files, held.bytes), (2, (big.len() + 5) as u64));
    assert!(held.files_done < held.files, "{held:?}");

    wire.budget.store(usize::MAX, Ordering::SeqCst);
    let samples = Mutex::new(vec![held]);
    eventually("the round ended", || async {
        match a.progress() {
            Some(c) => {
                samples.lock().unwrap().push(c);
                false
            }
            None => true,
        }
    })
    .await;
    grows(&samples.lock().unwrap());
    let ended = ended_at(&mut updates);
    assert_eq!((ended.files_done, ended.bytes_done), (2, ended.bytes));
    w.converge(&[&a]).await;
    assert_eq!(a.progress(), None);
}

/// An account signed out while a round transfers: the engine's task for it is
/// aborted in the middle, and the row goes with it (`theca status` would say
/// "syncing" for a pair that no longer does).
#[tokio::test(flavor = "multi_thread")]
async fn a_round_aborted_mid_transfer_leaves_no_row() {
    let (w, wire) = world_cut().await;
    let mut a = w.device("a").await;
    w.converge(&[&a]).await;
    a.stop().await;
    std::fs::write(a.path("big.bin"), noise(32 * MIB)).unwrap();
    settle(&a.path("big.bin"));
    wire.budget.store(24 * MIB, Ordering::SeqCst);
    a.restart();
    eventually("the upload is held partway", || async {
        a.progress()
            .is_some_and(|c| 0 < c.bytes_done && c.bytes_done < c.bytes)
    })
    .await;
    a.state().set_signed_out(a.account.id).unwrap();
    a.handle.wake();
    eventually("the round's row is gone", || async {
        a.progress().is_none()
    })
    .await;
}

/// What an engine killed mid-transfer left in the state is not a sync that
/// runs for ever: the next engine starts with none.
#[tokio::test(flavor = "multi_thread")]
async fn a_row_an_earlier_engine_left_is_gone_when_the_next_starts() {
    let w = world().await;
    let mut a = w.device("a").await;
    w.converge(&[&a]).await;
    a.stop().await;
    a.state()
        .set_progress(
            a.pair().id,
            &Counts {
                files: 3,
                bytes: 3000,
                files_done: 1,
                bytes_done: 1000,
                started_at: 0,
            },
        )
        .unwrap();
    assert!(a.progress().is_some(), "the row is there to begin with");
    a.restart();
    // Not `converge`: the folders already match, so it may return before the
    // new engine has started.
    eventually("the new engine cleared the row", || async {
        a.progress().is_none()
    })
    .await;
}
