//! The usage statistics (sprint Usage statistics): the question asked once, the daily report
//! to the real collector (its crate, in this process), and the erasure, once, when they are
//! turned off.

mod common;

use std::path::Path;
use std::time::Duration;

use common::{answering, nothing_listens, slow};
use theca::state::{Account, Mode, NewLibraries, Pair, Password, State};
use theca::stats::{self, Choice};
use uuid::Uuid;

fn state_in(dir: &Path) -> State {
    State::open(&dir.join("state.sqlite")).unwrap()
}

fn account(n: u128) -> Account {
    Account {
        id: 0,
        instance: format!("https://cloud{n}.example"),
        uuid: Uuid::from_u128(n),
        email: format!("a{n}@example.com"),
        device: "laptop".into(),
        password: Password::InState("an app password".into()),
        default_folder: "/home/user/theca".into(),
        new_libraries: NewLibraries::Silent,
        auto_sync_limit: 0,
        signed_out: false,
    }
}

fn pair(account: i64, n: u128, mode: Mode) -> Pair {
    Pair {
        id: 0,
        account,
        library: Uuid::from_u128(n),
        root: Uuid::from_u128(n + 1000),
        library_name: format!("Library {n}"),
        path: format!("/home/user/theca/{n}").into(),
        root_file_id: None,
        position: None,
        position_event: None,
        paused: false,
        stop: None,
        writable: true,
        activity: "waiting".into(),
        error: None,
        synced_at: None,
        mode,
    }
}

/// Two accounts, three synced folders and a drive.
fn computer(state: &State) {
    let a = state.save_account(&account(1)).unwrap();
    let b = state.save_account(&account(2)).unwrap();
    for (account, n, mode) in [
        (a, 10, Mode::Sync),
        (a, 11, Mode::Sync),
        (b, 12, Mode::Sync),
        (b, 13, Mode::Drive),
    ] {
        state.add_pair(&pair(account, n, mode)).unwrap();
    }
}

/// Turning them on makes an id, off erases it and gives it back; on again, another.
#[test]
fn the_answer_is_stored_and_off_gives_the_id_back() {
    let dir = tempfile::tempdir().unwrap();
    let state = state_in(dir.path());
    assert_eq!(stats::choice(&state).unwrap(), None);
    assert_eq!(stats::installation_id(&state).unwrap(), None);

    assert_eq!(stats::set(&state, Choice::On).unwrap(), None);
    assert_eq!(stats::choice(&state).unwrap(), Some(Choice::On));
    let first = stats::installation_id(&state).unwrap().expect("an id");
    // On again keeps it.
    stats::set(&state, Choice::On).unwrap();
    assert_eq!(stats::installation_id(&state).unwrap(), Some(first));

    assert_eq!(stats::set(&state, Choice::Off).unwrap(), Some(first));
    assert_eq!(stats::choice(&state).unwrap(), Some(Choice::Off));
    assert_eq!(stats::installation_id(&state).unwrap(), None);
    // Off with none gives nothing back.
    assert_eq!(stats::set(&state, Choice::Off).unwrap(), None);

    // Another time on: a new installation, unrelated to the first.
    stats::set(&state, Choice::On).unwrap();
    let second = stats::installation_id(&state).unwrap().expect("an id");
    assert_ne!(first, second);
}

/// The question: `y` and `yes` are yes; everything else, and no answer, is no.
#[test]
fn only_yes_is_yes() {
    for (input, expected) in [
        ("y\n", Choice::On),
        ("Y\n", Choice::On),
        ("yes\n", Choice::On),
        (" YES \n", Choice::On),
        ("\n", Choice::Off),
        ("n\n", Choice::Off),
        ("no\n", Choice::Off),
        ("yep\n", Choice::Off),
        ("sure\n", Choice::Off),
        ("", Choice::Off),
    ] {
        let mut output = Vec::new();
        let answer = stats::ask(&mut input.as_bytes(), &mut output);
        assert_eq!(answer, expected, "{input:?}");
        let question = String::from_utf8(output).unwrap();
        assert!(question.contains("[y/N]"), "{question}");
        assert!(question.contains("never your files"), "{question}");
    }
}

