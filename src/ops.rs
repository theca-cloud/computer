//! What a user does, for the CLI and the GUI alike: log in, add and remove
//! sync pairs and accounts, undo a delete.

use std::path::{Path, PathBuf};
use std::time::Duration;

use theca_client::{Client, Error};
use theca_common::api;
use uuid::Uuid;

use crate::keychain::{self, KeychainError};
use crate::local;
use crate::state::{Account, Mode, NewLibraries, Pair, Password, State, StateError};

#[derive(Debug, thiserror::Error)]
pub enum OpError {
    #[error(transparent)]
    State(#[from] StateError),
    #[error(transparent)]
    Client(#[from] Error),
    #[error(transparent)]
    Keychain(#[from] KeychainError),
    #[error("{0}")]
    Refused(String),
    /// A first sync into a folder holding files: a merge, asked first.
    #[error(
        "{path} holds {}: they would be merged with {library} (identical files kept, different ones become new versions); confirm the merge",
        crate::engine::plural(*files, "file"),
        path = path.display()
    )]
    Holds {
        path: PathBuf,
        library: String,
        files: usize,
    },
}

pub type Result<T> = std::result::Result<T, OpError>;

fn refused<T>(why: impl Into<String>) -> Result<T> {
    Err(OpError::Refused(why.into()))
}

/// The oldest server this client works with, as `/api/version` gives it (the
/// `core` it runs), and the community edition shipping it: `0.2.0` sends
/// positions with their event's ID, which an older server refuses. Moves with
/// the client's needs, never with each `core` release.
pub const MIN_SERVER: (&str, &str) = ("1.4.0", "1.4.4");

/// Why a server of this version is too old for this client, if it is (a
/// version it can't read too).
pub fn too_old(version: &str) -> Option<String> {
    let (min, ce) = MIN_SERVER;
    let min = semver::Version::parse(min).expect("a version");
    match semver::Version::parse(version) {
        Ok(v) if v >= min => None,
        _ => Some(format!(
            "the server runs Theca {version}; this app needs {min} or later: update the server (the community edition {ce} or later)"
        )),
    }
}

/// Libraries up to this size are synced when they appear, by default.
pub const AUTO_SYNC_LIMIT: i64 = 500 * 1024 * 1024;

/// This device's name, as proposed: its host name.
pub fn device_name() -> String {
    gethostname::gethostname()
        .to_string_lossy()
        .trim_end_matches(".local")
        .to_owned()
}

/// What `theca login` ends by saying, to keep syncing at boot without anyone
/// opening Theca (`os`: `std::env::consts::OS`). Linux: the `systemctl` line
/// for the user (who ran it, or `sudo`'s caller), but only when the app
/// password is in the state file: a system service can't reach a desktop's
/// keychain, so it would be signed out. Windows: the service's command, whose
/// password the user gives it; the app password is in Credential Manager, which
/// a service run as that user reaches (assumed, `theca service on`'s test).
/// macOS: nothing (the app starts at login, and has no headless build).
pub fn service_hint(os: &str, password_in_state: bool, user: Option<&str>) -> Option<String> {
    match os {
        "linux" if password_in_state => user.map(|user| {
            format!("To keep syncing at boot, run: sudo systemctl enable --now theca@{user}")
        }),
        "windows" => Some(
            "To keep syncing at boot, run in a terminal opened as administrator: theca service on"
                .to_owned(),
        ),
        _ => None,
    }
}

/// The default folder proposed for a new account: `~/theca` for the first,
/// `~/theca-<instance host>` once that one is taken.
pub fn proposed_folder(state: &State, instance: &str) -> Result<PathBuf> {
    let home = directories::UserDirs::new()
        .map(|d| d.home_dir().to_owned())
        .unwrap_or_else(|| PathBuf::from("."));
    let taken: Vec<PathBuf> = state
        .accounts()?
        .into_iter()
        .map(|a| a.default_folder)
        .collect();
    let first = home.join("theca");
    if !taken.contains(&first) {
        return Ok(first);
    }
    let host = instance
        .split("://")
        .last()
        .unwrap_or(instance)
        .split(['/', ':'])
        .next()
        .unwrap_or("instance");
    Ok(home.join(format!("theca-{host}")))
}

/// Logs a device in through the browser: `show` gets the flow (its URL to
/// open, its code to show); this waits for the approval, then saves the
/// account. With `token` (an app password made in the web app, for
/// scripts), no flow. The app password goes into the OS keychain when
/// `keyring` and there is one, else into the state (said in a notice).
/// Logs in to `instance`, saving the account: what libraries new to it do
/// is `new_libraries` if given, else what a known account had, else
/// `fresh` (the window: notified; the CLI: silent). A new account's
/// libraries now are seen: the first step's (or `theca add`'s) to decide,
/// never new.
#[allow(clippy::too_many_arguments)] // Each a login option, from the CLI or the window.
pub async fn login(
    state: &State,
    instance: &str,
    device: &str,
    folder: Option<PathBuf>,
    token: Option<String>,
    keyring: bool,
    new_libraries: Option<NewLibraries>,
    fresh: NewLibraries,
    show: impl FnOnce(&api::LoginFlow),
) -> Result<Account> {
    let instance = instance.trim_end_matches('/').to_owned();
    let client = new_client(&instance)?;
    if let Some(why) = too_old(&client.check_version().await?) {
        return refused(why);
    }
    let password = match token {
        Some(token) => token,
        None => {
            let flow = client.start_login_flow(device).await?;
            show(&flow);
            loop {
                tokio::time::sleep(Duration::from_secs(2)).await;
                match client.poll_login_flow(&flow.poll).await {
                    Ok(Some(created)) => break created.password,
                    Ok(None) => {}
                    Err(Error::Api { status: 404, .. }) => {
                        return refused("the login expired (15 minutes): start again");
                    }
                    Err(e) => return Err(e.into()),
                }
            }
        }
    };
    let client = client.with_token(password.clone());
    let me = client.me().await?;
    let known = state
        .accounts()?
        .into_iter()
        .find(|a| a.instance == instance && a.uuid == me.account);
    let default_folder = match (folder, &known) {
        (Some(folder), _) => folder,
        (None, Some(known)) => known.default_folder.clone(),
        (None, None) => proposed_folder(state, &instance)?,
    };
    // A new account's libraries now: the first step's (or `theca add`'s),
    // never new. Asked before the password is kept: a failure leaves no
    // keychain entry behind. A known account signing in again records none:
    // one shared meanwhile is still new to it.
    let libraries: Vec<Uuid> = match &known {
        None => client.libraries().await?.iter().map(|l| l.id).collect(),
        Some(_) => Vec::new(),
    };
    let (password, left) = keep_password(known.as_ref().map(|k| &k.password), password, keyring);
    let mut account = Account {
        id: 0,
        instance,
        uuid: me.account,
        email: me.email,
        device: device.to_owned(),
        password,
        default_folder,
        new_libraries: new_libraries
            .or(known.as_ref().map(|k| k.new_libraries))
            .unwrap_or(fresh),
        auto_sync_limit: known
            .as_ref()
            .map_or(AUTO_SYNC_LIMIT, |k| k.auto_sync_limit),
        signed_out: false,
    };
    account.id = state.save_account_seeing(&account, &libraries)?;
    // Known, its choice changed with this login.
    if known.is_some()
        && let Some(new) = new_libraries
    {
        state.set_new_libraries(account.id, new)?;
    }
    // Only once the account no longer names it.
    if let Some(left) = left {
        let _ = keychain::delete(&left);
    }
    if keyring && matches!(account.password, Password::InState(_)) {
        state.notify(
            Some(account.id),
            None,
            "info",
            None,
            "the app password is kept in this app's state file: no keychain could be reached",
            None,
        )?;
    }
    Ok(account)
}

/// Where a new app password goes: the account's keychain entry (written
/// over when signing in again), a new one, or the state; and the entry the
/// password left, to delete once the account is saved.
fn keep_password(
    known: Option<&Password>,
    password: String,
    keyring: bool,
) -> (Password, Option<String>) {
    let entry = match known {
        Some(Password::Keychain(secret)) => secret.clone(),
        _ => keychain::new_secret(),
    };
    let kept = if !keyring {
        Password::InState(password)
    } else {
        match keychain::store(&entry, &password) {
            Ok(()) => Password::Keychain(entry),
            Err(e) => {
                tracing::warn!("the app password is kept in the state: {e}");
                Password::InState(password)
            }
        }
    };
    let left = match known {
        Some(Password::Keychain(old)) if kept != Password::Keychain(old.clone()) => {
            Some(old.clone())
        }
        _ => None,
    };
    (kept, left)
}

pub fn client(account: &Account) -> Result<Client> {
    Ok(new_client(&account.instance)?.with_token(keychain::password(account)?))
}

/// A client of `instance`'s server that names this app to it
/// (`theca-computer/<version> (<os>; <arch>)`): the server counts its signed-in clients
/// by kind from that, for its admin's usage statistics.
pub fn new_client(instance: &str) -> std::result::Result<Client, theca_client::Error> {
    Ok(Client::new(instance)?.with_user_agent("theca-computer", env!("CARGO_PKG_VERSION")))
}

/// A library as the user sees it: synced where, or offered.
#[derive(Debug, Clone)]
pub struct Library {
    pub library: api::Library,
    pub organization: Option<String>,
    pub size: Option<i64>,
    pub files: Option<i64>,
    pub pair: Option<Pair>,
}

/// The account's libraries, each with its organization's name, its size and
/// its pair if synced.
pub async fn libraries(state: &State, account: &Account) -> Result<Vec<Library>> {
    let client = client(account)?;
    let pairs = state.pairs()?;
    let organizations = client
        .me()
        .await
        .map(|me| me.organizations)
        .unwrap_or_default();
    let mut out = Vec::new();
    for library in client.libraries().await? {
        let info = client.library(library.id).await.ok();
        let organization = organizations
            .iter()
            .find(|o| o.organization == library.organization)
            .map(|o| {
                if o.personal {
                    "My files".to_owned()
                } else {
                    o.name.clone()
                }
            });
        out.push(Library {
            organization,
            pair: pairs
                .iter()
                .find(|p| p.account == account.id && p.library == library.id)
                .cloned(),
            size: info.as_ref().map(|i| i.size),
            files: info.as_ref().map(|i| i.files),
            library,
        });
    }
    Ok(out)
}

/// Starts syncing a library into `path` (default: the account's default
/// folder). A folder already holding files needs `merge`.
pub async fn add(
    state: &State,
    account: &Account,
    library: &str,
    path: Option<PathBuf>,
    merge: bool,
    mode: Mode,
) -> Result<Pair> {
    #[cfg(not(any(target_os = "linux", windows, target_os = "macos")))]
    if mode == Mode::Drive {
        return refused("drives aren't available on this system");
    }
    let client = client(account)?;
    let all = client.libraries().await?;
    let wanted = local::key(library);
    let by_name: Vec<&api::Library> = all
        .iter()
        .filter(|l| local::key(&l.name) == wanted)
        .collect();
    let found = match all.iter().find(|l| l.id.to_string() == library) {
        Some(l) => l.clone(),
        // One name in two organizations: never a guess (a merge could send
        // the files into the other one).
        None if by_name.len() > 1 => {
            return refused(format!(
                "several libraries are named {library:?}: use its ID (theca libraries)"
            ));
        }
        None => match by_name.first() {
            Some(l) => (*l).clone(),
            None => return refused(format!("no library {library:?} in {}", account.email)),
        },
    };
    let pairs = state.pairs()?;
    if pairs
        .iter()
        .any(|p| p.account == account.id && p.library == found.id)
    {
        return refused(format!("{} is already synced", found.name));
    }
    // A drive takes no folder: it is a folder of the drives folder.
    if mode == Mode::Drive && (path.is_some() || merge) {
        return refused(drives_refusal(state));
    }
    // A Mac's drive: the system places its folder (in ~/Library/CloudStorage).
    #[cfg(target_os = "macos")]
    if mode == Mode::Drive {
        return add_mac_drive(state, account, &found).await;
    }
    #[cfg(not(target_os = "macos"))]
    if mode == Mode::Drive {
        let organization = organization_label(&client, found.organization).await;
        let taken: Vec<String> = pairs
            .iter()
            .filter(|p| p.mode == Mode::Drive)
            .filter_map(|p| Some(p.path.file_name()?.to_string_lossy().into_owned()))
            .collect();
        let name = drive_name(&found.name, &organization, &account.email, &taken);
        let folder = drives_folder(state)?;
        // Written with the first drive: the drives stay where they were made
        // even if the default moves.
        if state.drives_folder()?.is_none() {
            state.set_drives_folder(&folder)?;
        }
        let path = folder.join(name);
        // Never anywhere but directly in the drives folder, whatever the name.
        if path.parent() != Some(folder.as_path()) {
            return refused(format!(
                "{} isn't a folder of the drives folder",
                path.display()
            ));
        }
        return add_local(state, account, &found, path, false, mode);
    }
    let path = match path {
        Some(path) => path,
        None => {
            let others: Vec<(Uuid, String)> = all.iter().map(|l| (l.id, l.name.clone())).collect();
            let taken: Vec<PathBuf> = pairs.iter().map(|p| p.path.clone()).collect();
            let library = (found.id, found.name.as_str(), found.organization);
            default_path(&client, &account.default_folder, library, &others, &taken).await
        }
    };
    check_path(state, &path, None)?;
    add_local(state, account, &found, path, merge, mode)
}

/// A pair on `path` (a sync pair's folder, or a drive's in the drives
/// folder), added to the state and set up on the system.
fn add_local(
    state: &State,
    account: &Account,
    found: &api::Library,
    path: PathBuf,
    merge: bool,
    mode: Mode,
) -> Result<Pair> {
    let found = found.clone();
    let holds = std::fs::read_dir(&path).is_ok_and(|mut d| d.next().is_some());
    if holds && !merge {
        let files = local::scan(&path).map_or(0, |s| s.items.iter().filter(|i| i.is_file).count());
        return Err(OpError::Holds {
            path,
            library: found.name.clone(),
            files,
        });
    }
    // A Linux drive's folder is a folder of the mount, never made on disk (the
    // drives folder exists only while mounted).
    #[cfg(target_os = "linux")]
    let made = mode != Mode::Drive;
    #[cfg(not(target_os = "linux"))]
    let made = true;
    if made {
        std::fs::create_dir_all(&path)
            .map_err(|e| OpError::Refused(format!("{}: {e}", path.display())))?;
    }
    let mut pair = Pair {
        id: 0,
        account: account.id,
        library: found.id,
        root: found.root,
        library_name: found.name,
        path,
        root_file_id: None,
        position: None,
        position_event: None,
        paused: false,
        stop: None,
        writable: found.writable,
        activity: "waiting".into(),
        error: None,
        synced_at: None,
        mode,
    };
    // A removal a crash left half done: finished first (its pair's ID may be
    // the one this drive gets), unless an engine runs on the state: it is its
    // own, and finishes it.
    #[cfg(any(target_os = "linux", windows))]
    if mode == Mode::Drive {
        let alone = no_engine(state);
        if alone.is_some() {
            crate::drive::finish_removals(state, None, std::time::Duration::ZERO);
        }
    }
    pair.id = state.add_pair(&pair)?;
    // The ID of a drive removed a moment ago (the highest is given again)
    // whose removal the running engine hasn't finished: its backing folder
    // is this drive's, and the engine would move the new drive's files out.
    #[cfg(any(target_os = "linux", windows))]
    if mode == Mode::Drive && crate::drive::journal(state, pair.id).is_some_and(|j| j.exists()) {
        state.remove_pair(&pair)?;
        return refused(
            "the removal of an earlier drive isn't finished yet: add this one again in a few seconds",
        );
    }
    let root = match mode {
        Mode::Sync => &pair.path,
        #[cfg(target_os = "linux")]
        Mode::Drive => match backing_folder(state, &pair, holds) {
            Ok(backing) => &backing.clone(),
            Err(e) => {
                state.remove_pair(&pair)?;
                return Err(e);
            }
        },
        // The drives folder a sync root (with the first drive), the drive's
        // folder a folder of it.
        #[cfg(windows)]
        Mode::Drive => match crate::drive::cloud::prepare(state, &pair) {
            Ok(()) => &pair.path,
            Err(e) => {
                state.remove_pair(&pair)?;
                return refused(format!(
                    "{} can't hold a drive (Windows needs NTFS): {e}",
                    pair.path.display()
                ));
            }
        },
        #[cfg(not(any(target_os = "linux", windows)))]
        Mode::Drive => unreachable!("added above, or refused"),
    };
    state.set_pair_path(pair.id, &pair.path, local::root_id(root).as_deref())?;
    // Its folder known by the pair's marker from now on (a folder that can't
    // take one goes on without: the engine tries again, and says so once).
    if local::carries_marker(mode)
        && let Some(uuid) = state.pair_uuid(pair.id)?
        && let Err(e) = local::write_marker(root, uuid)
    {
        tracing::info!(pair = pair.id, path = %root.display(), "no marker written: {e}");
    }
    Ok(pair)
}

/// The one domain made if it isn't (with the first drive: switched off, the
/// user switches it on in System Settings): its folder, where the system put
/// it; else where it puts it (`Theca`, or `Theca-<name>` for a domain named).
#[cfg(target_os = "macos")]
pub(crate) fn ensure_mac_domain(state: &State) -> Result<PathBuf> {
    let domain = crate::drive::provider::domain_of(state)?;
    let exists = theca_fileprovider::host::enabled(&domain.id)
        .map_err(|e| OpError::Refused(format!("macOS didn't list the drives: {e}")))?
        .is_some();
    if !exists {
        // A domain to be made knows no drive: said before it is, so that one
        // stopped in between is not left with drives it is never told of.
        state.hide_drives()?;
        theca_fileprovider::host::add(&domain.id, &domain.name).map_err(|e| {
            OpError::Refused(if e.contains("NSCocoaErrorDomain 516") {
                "macOS refused the drives: ~/Library/CloudStorage/Theca is in the way (a \
                 leftover Theca domain or folder: remove it in Finder's sidebar, or delete the \
                 folder)"
                    .to_owned()
            } else {
                format!("macOS refused the drives: {e}")
            })
        })?;
    }
    Ok(
        theca_fileprovider::host::folder(&domain).unwrap_or_else(|_| {
            let home = std::env::var_os("HOME")
                .map(PathBuf::from)
                .unwrap_or_default();
            let folder = if domain.name.is_empty() {
                "Theca".to_owned()
            } else {
                format!("Theca-{}", domain.name)
            };
            home.join("Library/CloudStorage").join(folder)
        }),
    )
}

/// A Mac's drive: a folder of the one domain, which is added with the first
/// (switched off: the user switches it on in System Settings), the domain's
/// folder where macOS puts it.
#[cfg(target_os = "macos")]
async fn add_mac_drive(state: &State, account: &Account, found: &api::Library) -> Result<Pair> {
    // Translocated, macOS refuses the drive with a cryptic error (-2002).
    if let Some(why) = crate::drive::unavailable() {
        return refused(format!("no drive on this Mac: {why}"));
    }
    let mut pair = Pair {
        id: 0,
        account: account.id,
        library: found.id,
        root: found.root,
        library_name: found.name.clone(),
        path: PathBuf::new(),
        root_file_id: None,
        position: None,
        position_event: None,
        paused: false,
        stop: None,
        writable: found.writable,
        activity: "waiting".into(),
        error: None,
        synced_at: None,
        mode: Mode::Drive,
    };
    let organization = organization_label(&client(account)?, found.organization).await;
    let taken: Vec<String> = state
        .pairs()?
        .iter()
        .filter(|p| p.mode == Mode::Drive)
        .filter_map(|p| Some(p.path.file_name()?.to_string_lossy().into_owned()))
        .collect();
    let name = drive_name(&found.name, &organization, &account.email, &taken);
    let root = ensure_mac_domain(state)?;
    pair.path = root.join(&name);
    if pair.path.parent() != Some(root.as_path()) {
        return refused(format!("{} isn't a folder of Theca", pair.path.display()));
    }
    pair.id = state.add_pair(&pair)?;
    Ok(pair)
}

/// A Mac's drive removed: the system's edits in its folder first caught up
/// with (a wait that doesn't end, offline, refuses the removal with nothing
/// removed), then the pair out of the state, its folder reported deleted by
/// the engine; the last drive takes the domain, macOS deleting its folder but
/// for what wasn't uploaded yet, which moves to
/// `<default folder>/<library> (not uploaded)`.
#[cfg(target_os = "macos")]
fn remove_mac_drive(state: &State, pair: &Pair) -> Result<usize> {
    use std::time::Duration;
    let domain = crate::drive::provider::domain_of(state)?;
    if let Some(uuid) = state.pair_uuid(pair.id)? {
        let folder = crate::drive::provider::item_id(uuid, None);
        theca_fileprovider::host::caught_up(&domain, &folder, Duration::from_secs(30)).map_err(
            |why| {
                OpError::Refused(format!(
                    "edits in {} aren't uploaded yet ({why}): try again once online",
                    pair.library_name
                ))
            },
        )?;
    }
    state.remove_pair(pair)?;
    // The system told: the engine, on its next look, lists the drive no more.
    if state.pairs()?.iter().any(|p| p.mode == Mode::Drive) {
        let _ = theca_fileprovider::host::signal(&domain);
        return Ok(0);
    }
    let kept = theca_fileprovider::host::remove(&domain)
        .map_err(|e| OpError::Refused(format!("macOS didn't remove the drive: {e}")))?;
    keep_aside(state, pair, kept)
}

/// What macOS kept of a drive removed (its edits not uploaded, in the folder
/// it names) moved to `<default folder>/<library> (not uploaded)`. How many
/// files.
#[cfg(target_os = "macos")]
pub(crate) fn keep_aside(state: &State, pair: &Pair, kept: Option<PathBuf>) -> Result<usize> {
    // The system names a folder even with nothing left in it to keep: none
    // there is nothing kept.
    let Some(kept) = kept.filter(|k| k.exists()) else {
        return Ok(0);
    };
    let folder = state
        .account(pair.account)?
        .map(|a| a.default_folder)
        .unwrap_or_default();
    let aside = folder.join(format!("{} (not uploaded)", pair.library_name));
    let moved = local::scan(&kept).map_or(0, |s| s.items.iter().filter(|i| i.is_file).count());
    if let Some(parent) = aside.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| OpError::Refused(format!("{}: {e}", parent.display())))?;
    }
    local::rename_new(&kept, &aside).map_err(|e| {
        OpError::Refused(format!(
            "what wasn't uploaded stays in {} ({e})",
            kept.display()
        ))
    })?;
    Ok(moved)
}

