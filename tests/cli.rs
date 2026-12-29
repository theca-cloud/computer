//! What the CLI promises (wiki: Sync client, What the CLI
//! promises from 1.0): its commands and flags,
//! its exit codes (only 0 or not is promised, `USING.md` lists them), and
//! `USING.md` in step with both.

mod common;

use std::collections::BTreeSet;
use std::path::Path;
use std::process::{Command, Output};

use common::*;
use theca::exit;
use theca::state::NewLibraries;
use theca::state::Stop;

fn theca(state: &Path, args: &[&str]) -> Output {
    theca_with(state, args, |c| c)
}

/// `theca`, its command changed by `set` (an output replaced).
fn theca_with(
    state: &Path,
    args: &[&str],
    set: impl FnOnce(&mut Command) -> &mut Command,
) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_theca"));
    command.arg("--state").arg(state).args(args);
    set(&mut command).output().unwrap()
}

fn code(output: &Output) -> u8 {
    output.status.code().expect("exited") as u8
}

/// Invalid arguments (`add` lost `--auto-sync-mb` to `account`), and an
/// error.
#[test]
fn usage_and_errors() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state.sqlite");
    let out = theca(&state, &["add", "Docs", "--auto-sync-mb", "5"]);
    assert_eq!(code(&out), exit::USAGE);
    let out = theca(&state, &["remove-account", "nobody@example.com"]);
    assert_eq!(
        code(&out),
        exit::ERROR,
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// A pipe whose reader has gone before anything was written: what `head`
/// leaves a command that goes on printing.
fn unread() -> std::io::PipeWriter {
    let (reader, writer) = std::io::pipe().unwrap();
    drop(reader);
    writer
}

/// A reader that stops early (`theca status | head`) is no error: nothing
/// panics, and the exit code is the command's own (theca/computer#189).
#[test]
fn a_reader_that_left_is_no_error() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state.sqlite");
    let out = theca_with(&state, &["status"], |c| c.stdout(unread()));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(code(&out), 0, "{stderr}");
    assert!(!stderr.contains("panicked"), "{stderr}");
}

/// A command that fails by itself keeps its own code, its output lost or not:
/// `status` of a stopped folder still says 3.
#[tokio::test(flavor = "multi_thread")]
async fn a_failing_command_keeps_its_code_without_its_output() {
    let w = world().await;
    let mut a = w.device("a").await;
    a.stop().await;
    a.state()
        .set_stopped(a.pair().id, Some(&Stop::LibraryDeleted))
        .unwrap();
    let out = theca_with(&a.state_path, &["status"], |c| c.stdout(unread()));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(code(&out), exit::NOT_SYNCING, "{stderr}");
    #[cfg(target_os = "linux")]
    {
        let full = std::fs::File::options()
            .write(true)
            .open("/dev/full")
            .unwrap();
        let out = theca_with(&a.state_path, &["status"], |c| c.stdout(full));
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(code(&out), exit::NOT_SYNCING, "{stderr}");
        assert!(stderr.contains("stopped syncing"), "{stderr}");
    }
}

/// Nor is an error output nobody reads: an error keeps its code.
#[test]
fn an_error_nobody_reads_keeps_its_code() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state.sqlite");
    let args = ["remove-account", "nobody@example.com"];
    let out = theca_with(&state, &args, |c| c.stderr(unread()));
    assert_eq!(code(&out), exit::ERROR);
}

/// A command whose reader left finishes its work: `pause` says each folder as
/// it pauses it, and pauses them all.
#[tokio::test(flavor = "multi_thread")]
async fn a_command_whose_reader_left_does_its_work() {
    let w = world().await;
    let mut a = w.device("a").await;
    a.stop().await;
    let state = a.state();
    let mut second = a.pair();
    second.library = uuid::Uuid::now_v7();
    second.root = uuid::Uuid::now_v7();
    second.path = a.folder.parent().unwrap().join("second");
    state.add_pair(&second).unwrap();
    let out = theca_with(&a.state_path, &["pause"], |c| c.stdout(unread()));
    assert_eq!(code(&out), 0, "{}", String::from_utf8_lossy(&out.stderr));
    let paused: Vec<bool> = state.pairs().unwrap().iter().map(|p| p.paused).collect();
    assert_eq!(paused, [true, true]);
}

