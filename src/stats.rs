//! The usage statistics of this computer (sprint Usage statistics): asked once, then, while
//! they are on, a daily report to the project's collector of rounded counts, under a random
//! id made for it. Turned off, the id is erased here and the collector is asked once to
//! forget it: nothing is retried. Nothing waits for any of it, and nothing is sent without a
//! "yes" (an answer that is missing is a "no").

use std::io::{BufRead, Write};

use serde_json::json;
use uuid::Uuid;

use crate::state::{self, State};

/// The setting: `on` or `off`; missing, the question wasn't asked yet.
const CHOICE: &str = "statistics";
/// The setting: the random id of this installation, while the statistics are on.
const ID: &str = "installation_id";
/// The setting: the UTC date of the last report made.
const LAST_REPORT: &str = "last_report";
/// How long the collector has for a report or an erasure.
const TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// What the user said.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Choice {
    On,
    Off,
}

impl From<bool> for Choice {
    /// A switch: on is yes.
    fn from(on: bool) -> Choice {
        if on { Choice::On } else { Choice::Off }
    }
}

impl Choice {
    pub fn as_str(self) -> &'static str {
        match self {
            Choice::On => "on",
            Choice::Off => "off",
        }
    }

    /// `on` or `off`, as `theca statistics` takes it.
    pub fn parse(value: &str) -> Result<Choice, String> {
        match value {
            "on" => Ok(Choice::On),
            "off" => Ok(Choice::Off),
            other => Err(format!("{other:?} isn't one of on, off")),
        }
    }
}

/// What was answered; none: not asked yet.
pub fn choice(state: &State) -> state::Result<Option<Choice>> {
    Ok(state
        .setting(CHOICE)?
        .and_then(|value| Choice::parse(&value).ok()))
}

/// This installation's id: there while the statistics are on.
pub fn installation_id(state: &State) -> state::Result<Option<Uuid>> {
    Ok(state.setting(ID)?.and_then(|id| id.parse().ok()))
}

/// Records the answer. On makes an id if there is none (a new one each time it is turned on:
/// nothing links it to an earlier one). Off removes it, and gives it back to be erased at the
/// collector (`erase`), once.
pub fn set(state: &State, choice: Choice) -> state::Result<Option<Uuid>> {
    match choice {
        Choice::On => {
            if installation_id(state)?.is_none() {
                state.set_setting(ID, &Uuid::new_v4().to_string())?;
            }
            state.set_setting(CHOICE, choice.as_str())?;
            Ok(None)
        }
        Choice::Off => {
            let id = installation_id(state)?;
            state.set_setting(CHOICE, choice.as_str())?;
            state.clear_setting(ID)?;
            state.clear_setting(LAST_REPORT)?;
            Ok(id)
        }
    }
}

/// The question `theca login` asks: "yes" is `y` or `yes`, whatever the case; anything else,
/// an empty line and an input that ends included, is "no".
pub fn ask(input: &mut impl BufRead, output: &mut impl Write) -> Choice {
    let _ = write!(
        output,
        "Send a daily summary to theca.rs? (Theca's version, your system, how many accounts, \
         pairs and drives (rounded), and a random id: never your files, names or servers.) [y/N] "
    );
    let _ = output.flush();
    let mut line = String::new();
    let _ = input.read_line(&mut line);
    match line.trim().to_ascii_lowercase().as_str() {
        "y" | "yes" => Choice::On,
        _ => Choice::Off,
    }
}

/// What `theca login` does about the question, once: nothing when it was answered; else
/// `no_statistics`, or no terminal (`interactive`), is a "no" with no question asked, and on a
/// terminal the user answers. The answer is recorded. Returns it (none: it stands already).
pub fn settle(
    state: &State,
    no_statistics: bool,
    interactive: bool,
    input: &mut impl BufRead,
    output: &mut impl Write,
) -> state::Result<Option<Choice>> {
    if choice(state)?.is_some() {
        return Ok(None);
    }
    let answer = if no_statistics || !interactive {
        Choice::Off
    } else {
        ask(input, output)
    };
    set(state, answer)?;
    Ok(Some(answer))
}

/// Asks the collector at `base` to forget `id` and its reports: once, whatever it answers or
/// if it doesn't (what it kept expires after 13 months). Never fails, never waits more than
/// 10 seconds.
pub async fn erase(base: &str, id: Uuid) {
    let url = format!("{}/v1/installation/{id}", base.trim_end_matches('/'));
    let result = async {
        crate::update::builder()
            .build()?
            .delete(url)
            .timeout(TIMEOUT)
            .send()
            .await?
            .error_for_status()
    }
    .await;
    // Without the URL: it holds the id.
    if let Err(e) = result {
        tracing::warn!(
            "the collector wasn't told to forget this installation: {}",
            e.without_url()
        );
    }
}

/// `erase` at the collector this computer reports to.
pub async fn erase_here(id: Uuid) {
    erase(&crate::update::collector(), id).await;
}

/// A number of things, in its range: never the exact one.
pub fn bucket(n: usize) -> &'static str {
    match n {
        0 => "0",
        1 => "1",
        2..=10 => "2-10",
        11..=100 => "11-100",
        101..=1000 => "101-1000",
        _ => ">1000",
    }
}

/// What the report says about this computer: the system's version, whether this is the app,
/// and rounded counts.
pub fn counts(state: &State) -> state::Result<serde_json::Value> {
    let pairs = state.pairs()?;
    let drives = pairs
        .iter()
        .filter(|p| p.mode == state::Mode::Drive)
        .count();
    Ok(json!({
        "os_version": os_version(),
        "gui": cfg!(feature = "gui"),
        "accounts": bucket(state.accounts()?.len()),
        "sync_pairs": bucket(pairs.len() - drives),
        "drives": bucket(drives),
        "service": run_as_service(),
    }))
}