/// A new FUSE drive's backing folder, where its rounds and its mount work:
/// on a file system keeping its placeholders' mark (user extended
/// attributes). The files of a folder merged into it move there in one
/// rename: under the mount they'd be hidden.
#[cfg(target_os = "linux")]
fn backing_folder(state: &State, pair: &Pair, holds: bool) -> Result<PathBuf> {
    let Some(backing) = crate::drive::backing(state, pair.id) else {
        return refused("a drive needs a state on disk");
    };
    let failed = |e: std::io::Error| OpError::Refused(format!("{}: {e}", backing.display()));
    let Some(drives) = backing.parent() else {
        return refused("a drive needs a state on disk");
    };
    std::fs::create_dir_all(drives).map_err(failed)?;
    // Checked where the backing folder goes, before a merged folder's files
    // move there (refused after, they'd stay hidden in Theca's data).
    if let Err(e) = crate::drive::placeholder::supported(drives) {
        return refused(format!(
            "{} can't hold a drive: its file system doesn't keep extended attributes ({e})",
            drives.display()
        ));
    }
    if holds {
        if let Err(e) = std::fs::rename(&pair.path, &backing) {
            return refused(if e.kind() == std::io::ErrorKind::CrossesDevices {
                format!(
                    "{} is on another disk than Theca's data: move its files out, then add the drive",
                    pair.path.display()
                )
            } else {
                format!("{} not merged: {e}", pair.path.display())
            });
        }
        std::fs::create_dir(&pair.path).map_err(failed)?;
    } else {
        std::fs::create_dir_all(&backing).map_err(failed)?;
    }
    Ok(backing)
}