/// Output that can't be written for another reason (a full disk) is an error
/// that says why.
#[cfg(target_os = "linux")]
#[test]
fn output_that_cannot_be_written_is_an_error() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state.sqlite");
    let full = std::fs::File::options()
        .write(true)
        .open("/dev/full")
        .unwrap();
    let out = theca_with(&state, &["status"], |c| c.stdout(full));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(code(&out), exit::ERROR, "{stderr}");
    assert!(
        stderr.contains("the output couldn't be written: No space left on device"),
        "{stderr}"
    );
}

/// A drive takes no folder (theca/computer#94): `add --drive <folder>`, and
/// `--drive --merge`, are refused before anything is written, and say where
/// drives live.
#[tokio::test(flavor = "multi_thread")]
async fn a_drive_takes_no_folder() {
    let w = world().await;
    let (dir, state_path, _account) = w.logged_in("nofolder").await;
    let folder = dir.path().join("elsewhere");
    let folder = folder.to_str().unwrap();
    let library = w.library.name.as_str();
    for args in [
        vec!["add", library, folder, "--drive"],
        vec!["add", library, "--drive", "--merge"],
    ] {
        let out = theca(&state_path, &args);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(code(&out), exit::ERROR, "{args:?}: {stderr}");
        assert!(stderr.contains("drives take no folder"), "{stderr}");
    }
    assert!(
        theca::state::State::open(&state_path)
            .unwrap()
            .pairs()
            .unwrap()
            .is_empty()
    );
    assert!(!std::path::Path::new(folder).exists());
}

/// `drive-limit`: the default until one is set, then that one; a size it
/// can't read is a usage error, and changes nothing.
#[test]
fn the_drive_limit_is_shown_and_set() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state.sqlite");
    let said = |args: &[&str]| {
        let out = theca(&state, args);
        (
            code(&out),
            String::from_utf8_lossy(&out.stdout).into_owned(),
        )
    };
    let (code0, out) = said(&["drive-limit"]);
    assert_eq!(code0, 0);
    assert!(out.contains("(the default"), "{out}");
    assert_eq!(said(&["drive-limit", "1.5GiB"]).0, 0);
    assert_eq!(said(&["drive-limit", "lots"]).0, exit::USAGE);
    let (_, out) = said(&["drive-limit"]);
    assert_eq!(out, "Drives keep up to 1.5 GiB downloaded.\n");
    // As it was given: 20GB reads "20 GB".
    let (_, out) = said(&["drive-limit", "20GB"]);
    assert_eq!(out, "Drives keep up to 20 GB downloaded.\n");
    // Back to the default.
    let (_, out) = said(&["drive-limit", "default"]);
    assert!(out.contains("(the default"), "{out}");
}

/// `logs`: where they are and the defaults; each set; a level or a size it
/// can't read is a usage error; `default` resets; the folder set is where
/// the next command writes.
#[test]
fn the_logs_are_shown_and_set() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state.sqlite");
    let said = |args: &[&str]| {
        let out = theca(&state, args);
        (
            code(&out),
            String::from_utf8_lossy(&out.stdout).into_owned(),
        )
    };
    let defaults = format!(
        "Logs: {} (the default)\n  level info, 14 days kept, up to 100 MB in all\n",
        dir.path().join("logs").display()
    );
    let (code0, out) = said(&["logs"]);
    assert_eq!(code0, 0);
    assert!(out.starts_with(&defaults), "{out}");
    let elsewhere = dir.path().join("elsewhere");
    let (_, out) = said(&[
        "logs",
        "--level",
        "debug",
        "--days",
        "30",
        "--max-size",
        "1GB",
        "--path",
        &elsewhere.to_string_lossy(),
    ]);
    assert!(
        out.starts_with(&format!(
            "Logs: {}\n  level debug, 30 days kept, up to 1 GB in all\n",
            elsewhere.display()
        )),
        "{out}"
    );
    assert!(out.contains("next start"), "{out}");
    assert_eq!(said(&["logs", "--level", "loud"]).0, exit::USAGE);
    assert_eq!(said(&["logs", "--max-size", "lots"]).0, exit::USAGE);
    said(&["logs"]);
    assert!(
        std::fs::read_dir(&elsewhere).is_ok_and(|mut d| d.next().is_some()),
        "the next command writes there"
    );
    let (_, out) = said(&[
        "logs",
        "--level",
        "default",
        "--days",
        "default",
        "--max-size",
        "default",
        "--path",
        "default",
    ]);
    assert!(out.starts_with(&defaults), "{out}");
}

