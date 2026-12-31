//! `theca`: the CLI and daemon (and, with the `gui` feature, the app).

// On Windows the app is a GUI program: started from the Start menu, at login or
// by an installer, it gets no console window beside its own (theca/computer#95).
// Every app build, a debug one too, and never the CLI's (no `gui`), which must
// print in a terminal.
#![cfg_attr(all(windows, feature = "gui"), windows_subsystem = "windows")]
// `output`'s `say!` and `complain!` instead: these two panic.
#![cfg_attr(not(test), deny(clippy::print_stdout, clippy::print_stderr))]

#[macro_use]
mod output;

use std::path::PathBuf;
use std::process::ExitCode;

use clap::{CommandFactory, FromArgMatches, Parser, Subcommand};
use theca::engine::{self, Handle, plural};
use theca::keychain::KeychainError;
use theca::size;
use theca::state::{self, State};
#[cfg(feature = "self-update")]
use theca::update;
use theca::{exit, ops};

/// Where a Mac's drive is switched on: macOS adds it switched off.
#[cfg(target_os = "macos")]
const SWITCH_ON: &str = "Switch it on in System Settings → General → Login Items & Extensions → File Providers → Theca.";

/// What a command fails with: said on stderr, with its exit code (`exit`).
#[derive(Debug, thiserror::Error)]
enum CliError {
    #[error("{0}")]
    Refused(String),
    /// `status`: a pair isn't syncing.
    #[error("{0}")]
    NotSyncing(String),
    /// `status`: an account is signed out.
    #[error("{0}")]
    SignedOut(String),
    #[error(transparent)]
    Op(#[from] ops::OpError),
    #[error(transparent)]
    State(#[from] state::StateError),
    #[error(transparent)]
    Engine(#[from] engine::EngineError),
    #[error(transparent)]
    Io(#[from] std::io::Error),
    /// The command did its work, what it said is lost.
    #[error("the output couldn't be written: {0}")]
    Output(&'static std::io::Error),
    #[error(transparent)]
    Update(#[from] theca::update::UpdateError),
    #[cfg(feature = "gui")]
    #[error(transparent)]
    App(#[from] tauri::Error),
}

impl CliError {
    fn code(&self) -> u8 {
        match self {
            CliError::NotSyncing(_) => exit::NOT_SYNCING,
            CliError::SignedOut(_)
            | CliError::Op(ops::OpError::Keychain(KeychainError::Missing)) => exit::SIGNED_OUT,
            CliError::Op(ops::OpError::Client(e)) if e.code() == Some("unauthenticated") => {
                exit::SIGNED_OUT
            }
            _ => exit::ERROR,
        }
    }
}

type Result<T> = std::result::Result<T, CliError>;

fn refused<T>(why: impl Into<String>) -> Result<T> {
    Err(CliError::Refused(why.into()))
}

#[derive(Parser)]
#[command(
    version,
    about = "Keeps local folders identical to Theca libraries, both ways"
)]
struct Cli {
    /// The state database (default: in the OS's data directory).
    #[arg(long, env = "THECA_STATE", global = true)]
    state: Option<PathBuf>,
    /// Started at login: the app's window stays closed (its tray only).
    #[arg(long, hide = true)]
    background: bool,
    /// The update manifest read instead of the latest release's, still
    /// verified with the release key (the release checks, ci/package.sh).
    #[arg(long, env = "THECA_UPDATE_MANIFEST", global = true, hide = true)]
    manifest: Option<String>,
    /// None: the app (a build with the `gui` feature).
    #[command(subcommand)]
    command: Option<Command>,
}

/// The engine's handle: its re-check delay is `THECA_RECHECK`, and how long it
/// checks its own changes `THECA_RECENT`, a drive's downloads' `THECA_STALL`
/// (seconds, hidden: the tests' child engines, which no field reaches), when
/// they are set.
fn engine_handle() -> Handle {
    let mut handle = Handle::default();
    let seconds = |name| {
        let secs = std::env::var(name).ok()?.parse().ok()?;
        Some(std::time::Duration::from_secs(secs))
    };
    handle.recheck = seconds("THECA_RECHECK").unwrap_or(handle.recheck);
    handle.recent = seconds("THECA_RECENT").unwrap_or(handle.recent);
    #[cfg(any(target_os = "linux", windows))]
    {
        handle.stall = seconds("THECA_STALL").unwrap_or(handle.stall);
    }
    handle
}

/// `theca service`'s two commands (Windows).
#[cfg(windows)]
#[derive(Subcommand)]
enum ServiceAction {
    /// Register the service and start it: asks for the user's Windows
    /// password (once, not kept by Theca), or reads a line of standard input
    /// when there is no terminal.
    On {
        /// The account it runs as, `user` or `DOMAIN\user` (default: you).
        #[arg(long)]
        account: Option<String>,
    },
    /// Stop the service and remove it.
    Off {
        /// The account it runs as (default: you).
        #[arg(long)]
        account: Option<String>,
    },
}

#[derive(Subcommand)]
enum Command {
    /// Log this device in through the browser (prints the page to open).
    Login {
        /// The instance's address, e.g. https://cloud.example.com
        instance: String,
        /// This device's name (default: its host name).
        #[arg(long)]
        name: Option<String>,
        /// Where its libraries go by default (default: ~/theca).
        #[arg(long)]
        folder: Option<PathBuf>,
        /// An app password made in the web app: no browser (scripts).
        #[arg(long, env = "THECA_TOKEN", hide_env_values = true)]
        token: Option<String>,
        /// Keep the app password in this app's state file, not in the OS
        /// keychain (where there is none, it is kept there anyway).
        /// `THECA_NO_KEYRING`: anything but empty, 0, false, no or off.
        #[arg(long, env = "THECA_NO_KEYRING", value_parser = clap::builder::FalseyValueParser::new())]
        no_keyring: bool,
        /// What libraries new to the account do: sync (up to the size
        /// limit), drive, or silent (listed only: `theca libraries`).
        /// Default: silent. Its libraries now are added with `theca add`.
        #[arg(long, value_parser = cli_new_libraries)]
        new_libraries: Option<state::NewLibraries>,
        /// Don't ask whether to send the project a daily summary of rounded
        /// counts (usage statistics): not to. `theca statistics on` says yes.
        #[arg(long)]
        no_statistics: bool,
        /// Don't ask whether to send error reports (what failed and where in
        /// Theca's code, with paths, emails, addresses and links removed): not to.
        /// `theca error-reports on` says yes.
        #[arg(long)]
        no_error_reports: bool,
    },
    /// The accounts on this device.
    Accounts,
    /// An account's settings: shown, or changed.
    Account {
        account: String,
        /// Where its libraries go by default.
        #[arg(long)]
        folder: Option<PathBuf>,
        /// What libraries new to the account do: sync (up to the size
        /// limit), drive, notify (the app shows it), or silent (listed only).
        #[arg(long, value_parser = clap::value_parser!(state::NewLibraries))]
        new_libraries: Option<state::NewLibraries>,
        /// New libraries up to this size sync (`--new-libraries sync`):
        /// 500MB, 2GiB, or 0 for no limit.
        #[arg(long, value_parser = limit_value)]
        auto_sync_limit: Option<LimitValue>,
        /// 1.0's flag, kept: libraries up to this many MB sync by
        /// themselves, 0 none (`--new-libraries silent`).
        #[arg(long, hide = true)]
        auto_sync_mb: Option<i64>,
    },
    /// Remove an account from this device.
    RemoveAccount {
        account: String,
        /// Delete the synced files too (only those identical to what was synced).
        #[arg(long)]
        delete_files: bool,
    },
    /// The account's libraries: synced where, or offered, and their sizes.
    Libraries {
        #[arg(long)]
        account: Option<String>,
    },
    /// Start syncing a library (by name) into a folder.
    Add {
        library: String,
        /// Default: <default folder>/<library>. Not for a drive: it is a
        /// folder of the drives folder.
        path: Option<PathBuf>,
        /// The folder already holds files: merge them with the library.
        #[arg(long)]
        merge: bool,
        /// A drive, in the drives folder (`~/theca-drives`; on a Mac, Theca in
        /// Finder's sidebar): the whole library shown, each file downloaded
        /// when opened, kept within the drive limit.
        #[arg(long)]
        drive: bool,
        #[arg(long)]
        account: Option<String>,
    },
    /// Stop syncing a folder (by library name, path or ID).
    Remove {
        pair: String,
        /// Delete the synced files too (only those identical to what was synced).
        #[arg(long)]
        delete_files: bool,
    },
    /// Pause one synced folder, or all.
    Pause { pair: Option<String> },
    /// Resume one synced folder, or all.
    Resume { pair: Option<String> },
    /// Point a stopped folder at where it is now (moved, or on another disk).
    Locate {
        pair: String,
        path: PathBuf,
        /// It isn't the folder that was synced: sync it anyway (a merge).
        #[arg(long)]
        confirm: bool,
    },
    /// What is synced, what it's doing, errors and notices.
    Status,
    /// Keep files or folders of a drive on this computer, downloaded (what
    /// arrives later in a folder kept too), outside the drive limit.
    Keep {
        #[arg(required = true)]
        paths: Vec<PathBuf>,
    },
    /// Free the space files or folders of a drive take, now: they stay
    /// listed, downloaded again when opened (not while an edit isn't
    /// uploaded).
    Free {
        #[arg(required = true)]
        paths: Vec<PathBuf>,
    },
    /// How much downloaded content drives keep, shown, or set: 20GB (10^9
    /// bytes) or 20GiB (2^30). Kept files and edits not yet uploaded don't
    /// count.
    DriveLimit {
        /// 20GB, 20GiB, or `default` (10 GiB, or a tenth of the disk).
        #[arg(value_parser = limit_value)]
        size: Option<LimitValue>,
    },
    /// Where the logs are and their settings, shown, or set (each applies
    /// at the next start of the app or `theca run`; `default` resets one).
    Logs {
        /// error, warn, info, debug, trace (default: info).
        #[arg(long, value_parser = reset::<LogLevel>)]
        level: Option<Reset<LogLevel>>,
        /// Days of logs kept (default: 14).
        #[arg(long, value_parser = reset::<u32>)]
        days: Option<Reset<u32>>,
        /// Their size in all, the oldest removed past it: 100MB, 1GiB
        /// (default: 100 MB).
        #[arg(long, value_parser = limit_value)]
        max_size: Option<LimitValue>,
        /// Their folder (default: `logs` beside the state).
        #[arg(long, value_parser = reset::<PathBuf>)]
        path: Option<Reset<PathBuf>>,
    },
    /// Restore what the last deletion moved to the trash.
    Undo,
    /// Dismiss a notice `theca status` lists, by its number, or all of them.
    Dismiss {
        /// The notice's number, as `theca status` shows it.
        #[arg(required_unless_present = "all", conflicts_with = "all")]
        notice: Option<i64>,
        /// Every notice.
        #[arg(long)]
        all: bool,
    },
    /// Run the sync engine in the foreground (what a service runs).
    Run {
        /// As the Windows service `theca service on` registers: started by the
        /// service manager, which it answers.
        #[cfg(windows)]
        #[arg(long, hide = true)]
        service: bool,
    },
    /// Run `theca run` as a Windows service, starting with Windows (run as
    /// an administrator).
    #[cfg(windows)]
    Service {
        #[command(subcommand)]
        action: ServiceAction,
    },
    /// Check for a newer release, and install it (in the packages that
    /// update themselves; the others are updated by their package manager).
    Update,
    /// Whether this computer sends the project a daily summary of rounded
    /// counts (usage statistics, under a random id): on or off; shown, or
    /// set. Off erases the id, and the project is asked once to forget it.
    Statistics {
        #[arg(value_parser = theca::stats::Choice::parse)]
        choice: Option<theca::stats::Choice>,
    },
    /// Whether this computer sends the project its panics and errors (what
    /// failed and where in Theca's code, under a random id, with paths,
    /// emails, addresses and links removed): on or off; shown, or set. Off
    /// erases the id.
    ErrorReports {
        #[arg(value_enum)]
        action: Option<ErrorReportsAction>,
    },
    /// How this computer updates: auto (installs and restarts), ask (says
    /// so), off (never checks by itself); shown, or set.
    Updates {
        #[arg(value_parser = theca::update::Mode::parse)]
        mode: Option<theca::update::Mode>,
    },
    /// Every drive removed, as `remove` does (the Windows uninstaller runs
    /// it: no sync root stays registered).
    #[command(hide = true)]
    RemoveDrives {
        /// On a Mac, also every other Theca drive macOS has, whatever state
        /// added it (an earlier one's, a test's): the checks' clean start.
        #[arg(long)]
        all: bool,
    },
}

/// What `theca error-reports` is given.
#[derive(Clone, Copy, clap::ValueEnum)]
enum ErrorReportsAction {
    On,
    Off,
    /// Sends one report, to check the way to the project works.
    #[value(hide = true)]
    Test,
}

fn main() -> ExitCode {
    let matches = Cli::command().get_matches();
    let cli = match Cli::from_arg_matches(&matches) {
        Ok(cli) => cli,
        Err(e) => e.exit(),
    };
    // Its name only: an argument may be a token (`login --token`).
    let name = matches.subcommand_name().unwrap_or("app").to_owned();
    // Every command logs to the day's file, as the state's settings say (no
    // state: stderr only); the app and `theca run` keep the folder pruned.
    // Read before the state is opened: its migration, if any, is logged.
    let settings = state_path(cli.state.clone())
        .ok()
        .map(|path| theca::logs::settings_at(&path));
    let _logging = theca::logs::init(settings.as_ref());
    // The error reports, if this computer said yes: until the process ends (what a panic
    // queued is sent then, for two seconds at most).
    let _reporting = state_path(cli.state.clone())
        .ok()
        .map(|path| theca::errors::init(&path, theca::errors::dsn().as_deref()));
    let long_running = matches!(cli.command, None | Some(Command::Run { .. }));
    if long_running && let Some(settings) = &settings {
        theca::logs::keep(settings);
    }
    let span = tracing::info_span!("command", name);
    let _entered = span.enter();
    if long_running {
        tracing::info!(version = env!("CARGO_PKG_VERSION"), "started");
    }
    if cli.command.is_none() {
        // The app runs its own runtime, on the main thread (the OS's windows
        // want it).
        return exit(app(cli.state, cli.background, cli.manifest));
    }
    let runtime = tokio::runtime::Runtime::new().expect("a runtime");
    exit(runtime.block_on(command(cli)))
}

fn exit(result: Result<()>) -> ExitCode {
    // A command that failed by itself keeps its own code and message.
    let result = result.and_then(|()| match output::failure() {
        Some(e) => Err(CliError::Output(e)),
        None => Ok(()),
    });
    match result {
        Ok(()) => {
            tracing::info!(target: theca::logs::EXIT, "done");
            ExitCode::SUCCESS
        }
        Err(e) => {
            // In the file too (the terminal has it from the line below).
            tracing::warn!(target: theca::logs::EXIT, code = e.code(), "{e}");
            complain!("theca: {e}");
            ExitCode::from(e.code())
        }
    }
}

/// The state database: `--state`, else in the OS's data directory.
fn state_path(given: Option<PathBuf>) -> Result<PathBuf> {
    match given.or_else(state::default_path) {
        Some(path) => Ok(path),
        None => refused("no data directory: give --state"),
    }
}

async fn command(cli: Cli) -> Result<()> {
    // What the user gave, for the service to run on too (none: its user's own).
    #[cfg(windows)]
    let explicit_state = cli.state.clone();
    let path = state_path(cli.state)?;
    let state = State::open(&path)?;
    #[cfg(feature = "self-update")]
    let manifest_url = cli
        .manifest
        .as_deref()
        .unwrap_or(update::MANIFEST)
        .to_owned();
    match cli.command.expect("the app is started by main") {
        Command::Login {
            instance,
            name,
            folder,
            token,
            no_keyring,
            new_libraries,
            no_statistics,
            no_error_reports,
        } => {
            let name = name.unwrap_or_else(ops::device_name);
            let account = ops::login(
                &state,
                &instance,
                &name,
                folder,
                token,
                !no_keyring,
                new_libraries,
                state::NewLibraries::Silent,
                |flow: &theca_common::api::LoginFlow| {
                    say!("Open this page to allow \"{name}\": {}", flow.url);
                    say!("Check it shows the code {}", flow.code);
                },
            )
            .await?;
            let in_state = matches!(account.password, state::Password::InState(_));
            if !no_keyring && in_state {
                say!(
                    "No keychain could be reached: the app password is kept in {}.",
                    path.display()
                );
            }
            say!(
                "Logged in as {} on {}. Libraries go into {} by default.",
                account.email,
                account.instance,
                account.default_folder.display()
            );
            say!(
                "Libraries new to it later: {}.",
                new_libraries_said(account.new_libraries, account.auto_sync_limit)
            );
            ask_statistics(&state, no_statistics)?;
            ask_error_reports(&state, no_error_reports)?;
            // Nothing added by the login: each chosen with `theca add` (the
            // login worked even if this list can't be had).
            match ops::libraries(&state, &account).await {
                Ok(libraries) => {
                    let unsynced: Vec<_> = libraries.iter().filter(|l| l.pair.is_none()).collect();
                    if !unsynced.is_empty() {
                        say!("Its libraries, to add as a synced folder or a drive:");
                    }
                    for l in &unsynced {
                        let size = l.size.map_or_else(|| "?".into(), size);
                        // Two of one name: by its ID (`add` refuses the name).
                        let twins = libraries
                            .iter()
                            .filter(|o| {
                                theca::local::key(&o.library.name)
                                    == theca::local::key(&l.library.name)
                            })
                            .count();
                        let which = if twins > 1 {
                            l.library.id.to_string()
                        } else {
                            format!("{:?}", l.library.name)
                        };
                        let organization = l.organization.as_deref().unwrap_or("?");
                        say!("  theca add {which}  (or --drive)  # {size}, {organization}");
                    }
                }
                Err(e) => say!("Its libraries: theca libraries ({e})."),
            }
            // Whoever ran it: `sudo`'s caller, not root (the service runs as
            // the user whose state this is).
            let user = std::env::var("SUDO_USER")
                .or_else(|_| std::env::var("USER"))
                .ok()
                .filter(|user| !user.is_empty());
            if let Some(hint) = ops::service_hint(std::env::consts::OS, in_state, user.as_deref()) {
                say!("{hint}");
            }
        }
        Command::Accounts => {
            for a in state.accounts()? {
                let signed_out = if a.signed_out { " (signed out)" } else { "" };
                say!(
                    "{}  {} on {}{signed_out}, into {}, as {}",
                    a.id,
                    a.email,
                    a.instance,
                    a.default_folder.display(),
                    a.device
                );
            }
        }
        Command::Account {
            account,
            folder,
            new_libraries,
            auto_sync_limit,
            auto_sync_mb,
        } => {
            let account = ops::find_account(&state, Some(&account))?;
            if let Some(folder) = folder {
                // Resolved here: `add` runs in another directory.
                let folder = std::path::absolute(&folder).unwrap_or(folder);
                state.set_default_folder(account.id, &folder)?;
            }
            // 1.0's meaning: MB synced by themselves, 0 none.
            if let Some(mb) = auto_sync_mb {
                if mb > 0 {
                    state.set_new_libraries(account.id, state::NewLibraries::Sync)?;
                    state.set_auto_sync_limit(account.id, mb * 1024 * 1024)?;
                } else {
                    state.set_new_libraries(account.id, state::NewLibraries::Silent)?;
                }
            }
            if let Some(new) = new_libraries {
                state.set_new_libraries(account.id, new)?;
            }
            if let Some(limit) = auto_sync_limit {
                let bytes = match limit {
                    LimitValue::Bytes(b) => i64::try_from(b).unwrap_or(i64::MAX),
                    LimitValue::Default => ops::AUTO_SYNC_LIMIT,
                };
                state.set_auto_sync_limit(account.id, bytes)?;
            }
            let a = state.account(account.id)?.unwrap_or(account);
            say!("{} on {}", a.email, a.instance);
            say!("  libraries go into {}", a.default_folder.display());
            say!(
                "  new libraries: {}",
                new_libraries_said(a.new_libraries, a.auto_sync_limit)
            );
        }
        Command::RemoveAccount {
            account,
            delete_files,
        } => {
            let account = ops::find_account(&state, Some(&account))?;
            let kept = ops::remove_account(&state, &account, delete_files).await?;
            say!("Removed {}.", account.email);
            if kept > 0 {
                say!("Kept {} that weren't synced.", plural(kept, "file"));
            }
        }
        Command::Libraries { account } => {
            let account = ops::find_account(&state, account.as_deref())?;
            for l in ops::libraries(&state, &account).await? {
                let size = l.size.map_or_else(|| "?".into(), size);
                let organization = l.organization.as_deref().unwrap_or("?");
                let name = format!("{} ({organization}, {})", l.library.name, l.library.id);
                match &l.pair {
                    Some(p) => say!("{name}  {size}  synced into {}", p.path.display()),
                    None => say!("{name}  {size}  not synced"),
                }
            }
        }
        Command::Add {
            library,
            path,
            merge,
            drive,
            account,
        } => {
            let account = ops::find_account(&state, account.as_deref())?;
            let mode = if drive {
                state::Mode::Drive
            } else {
                state::Mode::Sync
            };
            let pair = ops::add(&state, &account, &library, path, merge, mode).await?;
            let what = if drive { "is a drive in" } else { "syncs into" };
            say!(
                "{} {what} {} (theca run, or the app, does it).",
                pair.library_name,
                pair.path.display()
            );
            #[cfg(target_os = "macos")]
            if drive {
                say!("{SWITCH_ON}");
            }
        }
        Command::Remove { pair, delete_files } => {
            let pair = ops::find_pair(&state, &pair)?;
            match ops::remove(&state, &pair, delete_files)? {
                ops::Removed::Done(kept) => {
                    say!("{} isn't synced anymore.", pair.path.display());
                    if kept > 0 {
                        say!("Kept {} that weren't synced.", plural(kept, "file"));
                    }
                }
                ops::Removed::Handed { aside } => say_handed_over(&state, &pair, &aside),
            }
        }
        Command::Pause { pair } => pause(&state, pair, true)?,
        Command::Resume { pair } => pause(&state, pair, false)?,
        Command::Locate {
            pair,
            path,
            confirm,
        } => {
            let pair = ops::find_pair(&state, &pair)?;
            let path = path.canonicalize().unwrap_or(path);
            match ops::locate(&state, &pair, &path, confirm)? {
                ops::Located::Moved => {
                    say!("{} syncs into {}.", pair.library_name, path.display())
                }
                ops::Located::Different => {
                    return refused(format!(
                        "{} isn't the folder that was synced: add --confirm to merge it with {}",
                        path.display(),
                        pair.library_name
                    ));
                }
            }
        }
        Command::Status => {
            #[cfg(feature = "self-update")]
            print_newer_release(&state, &manifest_url).await;
            status(&state)?;
            say!("{}", statistics_said(&state)?);
            say!("{}", error_reports_said(&state)?);
        }
        Command::ErrorReports { action } => {
            match action {
                Some(ErrorReportsAction::On) => {
                    theca::errors::set(&state, theca::stats::Choice::On)?
                }
                Some(ErrorReportsAction::Off) => {
                    theca::errors::set(&state, theca::stats::Choice::Off)?;
                }
                Some(ErrorReportsAction::Test) => {
                    if theca::errors::choice(&state)? != Some(theca::stats::Choice::On) {
                        return refused("error reports are off: theca error-reports on");
                    }
                    if !theca::errors::can_send() {
                        return refused("no error tracker to send to (a debug build has none)");
                    }
                    theca::errors::send_test();
                    say!("A test report is on its way.");
                }
                None => {}
            }
            say!("{}", error_reports_said(&state)?);
        }
        Command::Statistics { choice } => {
            if let Some(choice) = choice
                && let Some(id) = theca::stats::set(&state, choice)?
            {
                // Once, here, before the command ends: 10 seconds at most.
                theca::stats::erase_here(id).await;
            }
            say!("{}", statistics_said(&state)?);
        }
        #[cfg(feature = "self-update")]
        Command::Update => update_now(&path, &state, &manifest_url).await?,
        #[cfg(feature = "self-update")]
        Command::Updates { mode } => match mode {
            Some(mode) => {
                update::set_mode(&state, mode)?;
                say!("Updates: {}", mode.as_str());
            }
            None => say!("Updates: {}", update::mode(&state)?.as_str()),
        },
        #[cfg(not(feature = "self-update"))]
        Command::Update | Command::Updates { .. } => {
            return refused(theca::update::NOT_SELF_UPDATING);
        }
        Command::RemoveDrives { all } => {
            for pair in state.pairs()? {
                if pair.mode == state::Mode::Drive {
                    match ops::remove(&state, &pair, false)? {
                        ops::Removed::Done(kept) => {
                            say!("{} isn't a drive anymore.", pair.path.display());
                            if kept > 0 {
                                say!("Kept {} that weren't uploaded.", plural(kept, "file"));
                            }
                        }
                        ops::Removed::Handed { aside } => say_handed_over(&state, &pair, &aside),
                    }
                }
            }
            #[cfg(target_os = "macos")]
            if all {
                let domains = theca_fileprovider::host::domains().map_err(ops::OpError::Refused)?;
                let mut refused = Vec::new();
                for d in domains {
                    match theca_fileprovider::host::remove(&theca_fileprovider::protocol::Named {
                        id: d.id.clone(),
                        name: d.name.clone(),
                    }) {
                        Ok(left) => {
                            say!("The drive {} is removed from this Mac.", d.name);
                            if let Some(left) = left {
                                say!("What wasn't uploaded is in {}.", left.display());
                            }
                        }
                        Err(e) => refused.push(format!("{}: {e}", d.name)),
                    }
                }
                if !refused.is_empty() {
                    return Err(ops::OpError::Refused(format!(
                        "macOS didn't remove: {}",
                        refused.join("; ")
                    ))
                    .into());
                }
            }
            #[cfg(not(target_os = "macos"))]
            let _ = all;
        }
        Command::Free { paths } => {
            for path in paths {
                let pair = ops::free(&state, &path)?;
                say!("{} is freed ({}).", path.display(), pair.library_name);
            }
        }
        Command::Keep { paths } => {
            for path in paths {
                let pair = ops::keep(&state, &path, true)?;
                say!(
                    "{} is kept on this computer ({}).",
                    path.display(),
                    pair.library_name
                );
            }
        }
        Command::DriveLimit { size: set } => {
            match set {
                Some(LimitValue::Bytes(bytes)) => state.set_drive_limit(bytes)?,
                Some(LimitValue::Default) => state.clear_drive_limit()?,
                None => {}
            }
            let limit = theca::drive::limit(&state)?;
            let default = state.drive_limit()?.is_none();
            let default = if default {
                " (the default: 10 GiB, or a tenth of the disk if smaller)"
            } else {
                ""
            };
            say!(
                "Drives keep up to {} downloaded{default}.",
                limit_size(limit)
            );
        }
        Command::Logs {
            level,
            days,
            max_size,
            path,
        } => {
            use theca::logs::Change;
            let changes = [
                level.map(|l| Change::Level(l.value().map(|l| l.0))),
                days.map(|d| Change::Days(d.value())),
                max_size.map(|s| {
                    Change::MaxSize(match s {
                        LimitValue::Bytes(b) => Some(b),
                        LimitValue::Default => None,
                    })
                }),
                path.map(|p| {
                    Change::Folder(p.value().map(|p| std::path::absolute(&p).unwrap_or(p)))
                }),
            ];
            let changed = changes.iter().any(Option::is_some);
            for change in changes.into_iter().flatten() {
                theca::logs::set(&state, change)?;
            }
            let s = theca::logs::settings(&state)?;
            let folder = s
                .folder
                .as_ref()
                .map_or_else(|| "none".to_owned(), |f| f.display().to_string());
            let default = if s.default_folder {
                " (the default)"
            } else {
                ""
            };
            say!("Logs: {folder}{default}");
            say!(
                "  level {}, {} days kept, up to {} in all",
                s.level,
                s.days,
                limit_size(s.max_size)
            );
            #[cfg(target_os = "macos")]
            if let Some(container) = theca_fileprovider::host::group_folder() {
                say!(
                    "The drive extension's: {}",
                    container.join("drive.log").display()
                );
            }
            if changed {
                say!("Applies at the next start of the app or `theca run`.");
            }
        }
        Command::Dismiss { notice, all } => {
            if all {
                let cleared = state.dismiss_all()?;
                say!("Dismissed {}.", plural(cleared, "notice"));
            } else if let Some(id) = notice {
                if !state.notices()?.iter().any(|n| n.id == id) {
                    return refused(format!(
                        "no notice {id}: `theca status` lists them, `theca dismiss --all` dismisses every one"
                    ));
                }
                state.dismiss(id)?;
                say!("Dismissed notice {id}.");
            }
        }
        Command::Undo => {
            let Some(notice) = state.latest_undo()? else {
                say!("Nothing to undo.");
                return Ok(());
            };
            let restored = ops::undo(&state, notice.id).await?;
            say!("Restored {}.", plural(restored, "item"));
        }
        #[cfg(windows)]
        Command::Service { action } => {
            let done = match action {
                // The service runs on the state this command was given.
                ServiceAction::On { account } => {
                    theca::service::on(account.as_deref(), explicit_state)
                }
                ServiceAction::Off { account } => theca::service::off(account.as_deref()),
            };
            say!("{}", done.or_else(refused)?);
        }
        Command::Run {
            #[cfg(windows)]
            service,
        } => {
            #[cfg(windows)]
            if service {
                // The update checks need a manifest: a build without
                // self-update has none (and no checks).
                #[cfg(feature = "self-update")]
                let manifest = manifest_url.clone();
                #[cfg(not(feature = "self-update"))]
                let manifest = String::new();
                return run_as_service(path, manifest).await;
            }
            let lock = theca::lock(&path)?;
            let (stop, stopped) = tokio::sync::watch::channel(false);
            #[cfg(feature = "self-update")]
            let restart = keep_updated(&path, &manifest_url, stop.clone(), stopped.clone());
            // The usage report: not gated by self-update, and sent only from a process that
            // runs an engine, as this does.
            tokio::spawn(theca::stats::keep_reporting(path.clone(), stopped.clone()));
            tokio::spawn(async move {
                stop_signal().await;
                let _ = stop.send(true);
                // A second one: at once.
                stop_signal().await;
                std::process::exit(130);
            });
            engine::run(path, engine_handle(), stopped).await?;
            // Updated: the new release in this process's place, the engine
            // stopped.
            #[cfg(feature = "self-update")]
            if let Some(installed) = restart.lock().expect("restart").take() {
                // The new one takes the state's lock: released first (on
                // Windows the new process could start before this one ends).
                drop(lock);
                return Err(installed.restart().into());
            }
            drop(lock);
        }
    }
    Ok(())
}

/// What the service ends with after a self-update: a failure, so the service's
/// recovery action (`theca service on` sets it, also for an exit that isn't a
/// crash) starts the release installed in its place.
#[cfg(all(windows, feature = "self-update"))]
const SERVICE_UPDATED: u32 = 3;

/// The process wasn't started by the service manager (`theca run --service`
/// by hand).
#[cfg(windows)]
const ERROR_FAILED_SERVICE_CONTROLLER_CONNECT: i32 = 1063;

/// `theca run --service`: the engine as the Windows service the service
/// manager started. The manager's thread runs `service_body`; this returns
/// once the service has stopped.
#[cfg(windows)]
async fn run_as_service(path: PathBuf, manifest_url: String) -> Result<()> {
    let runtime = tokio::runtime::Handle::current();
    let connected = tokio::task::spawn_blocking(move || {
        theca_winservice::run("theca", move |stop| {
            service_body(&runtime, path, &manifest_url, stop)
        })
    })
    .await
    .expect("the service's thread");
    match connected {
        Ok(()) => Ok(()),
        Err(e) if e.raw_os_error() == Some(ERROR_FAILED_SERVICE_CONTROLLER_CONNECT) => refused(
            "`theca run --service` is for Windows' service manager: `theca run` runs it in a terminal, `theca service on` registers the service",
        ),
        Err(e) => Err(e.into()),
    }
}

/// The service's work, on the thread the service manager gave it: `theca run`
/// until the manager asks it to stop, or until an update was installed. Its
/// result is the exit code the service ends with (0: stopped as asked).
#[cfg(windows)]
fn service_body(
    runtime: &tokio::runtime::Handle,
    path: PathBuf,
    manifest_url: &str,
    stop: theca_winservice::Stop,
) -> u32 {
    // The lock is taken here, not before the manager is answered: a state
    // another process holds ends the service, still starting, with a failure,
    // which `theca service on` and the manager show, where an exit before
    // answering shows only "did not respond in a timely fashion".
    let lock = match theca::lock(&path) {
        Ok(lock) => lock,
        Err(e) => {
            // Another process holds the state: the user's doing, not an error report
            tracing::warn!("the service can't start: {e}");
            return 1;
        }
    };
    let (stopper, stopped) = tokio::sync::watch::channel(false);
    let on_stop = stopper.clone();
    stop.on_stop(move || {
        let _ = on_stop.send(true);
    });
    // The state is ours: the service runs.
    stop.ready();
    #[cfg(feature = "self-update")]
    let restart = keep_updated(&path, manifest_url, stopper, stopped.clone());
    #[cfg(not(feature = "self-update"))]
    let _ = (manifest_url, stopper);
    // The usage report (it says it is run by a service).
    theca::stats::set_service();
    runtime.spawn(theca::stats::keep_reporting(path.clone(), stopped.clone()));
    let ran = runtime.block_on(engine::run(path, engine_handle(), stopped));
    drop(lock);
    if let Err(e) = ran {
        tracing::error!("the engine stopped: {e}");
        return 1;
    }
    // Updated: the new release isn't started from here (a service's process
    // is the manager's): ending with a failure has the recovery action do it.
    #[cfg(feature = "self-update")]
    if restart.lock().expect("restart").take().is_some() {
        return SERVICE_UPDATED;
    }
    0
}

/// `theca update`: the release at `manifest_url`, if newer, installed in any
/// mode (asked for). The app open on this state installs it itself (handed
/// over); a running `theca run` goes on with the old one until it starts
/// again.
#[cfg(feature = "self-update")]
async fn update_now(path: &std::path::Path, state: &State, manifest_url: &str) -> Result<()> {
    let current = env!("CARGO_PKG_VERSION");
    let Some(release) = update::check(state, manifest_url).await? else {
        say!("Theca {current} is the latest.");
        return Ok(());
    };
    // Held while installing: the app doesn't start meanwhile.
    let lock = theca::lock(path);
    #[cfg(feature = "gui")]
    if lock.is_err() {
        if theca::gui::has_display() {
            say!("The app is installing Theca {}.", release.version);
            match theca::gui::hand_over() {
                Ok(()) => {
                    say!("No app answered (`theca run` holds this state): installing here.")
                }
                Err(e) => say!("The app can't be reached ({e}): installing here."),
            }
        } else {
            // No display, no app on it (starting one to ask would panic).
            say!("No display, so no app to hand this to: installing here.");
        }
    }
    let _lock = lock;
    let servers = update::servers(state).await;
    let Some(installed) = update::Installed::this() else {
        #[cfg(feature = "gui")]
        if cfg!(any(target_os = "macos", windows)) {
            theca::gui::install_now(manifest_url, &release, &servers).await?;
            say!(
                "Theca {} installed (was {current}): {}",
                release.version,
                release.notes_url()
            );
            return Ok(());
        }
        return Err(update::UpdateError::NotInstalled.into());
    };
    update::install(&release, update::PUBLIC_KEY, &servers, &installed).await?;
    say!(
        "Theca {} installed (was {current}): {}",
        release.version,
        release.notes_url()
    );
    if matches!(installed, update::Installed::Cli(_)) {
        say!("A running `theca run` goes on with {current} until it starts again.");
    }
    Ok(())
}

/// `theca statistics`'s answer, and `theca status`'s last line.
fn statistics_said(state: &State) -> Result<String> {
    Ok(match theca::stats::choice(state)? {
        None => "Usage statistics: not asked yet, so off (theca statistics on|off)".to_owned(),
        Some(theca::stats::Choice::Off) => "Usage statistics: off".to_owned(),
        Some(theca::stats::Choice::On) => match theca::stats::installation_id(state)? {
            Some(id) => format!("Usage statistics: on, as installation {id}"),
            None => "Usage statistics: on".to_owned(),
        },
    })
}

/// `theca error-reports`'s answer, and `theca status`'s last line.
fn error_reports_said(state: &State) -> Result<String> {
    Ok(match theca::errors::choice(state)? {
        None => "Error reports: not asked yet, so off (theca error-reports on|off)".to_owned(),
        Some(theca::stats::Choice::Off) => "Error reports: off".to_owned(),
        Some(theca::stats::Choice::On) => match theca::errors::error_id(state)? {
            Some(id) => format!("Error reports: on, as {id}"),
            None => "Error reports: on".to_owned(),
        },
    })
}

/// The question about error reports at the end of `theca login`, once (as the statistics').
fn ask_error_reports(state: &State, no_error_reports: bool) -> Result<()> {
    use std::io::IsTerminal;
    let interactive = std::io::stdin().is_terminal();
    let asked = theca::errors::settle(
        state,
        no_error_reports,
        interactive,
        &mut std::io::stdin().lock(),
        &mut std::io::stdout(),
    )?;
    if let Some(choice) = asked {
        say!(
            "Error reports: {} (theca error-reports on|off changes it).",
            choice.as_str()
        );
    }
    Ok(())
}

/// The question at the end of `theca login`, once: asked on a terminal, answered off
/// without one and with `--no-statistics` (no answer is no).
fn ask_statistics(state: &State, no_statistics: bool) -> Result<()> {
    use std::io::IsTerminal;
    let interactive = std::io::stdin().is_terminal();
    let asked = theca::stats::settle(
        state,
        no_statistics,
        interactive,
        &mut std::io::stdin().lock(),
        &mut std::io::stdout(),
    )?;
    if let Some(choice) = asked {
        say!(
            "Usage statistics: {} (theca statistics on|off changes it).",
            choice.as_str()
        );
    }
    Ok(())
}

/// `theca status`'s first line, a newer release (not stored: asked now,
/// unless updates are `off`).
#[cfg(feature = "self-update")]
async fn print_newer_release(state: &State, manifest_url: &str) {
    if update::mode(state).is_ok_and(|m| m == update::Mode::Off) {
        return;
    }
    // A status answers at once: a manifest slow to come is no news.
    let check = update::check(state, manifest_url);
    let Ok(checked) = tokio::time::timeout(std::time::Duration::from_secs(3), check).await else {
        return tracing::info!("no update check: the manifest took more than 3 s");
    };
    match checked {
        Ok(Some(release)) => say!(
            "Theca {} is available: theca update ({})\n",
            release.version,
            release.notes_url()
        ),
        Ok(None) => {}
        Err(e) => tracing::info!("no update check: {e}"),
    }
}

/// `theca run`'s checks (`update::schedule`) as the state's mode says: a
/// release found is said in the log; installed (`auto`), the engine stops,
/// and the release to start in this process's place is given back.
#[cfg(feature = "self-update")]
fn keep_updated(
    path: &std::path::Path,
    manifest_url: &str,
    stop: tokio::sync::watch::Sender<bool>,
    stopped: tokio::sync::watch::Receiver<bool>,
) -> std::sync::Arc<std::sync::Mutex<Option<update::Installed>>> {
    use std::ops::ControlFlow;
    let restart = std::sync::Arc::<std::sync::Mutex<_>>::default();
    let Some(installed) = update::Installed::this() else {
        return restart;
    };
    let (path, manifest_url) = (path.to_owned(), manifest_url.to_owned());
    let given = restart.clone();
    let tick = move || {
        let (path, manifest_url, installed, given, stop) = (
            path.clone(),
            manifest_url.clone(),
            installed.clone(),
            given.clone(),
            stop.clone(),
        );
        async move {
            let Ok(state) = State::open(&path) else {
                return ControlFlow::Continue(());
            };
            let to = installed.clone();
            let checked = update::tick(&state, &manifest_url, |manifest, servers| async move {
                update::install(&manifest, update::PUBLIC_KEY, &servers, &to).await
            })
            .await;
            match checked {
                update::Checked::Installed(manifest) => {
                    tracing::info!(version = manifest.version, "installed: starting it");
                    *given.lock().expect("restart") = Some(installed);
                    let _ = stop.send(true);
                    ControlFlow::Break(())
                }
                update::Checked::Offered { manifest, why } => {
                    let why = why.map(|e| format!(" ({e})")).unwrap_or_default();
                    tracing::info!(
                        "Theca {} is available{why}: theca update; {}",
                        manifest.version,
                        manifest.notes_url()
                    );
                    ControlFlow::Continue(())
                }
                _ => ControlFlow::Continue(()),
            }
        }
    };
    tokio::spawn(update::schedule(tick, stopped));
    restart
}

#[cfg(feature = "gui")]
fn app(state: Option<PathBuf>, background: bool, manifest_url: Option<String>) -> Result<()> {
    let path = state_path(state)?;
    State::open(&path)?;
    theca::gui::run(path, background, manifest_url)?;
    Ok(())
}

#[cfg(not(feature = "gui"))]
fn app(_: Option<PathBuf>, _: bool, _: Option<String>) -> Result<()> {
    refused("this build has no app (the `gui` feature): give a command, see --help")
}

/// A drive removed while Theca runs: the running Theca finishes it, within
/// seconds. Waited for here, up to 30 s (a command blocks no window), so a
/// script, or the Windows uninstaller that removes every drive first, goes on
/// once the drive is gone.
fn say_handed_over(state: &State, pair: &state::Pair, aside: &std::path::Path) {
    let gone = wait_for_removal(state, pair);
    say!(
        "{} isn't synced anymore. {} what wasn't uploaded goes to {}.",
        pair.path.display(),
        if gone {
            "Removed;"
        } else {
            "The running Theca finishes removing it:"
        },
        aside.display()
    );
}

/// The journal of a drive's removal gone: the running Theca finished it.
fn wait_for_removal(state: &State, pair: &state::Pair) -> bool {
    #[cfg(any(target_os = "linux", windows))]
    if let Some(journal) = theca::drive::journal(state, pair.id) {
        let until = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while journal.exists() {
            if std::time::Instant::now() > until {
                return false;
            }
            std::thread::sleep(std::time::Duration::from_millis(200));
        }
        return true;
    }
    let _ = (state, pair);
    false
}

fn pause(state: &State, pair: Option<String>, paused: bool) -> Result<()> {
    let pairs = match pair {
        Some(which) => vec![ops::find_pair(state, &which)?],
        None => state.pairs()?,
    };
    for p in pairs {
        ops::set_paused(state, &p, paused)?;
        say!(
            "{} {}",
            p.path.display(),
            if paused { "paused" } else { "resumed" }
        );
    }
    Ok(())
}

fn status(state: &State) -> Result<()> {
    let accounts = state.accounts()?;
    let pairs = state.pairs()?;
    // The rounds that transfer now, as their engine writes them: a CLI can't
    // ask a running engine.
    let transfers = state.progress()?;
    if accounts.is_empty() {
        say!("No account: theca login <instance>");
        return Ok(());
    }
    for a in &accounts {
        say!(
            "{} on {}{}",
            a.email,
            a.instance,
            if a.signed_out { " (signed out)" } else { "" }
        );
        for p in pairs.iter().filter(|p| p.account == a.id) {
            let what = if p.paused {
                "paused".to_owned()
            } else if let Some(stop) = &p.stop {
                format!("stopped: {}", stop.reason())
            } else if let Some(e) = &p.error {
                format!("error: {e}")
            } else if let Some((_, c)) = transfers.iter().find(|(pair, _)| *pair == p.id) {
                left(c)
            } else {
                p.activity.clone()
            };
            let when = p
                .synced_at
                .map(|t| {
                    format!(
                        ", last change {}",
                        t.with_timezone(&chrono::Local).format("%Y-%m-%d %H:%M")
                    )
                })
                .unwrap_or_default();
            say!("  {}  {}  {what}{when}", p.library_name, p.path.display());
            #[cfg(target_os = "macos")]
            if p.mode == state::Mode::Drive {
                let domain = theca::drive::provider::domain_of(state)
                    .map(|d| d.id)
                    .unwrap_or_default();
                match theca_fileprovider::host::enabled(&domain) {
                    Ok(Some(true)) => {
                        // Cut off while Theca isn't running (and served again once it is)
                        let cut_off =
                            theca_fileprovider::host::disconnected(&domain) == Ok(Some(true));
                        say!(
                            "    a drive, switched on{}",
                            if cut_off {
                                ", cut off: Theca isn't running"
                            } else {
                                ""
                            }
                        );
                    }
                    Ok(Some(false)) => {
                        say!("    a drive waiting to be switched on: {SWITCH_ON}")
                    }
                    Ok(None) => {
                        say!("    a drive macOS doesn't have (removed in System Settings?)")
                    }
                    Err(e) => say!("    a drive macOS doesn't say about yet ({e})"),
                }
            }
            #[cfg(any(target_os = "linux", windows))]
            if p.mode == state::Mode::Drive {
                let u = theca::drive::usage(state, p)?;
                say!(
                    "    a drive: {} downloaded, {} kept, {} waiting to upload",
                    size(u.downloaded as i64),
                    u.kept,
                    u.waiting
                );
            }
        }
    }
    let notices = state.notices()?;
    if !notices.is_empty() {
        say!();
        say!("Notices (`theca dismiss <number>` or `theca dismiss --all`):");
        for n in notices.iter().take(20) {
            let undo = if n.undo.is_some() {
                " (theca undo)"
            } else {
                ""
            };
            let path = n
                .path
                .as_deref()
                .map(|p| format!("{p}: "))
                .unwrap_or_default();
            say!("  {:>3}  {} {}{}{undo}", n.id, n.level, path, n.message);
        }
    }
    // An account signed out, or a pair stopped, syncs nothing until someone
    // acts: a script or a monitor reading the exit code knows.
    if let Some(a) = accounts.iter().find(|a| a.signed_out) {
        return Err(CliError::SignedOut(format!(
            "signed out of {}: theca login {}",
            a.instance, a.instance
        )));
    }
    let stopped = pairs
        .iter()
        .filter(|p| p.not_syncing().is_some() && !p.paused)
        .count();
    if stopped > 0 {
        return Err(CliError::NotSyncing(format!(
            "{} stopped syncing (above)",
            engine::plural(stopped, "folder")
        )));
    }
    Ok(())
}

/// What a running round has left to transfer, said as `status` says it:
/// `syncing, 1084 of 1204 files left (2.1 GiB of 3.2 GiB)`.
fn left(c: &theca::progress::Counts) -> String {
    let bytes = |n: u64| size(i64::try_from(n).unwrap_or(i64::MAX));
    format!(
        "syncing, {} of {} {} left ({} of {})",
        c.files_left(),
        c.files,
        if c.files == 1 { "file" } else { "files" },
        bytes(c.bytes_left()),
        bytes(c.bytes),
    )
}

/// What libraries new to an account do, said.
fn new_libraries_said(new: state::NewLibraries, limit: i64) -> String {
    use state::NewLibraries::*;
    match new {
        Sync if limit == 0 => "synced by themselves (sync, no size limit)".into(),
        Sync => format!(
            "synced by themselves up to {}, notified above (sync)",
            limit_size(limit.max(0) as u64)
        ),
        Drive => "added as drives (drive)".into(),
        Notify => "listed, with a notification from the app (notify)".into(),
        Silent => "listed only: theca libraries (silent)".into(),
    }
}

/// `login --new-libraries`: what a computer without the app's window can do.
fn cli_new_libraries(value: &str) -> std::result::Result<state::NewLibraries, String> {
    match value.parse()? {
        state::NewLibraries::Notify => {
            Err("notify needs the app's window: sync, drive or silent".into())
        }
        new => Ok(new),
    }
}

/// A setting's value, or `default`: back to it.
#[derive(Clone)]
enum Reset<T> {
    To(T),
    Default,
}

impl<T> Reset<T> {
    fn value(self) -> Option<T> {
        match self {
            Reset::To(v) => Some(v),
            Reset::Default => None,
        }
    }
}

fn reset<T: std::str::FromStr>(value: &str) -> std::result::Result<Reset<T>, String>
where
    T::Err: std::fmt::Display,
{
    if value == "default" {
        return Ok(Reset::Default);
    }
    value.parse::<T>().map(Reset::To).map_err(|e| e.to_string())
}

/// A log level as `theca logs --level` takes it.
#[derive(Clone)]
struct LogLevel(String);

impl std::str::FromStr for LogLevel {
    type Err = String;
    fn from_str(value: &str) -> std::result::Result<Self, String> {
        theca::logs::level(value).map(LogLevel)
    }
}

/// `theca drive-limit`'s value: a size, or back to the default.
#[derive(Clone)]
enum LimitValue {
    Bytes(u64),
    Default,
}

fn limit_value(value: &str) -> std::result::Result<LimitValue, String> {
    if value == "default" {
        return Ok(LimitValue::Default);
    }
    value
        .parse::<bytesize::ByteSize>()
        .map(|b| LimitValue::Bytes(b.as_u64()))
}

/// A limit as it was given: in GB or MB when it's a whole number of them
/// (20GB set reads "20 GB", not "19 GiB"), else as every size shows.
fn limit_size(bytes: u64) -> String {
    const GB: u64 = 1_000_000_000;
    const MB: u64 = 1_000_000;
    if bytes >= GB && bytes.is_multiple_of(GB) {
        format!("{} GB", bytes / GB)
    } else if bytes >= MB && bytes.is_multiple_of(MB) {
        format!("{} MB", bytes / MB)
    } else {
        size(bytes as i64)
    }
}

/// Ctrl-C, or SIGTERM on Unix (a service manager or `kill` stopping it).
async fn stop_signal() {
    #[cfg(unix)]
    if let Ok(mut term) = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
    {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = term.recv() => {}
        }
        return;
    }
    let _ = tokio::signal::ctrl_c().await;
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A password the server refuses, or gone from the keychain: 4, as a
    /// signed-out account; any other error: 1.
    #[test]
    fn what_exits_with_signed_out() {
        let refused = |code: &str| {
            CliError::Op(ops::OpError::Client(theca_client::Error::Api {
                status: 401,
                error: theca_common::api::ApiError {
                    code: code.into(),
                    message: String::new(),
                    chunks: Vec::new(),
                },
            }))
        };
        assert_eq!(refused("unauthenticated").code(), exit::SIGNED_OUT);
        assert_eq!(refused("forbidden").code(), exit::ERROR);
        let missing = CliError::Op(ops::OpError::Keychain(KeychainError::Missing));
        assert_eq!(missing.code(), exit::SIGNED_OUT);
        let locked = CliError::Op(ops::OpError::Keychain(KeychainError::Unreachable(
            "locked".into(),
        )));
        assert_eq!(locked.code(), exit::ERROR);
    }
}