/// The account's libraries not synced, each with its folder by default under
/// `parent` (the first step's proposal, today's naming: two of one name told
/// apart), in the server's order.
pub async fn proposed_paths(
    state: &State,
    account: &Account,
    parent: &Path,
) -> Result<Vec<(Library, PathBuf)>> {
    let client = client(account)?;
    let libraries = libraries(state, account).await?;
    let others: Vec<(Uuid, String)> = libraries
        .iter()
        .map(|l| (l.library.id, l.library.name.clone()))
        .collect();
    let mut taken: Vec<PathBuf> = state.pairs()?.into_iter().map(|p| p.path).collect();
    let mut proposed = Vec::new();
    for l in libraries.into_iter().filter(|l| l.pair.is_none()) {
        let library = &l.library;
        let path = default_path(
            &client,
            parent,
            (library.id, &library.name, library.organization),
            &others,
            &taken,
        )
        .await;
        taken.push(path.clone());
        proposed.push((l, path));
    }
    Ok(proposed)
}

/// Where a library goes by default: `<folder>/<library>`, or
/// `<folder>/<library> (<organization>)` when another library the account
/// sees has the same name, or a synced folder already takes the plain path
/// (the personal organization is "My files").
pub async fn default_path(
    client: &Client,
    folder: &Path,
    (id, name, organization): (Uuid, &str, Uuid),
    others: &[(Uuid, String)],
    taken: &[PathBuf],
) -> PathBuf {
    let plain = folder.join(name);
    let clash = others
        .iter()
        .any(|(other, n)| *other != id && local::key(n) == local::key(name))
        || taken.contains(&plain);
    if !clash {
        return plain;
    }
    let organization = organization_label(client, organization).await;
    folder.join(format!("{name} ({organization})"))
}