/// `status` fails while a pair isn't syncing, and tells a signed-out account
/// apart.
#[tokio::test(flavor = "multi_thread")]
async fn status_says_what_syncs() {
    let w = world().await;
    let mut a = w.device("a").await;
    w.converge(&[&a]).await;
    a.stop().await;
    assert_eq!(code(&theca(&a.state_path, &["status"])), 0);
    let state = a.state();
    state
        .set_stopped(a.pair().id, Some(&Stop::LibraryDeleted))
        .unwrap();
    let out = theca(&a.state_path, &["status"]);
    assert_eq!(code(&out), exit::NOT_SYNCING);
    assert!(String::from_utf8_lossy(&out.stdout).contains("stopped: library deleted"));
    state.set_signed_out(a.account.id).unwrap();
    let out = theca(&a.state_path, &["status"]);
    assert_eq!(code(&out), exit::SIGNED_OUT);
    assert!(String::from_utf8_lossy(&out.stderr).contains("theca login"));
}

/// While a transfer runs, `status` says how much of it is left, from the row
/// the engine writes (the CLI can't ask a running engine); once the sync is
/// up to date it says no such thing (theca/computer#5).
#[tokio::test(flavor = "multi_thread")]
async fn status_says_what_is_left_while_a_transfer_runs() {
    const MIB: usize = 1024 * 1024;
    let (w, wire) = world_cut().await;
    let mut a = w.device("a").await;
    w.converge(&[&a]).await;
    a.stop().await;
    std::fs::write(a.path("big.bin"), noise(32 * MIB)).unwrap();
    settle(&a.path("big.bin"));
    a.write("small.txt", "hello");
    // Most of it through, then a stall (an upload counts a chunk once the
    // server confirms it: tests/progress.rs).
    wire.budget
        .store(24 * MIB, std::sync::atomic::Ordering::SeqCst);
    a.restart();
    let said = || {
        let out = theca(&a.state_path, &["status"]);
        assert_eq!(code(&out), 0);
        String::from_utf8_lossy(&out.stdout).into_owned()
    };
    eventually("status says what is left", || async {
        a.progress().is_some_and(|c| c.bytes_done > 0) && said().contains(" files left (")
    })
    .await;
    let out = said();
    let line = out.lines().find(|l| l.contains(" files left (")).unwrap();
    assert!(line.contains("syncing, "), "{line}");
    assert!(line.contains(" of 2 files left ("), "{line}");
    assert!(line.ends_with(" of 32 MiB)"), "{line}");

    wire.budget
        .store(usize::MAX, std::sync::atomic::Ordering::SeqCst);
    w.converge(&[&a]).await;
    eventually("the sync is over", || async { a.progress().is_none() }).await;
    let out = said();
    assert!(!out.contains(" left ("), "{out}");
    assert!(out.contains("up to date"), "{out}");
}

