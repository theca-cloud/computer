//! macOS's drive end to end (sprint 16): the app's `theca` from inside an
//! installed Theca.app (`THECA_TEST_MAC_APP`, ci/mac-app.sh), its File
//! Provider extension switched on by script, a sync device on the same
//! library. Read through the drive's folder with dataless files
//! materializing (`THECA_TEST_MATERIALIZE`: a CI shell has that off). Without
//! the app it is skipped, unless `THECA_TEST_DRIVE` says it must run.
#![cfg(target_os = "macos")]

mod common;

use std::path::{Path, PathBuf};
use tokio::sync::Mutex as AsyncMutex;

/// The scenarios take turns: each switches its domain on in fileproviderd's
/// one Domains.plist and restarts it, which a second doing the same at once
/// leaves without an extension (found on GitHub's macOS run: one domain was
/// never asked a thing).
static ONE_DOMAIN_AT_A_TIME: AsyncMutex<()> = AsyncMutex::const_new(());
use std::process::{Child, Command, Output};

use common::*;
use theca::drive::provider::domain_of;
use theca::state::State;

fn app() -> Option<PathBuf> {
    let app = std::env::var_os("THECA_TEST_MAC_APP").map(PathBuf::from);
    let required = std::env::var("THECA_TEST_DRIVE").is_ok_and(|v| !v.is_empty() && v != "0");
    assert!(
        app.is_some() || !required,
        "THECA_TEST_DRIVE: no THECA_TEST_MAC_APP"
    );
    if app.is_none() {
        eprintln!("skipped: no installed Theca.app (THECA_TEST_MAC_APP)");
    }
    app
}

/// `command` run with dataless files materializing.
fn materializing(command: &[&str]) -> Output {
    let helper = std::env::var_os("THECA_TEST_MATERIALIZE").expect("THECA_TEST_MATERIALIZE");
    Command::new(helper).args(command).output().unwrap()
}

/// What a check answered when it didn't get what it looks for, once for each
/// different answer: the checks swallow errors, so `eventually` can only say
/// "never happened", and a scenario that fails on a runner says why in its
/// output (theca/computer#129).
fn say(what: &str, answer: String) {
    static SAID: std::sync::Mutex<Vec<(String, String)>> = std::sync::Mutex::new(Vec::new());
    let mut said = SAID.lock().unwrap_or_else(|e| e.into_inner());
    match said.iter_mut().find(|(w, _)| w == what) {
        Some((_, last)) if *last == answer => {}
        Some((_, last)) => {
            println!("{what}: {answer}");
            *last = answer;
        }
        None => {
            println!("{what}: {answer}");
            said.push((what.to_owned(), answer));
        }
    }
}

/// Listed but not downloaded (`SF_DATALESS`), seen without reading it.
fn dataless(path: &Path) -> Option<bool> {
    let out = materializing(&["stat", "-f", "%Xf", &path.to_string_lossy()]);
    let flags = u32::from_str_radix(String::from_utf8_lossy(&out.stdout).trim(), 16).ok();
    if flags.is_none() {
        say(
            &format!("stat of {}", path.display()),
            format!(
                "{:?}, stdout {:?}, stderr {:?}",
                out.status,
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            ),
        );
    }
    Some(flags? & 0x4000_0000 != 0)
}

/// What the file holds: "" when it can't be read, the error said once.
fn read(path: &Path) -> String {
    let out = materializing(&["cat", &path.to_string_lossy()]);
    if !out.status.success() {
        say(
            &format!("reading {}", path.display()),
            format!(
                "{:?}, stderr {:?}",
                out.status,
                String::from_utf8_lossy(&out.stderr)
            ),
        );
    }
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// `theca remove <library>` until it goes through: right after an upload or
/// a delete made in the drive it may say "try again once online" (-2005) for
/// a moment, and one try can wait 30 s itself (`caught_up`).
async fn remove_once_it_can(seconds: u64, theca_do: &dyn Fn(&[&str]) -> Output, library: &str) {
    eventually_within(seconds, &format!("{library} removed"), || async {
        let out = theca_do(&["remove", library]);
        if !out.status.success() {
            say(
                &format!("removing {library}"),
                String::from_utf8_lossy(&out.stderr).into_owned(),
            );
        }
        out.status.success()
    })
    .await;
}

/// The domain switched on as the user would in System Settings, by script:
/// its `Enabled` in fileproviderd's Domains.plist, fileproviderd restarted
/// (Experiment 3; private, and only for CI).
fn switch_on(domain: &str, theca: &Path, state: &Path) {
    let plist = PathBuf::from(std::env::var("HOME").unwrap())
        .join("Library/Application Support/FileProvider/rs.theca.computer.drive/Domains.plist");
    for _ in 0..60 {
        if plist.exists() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(500));
    }
    let key = format!("{domain}.Enabled");
    let set = || {
        Command::new("plutil")
            .args(["-replace", &key, "-bool", "YES"])
            .arg(&plist)
            .status()
            .unwrap()
    };
    // A developer's Mac may refuse the edit: switched on by hand there
    // (`ci/mac/ci.sh --drive` says so), waited for as the app sees it (only
    // the app, with its extension, can ask macOS about its drives).
    if !set().success() {
        for _ in 0..240 {
            let status = Command::new(theca)
                .arg("--state")
                .arg(state)
                .arg("status")
                .output()
                .unwrap();
            if String::from_utf8_lossy(&status.stdout).contains("a drive, switched on") {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(500));
        }
        panic!("{} not switched on, by script or by hand", plist.display());
    }
    let _ = Command::new("killall")
        .args(["-9", "fileproviderd"])
        .status();
    set();
}