/// An organization as a folder name shows it: its name, "My files" for the
/// personal one, the start of its ID where the account's memberships don't
/// list it.
async fn organization_label(client: &Client, organization: Uuid) -> String {
    let membership = client.me().await.ok().and_then(|me| {
        me.organizations
            .into_iter()
            .find(|o| o.organization == organization)
    });
    match membership {
        Some(o) if o.personal => "My files".to_owned(),
        Some(o) => o.name,
        None => organization.to_string()[..8].to_owned(),
    }
}

/// The name of a drive's folder in the drives folder, fixed when the drive is
/// added: the library's; on a clash `<organization> - <library>`; on a further
/// clash with the account's email as well; then numbered. `taken`: the names
/// of the other drives' folders, compared as `local::key` compares names.
pub fn drive_name(library: &str, organization: &str, email: &str, taken: &[String]) -> String {
    let free = |name: &str| !taken.iter().any(|t| local::key(t) == local::key(name));
    // An organization names itself as its owner likes: nothing here is more
    // than one folder's name.
    let (library, organization, email) = (
        component(library),
        component(organization),
        component(email),
    );
    let with_organization = format!("{organization} - {library}");
    let with_email = format!("{with_organization} ({email})");
    for name in [&library, &with_organization, &with_email] {
        if free(name) {
            return name.to_owned();
        }
    }
    (2..)
        .map(|n| format!("{with_email} {n}"))
        .find(|name| free(name))
        .expect("a free name")
}

/// A name as one folder's name, on every system: what no file system takes in
/// a name (separators, `:`, control characters, a trailing dot or space) becomes
/// `-`, and `.` and `..` are no names.
fn component(name: &str) -> String {
    let clean: String = name
        .chars()
        .map(|c| match c {
            '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '-',
            c if c.is_control() => '-',
            c => c,
        })
        .collect();
    let clean = clean.trim_end_matches(['.', ' ']).trim_start();
    if clean.is_empty() {
        "-".to_owned()
    } else {
        clean.to_owned()
    }
}

/// Where this state's drives are listed as one entry (Windows and Linux):
/// `~/theca-drives`, recorded in the state with the first drive. On a Mac the
/// system's own folder holds them (`~/Library/CloudStorage`, named by macOS).
#[cfg(not(target_os = "macos"))]
pub fn drives_folder(state: &State) -> Result<PathBuf> {
    if let Some(folder) = state.drives_folder()? {
        return Ok(folder);
    }
    let home = directories::UserDirs::new()
        .map(|d| d.home_dir().to_owned())
        .ok_or_else(|| OpError::Refused("no home folder for the drives".into()))?;
    Ok(home.join("theca-drives"))
}

/// Why a drive takes no folder: where drives are.
fn drives_refusal(state: &State) -> String {
    #[cfg(not(target_os = "macos"))]
    let place = drives_folder(state).map_or_else(
        |_| "the drives folder".to_owned(),
        |f| f.display().to_string(),
    );
    #[cfg(target_os = "macos")]
    let place = {
        let _ = state;
        "Theca in Finder's sidebar".to_owned()
    };
    format!("a drive lives in {place}: drives take no folder (nor --merge)")
}

/// Refused as a pair's folder (`except`: the pair being moved): inside or
/// around another pair's (one library's files would land in the other, and
/// deletions cross), the home folder or `/`, or around the state's folder (it
/// holds the app passwords, and would be uploaded).
pub fn check_path(state: &State, path: &Path, except: Option<i64>) -> Result<()> {
    let real = real(path);
    let home = directories::BaseDirs::new().map(|d| self::real(d.home_dir()));
    if real.parent().is_none() || home.as_ref() == Some(&real) {
        return refused(format!(
            "{} is too wide to sync: choose a folder inside it",
            path.display()
        ));
    }
    if let Some(dir) = state.path().and_then(Path::parent)
        && self::real(dir).starts_with(&real)
    {
        return refused(format!(
            "{} holds this app's own data: choose another folder",
            path.display()
        ));
    }
    // The drives folder holds the drives only (a drive's own folder isn't
    // checked here: `add` makes it there).
    #[cfg(not(target_os = "macos"))]
    {
        let drives = self::real(&drives_folder(state)?);
        if real.starts_with(&drives) || drives.starts_with(&real) {
            return refused(format!(
                "{} is inside or around {}, where the drives are",
                path.display(),
                drives.display()
            ));
        }
    }
    for p in state.pairs()?.iter().filter(|p| Some(p.id) != except) {
        let other = self::real(&p.path);
        if real.starts_with(&other) || other.starts_with(&real) {
            return refused(format!(
                "{} is inside or around {}, already synced",
                path.display(),
                p.path.display()
            ));
        }
    }
    Ok(())
}