/// `status` lists its notices under a heading that says how to dismiss them,
/// each with its number; `dismiss` takes one away, or all, and refuses a
/// number there isn't (theca/computer#119).
#[tokio::test(flavor = "multi_thread")]
async fn notices_are_listed_with_their_numbers_and_dismissed() {
    let w = world().await;
    let mut a = w.device("a").await;
    w.converge(&[&a]).await;
    a.stop().await;
    let state = a.state();
    let seen = || {
        state
            .notices()
            .unwrap()
            .into_iter()
            .map(|n| n.message)
            .collect::<Vec<_>>()
    };
    // None: no heading either.
    state.dismiss_all().unwrap();
    let out = theca(&a.state_path, &["status"]);
    assert!(!String::from_utf8_lossy(&out.stdout).contains("Notices"));

    state
        .notify(Some(a.account.id), None, "info", None, "first", None)
        .unwrap();
    state
        .notify(
            Some(a.account.id),
            None,
            "error",
            Some("x.txt"),
            "second",
            None,
        )
        .unwrap();
    let ids: Vec<i64> = state.notices().unwrap().iter().map(|n| n.id).collect();
    let out = theca(&a.state_path, &["status"]);
    let said = String::from_utf8_lossy(&out.stdout);
    assert!(
        said.contains("Notices (`theca dismiss <number>` or `theca dismiss --all`):"),
        "{said}"
    );
    for id in &ids {
        assert!(
            said.lines()
                .any(|l| l.trim_start().starts_with(&id.to_string())),
            "notice {id} listed with its number: {said}"
        );
    }

    // One, by its number: the others stay.
    let second = state
        .notices()
        .unwrap()
        .into_iter()
        .find(|n| n.message == "second")
        .unwrap()
        .id;
    let out = theca(&a.state_path, &["dismiss", &second.to_string()]);
    assert_eq!(code(&out), 0, "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(seen(), ["first"]);
    // A number there isn't: refused, nothing taken away.
    let out = theca(&a.state_path, &["dismiss", "99999"]);
    assert_ne!(code(&out), 0);
    assert!(String::from_utf8_lossy(&out.stderr).contains("no notice 99999"));
    assert_eq!(seen(), ["first"]);
    // Every one.
    let out = theca(&a.state_path, &["dismiss", "--all"]);
    assert_eq!(code(&out), 0, "{}", String::from_utf8_lossy(&out.stderr));
    assert!(seen().is_empty());
    // Neither a number nor --all: usage.
    let out = theca(&a.state_path, &["dismiss"]);
    assert_eq!(code(&out), exit::USAGE);
}

/// `THECA_NO_KEYRING` set as scripts set a flag (`1`) keeps a script's login
/// out of the keychain, in a child process as a service starts it.
#[tokio::test(flavor = "multi_thread")]
async fn a_script_logs_in_without_the_keychain() {
    let w = world().await;
    let created = w
        .admin
        .create_app_password(&theca_common::api::CreateAppPassword {
            name: "script".into(),
            organization: None,
            library: None,
            read_only: false,
        })
        .await
        .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state.sqlite");
    let out = Command::new(env!("CARGO_BIN_EXE_theca"))
        .arg("--state")
        .arg(&state)
        .args(["login", &w.server.url])
        .env("THECA_TOKEN", &created.password)
        .env("THECA_NO_KEYRING", "1")
        .output()
        .unwrap();
    assert_eq!(code(&out), 0, "{}", String::from_utf8_lossy(&out.stderr));
    let accounts = theca::state::State::open(&state)
        .unwrap()
        .accounts()
        .unwrap();
    assert_eq!(
        accounts[0].password,
        theca::state::Password::InState(created.password)
    );
}

/// A server's login (the app password in the state file) ends by saying what
/// to run for the daemon to start at boot: the user's own `systemctl` line,
/// `sudo`'s caller named rather than root. Linux's unit (a system service).
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread")]
async fn a_login_says_how_to_start_the_daemon_at_boot() {
    let w = world().await;
    let password = || async {
        w.admin
            .create_app_password(&theca_common::api::CreateAppPassword {
                name: "server".into(),
                organization: None,
                library: None,
                read_only: false,
            })
            .await
            .unwrap()
            .password
    };
    let login = |password: String, env: &[(&str, &str)], remove: &[&str]| {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("state.sqlite");
        let mut command = Command::new(env!("CARGO_BIN_EXE_theca"));
        command
            .arg("--state")
            .arg(&state)
            .args(["login", &w.server.url, "--no-keyring"])
            .env("THECA_TOKEN", password);
        for name in remove {
            command.env_remove(name);
        }
        for (name, value) in env {
            command.env(name, value);
        }
        let out = command.output().unwrap();
        assert_eq!(code(&out), 0, "{}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).into_owned()
    };
    let said = login(password().await, &[("USER", "bob")], &["SUDO_USER"]);
    assert!(
        said.contains("sudo systemctl enable --now theca@bob"),
        "{said}"
    );
    // Under `sudo`: the caller, whose state this is, not root.
    let said = login(
        password().await,
        &[("USER", "root"), ("SUDO_USER", "alice")],
        &[],
    );
    assert!(
        said.contains("sudo systemctl enable --now theca@alice"),
        "{said}"
    );
    assert!(!said.contains("theca@root"), "{said}");
    // Nobody to name: no line, and the login still works.
    let said = login(password().await, &[], &["USER", "SUDO_USER"]);
    assert!(!said.contains("systemctl"), "{said}");
}

/// `login` adds nothing: it lists the libraries with the `theca add` lines;
/// libraries new later are `silent`, or `--new-libraries`; `notify` (no
/// window to notify in) is refused. Every library there at login is seen.
#[tokio::test(flavor = "multi_thread")]
async fn a_login_adds_nothing_and_lists() {
    let w = world().await;
    let password = || async {
        w.admin
            .create_app_password(&theca_common::api::CreateAppPassword {
                name: "script".into(),
                organization: None,
                library: None,
                read_only: false,
            })
            .await
            .unwrap()
            .password
    };
    let login = |state: &Path, token: String, new: Option<&str>| {
        let mut c = Command::new(env!("CARGO_BIN_EXE_theca"));
        c.arg("--state").arg(state).args(["login", &w.server.url]);
        if let Some(new) = new {
            c.args(["--new-libraries", new]);
        }
        c.env("THECA_TOKEN", token)
            .env("THECA_NO_KEYRING", "1")
            .output()
            .unwrap()
    };
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state.sqlite");
    let out = login(&state, password().await, None);
    assert_eq!(code(&out), 0, "{}", String::from_utf8_lossy(&out.stderr));
    let said = String::from_utf8_lossy(&out.stdout);
    assert!(said.contains(r#"theca add "Docs""#), "{said}");
    assert!(said.contains("listed only"), "{said}");
    let s = theca::state::State::open(&state).unwrap();
    assert!(s.pairs().unwrap().is_empty());
    let account = &s.accounts().unwrap()[0];
    assert_eq!(account.new_libraries, NewLibraries::Silent);
    assert!(s.seen(account.id).unwrap().contains(&w.library.id));
    // Signed in again: a library shared meanwhile is still new to it.
    let later = w
        .admin
        .create_library(w.organization, "Later")
        .await
        .unwrap();
    let out = login(&state, password().await, None);
    assert_eq!(code(&out), 0, "{}", String::from_utf8_lossy(&out.stderr));
    assert!(!s.seen(account.id).unwrap().contains(&later.id));

    let other = tempfile::tempdir().unwrap();
    let state = other.path().join("state.sqlite");
    let out = login(&state, password().await, Some("drive"));
    assert_eq!(code(&out), 0, "{}", String::from_utf8_lossy(&out.stderr));
    let s = theca::state::State::open(&state).unwrap();
    assert_eq!(s.accounts().unwrap()[0].new_libraries, NewLibraries::Drive);
    let out = login(&state, password().await, Some("notify"));
    assert_eq!(code(&out), exit::USAGE);
    assert!(String::from_utf8_lossy(&out.stderr).contains("needs the app's window"));
}

/// `theca account` shows an account's settings, and changes them.
#[tokio::test(flavor = "multi_thread")]
async fn account_settings() {
    let w = world().await;
    let mut a = w.device("a").await;
    a.stop().await;
    let email = a.account.email.clone();
    let folder = a.folder.parent().unwrap().join("elsewhere");
    let out = theca(
        &a.state_path,
        &[
            "account",
            &email,
            "--folder",
            &folder.to_string_lossy(),
            "--auto-sync-mb",
            "10",
        ],
    );
    assert_eq!(code(&out), 0, "{}", String::from_utf8_lossy(&out.stderr));
    let account = a.state().account(a.account.id).unwrap().unwrap();
    assert_eq!(account.default_folder, folder);
    // 1.0's flag keeps its meaning: synced up to 10 MiB, 0 none.
    assert_eq!(
        (account.new_libraries, account.auto_sync_limit),
        (NewLibraries::Sync, 10 * 1024 * 1024)
    );
    assert!(String::from_utf8_lossy(&out.stdout).contains("10 MiB"));
    let out = theca(&a.state_path, &["account", &email, "--auto-sync-mb", "0"]);
    assert_eq!(code(&out), 0);
    let account = a.state().account(a.account.id).unwrap().unwrap();
    assert_eq!(account.new_libraries, NewLibraries::Silent);
    assert_eq!(account.default_folder, folder);
    assert!(String::from_utf8_lossy(&out.stdout).contains("listed only"));
    // The new flags: what new libraries do, and the size, 0 for none.
    let out = theca(
        &a.state_path,
        &[
            "account",
            &email,
            "--new-libraries",
            "drive",
            "--auto-sync-limit",
            "0",
        ],
    );
    assert_eq!(code(&out), 0, "{}", String::from_utf8_lossy(&out.stderr));
    let account = a.state().account(a.account.id).unwrap().unwrap();
    assert_eq!(
        (account.new_libraries, account.auto_sync_limit),
        (NewLibraries::Drive, 0)
    );
    assert!(String::from_utf8_lossy(&out.stdout).contains("added as drives"));
    let out = theca(
        &a.state_path,
        &["account", &email, "--new-libraries", "loud"],
    );
    assert_eq!(code(&out), exit::USAGE);
}

/// A section of `USING.md`: the first cell of each row of its table.
fn using(section: &str) -> BTreeSet<String> {
    let using =
        std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("USING.md")).unwrap();
    let heading = |l: &str| l.starts_with('#');
    let body: Vec<&str> = using
        .lines()
        .skip_while(|l| !(heading(l) && l.trim_start_matches('#').trim() == section))
        .skip(1)
        .take_while(|l| !heading(l))
        .collect();
    assert!(!body.is_empty(), "USING.md has no {section}");
    body.iter()
        .filter_map(|l| l.strip_prefix("| "))
        .filter_map(|l| l.split(" |").next())
        .map(|cell| cell.trim_matches('`').to_owned())
        .filter(|cell| !cell.is_empty() && cell != "Code" && cell != "Variable")
        .collect()
}

/// `USING.md` lists every exit code there is, and only those.
#[test]
fn using_lists_the_exit_codes() {
    let mut codes: BTreeSet<String> = exit::ALL.iter().map(u8::to_string).collect();
    codes.insert("0".into());
    assert_eq!(using("Exit codes"), codes);
}

/// `USING.md` lists every environment variable the CLI reads, and only those.
#[test]
fn using_lists_the_environment_variables() {
    let help = |args: &[&str]| {
        let out = Command::new(env!("CARGO_BIN_EXE_theca"))
            .args(args)
            .output()
            .unwrap();
        String::from_utf8(out.stdout).unwrap()
    };
    let main = help(&["--help"]);
    let commands = main
        .split("Commands:\n")
        .nth(1)
        .unwrap()
        .lines()
        .take_while(|l| !l.is_empty())
        .filter_map(|l| l.split_whitespace().next())
        .filter(|c| *c != "help");
    let mut texts = vec![main.clone()];
    texts.extend(commands.map(|c| help(&[c, "--help"])));
    let mut variables: BTreeSet<String> = texts
        .iter()
        .flat_map(|t| t.split("[env: ").skip(1))
        .map(|v| v.split(['=', ']']).next().unwrap().to_owned())
        .collect();
    // The log's filter: tracing's, not clap's.
    variables.insert("RUST_LOG".into());
    // The update check's collector: read where the check is made, not by clap.
    variables.insert("THECA_STATS_URL".into());
    // The service's unit sets it; the usage report reads it, not clap.
    variables.insert("THECA_SERVICE".into());
    // WebKit's, which the Linux app sets on NVIDIA's driver (src/gui.rs), not clap.
    variables.insert("WEBKIT_DISABLE_DMABUF_RENDERER".into());
    assert_eq!(using("Environment variables"), variables);
}

/// The unit `USING.md` gives the archive's users is the one the package
/// ships, but for its comments: the two can't drift apart.
#[test]
fn using_gives_the_unit_the_package_ships() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let page = std::fs::read_to_string(root.join("USING.md")).unwrap();
    let shown = page
        .split("```ini\n")
        .nth(1)
        .and_then(|rest| rest.split("```").next())
        .expect("USING.md shows the unit in an ini block");
    let shipped: String = std::fs::read_to_string(root.join("ci/packages/theca@.service"))
        .unwrap()
        .lines()
        .filter(|line| !line.starts_with('#'))
        .map(|line| format!("{line}\n"))
        .collect();
    // The comment block ends with a blank line: not part of the unit.
    assert_eq!(shown.trim(), shipped.trim());
}

/// Every flag `USING.md` shows (on a `theca` command, or alone) is one a
/// command has: a flag renamed, or the page ahead of the code, fails here.
#[test]
fn using_shows_flags_the_commands_have() {
    let help = |args: &[&str]| {
        let out = Command::new(env!("CARGO_BIN_EXE_theca"))
            .args(args)
            .output()
            .unwrap();
        String::from_utf8(out.stdout).unwrap()
    };
    let main = help(&["--help"]);
    let commands: Vec<&str> = main
        .split("Commands:\n")
        .nth(1)
        .unwrap()
        .lines()
        .take_while(|l| !l.is_empty())
        .filter_map(|l| l.split_whitespace().next())
        .filter(|c| *c != "help")
        .collect();
    let mut known = main.clone();
    for c in &commands {
        known.push_str(&help(&[c, "--help"]));
    }
    let flag = |c: char| c.is_ascii_lowercase() || c == '-';
    let known: BTreeSet<&str> = known.split(|c| !flag(c)).collect();
    let page = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/USING.md")).unwrap();
    let mut checked = 0;
    // Every other piece between backticks is code.
    for code in page.split('`').skip(1).step_by(2).flat_map(str::lines) {
        let words: Vec<&str> = code.split_whitespace().collect();
        if !words
            .first()
            .is_some_and(|w| *w == "theca" || w.starts_with("--"))
        {
            continue;
        }
        for word in words.iter().filter(|w| w.starts_with("--")) {
            let shown: String = word.chars().take_while(|c| flag(*c)).collect();
            assert!(known.contains(shown.as_str()), "`{code}`: no {shown}");
            checked += 1;
        }
    }
    assert!(checked >= 10, "only {checked} flags found in USING.md");
}

/// The app's client of a server says what it is (`theca-computer/<version> (<os>; <arch>)`):
/// the server counts its signed-in clients by kind from that.
#[tokio::test]
async fn the_client_names_this_app_to_its_server() {
    use std::io::{BufRead, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let seen = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut reader = std::io::BufReader::new(stream.try_clone().unwrap());
        let mut head = String::new();
        let mut line = String::new();
        while reader.read_line(&mut line).is_ok_and(|n| n > 2) {
            head.push_str(&line);
            line.clear();
        }
        let _ = stream
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}");
        head
    });
    // Whatever the server answers: the request is what is read.
    let _ = theca::ops::new_client(&url).unwrap().check_version().await;
    let head = tokio::task::spawn_blocking(move || seen.join().unwrap())
        .await
        .unwrap();
    let expected = format!(
        "theca-computer/{} ({}; {})",
        env!("CARGO_PKG_VERSION"),
        std::env::consts::OS,
        std::env::consts::ARCH
    );
    assert!(
        head.to_ascii_lowercase()
            .contains(&format!("user-agent: {}", expected.to_ascii_lowercase())),
        "{head}"
    );
}

