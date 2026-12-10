//! The app, driven like a user through its window (`tauri-driver`, WebKit's
//! WebDriver): signing in through the browser flow, a library synced, an error
//! shown. Linux only, where WebKitGTK has a WebDriver; run under a virtual
//! screen and a D-Bus session (`scripts/ci.sh app`).

#![cfg(all(feature = "gui", target_os = "linux"))]

mod common;

use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use common::*;
use fantoccini::{Client, ClientBuilder, Locator};
use sqlx::Connection;

/// One app at a time: it is single-instance, a second launch hands over to
/// the first and exits (its test's window gone).
static ONE_APP: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// A config folder of the tests' own, for every app they start. The app turns
/// autostart on for a fresh state (a fresh install): its entry in a
/// developer's own `~/.config/autostart` would start a debug build, on no
/// state of its own, at their next login (the keychain rule: tests never touch
/// a developer's). One folder for the run, left in the temp folder.
fn config_home() -> &'static std::path::Path {
    static HOME: std::sync::OnceLock<std::path::PathBuf> = std::sync::OnceLock::new();
    HOME.get_or_init(|| {
        let dir = std::env::temp_dir().join(format!("theca-app-tests-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    })
}

/// `tauri-driver`, killed when dropped.
struct Driver(Child);

impl Drop for Driver {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// The app started by `tauri-driver` on its own state, and a session on its
/// window.
async fn app(state: &std::path::Path) -> (Driver, Client) {
    let state = state.to_string_lossy();
    app_from(
        std::path::Path::new(env!("CARGO_BIN_EXE_theca")),
        &["--state", &state],
        &[],
    )
    .await
}

/// The app at `application` started by `tauri-driver` with `args`, the
/// driver (and so the app) given `env`, and a session on its window.
async fn app_from(
    application: &std::path::Path,
    args: &[&str],
    env: &[(&str, &std::path::Path)],
) -> (Driver, Client) {
    let port = free_port();
    // The native driver's port too: on the default one, a test's driver finds
    // the previous test's native driver still running, and its app.
    let native = free_port();
    let driver = Driver(
        Command::new("tauri-driver")
            .args(["--port", &port.to_string()])
            .args(["--native-port", &native.to_string()])
            .env("XDG_CONFIG_HOME", config_home())
            .envs(env.iter().copied())
            .stdout(Stdio::null())
            .spawn()
            .expect("tauri-driver (the CI image has it)"),
    );
    let mut capabilities = serde_json::Map::new();
    capabilities.insert(
        "tauri:options".into(),
        serde_json::json!({
            "application": application,
            "args": args,
        }),
    );
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let connector = hyper_util::client::legacy::connect::HttpConnector::new();
        match ClientBuilder::new(connector)
            .capabilities(capabilities.clone())
            .connect(&format!("http://127.0.0.1:{port}"))
            .await
        {
            Ok(client) => return (driver, client),
            Err(e) if Instant::now() < deadline => {
                let _ = e;
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
            Err(e) => panic!("no session with the app: {e}"),
        }
    }
}

/// An element whose text is `text`, once it shows (within 30 s).
async fn shown(client: &Client, text: &str) -> fantoccini::elements::Element {
    let xpath = format!("//*[contains(normalize-space(text()), \"{text}\")]");
    client
        .wait()
        .at_most(Duration::from_secs(30))
        .for_element(Locator::XPath(&xpath))
        .await
        .unwrap_or_else(|e| panic!("never shown: {text:?} ({e})"))
}

/// A click on the element at `xpath` once it can take one: found, shown and
/// still (a menu opening animates), within 30 s.
async fn clicked(client: &Client, xpath: &str) {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let tried = match client.find(Locator::XPath(xpath)).await {
            Ok(element) => element.click().await,
            Err(e) => Err(e),
        };
        match tried {
            Ok(()) => return,
            Err(e) if Instant::now() < deadline => {
                let _ = e;
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
            Err(e) => panic!("never clickable: {xpath} ({e})"),
        }
    }
}

/// A page of the window (`libraries`, `activity`, `accounts`, `settings`),
/// through its button in the sidebar.
async fn go(client: &Client, page: &str) {
    client
        .wait()
        .at_most(Duration::from_secs(30))
        .for_element(Locator::Id(&format!("nav-{page}")))
        .await
        .unwrap_or_else(|e| panic!("no sidebar button for {page}: {e}"))
        .click()
        .await
        .unwrap();
}

/// The login flow the app started, approved by the admin, as the web app's
/// `/connect` page would (its ID read from the server's database: the app
/// opens it in a browser the test doesn't have).
async fn approve(w: &World) {
    let mut db = sqlx::PgConnection::connect(&w.server.database)
        .await
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    let flow: String = loop {
        let pending: Option<String> =
            sqlx::query_scalar("SELECT uuid::text FROM login_flow WHERE account IS NULL")
                .fetch_optional(&mut db)
                .await
                .unwrap();
        if let Some(flow) = pending {
            break flow;
        }
        assert!(Instant::now() < deadline, "the app never started a login");
        tokio::time::sleep(Duration::from_millis(200)).await;
    };
    let _: () = w
        .admin
        .call(
            reqwest::Method::POST,
            &format!("/api/v1/auth/flows/{flow}/approve"),
            Some(&serde_json::json!({})),
        )
        .await
        .unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn sign_in_sync_and_an_error() {
    let _one = ONE_APP.lock().await;
    let w = world().await;
    w.upload(&w.library, "hello.txt", b"hello").await;
    let photos = w
        .admin
        .create_library(w.organization, "Photos")
        .await
        .unwrap();
    let archive = w
        .admin
        .create_library(w.organization, "Archive")
        .await
        .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let folder = dir.path().join("theca");
    let (_driver, client) = app(&dir.path().join("state.sqlite")).await;

    // First launch: the welcome form; the server, the default folder; Sign in.
    shown(&client, "Welcome to Theca").await;
    let instance = client.find(Locator::Id("instance")).await.unwrap();
    instance.send_keys(&w.server.url).await.unwrap();
    let field = client.find(Locator::Id("folder")).await.unwrap();
    field.clear().await.unwrap();
    field.send_keys(&folder.to_string_lossy()).await.unwrap();
    client
        .find(Locator::XPath("//button[normalize-space()='Sign in']"))
        .await
        .unwrap()
        .click()
        .await
        .unwrap();
    approve(&w).await;

    // Signed in: the first step. Docs synced, Photos a drive (its choice
    // greyed where this computer can't hold one: the CI image), Archive
    // left; libraries added later listed quietly.
    shown(&client, "Choose your libraries").await;
    let choose = |library: uuid::Uuid, choice: &'static str| {
        let client = client.clone();
        async move {
            // The list loads after the step shows.
            client
                .wait()
                .at_most(Duration::from_secs(30))
                .for_element(Locator::Id(&format!("choice-{library}-{choice}")))
                .await
                .unwrap()
        }
    };
    choose(w.library.id, "sync").await.click().await.unwrap();
    let drive = choose(photos.id, "drive").await;
    if theca::drive::unavailable().is_some() {
        assert!(drive.attr("disabled").await.unwrap().is_some());
    } else {
        drive.click().await.unwrap();
    }
    client
        .find(Locator::Id("new-libraries"))
        .await
        .unwrap()
        .select_by_value("silent")
        .await
        .unwrap();
    client
        .find(Locator::XPath("//button[normalize-space()='Add']"))
        .await
        .unwrap()
        .click()
        .await
        .unwrap();
    shown(&client, "Up to date").await;
    let state = theca::state::State::open(&dir.path().join("state.sqlite")).unwrap();
    eventually("the choices stored", || async {
        let pairs = state.pairs().unwrap();
        let account = &state.accounts().unwrap()[0];
        account.new_libraries == theca::state::NewLibraries::Silent
            && pairs
                .iter()
                .any(|p| p.library == w.library.id && p.path == folder.join("Docs"))
            && pairs.iter().any(|p| p.library == photos.id) == theca::drive::unavailable().is_none()
    })
    .await;
    assert!(
        !state
            .pairs()
            .unwrap()
            .iter()
            .any(|p| p.library == archive.id)
    );
    let hello = folder.join("Docs").join("hello.txt");
    eventually("hello.txt synced", || async {
        std::fs::read(&hello).ok().as_deref() == Some(&b"hello"[..])
    })
    .await;

    // A name the server refuses: reported in the window.
    std::fs::write(folder.join("Docs").join("bad:name.txt"), "x").unwrap();
    settle(&folder.join("Docs").join("bad:name.txt"));
    // Told on the Activity page, with a count on its button.
    go(&client, "activity").await;
    shown(&client, "not synced").await;

    // C19: launched again on its state, it hands over to the running app
    // (whose window comes forward) and exits, instead of failing on the lock.
    let again = Command::new(env!("CARGO_BIN_EXE_theca"))
        .env("XDG_CONFIG_HOME", config_home())
        .arg("--state")
        .arg(dir.path().join("state.sqlite"))
        .status()
        .unwrap();
    assert!(again.success(), "{again:?}");

    client.close().await.unwrap();
}

/// A drive in the window: its line (the Drive badge, its numbers), the drive
/// limit set in the settings, the Drive tick when adding a library (greyed
/// where this computer can't hold one: the CI image has no FUSE).
#[tokio::test(flavor = "multi_thread")]
async fn a_drive_in_the_window() {
    let _one = ONE_APP.lock().await;
    let w = world().await;
    let (_dir, state_path, account) = w.logged_in("app").await;
    let state = theca::state::State::open(&state_path).unwrap();
    // A drive takes no folder: it goes in the state's drives folder (`logged_in`
    // made it this test's own).
    theca::ops::add(
        &state,
        &account,
        "Docs",
        None,
        false,
        theca::state::Mode::Drive,
    )
    .await
    .unwrap();
    let other = w
        .admin
        .create_library(w.organization, "Photos")
        .await
        .unwrap();
    let (_driver, client) = app(&state_path).await;

    // Its line.
    shown(&client, "Drive").await;
    shown(&client, "kept").await;

    // The drive limit, from the settings.
    go(&client, "settings").await;
    let limit = client
        .wait()
        .at_most(Duration::from_secs(30))
        .for_element(Locator::Id("drive-limit"))
        .await
        .unwrap();
    limit.clear().await.unwrap();
    limit.send_keys("2").await.unwrap();
    client
        .find(Locator::XPath("//button[normalize-space()='Save']"))
        .await
        .unwrap()
        .click()
        .await
        .unwrap();
    eventually("the limit saved", || async {
        state.drive_limit().unwrap() == Some(2 * 1024 * 1024 * 1024)
    })
    .await;

    // The Drive tick beside a library to add.
    go(&client, "libraries").await;
    client
        .find(Locator::XPath(
            "//button[normalize-space()='Add a library…']",
        ))
        .await
        .unwrap()
        .click()
        .await
        .unwrap();
    let tick = client
        .wait()
        .at_most(Duration::from_secs(30))
        .for_element(Locator::Id(&format!("drive-{}", other.id)))
        .await
        .unwrap();
    let greyed = tick.attr("disabled").await.unwrap().is_some()
        || tick.attr("data-disabled").await.unwrap().is_some();
    assert_eq!(greyed, theca::drive::unavailable().is_some());

    client.close().await.unwrap();
}

/// A library's actions are in the menu beside its row (theca/computer#93):
/// Pause pauses it (and says Resume next), Remove asks first, then stops
/// syncing it.
#[tokio::test(flavor = "multi_thread")]
async fn a_library_s_menu_pauses_and_removes() {
    let _one = ONE_APP.lock().await;
    let w = world().await;
    let (_dir, state_path, account) = w.logged_in("app").await;
    let state = theca::state::State::open(&state_path).unwrap();
    theca::ops::add(
        &state,
        &account,
        "Docs",
        None,
        false,
        theca::state::Mode::Sync,
    )
    .await
    .unwrap();
    let (_driver, client) = app(&state_path).await;
    // The row's menu, then one of its items.
    let menu = || clicked(&client, "//button[@aria-label='More about Docs ⋯']");
    let item = |text: &str| {
        let xpath = format!("//*[@role='menuitem'][normalize-space()='{text}']");
        let client = client.clone();
        async move { clicked(&client, &xpath).await }
    };

    menu().await;
    item("Pause").await;
    eventually("paused", || async {
        state.pairs().unwrap().iter().all(|p| p.paused)
    })
    .await;
    shown(&client, "Paused").await;
    menu().await;
    item("Resume").await;
    eventually("resumed", || async {
        state.pairs().unwrap().iter().all(|p| !p.paused)
    })
    .await;

    // Remove asks first; keeping the files, it stops syncing the library.
    menu().await;
    item("Remove").await;
    shown(&client, "Stop syncing Docs?").await;
    assert!(!state.pairs().unwrap().is_empty(), "removed without asking");
    clicked(&client, "//button[normalize-space()='Keep the files']").await;
    eventually("removed", || async { state.pairs().unwrap().is_empty() }).await;
    client.close().await.unwrap();
}

/// A click on a drive's row opens its details beside it: its folder, with a
/// button for the file manager, and what it keeps.
#[tokio::test(flavor = "multi_thread")]
async fn a_drive_s_details_open_beside_its_row() {
    let _one = ONE_APP.lock().await;
    let w = world().await;
    let (_dir, state_path, account) = w.logged_in("app").await;
    let state = theca::state::State::open(&state_path).unwrap();
    theca::ops::add(
        &state,
        &account,
        "Docs",
        None,
        false,
        theca::state::Mode::Drive,
    )
    .await
    .unwrap();
    let (_driver, client) = app(&state_path).await;
    client
        .wait()
        .at_most(Duration::from_secs(30))
        .for_element(Locator::XPath("//li[@data-library='Docs']//button[1]"))
        .await
        .unwrap()
        .click()
        .await
        .unwrap();
    // Its folder, the button for it, the kept files' toggle.
    shown(&client, "Folder").await;
    client
        .wait()
        .at_most(Duration::from_secs(30))
        .for_element(Locator::XPath(
            "//*[@role='dialog']//button[normalize-space()='Open folder']",
        ))
        .await
        .unwrap();
    client
        .wait()
        .at_most(Duration::from_secs(30))
        .for_element(Locator::XPath(
            "//*[@role='dialog']//button[normalize-space()='Kept files']",
        ))
        .await
        .unwrap()
        .click()
        .await
        .unwrap();
    shown(&client, "Nothing is kept").await;
    client.close().await.unwrap();
}

/// "Add a library…" opens a dialog of the account's libraries that aren't on
/// this computer; Sync adds one to the default folder (theca/computer#93).
#[tokio::test(flavor = "multi_thread")]
async fn a_library_is_added_through_the_dialog() {
    let _one = ONE_APP.lock().await;
    let w = world().await;
    let (_dir, state_path, _account) = w.logged_in("app").await;
    let state = theca::state::State::open(&state_path).unwrap();
    let folder = state.accounts().unwrap()[0].default_folder.clone();
    let (_driver, client) = app(&state_path).await;
    clicked(&client, "//button[normalize-space()='Add a library…']").await;
    shown(&client, "Libraries of").await;
    clicked(&client, "//button[@aria-label='Sync Docs']").await;
    eventually("the library added in the default folder", || async {
        state
            .pairs()
            .unwrap()
            .iter()
            .any(|p| p.library == w.library.id && p.path == folder.join("Docs"))
    })
    .await;
    // The dialog is gone, the library is a row.
    shown(&client, "Synced folder").await;
    client.close().await.unwrap();
}

/// While a library uploads, its row says how much is done, with a bar that
/// has its values, and the sidebar how much is left of everything; once it is
/// up to date both are gone (theca/computer#5).
#[tokio::test(flavor = "multi_thread")]
async fn the_window_says_what_is_left_while_a_library_syncs() {
    const MIB: usize = 1024 * 1024;
    let _one = ONE_APP.lock().await;
    let (w, wire) = world_cut().await;
    let (_dir, state_path, account) = w.logged_in("app").await;
    let state = theca::state::State::open(&state_path).unwrap();
    theca::ops::add(
        &state,
        &account,
        "Docs",
        None,
        false,
        theca::state::Mode::Sync,
    )
    .await
    .unwrap();
    let folder = state.pairs().unwrap()[0].path.clone();
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(folder.join("big.bin"), noise(32 * MIB)).unwrap();
    settle(&folder.join("big.bin"));
    std::fs::write(folder.join("small.txt"), "hello").unwrap();
    settle(&folder.join("small.txt"));
    // Most of it through, then a stall (an upload counts a chunk once the
    // server confirms it: tests/progress.rs).
    wire.budget
        .store(24 * MIB, std::sync::atomic::Ordering::SeqCst);
    let (_driver, client) = app(&state_path).await;

    let bar = "//li[@data-library='Docs']//*[@role='progressbar']";
    let values = || async {
        let bar = client.find(Locator::XPath(bar)).await.ok()?;
        let now: u64 = bar.attr("aria-valuenow").await.ok()??.parse().ok()?;
        let max: u64 = bar.attr("aria-valuemax").await.ok()??.parse().ok()?;
        Some((now, max))
    };
    eventually("the bar is partway", || async {
        values()
            .await
            .is_some_and(|(now, max)| 0 < now && now < max)
    })
    .await;
    let (_, max) = values().await.unwrap();
    assert_eq!(max, (32 * MIB + 5) as u64);
    // The row's words and the sidebar's.
    shown(&client, "of 2 files").await;
    client
        .find(Locator::XPath(
            "//*[@role='status'][contains(@title, 'Syncing: ') and contains(@title, ' left')]",
        ))
        .await
        .expect("the sidebar says what is left");

    wire.budget
        .store(usize::MAX, std::sync::atomic::Ordering::SeqCst);
    shown(&client, "Up to date").await;
    eventually("the bar is gone", || async { values().await.is_none() }).await;
    // And the sidebar's total with it.
    eventually("the sidebar's total is gone", || async {
        client
            .find(Locator::XPath(
                "//*[@role='status'][contains(@title, 'Syncing: ')]",
            ))
            .await
            .is_err()
    })
    .await;
    client.close().await.unwrap();
}

/// A library the server offers shows as a banner above the rows, whose button
/// opens the same dialog with it.
#[tokio::test(flavor = "multi_thread")]
async fn an_offered_library_is_a_banner_that_opens_the_dialog() {
    let _one = ONE_APP.lock().await;
    let w = world().await;
    let (_dir, state_path, _account) = w.logged_in("app").await;
    let state = theca::state::State::open(&state_path).unwrap();
    let mut account = state.accounts().unwrap().remove(0);
    account.new_libraries = theca::state::NewLibraries::Notify;
    state.save_account(&account).unwrap();
    w.admin
        .create_library(w.organization, "Photos")
        .await
        .unwrap();
    let (_driver, client) = app(&state_path).await;
    shown(&client, "Offered:").await;
    clicked(&client, "//button[normalize-space()='Choose…']").await;
    clicked(&client, "//button[@aria-label='Sync Photos']").await;
    eventually("the offered library added", || async {
        state.pairs().unwrap().len() == 1
    })
    .await;
    client.close().await.unwrap();
}

/// Activity lists what Theca tells; Dismiss takes a notice away, and the count
/// on the sidebar's button follows.
#[tokio::test(flavor = "multi_thread")]
async fn activity_dismisses_a_notice_and_the_count_follows() {
    let _one = ONE_APP.lock().await;
    let w = world().await;
    let (_dir, state_path, account) = w.logged_in("app").await;
    let state = theca::state::State::open(&state_path).unwrap();
    state
        .notify(
            Some(account.id),
            None,
            "error",
            None,
            "something needs you",
            None,
        )
        .unwrap();
    let (_driver, client) = app(&state_path).await;
    let nav = || async {
        client
            .wait()
            .at_most(Duration::from_secs(30))
            .for_element(Locator::Id("nav-activity"))
            .await
            .unwrap()
            .text()
            .await
            .unwrap()
    };
    eventually("the count on Activity", || async {
        nav().await.contains('1')
    })
    .await;
    go(&client, "activity").await;
    shown(&client, "something needs you").await;
    clicked(&client, "//button[normalize-space()='Dismiss']").await;
    eventually("the notice dismissed", || async {
        state.notices().unwrap().is_empty()
    })
    .await;
    eventually("the count gone", || async { !nav().await.contains('1') }).await;
    client.close().await.unwrap();
}

/// A narrow window (520 px, the least) keeps every page reachable: the
/// sidebar shows its icons only, and Settings works through its button.
#[tokio::test(flavor = "multi_thread")]
async fn a_narrow_window_keeps_the_sidebar_to_icons() {
    let _one = ONE_APP.lock().await;
    let w = world().await;
    let (_dir, state_path, _account) = w.logged_in("app").await;
    let (_driver, client) = app(&state_path).await;
    client.set_window_size(520, 640).await.unwrap();
    client
        .wait()
        .at_most(Duration::from_secs(30))
        .for_element(Locator::Css("#nav-libraries span.flex-1"))
        .await
        .unwrap();
    // The label's width, from the page (WebDriver refuses a rectangle for a clipped element).
    let width = || async {
        client
            .execute(
                "return document.querySelector('#nav-libraries span.flex-1').getBoundingClientRect().width",
                vec![],
            )
            .await
            .unwrap()
            .as_f64()
            .unwrap()
    };
    // Out of sight but still in the page for a screen reader (`sr-only`: one pixel wide).
    eventually("the name hidden to the eye", || async {
        width().await <= 1.0
    })
    .await;
    go(&client, "settings").await;
    client
        .wait()
        .at_most(Duration::from_secs(30))
        .for_element(Locator::Id("drive-limit"))
        .await
        .unwrap();
    // Wide again: the names are back.
    client.set_window_size(900, 640).await.unwrap();
    eventually("the name back", || async { width().await > 1.0 }).await;
    client.close().await.unwrap();
}

/// The logs' settings in the window: the defaults shown, then a level, days
/// and a size saved (the folder is a native dialog: `theca logs` tests it).
#[tokio::test(flavor = "multi_thread")]
async fn the_logs_in_the_window() {
    let _one = ONE_APP.lock().await;
    let w = world().await;
    let (_dir, state_path, _account) = w.logged_in("app").await;
    let state = theca::state::State::open(&state_path).unwrap();
    let (_driver, client) = app(&state_path).await;
    go(&client, "settings").await;
    let level = client
        .wait()
        .at_most(Duration::from_secs(30))
        .for_element(Locator::Id("log-level"))
        .await
        .unwrap();
    assert_eq!(level.prop("value").await.unwrap().as_deref(), Some("info"));
    level.select_by_value("debug").await.unwrap();
    for (id, value) in [("log-days", "30"), ("log-size", "200")] {
        let field = client.find(Locator::Id(id)).await.unwrap();
        field.clear().await.unwrap();
        field.send_keys(value).await.unwrap();
    }
    client
        .find(Locator::XPath(
            "//div[@id='logs-settings']//button[normalize-space()='Save']",
        ))
        .await
        .unwrap()
        .click()
        .await
        .unwrap();
    eventually("the logs' settings saved", || async {
        let s = theca::logs::settings(&state).unwrap();
        (s.level.as_str(), s.days, s.max_size) == ("debug", 30, 200_000_000)
    })
    .await;
    client.close().await.unwrap();
}

/// The first step's Later: nothing added, the step gone, the libraries
/// listed; new ones notified (the window's default).
#[tokio::test(flavor = "multi_thread")]
async fn the_first_step_later_adds_nothing() {
    let _one = ONE_APP.lock().await;
    let w = world().await;
    let dir = tempfile::tempdir().unwrap();
    let (_driver, client) = app(&dir.path().join("state.sqlite")).await;
    shown(&client, "Welcome to Theca").await;
    let instance = client.find(Locator::Id("instance")).await.unwrap();
    instance.send_keys(&w.server.url).await.unwrap();
    client
        .find(Locator::XPath("//button[normalize-space()='Sign in']"))
        .await
        .unwrap()
        .click()
        .await
        .unwrap();
    approve(&w).await;
    shown(&client, "Choose your libraries").await;
    client
        .find(Locator::XPath("//button[normalize-space()='Later']"))
        .await
        .unwrap()
        .click()
        .await
        .unwrap();
    // The account's card, its library offered.
    shown(&client, "Docs").await;
    assert!(client.find(Locator::Id("first-step")).await.is_err());
    let state = theca::state::State::open(&dir.path().join("state.sqlite")).unwrap();
    assert!(state.pairs().unwrap().is_empty());
    assert_eq!(
        state.accounts().unwrap()[0].new_libraries,
        theca::state::NewLibraries::Notify
    );
    client.close().await.unwrap();
}

/// The app started at login (`--background`) while `theca run` (the service)
/// holds its state: it says so in one notification and ends non-zero, instead
/// of vanishing with a line on an error output nobody reads. Started by hand
/// (no `--background`) it keeps that line and notifies nothing. The session
/// bus's notifications are read with `dbus-monitor`, which sees a call even
/// where no notification daemon answers it (as here).
#[tokio::test(flavor = "multi_thread")]
async fn a_background_app_says_when_a_daemon_holds_its_state() {
    let _one = ONE_APP.lock().await;
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state.sqlite");
    // What holds a state while `theca run` runs: its lock.
    let _held = theca::lock(&state).unwrap();
    let notifications = Notifications::start(dir.path());
    let run = |args: &[&str]| {
        let mut app = Command::new(env!("CARGO_BIN_EXE_theca"))
            .arg("--state")
            .arg(&state)
            .args(args)
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(30);
        let status = loop {
            if let Some(status) = app.try_wait().unwrap() {
                break status;
            }
            assert!(Instant::now() < deadline, "the app kept running");
            std::thread::sleep(Duration::from_millis(100));
        };
        let mut said = String::new();
        std::io::Read::read_to_string(&mut app.stderr.take().unwrap(), &mut said).unwrap();
        (status, said)
    };

    let (status, said) = run(&["--background"]);
    assert!(!status.success(), "the app started on a held state");
    assert!(said.contains("already running"), "{said}");
    wait_until("the notification", || notifications.count() == 1);
    let text = notifications.text();
    assert!(text.contains("already syncing this state"), "{text}");

    // By hand: the line on the error output, and no notification.
    let (status, said) = run(&[]);
    assert!(!status.success());
    assert!(said.contains("already running"), "{said}");
    std::thread::sleep(Duration::from_secs(2));
    assert_eq!(notifications.count(), 1, "a second notification");
}

/// The session bus's notifications since it started, read with
/// `dbus-monitor` (which sees a call even where no notification daemon
/// answers it, as here).
struct Notifications {
    monitor: Child,
    seen: std::path::PathBuf,
}

impl Notifications {
    /// Listening, its output kept in `dir`.
    fn start(dir: &std::path::Path) -> Self {
        let seen = dir.join("notifications");
        let monitor = Command::new("dbus-monitor")
            .args([
                "--session",
                "interface='org.freedesktop.Notifications',member='Notify'",
            ])
            .stdout(std::fs::File::create(&seen).unwrap())
            .stderr(Stdio::null())
            .spawn()
            .expect("dbus-monitor (the CI image has it)");
        // It prints once it is a monitor: nothing sent before is missed.
        wait_until("the monitor is listening", || {
            std::fs::read_to_string(&seen).is_ok_and(|s| !s.is_empty())
        });
        Self { monitor, seen }
    }

    /// Everything the monitor printed: each call, with its title and text.
    fn text(&self) -> String {
        std::fs::read_to_string(&self.seen).unwrap_or_default()
    }

    /// How many notifications were sent.
    fn count(&self) -> usize {
        self.text().matches("member=Notify").count()
    }
}

impl Drop for Notifications {
    fn drop(&mut self) {
        let _ = self.monitor.kill();
        let _ = self.monitor.wait();
    }
}

/// A library of two files uploading while the proxy holds it part way past a
/// minute, then let through: what the app said by the time it is up to date,
/// and a moment after. With the notifications `on` or off; over a minute.
async fn a_minute_long_sync(on: bool) -> (tempfile::TempDir, Notifications) {
    const MIB: usize = 1024 * 1024;
    let _one = ONE_APP.lock().await;
    let (w, wire) = world_cut().await;
    let (dir, state_path, account) = w.logged_in("app").await;
    let state = theca::state::State::open(&state_path).unwrap();
    theca::ops::add(
        &state,
        &account,
        "Docs",
        None,
        false,
        theca::state::Mode::Sync,
    )
    .await
    .unwrap();
    state.set_notifications(on).unwrap();
    let folder = state.pairs().unwrap()[0].path.clone();
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(folder.join("big.bin"), noise(32 * MIB)).unwrap();
    settle(&folder.join("big.bin"));
    std::fs::write(folder.join("small.txt"), "hello").unwrap();
    settle(&folder.join("small.txt"));
    wire.budget
        .store(24 * MIB, std::sync::atomic::Ordering::SeqCst);
    let notifications = Notifications::start(dir.path());
    let (_driver, client) = app(&state_path).await;

    // Held part way, past the minute.
    let running = || state.progress().unwrap().into_iter().next().map(|(_, c)| c);
    eventually("the upload is partway", || async {
        running().is_some_and(|c| 0 < c.bytes_done && c.bytes_done < c.bytes)
    })
    .await;
    let long = running().unwrap().started_at + theca::progress::LONG + 1_500;
    while chrono::Utc::now().timestamp_millis() < long {
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    assert_eq!(notifications.count(), 0, "told before it was over");

    wire.budget
        .store(usize::MAX, std::sync::atomic::Ordering::SeqCst);
    shown(&client, "Up to date").await;
    // A moment for what is coming, and for a second one.
    tokio::time::sleep(Duration::from_secs(3)).await;
    client.close().await.unwrap();
    (dir, notifications)
}

/// A sync that ran for a minute or more and ended up to date says so in one
/// notification, with what it synced (theca/computer#5).
#[tokio::test(flavor = "multi_thread")]
async fn a_long_sync_says_when_it_is_up_to_date() {
    let (_dir, notifications) = a_minute_long_sync(true).await;
    assert_eq!(notifications.count(), 1, "{}", notifications.text());
    let text = notifications.text();
    assert!(
        text.contains("Docs is up to date: 2 files, 32 MiB synced"),
        "{text}"
    );
}

/// The same sync, with the notifications turned off, says nothing.
#[tokio::test(flavor = "multi_thread")]
async fn a_long_sync_is_not_said_with_the_notifications_off() {
    let (_dir, notifications) = a_minute_long_sync(false).await;
    assert_eq!(notifications.count(), 0, "{}", notifications.text());
}

/// With the notifications turned off a new library is listed and not said,
/// and a pair that stops is still said (theca/computer#5).
#[tokio::test(flavor = "multi_thread")]
async fn turned_off_notifications_still_say_a_stop() {
    let _one = ONE_APP.lock().await;
    let w = world().await;
    let (dir, state_path, account) = w.logged_in("app").await;
    let state = theca::state::State::open(&state_path).unwrap();
    theca::ops::add(
        &state,
        &account,
        "Docs",
        None,
        false,
        theca::state::Mode::Sync,
    )
    .await
    .unwrap();
    // After the add, which saves the account as it was given.
    state
        .set_new_libraries(account.id, theca::state::NewLibraries::Notify)
        .unwrap();
    // Its folder is there: a pair without one stops at the start, and says so.
    std::fs::create_dir_all(&state.pairs().unwrap()[0].path).unwrap();
    w.admin
        .create_library(w.organization, "Photos")
        .await
        .unwrap();
    let notifications = Notifications::start(dir.path());
    let (_driver, client) = app(&state_path).await;

    // On: a new library is said.
    eventually("the new library said", || async {
        notifications.count() == 1
    })
    .await;
    assert!(
        notifications.text().contains("A new library: Photos"),
        "{}",
        notifications.text()
    );
    // Off: the next one is listed (the banner has it) and not said.
    state.set_notifications(false).unwrap();
    w.admin
        .create_library(w.organization, "Videos")
        .await
        .unwrap();
    shown(&client, "Videos").await;
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert_eq!(notifications.count(), 1, "{}", notifications.text());
    // Still off: a pair that stops is said.
    w.admin.delete_library(w.library.id, false).await.unwrap();
    eventually("the stop said", || async { notifications.count() == 2 }).await;
    assert!(
        notifications.text().contains("Docs stopped syncing"),
        "{}",
        notifications.text()
    );
    client.close().await.unwrap();
}

/// The app on `state`, with `home` for its home (where Linux's autostart
/// entry goes), killed when dropped.
struct Launched(Child);

impl Launched {
    fn new(home: &std::path::Path, state: &std::path::Path) -> Self {
        Self(
            Command::new(env!("CARGO_BIN_EXE_theca"))
                .arg("--state")
                .arg(state)
                .env("HOME", home)
                .env_remove("XDG_CONFIG_HOME")
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap(),
        )
    }
}

impl Drop for Launched {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// The autostart entries under `home` (what the app's switch writes on Linux).
fn autostart_entries(home: &std::path::Path) -> Vec<std::path::PathBuf> {
    std::fs::read_dir(home.join(".config/autostart"))
        .map(|dir| dir.flatten().map(|e| e.path()).collect())
        .unwrap_or_default()
}

/// Whether the app recorded that it decided about autostart (a row of the
/// state's `setting` table).
fn autostart_decided(state: &std::path::Path) -> bool {
    rusqlite::Connection::open(state)
        .and_then(|db| {
            db.query_row(
                "SELECT COUNT(*) FROM setting WHERE key = 'autostart_decided'",
                [],
                |row| row.get::<_, i64>(0),
            )
        })
        .is_ok_and(|rows| rows == 1)
}

/// A fresh install's first launch turns the switch on, once: the entry starts
/// the app with `--background`, and one the user then removes (the switch
/// turned off) doesn't come back at the next launch.
#[tokio::test(flavor = "multi_thread")]
async fn a_fresh_install_starts_at_login_and_stays_as_the_user_leaves_it() {
    let _one = ONE_APP.lock().await;
    let home = tempfile::tempdir().unwrap();
    let state = home.path().join("state.sqlite");
    {
        let _app = Launched::new(home.path(), &state);
        wait_until("the autostart entry", || {
            !autostart_entries(home.path()).is_empty()
        });
        wait_until("the decision recorded", || autostart_decided(&state));
        let entries = autostart_entries(home.path());
        assert_eq!(entries.len(), 1, "{entries:?}");
        let entry = std::fs::read_to_string(&entries[0]).unwrap();
        assert!(entry.contains("--background"), "{entry}");
        // The user turns it off.
        std::fs::remove_file(&entries[0]).unwrap();
    }
    let _app = Launched::new(home.path(), &state);
    wait_until("the app running again", || theca::lock(&state).is_err());
    // Its setup is done well within this.
    std::thread::sleep(Duration::from_secs(2));
    assert!(
        autostart_entries(home.path()).is_empty(),
        "autostart came back after the user turned it off"
    );
}

/// The window's Start at login switch (theca/computer#92): it shows what the
/// entry is, and turns it on and off, through the app's own commands.
#[tokio::test(flavor = "multi_thread")]
async fn the_start_at_login_switch_turns_the_entry_on_and_off() {
    let _one = ONE_APP.lock().await;
    let w = world().await;
    // An account already: the app doesn't turn it on itself.
    let (_dir, state, _account) = w.logged_in("switch").await;
    // A home of its own: `auto-launch` writes under `$HOME/.config/autostart`.
    let home = tempfile::tempdir().unwrap();
    let entries = || -> Vec<std::path::PathBuf> {
        std::fs::read_dir(home.path().join(".config/autostart"))
            .map(|dir| dir.flatten().map(|e| e.path()).collect())
            .unwrap_or_default()
    };
    let state_arg = state.to_string_lossy();
    let (_driver, client) = app_from(
        std::path::Path::new(env!("CARGO_BIN_EXE_theca")),
        &["--state", &state_arg],
        &[("HOME", home.path())],
    )
    .await;
    go(&client, "settings").await;
    let switch = client
        .wait()
        .at_most(Duration::from_secs(30))
        .for_element(Locator::Id("autostart"))
        .await
        .unwrap();
    assert_eq!(
        switch.attr("aria-checked").await.unwrap().as_deref(),
        Some("false")
    );
    assert!(entries().is_empty());

    switch.click().await.unwrap();
    eventually("the entry written", || async { !entries().is_empty() }).await;
    let entry = std::fs::read_to_string(&entries()[0]).unwrap();
    assert!(entry.contains("--background"), "{entry}");
    eventually("the switch on", || async {
        switch.attr("aria-checked").await.unwrap().as_deref() == Some("true")
    })
    .await;

    switch.click().await.unwrap();
    eventually("the entry removed", || async { entries().is_empty() }).await;
    eventually("the switch off", || async {
        switch.attr("aria-checked").await.unwrap().as_deref() == Some("false")
    })
    .await;
    client.close().await.unwrap();
}

/// An entry already on (1.3.x's, or one made before the app moved) is written
/// again at launch, so it names the app as it is now (theca/computer#92: a
/// Mac's gets its bundle identifier that way).
#[tokio::test(flavor = "multi_thread")]
async fn an_entry_already_on_is_written_again_at_launch() {
    let _one = ONE_APP.lock().await;
    let w = world().await;
    let (_dir, state, _account) = w.logged_in("refresh").await;
    let home = tempfile::tempdir().unwrap();
    let entry = home.path().join(".config/autostart/Theca.desktop");
    std::fs::create_dir_all(entry.parent().unwrap()).unwrap();
    std::fs::write(
        &entry,
        "[Desktop Entry]\nExec=/old/place/theca --background\n",
    )
    .unwrap();
    let _app = Launched::new(home.path(), &state);
    wait_until("the entry written again", || {
        std::fs::read_to_string(&entry).is_ok_and(|e| !e.contains("/old/place"))
    });
    let written = std::fs::read_to_string(&entry).unwrap();
    assert!(
        written.contains(env!("CARGO_BIN_EXE_theca")) && written.contains("--background"),
        "{written}"
    );
}

/// An upgrade (an account already, no row yet) is left as it is: not turned
/// on behind the user's back, and the decision recorded all the same.
#[tokio::test(flavor = "multi_thread")]
async fn an_upgrade_does_not_turn_autostart_on() {
    let _one = ONE_APP.lock().await;
    let w = world().await;
    let (_dir, state, _account) = w.logged_in("upgrade").await;
    let home = tempfile::tempdir().unwrap();
    let _app = Launched::new(home.path(), &state);
    wait_until("the decision recorded", || autostart_decided(&state));
    std::thread::sleep(Duration::from_secs(1));
    assert!(
        autostart_entries(home.path()).is_empty(),
        "autostart turned on for a state with an account"
    );
}

/// Polls `done` for 10 s, then fails with `what`.
fn wait_until(what: &str, done: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !done() {
        assert!(Instant::now() < deadline, "never happened: {what}");
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// An app that doesn't update itself (the .deb): its version, no update
/// setting, no Check for updates.
#[cfg(not(feature = "self-update"))]
#[tokio::test(flavor = "multi_thread")]
async fn no_update_setting_without_the_feature() {
    let _one = ONE_APP.lock().await;
    // The settings show once an account is there.
    let w = world().await;
    let (_dir, state, _account) = w.logged_in("app").await;
    let (_driver, client) = app(&state).await;
    go(&client, "settings").await;
    shown(&client, &format!("Theca {}", env!("CARGO_PKG_VERSION"))).await;
    let section = client.find(Locator::Id("updates-settings")).await.unwrap();
    assert!(section.find(Locator::Id("updates-mode")).await.is_err());
    let buttons = section.find_all(Locator::Css("button")).await.unwrap();
    assert!(buttons.is_empty(), "a button without self-update");
    client.close().await.unwrap();
}

/// Self-update in the app, on Linux (`scripts/ci.sh app` builds it with a
/// key made for the run, `THECA_TEST_UPDATER_KEY` its private half): a copy
/// of this build stands in for the `.AppImage` (`$APPIMAGE` names it), and a
/// release of it (the copy, a marker appended) is served, signed by Tauri's
/// signer as `release.yml` signs.
#[cfg(feature = "self-update")]
mod self_update {
    use super::*;
    use std::collections::HashMap;
    use std::os::unix::fs::MetadataExt;
    use std::path::{Path, PathBuf};

    const MARKER: &[u8] = b"\0the new release";

    struct Release {
        _dir: tempfile::TempDir,
        appimage: PathBuf,
        manifest: String,
    }

    /// Every process still running from the release's `.AppImage` killed
    /// when dropped: a test failing (or an app started where none should
    /// be) leaves nothing to keep the D-Bus session, and CI, waiting.
    impl Drop for Release {
        fn drop(&mut self) {
            for pid in running_from(&self.appimage) {
                let _ = Command::new("kill").args(["-9", &pid]).status();
            }
        }
    }

    /// The processes whose binary is `path` (`/proc/<pid>/exe`).
    fn running_from(path: &Path) -> Vec<String> {
        let Ok(file) = std::fs::metadata(path) else {
            return Vec::new();
        };
        std::fs::read_dir("/proc")
            .into_iter()
            .flatten()
            .flatten()
            .filter(|e| {
                std::fs::metadata(e.path().join("exe"))
                    .is_ok_and(|m| m.ino() == file.ino() && m.dev() == file.dev())
            })
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect()
    }

    fn release() -> Release {
        let key = std::env::var("THECA_TEST_UPDATER_KEY")
            .expect("THECA_TEST_UPDATER_KEY: run scripts/ci.sh app");
        let dir = tempfile::tempdir().unwrap();
        let appimage = dir.path().join("Theca.AppImage");
        std::fs::copy(env!("CARGO_BIN_EXE_theca"), &appimage).unwrap();
        let new = dir.path().join("Theca_9.0.0_amd64.AppImage");
        let bytes = [std::fs::read(&appimage).unwrap(), MARKER.to_vec()].concat();
        std::fs::write(&new, &bytes).unwrap();
        let signed = Command::new(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/ui/node_modules/.bin/tauri"
        ))
        .args(["signer", "sign", "-f", &key, "-p", ""])
        .arg(&new)
        .stdout(Stdio::null())
        .status()
        .unwrap();
        assert!(signed.success(), "tauri signer sign");
        let signature =
            std::fs::read_to_string(dir.path().join("Theca_9.0.0_amd64.AppImage.sig")).unwrap();
        let (base, _) = serve(|base| {
            let manifest = serde_json::json!({
                "version": "9.0.0",
                "platforms": {
                    format!("linux-{}", std::env::consts::ARCH): {
                        "url": format!("{base}/Theca_9.0.0_amd64.AppImage"),
                        "signature": signature,
                    }
                }
            });
            HashMap::from([
                ("/latest.json", manifest.to_string().into_bytes()),
                ("/Theca_9.0.0_amd64.AppImage", bytes),
            ])
        });
        Release {
            _dir: dir,
            appimage,
            manifest: format!("{base}/latest.json"),
        }
    }

    /// The app (or `theca run`) runs on `state`.
    fn taken(state: &Path) -> bool {
        theca::lock(state).is_err()
    }

    fn wait(what: &str, done: impl Fn() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(60);
        while !done() {
            assert!(Instant::now() < deadline, "never {what}");
            std::thread::sleep(Duration::from_millis(200));
        }
    }

    /// `theca update` from the `.AppImage` as a user runs it: whether it
    /// succeeded, and what it said. Its output goes to a file, and only the
    /// command is waited for (a process it started would hold a pipe open).
    fn update(r: &Release, state: &Path) -> (bool, String) {
        update_from(r, state, Command::new(&r.appimage))
    }

    /// `update` from `command` (the environment it sets kept).
    fn update_from(r: &Release, state: &Path, mut command: Command) -> (bool, String) {
        let out = tempfile::NamedTempFile::new().unwrap();
        // One handle for both (two would each write from the start).
        let file = out.reopen().unwrap();
        let status = command
            .env("APPIMAGE", &r.appimage)
            .arg("--state")
            .arg(state)
            .args(["--manifest", &r.manifest, "update"])
            .stdout(file.try_clone().unwrap())
            .stderr(file)
            .status()
            .unwrap();
        (
            status.success(),
            std::fs::read_to_string(out.path()).unwrap(),
        )
    }

    /// The app open: `theca update` hands over, says so; the app installs
    /// the release and starts again in its place (the same process, now
    /// the new file).
    #[tokio::test(flavor = "multi_thread")]
    async fn theca_update_hands_over_to_the_app() {
        let _one = ONE_APP.lock().await;
        let r = release();
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("state.sqlite");
        // Its own checks off (they'd read the real releases): only the one
        // `theca update` asks for.
        let off = Command::new(&r.appimage)
            .arg("--state")
            .arg(&state)
            .args(["updates", "off"])
            .output()
            .unwrap();
        assert!(off.status.success());
        let mut app = Command::new(&r.appimage)
            .env("APPIMAGE", &r.appimage)
            .env("XDG_CONFIG_HOME", config_home())
            .arg("--state")
            .arg(&state)
            .arg("--background")
            .spawn()
            .unwrap();
        wait("started", || taken(&state));
        let (ok, said) = update(&r, &state);
        assert!(ok, "{said}");
        assert!(
            said.contains("The app is installing Theca 9.0.0."),
            "{said}"
        );
        assert!(!said.contains("installing here"), "{said}");
        wait("installed", || {
            std::fs::read(&r.appimage).is_ok_and(|b| b.ends_with(MARKER))
        });
        let exe = format!("/proc/{}/exe", app.id());
        let new = std::fs::metadata(&r.appimage).unwrap().ino();
        wait("started again from the new file", || {
            std::fs::metadata(&exe).is_ok_and(|m| m.ino() == new)
        });
        wait("running again", || taken(&state));
        let _ = app.kill();
        let _ = app.wait();
    }

    /// No app open: `theca update` installs, and starts nothing.
    #[tokio::test(flavor = "multi_thread")]
    async fn theca_update_without_the_app_starts_nothing() {
        let _one = ONE_APP.lock().await;
        let r = release();
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("state.sqlite");
        let (ok, said) = update(&r, &state);
        assert!(ok, "{said}");
        assert!(said.contains("Theca 9.0.0 installed"), "{said}");
        assert!(std::fs::read(&r.appimage).unwrap().ends_with(MARKER));
        std::thread::sleep(Duration::from_secs(2));
        assert!(!taken(&state), "something runs on the state");
        assert!(running_from(&r.appimage).is_empty(), "an app started");
    }

    /// The window's Updates section: its version and mode (changed, stored);
    /// Check for updates offers the release, Install installs it and the
    /// app starts again from the new file.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_window_checks_and_installs() {
        let _one = ONE_APP.lock().await;
        let r = release();
        // The settings show once an account is there.
        let w = world().await;
        let (_dir, state, _account) = w.logged_in("app").await;
        let s = theca::state::State::open(&state).unwrap();
        // Off: no check at start, the button's only.
        theca::update::set_mode(&s, theca::update::Mode::Off).unwrap();
        let state_arg = state.to_string_lossy();
        let (_driver, client) = app_from(
            &r.appimage,
            &["--state", &state_arg, "--manifest", &r.manifest],
            &[("APPIMAGE", &r.appimage)],
        )
        .await;
        go(&client, "settings").await;
        shown(&client, &format!("Theca {}", env!("CARGO_PKG_VERSION"))).await;
        let mode = client.find(Locator::Id("updates-mode")).await.unwrap();
        assert_eq!(mode.prop("value").await.unwrap().as_deref(), Some("off"));
        mode.select_by_value("ask").await.unwrap();
        eventually("the mode stored", || async {
            theca::update::mode(&s).unwrap() == theca::update::Mode::Ask
        })
        .await;
        let button = |text: &'static str| {
            let client = client.clone();
            async move {
                client
                    .find(Locator::XPath(&format!(
                        "//div[@id='updates-settings']//button[normalize-space()='{text}']"
                    )))
                    .await
                    .unwrap()
            }
        };
        button("Check for updates").await.click().await.unwrap();
        shown(&client, "Theca 9.0.0 is available").await;
        assert!(
            running_from(&r.appimage).len() == 1,
            "the app alone runs from it"
        );
        button("Install and restart").await.click().await.unwrap();
        wait("installed", || {
            std::fs::read(&r.appimage).is_ok_and(|b| b.ends_with(MARKER))
        });
        // Running from the new file: the old one is gone (replaced), so a
        // process matching its inode is the new release.
        wait("started again from the new file", || {
            !running_from(&r.appimage).is_empty()
        });
        wait("running again", || taken(&state));
    }

    /// `$pid` runs the new release: the same process, now from the new file
    /// (an `exec`), the state taken again.
    fn started_again(r: &Release, pid: u32, state: &Path) {
        wait("installed", || {
            std::fs::read(&r.appimage).is_ok_and(|b| b.ends_with(MARKER))
        });
        let new = std::fs::metadata(&r.appimage).unwrap().ino();
        let exe = format!("/proc/{pid}/exe");
        wait("started again from the new file", || {
            std::fs::metadata(&exe).is_ok_and(|m| m.ino() == new)
        });
        wait("running again", || taken(state));
    }

    /// `theca run` in `auto` (the `.AppImage`'s, as a service runs it):
    /// its check at start installs the release, the engine stops, and the
    /// new one goes on in its place.
    #[tokio::test(flavor = "multi_thread")]
    async fn theca_run_in_auto_installs_and_goes_on() {
        let _one = ONE_APP.lock().await;
        let r = release();
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("state.sqlite");
        let s = theca::state::State::open(&state).unwrap();
        theca::update::set_mode(&s, theca::update::Mode::Auto).unwrap();
        let mut run = Command::new(&r.appimage)
            .env("APPIMAGE", &r.appimage)
            .arg("--state")
            .arg(&state)
            .args(["--manifest", &r.manifest, "run"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        started_again(&r, run.id(), &state);
        let _ = run.kill();
        let _ = run.wait();
    }

    /// The app in `auto`: its check at start installs the release, and it
    /// starts again by itself.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_app_in_auto_installs_and_restarts() {
        let _one = ONE_APP.lock().await;
        let r = release();
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("state.sqlite");
        let s = theca::state::State::open(&state).unwrap();
        theca::update::set_mode(&s, theca::update::Mode::Auto).unwrap();
        let mut app = Command::new(&r.appimage)
            .env("APPIMAGE", &r.appimage)
            .env("XDG_CONFIG_HOME", config_home())
            .arg("--state")
            .arg(&state)
            .args(["--manifest", &r.manifest, "--background"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        started_again(&r, app.id(), &state);
        let _ = app.kill();
        let _ = app.wait();
    }

    /// No display (a server, over ssh), the state taken by `theca run`:
    /// no app to hand over to, `theca update` installs itself, says so.
    #[tokio::test(flavor = "multi_thread")]
    async fn theca_update_without_a_display_installs_itself() {
        let _one = ONE_APP.lock().await;
        let r = release();
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("state.sqlite");
        let s = theca::state::State::open(&state).unwrap();
        theca::update::set_mode(&s, theca::update::Mode::Off).unwrap();
        let mut run = Command::new(&r.appimage)
            .arg("--state")
            .arg(&state)
            .arg("run")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        wait("theca run started", || taken(&state));
        let mut headless = Command::new(&r.appimage);
        headless.env_remove("DISPLAY").env_remove("WAYLAND_DISPLAY");
        let (ok, said) = update_from(&r, &state, headless);
        assert!(ok, "{said}");
        assert!(
            said.contains("no app to hand this to: installing here"),
            "{said}"
        );
        assert!(std::fs::read(&r.appimage).unwrap().ends_with(MARKER));
        let _ = run.kill();
        let _ = run.wait();
    }
}

/// The usage statistics' question, in the window, after the first sign-in: a card with two
/// equal buttons, asked until it is answered; "Don't send" writes the answer off, and after
/// a restart the card is gone and nothing is sent. "Send" makes an id, shown in Settings.
#[tokio::test(flavor = "multi_thread")]
async fn the_statistics_card_asks_once() {
    let _one = ONE_APP.lock().await;
    let w = world().await;
    let (_dir, state_path, _account) = w.logged_in_unasked("app").await;
    let state = theca::state::State::open(&state_path).unwrap();
    // This one is about the statistics' line: the error reports' is answered
    theca::errors::set(&state, theca::errors::Choice::Off).unwrap();
    assert_eq!(theca::stats::choice(&state).unwrap(), None);

    let (driver, client) = app(&state_path).await;
    shown(&client, "Help improve Theca").await;
    // Two equal buttons (a "Send" and a "Don't send"), and the link to what is sent.
    shown(&client, "Don't send").await;
    shown(&client, "What is sent").await;
    clicked(
        &client,
        "//div[@id='statistics-question']//button[normalize-space()=\"Don't send\"]",
    )
    .await;
    eventually("the answer written", || async {
        theca::stats::choice(&state).unwrap() == Some(theca::stats::Choice::Off)
    })
    .await;
    assert_eq!(theca::stats::installation_id(&state).unwrap(), None);
    // The card is gone.
    eventually("the card gone", || async {
        client.find(Locator::Id("statistics-card")).await.is_err()
    })
    .await;
    client.close().await.unwrap();
    drop(driver);

    // Started again: still gone (answered), and Settings has the switch off, then on.
    let (_driver, client) = app(&state_path).await;
    go(&client, "settings").await;
    assert!(client.find(Locator::Id("statistics-card")).await.is_err());
    let switch = client
        .wait()
        .at_most(Duration::from_secs(30))
        .for_element(Locator::Id("statistics"))
        .await
        .unwrap();
    assert_eq!(
        switch.attr("aria-checked").await.unwrap().as_deref(),
        Some("false")
    );
    switch.click().await.unwrap();
    eventually("the switch turning them on", || async {
        theca::stats::choice(&state).unwrap() == Some(theca::stats::Choice::On)
    })
    .await;
    let id = theca::stats::installation_id(&state)
        .unwrap()
        .expect("an id");
    shown(&client, &id.to_string()).await;
    client.close().await.unwrap();
}

/// The card isn't an answer: closed and started again without one, it is still there, and
/// "Send" is what turns them on (an id, shown in Settings). The app is given a collector
/// nothing listens on, so it can never reach the project's.
#[tokio::test(flavor = "multi_thread")]
async fn the_statistics_card_stays_until_answered_and_send_turns_them_on() {
    let _one = ONE_APP.lock().await;
    let w = world().await;
    let (_dir, state_path, _account) = w.logged_in_unasked("app").await;
    let state = theca::state::State::open(&state_path).unwrap();
    theca::errors::set(&state, theca::errors::Choice::Off).unwrap();
    let dead = common::nothing_listens();
    let args = state_path.to_string_lossy().into_owned();
    let start = || async {
        app_from(
            std::path::Path::new(env!("CARGO_BIN_EXE_theca")),
            &["--state", &args],
            &[("THECA_STATS_URL", std::path::Path::new(&dead))],
        )
        .await
    };

    let (driver, client) = start().await;
    shown(&client, "Help improve Theca").await;
    client.close().await.unwrap();
    drop(driver);
    assert_eq!(
        theca::stats::choice(&state).unwrap(),
        None,
        "closing is no answer"
    );

    let (_driver, client) = start().await;
    shown(&client, "Help improve Theca").await;
    clicked(
        &client,
        "//div[@id='statistics-question']//button[normalize-space()='Send']",
    )
    .await;
    eventually("the answer written", || async {
        theca::stats::choice(&state).unwrap() == Some(theca::stats::Choice::On)
    })
    .await;
    let id = theca::stats::installation_id(&state)
        .unwrap()
        .expect("an id");
    eventually("the card gone", || async {
        client.find(Locator::Id("statistics-card")).await.is_err()
    })
    .await;
    go(&client, "settings").await;
    shown(&client, &id.to_string()).await;
    client.close().await.unwrap();
}

/// The error reports' question, in the window, is a line of the same card, answered on its own:
/// both lines at a first sign-in, each gone once answered, the card with the last; "Send" makes
/// the id Settings shows, and its switch turns them off and on again.
#[tokio::test(flavor = "multi_thread")]
async fn the_card_asks_the_two_questions_each_on_its_own() {
    let _one = ONE_APP.lock().await;
    let w = world().await;
    let (_dir, state_path, _account) = w.logged_in_unasked("app").await;
    let state = theca::state::State::open(&state_path).unwrap();

    let (driver, client) = app(&state_path).await;
    shown(&client, "Help improve Theca").await;
    // Two lines, each with its own equal buttons
    for line in ["statistics-question", "error-reports-question"] {
        client.find(Locator::Id(line)).await.unwrap();
    }
    clicked(
        &client,
        "//div[@id='error-reports-question']//button[normalize-space()='Send']",
    )
    .await;
    eventually("the error reports turned on", || async {
        theca::errors::choice(&state).unwrap() == Some(theca::errors::Choice::On)
    })
    .await;
    let id = theca::errors::error_id(&state)
        .unwrap()
        .expect("an error id");
    // Only the statistics' line is left, the card with it, and the statistics are unanswered
    eventually("the error reports' line gone", || async {
        client
            .find(Locator::Id("error-reports-question"))
            .await
            .is_err()
    })
    .await;
    client
        .find(Locator::Id("statistics-question"))
        .await
        .unwrap();
    assert_eq!(theca::stats::choice(&state).unwrap(), None);
    clicked(
        &client,
        "//div[@id='statistics-question']//button[normalize-space()=\"Don't send\"]",
    )
    .await;
    eventually("the card gone", || async {
        client.find(Locator::Id("statistics-card")).await.is_err()
    })
    .await;

    // Settings: the switch is on and shows the id; off erases it, on again makes another
    go(&client, "settings").await;
    shown(&client, &id.to_string()).await;
    let switch = client
        .wait()
        .at_most(Duration::from_secs(30))
        .for_element(Locator::Id("error-reports"))
        .await
        .unwrap();
    assert_eq!(
        switch.attr("aria-checked").await.unwrap().as_deref(),
        Some("true")
    );
    switch.click().await.unwrap();
    eventually("the switch turning them off", || async {
        theca::errors::choice(&state).unwrap() == Some(theca::errors::Choice::Off)
    })
    .await;
    assert_eq!(theca::errors::error_id(&state).unwrap(), None);
    // The page re-renders after each answer: the switch is found again, off, before it is clicked
    eventually("the switch off", || async {
        match client.find(Locator::Id("error-reports")).await {
            Ok(switch) => switch.attr("aria-checked").await.unwrap().as_deref() == Some("false"),
            Err(_) => false,
        }
    })
    .await;
    let switch = client.find(Locator::Id("error-reports")).await.unwrap();
    switch.click().await.unwrap();
    eventually("the switch turning them on again", || async {
        theca::errors::choice(&state).unwrap() == Some(theca::errors::Choice::On)
    })
    .await;
    assert_ne!(theca::errors::error_id(&state).unwrap(), Some(id));
    client.close().await.unwrap();
    drop(driver);
}

/// The card isn't an answer to either question: the window shown at a first sign-in and closed
/// without a click leaves both unset, with no id, and the card is still there at the next start.
#[tokio::test(flavor = "multi_thread")]
async fn closing_the_card_answers_neither_question() {
    let _one = ONE_APP.lock().await;
    let w = world().await;
    let (_dir, state_path, _account) = w.logged_in_unasked("app").await;
    let state = theca::state::State::open(&state_path).unwrap();

    let (driver, client) = app(&state_path).await;
    shown(&client, "Help improve Theca").await;
    client.close().await.unwrap();
    drop(driver);
    assert_eq!(theca::stats::choice(&state).unwrap(), None);
    assert_eq!(theca::stats::installation_id(&state).unwrap(), None);
    assert_eq!(theca::errors::choice(&state).unwrap(), None);
    assert_eq!(theca::errors::error_id(&state).unwrap(), None);

    let (_driver, client) = app(&state_path).await;
    shown(&client, "Help improve Theca").await;
    for line in ["statistics-question", "error-reports-question"] {
        client.find(Locator::Id(line)).await.unwrap();
    }
    client.close().await.unwrap();
}

/// An app whose statistics were answered by an earlier release, with the error reports not:
/// the card is there with the new line alone. Closed without an answer, it sends nothing and
/// has no id.
#[tokio::test(flavor = "multi_thread")]
async fn an_app_that_answered_the_statistics_is_asked_the_error_reports_alone() {
    let _one = ONE_APP.lock().await;
    let w = world().await;
    let (_dir, state_path, _account) = w.logged_in_unasked("app").await;
    let state = theca::state::State::open(&state_path).unwrap();
    theca::stats::set(&state, theca::stats::Choice::Off).unwrap();

    let (driver, client) = app(&state_path).await;
    shown(&client, "Help improve Theca").await;
    client
        .find(Locator::Id("error-reports-question"))
        .await
        .unwrap();
    assert!(
        client
            .find(Locator::Id("statistics-question"))
            .await
            .is_err()
    );
    client.close().await.unwrap();
    drop(driver);
    assert_eq!(
        theca::errors::choice(&state).unwrap(),
        None,
        "closing is no answer"
    );
    assert_eq!(theca::errors::error_id(&state).unwrap(), None);
}

/// The window runs an engine, so it reports, at its start, while the statistics are on.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread")]
async fn the_window_reports_at_its_start_while_the_statistics_are_on() {
    let _one = ONE_APP.lock().await;
    let w = world().await;
    let collector = common::Collector::start("http://127.0.0.1:9/unused").await;
    let (_dir, state_path, _account) = w.logged_in_unasked("app").await;
    {
        let state = theca::state::State::open(&state_path).unwrap();
        theca::stats::set(&state, theca::stats::Choice::On).unwrap();
        // No update check: it would read GitHub's manifest.
        theca::update::set_mode(&state, theca::update::Mode::Off).unwrap();
    }
    let url = collector.url.clone();
    let state = state_path.to_string_lossy().into_owned();
    let (_driver, client) = app_from(
        std::path::Path::new(env!("CARGO_BIN_EXE_theca")),
        &["--state", &state],
        &[("THECA_STATS_URL", std::path::Path::new(&url))],
    )
    .await;
    let installed = || async { collector.rows("SELECT count(*) FROM installation").await == 1 };
    let mut reported = false;
    for _ in 0..120 {
        if installed().await {
            reported = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    assert!(reported, "the window never reported");
    client.close().await.unwrap();
    collector.stop().await;
}

/// axe-core's source, from the `ui/` dev dependency (read when a test asks: the GUI build needs no
/// `node_modules`).
fn axe_source() -> &'static str {
    static SOURCE: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    SOURCE.get_or_init(|| {
        std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/ui/node_modules/axe-core/axe.min.js"
        ))
        .expect("ui/node_modules/axe-core (npm --prefix ui ci)")
    })
}

/// Runs axe-core in the window as it is, with WCAG 2.2 AA and its best practices: any violation
/// fails. axe is injected through WebDriver, which runs outside the page's CSP.
async fn accessible(client: &Client, what: &str) {
    // A dialog or a sheet still opening is half transparent: its colours are measured when it stops.
    client
        .execute_async(
            "const done = arguments[arguments.length - 1];
             Promise.all(document.getAnimations().map((a) => a.finished)).then(() => done(), () => done());",
            vec![],
        )
        .await
        .unwrap();
    let loaded = client
        .execute("return typeof window.axe === 'function'", vec![])
        .await
        .unwrap();
    if loaded != serde_json::json!(true) {
        client.execute(axe_source(), vec![]).await.unwrap();
    }
    let found = client
        .execute_async(
            "const done = arguments[arguments.length - 1];
             window.axe.run(document, { runOnly: { type: 'tag', values: [
                 'wcag2a', 'wcag2aa', 'wcag21a', 'wcag21aa', 'wcag22aa', 'best-practice'] } })
               .then((r) => done(r.violations.map((v) =>
                   v.id + ' (' + v.impact + '): ' + v.help + '\\n' + v.nodes.map((n) =>
                       '    ' + n.target.join(' ') + '\\n      ' +
                       (n.failureSummary || '').split('\\n').join('\\n      ')).join('\\n'))))
               .catch((e) => done(['axe failed: ' + e]));",
            vec![],
        )
        .await
        .unwrap();
    let violations: Vec<String> = serde_json::from_value(found).unwrap();
    assert!(
        violations.is_empty(),
        "{what}: axe violations\n{}",
        violations.join("\n")
    );
}

/// The Escape key, to whatever has the focus.
async fn escape(client: &Client) {
    client
        .active_element()
        .await
        .unwrap()
        .send_keys("\u{E00C}")
        .await
        .unwrap();
}

/// Every screen and dialog of the window passes axe (theca/computer#164): the sign-in, the code
/// shown while the browser flow waits, the first step, the libraries (with the consent card, a
/// library's details, the add dialog, the confirmation), the activity with an error, the accounts,
/// the settings, and the narrow window. `dark`: the system's dark mode (the page follows it).
async fn the_window_is_accessible(dark: bool) {
    let _one = ONE_APP.lock().await;
    let w = world().await;
    w.upload(&w.library, "hello.txt", b"hello").await;
    let dir = tempfile::tempdir().unwrap();
    // A long folder: its path is wider than the window, so that a row can't show it on one line.
    let folder = dir
        .path()
        .join(format!("{}theca", "a-long-folder-name-".repeat(9)));
    let state = dir.path().join("state.sqlite");
    let state_arg = state.to_string_lossy().into_owned();
    // GTK's theme is what WebKitGTK reads for `prefers-color-scheme`.
    let theme = std::path::Path::new("Adwaita:dark");
    let env: &[(&str, &std::path::Path)] = if dark { &[("GTK_THEME", theme)] } else { &[] };
    let (_driver, client) = app_from(
        std::path::Path::new(env!("CARGO_BIN_EXE_theca")),
        &["--state", &state_arg],
        env,
    )
    .await;
    let is_dark = client
        .execute(
            "return matchMedia('(prefers-color-scheme: dark)').matches",
            vec![],
        )
        .await
        .unwrap();
    assert_eq!(
        is_dark,
        serde_json::json!(dark),
        "the window's colour scheme"
    );

    // The welcome form, then the code shown while the browser's approval is waited for.
    shown(&client, "Welcome to Theca").await;
    accessible(&client, "the welcome screen").await;
    client
        .find(Locator::Id("instance"))
        .await
        .unwrap()
        .send_keys(&w.server.url)
        .await
        .unwrap();
    let field = client.find(Locator::Id("folder")).await.unwrap();
    field.clear().await.unwrap();
    field.send_keys(&folder.to_string_lossy()).await.unwrap();
    clicked(&client, "//button[normalize-space()='Sign in']").await;
    shown(&client, "Waiting for the approval").await;
    accessible(&client, "the code shown while the browser flow waits").await;
    approve(&w).await;

    // The first step, then the libraries.
    shown(&client, "Choose your libraries").await;
    client
        .wait()
        .at_most(Duration::from_secs(30))
        .for_element(Locator::Id(&format!("choice-{}-sync", w.library.id)))
        .await
        .unwrap();
    accessible(&client, "the first step").await;
    // Where this computer can't hold a drive, the reason is text on the page, and what describes
    // the disabled choice (it was a tooltip, out of a keyboard's reach).
    if let Some(why) = theca::drive::unavailable() {
        let note = client.find(Locator::Id("drive-unavailable")).await.unwrap();
        assert!(note.text().await.unwrap().contains(&why.to_string()));
        let drive = client
            .find(Locator::Id(&format!("choice-{}-drive", w.library.id)))
            .await
            .unwrap();
        assert_eq!(
            drive.attr("aria-describedby").await.unwrap().as_deref(),
            Some("drive-unavailable")
        );
    } else {
        // Where a drive can be held there is nothing to explain: no note, no description. (A run
        // that took the other branch is the one checking the reason itself.)
        assert!(client.find(Locator::Id("drive-unavailable")).await.is_err());
        let drive = client
            .find(Locator::Id(&format!("choice-{}-drive", w.library.id)))
            .await
            .unwrap();
        assert_eq!(drive.attr("aria-describedby").await.unwrap(), None);
    }
    client
        .find(Locator::Id(&format!("choice-{}-sync", w.library.id)))
        .await
        .unwrap()
        .click()
        .await
        .unwrap();
    clicked(&client, "//button[normalize-space()='Add']").await;
    shown(&client, "Up to date").await;
    // Signed in by the window: no answer to the statistics yet, so its card is above the page.
    client
        .wait()
        .at_most(Duration::from_secs(30))
        .for_element(Locator::Id("statistics-card"))
        .await
        .unwrap();
    accessible(&client, "the libraries, with the consent card").await;
    // The row's path is shown whole: it wraps, where it was cut off and a hover showed the rest.
    let path = folder.join("Docs").to_string_lossy().into_owned();
    let whole = client
        .execute(
            "const [path] = arguments;
             const el = [...document.querySelectorAll(\"li[data-library='Docs'] span\")]
               .find((s) => s.textContent.trim() === path);
             return !!el && el.scrollWidth <= el.clientWidth
               && getComputedStyle(el).textOverflow !== 'ellipsis';",
            vec![serde_json::json!(path)],
        )
        .await
        .unwrap();
    assert_eq!(
        whole,
        serde_json::json!(true),
        "the library's path is shown whole"
    );

    // A library's details sheet, the add dialog, and the confirmation of a removal.
    clicked(&client, "//li[@data-library='Docs']//button[1]").await;
    client
        .wait()
        .at_most(Duration::from_secs(30))
        .for_element(Locator::Css("[data-slot='sheet-content']"))
        .await
        .unwrap();
    accessible(&client, "a library's details").await;
    escape(&client).await;
    eventually("the sheet closed", || async {
        client
            .find(Locator::Css("[data-slot='sheet-content']"))
            .await
            .is_err()
    })
    .await;
    clicked(&client, "//button[normalize-space()='Add a library…']").await;
    client
        .wait()
        .at_most(Duration::from_secs(30))
        .for_element(Locator::Css("[role='dialog']"))
        .await
        .unwrap();
    accessible(&client, "the add library dialog").await;
    escape(&client).await;
    eventually("the dialog closed", || async {
        client.find(Locator::Css("[role='dialog']")).await.is_err()
    })
    .await;
    clicked(
        &client,
        "//li[@data-library='Docs']//button[contains(@aria-label, '⋯')]",
    )
    .await;
    clicked(&client, "//*[@role='menuitem'][normalize-space()='Remove']").await;
    client
        .wait()
        .at_most(Duration::from_secs(30))
        .for_element(Locator::Css("[role='dialog']"))
        .await
        .unwrap();
    accessible(&client, "the confirmation of a removal").await;
    escape(&client).await;
    eventually("the confirmation closed", || async {
        client.find(Locator::Css("[role='dialog']")).await.is_err()
    })
    .await;

    // A name the server refuses: told on the Activity page, with a count on its button.
    let bad = folder.join("Docs").join("bad:name.txt");
    std::fs::write(&bad, "x").unwrap();
    settle(&bad);
    // The button says how many need attention, in words a reader gets (the count is drawn).
    eventually("the activity button naming its count", || async {
        client
            .find(Locator::Id("nav-activity"))
            .await
            .unwrap()
            .prop("textContent")
            .await
            .unwrap()
            .is_some_and(|text| text.contains("needing attention"))
    })
    .await;
    go(&client, "activity").await;
    shown(&client, "not synced").await;
    accessible(&client, "the activity, with an error").await;

    go(&client, "accounts").await;
    shown(&client, "Add an account").await;
    accessible(&client, "the accounts").await;
    go(&client, "settings").await;
    client
        .wait()
        .at_most(Duration::from_secs(30))
        .for_element(Locator::Id("drive-limit"))
        .await
        .unwrap();
    accessible(&client, "the settings").await;

    // The narrowest window: the sidebar shows its icons only.
    client.set_window_size(520, 640).await.unwrap();
    accessible(&client, "the settings in the narrow window").await;
    go(&client, "activity").await;
    accessible(&client, "the activity in the narrow window").await;
    go(&client, "libraries").await;
    accessible(&client, "the libraries in the narrow window").await;
    client.close().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn the_window_is_accessible_in_light() {
    the_window_is_accessible(false).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_window_is_accessible_in_dark() {
    the_window_is_accessible(true).await;
}

/// Keys to whatever has the focus, WebDriver's codes: Tab `\u{E004}`, Enter `\u{E007}`, Escape
/// `\u{E00C}`, Space `\u{20}`.
async fn press(client: &Client, keys: &str) {
    client
        .active_element()
        .await
        .unwrap()
        .send_keys(keys)
        .await
        .unwrap();
}

/// Whether the focused element satisfies a JavaScript condition on `el`.
async fn focused_is(client: &Client, condition: &str) -> bool {
    let script = format!("const el = document.activeElement; return !!({condition});");
    client.execute(&script, vec![]).await.unwrap() == serde_json::json!(true)
}

/// Tab until the focused element satisfies `condition` (at most 60 presses): how a keyboard user
/// gets there.
async fn tab_to(client: &Client, condition: &str) {
    for _ in 0..60 {
        press(client, "\u{E004}").await;
        if focused_is(client, condition).await {
            return;
        }
    }
    panic!("never reached by Tab: {condition}");
}

/// The focused element's outline: drawn, at least 2px, and 3:1 against the page (WCAG 1.4.11, which
/// axe doesn't measure). Colours go through a canvas, which turns any syntax and alpha into the
/// pixel the eye gets.
async fn outline_is_readable(client: &Client, what: &str) {
    let found = client
        .execute_async(
            "const done = arguments[arguments.length - 1];
             (async () => {
               const el = document.activeElement;
               await Promise.all(el.getAnimations().map((a) => a.finished));
               const canvas = document.createElement('canvas');
               canvas.width = canvas.height = 1;
               const ctx = canvas.getContext('2d');
               const paint = (...layers) => {
                 ctx.clearRect(0, 0, 1, 1);
                 for (const c of layers) { ctx.fillStyle = c; ctx.fillRect(0, 0, 1, 1); }
                 return Array.from(ctx.getImageData(0, 0, 1, 1).data).slice(0, 3);
               };
               const light = ([r, g, b]) => {
                 const [lr, lg, lb] = [r, g, b].map((v) => {
                   const c = v / 255;
                   return c <= 0.04045 ? c / 12.92 : Math.pow((c + 0.055) / 1.055, 2.4);
                 });
                 return 0.2126 * lr + 0.7152 * lg + 0.0722 * lb;
               };
               const style = getComputedStyle(el);
               const page = getComputedStyle(document.body).backgroundColor;
               const a = light(paint(page));
               const b = light(paint(page, style.outlineColor));
               return { style: style.outlineStyle, width: parseFloat(style.outlineWidth),
                        ratio: (Math.max(a, b) + 0.05) / (Math.min(a, b) + 0.05) };
             })().then(done);",
            vec![],
        )
        .await
        .unwrap();
    assert_eq!(found["style"], "solid", "{what}: an outline ({found})");
    assert!(
        found["width"].as_f64().unwrap() >= 2.0,
        "{what}: 2px ({found})"
    );
    assert!(
        found["ratio"].as_f64().unwrap() >= 3.0,
        "{what}: 3:1 ({found})"
    );
}

/// The sidebar's pages are reached with Tab and opened with Enter, and the one shown says so.
#[tokio::test(flavor = "multi_thread")]
async fn the_sidebar_pages_are_reached_by_keyboard() {
    let _one = ONE_APP.lock().await;
    let w = world().await;
    let (_dir, state_path, _account) = w.logged_in("app").await;
    let (_driver, client) = app(&state_path).await;
    shown(&client, "Libraries").await;
    for (page, heading) in [
        ("activity", "Activity"),
        ("accounts", "Accounts"),
        ("settings", "Settings"),
        ("libraries", "Libraries"),
    ] {
        tab_to(&client, &format!("el.id === 'nav-{page}'")).await;
        // The ring of the focused button is drawn and readable, in the window's colours.
        outline_is_readable(&client, &format!("the {page} button")).await;
        press(&client, "\u{E007}").await;
        eventually("the page's heading", || async {
            client
                .execute(
                    &format!(
                        "return document.querySelector('h1')?.textContent === '{heading}' \
                         && document.getElementById('nav-{page}').getAttribute('aria-current') === 'page'"
                    ),
                    vec![],
                )
                .await
                .unwrap()
                == serde_json::json!(true)
        })
        .await;
    }
    client.close().await.unwrap();
}

/// A library is added through the dialog with the keyboard alone, and the focus is back on the
/// button that opened it.
#[tokio::test(flavor = "multi_thread")]
async fn a_library_is_added_by_keyboard() {
    let _one = ONE_APP.lock().await;
    let w = world().await;
    let (_dir, state_path, _account) = w.logged_in("app").await;
    let state = theca::state::State::open(&state_path).unwrap();
    let folder = state.accounts().unwrap()[0].default_folder.clone();
    let (_driver, client) = app(&state_path).await;
    shown(&client, "Add a library…").await;
    tab_to(
        &client,
        "el.tagName === 'BUTTON' && el.textContent.includes('Add a library')",
    )
    .await;
    outline_is_readable(&client, "a button").await;
    press(&client, "\u{E007}").await;
    shown(&client, "Libraries of").await;
    tab_to(&client, "el.getAttribute('aria-label') === 'Sync Docs'").await;
    press(&client, "\u{E007}").await;
    eventually("the library added in the default folder", || async {
        state
            .pairs()
            .unwrap()
            .iter()
            .any(|p| p.library == w.library.id && p.path == folder.join("Docs"))
    })
    .await;
    eventually(
        "the dialog closed, the focus back on its button",
        || async {
            focused_is(
                &client,
                "el.tagName === 'BUTTON' && el.textContent.includes('Add a library')",
            )
            .await
        },
    )
    .await;
    client.close().await.unwrap();
}

/// A library's details open with Enter and close with Escape, and the focus is back on its row.
#[tokio::test(flavor = "multi_thread")]
async fn a_librarys_details_open_and_close_by_keyboard() {
    let _one = ONE_APP.lock().await;
    let w = world().await;
    let (_dir, state_path, account) = w.logged_in("app").await;
    let state = theca::state::State::open(&state_path).unwrap();
    theca::ops::add(
        &state,
        &account,
        "Docs",
        None,
        false,
        theca::state::Mode::Sync,
    )
    .await
    .unwrap();
    let (_driver, client) = app(&state_path).await;
    let row = "el.tagName === 'BUTTON' && el.getAttribute('aria-haspopup') === 'dialog' \
               && el.closest('li')?.dataset.library === 'Docs'";
    shown(&client, "Docs").await;
    tab_to(&client, row).await;
    press(&client, "\u{E007}").await;
    client
        .wait()
        .at_most(Duration::from_secs(30))
        .for_element(Locator::Css("[data-slot='sheet-content']"))
        .await
        .unwrap();
    escape(&client).await;
    eventually("the sheet closed", || async {
        client
            .find(Locator::Css("[data-slot='sheet-content']"))
            .await
            .is_err()
    })
    .await;
    eventually("the focus back on the row", || async {
        focused_is(&client, row).await
    })
    .await;
    client.close().await.unwrap();
}

/// A setting is changed with Space on its switch, and saved.
#[tokio::test(flavor = "multi_thread")]
async fn a_setting_is_changed_by_keyboard() {
    let _one = ONE_APP.lock().await;
    let w = world().await;
    let (_dir, state_path, _account) = w.logged_in("app").await;
    let state = theca::state::State::open(&state_path).unwrap();
    assert_eq!(
        theca::stats::choice(&state).unwrap(),
        Some(theca::stats::Choice::Off)
    );
    let (_driver, client) = app(&state_path).await;
    go(&client, "settings").await;
    tab_to(&client, "el.id === 'statistics'").await;
    outline_is_readable(&client, "a switch").await;
    press(&client, " ").await;
    eventually("the switch turning them on", || async {
        theca::stats::choice(&state).unwrap() == Some(theca::stats::Choice::On)
    })
    .await;
    client.close().await.unwrap();
}