/// `path` as the disk resolves it (symlinks, `..`), even where it doesn't
/// exist yet: its nearest existing folder resolved, the rest appended.
fn real(path: &Path) -> PathBuf {
    let path = std::path::absolute(path).unwrap_or_else(|_| path.to_owned());
    let mut rest = Vec::new();
    let mut at = path.as_path();
    loop {
        if let Ok(found) = at.canonicalize() {
            return rest.iter().rev().fold(found, |p, n| p.join(n));
        }
        match (at.parent(), at.file_name()) {
            (Some(up), Some(name)) => {
                rest.push(name.to_owned());
                at = up;
            }
            _ => return path,
        }
    }
}

/// Whether the disk holding `path` (or its nearest existing folder) has room
/// for `size` bytes, with a tenth of it to spare.
pub fn has_room(path: &Path, size: i64) -> bool {
    let existing = path.ancestors().find(|p| p.exists()).unwrap_or(path);
    let needed = u64::try_from(size)
        .unwrap_or(0)
        .saturating_add(u64::try_from(size / 10).unwrap_or(0));
    fs4::available_space(existing).is_ok_and(|free| free > needed)
}

/// Deletes the pair's files that are still exactly what was synced (its
/// `entries`, read before the pair left the state), then the folders left
/// empty; anything modified or never uploaded stays. How many were kept.
pub fn delete_synced_files(pair: &Pair, entries: &[crate::state::Entry]) -> usize {
    // Not the pair's folder any more (replaced, a disk unmounted): what is
    // there now was never synced.
    if local::root_id(&pair.path) != pair.root_file_id {
        return entries.iter().filter(|e| e.is_file).count();
    }
    let by_node: std::collections::HashMap<Uuid, &crate::state::Entry> =
        entries.iter().map(|e| (e.node, e)).collect();
    // A node's names and file IDs from the root.
    let steps = |mut node: Uuid| {
        let mut steps = Vec::new();
        while node != pair.root {
            let e = by_node.get(&node)?;
            steps.push((e.name.as_str(), e.file_id.as_deref()));
            node = e.parent;
        }
        steps.reverse();
        Some(steps)
    };
    for e in entries.iter().filter(|e| e.is_file) {
        let Some(steps) = steps(e.node) else { continue };
        let path = local::resolve(&pair.path, &steps);
        // The engine's whole fingerprint: another file with the same size
        // and mtime (a copy restoring times, an atomic save) was never synced.
        if local::unchanged(&path, e.size, e.mtime, e.file_id.as_deref()) {
            let _ = std::fs::remove_file(&path);
        }
    }
    // Folders, deepest first, if empty.
    let mut folders: Vec<Vec<(&str, Option<&str>)>> = entries
        .iter()
        .filter(|e| !e.is_file)
        .filter_map(|e| steps(e.node))
        .collect();
    folders.sort_by_key(|f| std::cmp::Reverse(f.len()));
    for folder in folders {
        let _ = std::fs::remove_dir(local::resolve(&pair.path, &folder));
    }
    let _ = std::fs::remove_dir(&pair.path);
    if pair.path.exists() {
        local::scan(&pair.path).map_or(0, |s| s.items.iter().filter(|i| i.is_file).count())
    } else {
        0
    }
}

/// What a removal came to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Removed {
    /// Done: how many files were kept (not synced, not uploaded).
    Done(usize),
    /// A drive's removal handed over to the running Theca (Linux, Windows),
    /// which finishes it within seconds: what the server doesn't have goes to
    /// `aside`, and a notice says how many.
    Handed { aside: PathBuf },
}

impl Removed {
    /// How many files were kept, when it is known.
    pub fn kept(&self) -> usize {
        match self {
            Removed::Done(kept) => *kept,
            Removed::Handed { .. } => 0,
        }
    }
}

/// Stops syncing: the pair's state goes; its files stay, or only those
/// identical to what was synced are deleted.
pub fn remove(state: &State, pair: &Pair, delete_files: bool) -> Result<Removed> {
    #[cfg(any(target_os = "linux", windows))]
    if pair.mode == Mode::Drive {
        return remove_drive(state, pair);
    }
    #[cfg(target_os = "macos")]
    if pair.mode == Mode::Drive {
        return remove_mac_drive(state, pair).map(Removed::Done);
    }
    // The pair out of the state first: an engine running meanwhile, or the
    // next start after a crash, would take the deletions for the user's.
    let entries = state.entries(pair.id)?;
    let uuid = state.pair_uuid(pair.id)?;
    state.remove_pair(pair)?;
    // Its marker goes, the files kept or not: nothing is that pair's anymore.
    if let Some(uuid) = uuid {
        local::remove_marker(&pair.path, uuid);
    }
    let kept = if delete_files {
        delete_synced_files(pair, &entries)
    } else {
        0
    };
    crate::crash_point("removal-deleted");
    Ok(Removed::Done(kept))
}

/// The lock every running engine holds on the state (`lib::lock`), taken:
/// `Some` when none runs on it, with the lock in it (none for a state with no
/// file, or a disk that can't lock: an engine couldn't run there either),
/// which the caller keeps for as long as nothing may start; `None` when one
/// does, in this process or another, whatever its mount namespace.
#[cfg(any(target_os = "linux", windows))]
fn no_engine(state: &State) -> Option<Option<std::fs::File>> {
    let Some(path) = state.path() else {
        return Some(None);
    };
    match crate::lock(path) {
        Ok(lock) => Some(Some(lock)),
        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => None,
        Err(_) => Some(None),
    }
}

/// A drive removed (Linux, Windows): what the server doesn't have as it is
/// here (edits not uploaded, ignored files, links) moved to
/// `<default folder>/<library> (not uploaded)`, never deleted; everything
/// else goes (the server has it), its mount and its backing folder. Journaled
/// first (`drive::Removal`): a crash midway is finished by the next start.
///
/// With no engine running on the state, finished here, the state's lock held
/// until it is. With one, which serves the drive, handed over at once: the
/// engine's process withdraws the drive and finishes the journal
/// (`engine::run`), the one place that knows nothing is saved into it any
/// more. Never waited for: the app's command runs on its main thread.
#[cfg(any(target_os = "linux", windows))]
fn remove_drive(state: &State, pair: &Pair) -> Result<Removed> {
    let alone = no_engine(state);
    // A removal a crash left half done: finished first (its pair's ID may be
    // the one a drive added later gets), unless an engine runs: it is its own.
    if alone.is_some() {
        crate::drive::finish_removals(state, None, std::time::Duration::ZERO);
    }
    let Some(removal) = forget_drive(state, pair)? else {
        return Ok(Removed::Done(0));
    };
    if alone.is_none() {
        return Ok(Removed::Handed {
            aside: removal.aside,
        });
    }
    let moved = finish_drive(state, &removal)?;
    drop(alone);
    Ok(Removed::Done(moved))
}

/// A drive removed by the engine's own process (Windows' move of 1.3.x
/// drives, which adds the drive again right after): never handed over, since
/// the process is the one that would finish it.
#[cfg(windows)]
pub(crate) fn remove_drive_here(state: &State, pair: &Pair) -> Result<usize> {
    // Before the journal exists: the engine's finisher, which takes it up
    // later, isn't finishing it at the same time.
    let _one = crate::drive::FINISHING
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    match forget_drive(state, pair)? {
        Some(removal) => finish_drive(state, &removal),
        None => Ok(0),
    }
}

