//! The error reports (theca/computer#143): the question asked once, the switch and the id, what
//! an event holds when it leaves (in memory, with the real SDK, layers and `before_send`), and
//! what arrives at a real GlitchTip (a project made for each test; none where there is none,
//! `include!("common/glitchtip.rs")`).
//!
//! The SDK, its subscriber and the switch are the process's own: the tests that touch them take
//! turns (`ONE_AT_A_TIME`), each marking its events with a text of its own.

#![allow(dead_code)] // the shared harness has more than these tests use

use std::path::Path;
use std::process::Command;
use std::sync::{Arc, Mutex, MutexGuard, Once};
use std::time::{Duration, Instant};

use sentry::protocol::{Event, User};
use serde_json::{Value, json};
use theca::errors::{self, Choice};
use theca::state::State;
use tracing_subscriber::layer::SubscriberExt;
use uuid::Uuid;

include!("common/glitchtip.rs");

static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());

/// The process's turn, and its subscriber (the layers `main` installs, once).
fn turn() -> MutexGuard<'static, ()> {
    static LOGS: Once = Once::new();
    let turn = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    LOGS.call_once(|| {
        std::mem::forget(theca::logs::init(None));
    });
    turn
}

fn state_in(dir: &Path) -> State {
    State::open(&dir.join("state.sqlite")).unwrap()
}

/// A text no other test's events hold.
fn marker() -> String {
    Uuid::new_v4().simple().to_string()
}

/// An `error!` of Theca's own, as the engine writes them.
fn failure(message: &str) {
    tracing::error!(target: "theca::engine", "{message}");
}

/// What the SDK would send for `f`, in memory: the real layers and `before_send` (the switch
/// is the process's), with a host name and an account that must not leave.
fn captured(f: impl FnOnce()) -> Vec<Event<'static>> {
    let mut options = sentry::ClientOptions::default();
    options.server_name = Some("secret-host".into());
    options.send_default_pii = false;
    options.before_send = Some(Arc::new(errors::before_send));
    sentry::test::with_captured_events_options(
        || {
            sentry::configure_scope(|scope| {
                scope.set_user(Some(User {
                    id: Some("alice-account".into()),
                    email: Some("alice@example.com".into()),
                    ..Default::default()
                }));
            });
            let subscriber = tracing_subscriber::registry()
                .with(errors::error_layer())
                .with(errors::breadcrumb_layer());
            tracing::subscriber::with_default(subscriber, f);
        },
        options,
    )
}

/// Turning them on makes an id, off erases it, on again makes another, unrelated one.
#[test]
fn the_answer_is_stored_and_off_erases_the_id() {
    let _turn = turn();
    let dir = tempfile::tempdir().unwrap();
    let state = state_in(dir.path());
    assert_eq!(errors::choice(&state).unwrap(), None);
    assert_eq!(errors::error_id(&state).unwrap(), None);

    errors::set(&state, Choice::On).unwrap();
    assert_eq!(errors::choice(&state).unwrap(), Some(Choice::On));
    let first = errors::error_id(&state).unwrap().expect("an id");
    // On again keeps it
    errors::set(&state, Choice::On).unwrap();
    assert_eq!(errors::error_id(&state).unwrap(), Some(first));

    errors::set(&state, Choice::Off).unwrap();
    assert_eq!(errors::choice(&state).unwrap(), Some(Choice::Off));
    assert_eq!(errors::error_id(&state).unwrap(), None);

    errors::set(&state, Choice::On).unwrap();
    let second = errors::error_id(&state).unwrap().expect("an id");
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
        ("yep\n", Choice::Off),
        ("", Choice::Off),
    ] {
        let mut output = Vec::new();
        let answer = errors::ask(&mut input.as_bytes(), &mut output);
        assert_eq!(answer, expected, "{input:?}");
        let question = String::from_utf8(output).unwrap();
        assert!(question.contains("[y/N]"), "{question}");
        assert!(question.contains("links removed"), "{question}");
    }
}

