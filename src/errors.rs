//! This computer's error reports (wiki: Statistics and error reports): asked once, then, while
//! they are on, its panics and the `error!` of Theca's crates go to the project's error
//! tracker, under a random id made for it, with nothing that says whose they are. Turned off,
//! the id is erased and nothing leaves; an answer that is missing is a "no". Nothing waits for
//! the tracker: the SDK sends from a thread of its own, and the process gives up on it after
//! two seconds when it ends.
//!
//! The SDK is process-wide, and so is the state it reads: every event is let out (or not) by
//! what the state file says at that moment, so that `theca error-reports off`, run in another
//! process, stops a running app or `theca run` at once.

use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, PoisonError, RwLock};
use std::time::{Duration, SystemTime};

use sentry::protocol::{Breadcrumb, Context, Event, Stacktrace, User, Value};
use sentry::{ClientOptions, Transport, TransportFactory, TransportOptions};
use tracing_subscriber::filter::{FilterFn, Filtered, filter_fn};
use tracing_subscriber::layer::Layer;
use uuid::Uuid;

use crate::state::{self, State};
pub use crate::stats::Choice;

/// The `computer` project's DSN on errors.theca.rs: a DSN lets anyone send and no one read, so
/// it is meant to be here, in the public source and in every binary.
pub const PROJECT_DSN: Option<&str> =
    Some("https://1ece621d90af42e9b8e42b7c52ed5f3e@errors.theca.rs/3");

/// Where this computer reports unless `THECA_ERROR_REPORTS_DSN` says: the project's own, in a
/// release build; nowhere in a debug build, so that tests and `cargo run` never report to the
/// project (as the usage statistics' collector). An explicit `THECA_ERROR_REPORTS_DSN` goes
/// where it says.
pub const DEFAULT_DSN: Option<&str> = if cfg!(debug_assertions) {
    None
} else {
    PROJECT_DSN
};

/// The setting: `on` or `off`; missing, the question wasn't asked yet.
const CHOICE: &str = "error_reports";
/// The setting: the random id of this computer's reports, while they are on.
const ID: &str = "error_id";
/// The setting: when the id was made (RFC 3339, UTC, to the nanosecond), so when the "yes" was
/// given: the warnings logged before it are not the reports' to carry. Missing on a "yes" from
/// 1.6.x or older: all of them are kept then (a process of this version started after it).
/// A 1.6.x that turns the reports off and on again leaves the old time in place (it doesn't
/// know the row): the warnings of the time they were off then ride on the next report.
const SINCE: &str = "error_reports_since";
/// A report that leaves no later than this after its event, or is given up.
const TIMEOUT: Duration = Duration::from_secs(10);
/// How long the process waits for the reports it has queued when it stops.
const SHUTDOWN: Duration = Duration::from_secs(2);

/// Where reports go: the environment's DSN, else the build's default.
pub fn dsn() -> Option<String> {
    std::env::var("THECA_ERROR_REPORTS_DSN")
        .ok()
        .filter(|dsn| !dsn.is_empty())
        .or_else(|| DEFAULT_DSN.map(str::to_owned))
}

/// What was answered; none: not asked yet.
pub fn choice(state: &State) -> state::Result<Option<Choice>> {
    Ok(state
        .setting(CHOICE)?
        .and_then(|value| Choice::parse(&value).ok()))
}

/// This computer's id: there while the reports are on.
pub fn error_id(state: &State) -> state::Result<Option<Uuid>> {
    Ok(state.setting(ID)?.and_then(|id| id.parse().ok()))
}

/// Records the answer. Turning the reports on (they were not, or there is no id) makes an id and
/// the time of the yes (a new id each time: nothing links it to an earlier one); off erases both.
/// The writes are separate, in an order that an interruption (a write that fails, a process
/// killed) can't turn into a "yes" with no time: the time first, then the id, then the answer,
/// which is what a process reads the others by. A retry finds the answer still not `on`, and
/// starts over. Already on, nothing changes: a "yes" from 1.6.x keeps having no time.
pub fn set(state: &State, choice: Choice) -> state::Result<()> {
    match choice {
        Choice::On => {
            if self::choice(state)? != Some(Choice::On) || error_id(state)?.is_none() {
                let now = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Nanos, true);
                state.set_setting(SINCE, &now)?;
                state.set_setting(ID, &Uuid::new_v4().to_string())?;
            }
            state.set_setting(CHOICE, choice.as_str())?;
        }
        Choice::Off => {
            state.set_setting(CHOICE, choice.as_str())?;
            state.clear_setting(ID)?;
            state.clear_setting(SINCE)?;
        }
    }
    Ok(())
}