/// The drive's removal journaled, then its pair out of the state: nothing is
/// moved or deleted yet. `None`: a state with no file, nothing to journal.
#[cfg(any(target_os = "linux", windows))]
fn forget_drive(state: &State, pair: &Pair) -> Result<Option<crate::drive::Removal>> {
    let (Some(backing), Some(journal)) = (
        crate::drive::root_of(state, pair),
        crate::drive::journal(state, pair.id),
    ) else {
        state.remove_pair(pair)?;
        return Ok(None);
    };
    let synced = crate::drive::synced_files(state, pair)?;
    let folder = state
        .account(pair.account)?
        .map(|a| a.default_folder)
        .unwrap_or_else(|| pair.path.with_file_name(""));
    let removal = crate::drive::Removal {
        pair: pair.id,
        library: pair.library,
        journal,
        mount: pair.path.clone(),
        backing,
        aside: folder.join(format!("{} (not uploaded)", pair.library_name)),
        account: Some(pair.account),
        synced,
    };
    removal.begin().map_err(|e| failed_removal(&removal, e))?;
    state.remove_pair(pair)?;
    crate::crash_point("drive-removal-forgotten");
    Ok(Some(removal))
}

/// A journaled removal finished: how many files were kept.
#[cfg(any(target_os = "linux", windows))]
fn finish_drive(state: &State, removal: &crate::drive::Removal) -> Result<usize> {
    let moved = removal.finish().map_err(|e| failed_removal(removal, e))?;
    // The last drive: its entry goes with it (Windows' sync root).
    #[cfg(windows)]
    crate::drive::cloud::release(state);
    #[cfg(not(windows))]
    let _ = state;
    Ok(moved)
}

#[cfg(any(target_os = "linux", windows))]
fn failed_removal(removal: &crate::drive::Removal, e: std::io::Error) -> OpError {
    OpError::Refused(format!(
        "the drive's files in {} not all moved out ({e}): its edits stay there",
        removal.backing.display()
    ))
}

/// Removes an account: its pairs (files kept or deleted as `remove`), then
/// the app password, revoked on the server when possible.
pub async fn remove_account(state: &State, account: &Account, delete_files: bool) -> Result<usize> {
    let mut kept = 0;
    for pair in state
        .pairs()?
        .into_iter()
        .filter(|p| p.account == account.id)
    {
        kept += remove(state, &pair, delete_files)?.kept();
    }
    // Best effort (offline: it stays listed in the web app, to revoke there).
    if let Ok(client) = client(account) {
        let _ = client.logout().await;
    }
    state.remove_account(account.id)?;
    // The account is gone either way: a keychain out of reach leaves an entry
    // nobody names.
    if let Password::Keychain(secret) = &account.password
        && let Err(e) = keychain::delete(secret)
    {
        tracing::warn!("the app password stays in the keychain: {e}");
    }
    Ok(kept)
}

/// Pauses or resumes a pair. Resuming also lifts a stop about its folder:
/// the engine checks the folder again, and stops it again if it's still
/// missing.
pub fn set_paused(state: &State, pair: &Pair, paused: bool) -> Result<()> {
    state.set_paused(pair.id, paused)?;
    if !paused && pair.stopped_for_its_folder() {
        state.set_stopped(pair.id, None)?;
    }
    Ok(())
}

/// What `locate` found.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Located {
    /// The synced folder, moved or renamed: it syncs on from there.
    Moved,
    /// Another folder (another file ID): not taken without `confirm`.
    Different,
}

/// Points a pair at its folder again (moved while the app was off, or on
/// another disk). The same folder (its file ID) resumes as it was. Another
/// one, confirmed, starts over as a first sync into it (a merge): compared
/// with the old base, every file it lacks would look deleted, and be trashed
/// on the server.
pub fn locate(state: &State, pair: &Pair, path: &Path, confirm: bool) -> Result<Located> {
    // A drive's folder is the system's (a mount, a sync root, macOS's own):
    // it can't move.
    if pair.mode == Mode::Drive {
        return refused(format!(
            "{} is a drive: its folder can't move (remove the drive and add it again)",
            pair.library_name
        ));
    }
    if !path.is_dir() {
        return refused(format!("{} isn't a folder", path.display()));
    }
    check_path(state, path, Some(pair.id))?;
    let id = local::root_id(path);
    let uuid = state.pair_uuid(pair.id)?;
    // The same folder: the one recorded, or one on another disk (the pair's
    // marker, or the recorded inode, on another device: `local::moved_disk`)
    // whose files vouch for it. A folder only a marker vouches for is stale, and
    // merges.
    let marked = uuid.is_some_and(|u| local::marker(path, u) == local::Marker::Matches);
    let moved = pair
        .root_file_id
        .as_deref()
        .zip(id.as_deref())
        .is_some_and(|(known, here)| local::moved_disk(known, here, marked));
    let same = id.is_some()
        && (id == pair.root_file_id
            || (moved && {
                let base = state.entries(pair.id)?;
                local::scan(path).is_ok_and(|scan| crate::plan::same_disk(&base, &scan))
            }));
    if !same && !confirm {
        return Ok(Located::Different);
    }
    if !same {
        state.forget_base(pair.id)?;
    }
    state.set_pair_path(pair.id, path, id.as_deref())?;
    state.set_stopped(pair.id, None)?;
    // Known by its marker from now on, whatever happened to the old one.
    if let Some(uuid) = uuid
        && let Err(e) = local::write_marker(path, uuid)
    {
        tracing::info!(pair = pair.id, path = %path.display(), "no marker written: {e}");
    }
    Ok(Located::Moved)
}

/// Restores what the latest delete moved to the trash (`notice`'s Undo).
pub async fn undo(state: &State, notice: i64) -> Result<usize> {
    let Some(n) = state.notices()?.into_iter().find(|n| n.id == notice) else {
        return refused("nothing to undo");
    };
    let (Some(pair), Some(undo)) = (n.pair, n.undo.as_deref()) else {
        return refused("nothing to undo");
    };
    let Some(pair) = state.pair(pair)? else {
        return refused("that folder isn't synced anymore");
    };
    let Some(account) = state.account(pair.account)? else {
        return refused("that account was removed");
    };
    let nodes: Vec<Uuid> = undo.split(' ').filter_map(|n| n.parse().ok()).collect();
    let results = client(&account)?.restore_nodes(&nodes).await?;
    state.dismiss(notice)?;
    Ok(results.iter().filter(|r| r.is_ok()).count())
}

/// Finds a pair by its library's name, its folder, or its ID.
pub fn find_pair(state: &State, which: &str) -> Result<Pair> {
    let pairs = state.pairs()?;
    let path = Path::new(which).canonicalize().ok();
    let found: Vec<Pair> = pairs
        .into_iter()
        .filter(|p| {
            p.id.to_string() == which
                || local::key(&p.library_name) == local::key(which)
                || path
                    .as_deref()
                    .is_some_and(|w| p.path.canonicalize().ok().as_deref() == Some(w))
        })
        .collect();
    match found.len() {
        1 => Ok(found.into_iter().next().expect("one")),
        0 => refused(format!("no synced folder {which:?}")),
        _ => refused(format!(
            "several synced folders match {which:?}: use its path or ID"
        )),
    }
}

/// Keeps what is at `path`, a file or folder in a drive's folder, on this
/// computer (or not anymore): what is below a folder too, what arrives in
/// it later included. A running engine sees it at once (the pair's
/// counter), and downloads it.
pub fn keep(state: &State, path: &Path, kept: bool) -> Result<Pair> {
    let (pair, entry, rest) = in_drive(state, path, "keep")?;
    // Windows stores it on the file: its pin, inherited below.
    #[cfg(windows)]
    crate::drive::cloud::pin(&pair.path.join(&rest), kept)
        .map_err(|e| OpError::Refused(format!("{}: {e}", path.display())))?;
    #[cfg(not(windows))]
    let _ = rest;
    state.set_kept(pair.id, entry.node, kept)?;
    // The system told now: the item's policy changed (downloaded eagerly).
    #[cfg(target_os = "macos")]
    if let Ok(domain) = crate::drive::provider::domain_of(state) {
        let _ = theca_fileprovider::host::signal(&domain);
    }
    Ok(pair)
}