/// `theca login`'s question, once: asked on a terminal, never without one, never with
/// `--no-error-reports`, and not again once answered.
#[test]
fn login_asks_once_and_only_on_a_terminal() {
    let _turn = turn();
    let settle = |state: &State, flag: bool, interactive: bool, input: &str| {
        let mut output = Vec::new();
        let answered =
            errors::settle(state, flag, interactive, &mut input.as_bytes(), &mut output).unwrap();
        (answered, String::from_utf8(output).unwrap())
    };

    let dir = tempfile::tempdir().unwrap();
    let state = state_in(dir.path());
    let (answered, asked) = settle(&state, false, true, "y\n");
    assert_eq!(answered, Some(Choice::On));
    assert!(asked.contains("[y/N]"));
    assert!(errors::error_id(&state).unwrap().is_some());
    // Not asked again, whatever is typed
    let (answered, asked) = settle(&state, false, true, "n\n");
    assert_eq!((answered, asked.as_str()), (None, ""));
    assert_eq!(errors::choice(&state).unwrap(), Some(Choice::On));

    // No terminal: no, without a question
    let dir = tempfile::tempdir().unwrap();
    let state = state_in(dir.path());
    let (answered, asked) = settle(&state, false, false, "y\n");
    assert_eq!((answered, asked.as_str()), (Some(Choice::Off), ""));
    assert_eq!(errors::error_id(&state).unwrap(), None);

    // `--no-error-reports` on a terminal: no, without a question
    let dir = tempfile::tempdir().unwrap();
    let state = state_in(dir.path());
    let (answered, asked) = settle(&state, true, true, "y\n");
    assert_eq!((answered, asked.as_str()), (Some(Choice::Off), ""));
    assert_eq!(errors::choice(&state).unwrap(), Some(Choice::Off));
}

/// Nothing is captured until the computer said yes: not before it was asked, not after "no";
/// after "yes", an `error!` of ours leaves under the id, and "no" again stops it.
#[test]
fn nothing_leaves_until_the_computer_said_yes() {
    let _turn = turn();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state.sqlite");
    let state = State::open(&path).unwrap();
    // As `main` starts it: from the settings read before the state is opened
    let _reporting = errors::init(&path, None);

    assert!(captured(|| failure("never asked")).is_empty());
    errors::set(&state, Choice::Off).unwrap();
    assert!(captured(|| failure("said no")).is_empty());

    errors::set(&state, Choice::On).unwrap();
    let id = errors::error_id(&state).unwrap().unwrap();
    let events = captured(|| failure("said yes"));
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].user.as_ref().unwrap().id, Some(id.to_string()));

    errors::set(&state, Choice::Off).unwrap();
    assert!(captured(|| failure("said no again")).is_empty());
}

/// The answer given before this process started is the one it reports by: read from the state
/// as `main` reads it, before opening it.
#[test]
fn a_process_starts_with_the_answer_the_state_holds() {
    let _turn = turn();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state.sqlite");
    errors::set(&State::open(&path).unwrap(), Choice::On).unwrap();
    errors::set(
        &State::open(&dir.path().join("other.sqlite")).unwrap(),
        Choice::Off,
    )
    .unwrap();

    let _reporting = errors::init(&path, None);
    assert_eq!(captured(|| failure("on at start")).len(), 1);
    let _reporting = errors::init(&dir.path().join("other.sqlite"), None);
    assert!(captured(|| failure("off at start")).is_empty());
}

/// What leaves holds no host, no account, no request, no path and no address; the warnings
/// before it are its breadcrumbs, redacted too; only Theca's own crates report.
#[test]
fn an_error_of_ours_leaves_redacted_with_no_host_and_no_account() {
    let _turn = turn();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state.sqlite");
    let state = State::open(&path).unwrap();
    let _reporting = errors::init(&path, None);
    errors::set(&state, Choice::On).unwrap();
    let id = errors::error_id(&state).unwrap().unwrap();

    let events = captured(|| {
        tracing::warn!(target: "theca::engine", "scanning /home/alice/Documents");
        tracing::error!(
            target: "theca::engine",
            path = "/home/alice/private.txt",
            "failed for alice@example.com: https://cloud.example/secret/token at 192.168.1.20"
        );
        // Another crate's: never
        tracing::error!(target: "hyper::proto", "a request to alice@example.com");
        // Theca's other crates: yes
        tracing::error!(target: "theca_client::api", "a client failure");
    });
    assert_eq!(events.len(), 2, "{events:?}");
    let json = serde_json::to_string(&events[0]).unwrap();
    for private in [
        "alice",
        "secret-host",
        "private.txt",
        "cloud.example",
        "192.168",
        "token",
    ] {
        assert!(!json.contains(private), "{private} left in {json}");
    }
    assert!(json.contains("[redacted]"), "{json}");
    assert_eq!(events[0].server_name, None);
    assert_eq!(events[0].request, None);
    assert_eq!(events[0].user.as_ref().unwrap().id, Some(id.to_string()));
    assert_eq!(events[0].user.as_ref().unwrap().email, None);
    assert!(
        events[0]
            .breadcrumbs
            .values
            .iter()
            .any(|b| b.message.as_deref().is_some_and(|m| m.contains("scanning")))
    );
    // Where in our code stays: that is what the report is for
    assert!(json.contains("theca::engine"), "{json}");
}