/// The question `theca login` asks: "yes" is `y` or `yes`, whatever the case; anything else, an
/// empty line and an input that ends included, is "no".
pub fn ask(input: &mut impl BufRead, output: &mut impl Write) -> Choice {
    let _ = write!(
        output,
        "Send error reports to theca.rs? (What failed and where in Theca's code, under a random \
         id, with paths, emails, addresses and links removed; the name of a server can remain.) \
         [y/N] "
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
/// `no_error_reports`, or no terminal (`interactive`), is a "no" with no question asked, and on
/// a terminal the user answers. The answer is recorded. Returns it (none: it stands already).
pub fn settle(
    state: &State,
    no_error_reports: bool,
    interactive: bool,
    input: &mut impl BufRead,
    output: &mut impl Write,
) -> state::Result<Option<Choice>> {
    if choice(state)?.is_some() {
        return Ok(None);
    }
    let answer = if no_error_reports || !interactive {
        Choice::Off
    } else {
        ask(input, output)
    };
    set(state, answer)?;
    Ok(Some(answer))
}

/// The state the SDK's events are let out by.
static STATE: RwLock<Option<PathBuf>> = RwLock::new(None);

/// The id the reports carry now, and since when they are on: there while the answer in the
/// state file is `on`. A state that can't be read says none (nothing leaves); a "yes" with no
/// time (1.6.x's) has none; a time that can't be read is now, which drops what came before.
fn reporter() -> Option<(Uuid, Option<SystemTime>)> {
    let path = STATE
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()?;
    let stored = State::stored_settings(&path);
    if Choice::parse(stored.get(CHOICE)?) != Ok(Choice::On) {
        return None;
    }
    let since = stored.get(SINCE).map(|time| {
        chrono::DateTime::parse_from_rfc3339(time)
            .map_or_else(|_| SystemTime::now(), SystemTime::from)
    });
    Some((stored.get(ID)?.parse().ok()?, since))
}

/// The started SDK's client; dropping it is the end of the reports.
pub struct Reporting(Option<Arc<sentry::Client>>);

impl Drop for Reporting {
    /// The SDK's own `close` waits for the report being sent, which a tracker that never
    /// answers holds for the whole of its timeout: this gives up after two seconds, and the
    /// process goes on. Not while a panic unwinds: its hook has flushed, for as long (a wait
    /// after a wait would make a crash's exit twice two seconds).
    fn drop(&mut self) {
        let Some(client) = self.0.take() else {
            return;
        };
        if std::thread::panicking() {
            return;
        }
        let (done, finished) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            client.close(Some(SHUTDOWN));
            let _ = done.send(());
        });
        let _ = finished.recv_timeout(SHUTDOWN + Duration::from_millis(500));
    }
}

/// Starts the SDK for the process when there is a DSN (no DSN, no SDK, nothing is captured;
/// `dsn()` is what the process gives), letting events out by the state at `state_path`. Every
/// thread reports through the process's hub (`sentry::init` binds the one it runs on only).
pub fn init(state_path: &Path, dsn: Option<&str>) -> Reporting {
    *STATE.write().unwrap_or_else(PoisonError::into_inner) = Some(state_path.to_owned());
    Reporting(dsn.and_then(|dsn| {
        let client = client(dsn, env!("CARGO_PKG_VERSION").to_owned())?;
        sentry::Hub::main().bind_client(Some(client.clone()));
        sentry::Hub::current().bind_client(Some(client.clone()));
        Some(client)
    }))
}