/// Frees what is at `path` in a drive's folder now: its files' content
/// leaves this computer (they stay listed), no longer kept.
/// On a Mac, the system evicts: what is below `path` and downloaded goes; it
/// refuses an edit not uploaded yet, or a file in use. What was kept, it
/// refuses until it has read the items again (told at once): tried again
/// for a few seconds.
#[cfg(target_os = "macos")]
pub fn free(state: &State, path: &Path) -> Result<Pair> {
    let (pair, entry, _) = in_drive(state, path, "free")?;
    free_on_mac(state, &pair, entry)?;
    Ok(pair)
}

/// A Mac drive's file or folder freed (`theca free`, Finder's Free Up
/// Space): not kept anymore, the system told, then each file below evicted.
#[cfg(target_os = "macos")]
pub fn free_on_mac(state: &State, pair: &Pair, entry: crate::state::Entry) -> Result<()> {
    use std::time::{Duration, Instant};
    state.set_kept(pair.id, entry.node, false)?;
    let domain = crate::drive::provider::domain_of(state)?;
    let uuid = state.pair_uuid(pair.id)?;
    let _ = theca_fileprovider::host::signal(&domain);
    let until = Instant::now() + Duration::from_secs(15);
    let evict = |node: uuid::Uuid| loop {
        let item = uuid.map_or_else(String::new, |u| {
            crate::drive::provider::item_id(u, Some(node))
        });
        match theca_fileprovider::host::evict(&domain, &item) {
            Err(refused) if refused.kept && Instant::now() < until => {
                std::thread::sleep(Duration::from_millis(250));
            }
            done => return done.map_err(|r| r.why),
        }
    };
    let mut files = vec![entry];
    let mut refused = Vec::new();
    while let Some(e) = files.pop() {
        if e.is_file {
            if let Err(why) = evict(e.node) {
                refused.push(format!("{}: {why}", e.name));
            }
        } else {
            files.extend(state.children(pair.id, e.node)?);
        }
    }
    if !refused.is_empty() {
        return Err(OpError::Refused(format!(
            "not freed: {}",
            refused.join("; ")
        )));
    }
    Ok(())
}

/// Refused while an edit below `path` isn't uploaded yet. A running engine
/// evicts at once (the pair's counter), a file open right after it closes;
/// with none running, nothing is mounted, so they go here and now.
#[cfg(any(target_os = "linux", windows))]
pub fn free(state: &State, path: &Path) -> Result<Pair> {
    let (pair, entry, rest) = in_drive(state, path, "free")?;
    if let Some(backing) = crate::drive::root_of(state, &pair) {
        let (_, waiting) = crate::drive::local_content(state, &pair, &backing)?;
        if let Some(edit) = waiting.iter().find(|w| w.starts_with(&rest)) {
            return refused(format!(
                "{} isn't uploaded yet: it stays until it is",
                pair.path.join(edit).display()
            ));
        }
    }
    // Windows' own keep goes too: its pin, which the scan reads as kept.
    #[cfg(windows)]
    crate::drive::cloud::pin(&pair.path.join(&rest), false)
        .map_err(|e| OpError::Refused(format!("{}: {e}", path.display())))?;
    state.set_free(pair.id, entry.node)?;
    // No engine running (its lock on the state, whatever its mount namespace:
    // not `/proc/self/mounts`): nothing serves the drive, so nothing can be
    // open, and it is evicted here, the lock held meanwhile. With one, it
    // evicts on its next pass, an open file once it is closed.
    let alone = no_engine(state);
    if alone.is_some() {
        crate::drive::free_now(state, &pair, None)?;
    }
    Ok(pair)
}

/// A file or folder in a drive's folder: its pair, its entry, and its path
/// below the drive.
fn in_drive(
    state: &State,
    path: &Path,
    what: &str,
) -> Result<(Pair, crate::state::Entry, PathBuf)> {
    let path = std::path::absolute(path).unwrap_or_else(|_| path.to_owned());
    let found = state.pairs()?.into_iter().find_map(|p| {
        let folder = std::path::absolute(&p.path).ok()?;
        let rest = path.strip_prefix(&folder).ok()?;
        (p.mode == Mode::Drive).then(|| (p.clone(), rest.to_owned()))
    });
    let Some((pair, rest)) = found else {
        return refused(format!("{} isn't in a drive", path.display()));
    };
    let names: Vec<String> = rest
        .iter()
        .map(|n| n.to_string_lossy().into_owned())
        .collect();
    if names.is_empty() {
        return refused(format!(
            "{what} what is in {} (its folders or files), not the drive itself",
            pair.path.display()
        ));
    }
    let Some(entry) = state.entry_at(pair.id, pair.root, &names)? else {
        return refused(format!("{} isn't in the library (yet)", path.display()));
    };
    Ok((pair, entry, rest))
}