/// How long 50 `error!` take with the reports off, then on (the state at `path` says yes).
fn burst_without_and_with(path: &Path) -> (Duration, Duration) {
    let state = State::open(path).unwrap();
    let burst = || {
        let started = Instant::now();
        for n in 0..50 {
            failure(&format!("a failure, {n}"));
        }
        started.elapsed()
    };
    errors::set(&state, Choice::Off).unwrap();
    let without = burst();
    errors::set(&state, Choice::On).unwrap();
    (without, burst())
}

/// What the user's files and servers did is a notice, and a notice is a warning: it is never a
/// report, only the breadcrumb of the next one.
#[test]
fn a_notice_is_never_a_report_only_a_breadcrumb() {
    let _turn = turn();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state.sqlite");
    let state = State::open(&path).unwrap();
    errors::set(&state, Choice::On).unwrap();
    let _reporting = errors::init(&path, None);

    let notify = |message: &str| {
        state
            .notify(
                None,
                None,
                "error",
                Some("/home/alice/f.txt"),
                message,
                None,
            )
            .unwrap();
    };
    assert!(captured(|| notify("a file was refused")).is_empty());
    let events = captured(|| {
        notify("the disk is full");
        failure("one of ours");
    });
    assert_eq!(events.len(), 1);
    assert!(events[0].breadcrumbs.values.iter().any(|b| {
        b.message
            .as_deref()
            .is_some_and(|m| m.contains("the disk is full"))
    }));
}

/// A GlitchTip that never answers delays nothing: an `error!` returns at once, and the process
/// stops two seconds after what it queued, not ten.
#[test]
fn a_tracker_that_never_answers_delays_nothing() {
    let _turn = turn();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let connections = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counted = connections.clone();
    // Accepts and holds: never reads, never answers
    std::thread::spawn(move || {
        let mut held = Vec::new();
        for stream in listener.incoming().flatten() {
            counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            held.push(stream);
        }
    });
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state.sqlite");
    errors::set(&State::open(&path).unwrap(), Choice::On).unwrap();
    let dsn = format!("http://0123456789abcdef0123456789abcdef@{address}/1");
    let reporting = errors::init(&path, Some(&dsn));

    let (without, with) = burst_without_and_with(&path);
    assert!(
        with < without + Duration::from_secs(1),
        "50 errors took {with:?}, {without:?} without the reports"
    );
    // The SDK did try to send
    let deadline = Instant::now() + Duration::from_secs(10);
    while connections.load(std::sync::atomic::Ordering::SeqCst) == 0 {
        assert!(Instant::now() < deadline, "the SDK never connected");
        std::thread::sleep(Duration::from_millis(50));
    }

    let stopping = Instant::now();
    drop(reporting);
    assert!(
        stopping.elapsed() < Duration::from_secs(4),
        "stopping took {:?}",
        stopping.elapsed()
    );
}

/// An address that refuses connections costs nothing either, and a sync of the process's own
/// work goes on.
#[test]
fn a_tracker_that_refuses_costs_nothing() {
    let _turn = turn();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state.sqlite");
    errors::set(&State::open(&path).unwrap(), Choice::On).unwrap();
    let dsn = format!(
        "{}/1",
        common::nothing_listens().replace("http://", "http://0123456789abcdef0123456789abcdef@")
    );
    let reporting = errors::init(&path, Some(&dsn));
    let (without, with) = burst_without_and_with(&path);
    drop(reporting);
    assert!(
        with < without + Duration::from_secs(1),
        "50 errors took {with:?}, {without:?} without the reports"
    );
}

mod common;