/// `theca run` from inside the app, stopped when dropped.
struct Running(Child);

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// The test's drives removed from macOS when dropped, the test failed or
/// not: one left would keep its folder's name, and the next run's drive of
/// that name would be refused.
struct Removed(PathBuf, PathBuf);

impl Drop for Removed {
    fn drop(&mut self) {
        let _ = Command::new(&self.0)
            .arg("--state")
            .arg(&self.1)
            .arg("remove-drives")
            .output();
    }
}

/// A scenario's `theca`s' logs at debug level, in a folder, the last lines of
/// which are printed if the scenario fails: a failure on a runner says what
/// the app and its daemon did (theca/computer#129).
struct DebugLogs {
    dir: PathBuf,
    _own: Option<tempfile::TempDir>,
}

impl DebugLogs {
    /// Where ci/mac/ci.sh collects them (`THECA_TEST_LOGS`) if it says where,
    /// else in a folder of the scenario's own.
    fn new(theca: &Path, state: &Path) -> DebugLogs {
        match std::env::var_os("THECA_TEST_LOGS") {
            Some(dir) => DebugLogs::at(theca, state, PathBuf::from(dir), None),
            None => DebugLogs::own(theca, state),
        }
    }

    /// In a folder of the scenario's own: what a scenario counts lines of.
    fn own(theca: &Path, state: &Path) -> DebugLogs {
        let own = tempfile::tempdir().unwrap();
        DebugLogs::at(theca, state, own.path().to_owned(), Some(own))
    }

    fn at(theca: &Path, state: &Path, dir: PathBuf, own: Option<tempfile::TempDir>) -> DebugLogs {
        let set = Command::new(theca)
            .arg("--state")
            .arg(state)
            .args(["logs", "--level", "debug", "--path"])
            .arg(&dir)
            .output()
            .unwrap();
        assert!(
            set.status.success(),
            "{}",
            String::from_utf8_lossy(&set.stderr)
        );
        DebugLogs { dir, _own: own }
    }

    fn path(&self) -> &Path {
        &self.dir
    }
}