/// `theca login`'s question, once: asked on a terminal, never without one, never with
/// `--no-statistics`, and not again once answered.
#[test]
fn login_asks_once_and_only_on_a_terminal() {
    let settle = |state: &State, flag: bool, interactive: bool, input: &str| {
        let mut output = Vec::new();
        let answered =
            stats::settle(state, flag, interactive, &mut input.as_bytes(), &mut output).unwrap();
        (answered, String::from_utf8(output).unwrap())
    };

    // A terminal, "y": on, with an id.
    let dir = tempfile::tempdir().unwrap();
    let state = state_in(dir.path());
    let (answered, asked) = settle(&state, false, true, "y\n");
    assert_eq!(answered, Some(Choice::On));
    assert!(asked.contains("[y/N]"));
    assert!(stats::installation_id(&state).unwrap().is_some());
    // Not asked again, whatever is typed.
    let (answered, asked) = settle(&state, false, true, "n\n");
    assert_eq!((answered, asked.as_str()), (None, ""));
    assert_eq!(stats::choice(&state).unwrap(), Some(Choice::On));

    // A terminal, "n", and no answer: off, no id.
    for input in ["n\n", ""] {
        let dir = tempfile::tempdir().unwrap();
        let state = state_in(dir.path());
        let (answered, _) = settle(&state, false, true, input);
        assert_eq!(answered, Some(Choice::Off), "{input:?}");
        assert_eq!(stats::installation_id(&state).unwrap(), None);
    }

    // The flag: off without a question, though "y" is waiting on the terminal.
    let dir = tempfile::tempdir().unwrap();
    let state = state_in(dir.path());
    let (answered, asked) = settle(&state, true, true, "y\n");
    assert_eq!((answered, asked.as_str()), (Some(Choice::Off), ""));
    assert_eq!(stats::installation_id(&state).unwrap(), None);

    // No terminal: off without a question.
    let dir = tempfile::tempdir().unwrap();
    let state = state_in(dir.path());
    let (answered, asked) = settle(&state, false, false, "y\n");
    assert_eq!((answered, asked.as_str()), (Some(Choice::Off), ""));
    assert_eq!(stats::choice(&state).unwrap(), Some(Choice::Off));
}

/// A drive isn't a synced folder: each is counted in its own.
#[test]
fn drives_are_counted_apart_from_synced_folders() {
    let dir = tempfile::tempdir().unwrap();
    let state = state_in(dir.path());
    let a = state.save_account(&account(1)).unwrap();
    for (n, mode) in [(10, Mode::Sync), (11, Mode::Drive), (12, Mode::Drive)] {
        state.add_pair(&pair(a, n, mode)).unwrap();
    }
    let counts = stats::counts(&state).unwrap();
    assert_eq!(counts["accounts"], "1");
    assert_eq!(counts["sync_pairs"], "1");
    assert_eq!(counts["drives"], "2-10");
}

/// Nothing is sent without a "yes": not asked yet, and off, report nothing.
#[tokio::test]
async fn without_a_yes_nothing_is_sent() {
    let (collector, asked) = answering("HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n");
    let dir = tempfile::tempdir().unwrap();
    let state = state_in(dir.path());
    computer(&state);
    assert!(
        !stats::report_due(&state, &collector).await,
        "not asked yet"
    );
    stats::set(&state, Choice::Off).unwrap();
    assert!(!stats::report_due(&state, &collector).await, "off");
    assert_eq!(asked.load(std::sync::atomic::Ordering::SeqCst), 0);
}

/// A report a day, even when it can't be sent: the day is written first, and not retried.
#[tokio::test]
async fn a_report_is_attempted_once_a_day_whatever_becomes_of_it() {
    let dir = tempfile::tempdir().unwrap();
    let state = state_in(dir.path());
    computer(&state);
    stats::set(&state, Choice::On).unwrap();
    let dead = nothing_listens();
    let today = chrono::NaiveDate::from_ymd_opt(2026, 11, 27).unwrap();
    assert!(stats::report_on(&state, &dead, today).await, "tried");
    assert!(
        !stats::report_on(&state, &dead, today).await,
        "not again today"
    );
    let tomorrow = today.succ_opt().unwrap();
    assert!(
        stats::report_on(&state, &dead, tomorrow).await,
        "the next day"
    );
    assert!(!stats::report_on(&state, &dead, tomorrow).await);
    // Off then on, the same day: a new installation, which reports at once.
    stats::set(&state, Choice::Off).unwrap();
    stats::set(&state, Choice::On).unwrap();
    assert!(
        stats::report_on(&state, &dead, tomorrow).await,
        "a new installation reports at once"
    );
}