/// Finds an account by email, instance or ID; the only one when not given.
pub fn find_account(state: &State, which: Option<&str>) -> Result<Account> {
    let accounts = state.accounts()?;
    let found: Vec<Account> = match which {
        None => accounts,
        Some(w) => accounts
            .into_iter()
            .filter(|a| {
                a.id.to_string() == w || a.email.eq_ignore_ascii_case(w) || a.instance.contains(w)
            })
            .collect(),
    };
    match found.len() {
        1 => Ok(found.into_iter().next().expect("one")),
        0 => refused("no such account: theca login <instance>"),
        _ => refused("several accounts: choose one with --account"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An engine is told by the lock it holds on the state: taken by someone
    /// else, whatever process or mount namespace, it runs; free, none does,
    /// and holding it keeps one from starting.
    #[cfg(any(target_os = "linux", windows))]
    #[test]
    fn an_engine_is_told_by_the_lock_on_the_state() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.sqlite");
        let state = State::open(&path).unwrap();
        let alone = no_engine(&state);
        assert!(matches!(alone, Some(Some(_))), "nothing ran");
        // Held by the caller: an engine can't start, and a second look says
        // one runs (as it would for a lock held by an engine).
        let refused = crate::lock(&path).unwrap_err();
        assert_eq!(refused.kind(), std::io::ErrorKind::WouldBlock);
        assert!(no_engine(&state).is_none());
        drop(alone);
        assert!(no_engine(&state).is_some(), "the lock was given back");
        // A state with no file has no engine to ask.
        assert!(matches!(no_engine(&State::memory().unwrap()), Some(None)));
        // An engine running: its lock.
        let engine = crate::lock(&path).unwrap();
        assert!(no_engine(&state).is_none());
        drop(engine);
    }

    /// A drive's folder name: the library's; on a clash its organization's
    /// too; then the account's email; then numbered. Names clash as
    /// `local::key` compares them (case).
    #[test]
    fn a_drive_is_named_by_its_library_then_its_organization_then_its_account() {
        let name = |taken: &[&str]| {
            let taken: Vec<String> = taken.iter().map(|t| (*t).to_owned()).collect();
            drive_name("Docs", "Acme", "me@x", &taken)
        };
        assert_eq!(name(&[]), "Docs");
        assert_eq!(name(&["Other"]), "Docs");
        assert_eq!(name(&["Docs"]), "Acme - Docs");
        assert_eq!(name(&["Docs", "Acme - Docs"]), "Acme - Docs (me@x)");
        assert_eq!(
            name(&["Docs", "Acme - Docs", "Acme - Docs (me@x)"]),
            "Acme - Docs (me@x) 2"
        );
        assert_eq!(
            name(&[
                "Docs",
                "Acme - Docs",
                "Acme - Docs (me@x)",
                "Acme - Docs (me@x) 2"
            ]),
            "Acme - Docs (me@x) 3"
        );
        // A clash differing only in case is a clash.
        assert_eq!(name(&["DOCS"]), "Acme - Docs");
    }

    /// An organization's name is its owner's to choose: whatever it holds, a
    /// drive's name is one folder's (no separator, no `..`, no drive letter).
    #[test]
    fn a_hostile_organization_name_is_one_folder_name() {
        let taken = vec!["Docs".to_owned()];
        for organization in [
            "../../x/evil",
            "/home/v/.ssh",
            "..\\..\\x",
            "C:\\Users",
            "..",
            ".",
            "",
            "a\u{0}b",
        ] {
            let name = drive_name("Docs", organization, "me@x", &taken);
            let drives = std::path::Path::new("/drives");
            assert_eq!(drives.join(&name).parent(), Some(drives), "{name:?}");
            assert!(
                !name.contains(['/', '\\', ':']) && name != "." && name != "..",
                "{organization:?} -> {name:?}"
            );
        }
    }

    /// The drives folder holds drives only: a sync pair at, inside or around
    /// it is refused, with no drive made yet.
    #[cfg(not(target_os = "macos"))]
    #[test]
    fn a_sync_pair_in_the_drives_folder_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let drives = dir.path().join("drives");
        let state = State::memory().unwrap();
        state.set_drives_folder(&drives).unwrap();
        for inside in [drives.clone(), drives.join("Docs"), drives.join("a/b")] {
            assert!(check_path(&state, &inside, None).is_err(), "{inside:?}");
        }
        // Around it: a sync pair's folder would hold the mount.
        let around = dir.path().join("mine");
        state.set_drives_folder(&around.join("drives")).unwrap();
        assert!(check_path(&state, &around, None).is_err());
        // Beside it, fine.
        assert!(check_path(&state, &dir.path().join("Docs"), None).is_ok());
    }

    /// The line `login` ends with, per OS and where the app password is: only
    /// a state file's password can serve a Linux service; none on a Mac.
    #[test]
    fn login_says_how_to_keep_syncing_at_boot() {
        assert_eq!(
            service_hint("linux", true, Some("alice")).as_deref(),
            Some("To keep syncing at boot, run: sudo systemctl enable --now theca@alice")
        );
        // The keychain: a system service couldn't reach it.
        assert_eq!(service_hint("linux", false, Some("alice")), None);
        // Nobody to name.
        assert_eq!(service_hint("linux", true, None), None);
        // Windows: always, whatever holds the password.
        for in_state in [true, false] {
            let said = service_hint("windows", in_state, None).expect("a Windows hint");
            assert!(said.ends_with("theca service on"), "{said}");
        }
        assert_eq!(service_hint("macos", true, Some("alice")), None);
        assert_eq!(service_hint("macos", false, Some("alice")), None);
    }

    /// A server older than the minimum, or whose version can't be read, is
    /// refused; a release candidate of a newer one is not.
    #[test]
    fn a_server_too_old_is_refused() {
        assert!(too_old("1.4.0").is_none());
        assert!(too_old("1.5.0-rc").is_none());
        assert!(too_old("2.0.0").is_none());
        let why = too_old("1.3.3").unwrap();
        assert!(
            why.contains("1.3.3") && why.contains("1.4.0") && why.contains("1.4.4"),
            "{why}"
        );
        assert!(too_old("1.4.0-rc").is_some());
        assert!(too_old("not a version").is_some());
    }

    /// A pair on a real folder holding `a.txt`, synced (its base entry).
    fn synced_pair(dir: &Path) -> (State, Pair) {
        let state = State::memory().unwrap();
        let account = state
            .save_account(&crate::state::Account {
                id: 0,
                instance: "https://x".into(),
                uuid: Uuid::now_v7(),
                email: "a@x".into(),
                device: "d".into(),
                password: Password::InState("p".into()),
                default_folder: dir.to_owned(),
                new_libraries: Default::default(),
                auto_sync_limit: 0,
                signed_out: false,
            })
            .unwrap();
        let root = Uuid::now_v7();
        let mut pair = Pair {
            id: 0,
            account,
            library: Uuid::now_v7(),
            root,
            library_name: "Docs".into(),
            path: dir.to_owned(),
            root_file_id: local::root_id(dir),
            position: Some(1),
            position_event: None,
            paused: false,
            stop: None,
            writable: true,
            activity: String::new(),
            error: None,
            synced_at: None,
            mode: Mode::Sync,
        };
        pair.id = state.add_pair(&pair).unwrap();
        state
            .set_pair_path(pair.id, dir, pair.root_file_id.as_deref())
            .unwrap();
        state
            .record_remote(pair.id, &[], Some(theca_common::api::Position::Seq(1)))
            .unwrap();
        std::fs::write(dir.join("a.txt"), "synced").unwrap();
        let meta = std::fs::metadata(dir.join("a.txt")).unwrap();
        let entry = crate::state::Entry {
            node: Uuid::now_v7(),
            parent: root,
            name: "a.txt".into(),
            is_file: true,
            version: Some(Uuid::now_v7()),
            size: meta.len() as i64,
            mtime: local::mtime(&meta),
            file_id: local::file_id(&dir.join("a.txt")),
        };
        state.synced(pair.id, &entry, Some("a.txt"), &[]).unwrap();
        (state, pair)
    }

    /// A5: another file at the path, same size and mtime (a copy restoring
    /// times, an atomic save), was never synced: it stays.
    #[test]
    fn removal_keeps_another_file_with_the_same_fingerprint() {
        let dir = tempfile::tempdir().unwrap();
        let (state, pair) = synced_pair(dir.path());
        let a = dir.path().join("a.txt");
        let mtime = std::fs::metadata(&a).unwrap().modified().unwrap();
        let other = dir.path().join("other");
        std::fs::write(&other, "edited").unwrap();
        std::fs::File::options()
            .write(true)
            .open(&other)
            .unwrap()
            .set_modified(mtime)
            .unwrap();
        std::fs::rename(&other, &a).unwrap();
        delete_synced_files(&pair, &state.entries(pair.id).unwrap());
        assert_eq!(std::fs::read_to_string(&a).unwrap(), "edited");
    }

    /// A5: a pair whose folder isn't its own any more (replaced, a disk
    /// unmounted) deletes nothing in what is there now.
    #[test]
    fn removal_deletes_nothing_in_a_replaced_folder() {
        let dir = tempfile::tempdir().unwrap();
        let (state, mut pair) = synced_pair(dir.path());
        pair.root_file_id = Some("another:folder".into());
        delete_synced_files(&pair, &state.entries(pair.id).unwrap());
        assert!(dir.path().join("a.txt").exists());
    }

    /// B6: never `/`, the home folder, nor a folder holding the state.
    #[test]
    fn too_wide_folders_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        let state = State::open(&dir.path().join("data/state.sqlite")).unwrap();
        let home = directories::BaseDirs::new().unwrap().home_dir().to_owned();
        for path in [Path::new("/"), &home, dir.path(), &dir.path().join("data")] {
            assert!(
                check_path(&state, path, None).is_err(),
                "{}",
                path.display()
            );
        }
        assert!(check_path(&state, &dir.path().join("Docs"), None).is_ok());
    }

    #[test]
    fn room_on_the_disk() {
        let dir = tempfile::tempdir().unwrap();
        assert!(has_room(&dir.path().join("not/yet/created"), 1));
        assert!(!has_room(dir.path(), i64::MAX / 2));
    }
}