/// The SDK's client for `dsn`: nothing in an event that says whose it is (`before_send`),
/// twenty breadcrumbs, a small queue (a tracker that answers slowly loses reports, never
/// holds memory), the panic hook of the default integrations.
pub fn client(dsn: &str, release: String) -> Option<Arc<sentry::Client>> {
    // The SDK's HTTP client is built with no TLS provider of its own (ring, as everywhere here)
    let _ = rustls::crypto::ring::default_provider().install_default();
    let mut options = ClientOptions::default();
    options.dsn = Some(dsn.parse().ok()?);
    options.release = Some(release.into());
    options.send_default_pii = false;
    options.server_name = None;
    options.attach_stacktrace = true;
    options.max_breadcrumbs = 20;
    options.transport_channel_capacity = std::num::NonZeroUsize::new(10);
    options.before_send = Some(Arc::new(before_send));
    options.transport = Some(Arc::new(Transports));
    Some(Arc::new(sentry::Client::from_config(
        sentry::apply_defaults(options),
    )))
}

/// The SDK's transport, with a client that gives up: a tracker that doesn't answer holds
/// nothing of this computer (the SDK sends from a thread of its own, one report after the
/// other, none retried).
struct Transports;

impl TransportFactory for Transports {
    fn create_transport_with_options(&self, options: TransportOptions) -> Arc<dyn Transport> {
        let client = reqwest::Client::builder()
            .timeout(TIMEOUT)
            .build()
            .expect("an HTTP client");
        Arc::new(
            sentry::transports::ReqwestHttpTransportOptions::from(options)
                .with_client(client)
                .build(),
        )
    }
}