/// The answer given in another process counts at once in a running one: `theca error-reports
/// off` stops a process that was reporting, and `on` starts it, with no restart.
#[test]
fn an_answer_given_elsewhere_counts_in_a_running_process() {
    let _turn = turn();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state.sqlite");
    errors::set(&State::open(&path).unwrap(), Choice::On).unwrap();
    let _reporting = errors::init(&path, None);
    assert_eq!(captured(|| failure("on at start")).len(), 1);

    assert!(
        theca(&path, None, &["error-reports", "off"])
            .status
            .success()
    );
    assert!(captured(|| failure("off, said elsewhere")).is_empty());

    assert!(
        theca(&path, None, &["error-reports", "on"])
            .status
            .success()
    );
    assert_eq!(captured(|| failure("on again, said elsewhere")).len(), 1);
}

/// The messages of an event's breadcrumbs, in order.
fn crumbs(event: &Event<'static>) -> Vec<String> {
    event
        .breadcrumbs
        .values
        .iter()
        .filter_map(|b| b.message.clone())
        .collect()
}

/// A report carries the warnings logged since the "yes", never those from before it
/// (theca/computer#146), the "yes" given in another process included.
#[test]
fn the_warnings_from_before_the_yes_never_ride_on_the_first_report() {
    let _turn = turn();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state.sqlite");
    State::open(&path).unwrap();
    let _reporting = errors::init(&path, None);

    let events = captured(|| {
        tracing::warn!(target: "theca::engine", "before the yes");
        assert!(
            theca(&path, None, &["error-reports", "on"])
                .status
                .success()
        );
        tracing::warn!(target: "theca::engine", "after the yes");
        failure("the first report");
    });
    assert_eq!(events.len(), 1, "{events:?}");
    assert_eq!(crumbs(&events[0]), ["after the yes"], "{events:?}");
}

/// Off, then on again, starts the count again: what was logged in between, or before, is not
/// the reports'.
#[test]
fn turned_off_and_on_again_only_the_warnings_since_the_last_yes_ride() {
    let _turn = turn();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state.sqlite");
    let state = State::open(&path).unwrap();
    let _reporting = errors::init(&path, None);

    let events = captured(|| {
        errors::set(&state, Choice::On).unwrap();
        tracing::warn!(target: "theca::engine", "during the first yes");
        errors::set(&state, Choice::Off).unwrap();
        tracing::warn!(target: "theca::engine", "while it was off");
        errors::set(&state, Choice::On).unwrap();
        tracing::warn!(target: "theca::engine", "since the second yes");
        failure("the report");
    });
    assert_eq!(events.len(), 1, "{events:?}");
    assert_eq!(crumbs(&events[0]), ["since the second yes"], "{events:?}");
}

/// A "yes" given by 1.6.x or older has no time: its warnings are kept (a process of this
/// version started after it), and an older binary reading a state with a time is not our
/// concern here (it ignores the row).
#[test]
fn a_yes_with_no_time_keeps_every_warning() {
    let _turn = turn();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state.sqlite");
    // The state as 1.6.x left it
    seed(
        &path,
        &[
            ("error_reports", "on"),
            ("error_id", &Uuid::new_v4().to_string()),
        ],
    );
    let _reporting = errors::init(&path, None);

    let events = captured(|| {
        tracing::warn!(target: "theca::engine", "a warning");
        failure("a report");
    });
    assert_eq!(events.len(), 1, "{events:?}");
    assert_eq!(crumbs(&events[0]), ["a warning"], "{events:?}");
}

/// A time that can't be read (a state edited by hand, a truncated row) is no reason to let
/// what came before the yes out: it counts as now, and the warnings before it are dropped.
#[test]
fn a_time_that_cannot_be_read_drops_every_warning() {
    let _turn = turn();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state.sqlite");
    seed(
        &path,
        &[
            ("error_reports", "on"),
            ("error_id", &Uuid::new_v4().to_string()),
            ("error_reports_since", "yesterday, around noon"),
        ],
    );
    let _reporting = errors::init(&path, None);

    let events = captured(|| {
        tracing::warn!(target: "theca::engine", "a warning");
        failure("a report");
    });
    assert_eq!(events.len(), 1, "{events:?}");
    assert!(crumbs(&events[0]).is_empty(), "{events:?}");
}