/// Turned off while a report is on its way: the erasure may have got to the collector before
/// the report did, so the report that finds its installation gone erases it again, once.
#[tokio::test]
async fn a_report_in_flight_when_they_are_turned_off_is_erased_after_it() {
    let (collector, seen) = slow(
        Duration::from_secs(2),
        "HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
    );
    let dir = tempfile::tempdir().unwrap();
    let state = state_in(dir.path());
    computer(&state);
    stats::set(&state, Choice::On).unwrap();
    let id = stats::installation_id(&state).unwrap().unwrap();
    let today = chrono::NaiveDate::from_ymd_opt(2026, 11, 27).unwrap();
    let path = dir.path().to_owned();
    let url = collector.clone();
    let report = tokio::spawn(async move {
        stats::report_on(&state_in(&path), &url, today).await;
    });
    // The report is at the collector, which hasn't answered.
    for _ in 0..100 {
        if !seen.lock().unwrap().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(
        seen.lock().unwrap().as_slice(),
        ["POST /v1/report HTTP/1.1"]
    );
    assert_eq!(stats::set(&state, Choice::Off).unwrap(), Some(id));
    report.await.unwrap();
    assert_eq!(
        seen.lock().unwrap().as_slice(),
        [
            "POST /v1/report HTTP/1.1".to_owned(),
            format!("DELETE /v1/installation/{id} HTTP/1.1")
        ],
        "the report's installation is erased once it is over"
    );
}

/// A report that finishes with the statistics still on erases nothing.
#[tokio::test]
async fn a_report_that_ends_with_the_statistics_on_erases_nothing() {
    let (collector, seen) =
        answering("HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
    let dir = tempfile::tempdir().unwrap();
    let state = state_in(dir.path());
    computer(&state);
    stats::set(&state, Choice::On).unwrap();
    let today = chrono::NaiveDate::from_ymd_opt(2026, 11, 27).unwrap();
    assert!(stats::report_on(&state, &collector, today).await);
    assert_eq!(seen.load(std::sync::atomic::Ordering::SeqCst), 1);
}

#[cfg(target_os = "linux")]
mod collector {
    use super::*;
    use common::Collector;
    use std::process::Command;

    /// The report of a computer with two accounts, three synced folders and a drive, as the
    /// collector stores it: under this installation's id, with this build, and the counts in
    /// their ranges.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_report_holds_the_counts_of_the_state_under_the_installation_id() {
        let collector = Collector::start("http://127.0.0.1:9/unused").await;
        let dir = tempfile::tempdir().unwrap();
        let state = state_in(dir.path());
        computer(&state);
        stats::set(&state, Choice::On).unwrap();
        let id = stats::installation_id(&state).unwrap().unwrap();

        assert!(stats::report_due(&state, &collector.url).await);
        // The same day: no second one.
        assert!(!stats::report_due(&state, &collector.url).await);

        let (uuid, component): (Uuid, String) =
            sqlx::query_as("SELECT uuid, component FROM installation")
                .fetch_one(&collector.db)
                .await
                .unwrap();
        assert_eq!((uuid, component.as_str()), (id, "computer"));
        let (version, os, arch, package, counts): (
            String,
            String,
            String,
            String,
            serde_json::Value,
        ) = sqlx::query_as("SELECT version, os, arch, package, counts FROM report")
            .fetch_one(&collector.db)
            .await
            .unwrap();
        assert_eq!(
            (
                version.as_str(),
                os.as_str(),
                arch.as_str(),
                package.as_str()
            ),
            (
                env!("CARGO_PKG_VERSION"),
                std::env::consts::OS,
                std::env::consts::ARCH,
                "dev"
            )
        );
        assert_eq!(counts["accounts"], "2-10");
        assert_eq!(counts["sync_pairs"], "2-10");
        assert_eq!(counts["drives"], "1");
        assert_eq!(counts["gui"], cfg!(feature = "gui"));
        assert!(counts["service"].is_boolean(), "{counts}");
        assert_eq!(counts["os_version"], stats::os_version());
        // Nothing else: no name, no path, no address.
        let keys: std::collections::BTreeSet<_> =
            counts.as_object().unwrap().keys().cloned().collect();
        assert_eq!(
            keys,
            [
                "accounts",
                "drives",
                "gui",
                "os_version",
                "service",
                "sync_pairs"
            ]
            .map(String::from)
            .into_iter()
            .collect()
        );
        collector.stop().await;
    }

    /// Kills the child however the test ends.
    struct Running(std::process::Child);
    impl Drop for Running {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    /// A `theca run` on a state with `choice` (none: not asked), the collector told by
    /// `THECA_STATS_URL`, and `THECA_SERVICE` as given; held for `seconds`, and the
    /// collector's installations and the `service` of its report (null: none) returned.
    async fn run_for(
        choice: Option<Choice>,
        service: Option<&str>,
        seconds: u64,
    ) -> (i64, serde_json::Value) {
        let collector = Collector::start("http://127.0.0.1:9/unused").await;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.sqlite");
        {
            let state = State::open(&path).unwrap();
            if let Some(choice) = choice {
                stats::set(&state, choice).unwrap();
            }
            // No update check: it would read GitHub's manifest.
            theca::update::set_mode(&state, theca::update::Mode::Off).unwrap();
        }
        let mut command = Command::new(env!("CARGO_BIN_EXE_theca"));
        command
            .arg("--state")
            .arg(&path)
            .arg("run")
            .env("THECA_STATS_URL", &collector.url)
            .env_remove("THECA_SERVICE")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        if let Some(service) = service {
            command.env("THECA_SERVICE", service);
        }
        let _running = Running(command.spawn().unwrap());
        for _ in 0..seconds * 4 {
            if collector.rows("SELECT count(*) FROM installation").await == 1 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        }
        let installations = collector.rows("SELECT count(*) FROM installation").await;
        let counts: Option<serde_json::Value> =
            sqlx::query_scalar("SELECT counts FROM report LIMIT 1")
                .fetch_optional(&collector.db)
                .await
                .unwrap();
        collector.stop().await;
        (
            installations,
            counts.map_or(serde_json::Value::Null, |counts| counts["service"].clone()),
        )
    }

    /// `theca run` runs an engine, so it reports, at its start, while they are on: as a
    /// service when `THECA_SERVICE=1` (the unit's), and not otherwise, whatever else the
    /// environment holds.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn theca_run_reports_while_the_statistics_are_on() {
        assert_eq!(run_for(Some(Choice::On), None, 30).await, (1, false.into()));
        assert_eq!(
            run_for(Some(Choice::On), Some("1"), 30).await,
            (1, true.into())
        );
        assert_eq!(
            run_for(Some(Choice::On), Some("0"), 30).await,
            (1, false.into()),
            "only 1 says it"
        );
    }

    /// Not asked, or off: `theca run` sends nothing (it is held long enough for the report
    /// the other test sees at its start).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn theca_run_sends_nothing_without_a_yes() {
        assert_eq!(run_for(None, None, 8).await, (0, serde_json::Value::Null));
        assert_eq!(
            run_for(Some(Choice::Off), None, 8).await,
            (0, serde_json::Value::Null)
        );
    }

    /// Turned off: the id is erased here, the collector is asked once, and what it held is
    /// gone: its installation, its reports, and one departure counted.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn turning_them_off_erases_the_installation_there_once() {
        let collector = Collector::start("http://127.0.0.1:9/unused").await;
        let dir = tempfile::tempdir().unwrap();
        let state = state_in(dir.path());
        computer(&state);
        stats::set(&state, Choice::On).unwrap();
        assert!(stats::report_due(&state, &collector.url).await);
        assert_eq!(collector.rows("SELECT count(*) FROM installation").await, 1);
        assert_eq!(collector.rows("SELECT count(*) FROM departure").await, 0);

        let id = stats::set(&state, Choice::Off).unwrap().expect("its id");
        stats::erase(&collector.url, id).await;
        assert_eq!(collector.rows("SELECT count(*) FROM installation").await, 0);
        assert_eq!(collector.rows("SELECT count(*) FROM report").await, 0);
        assert_eq!(collector.rows("SELECT count(*) FROM departure").await, 1);
        // Nothing is sent afterwards.
        assert!(!stats::report_due(&state, &collector.url).await);
        assert_eq!(collector.rows("SELECT count(*) FROM installation").await, 0);
        collector.stop().await;
    }

    /// `theca statistics`, as a user runs it: on makes an id, off erases it at the
    /// collector once, and a collector that never answers costs 10 seconds at most and
    /// still leaves nothing here.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_command_turns_them_on_and_off() {
        let collector = Collector::start("http://127.0.0.1:9/unused").await;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.sqlite");
        let run = |args: Vec<&'static str>, url: String| {
            let path = path.clone();
            tokio::task::spawn_blocking(move || {
                let out = Command::new(env!("CARGO_BIN_EXE_theca"))
                    .arg("--state")
                    .arg(&path)
                    .args(&args)
                    .env("THECA_STATS_URL", url)
                    .output()
                    .unwrap();
                (
                    out.status.code().unwrap(),
                    String::from_utf8_lossy(&out.stdout).into_owned(),
                )
            })
        };

        let (code, out) = run(vec!["statistics"], collector.url.clone())
            .await
            .unwrap();
        assert_eq!(code, 0);
        assert!(out.contains("not asked yet"), "{out}");
        let (code, out) = run(vec!["statistics", "on"], collector.url.clone())
            .await
            .unwrap();
        assert_eq!(code, 0);
        let id = stats::installation_id(&State::open(&path).unwrap())
            .unwrap()
            .expect("an id");
        assert!(out.contains(&format!("on, as installation {id}")), "{out}");
        let (_, status) = run(vec!["status"], collector.url.clone()).await.unwrap();
        assert!(
            status.contains(&format!("Usage statistics: on, as installation {id}")),
            "{status}"
        );

        // A report from this installation, then the command erases it at the collector.
        assert!(stats::report_due(&State::open(&path).unwrap(), &collector.url).await);
        assert_eq!(collector.rows("SELECT count(*) FROM installation").await, 1);
        let (code, out) = run(vec!["statistics", "off"], collector.url.clone())
            .await
            .unwrap();
        assert_eq!((code, out.trim()), (0, "Usage statistics: off"));
        assert_eq!(collector.rows("SELECT count(*) FROM installation").await, 0);
        assert_eq!(collector.rows("SELECT count(*) FROM departure").await, 1);
        let state = State::open(&path).unwrap();
        assert_eq!(stats::installation_id(&state).unwrap(), None);

        // On again, then off with a collector that takes the request and never answers:
        // the command succeeds within its 10 seconds, the id is gone here all the same.
        run(vec!["statistics", "on"], collector.url.clone())
            .await
            .unwrap();
        assert!(
            stats::installation_id(&State::open(&path).unwrap())
                .unwrap()
                .is_some(),
            "turned on, it has an id to erase"
        );
        let silent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let silent_url = format!("http://{}", silent.local_addr().unwrap());
        // Held open far past the 10 seconds (a thread left to end with the process): a
        // request without its own timeout would wait for it.
        std::thread::spawn(move || {
            let _held: Vec<_> = silent.incoming().take(1).collect();
            std::thread::sleep(std::time::Duration::from_secs(40));
        });
        let started = std::time::Instant::now();
        let (code, _) = run(vec!["statistics", "off"], silent_url).await.unwrap();
        let waited = started.elapsed();
        assert_eq!(code, 0);
        assert!(waited < std::time::Duration::from_secs(25), "{waited:?}");
        assert!(waited >= std::time::Duration::from_secs(9), "{waited:?}");
        assert_eq!(
            stats::installation_id(&State::open(&path).unwrap()).unwrap(),
            None
        );
        // And nothing is sent afterwards, to anyone.
        assert!(!stats::report_due(&State::open(&path).unwrap(), &collector.url).await);
        assert_eq!(
            collector.rows("SELECT count(*) FROM installation").await,
            0,
            "the real collector heard of this installation"
        );
        collector.stop().await;
    }
}