/// Set by the Windows service's entry, which has no environment of its own to say it (a
/// process-wide fact, read when a report is made, never per state).
static SERVICE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// This process is Windows' service (`theca run --service`).
#[cfg(windows)]
pub fn set_service() {
    SERVICE.store(true, std::sync::atomic::Ordering::Relaxed);
}

/// Whether a service manager runs this process: the Windows service, or the Linux unit
/// (`ci/packages/theca@.service` sets `THECA_SERVICE=1`; systemd's own `INVOCATION_ID`
/// would also be inherited by a terminal or an app the desktop started as a unit).
fn run_as_service() -> bool {
    SERVICE.load(std::sync::atomic::Ordering::Relaxed)
        || std::env::var_os("THECA_SERVICE").is_some_and(|value| value == "1")
}

/// The system's name and version, in the characters the collector takes (letters, digits,
/// spaces and `._-+`, 40 at most): `Debian 13`, `Mac OS 15.1.0`, `Windows 10.0.26100`. From
/// `os_info`, which names the distribution (never the free text of a release file) and reads
/// the version without starting a shell.
pub fn os_version() -> String {
    let info = os_info::get();
    let version = info.version().to_string();
    let text = match info.version() {
        os_info::Version::Unknown => info.os_type().to_string(),
        _ => format!("{} {version}", info.os_type()),
    };
    label(&text)
}

/// `text` in what the collector takes of a label: its letters, digits, spaces and `._-+`, 40 at
/// most; the system's own name when nothing is left.
pub fn label(text: &str) -> String {
    let kept: String = text
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || " ._-+".contains(*c))
        .collect();
    let kept: String = kept.trim().chars().take(40).collect();
    if kept.is_empty() {
        std::env::consts::OS.to_owned()
    } else {
        kept
    }
}

/// One report, if it is due: the statistics on, and none made today (UTC). The day is written
/// before it is sent, and the report isn't retried before the next day, whatever happens to
/// it (10 seconds at most); if the statistics were turned off meanwhile, its installation is
/// erased again, once. Returns whether one was made.
pub async fn report_due(state: &State, base: &str) -> bool {
    report_on(state, base, chrono::Utc::now().date_naive()).await
}

/// `report_due`, for the day `today`.
pub async fn report_on(state: &State, base: &str, today: chrono::NaiveDate) -> bool {
    if !matches!(choice(state), Ok(Some(Choice::On))) {
        return false;
    }
    let Ok(Some(id)) = installation_id(state) else {
        return false;
    };
    let today = today.to_string();
    if state.setting(LAST_REPORT).ok().flatten().as_deref() == Some(today.as_str()) {
        return false;
    }
    let Ok(counts) = counts(state) else {
        return false;
    };
    if state.set_setting(LAST_REPORT, &today).is_err() {
        return false;
    }
    let body = json!({
        "uuid": id,
        "component": "computer",
        "version": env!("CARGO_PKG_VERSION"),
        "os": std::env::consts::OS,
        "arch": std::env::consts::ARCH,
        "package": crate::update::PACKAGE,
        "counts": counts,
    });
    let url = format!("{}/v1/report", base.trim_end_matches('/'));
    let sent = async {
        crate::update::builder()
            .build()?
            .post(url)
            .timeout(TIMEOUT)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(body.to_string())
            .send()
            .await?
            .error_for_status()
    }
    .await;
    if let Err(e) = sent {
        tracing::debug!("no usage report today: {}", e.without_url());
    }
    // Turned off while the report was on its way (10 seconds): the erasure may have reached
    // the collector before the report did, which then made the installation again. This
    // report's own installation is erased once more, the one cleanup of what it sent.
    if installation_id(state).ok().flatten() != Some(id) {
        erase(base, id).await;
    }
    true
}

/// The reports of a process that runs an engine (`theca run`, the service, the window): one
/// check now and every `update::EVERY`, until `shutdown`. It opens the state at `path` each
/// time, as the update checks do.
pub async fn keep_reporting(
    path: std::path::PathBuf,
    shutdown: tokio::sync::watch::Receiver<bool>,
) {
    let tick = move || {
        let path = path.clone();
        async move {
            if let Ok(state) = State::open(&path) {
                report_due(&state, &crate::update::collector()).await;
            }
            std::ops::ControlFlow::Continue(())
        }
    };
    crate::update::schedule(tick, shutdown).await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_are_in_their_ranges() {
        for (n, range) in [
            (0, "0"),
            (1, "1"),
            (2, "2-10"),
            (10, "2-10"),
            (11, "11-100"),
            (100, "11-100"),
            (101, "101-1000"),
            (1000, "101-1000"),
            (1001, ">1000"),
        ] {
            assert_eq!(bucket(n), range, "{n}");
        }
    }

    #[test]
    fn the_systems_version_is_a_label_of_its_own() {
        let version = os_version();
        assert_eq!(label(&version), version);
        assert!(!version.contains("Unknown"), "{version}");
    }

    #[test]
    fn a_label_has_only_what_the_collector_takes() {
        assert_eq!(
            label("Debian GNU/Linux 13 (trixie)"),
            "Debian GNULinux 13 trixie"
        );
        assert_eq!(label("macOS 15.1\n"), "macOS 15.1");
        assert_eq!(label(&"x".repeat(100)).len(), 40);
        assert_eq!(label("///"), std::env::consts::OS);
    }
}