/// An answer interrupted halfway (a write that failed, a process killed) leaves the state
/// with an id and no time, or with an old id and time under an `off`: turning the reports on
/// again starts over, with a new id and a time of now, so nothing from before leaves.
#[test]
fn turning_on_after_an_interrupted_answer_starts_the_count_again() {
    let _turn = turn();
    let old_time = "2020-01-01T00:00:00.000000000Z";
    let old_id = Uuid::new_v4().to_string();
    let read = |path: &Path| State::stored_settings(path);
    let on_over = |rows: &[(&str, &str)]| {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.sqlite");
        seed(&path, rows);
        errors::set(&State::open(&path).unwrap(), Choice::On).unwrap();
        let after = read(&path);
        (after, dir)
    };

    // The id was written, the time was not, and the answer never was
    let (after, _dir) = on_over(&[("error_id", &old_id)]);
    assert!(after.contains_key("error_reports_since"), "{after:?}");
    assert_eq!(after.get("error_reports").map(String::as_str), Some("on"));

    // `off` was written, and erasing the id and the time failed
    let (after, _dir) = on_over(&[
        ("error_reports", "off"),
        ("error_id", &old_id),
        ("error_reports_since", old_time),
    ]);
    assert_ne!(
        after.get("error_reports_since").map(String::as_str),
        Some(old_time)
    );
    assert_ne!(after.get("error_id"), Some(&old_id));
    assert_eq!(after.get("error_reports").map(String::as_str), Some("on"));
}

/// The settings rows as a state left them, written under the schema of a fresh one.
fn seed(path: &Path, rows: &[(&str, &str)]) {
    State::open(path).unwrap();
    let db = rusqlite::Connection::open(path).unwrap();
    for (key, value) in rows {
        db.execute(
            "INSERT INTO setting (key, value) VALUES (?1, ?2)",
            (key, value),
        )
        .unwrap();
    }
}

/// The time of the "yes" is written with the id: a time in UTC, kept while it is on, replaced by
/// a new one when it is turned on again, gone with the id.
#[test]
fn the_time_of_the_yes_lives_and_dies_with_the_id() {
    let _turn = turn();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state.sqlite");
    let state = State::open(&path).unwrap();
    let since = || {
        State::stored_settings(&path)
            .get("error_reports_since")
            .cloned()
    };
    assert_eq!(since(), None, "not asked");

    errors::set(&state, Choice::On).unwrap();
    let first = since().expect("a time with the yes");
    assert!(first.ends_with('Z'), "UTC: {first}");
    chrono::DateTime::parse_from_rfc3339(&first).expect("RFC 3339");
    // On again: the same yes
    errors::set(&state, Choice::On).unwrap();
    assert_eq!(since(), Some(first.clone()));

    errors::set(&state, Choice::Off).unwrap();
    assert_eq!(since(), None, "off erases it with the id");
    errors::set(&state, Choice::On).unwrap();
    let second = since().expect("a new time");
    assert_ne!(first, second);
}

/// What `a_panic_delays_the_exit_by_two_seconds_at_most` runs as its child: a process that
/// reports (or not) to the DSN it is given, and panics.
fn panic_as_the_child(state: &str, dsn: &str) -> ! {
    /// Says, when the unwinding has ended (it is declared first: dropped last, after the
    /// reporting guard), how long it took since the SDK's panic hook ended: what the guard
    /// adds, which timeouts decide and a loaded machine's scheduling hardly does.
    struct Unwound;
    static HOOK_END: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    impl Drop for Unwound {
        fn drop(&mut self) {
            if let Some(at) = HOOK_END.get() {
                eprintln!("UNWOUND_MS={}", at.elapsed().as_millis());
            }
        }
    }
    let _unwound = Unwound;
    let _reporting = errors::init(Path::new(state), Some(dsn).filter(|dsn| !dsn.is_empty()));
    // Around the hook the SDK installed: says how long it took (its event, its flush), and
    // starts the clock of what comes after
    let sdk = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let started = Instant::now();
        sdk(info);
        eprintln!("HOOK_MS={}", started.elapsed().as_millis());
        let _ = HOOK_END.set(Instant::now());
    }));
    failure("about to panic");
    panic!("a panic of the child process");
}