/// What the SDK calls on every event: it leaves while the reports are on, sanitised, with the
/// breadcrumbs since the "yes" only (the SDK records them whatever the answer is). The state is
/// read each time (errors are rare): an answer changed elsewhere counts at once.
pub fn before_send(event: Event<'static>) -> Option<Event<'static>> {
    let (id, since) = reporter()?;
    let mut event = sanitize(event, id);
    if let Some(since) = since {
        event
            .breadcrumbs
            .values
            .retain(|crumb| crumb.timestamp >= since);
    }
    Some(event)
}

/// Whether there is somewhere to report to.
pub fn can_send() -> bool {
    sentry::Hub::main()
        .client()
        .is_some_and(|client| client.dsn().is_some())
}

/// `theca error-reports test`: one report, if the reports are on (the caller checks).
pub fn send_test() {
    sentry::Hub::main().capture_event(Event {
        message: Some("Theca error report test".into()),
        level: sentry::Level::Info,
        ..Event::default()
    });
}

/// The context sentry-tracing makes of where in the code an event happened: ours, kept as it
/// is (the other free-form contexts, the tracing fields', are redacted).
const LOCATION: &str = "Rust Tracing Location";

/// What an event may keep: no host name, no request, no one but this computer's own id; every
/// text a person or a file could have put in it (a message, an error, a breadcrumb, a field, a
/// context) through `redact`; of a stack trace only the file's name, the function and the line,
/// never the code around it or its variables. Code locations (`src/engine.rs:42`) stay: they
/// are ours. A copy of core's `sanitize` (`crates/core/src/errors.rs`, which `theca-core` does
/// not export): a change there is made here too.
pub fn sanitize(mut event: Event<'static>, id: Uuid) -> Event<'static> {
    event.server_name = None;
    event.request = None;
    // GlitchTip makes its own from the frames
    event.culprit = None;
    event.user = Some(User {
        id: Some(id.to_string()),
        ..User::default()
    });
    event.message = event.message.map(text);
    if let Some(entry) = &mut event.logentry {
        entry.message = text(std::mem::take(&mut entry.message));
        entry.params.iter_mut().for_each(value);
    }
    for exception in &mut event.exception.values {
        exception.value = exception.value.take().map(text);
        if let Some(mechanism) = &mut exception.mechanism {
            mechanism.description = mechanism.description.take().map(text);
            mechanism.data.values_mut().for_each(value);
        }
        if let Some(stacktrace) = &mut exception.stacktrace {
            frames(stacktrace);
        }
    }
    if let Some(stacktrace) = &mut event.stacktrace {
        frames(stacktrace);
    }
    for thread in &mut event.threads.values {
        if let Some(stacktrace) = &mut thread.stacktrace {
            frames(stacktrace);
        }
    }
    for crumb in &mut event.breadcrumbs.values {
        breadcrumb(crumb);
    }
    event.extra.values_mut().for_each(value);
    event
        .tags
        .values_mut()
        .for_each(|tag| *tag = text(std::mem::take(tag)));
    for (name, context) in &mut event.contexts {
        if let (Context::Other(fields), true) = (context, name != LOCATION) {
            fields.values_mut().for_each(value);
        }
    }
    event
}

fn text(s: String) -> String {
    match theca_common::redact::redact(&s) {
        std::borrow::Cow::Borrowed(_) => s,
        std::borrow::Cow::Owned(redacted) => redacted,
    }
}

fn value(v: &mut Value) {
    match v {
        Value::String(s) => *s = text(std::mem::take(s)),
        Value::Array(items) => items.iter_mut().for_each(value),
        Value::Object(map) => map.values_mut().for_each(value),
        _ => {}
    }
}

fn breadcrumb(crumb: &mut Breadcrumb) {
    crumb.message = crumb.message.take().map(text);
    crumb.data.values_mut().for_each(value);
}

fn frames(stacktrace: &mut Stacktrace) {
    for frame in &mut stacktrace.frames {
        frame.abs_path = None;
        frame.filename = frame
            .filename
            .take()
            .map(|name| name.rsplit(['/', '\\']).next().unwrap_or(&name).to_owned());
        frame.vars.clear();
        frame.context_line = None;
        frame.pre_context.clear();
        frame.post_context.clear();
    }
}

type Target = FilterFn<fn(&tracing::Metadata<'_>) -> bool>;

/// Theca's own crates: this one (`theca::…`), `theca_client`, `theca_common`, the File
/// Provider's. Nothing another crate logs (it may carry what a person sent it).
fn ours(metadata: &tracing::Metadata<'_>) -> bool {
    let target = metadata.target();
    target == "theca" || target.starts_with("theca::") || target.starts_with("theca_")
}

/// The events that become error reports: `error!` of Theca's own crates.
fn errors_of_ours(metadata: &tracing::Metadata<'_>) -> bool {
    ours(metadata) && *metadata.level() == tracing::Level::ERROR
}

/// The events that become the breadcrumbs of a report: `warn!` of Theca's own crates. Not
/// `error!`: that is a report of its own, and a layer for each of the two on the same event
/// stops the process's subscriber from capturing it (core tried).
fn warnings_of_ours(metadata: &tracing::Metadata<'_>) -> bool {
    ours(metadata) && *metadata.level() == tracing::Level::WARN
}

/// The layer that turns `error!` into error reports. Without a started SDK it does nothing.
pub fn error_layer<S>() -> Filtered<sentry::integrations::tracing::ErrorLayer, Target, S>
where
    S: tracing::Subscriber + for<'a> tracing_subscriber::registry::LookupSpan<'a>,
{
    sentry::integrations::tracing::ErrorLayer::new().with_filter(filter_fn(
        errors_of_ours as fn(&tracing::Metadata<'_>) -> bool,
    ))
}

/// The layer that keeps `warn!` as the breadcrumbs of the report that follows.
pub fn breadcrumb_layer<S>() -> Filtered<sentry::integrations::tracing::BreadcrumbLayer, Target, S>
where
    S: tracing::Subscriber + for<'a> tracing_subscriber::registry::LookupSpan<'a>,
{
    sentry::integrations::tracing::BreadcrumbLayer::new().with_filter(filter_fn(
        warnings_of_ours as fn(&tracing::Metadata<'_>) -> bool,
    ))
}

#[cfg(test)]
mod tests {
    use super::PROJECT_DSN;

    /// A typo in a key or a project id would make every release report to nowhere, and nothing
    /// would say so: a release build can't be run by the tests (a debug build has no DSN).
    #[test]
    fn the_project_dsn_is_that_of_the_computer_project_on_errors_theca_rs() {
        let text = PROJECT_DSN.expect("a project DSN");
        let parsed: sentry::types::Dsn = text.parse().expect("a DSN");
        assert_eq!(parsed.scheme().to_string(), "https");
        assert_eq!(parsed.host(), "errors.theca.rs");
        assert_eq!(parsed.project_id().value(), "3");
        assert!(
            parsed.public_key().len() == 32
                && parsed.public_key().chars().all(|c| c.is_ascii_hexdigit()),
            "a key is 32 hex characters: {text}"
        );
    }

    /// Debug builds (the tests') report nowhere unless told.
    #[test]
    fn a_debug_build_has_no_default_dsn() {
        // A release build (`cargo test --release`) has the project's
        if cfg!(debug_assertions) {
            assert_eq!(super::DEFAULT_DSN, None);
        }
    }
}