impl Drop for DebugLogs {
    fn drop(&mut self) {
        if !std::thread::panicking() {
            return;
        }
        let mut files: Vec<PathBuf> = std::fs::read_dir(&self.dir)
            .map(|d| d.flatten().map(|e| e.path()).collect())
            .unwrap_or_default();
        files.sort();
        let text: String = files
            .iter()
            .filter_map(|f| std::fs::read_to_string(f).ok())
            .collect();
        let lines: Vec<&str> = text.lines().collect();
        let from = lines.len().saturating_sub(400);
        println!(
            "--- the last {} lines of the debug logs ({}) ---\n{}",
            lines.len() - from,
            self.dir.display(),
            lines[from..].join("\n")
        );
        // The extension's side, which the app's log can't show: a failure
        // where nothing reaches the app (the drive's files gone after a
        // restart, no `List` asked) is in what the extension did.
        let home = PathBuf::from(std::env::var("HOME").unwrap_or_default());
        let group = home
            .join("Library/Group Containers")
            .join(theca_fileprovider::protocol::group());
        let extension = std::fs::read_to_string(group.join("drive.log")).unwrap_or_default();
        let lines: Vec<&str> = extension.lines().collect();
        let from = lines.len().saturating_sub(200);
        println!(
            "--- the last {} lines of the extension's drive.log ---\n{}",
            lines.len() - from,
            lines[from..].join("\n")
        );
        let mut storage: Vec<String> = std::fs::read_dir(home.join("Library/CloudStorage"))
            .map(|d| {
                d.flatten()
                    .map(|e| e.file_name().to_string_lossy().into_owned())
                    .collect()
            })
            .unwrap_or_default();
        storage.sort();
        println!("--- Library/CloudStorage: {storage:?} ---");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_mac_drive_is_the_library() {
    // This runner is a service, whose downloads are off: it reads the domain.
    theca_fileprovider::host::downloads_on_in_process();
    let _one = ONE_DOMAIN_AT_A_TIME.lock().await;
    let Some(app) = app() else {
        return;
    };
    let theca = app.join("Contents/MacOS/theca");
    let w = world().await;
    let s = w.device("sync").await;
    s.write("a.txt", "hello");
    s.write("d/b.txt", "below");
    s.write("c.txt", "third");
    w.converge(&[&s]).await;

    let (_dir, state_path, _account) = w.logged_in("mac").await;
    let _removed = Removed(theca.clone(), state_path.clone());
    // Its `theca`s' logs, collected by ci/mac/ci.sh if it says where, and
    // printed if the scenario fails.
    let _debug_logs = DebugLogs::new(&theca, &state_path);
    let added = Command::new(&theca)
        .arg("--state")
        .arg(&state_path)
        .args(["add", "Docs", "--drive"])
        .output()
        .unwrap();
    let said = String::from_utf8_lossy(&added.stdout);
    assert!(
        added.status.success(),
        "{said}{}",
        String::from_utf8_lossy(&added.stderr)
    );
    assert!(said.contains("Switch it on"), "{said}");
    let pair = State::open(&state_path).unwrap().pairs().unwrap().remove(0);
    let domain = domain_of(&State::open(&state_path).unwrap()).unwrap().id;
    switch_on(&domain, &theca, &state_path);
    let _run = Running(
        Command::new(&theca)
            .arg("--state")
            .arg(&state_path)
            .arg("run")
            .spawn()
            .unwrap(),
    );
    // Where macOS put it, as the engine records it once it is on.
    let recorded = State::open(&state_path).unwrap();
    let path = || recorded.pair(pair.id).unwrap().unwrap().path;
    // The drive's folder is in the domain once the system has listed the domain
    // (as Finder does on opening it): list it while waiting.
    eventually("the drive's folder recorded", || async {
        let path = path();
        if let Some(domain) = path.parent() {
            let _ = std::fs::read_dir(domain).map(|d| d.count());
        }
        path.is_dir()
    })
    .await;
    let folder = path();
    let a = folder.join("a.txt");
    eventually("the library in the drive's folder", || async {
        read(&a) == "hello"
    })
    .await;

    // The app and the extension meet in the app group's folder
    // (theca/computer#118), not in the extension's sandbox: the socket the
    // app made, what the extension logged and staged for that fetch.
    let group = PathBuf::from(std::env::var("HOME").unwrap())
        .join("Library/Group Containers")
        .join(theca_fileprovider::protocol::group());
    assert!(group.join("theca.sock").exists(), "{group:?}: no socket");
    assert!(group.join("drive.log").is_file(), "{group:?}: no drive.log");
    assert!(group.join("staging").is_dir(), "{group:?}: no staging");
    let logs = Command::new(&theca)
        .arg("--state")
        .arg(&state_path)
        .arg("logs")
        .output()
        .unwrap();
    let logs = String::from_utf8_lossy(&logs.stdout);
    assert!(
        logs.contains(&group.join("drive.log").to_string_lossy().into_owned()),
        "theca logs names the extension's log in the group: {logs}"
    );

    // A process that serves no drive (a sync device, here in the test's own
    // process: an engine with no drive) leaves the extension's socket to the
    // one that does: bound last, it took the socket and answered "no drive"
    // (found on a runner: the drive's folder never appeared).
    let c = folder.join("c.txt");
    assert_eq!(dataless(&c), Some(true), "c.txt not downloaded yet");
    let _bystander = w.device("bystander").await;
    eventually(
        "a file opens through the extension with a bystander",
        || async { read(&c) == "third" },
    )
    .await;

    // A folder kept: what is below it downloaded, unread (its own policy,
    // inherited); freed: dataless again.
    let b = folder.join("d/b.txt");
    eventually("a file listed, not downloaded", || async {
        dataless(&b) == Some(true)
    })
    .await;
    let theca_on = |command: &str| {
        let out = Command::new(&theca)
            .arg("--state")
            .arg(&state_path)
            .args([command, &folder.join("d").to_string_lossy()])
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "theca {command}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    theca_on("keep");
    eventually("a kept folder's file downloaded", || async {
        dataless(&b) == Some(false)
    })
    .await;
    theca_on("free");
    eventually("a freed folder's file dataless again", || async {
        dataless(&b) == Some(true)
    })
    .await;

    s.write("a.txt", "hello again");
    eventually("the server's change in the drive", || async {
        read(&a) == "hello again"
    })
    .await;

    let made = folder.join("made.txt");
    let wrote = materializing(&[
        "sh",
        "-c",
        &format!("printf 'made on a Mac' > '{}'", made.display()),
    ]);
    assert!(
        wrote.status.success(),
        "{}",
        String::from_utf8_lossy(&wrote.stderr)
    );
    eventually("a file made in the drive uploaded", || async {
        std::fs::read_to_string(s.path("made.txt")).is_ok_and(|c| c == "made on a Mac")
    })
    .await;
    let removed = materializing(&["rm", &a.to_string_lossy()]);
    assert!(
        removed.status.success(),
        "{}",
        String::from_utf8_lossy(&removed.stderr)
    );
    eventually("a delete in the drive synced", || async {
        !s.path("a.txt").exists()
    })
    .await;

    // A second library in the same entry: its own folder of the domain's.
    let photos = w
        .admin
        .create_library(w.organization, "Photos")
        .await
        .unwrap();
    w.upload(&photos, "p.txt", b"photo").await;
    let theca_do = |args: &[&str]| {
        Command::new(&theca)
            .arg("--state")
            .arg(&state_path)
            .args(args)
            .output()
            .unwrap()
    };
    let added = theca_do(&["add", "Photos", "--drive"]);
    assert!(
        added.status.success(),
        "{}",
        String::from_utf8_lossy(&added.stderr)
    );
    let photos_folder = || {
        recorded
            .pairs()
            .unwrap()
            .into_iter()
            .find(|p| p.library == photos.id)
            .map(|p| p.path)
            .unwrap_or_default()
    };
    eventually("the second drive in the same entry", || async {
        read(&photos_folder().join("p.txt")) == "photo"
    })
    .await;
    let drives_folder = folder.parent().unwrap().to_owned();
    assert_eq!(photos_folder().parent(), Some(drives_folder.as_path()));

    // A drive's folder isn't the user's to rename (what it holds is left alone).
    let renamed = materializing(&[
        "mv",
        &folder.to_string_lossy(),
        &drives_folder.join("renamed").to_string_lossy(),
    ]);
    assert!(!renamed.status.success(), "a drive's folder was renamed");
    assert!(folder.exists() && !drives_folder.join("renamed").exists());

    // One drive removed: its folder goes, the other stays readable.
    remove_once_it_can(60, &theca_do, "Docs").await;
    eventually("the first drive's folder gone", || async {
        !folder.exists()
    })
    .await;
    eventually("the other drive stays readable", || async {
        read(&photos_folder().join("p.txt")) == "photo"
    })
    .await;
    // The last one takes the domain with it (macOS names a folder for what it
    // kept even when nothing was left: the removal still succeeds).
    remove_once_it_can(60, &theca_do, "Photos").await;
}

/// An edit the system holds and can't upload (the server unreachable) keeps
/// its drive from being removed, nothing lost (theca/computer#94): the removal
/// says so; once the edit is up, it goes through.
#[tokio::test(flavor = "multi_thread")]
async fn a_mac_drive_with_an_edit_waiting_is_not_removed() {
    // This runner is a service, whose downloads are off: it reads the domain.
    theca_fileprovider::host::downloads_on_in_process();
    let _one = ONE_DOMAIN_AT_A_TIME.lock().await;
    use std::sync::atomic::Ordering;
    let Some(app) = app() else {
        return;
    };
    let theca = app.join("Contents/MacOS/theca");
    let (w, wire) = world_cut().await;
    w.upload(&w.library, "a.txt", b"hello").await;
    let (_dir, state_path, _account) = w.logged_in("mac-waiting").await;
    let _removed = Removed(theca.clone(), state_path.clone());
    let theca_do = |args: &[&str]| {
        Command::new(&theca)
            .arg("--state")
            .arg(&state_path)
            .args(args)
            .output()
            .unwrap()
    };
    let added = theca_do(&["add", "Docs", "--drive"]);
    assert!(
        added.status.success(),
        "{}",
        String::from_utf8_lossy(&added.stderr)
    );
    let pair = State::open(&state_path).unwrap().pairs().unwrap().remove(0);
    let domain = domain_of(&State::open(&state_path).unwrap()).unwrap().id;
    switch_on(&domain, &theca, &state_path);
    let _run = Running(
        Command::new(&theca)
            .arg("--state")
            .arg(&state_path)
            .arg("run")
            .spawn()
            .unwrap(),
    );
    let recorded = State::open(&state_path).unwrap();
    let path = || recorded.pair(pair.id).unwrap().unwrap().path;
    // The drive's folder is in the domain once the system has listed the domain
    // (as Finder does on opening it): list it while waiting.
    eventually("the drive's folder recorded", || async {
        let path = path();
        if let Some(domain) = path.parent() {
            let _ = std::fs::read_dir(domain).map(|d| d.count());
        }
        path.is_dir()
    })
    .await;
    let folder = path();
    eventually("the library in the drive's folder", || async {
        read(&folder.join("a.txt")) == "hello"
    })
    .await;

    // The server out of reach, an edit made in the drive: waiting.
    wire.budget.store(0, Ordering::SeqCst);
    let wrote = materializing(&[
        "sh",
        "-c",
        &format!("printf 'waiting' > '{}'", folder.join("edit.txt").display()),
    ]);
    assert!(wrote.status.success());
    let refused = theca_do(&["remove", "Docs"]);
    let said = String::from_utf8_lossy(&refused.stderr);
    assert!(
        !refused.status.success() && said.contains("aren't uploaded yet"),
        "{said}"
    );
    assert!(
        State::open(&state_path)
            .unwrap()
            .pair(pair.id)
            .unwrap()
            .is_some(),
        "the drive was removed with an edit waiting"
    );

    // Back: the edit goes up, and the removal with it.
    wire.budget.store(usize::MAX, Ordering::SeqCst);
    eventually("the edit uploaded", || async {
        w.remote(&w.library).await.get("edit.txt") == Some(&Some(b"waiting".to_vec()))
    })
    .await;
    // The system takes a moment to know the edit is up (until then `remove`
    // says "try again once online", -2005), and one `remove` can wait 30 s.
    remove_once_it_can(120, &theca_do, "Docs").await;
}

/// A Mac drive reads ahead the folders below what is listed (theca/computer
/// #124): started, the app lists three levels below the drive's folder
/// itself; one more level is listed only when the system asks about it (a
/// click into a folder it hasn't read). Seen through the app's log: the
/// `List` it answers about folders this test never touched. Level four
/// isn't read ahead (the app's own reads make the system ask about the three
/// levels, which start nothing: one click would walk the whole library).
#[tokio::test(flavor = "multi_thread")]
async fn a_mac_drive_reads_ahead_three_levels_below_what_is_listed() {
    theca_fileprovider::host::downloads_on_in_process();
    let _one = ONE_DOMAIN_AT_A_TIME.lock().await;
    let Some(app) = app() else {
        return;
    };
    let theca = app.join("Contents/MacOS/theca");
    let w = world().await;
    let s = w.device("sync").await;
    s.write("p/q/r/s/t.txt", "level four");
    s.write("p/q/r/s/u/v.txt", "level five");
    w.converge(&[&s]).await;
    let (_dir, state_path, _account) = w.logged_in("mac").await;
    let _removed = Removed(theca.clone(), state_path.clone());
    // The folder this scenario counts the app's `List` answers in (not the
    // shared one: other scenarios' lines would be in it), printed if it fails.
    let logs = DebugLogs::own(&theca, &state_path);
    let added = Command::new(&theca)
        .arg("--state")
        .arg(&state_path)
        .args(["add", "Docs", "--drive"])
        .output()
        .unwrap();
    assert!(
        added.status.success(),
        "{}",
        String::from_utf8_lossy(&added.stderr)
    );
    let pair = State::open(&state_path).unwrap().pairs().unwrap().remove(0);
    let domain = domain_of(&State::open(&state_path).unwrap()).unwrap().id;
    switch_on(&domain, &theca, &state_path);
    let _run = Running(
        Command::new(&theca)
            .arg("--state")
            .arg(&state_path)
            .arg("run")
            .spawn()
            .unwrap(),
    );
    let recorded = State::open(&state_path).unwrap();
    let path = || recorded.pair(pair.id).unwrap().unwrap().path;
    eventually("the drive's folder recorded", || async {
        let path = path();
        if let Some(domain) = path.parent() {
            let _ = std::fs::read_dir(domain).map(|d| d.count());
        }
        path.is_dir()
    })
    .await;
    let folder = path();
    let uuid = recorded.pair_uuid(pair.id).unwrap().unwrap();
    // The node below the library's root, by names, once the app has them.
    let node = |names: &[&str]| {
        names.iter().try_fold(pair.root, |parent, name| {
            recorded
                .children(pair.id, parent)
                .ok()?
                .into_iter()
                .find(|e| e.name == *name)
                .map(|e| e.node)
        })
    };
    // How many times the app answered a `List` of that folder.
    let listed = |names: &[&str]| {
        let Some(node) = node(names) else {
            return 0;
        };
        let wanted = format!("container: \"{uuid}/{node}\"");
        std::fs::read_dir(logs.path())
            .map(|dir| {
                dir.flatten()
                    .filter_map(|e| std::fs::read_to_string(e.path()).ok())
                    .map(|text| text.matches(&wanted).count())
                    .sum::<usize>()
            })
            .unwrap_or_default()
    };

    // Three levels below the drive's folder, read by the app: p, p/q, p/q/r.
    eventually("three levels read ahead at the start", || async {
        listed(&["p", "q", "r"]) > 0
    })
    .await;
    // Not a fourth, nor the ones the app's own reads made the system ask
    // about: left a while to be sure.
    tokio::time::sleep(std::time::Duration::from_secs(8)).await;
    assert_eq!(
        listed(&["p", "q", "r", "s"]),
        0,
        "level four was read ahead: the app's own reads started more"
    );

    // A click into level four: the system asks, and the folders below it are
    // read ahead (p/q/r/s/u), which this test never touches.
    let four = folder.join("p/q/r/s");
    let ls = materializing(&["ls", &four.to_string_lossy()]);
    assert!(
        ls.status.success(),
        "{}",
        String::from_utf8_lossy(&ls.stderr)
    );
    eventually("the folder below a listed one read ahead", || async {
        listed(&["p", "q", "r", "s", "u"]) > 0
    })
    .await;
}

/// `run` stopped as a user quits (SIGTERM, which `theca run` answers by
/// stopping its engine), and waited for.
fn stop(mut run: Running) {
    let pid = run.0.id().to_string();
    assert!(
        Command::new("kill")
            .args(["-TERM", &pid])
            .status()
            .unwrap()
            .success()
    );
    for _ in 0..120 {
        if let Some(status) = run.0.try_wait().unwrap() {
            assert!(status.success(), "theca run stopped with {status}");
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(500));
    }
    panic!("theca run didn't stop within a minute");
}

/// A Mac's drives are cut from their extension while Theca isn't running
/// and served again when it starts (theca/computer#120): quit, the drive
/// stays in Finder, its downloaded files read, one not downloaded fails at
/// once without the extension being asked (connected, it asks the app, which
/// isn't there, again and again); started, it opens. The drive's folder keeps
/// its name through both (a disconnect made with the wrong display name
/// renamed it `Theca-<id>` for good).
#[tokio::test(flavor = "multi_thread")]
async fn a_mac_drive_is_cut_off_while_theca_is_stopped_and_back_when_it_starts() {
    theca_fileprovider::host::downloads_on_in_process();
    let _one = ONE_DOMAIN_AT_A_TIME.lock().await;
    let Some(app) = app() else {
        return;
    };
    let theca = app.join("Contents/MacOS/theca");
    let w = world().await;
    let s = w.device("sync").await;
    s.write("a.txt", "hello");
    s.write("d/b.txt", "below");
    // One nobody opens while Theca is stopped (theca/computer#129).
    s.write("c.txt", "untouched");
    w.converge(&[&s]).await;
    let (_dir, state_path, _account) = w.logged_in("mac").await;
    let _removed = Removed(theca.clone(), state_path.clone());
    // Printed if the scenario fails: what the app and its daemon did, before
    // the stop and after the restart.
    let _debug_logs = DebugLogs::new(&theca, &state_path);
    let added = Command::new(&theca)
        .arg("--state")
        .arg(&state_path)
        .args(["add", "Docs", "--drive"])
        .output()
        .unwrap();
    assert!(
        added.status.success(),
        "{}",
        String::from_utf8_lossy(&added.stderr)
    );
    let pair = State::open(&state_path).unwrap().pairs().unwrap().remove(0);
    let domain = domain_of(&State::open(&state_path).unwrap()).unwrap().id;
    switch_on(&domain, &theca, &state_path);
    let start = || {
        Running(
            Command::new(&theca)
                .arg("--state")
                .arg(&state_path)
                .arg("run")
                .spawn()
                .unwrap(),
        )
    };
    let recorded = State::open(&state_path).unwrap();
    let path = || recorded.pair(pair.id).unwrap().unwrap().path;
    let listed = || {
        let path = path();
        if let Some(domain) = path.parent() {
            let _ = std::fs::read_dir(domain).map(|d| d.count());
        }
        path
    };

    let run = start();
    eventually("the drive's folder recorded", || async {
        listed().is_dir()
    })
    .await;
    let folder = path();
    let (a, b) = (folder.join("a.txt"), folder.join("d/b.txt"));
    eventually("a.txt downloaded by reading it", || async {
        read(&a) == "hello"
    })
    .await;
    eventually("b.txt listed, not downloaded", || async {
        dataless(&b) == Some(true)
    })
    .await;
    // The one nobody touches: listed, and not downloaded, before the stop, so
    // that a `c.txt` missing from the folder after the restart is a drive that
    // lost it, not one that never had it (theca/computer#129).
    let c = folder.join("c.txt");
    eventually("c.txt listed, not downloaded", || async {
        dataless(&c) == Some(true)
    })
    .await;

    // What CloudStorage lists: a manager built with another display name than
    // the domain's renames its folder `Theca-<that name>` for good (a
    // disconnect's in #120, the engine's rounds' in #129: the app's own calls
    // renamed it `Theca-<id>` in the first seconds of a run, one run in two).
    // The recorded path follows the rename, so only the listing tells.
    let storage = || {
        let dir = PathBuf::from(std::env::var("HOME").unwrap()).join("Library/CloudStorage");
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .map(|d| {
                d.flatten()
                    .map(|e| e.file_name().to_string_lossy().into_owned())
                    .collect()
            })
            .unwrap_or_default();
        names.sort();
        names
    };
    let entries = storage();
    // The name `add` gave the domain (the state's `drives_name`; the tests'
    // is their own, macOS refuses two domains of one name).
    let named = State::open(&state_path).unwrap().drives_name().unwrap();
    let expected = vec![if named.is_empty() {
        "Theca".to_owned()
    } else {
        format!("Theca-{named}")
    }];
    assert_eq!(
        entries, expected,
        "the domain's folder keeps the name it was made with (not `Theca-<id>`)"
    );
    assert!(
        folder.starts_with(
            PathBuf::from(std::env::var("HOME").unwrap())
                .join("Library/CloudStorage")
                .join(&expected[0])
        ),
        "the drive's folder is in the domain's: {folder:?}"
    );

    stop(run);
    // Not opened before macOS says the drive is cut off (as the app, with its
    // extension, sees it: only it can ask): the "timed out" below is the
    // disconnect's, not a slow one's, and the 25 s bound doesn't bet on the
    // disconnect having held by then.
    eventually("the drive cut off", || async {
        let status = Command::new(&theca)
            .arg("--state")
            .arg(&state_path)
            .arg("status")
            .output()
            .unwrap();
        String::from_utf8_lossy(&status.stdout).contains("cut off")
    })
    .await;
    let started = std::time::Instant::now();
    let failed = materializing(&["cat", &b.to_string_lossy()]);
    assert!(
        !failed.status.success(),
        "a file not downloaded opened with Theca stopped: {}",
        String::from_utf8_lossy(&failed.stdout)
    );
    // The disconnect's own error (errno 60), not another failure.
    assert!(
        String::from_utf8_lossy(&failed.stderr).contains("Operation timed out"),
        "the open failed another way: {}",
        String::from_utf8_lossy(&failed.stderr)
    );
    assert!(
        started.elapsed() < std::time::Duration::from_secs(25),
        "the open failed after {:?}: the extension was asked, not cut off",
        started.elapsed()
    );
    assert_eq!(read(&a), "hello", "a downloaded file reads");
    assert!(
        listed().is_dir() && path() == folder,
        "the drive's folder moved or went"
    );
    assert_eq!(
        storage(),
        entries,
        "a disconnect renamed or moved the domain's folder"
    );

    // Started again: served, and the same folder. A file not opened while
    // Theca was stopped opens; the one that failed then is told apart from it
    // (the system holds off on an item whose open failed, and is told it may try again
    // once the app is back: #129).
    let _run = start();
    // Not opened before macOS says the drive is served again (as the app, with its extension,
    // sees it: only it can ask): an open in the first milliseconds, before the app has
    // reconnected it, fails as the cut-off ones do, and its reader waits on the system for
    // as long as the test does (found on a runner by streaming the system's log: the test
    // opened `c.txt` 20 ms after spawning the app).
    eventually("the drive served again", || async {
        let status = Command::new(&theca)
            .arg("--state")
            .arg(&state_path)
            .arg("status")
            .output()
            .unwrap();
        let said = String::from_utf8_lossy(&status.stdout);
        said.contains("a drive, switched on") && !said.contains("cut off")
    })
    .await;
    // What a failed open said, once for each different answer: a run that fails here tells
    // why in its output (the system's log says nothing when the open never reaches it).
    let opens = |file: &Path, expected: &str| {
        let out = materializing(&["cat", &file.to_string_lossy()]);
        let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
        if stdout == expected {
            return true;
        }
        say(
            &format!("opening {}", file.display()),
            format!(
                "{:?}, stdout {stdout:?}, stderr {:?}",
                out.status,
                String::from_utf8_lossy(&out.stderr)
            ),
        );
        false
    };
    eventually("a file not downloaded opens again", || async {
        opens(&c, "untouched")
    })
    .await;
    eventually("the file that failed opens again", || async {
        opens(&b, "below")
    })
    .await;
    assert!(
        path() == folder && folder.is_dir(),
        "the drive's folder moved or went"
    );
    assert_eq!(
        storage(),
        entries,
        "a reconnect renamed or moved the domain's folder"
    );
}

/// How many items a drive's folder holds, listed as Finder would; none when it
/// can't be listed yet.
fn items_in(path: &Path) -> usize {
    std::fs::read_dir(path).map_or(0, |d| d.count())
}

/// More items than the system takes in one page (theca/computer#200): a
/// folder lists whole, and what arrives while Theca is stopped all shows once
/// it starts. A page is 200, so each is three.
#[tokio::test(flavor = "multi_thread")]
async fn a_mac_drive_is_handed_over_in_pages() {
    const ITEMS: usize = 450;
    theca_fileprovider::host::downloads_on_in_process();
    let _one = ONE_DOMAIN_AT_A_TIME.lock().await;
    let Some(app) = app() else {
        return;
    };
    let theca = app.join("Contents/MacOS/theca");
    let w = world().await;
    let many = w
        .admin
        .create_folders(w.library.root, &["many".to_owned()])
        .await
        .unwrap()[0]
        .id;
    // Folders: items as good as files, and made in one call.
    let names = |from: char| {
        (0..ITEMS)
            .map(|n| format!("{from}{n:03}"))
            .collect::<Vec<_>>()
    };
    w.admin.create_folders(many, &names('a')).await.unwrap();

    let (_dir, state_path, _account) = w.logged_in("mac").await;
    let _removed = Removed(theca.clone(), state_path.clone());
    let _debug_logs = DebugLogs::new(&theca, &state_path);
    let added = Command::new(&theca)
        .arg("--state")
        .arg(&state_path)
        .args(["add", "Docs", "--drive"])
        .output()
        .unwrap();
    assert!(
        added.status.success(),
        "{}",
        String::from_utf8_lossy(&added.stderr)
    );
    let pair = State::open(&state_path).unwrap().pairs().unwrap().remove(0);
    let domain = domain_of(&State::open(&state_path).unwrap()).unwrap().id;
    switch_on(&domain, &theca, &state_path);
    let start = || {
        Running(
            Command::new(&theca)
                .arg("--state")
                .arg(&state_path)
                .arg("run")
                .spawn()
                .unwrap(),
        )
    };
    let recorded = State::open(&state_path).unwrap();
    let folder = || {
        let path = recorded.pair(pair.id).unwrap().unwrap().path;
        if let Some(domain) = path.parent() {
            items_in(domain);
        }
        path.join("many")
    };
    let listed = |expected: usize| {
        let folder = &folder;
        async move {
            let found = items_in(&folder());
            if found != expected {
                say("items in many", found.to_string());
            }
            found == expected
        }
    };

    let run = start();
    eventually_within(180, "the folder listed whole", || listed(ITEMS)).await;
    stop(run);
    w.admin.create_folders(many, &names('b')).await.unwrap();
    let _run = start();
    eventually_within(180, "what arrived while stopped", || listed(2 * ITEMS)).await;
}