/// A crash with a tracker that never answers: the process exits two seconds later at most than
/// without reporting (the panic hook's flush), not two more for its guard. The test binary
/// runs itself as the child, on the same state.
#[test]
fn a_panic_delays_the_exit_by_two_seconds_at_most() {
    if let (Ok(state), Ok(dsn)) = (
        std::env::var("THECA_TEST_PANIC_STATE"),
        std::env::var("THECA_TEST_PANIC_DSN"),
    ) {
        panic_as_the_child(&state, &dsn);
    }
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let connections = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counted = connections.clone();
    std::thread::spawn(move || {
        let mut held = Vec::new();
        for stream in listener.incoming().flatten() {
            counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            held.push(stream);
        }
    });
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state.sqlite");
    errors::set(&State::open(&path).unwrap(), Choice::On).unwrap();
    let dsn = format!("http://0123456789abcdef0123456789abcdef@{address}/1");

    // The child's own measure: milliseconds from its panic to the end of its unwinding
    let child = |dsn: &str| -> (u64, u64) {
        let out = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "a_panic_delays_the_exit_by_two_seconds_at_most"])
            .env("THECA_TEST_PANIC_STATE", &path)
            .env("THECA_TEST_PANIC_DSN", dsn)
            .output()
            .unwrap();
        assert!(!out.status.success(), "the child panics: {out:?}");
        assert!(
            String::from_utf8_lossy(&out.stdout).contains("a panic of the child process")
                || String::from_utf8_lossy(&out.stderr).contains("a panic of the child process"),
            "the child panicked for another reason: {out:?}"
        );
        // The harness prints what a failing test wrote, on its stdout
        let said = String::from_utf8_lossy(&out.stdout).into_owned();
        let ms = |key: &str| -> u64 {
            said.lines()
                .find_map(|line| line.strip_prefix(key))
                .unwrap_or_else(|| panic!("the child never said {key}: {out:?}"))
                .parse()
                .unwrap()
        };
        (ms("HOOK_MS="), ms("UNWOUND_MS="))
    };
    let without = child("");
    assert_eq!(connections.load(std::sync::atomic::Ordering::SeqCst), 0);
    let with = child(&dsn);
    // The fault happened: the child did try to send
    assert!(
        connections.load(std::sync::atomic::Ordering::SeqCst) >= 1,
        "the child never reached the tracker"
    );
    let ((hook, after), (_, after_without)) = (with, without);
    eprintln!("the hook took {hook} ms, then {after} ms ({after_without} ms without the reports)");
    // The hook waited for the tracker (its flush: two seconds, after the event, which a debug
    // build takes one to two seconds to make: no bound on the whole)...
    assert!(
        hook >= 1500,
        "the hook never waited for the tracker: {hook} ms"
    );
    // ...and the guard adds nothing to it (it would add two seconds, tried)
    assert!(
        after < after_without + 1000,
        "the unwinding took {after} ms after the hook, {after_without} ms without the reports"
    );
}

/// What a tracker is sent: an `error!` arrives redacted, under the id, with no host; and a
/// panic in a tokio task arrives.
// The process's turn is held across the task's end on purpose: the other tests each have a
// thread and a runtime of their own, and wait on it without holding this one.
#[allow(clippy::await_holding_lock)]
#[tokio::test(flavor = "multi_thread")]
async fn an_error_and_a_panic_arrive_at_the_tracker() {
    let Some(tracker) = Glitchtip::from_env() else {
        return;
    };
    let project = tracker.project().await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state.sqlite");
    let state = State::open(&path).unwrap();
    errors::set(&state, Choice::On).unwrap();
    let id = errors::error_id(&state).unwrap().unwrap();
    let (error_marker, panic_marker) = (marker(), marker());

    {
        let _turn = turn();
        let reporting = errors::init(&path, Some(&project.dsn));
        failure(&format!(
            "{error_marker} could not read /home/alice/notes.txt for alice@example.com"
        ));
        let panicked = {
            let panic_marker = panic_marker.clone();
            tokio::spawn(async move { panic!("{panic_marker} in a task") }).await
        };
        assert!(panicked.is_err());
        // What the process does when it ends
        drop(reporting);
    }

    let events = tracker.wait_for_events(&project, 2, 30).await;
    let find = |marker: &str| {
        events
            .iter()
            .find(|e| e.to_string().contains(marker))
            .unwrap_or_else(|| panic!("no event with {marker}: {events:?}"))
            .clone()
    };
    let error = find(&error_marker);
    let text = error.to_string();
    assert!(
        text.contains("[redacted]") && !text.contains("alice"),
        "{text}"
    );
    assert_eq!(error["user"]["id"], id.to_string());
    assert!(!text.contains("server_name"), "{text}");
    // The panic: the task's, with its message
    let panic = find(&panic_marker);
    assert!(panic.to_string().contains("in a task"), "{panic}");
}