/// `theca login` settles the usage statistics' question once: with `--no-statistics`, or
/// without a terminal (a script, a pipe), the answer is no, and said; asked again, nothing.
#[tokio::test(flavor = "multi_thread")]
async fn a_login_answers_the_statistics_question_off_when_it_cant_ask() {
    let w = world().await;
    let password = || async {
        w.admin
            .create_app_password(&theca_common::api::CreateAppPassword {
                name: "script".into(),
                organization: None,
                library: None,
                read_only: false,
            })
            .await
            .unwrap()
            .password
    };
    let login = |state: &Path, token: String, flag: bool| {
        let mut c = Command::new(env!("CARGO_BIN_EXE_theca"));
        c.arg("--state").arg(state).args(["login", &w.server.url]);
        if flag {
            c.arg("--no-statistics");
        }
        c.env("THECA_TOKEN", token)
            .env("THECA_NO_KEYRING", "1")
            .output()
            .unwrap()
    };
    for flag in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("state.sqlite");
        let out = login(&state, password().await, flag);
        assert_eq!(code(&out), 0, "{}", String::from_utf8_lossy(&out.stderr));
        let said = String::from_utf8_lossy(&out.stdout);
        assert!(said.contains("Usage statistics: off"), "{said}");
        assert!(
            !said.contains("[y/N]"),
            "no question without a terminal: {said}"
        );
        let s = theca::state::State::open(&state).unwrap();
        assert_eq!(
            theca::stats::choice(&s).unwrap(),
            Some(theca::stats::Choice::Off)
        );
        assert_eq!(theca::stats::installation_id(&s).unwrap(), None);
        // Signed in again: answered already, said no more.
        let out = login(&state, password().await, flag);
        assert_eq!(code(&out), 0, "{}", String::from_utf8_lossy(&out.stderr));
        let said = String::from_utf8_lossy(&out.stdout);
        assert!(!said.contains("Usage statistics"), "{said}");
    }
}