/// Nothing reaches the tracker before the answer is yes, nor after it is no; the control event
/// after them, which does, shows the tracker was listening.
#[tokio::test(flavor = "multi_thread")]
async fn nothing_arrives_unless_the_answer_is_on() {
    let Some(tracker) = Glitchtip::from_env() else {
        return;
    };
    let project = tracker.project().await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state.sqlite");
    let state = State::open(&path).unwrap();
    let (never, no, yes) = (marker(), marker(), marker());

    {
        let _turn = turn();
        let reporting = errors::init(&path, Some(&project.dsn));
        failure(&format!("{never} before the question was answered"));
        errors::set(&state, Choice::Off).unwrap();
        failure(&format!("{no} after no"));
        errors::set(&state, Choice::On).unwrap();
        failure(&format!("{yes} after yes"));
        drop(reporting);
    }

    let events = tracker.wait_for_events(&project, 1, 30).await;
    assert_eq!(events.len(), 1, "{events:?}");
    let text = events[0].to_string();
    assert!(text.contains(&yes), "{text}");
    for absent in [never, no] {
        assert!(!text.contains(&absent), "{absent} left: {text}");
    }
}

fn theca(state: &Path, dsn: Option<&str>, args: &[&str]) -> std::process::Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_theca"));
    command
        .arg("--state")
        .arg(state)
        .args(args)
        .env_remove("THECA_ERROR_REPORTS_DSN");
    if let Some(dsn) = dsn {
        command.env("THECA_ERROR_REPORTS_DSN", dsn);
    }
    command.output().unwrap()
}

/// The command: on makes an id and says so, off erases it, on again makes another; `status`
/// says it too.
#[test]
fn the_command_turns_them_on_and_off() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state.sqlite");
    let said = |args: &[&str]| {
        let out = theca(&path, None, args);
        assert!(out.status.success(), "{args:?}: {out:?}");
        String::from_utf8(out.stdout).unwrap()
    };

    assert!(said(&["error-reports"]).contains("not asked yet"));
    let on = said(&["error-reports", "on"]);
    let first: Uuid = on
        .trim()
        .strip_prefix("Error reports: on, as ")
        .expect(&on)
        .parse()
        .unwrap();
    assert_eq!(
        errors::error_id(&State::open(&path).unwrap()).unwrap(),
        Some(first)
    );
    assert!(said(&["status"]).contains(&format!("Error reports: on, as {first}")));

    assert_eq!(said(&["error-reports", "off"]).trim(), "Error reports: off");
    assert_eq!(
        errors::error_id(&State::open(&path).unwrap()).unwrap(),
        None
    );
    let second: Uuid = said(&["error-reports", "on"])
        .trim()
        .strip_prefix("Error reports: on, as ")
        .unwrap()
        .parse()
        .unwrap();
    assert_ne!(first, second);
}

/// `theca error-reports test`: one report arrives; with the reports off it refuses and sends
/// nothing.
#[tokio::test]
async fn the_test_command_sends_one_report_only_while_they_are_on() {
    let Some(tracker) = Glitchtip::from_env() else {
        return;
    };
    let project = tracker.project().await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state.sqlite");

    // Not asked yet: refused, nothing sent
    let out = theca(&path, Some(&project.dsn), &["error-reports", "test"]);
    assert!(!out.status.success(), "{out:?}");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("off"),
        "{out:?}"
    );

    assert!(
        theca(&path, None, &["error-reports", "on"])
            .status
            .success()
    );
    let out = theca(&path, Some(&project.dsn), &["error-reports", "test"]);
    assert!(out.status.success(), "{out:?}");

    let events = tracker.wait_for_events(&project, 1, 30).await;
    assert_eq!(events.len(), 1, "{events:?}");
    assert!(
        events[0].to_string().contains("Theca error report test"),
        "{}",
        events[0]
    );
    let id = errors::error_id(&State::open(&path).unwrap())
        .unwrap()
        .unwrap();
    assert_eq!(events[0]["user"]["id"], id.to_string());
}
