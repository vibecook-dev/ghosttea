use std::{
    collections::{HashMap, VecDeque},
    fmt,
    io::{Read, Write},
    path::Path,
    sync::{
        Arc, Condvar, Mutex, MutexGuard, RwLock, Weak,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

#[cfg(unix)]
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

mod replies;
use replies::{ReplyQueue, Sent};

#[cfg(unix)]
mod unix_process_tree;

#[cfg(windows)]
mod process_tree;

use anyhow::{Context, Result};
use ghosttea_config::DEFAULT_SCROLLBACK_BYTES;
use ghosttea_core::{
    AttachRejection, ClipboardRequest, ControlChanged, ControlClaim, ControlSnapshot,
    ControllerState, InputOrderState, LogicalTerminalSnapshot, RenderRequest, ResumeEvidence,
    StateStreamCancel, TakeOver, TakeOverRequest, TerminalEffect, TerminalMetadata, TerminalModel,
    TerminalModelOptions, TerminalRuntime, TerminalSelection, TerminalUpdate, ViewAccess,
    ViewAuthority,
};
use ghosttea_text::TextEngine;
use portable_pty::{Child, CommandBuilder, MasterPty, PtySize, native_pty_system};
use serde::{Deserialize, Serialize};
use tokio::sync::{broadcast, watch};
use uuid::Uuid;

use crate::FrameHub;

const MAX_JSON_SAFE_INTEGER: u64 = (1_u64 << 53) - 1;

fn deserialize_optional_safe_u64<'de, D>(deserializer: D) -> Result<Option<u64>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    // `default` handles an absent field. Once the field is present it must be
    // a number; treating JSON null as absence would disagree with the public
    // `scrollbackBytes?: number` wire type and silently weaken validation.
    let value = u64::deserialize(deserializer)?;
    if value > MAX_JSON_SAFE_INTEGER {
        return Err(serde::de::Error::custom(
            "value exceeds JavaScript's safe-integer ceiling",
        ));
    }
    Ok(Some(value))
}

/// Stable control-wire metadata for a control failure with typed causes:
/// create attaches it where a failure still has them, and input past a full or
/// closed input queue is refused with it. The control envelope downcasts it
/// onto the wire, and an embedder can downcast a [`Session`] error the same
/// way. Display deliberately preserves the pre-metadata top message
/// byte-for-byte.
#[derive(Debug)]
pub struct ControlFailure {
    message: String,
    stage: &'static str,
    code: Option<&'static str>,
    os_error: Option<i32>,
}

impl ControlFailure {
    /// Stable failing operation.
    pub fn stage(&self) -> &'static str {
        self.stage
    }

    /// Stable service classification when the failure site knows one.
    pub fn code(&self) -> Option<&'static str> {
        self.code
    }

    /// Raw platform error number while a typed OS error is still present.
    pub fn os_error(&self) -> Option<i32> {
        self.os_error
    }
}

impl fmt::Display for ControlFailure {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for ControlFailure {}

fn typed_io_error(error: &anyhow::Error) -> Option<&std::io::Error> {
    error
        .chain()
        .find_map(|cause| cause.downcast_ref::<std::io::Error>())
}

fn absolute_executable_error(executable: &str) -> Option<std::io::Error> {
    let path = Path::new(executable);
    if !path.is_absolute() {
        return None;
    }

    #[cfg(unix)]
    {
        use std::{ffi::CString, os::unix::ffi::OsStrExt};

        let path = CString::new(path.as_os_str().as_bytes()).ok()?;
        if unsafe { libc::access(path.as_ptr(), libc::X_OK) } != 0 {
            return Some(std::io::Error::last_os_error());
        }
        None
    }

    #[cfg(windows)]
    {
        std::fs::metadata(path).err()
    }

    #[cfg(not(any(unix, windows)))]
    {
        std::fs::metadata(path).err()
    }
}

fn spawn_error_code(error: Option<&std::io::Error>) -> Option<&'static str> {
    let error = error?;
    #[cfg(unix)]
    if matches!(
        error.raw_os_error(),
        Some(libc::EMFILE) | Some(libc::ENFILE)
    ) {
        return Some("file-descriptor-exhausted");
    }
    match error.kind() {
        std::io::ErrorKind::NotFound => Some("executable-not-found"),
        std::io::ErrorKind::PermissionDenied => Some("permission-denied"),
        std::io::ErrorKind::OutOfMemory => Some("resource-exhausted"),
        _ => None,
    }
}

/// Input the input queue cannot take, refused with the typed carrier:
/// `input-queue-full` while the actor is behind (most often held in a write the
/// program does not read), `input-closed` once the actor has ended. The message
/// keeps the untyped refusal's words byte-for-byte.
fn input_queue_refusal(error: mpsc::TrySendError<InputOperation>) -> anyhow::Error {
    let code = match &error {
        mpsc::TrySendError::Full(_) => "input-queue-full",
        mpsc::TrySendError::Disconnected(_) => "input-closed",
    };
    anyhow::Error::new(ControlFailure {
        message: format!("terminal input queue unavailable: {error}"),
        stage: "input",
        code: Some(code),
        os_error: None,
    })
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum Persistence {
    TerminateWithApp,
    KeepUntilExit,
    KeepUntilExplicitClose,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum TerminationSource {
    #[default]
    User,
    Application,
    ServiceShutdown,
}

#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum ExitOutcome {
    Completed,
    Crashed,
    Signaled,
    UserTerminated,
    ApplicationTerminated,
    ServiceTerminated,
    Unknown,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionExit {
    pub exit_code: Option<i32>,
    pub exit_signal: Option<String>,
    pub requested_termination: Option<TerminationSource>,
    pub exit_outcome: ExitOutcome,
}

fn classify_exit(
    exit_code: Option<i32>,
    exit_signal: Option<&str>,
    source: Option<TerminationSource>,
) -> ExitOutcome {
    match source {
        Some(TerminationSource::User) => ExitOutcome::UserTerminated,
        Some(TerminationSource::Application) => ExitOutcome::ApplicationTerminated,
        Some(TerminationSource::ServiceShutdown) => ExitOutcome::ServiceTerminated,
        None if exit_signal.is_some() => ExitOutcome::Signaled,
        None if exit_code == Some(0) => ExitOutcome::Completed,
        None if exit_code.is_some() => ExitOutcome::Crashed,
        None => ExitOutcome::Unknown,
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(tag = "mode", rename_all = "kebab-case")]
pub enum SessionEnvironment {
    Inherit {
        #[serde(default)]
        overrides: HashMap<String, String>,
    },
    Clean {
        #[serde(default)]
        variables: HashMap<String, String>,
    },
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum SessionProgramKind {
    InteractiveShell,
    Application,
    #[default]
    Auto,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ResolvedProgramKind {
    InteractiveShell,
    Application,
    Unknown,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum SessionActivityKind {
    ShellIdle,
    ForegroundJob,
    Unknown,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum SessionActivitySource {
    ShellIntegration,
    ProcessGroup,
    Unsupported,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum SessionActivityConfidence {
    Authoritative,
    Heuristic,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct SessionActivity {
    pub kind: SessionActivityKind,
    pub source: SessionActivitySource,
    pub confidence: SessionActivityConfidence,
    pub root_process_group_id: Option<i32>,
    pub foreground_process_group_id: Option<i32>,
    pub observed_at_ms: u64,
}

impl SessionActivity {
    pub(crate) fn unsupported(observed_at_ms: u64) -> Self {
        Self {
            kind: SessionActivityKind::Unknown,
            source: SessionActivitySource::Unsupported,
            confidence: SessionActivityConfidence::Heuristic,
            root_process_group_id: None,
            foreground_process_group_id: None,
            observed_at_ms,
        }
    }

    fn same_observation(&self, other: &Self) -> bool {
        self.kind == other.kind
            && self.source == other.source
            && self.confidence == other.confidence
            && self.root_process_group_id == other.root_process_group_id
            && self.foreground_process_group_id == other.foreground_process_group_id
    }
}

impl Default for SessionActivity {
    fn default() -> Self {
        Self::unsupported(0)
    }
}

/// Infer activity from the PTY's foreground process group. Windows has no
/// process groups and reports `SessionActivity::unsupported` instead.
#[cfg(unix)]
fn classify_process_group_activity(
    program_kind: ResolvedProgramKind,
    root_process_group_id: Option<i32>,
    foreground_process_group_id: Option<i32>,
) -> SessionActivityKind {
    match (
        program_kind,
        root_process_group_id,
        foreground_process_group_id,
    ) {
        (_, Some(root), Some(foreground)) if root != foreground => {
            SessionActivityKind::ForegroundJob
        }
        (ResolvedProgramKind::InteractiveShell, Some(_), Some(_)) => SessionActivityKind::ShellIdle,
        (ResolvedProgramKind::Application, Some(_), Some(_)) => SessionActivityKind::ForegroundJob,
        _ => SessionActivityKind::Unknown,
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum AutomationInputOperation {
    Text { text: String },
    Paste { text: String, submit: bool },
    Interrupt,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AutomationInputResult {
    pub accepted: bool,
    pub human_input_epoch: u64,
    pub input_sequence: Option<u64>,
}

/// Notified once a session has concluded.
///
/// Deliberately carries no persistence value: retention is decided by reading
/// the session's current class under the registry lock, so a `set-persistence`
/// that returned success cannot be overtaken by a class sampled earlier.
pub type ExitCallback = Arc<dyn Fn(String, SessionExit) + Send + Sync>;

/// The colors a host tells a session at its creation (protocol 1.20).
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionColors {
    pub foreground: [u8; 3],
    pub background: [u8; 3],
    pub cursor: [u8; 3],
    /// Sparse palette slots, `[index, [r, g, b]]` on the wire, each index at
    /// most once. The service lays them over the configuration's palette
    /// before the session is spawned, so a slot both name is the host's.
    #[serde(default)]
    pub palette: Vec<(u8, [u8; 3])>,
}

#[derive(Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SpawnOptions {
    /// Opaque host correlation, present in the first published summary.
    #[serde(default)]
    pub creation_id: Option<String>,
    pub executable: String,
    #[serde(default)]
    pub args: Vec<String>,
    pub cwd: Option<String>,
    /// Legacy additive environment overlay. New callers should use `environment`.
    #[serde(default)]
    pub env: HashMap<String, String>,
    pub environment: Option<SessionEnvironment>,
    pub cols: u16,
    pub rows: u16,
    pub persistence: Persistence,
    #[serde(default)]
    pub program_kind: SessionProgramKind,
    pub owner_id: Option<String>,
    /// Per-session scrollback cap. Absent delegates to the service's current
    /// global default; zero intentionally disables scrollback.
    #[serde(default, deserialize_with = "deserialize_optional_safe_u64")]
    pub scrollback_bytes: Option<u64>,
    /// The session's colors from its first instant, in place of the
    /// configuration's, kept across a configuration reload. Absent, the
    /// session follows the configuration. They are in the terminal before
    /// the child's first byte is read, so its first color query is answered
    /// from them, and the session is host-colored from birth.
    #[serde(default)]
    pub colors: Option<SessionColors>,
}

impl SpawnOptions {
    /// Advertise whether the default background is light or dark through
    /// `COLORFGBG` (the rxvt `fg;bg` palette-index convention). Programs that
    /// read it at startup instead of querying OSC 11 pick a matching theme.
    /// The background is the host's when it named `colors`, and the
    /// configuration's otherwise. A value the caller already set wins.
    pub(crate) fn hint_color_scheme(&mut self, configured_background: [u8; 3]) {
        let background = self
            .colors
            .as_ref()
            .map_or(configured_background, |colors| colors.background);
        let value = if background_is_light(background) {
            "0;15"
        } else {
            "15;0"
        };
        let variables = match self.environment.as_mut() {
            Some(SessionEnvironment::Inherit { overrides }) => overrides,
            Some(SessionEnvironment::Clean { variables }) => variables,
            None => &mut self.env,
        };
        variables
            .entry("COLORFGBG".to_owned())
            .or_insert_with(|| value.to_owned());
    }
}

/// Matches the VT shim's color-scheme answer: light when dark text
/// out-contrasts light text, i.e. WCAG relative luminance above ~0.179.
fn background_is_light(background: [u8; 3]) -> bool {
    let linear = |value: u8| {
        let v = f64::from(value) / 255.0;
        if v <= 0.04045 {
            v / 12.92
        } else {
            ((v + 0.055) / 1.055).powf(2.4)
        }
    };
    let luminance = 0.2126 * linear(background[0])
        + 0.7152 * linear(background[1])
        + 0.0722 * linear(background[2]);
    (luminance + 0.05) / 0.05 > 1.05 / (luminance + 0.05)
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum KeyAction {
    Down,
    Up,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct KeyInput {
    #[serde(rename = "type")]
    pub action: KeyAction,
    pub key: String,
    pub code: String,
    pub repeat: bool,
    pub shift: bool,
    pub control: bool,
    pub alt: bool,
    pub meta: bool,
    #[serde(default)]
    pub unshifted_codepoint: u32,
    /// The typing keyboard's macOS Option policy, Ghostty's
    /// `macos-option-as-alt`: `false` lets Option type the layout's characters.
    /// It rides each key because it belongs to the viewer, and several viewers
    /// can type into one session. An event without it keeps Option as Alt, the
    /// encoding every earlier client got.
    #[serde(default = "option_is_alt")]
    pub option_as_alt: bool,
}

fn option_is_alt() -> bool {
    true
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum MouseAction {
    Press,
    Release,
    Motion,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MouseInput {
    pub action: MouseAction,
    pub button: u8,
    pub x: f32,
    pub y: f32,
    pub screen_width: u32,
    pub screen_height: u32,
    pub cell_width: u32,
    pub cell_height: u32,
    pub padding_left: u32,
    pub padding_top: u32,
    pub shift: bool,
    pub control: bool,
    pub alt: bool,
    pub meta: bool,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionSummary {
    pub program_kind: Option<SessionProgramKind>,
    pub creation_id: Option<String>,
    pub input_used: Option<bool>,
    pub id: String,
    pub handle: String,
    pub executable: String,
    pub cols: u16,
    pub rows: u16,
    pub exited: bool,
    pub read_write: bool,
    pub title: Option<String>,
    pub cwd: Option<String>,
    pub bell_count: u64,
    pub pid: Option<u32>,
    pub created_at_ms: u64,
    pub exit_code: Option<i32>,
    pub exit_signal: Option<String>,
    pub requested_termination: Option<TerminationSource>,
    pub exit_outcome: Option<ExitOutcome>,
    pub owner_id: Option<String>,
    /// The retention class this host governs the session by, and the single
    /// source of truth for it — `set-persistence` rewrites it here.
    ///
    /// `None` for a replica of a session another host governs: reporting a
    /// class would assert a governance this host does not hold.
    pub persistence: Option<Persistence>,
    /// Effective local cap, or `None` for a replica governed by another host.
    pub scrollback_bytes: Option<u64>,
    pub activity: SessionActivity,
}

/// A session's working directory and title: what `session-metadata-changed`
/// reports.
///
/// The two travel together as absolute state, so a reader replaces what it
/// holds instead of merging partial updates. Geometry is left out: the terminal
/// reports a resize in the same effect, and a reader of the working directory
/// learns nothing from one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionMetadata {
    pub input_used: Option<bool>,
    pub cwd: Option<String>,
    pub title: Option<String>,
}

impl SessionMetadata {
    pub(crate) fn of(summary: &SessionSummary) -> Self {
        Self {
            cwd: summary.cwd.clone(),
            title: summary.title.clone(),
            input_used: summary.input_used,
        }
    }
}

/// Why a session ended, decided once — at the moment it left the registry.
///
/// The distinction is only truthful if it is computed at a single choke point:
/// sessions leave through several racing paths (natural exit, explicit close,
/// owner closure) and letting each path name its own cause would record
/// `Exited` or `Closed` according to which one happened to win.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "reason", rename_all = "kebab-case")]
pub enum SessionEndCause {
    Exited { code: Option<i32> },
    Closed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionTombstone {
    pub cause: SessionEndCause,
    pub ended_at_ms: u64,
}

/// What a host can honestly say about a session id. `Unknown` covers an
/// expired or never-written tombstone and must never be upgraded to a
/// specific end reason.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "kebab-case")]
pub enum SessionStatus {
    Live,
    Ended { cause: SessionEndCause },
    Unknown,
}

/// The exit evidence the removal choke point consults.
///
/// A trait rather than a direct [`Session`] call so the precedence rules can
/// be tested without spawning a pty.
pub trait SessionEndEvidence {
    /// Whether the child process is already known to have exited.
    fn has_exited(&self) -> bool;
    /// The exit code observed for that process, if it reported one.
    fn observed_exit_code(&self) -> Option<i32>;
}

impl SessionEndEvidence for Session {
    fn has_exited(&self) -> bool {
        Session::has_exited(self)
    }

    fn observed_exit_code(&self) -> Option<i32> {
        self.summary.lock().unwrap().exit_code
    }
}

/// Injectable so TTL expiry is testable without sleeping.
pub trait TombstoneClock: Send + Sync {
    fn now_ms(&self) -> u64;
}

struct SystemTombstoneClock;

impl TombstoneClock for SystemTombstoneClock {
    fn now_ms(&self) -> u64 {
        now_ms()
    }
}

pub const TOMBSTONE_CAPACITY: usize = 128;
pub const TOMBSTONE_TTL_MS: u64 = 24 * 60 * 60 * 1000;

/// Bounded evidence of why sessions ended, so a viewer that was disconnected
/// when it happened can still be told the truth instead of a guess.
///
/// Sits beside the session registry rather than inside it: the registry is a
/// bare `HashMap` type alias shared by every caller.
pub struct SessionTombstones {
    entries: Mutex<TombstoneEntries>,
    clock: Arc<dyn TombstoneClock>,
}

#[derive(Default)]
struct TombstoneEntries {
    by_id: HashMap<String, SessionTombstone>,
    /// Least recently used at the front; the eviction order for the cap.
    recency: VecDeque<String>,
}

impl Default for SessionTombstones {
    fn default() -> Self {
        Self::new()
    }
}

impl SessionTombstones {
    pub fn new() -> Self {
        Self::with_clock(Arc::new(SystemTombstoneClock))
    }

    pub fn with_clock(clock: Arc<dyn TombstoneClock>) -> Self {
        Self {
            entries: Mutex::new(TombstoneEntries::default()),
            clock,
        }
    }

    /// The single removal choke point: take the session out of the registry
    /// and record why, atomically.
    ///
    /// Lock order is registry then tombstones. Callers that already hold the
    /// registry guard must use [`SessionTombstones::remove_with_cause_locked`]
    /// instead — calling this while holding it deadlocks.
    pub fn remove_with_cause<S: SessionEndEvidence>(
        &self,
        sessions: &RwLock<HashMap<String, Arc<S>>>,
        session_id: &str,
    ) -> Option<Arc<S>> {
        self.remove_with_cause_locked(&mut sessions.write().unwrap(), session_id)
    }

    /// [`SessionTombstones::remove_with_cause`] for a caller that already
    /// holds the registry lock — which is what makes the cause atomic with the
    /// removal.
    ///
    /// Precedence: an observed process exit wins no matter which path
    /// triggered the removal, so `Closed` is reserved for sessions removed
    /// while still running. The first writer commits; a later removal of the
    /// same id finds nothing to remove and overwrites nothing.
    pub fn remove_with_cause_locked<S: SessionEndEvidence>(
        &self,
        sessions: &mut HashMap<String, Arc<S>>,
        session_id: &str,
    ) -> Option<Arc<S>> {
        let removed = sessions.remove(session_id)?;
        let cause = if removed.has_exited() {
            SessionEndCause::Exited {
                code: removed.observed_exit_code(),
            }
        } else {
            SessionEndCause::Closed
        };
        self.commit(session_id, cause);
        Some(removed)
    }

    /// A session still in the registry is `Live` even if its process has
    /// exited: it is listed and attachable, which is what a resuming viewer
    /// is asking about.
    pub fn session_status<S>(
        &self,
        sessions: &RwLock<HashMap<String, Arc<S>>>,
        session_id: &str,
    ) -> SessionStatus {
        let live = sessions.read().unwrap().contains_key(session_id);
        self.status_after_registry(live, session_id)
    }

    pub fn session_status_locked<S>(
        &self,
        sessions: &HashMap<String, Arc<S>>,
        session_id: &str,
    ) -> SessionStatus {
        self.status_after_registry(sessions.contains_key(session_id), session_id)
    }

    fn status_after_registry(&self, live: bool, session_id: &str) -> SessionStatus {
        if live {
            return SessionStatus::Live;
        }
        match self.lookup(session_id) {
            Some(tombstone) => SessionStatus::Ended {
                cause: tombstone.cause,
            },
            None => SessionStatus::Unknown,
        }
    }

    /// Read a tombstone, refreshing its recency. Expired entries are dropped
    /// on the way past rather than by a timer.
    pub fn lookup(&self, session_id: &str) -> Option<SessionTombstone> {
        let now = self.clock.now_ms();
        let mut entries = self.entries.lock().unwrap();
        entries.expire(now);
        let tombstone = *entries.by_id.get(session_id)?;
        entries.touch(session_id);
        Some(tombstone)
    }

    pub fn len(&self) -> usize {
        let now = self.clock.now_ms();
        let mut entries = self.entries.lock().unwrap();
        entries.expire(now);
        entries.by_id.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn commit(&self, session_id: &str, cause: SessionEndCause) {
        let now = self.clock.now_ms();
        let mut entries = self.entries.lock().unwrap();
        entries.expire(now);
        if entries.by_id.contains_key(session_id) {
            return;
        }
        entries.by_id.insert(
            session_id.to_owned(),
            SessionTombstone {
                cause,
                ended_at_ms: now,
            },
        );
        entries.recency.push_back(session_id.to_owned());
        while entries.by_id.len() > TOMBSTONE_CAPACITY {
            let Some(evicted) = entries.recency.pop_front() else {
                break;
            };
            entries.by_id.remove(&evicted);
        }
    }
}

impl TombstoneEntries {
    fn expire(&mut self, now_ms: u64) {
        if self.by_id.is_empty() {
            return;
        }
        self.by_id
            .retain(|_, tombstone| now_ms.saturating_sub(tombstone.ended_at_ms) < TOMBSTONE_TTL_MS);
        let by_id = &self.by_id;
        self.recency
            .retain(|session_id| by_id.contains_key(session_id));
    }

    fn touch(&mut self, session_id: &str) {
        let Some(position) = self
            .recency
            .iter()
            .position(|candidate| candidate == session_id)
        else {
            return;
        };
        self.recency.remove(position);
        self.recency.push_back(session_id.to_owned());
    }
}

/// Wakes the termination escalator the moment the session concludes, so each
/// grace period lasts only as long as the child actually needs.
/// Why a ladder rung stopped waiting.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PhaseWait {
    /// The child is gone and the reader ended. Deliberately NOT "concluded":
    /// the reap, the exit broadcast and the retention decision all still
    /// follow, and the drain waits on that later signal, not this one.
    Exited,
    /// This rung's grace elapsed; escalate to the next one.
    GraceElapsed,
    /// A deadline arrived — skip the remaining rungs and force the end.
    DeadlineReached,
}

/// Wakes the termination escalator the moment the session concludes, so each
/// grace period lasts only as long as the child actually needs.
///
/// It also carries the deadline, because a deadline that arrives *mid-wait*
/// would otherwise be invisible until the current grace elapsed. Setting one
/// wakes the escalator immediately, which is what lets a shutdown compress a
/// ladder that is already running.
struct ExitLatch {
    state: Mutex<LatchState>,
    condvar: Condvar,
}

struct LatchState {
    exited: bool,
    deadline: Option<Instant>,
}

impl ExitLatch {
    fn new() -> Self {
        Self {
            state: Mutex::new(LatchState {
                exited: false,
                deadline: None,
            }),
            condvar: Condvar::new(),
        }
    }

    fn notify(&self) {
        self.state.lock().unwrap().exited = true;
        self.condvar.notify_all();
    }

    /// Bound the remaining ladder. Min-combines, so the tightest deadline any
    /// caller asked for wins and a later, looser one cannot relax it.
    fn set_deadline(&self, deadline: Instant) {
        {
            let mut state = self.state.lock().unwrap();
            state.deadline = Some(match state.deadline {
                Some(existing) => existing.min(deadline),
                None => deadline,
            });
        }
        self.condvar.notify_all();
    }

    /// Only the Unix ladder scales its graces to the remaining budget; the
    /// Windows path has a single grace and relies on the deadline jump alone,
    /// so it never reads this.
    #[cfg(unix)]
    fn deadline(&self) -> Option<Instant> {
        self.state.lock().unwrap().deadline
    }

    /// Wait out one ladder rung, ending early on conclusion or on the deadline.
    fn wait_phase(&self, grace: Duration) -> PhaseWait {
        let grace_ends = Instant::now() + grace;
        let mut state = self.state.lock().unwrap();
        loop {
            if state.exited {
                return PhaseWait::Exited;
            }
            let now = Instant::now();
            if state.deadline.is_some_and(|deadline| deadline <= now) {
                return PhaseWait::DeadlineReached;
            }
            if now >= grace_ends {
                return PhaseWait::GraceElapsed;
            }
            // Wake for whichever comes first; a `set_deadline` in between
            // notifies and re-runs this loop with the tighter bound.
            let wake_at = match state.deadline {
                Some(deadline) => deadline.min(grace_ends),
                None => grace_ends,
            };
            let (next, _) = self
                .condvar
                .wait_timeout(state, wake_at.saturating_duration_since(now))
                .unwrap();
            state = next;
        }
    }
}

pub struct Session {
    /// Orders conditional release against every input path and view attachment.
    lifecycle: Mutex<()>,
    /// Seals owner release, not process termination: retained final output
    /// remains attachable after Stop until the owner actually releases it.
    released: AtomicBool,
    summary: Mutex<SessionSummary>,
    created_at_ms: u64,
    process: PtyProcess,
    exit_latch: ExitLatch,
    /// Flipped once the session has genuinely concluded: reaped, stamped, exit
    /// broadcast, retention decided. Strictly later than `exit_latch`, which
    /// fires at *exited* — before the reap — so a drain that must know the
    /// session is finished cannot use the latch for it.
    concluded: watch::Sender<bool>,
    model: Mutex<TerminalModel>,
    model_operation: Mutex<()>,
    /// Set once a host tells the session its colors, at create or by
    /// `set-colors`; a configuration reload leaves its colors alone from
    /// then on. Read and written only under `model_operation`, so a reload
    /// cannot apply the configuration's colors over a host's that landed
    /// after it looked.
    host_colored: AtomicBool,
    exited: AtomicBool,
    frames: FrameHub,
    on_exit: ExitCallback,
    authority: Mutex<ViewAuthority>,
    input_tx: mpsc::SyncSender<InputOperation>,
    replies: Arc<ReplyQueue>,
    input_order: Mutex<InputOrderState>,
    termination_started: AtomicBool,
    requested_termination: Mutex<Option<TerminationSource>>,
    logical_tx: broadcast::Sender<LogicalTerminalSnapshot>,
    selection_txs: Mutex<HashMap<String, watch::Sender<Option<TerminalSelection>>>>,
    control_tx: broadcast::Sender<ControlChanged>,
    control_state_tx: broadcast::Sender<ControlSnapshot>,
    activity_tx: broadcast::Sender<SessionActivity>,
    metadata_tx: broadcast::Sender<SessionMetadata>,
    program_kind: ResolvedProgramKind,
}

enum InputOperation {
    Shutdown,
    Text(String),
    Paste(String),
    Key(KeyInput),
    Mouse(MouseInput),
    Scroll(isize),
    ScrollTo(usize),
    Focus(bool),
    Interrupt,
    Automation(AutomationInputOperation),
}

impl InputOperation {
    fn consumes_session(&self) -> bool {
        match self {
            Self::Text(text) | Self::Paste(text) => !text.is_empty(),
            Self::Key(key) => {
                matches!(key.action, KeyAction::Down)
                    && !matches!(key.key.as_str(), "Shift" | "Control" | "Alt" | "Meta")
            }
            Self::Interrupt => true,
            _ => false,
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ReleaseCondition {
    Unused,
    Exited,
}

#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum ReleaseResult {
    Released,
    Gone,
    Attached,
    Busy,
    Running,
    Used,
    NotShell,
}

struct PtyProcess {
    /// Released when the session ends. On Windows that release is what lets the
    /// reader observe end of file; see `Session::start_exit_watcher`.
    master: Mutex<Option<Box<dyn MasterPty + Send>>>,
    /// Shared with the reply writer, which writes through it without holding
    /// the session: a write the PTY's peer never reads must not keep the
    /// session alive.
    writer: Arc<Mutex<Box<dyn Write + Send>>>,
    child: Mutex<Box<dyn Child + Send + Sync>>,
    /// Addresses the process group when signalling. Windows has no equivalent
    /// and consumes the identifier at spawn to build `tree` instead, so it
    /// keeps no copy.
    #[cfg(unix)]
    pid: Option<u32>,
    /// Write end of the reader's shutdown pipe. Termination's last resort:
    /// a surviving process that still holds the slave (an orphaned background
    /// job, a daemon that kept its stdio) would otherwise keep the reader from
    /// ever seeing end of file, and the session from ever concluding.
    #[cfg(unix)]
    reader_shutdown: Option<OwnedFd>,
    /// Stable birth identities and dynamically discovered membership for the
    /// Unix PTY session. Captured before the root can be reaped and reused.
    #[cfg(unix)]
    tree: Option<unix_process_tree::ProcessTree>,
    /// Owns the session's whole process tree. `None` when the job could not be
    /// created, which leaves termination on the direct child alone.
    #[cfg(windows)]
    tree: Option<process_tree::ProcessTree>,
}

struct ObservedProcessExit {
    exit_code: Option<i32>,
    exit_signal: Option<String>,
}

const INTERRUPT_GRACE: Duration = Duration::from_secs(2);
/// How long a Windows session outlives its child.
///
/// A session ends when its pseudoconsole closes, so this is both the window the
/// reader has to drain the child's last output and the window in which a client
/// can still attach to a session whose program returned at once. The Windows
/// integration fixtures print a marker and exit immediately, and rely on the
/// second of those; `windows_sessions_outlive_a_fast_child` states the bound.
#[cfg(windows)]
const EXIT_DRAIN: Duration = Duration::from_millis(150);
/// Grace between SIGTERM and SIGKILL. Windows escalates straight from the
/// interrupt to `Child::kill`, so it has no intermediate step to wait out.
#[cfg(unix)]
const TERMINATE_GRACE: Duration = Duration::from_secs(2);
/// Final grace between the SIGKILL sweep and forcing the reader shut. The
/// signals cover the root and foreground process groups, but a process outside
/// both that keeps the slave open would otherwise hold the reader — and with
/// it the session's exit accounting — forever.
#[cfg(unix)]
const FORCE_EOF_GRACE: Duration = Duration::from_secs(1);

/// Writes one batch whole: the writer mutex keeps it intact relative to every
/// other write to the PTY.
fn write_to_pty(writer: &Mutex<Box<dyn Write + Send>>, bytes: &[u8]) -> Result<()> {
    if bytes.is_empty() {
        return Ok(());
    }
    let mut writer = writer.lock().unwrap();
    writer.write_all(bytes)?;
    writer.flush()?;
    Ok(())
}

impl PtyProcess {
    fn resize(&self, cols: u16, rows: u16) -> Result<()> {
        let master = self.master.lock().unwrap();
        // Released once the session ends; a late resize has nothing to apply.
        let Some(master) = master.as_ref() else {
            return Ok(());
        };
        master.resize(PtySize {
            rows,
            cols,
            pixel_width: 0,
            pixel_height: 0,
        })?;
        Ok(())
    }

    fn wait(&self) -> ObservedProcessExit {
        match self.child.lock().unwrap().wait() {
            Ok(status) => ObservedProcessExit {
                exit_code: status
                    .signal()
                    .is_none()
                    .then(|| i32::try_from(status.exit_code()).ok())
                    .flatten(),
                exit_signal: status.signal().map(str::to_owned),
            },
            Err(_) => ObservedProcessExit {
                exit_code: None,
                exit_signal: None,
            },
        }
    }

    #[cfg(unix)]
    fn process_group_activity(
        &self,
        program_kind: ResolvedProgramKind,
        observed_at_ms: u64,
    ) -> SessionActivity {
        let foreground_process_group_id = self
            .master
            .lock()
            .unwrap()
            .as_ref()
            .and_then(|master| master.process_group_leader());
        let root_process_group_id = self.pid.and_then(|pid| {
            let pid = i32::try_from(pid).ok()?;
            let process_group_id = unsafe { libc::getpgid(pid) };
            (process_group_id > 0).then_some(process_group_id)
        });
        let kind = classify_process_group_activity(
            program_kind,
            root_process_group_id,
            foreground_process_group_id,
        );
        SessionActivity {
            kind,
            source: SessionActivitySource::ProcessGroup,
            confidence: SessionActivityConfidence::Heuristic,
            root_process_group_id,
            foreground_process_group_id,
            observed_at_ms,
        }
    }

    #[cfg(not(unix))]
    fn process_group_activity(
        &self,
        _program_kind: ResolvedProgramKind,
        observed_at_ms: u64,
    ) -> SessionActivity {
        SessionActivity::unsupported(observed_at_ms)
    }

    /// Force the poll-based reader to end as though the PTY reached end of
    /// file. A no-op when the master fd could not be duplicated at spawn and
    /// the session fell back to a blocking reader.
    #[cfg(unix)]
    fn force_reader_shutdown(&self) {
        if let Some(fd) = &self.reader_shutdown {
            let byte = [1_u8];
            let _ = unsafe { libc::write(fd.as_raw_fd(), byte.as_ptr().cast(), 1) };
        }
    }
}

/// The floor a rung is worth waiting at all; below it, waiting only delays the
/// sweep without giving a child a real chance to finish.
#[cfg(unix)]
const MINIMUM_GRACE: Duration = Duration::from_millis(50);

/// Fit the ladder to the time actually available.
///
/// With no deadline every rung gets its full default. With one, the remaining
/// time is split in the defaults' proportions (2:2:1) so a small budget still
/// buys a real SIGTERM grace instead of collapsing straight to SIGKILL — and
/// a budget too small to matter degrades to the floor, with the deadline jump
/// as the backstop.
#[cfg(unix)]
fn scaled_graces(deadline: Option<Instant>) -> [Duration; 3] {
    const DEFAULTS: [Duration; 3] = [INTERRUPT_GRACE, TERMINATE_GRACE, FORCE_EOF_GRACE];
    let Some(deadline) = deadline else {
        return DEFAULTS;
    };
    let remaining = deadline.saturating_duration_since(Instant::now());
    let full: Duration = DEFAULTS.iter().sum();
    if remaining >= full {
        return DEFAULTS;
    }
    DEFAULTS.map(|default| {
        let share = remaining.mul_f64(default.as_secs_f64() / full.as_secs_f64());
        share.clamp(MINIMUM_GRACE, default)
    })
}

/// Where the reader thread takes PTY output from.
///
/// Unix sessions poll a duplicate of the master alongside a shutdown pipe so
/// termination can force end of file; everywhere else (and on the rare Unix
/// host where the master exposes no fd) the reader blocks on the
/// `portable-pty` reader and ends when the platform closes the pipe.
enum ReaderSource {
    Blocking(Box<dyn Read + Send>),
    #[cfg(unix)]
    Polled {
        master: OwnedFd,
        shutdown: OwnedFd,
    },
}

#[cfg(unix)]
fn unix_reader_source(master: &(dyn MasterPty + Send)) -> Result<(ReaderSource, Option<OwnedFd>)> {
    let Some(fd) = master.as_raw_fd() else {
        return Ok((ReaderSource::Blocking(master.try_clone_reader()?), None));
    };
    let duplicated = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 0) };
    if duplicated < 0 {
        return Ok((ReaderSource::Blocking(master.try_clone_reader()?), None));
    }
    let master = unsafe { OwnedFd::from_raw_fd(duplicated) };
    let mut pipe_fds = [0_i32; 2];
    if unsafe { libc::pipe(pipe_fds.as_mut_ptr()) } != 0 {
        return Err(std::io::Error::last_os_error()).context("create reader shutdown pipe");
    }
    let (shutdown_rx, shutdown_tx) = unsafe {
        (
            OwnedFd::from_raw_fd(pipe_fds[0]),
            OwnedFd::from_raw_fd(pipe_fds[1]),
        )
    };
    for fd in [&shutdown_rx, &shutdown_tx] {
        unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) };
    }
    Ok((
        ReaderSource::Polled {
            master,
            shutdown: shutdown_rx,
        },
        Some(shutdown_tx),
    ))
}

/// Read PTY output until end of file, an unrecoverable error, or a byte on the
/// shutdown pipe. The master fd stays blocking; poll gates every read, so a
/// read never blocks without data.
#[cfg(unix)]
fn polled_read_loop(master: &OwnedFd, shutdown: &OwnedFd, output_tx: &mpsc::SyncSender<Vec<u8>>) {
    let mut bytes = [0_u8; 16 * 1024];
    loop {
        let mut fds = [
            libc::pollfd {
                fd: master.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: shutdown.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        let ready = unsafe { libc::poll(fds.as_mut_ptr(), 2, -1) };
        if ready < 0 {
            if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return;
        }
        // Shutdown wins over pending output: it only fires seconds after a
        // termination the client already observed, and a survivor that keeps
        // writing must not be able to hold the reader open by doing so.
        if fds[1].revents != 0 {
            return;
        }
        if fds[0].revents != 0 {
            let count =
                unsafe { libc::read(master.as_raw_fd(), bytes.as_mut_ptr().cast(), bytes.len()) };
            if count < 0 {
                let error = std::io::Error::last_os_error();
                if error.kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                // Linux reports EIO once every slave has gone.
                return;
            }
            if count == 0 {
                // BSD and macOS report end of file instead.
                return;
            }
            if output_tx.send(bytes[..count as usize].to_vec()).is_err() {
                return;
            }
        }
    }
}

const PRIVATE_SERVICE_ENVIRONMENT_KEYS: &[&str] = &[
    "GHOSTTEA_AUTH_TOKEN",
    "TERMINALD_AUTH_TOKEN",
    "GHOSTTEA_CONTROL_SOCKET",
    "TERMINALD_CONTROL_SOCKET",
    "GHOSTTEA_FRAME_SOCKET",
    "TERMINALD_FRAME_SOCKET",
    "GHOSTTEA_FONT_DIR",
    "TERMINALD_FONT_DIR",
    "TRUFFLE_TEST_AUTHKEY",
    "TRUFFLE_SIDECAR_PATH",
];

const PRIVATE_SERVICE_ENVIRONMENT_PREFIXES: &[&str] = &[
    "GHOSTTEA_TRUFFLE_",
    "TERMINALD_TRUFFLE_",
    "GHOSTTEA_EXTERNAL_",
];

// Windows preserves environment-key spelling but resolves names without
// regard to ASCII case. Secret removal must make its keep/drop decision in
// that same case regime; Unix environment names remain byte-sensitive.
#[cfg(windows)]
fn environment_key_equals(key: &str, private_key: &str) -> bool {
    key.eq_ignore_ascii_case(private_key)
}

#[cfg(not(windows))]
fn environment_key_equals(key: &str, private_key: &str) -> bool {
    key == private_key
}

#[cfg(windows)]
fn environment_key_has_prefix(key: &str, private_prefix: &str) -> bool {
    key.as_bytes()
        .get(..private_prefix.len())
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(private_prefix.as_bytes()))
}

#[cfg(not(windows))]
fn environment_key_has_prefix(key: &str, private_prefix: &str) -> bool {
    key.starts_with(private_prefix)
}

fn is_private_service_environment(key: &str, extra_prefixes: &[String]) -> bool {
    PRIVATE_SERVICE_ENVIRONMENT_KEYS
        .iter()
        .any(|private_key| environment_key_equals(key, private_key))
        || PRIVATE_SERVICE_ENVIRONMENT_PREFIXES
            .iter()
            .any(|prefix| environment_key_has_prefix(key, prefix))
        || extra_prefixes
            .iter()
            .any(|prefix| environment_key_has_prefix(key, prefix))
}

fn remove_private_service_environment(
    command: &mut CommandBuilder,
    inherited_keys: impl IntoIterator<Item = String>,
    extra_prefixes: &[String],
) {
    for key in inherited_keys {
        if is_private_service_environment(&key, extra_prefixes) {
            command.env_remove(key);
        }
    }
}

fn configure_environment(
    command: &mut CommandBuilder,
    legacy: HashMap<String, String>,
    environment: Option<SessionEnvironment>,
    extra_private_prefixes: &[String],
) {
    let environment = environment.unwrap_or(SessionEnvironment::Inherit { overrides: legacy });
    match environment {
        SessionEnvironment::Inherit { overrides } => {
            remove_private_service_environment(
                command,
                std::env::vars().map(|(key, _)| key),
                extra_private_prefixes,
            );
            for (key, value) in overrides {
                command.env(key, value);
            }
        }
        SessionEnvironment::Clean { variables } => {
            command.env_clear();
            for (key, value) in variables {
                command.env(key, value);
            }
        }
    }
    command.env("TERM", "xterm-256color");
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn resolve_program_kind(
    configured: SessionProgramKind,
    executable: &str,
    args: &[String],
) -> ResolvedProgramKind {
    match configured {
        SessionProgramKind::InteractiveShell => ResolvedProgramKind::InteractiveShell,
        SessionProgramKind::Application => ResolvedProgramKind::Application,
        SessionProgramKind::Auto => {
            let executable = Path::new(executable)
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or(executable)
                .trim_start_matches('-');
            let recognized_shell = matches!(
                executable,
                "sh" | "ash"
                    | "bash"
                    | "dash"
                    | "elvish"
                    | "fish"
                    | "ksh"
                    | "mksh"
                    | "nu"
                    | "xonsh"
                    | "zsh"
            );
            let invokes_command = args
                .iter()
                .any(|arg| arg == "-c" || arg == "--command" || !arg.starts_with('-'));
            if recognized_shell && !invokes_command {
                ResolvedProgramKind::InteractiveShell
            } else if recognized_shell {
                ResolvedProgramKind::Application
            } else {
                ResolvedProgramKind::Unknown
            }
        }
    }
}

impl Session {
    pub fn spawn(
        options: SpawnOptions,
        frames: FrameHub,
        text_engine: Arc<Mutex<TextEngine>>,
        on_exit: ExitCallback,
    ) -> Result<Arc<Self>> {
        Self::spawn_with_private_env_prefixes(options, frames, text_engine, &[], on_exit)
    }

    /// Spawn a standalone session while stripping additional host-private
    /// environment prefixes from inherited child state.
    ///
    /// Embedders that also run [`crate::TerminalService`] should normally use
    /// [`crate::ServiceSessions::spawn`], which additionally applies the live
    /// service configuration, registry, shutdown, tombstone, ownership, and
    /// lifecycle policy. This lower-level constructor exists for hosts that
    /// deliberately own those policies themselves.
    pub fn spawn_with_private_env_prefixes(
        options: SpawnOptions,
        frames: FrameHub,
        text_engine: Arc<Mutex<TextEngine>>,
        extra_private_prefixes: &[String],
        on_exit: ExitCallback,
    ) -> Result<Arc<Self>> {
        let scrollback_bytes =
            usize::try_from(options.scrollback_bytes.unwrap_or(DEFAULT_SCROLLBACK_BYTES))
                .context("scrollbackBytes does not fit this platform")?;
        Self::spawn_configured(
            options,
            frames,
            text_engine,
            extra_private_prefixes,
            scrollback_bytes,
            on_exit,
        )
    }

    pub(crate) fn spawn_configured(
        options: SpawnOptions,
        frames: FrameHub,
        text_engine: Arc<Mutex<TextEngine>>,
        extra_private_prefixes: &[String],
        scrollback_bytes: usize,
        on_exit: ExitCallback,
    ) -> Result<Arc<Self>> {
        let SpawnOptions {
            creation_id,
            executable,
            args,
            cwd,
            env,
            environment,
            cols,
            rows,
            persistence,
            program_kind,
            owner_id,
            scrollback_bytes: _,
            colors,
        } = options;
        let program_kind = resolve_program_kind(program_kind, &executable, &args);
        let pair = native_pty_system()
            .openpty(PtySize {
                rows,
                cols,
                pixel_width: 0,
                pixel_height: 0,
            })
            .map_err(|error| {
                // portable-pty has already rendered its io::Error into this
                // string, so stage is the only honest typed fact available.
                let message = error.to_string();
                error.context(ControlFailure {
                    message,
                    stage: "openpty",
                    code: None,
                    os_error: None,
                })
            })?;
        let mut command = CommandBuilder::new(&executable);
        command.args(args);
        if let Some(cwd) = cwd {
            command.cwd(cwd);
        }
        configure_environment(&mut command, env, environment, extra_private_prefixes);
        let link_cwd = command
            .get_cwd()
            .map(std::path::PathBuf::from)
            .or_else(|| std::env::current_dir().ok())
            .map(|path| {
                if path.is_absolute() {
                    path
                } else {
                    std::env::current_dir().unwrap_or_default().join(path)
                }
            })
            .and_then(|path| path.into_os_string().into_string().ok());
        let link_home = command
            .get_env("HOME")
            .or_else(|| command.get_env("USERPROFILE"))
            .and_then(|value| value.to_str())
            .map(str::to_owned);
        let child = pair.slave.spawn_command(command).map_err(|error| {
            // `Command::spawn` keeps its io::Error in the anyhow chain, but
            // portable-pty resolves an absolute executable first and renders
            // a failed `access(2)` into a string. Probe the caller-supplied
            // absolute path while it is still available so that common
            // missing-path and permission refusals retain typed metadata too.
            // This is deliberately a filesystem probe, not error-string
            // parsing; a real spawn error remains the authoritative source.
            let path_error = if typed_io_error(&error).is_none() {
                absolute_executable_error(&executable)
            } else {
                None
            };
            let io_error = typed_io_error(&error).or(path_error.as_ref());
            let metadata = ControlFailure {
                message: "failed to spawn PTY command".to_owned(),
                stage: "spawn",
                code: spawn_error_code(io_error),
                os_error: io_error.and_then(std::io::Error::raw_os_error),
            };
            error.context(metadata)
        })?;
        let pid = child.process_id();
        // Adopt the tree before anything else so a shell that starts a
        // background job is already inside the job object. A failure here is
        // not fatal: termination falls back to the direct child.
        #[cfg(unix)]
        let process_tree = pid.and_then(|pid| {
            let tree = unix_process_tree::ProcessTree::capture(pid);
            if tree.is_none() {
                eprintln!("[ghosttea] could not pin process-tree identity for pid {pid}");
            }
            tree
        });
        // Duplicated before the child moves behind its mutex, so the exit
        // watcher never has to take that lock to learn the child is gone.
        #[cfg(windows)]
        let exit_handle = child.as_raw_handle().and_then(|handle| {
            process_tree::ExitHandle::duplicate(handle as isize)
                .inspect_err(|error| {
                    eprintln!("[ghosttea] failed to duplicate the child handle: {error}");
                })
                .ok()
        });
        #[cfg(windows)]
        let process_tree = pid.and_then(|pid| match process_tree::ProcessTree::adopt(pid) {
            Ok(tree) => Some(tree),
            Err(error) => {
                eprintln!("[ghosttea] failed to own the process tree for pid {pid}: {error}");
                None
            }
        });
        drop(pair.slave);
        #[cfg(unix)]
        let (reader_source, reader_shutdown) = unix_reader_source(pair.master.as_ref())?;
        #[cfg(not(unix))]
        let reader_source = ReaderSource::Blocking(pair.master.try_clone_reader()?);
        let writer = pair.master.take_writer()?;
        let (input_tx, input_rx) = mpsc::sync_channel(1024);
        let id = Uuid::new_v4().to_string();
        let id_bytes = *Uuid::parse_str(&id)?.as_bytes();
        let handle = u64::from_le_bytes(id_bytes[..8].try_into().unwrap());
        let session_epoch = u64::from_le_bytes(id_bytes[8..].try_into().unwrap()).max(1);
        let created_at_ms = now_ms();
        let (logical_tx, _) = broadcast::channel(8);
        let (control_tx, _) = broadcast::channel(16);
        let (control_state_tx, _) = broadcast::channel(16);
        let (activity_tx, _) = broadcast::channel(16);
        let (metadata_tx, _) = broadcast::channel(16);
        let runtime = Arc::new(TerminalRuntime::from_shared_text_engine(text_engine));
        let mut model = TerminalModel::new(
            runtime,
            TerminalModelOptions {
                session_handle: handle,
                session_epoch,
                layout_epoch: 1,
                cols,
                rows,
                scrollback_bytes,
            },
        )?;
        model.set_link_context(link_cwd.clone(), link_home);
        // A host's colors are in the terminal before the reader starts, so
        // whatever the child asks first is answered from them.
        let host_colored = colors.is_some();
        if let Some(colors) = colors {
            model.set_initial_appearance(
                colors.foreground,
                colors.background,
                colors.cursor,
                &colors.palette,
            )?;
        }
        let session = Arc::new(Self {
            lifecycle: Mutex::new(()),
            released: AtomicBool::new(false),
            summary: Mutex::new(SessionSummary {
                program_kind: Some(match program_kind {
                    ResolvedProgramKind::InteractiveShell => SessionProgramKind::InteractiveShell,
                    ResolvedProgramKind::Application => SessionProgramKind::Application,
                    ResolvedProgramKind::Unknown => SessionProgramKind::Auto,
                }),
                creation_id,
                input_used: Some(false),
                id,
                handle: handle.to_string(),
                executable,
                cols,
                rows,
                exited: false,
                read_write: true,
                title: None,
                cwd: link_cwd,
                bell_count: 0,
                pid,
                created_at_ms,
                exit_code: None,
                exit_signal: None,
                requested_termination: None,
                exit_outcome: None,
                owner_id,
                persistence: Some(persistence),
                scrollback_bytes: Some(scrollback_bytes as u64),
                activity: SessionActivity::unsupported(created_at_ms),
            }),
            created_at_ms,
            process: PtyProcess {
                master: Mutex::new(Some(pair.master)),
                writer: Arc::new(Mutex::new(writer)),
                child: Mutex::new(child),
                #[cfg(unix)]
                pid,
                #[cfg(unix)]
                reader_shutdown,
                #[cfg(unix)]
                tree: process_tree,
                #[cfg(windows)]
                tree: process_tree,
            },
            exit_latch: ExitLatch::new(),
            concluded: watch::channel(false).0,
            model: Mutex::new(model),
            model_operation: Mutex::new(()),
            host_colored: AtomicBool::new(host_colored),
            exited: AtomicBool::new(false),
            frames,
            on_exit,
            authority: Mutex::new(ViewAuthority::new(cols, rows)),
            input_tx,
            replies: Arc::new(ReplyQueue::default()),
            input_order: Mutex::new(InputOrderState::default()),
            termination_started: AtomicBool::new(false),
            requested_termination: Mutex::new(None),
            logical_tx,
            selection_txs: Mutex::new(HashMap::new()),
            control_tx,
            control_state_tx,
            activity_tx,
            metadata_tx,
            program_kind,
        });
        let _ = session.sample_activity();
        Self::start_input_actor(&session, input_rx);
        Self::start_reply_writer(&session);
        #[cfg(windows)]
        Self::start_exit_watcher(&session, exit_handle);
        Self::start_reader(&session, reader_source);
        Ok(session)
    }

    fn start_reply_writer(session: &Arc<Self>) {
        let queue = session.replies.clone();
        let writer = session.process.writer.clone();
        let id = session.id();
        thread::Builder::new()
            .name(format!("pty-replies-{id}"))
            .spawn(move || {
                // The thread holds the queue and the writer, never the session:
                // a reply the PTY's peer never reads must not keep the session
                // alive. It delivers every batch it receives, including one
                // queued before the session concluded, and stops once the queue
                // is closed and empty or a write fails.
                while let Some(bytes) = queue.recv() {
                    // The writer mutex keeps a reply batch intact relative to
                    // user input. Neither path holds a model lock during I/O.
                    if let Err(error) = write_to_pty(&writer, &bytes) {
                        eprintln!("[ghosttea] terminal reply write failed for {id}: {error:#}");
                        break;
                    }
                }
                queue.close();
            })
            .expect("PTY reply writer");
    }

    fn start_input_actor(session: &Arc<Self>, input_rx: mpsc::Receiver<InputOperation>) {
        let session_id = session.id();
        let writer = session.process.writer.clone();
        let session = Arc::downgrade(session);
        std::thread::Builder::new()
            .name(format!("pty-input-{session_id}"))
            .spawn(move || {
                while let Ok(operation) = input_rx.recv() {
                    if matches!(operation, InputOperation::Shutdown) {
                        break;
                    }
                    // The session is held only while the operation is encoded
                    // and applied to the model. The write that follows can wait
                    // on a peer that never reads, and must not keep it alive.
                    // One actor thread and the writer mutex keep input in order
                    // and each batch whole.
                    let input = {
                        let Some(alive) = Weak::upgrade(&session) else {
                            break;
                        };
                        if alive.has_exited() {
                            break;
                        }
                        alive.prepare_input(operation)
                    };
                    if let Err(error) = input.and_then(|bytes| write_to_pty(&writer, &bytes)) {
                        eprintln!("[ghosttea] PTY input failed for {session_id}: {error:#}");
                    }
                    if Weak::upgrade(&session).is_none_or(|alive| alive.has_exited()) {
                        break;
                    }
                }
            })
            .expect("PTY input actor");
    }

    /// Make a Windows session's exit observable.
    ///
    /// A Unix PTY reports end of file on the master once the last slave handle
    /// closes, so the reader ends on its own when the child exits. ConPTY keeps
    /// the output pipe open until the pseudoconsole itself closes, which
    /// `portable-pty` does when the master drops — so without this the reader
    /// blocks forever, the session never reports its exit, and it never leaves
    /// the registry.
    ///
    /// Releasing the master closes the pseudoconsole and ends the reader, which
    /// runs the same teardown a Unix session reaches by itself.
    #[cfg(windows)]
    fn start_exit_watcher(session: &Arc<Self>, exit: Option<process_tree::ExitHandle>) {
        /// How long to block on the child before checking whether the session
        /// still exists. Long enough that an idle pane costs almost nothing,
        /// short enough that a dropped session releases its watcher promptly.
        const POLL: Duration = Duration::from_millis(500);
        /// Time for the reader to drain what the child wrote just before
        /// exiting. Closing the pseudoconsole discards anything still buffered.
        ///
        /// This also decides how long a session that exits immediately stays
        /// attachable, which the integration fixtures rely on; see
        /// [`EXIT_DRAIN`] and the test that holds the two together.
        const DRAIN: Duration = EXIT_DRAIN;

        let watcher_id = session.id();
        let session = Arc::downgrade(session);
        std::thread::Builder::new()
            .name(format!("pty-exit-{watcher_id}"))
            .spawn(move || {
                loop {
                    // Waiting on an owned duplicate rather than polling the
                    // child keeps this off the lock that terminating needs, and
                    // costs one wake per interval instead of one per poll.
                    let exited = match &exit {
                        Some(exit) => exit.exited(POLL),
                        // Without a handle to wait on, fall back to asking.
                        None => {
                            std::thread::sleep(POLL);
                            match Weak::upgrade(&session) {
                                Some(alive) => matches!(
                                    alive.process.child.lock().unwrap().try_wait(),
                                    Ok(Some(_))
                                ),
                                None => return,
                            }
                        }
                    };
                    if !exited {
                        // The session was dropped, which released the master
                        // with it, so there is nothing left to close.
                        if Weak::upgrade(&session).is_none() {
                            return;
                        }
                        continue;
                    }
                    std::thread::sleep(DRAIN);
                    let Some(alive) = Weak::upgrade(&session) else {
                        return;
                    };
                    let master = alive.process.master.lock().unwrap().take();
                    // Closing the pseudoconsole can wait on conhost, so the
                    // session is let go first: nothing holds it alive while it
                    // waits on the PTY's peer.
                    drop(alive);
                    drop(master);
                    return;
                }
            })
            .expect("PTY exit watcher");
    }

    fn start_reader(session: &Arc<Self>, source: ReaderSource) {
        const FRAME_INTERVAL: Duration = Duration::from_millis(8);
        const MAX_BATCH_BYTES: usize = 256 * 1024;
        let (output_tx, output_rx) = mpsc::sync_channel::<Vec<u8>>(32);
        let reader_id = session.id();
        std::thread::Builder::new()
            .name(format!("pty-read-{reader_id}"))
            .spawn(move || match source {
                ReaderSource::Blocking(mut reader) => {
                    let mut bytes = [0_u8; 16 * 1024];
                    while let Ok(count) = reader.read(&mut bytes) {
                        if count == 0 {
                            break;
                        }
                        if output_tx.send(bytes[..count].to_vec()).is_err() {
                            break;
                        }
                    }
                }
                #[cfg(unix)]
                ReaderSource::Polled { master, shutdown } => {
                    polled_read_loop(&master, &shutdown, &output_tx);
                }
            })
            .expect("PTY read thread");

        let session = Arc::clone(session);
        std::thread::Builder::new()
            .name(format!("pty-frame-{}", session.id()))
            .spawn(move || {
                while let Ok(first) = output_rx.recv() {
                    let deadline = Instant::now() + FRAME_INTERVAL;
                    let mut batch = first;
                    while batch.len() < MAX_BATCH_BYTES {
                        let now = Instant::now();
                        if now >= deadline {
                            break;
                        }
                        match output_rx.recv_timeout(deadline.saturating_duration_since(now)) {
                            Ok(bytes) => batch.extend_from_slice(&bytes),
                            Err(mpsc::RecvTimeoutError::Timeout) => break,
                            Err(mpsc::RecvTimeoutError::Disconnected) => break,
                        }
                    }
                    let render = if session.has_active_views() {
                        RenderRequest::Damage
                    } else {
                        RenderRequest::None
                    };
                    let _operation = session.model_operation.lock().unwrap();
                    let update = session.model.lock().unwrap().feed(&batch, render);
                    match update {
                        Ok(update) => session.execute_update(update, _operation),
                        Err(error) => {
                            eprintln!("terminal model feed failed for {}: {error:#}", session.id())
                        }
                    }
                }
                session.exited.store(true, Ordering::Release);
                session.replies.close();
                session.exit_latch.notify();
                // Wake the input actor even when no more user input will arrive.
                // The actor only holds a Weak reference while blocked, so this
                // message is lifecycle coordination rather than an ownership
                // requirement.
                let _ = session.input_tx.try_send(InputOperation::Shutdown);
                let observed = session.process.wait();
                let requested_termination = *session.requested_termination.lock().unwrap();
                let exit_outcome = classify_exit(
                    observed.exit_code,
                    observed.exit_signal.as_deref(),
                    requested_termination,
                );
                let exit = SessionExit {
                    exit_code: observed.exit_code,
                    exit_signal: observed.exit_signal,
                    requested_termination,
                    exit_outcome,
                };
                {
                    let mut summary = session.summary.lock().unwrap();
                    summary.exited = true;
                    summary.exit_code = exit.exit_code;
                    summary.exit_signal.clone_from(&exit.exit_signal);
                    summary.requested_termination = exit.requested_termination;
                    summary.exit_outcome = Some(exit.exit_outcome);
                }
                if session.has_active_views() {
                    let _operation = session.model_operation.lock().unwrap();
                    // Drop the model guard before executing effects: selection
                    // publication snapshots the model again, and a match
                    // scrutinee temporary otherwise lives through the arm.
                    let update = session.model.lock().unwrap().refresh(RenderRequest::Damage);
                    match update {
                        Ok(update) => session.execute_update(update, _operation),
                        Err(error) => eprintln!(
                            "terminal model final refresh failed for {}: {error:#}",
                            session.id()
                        ),
                    }
                }
                (session.on_exit)(session.id(), exit);
                // Last act, deliberately after `on_exit` returns: an observer
                // that sees this knows the exit was broadcast and retention was
                // already decided, not merely that the child died.
                // `send_replace`, not `send`: `send` fails when no receiver
                // exists yet and then *discards the update*, so a session that
                // concludes before anyone subscribes would stay `false`
                // forever and every later subscriber would wait on a
                // transition that already happened.
                session.concluded.send_replace(true);
            })
            .expect("PTY reader thread");
    }

    // Publication stays ordered under model_operation. Only the reply handoff
    // may wait, and it takes ownership of the guard so no caller can
    // accidentally keep the model locked during transport backpressure.
    fn execute_update(&self, update: TerminalUpdate, operation: MutexGuard<'_, ()>) {
        let mut replies = Vec::new();
        self.announce_selections(self.model.lock().unwrap().view_selections());
        for effect in update {
            match effect {
                TerminalEffect::WriteToTransport(bytes) => {
                    if replies.is_empty() {
                        replies = bytes;
                    } else {
                        replies.extend(bytes);
                    }
                }
                TerminalEffect::MetadataChanged(metadata) => self.apply_metadata(metadata),
                TerminalEffect::Bell => {
                    let mut summary = self.summary.lock().unwrap();
                    summary.bell_count = summary.bell_count.saturating_add(1);
                }
                TerminalEffect::ClipboardRequest(ClipboardRequest::Write(_)) => {
                    // The existing desktop renderer applies clipboard policy from the
                    // matching ordered TRF1 frame. Native Apple hosts handle this effect
                    // directly at their policy boundary.
                }
                TerminalEffect::LogicalSnapshotReady(snapshot) => {
                    let _ = self.logical_tx.send(snapshot);
                }
                TerminalEffect::FrameReady(frame) => {
                    self.frames.publish(frame);
                }
            }
        }
        let reply = (!replies.is_empty()).then(|| self.replies.prepare(replies));
        drop(operation);
        if let Some(reply) = reply {
            // One line per overflow: every later reply is dropped with it until
            // the writer takes the batch.
            if let Sent::Dropped {
                bytes,
                overflow_began: true,
            } = self.replies.send(reply)
            {
                eprintln!(
                    "[ghosttea] dropping terminal replies for {} from a {bytes}-byte reply on: it is terminating and its PTY stopped reading",
                    self.id()
                );
            }
        }
    }

    pub fn id(&self) -> String {
        self.summary.lock().unwrap().id.clone()
    }
    pub fn owner_id(&self) -> Option<String> {
        self.summary.lock().unwrap().owner_id.clone()
    }
    pub fn transfer_owner(&self, expected_owner_id: &str, owner_id: &str) -> bool {
        let mut summary = self.summary.lock().unwrap();
        if summary.owner_id.as_deref() != Some(expected_owner_id) {
            return false;
        }
        summary.owner_id = Some(owner_id.to_owned());
        true
    }
    pub fn summary(&self) -> SessionSummary {
        self.summary.lock().unwrap().clone()
    }

    pub fn sample_activity(&self) -> Option<SessionActivity> {
        if self.has_exited() {
            return None;
        }
        let next = self
            .process
            .process_group_activity(self.program_kind, now_ms());
        let changed = {
            let mut summary = self.summary.lock().unwrap();
            if summary.activity.observed_at_ms != 0 && summary.activity.same_observation(&next) {
                false
            } else {
                summary.activity = next.clone();
                true
            }
        };
        if !changed {
            return None;
        }
        let _ = self.activity_tx.send(next.clone());
        Some(next)
    }

    pub fn subscribe_activity(&self) -> broadcast::Receiver<SessionActivity> {
        self.activity_tx.subscribe()
    }

    pub fn announce_activity(&self) {
        let _ = self
            .activity_tx
            .send(self.summary.lock().unwrap().activity.clone());
    }

    /// Record the terminal's metadata in the summary, and announce the working
    /// directory and title only when one of them changed.
    ///
    /// The core reports geometry in the same effect, and most prompts send an
    /// identical OSC 7 every time they draw; neither is news to a reader. The
    /// announcement leaves under `model_operation`, so it keeps the order of the
    /// output that caused it.
    fn apply_metadata(&self, metadata: TerminalMetadata) {
        let changed = {
            let mut summary = self.summary.lock().unwrap();
            let previous = SessionMetadata::of(&summary);
            summary.cols = metadata.cols;
            summary.rows = metadata.rows;
            summary.title = metadata.title;
            summary.cwd = metadata.cwd;
            let next = SessionMetadata::of(&summary);
            (next != previous).then_some(next)
        };
        if let Some(next) = changed {
            let _ = self.metadata_tx.send(next);
        }
    }

    pub fn subscribe_metadata(&self) -> broadcast::Receiver<SessionMetadata> {
        self.metadata_tx.subscribe()
    }

    /// The working directory and title as the summary holds them now: what a
    /// subscriber that lagged re-reads.
    pub fn metadata(&self) -> SessionMetadata {
        SessionMetadata::of(&self.summary.lock().unwrap())
    }

    /// Format a view's selection, and track and announce it as that view's.
    ///
    /// Unfenced: nothing checks that `view_id` is still attached, so a read
    /// that races the view's detach tracks a selection for a view that is gone
    /// and recreates its publisher, which every later frame then announces.
    /// [`Session::selection_text_for_attachment`] is the fenced read.
    pub fn selection_text(
        &self,
        view_id: &str,
        start_column: u16,
        start_row: u32,
        end_column: u16,
        end_row: u32,
        select_all: bool,
    ) -> Result<String> {
        let operation = self.model_operation.lock().unwrap();
        self.track_view_selection(
            operation,
            view_id,
            (start_column, start_row),
            (end_column, end_row),
            select_all,
        )
    }

    /// [`Session::selection_text`] fenced on the reader's attachment: the view
    /// must be attached, by `client_id`, at `attachment_epoch`, or the read is
    /// refused and nothing is formatted, tracked or announced. A read-only view
    /// may read; a selection is not input.
    ///
    /// Lock order: the authority, then `model_operation`. That is the one order
    /// this session takes them in (`claim_control`, `claim_control_checked`,
    /// `resize_view` and `resize_view_checked` hold the authority across
    /// `apply_resize`'s `model_operation`), so taking `model_operation` first
    /// would deadlock against a resizing claim on the same session. The read
    /// holds the authority only while it waits for `model_operation`, and drops
    /// it before formatting: this session's attaches, detaches, claims and
    /// input wait behind a read for at most the model's current batch, as they
    /// already do behind a resizing claim.
    ///
    /// That hand-over is also what keeps a detached view's selection gone. A
    /// detach takes the authority, then `model_operation` to remove the view's
    /// selection and publisher. A read authorized before the detach already
    /// holds `model_operation` when the detach can take the authority, so the
    /// removal runs after the read and removes what it tracked; a read after
    /// the detach is refused.
    #[allow(clippy::too_many_arguments)]
    pub fn selection_text_for_attachment(
        &self,
        view_id: &str,
        client_id: &str,
        attachment_epoch: u64,
        start_column: u16,
        start_row: u32,
        end_column: u16,
        end_row: u32,
        select_all: bool,
    ) -> Result<String> {
        let authority = self.authority.lock().unwrap();
        authority.authorize_read(view_id, client_id, attachment_epoch)?;
        let operation = self.model_operation.lock().unwrap();
        drop(authority);
        self.track_view_selection(
            operation,
            view_id,
            (start_column, start_row),
            (end_column, end_row),
            select_all,
        )
    }

    /// Format `view_id`'s selection, then track and announce it as that view's,
    /// under the caller's `model_operation`, so the announcement keeps its
    /// order among the session's frames.
    fn track_view_selection(
        &self,
        _operation: MutexGuard<'_, ()>,
        view_id: &str,
        start: (u16, u32),
        end: (u16, u32),
        select_all: bool,
    ) -> Result<String> {
        let (text, selection) = {
            let mut model = self.model.lock().unwrap();
            let text = model
                .selection_text_for(view_id, start, end, select_all)
                .context("format terminal selection")?;
            (text, model.selection_for(view_id))
        };
        self.announce_selection(view_id, selection);
        Ok(text)
    }
    pub fn session_epoch(&self) -> u64 {
        self.model.lock().unwrap().session_epoch()
    }
    pub fn created_at_ms(&self) -> u64 {
        self.created_at_ms
    }
    pub fn logical_snapshot(&self) -> Option<LogicalTerminalSnapshot> {
        self.model.lock().unwrap().latest_logical()
    }
    pub fn subscribe_logical(&self) -> broadcast::Receiver<LogicalTerminalSnapshot> {
        self.logical_tx.subscribe()
    }
    pub fn selection_snapshot(&self, view_id: &str) -> Option<TerminalSelection> {
        self.model.lock().unwrap().selection_for(view_id)
    }
    pub fn subscribe_selection(&self, view_id: &str) -> watch::Receiver<Option<TerminalSelection>> {
        let initial = self.model.lock().unwrap().selection_for(view_id);
        self.selection_txs
            .lock()
            .unwrap()
            .entry(view_id.to_owned())
            .or_insert_with(|| watch::channel(initial).0)
            .subscribe()
    }

    fn announce_selection(&self, view_id: &str, selection: Option<TerminalSelection>) {
        let mut publishers = self.selection_txs.lock().unwrap();
        let publisher = publishers
            .entry(view_id.to_owned())
            .or_insert_with(|| watch::channel(selection).0);
        if *publisher.borrow() != selection {
            publisher.send_replace(selection);
        }
    }

    fn announce_selections(&self, selections: Vec<(String, Option<TerminalSelection>)>) {
        for (view_id, selection) in selections {
            self.announce_selection(&view_id, selection);
        }
    }

    fn remove_view_selection(&self, view_id: &str) {
        let _operation = self.model_operation.lock().unwrap();
        self.model.lock().unwrap().remove_view_selection(view_id);
        self.selection_txs.lock().unwrap().remove(view_id);
    }
    pub fn has_exited(&self) -> bool {
        self.exited.load(Ordering::Acquire)
    }

    /// Whether the session has finished concluding — not merely exited.
    pub fn has_concluded(&self) -> bool {
        *self.concluded.borrow()
    }

    /// Await conclusion. Resolves immediately for a session that already has,
    /// so a subscriber cannot miss the transition by arriving late.
    pub fn subscribe_conclusion(&self) -> watch::Receiver<bool> {
        self.concluded.subscribe()
    }
    /// The session's retention class. `None` only for a session this host
    /// does not govern, which never reaches the local registry.
    pub fn persistence(&self) -> Option<Persistence> {
        self.summary.lock().unwrap().persistence
    }

    /// Re-class a live session.
    ///
    /// Callers must hold the registry lock across this and the retention
    /// decision that reads it back, so a set that returned success is the
    /// value that decides retention.
    pub fn set_persistence(&self, persistence: Persistence) {
        self.summary.lock().unwrap().persistence = Some(persistence);
    }
    pub fn attach_view(&self, view_id: &str, client_id: &str) -> Result<u64> {
        self.attach_view_with_access(view_id, client_id, ViewAccess::ReadWrite)
    }

    /// Attach a view and publish a full, catalog-reset frame for it, so a
    /// client reading the session's frames is seeded by the attach itself.
    /// [`Session::attach_view_without_snapshot`] attaches without that render.
    pub fn attach_view_with_access(
        &self,
        view_id: &str,
        client_id: &str,
        access: ViewAccess,
    ) -> Result<u64> {
        let _lifecycle = self.lifecycle.lock().unwrap();
        self.refuse_after_release()?;
        let attachment_epoch = {
            let mut authority = self.authority.lock().unwrap();
            authority.attach(view_id, client_id, access)?
        };
        let _operation = self.model_operation.lock().unwrap();
        let update = self.model.lock().unwrap().refresh(RenderRequest::Full)?;
        self.execute_update(update, _operation);
        Ok(attachment_epoch)
    }

    /// Attach a view without rendering for it: the same release seal and view
    /// authority as [`Session::attach_view_with_access`], with no wait on the
    /// model and no forced full render.
    ///
    /// Like [`Session::take_over_view`], this publishes no snapshot; the caller
    /// forces the frame its consumer needs, with [`Session::refresh`] once that
    /// consumer is subscribed. An attach then costs one full render rather than
    /// two, and every other viewer of the session receives one catalog-reset
    /// frame rather than two. Until that refresh the session may publish damage
    /// frames for the view, which a consumer skips until its full frame.
    pub fn attach_view_without_snapshot(
        &self,
        view_id: &str,
        client_id: &str,
        access: ViewAccess,
    ) -> Result<u64> {
        let _lifecycle = self.lifecycle.lock().unwrap();
        self.refuse_after_release()?;
        self.authority
            .lock()
            .unwrap()
            .attach(view_id, client_id, access)
    }

    /// Attach with takeover semantics: a fresh attachment epoch even for a
    /// re-attach of the same view by the same client, ordered by
    /// `attach_generation` and fenced by `fence_conn_id`.
    ///
    /// Unlike [`Session::attach_view_with_access`] this publishes no snapshot;
    /// the caller decides, because an attach that declined the live-state
    /// stream must not force a full refresh. Call [`Session::refresh`] after a
    /// state-carrying takeover.
    ///
    /// The session epoch is read before the authority lock is taken, which is
    /// sound because the model's session epoch is fixed for its lifetime.
    pub fn take_over_view(
        &self,
        view_id: &str,
        client_id: &str,
        access: ViewAccess,
        attach_generation: u64,
        fence_conn_id: u64,
        resume: Option<ResumeEvidence>,
    ) -> std::result::Result<TakeOver, AttachRejection> {
        let _lifecycle = self.lifecycle.lock().unwrap();
        if self.released.load(Ordering::Acquire) {
            return Err(AttachRejection {
                code: ghosttea_core::AttachRejectionCode::ViewInvalid,
                detail: "session is closing".into(),
            });
        }
        let session_epoch = self.session_epoch();
        let mut authority = self.authority.lock().unwrap();
        let taken = authority.take_over(TakeOverRequest {
            view_id,
            client_id,
            access,
            attach_generation,
            fence_conn_id,
            session_epoch,
            resume,
        })?;
        if taken.controller_cleared {
            let snapshot = authority.control_snapshot();
            drop(authority);
            self.announce_control_state(snapshot);
        }
        Ok(taken)
    }

    pub fn detach_view(&self, view_id: &str, client_id: &str) -> bool {
        let (detached, control_snapshot) = {
            let mut authority = self.authority.lock().unwrap();
            let revision = authority.control_revision();
            let detached = authority.detach(view_id, client_id);
            let control_snapshot =
                (authority.control_revision() != revision).then(|| authority.control_snapshot());
            (detached, control_snapshot)
        };
        if let Some(snapshot) = control_snapshot {
            self.announce_control_state(snapshot);
        }
        if detached {
            self.remove_view_selection(view_id);
        }
        detached
    }

    /// Detach only the named incarnation, so a cleanup path that fires after a
    /// takeover cannot evict the attachment that replaced it.
    pub fn detach_view_if_epoch(
        &self,
        view_id: &str,
        client_id: &str,
        attachment_epoch: u64,
    ) -> bool {
        let (detached, control_snapshot) = {
            let mut authority = self.authority.lock().unwrap();
            let revision = authority.control_revision();
            let detached = authority.detach_view_if_epoch(view_id, client_id, attachment_epoch);
            let control_snapshot =
                (authority.control_revision() != revision).then(|| authority.control_snapshot());
            (detached, control_snapshot)
        };
        if let Some(snapshot) = control_snapshot {
            self.announce_control_state(snapshot);
        }
        if detached {
            self.remove_view_selection(view_id);
        }
        detached
    }

    /// Bind a state stream's cancel handle to one attachment incarnation.
    /// Fails if the incarnation was already superseded, which is how a handler
    /// that lost the takeover race learns to abort instead of spawning.
    ///
    /// The handle is fired with the authority lock held, so it must only
    /// signal cancellation — it must not call back into the session.
    pub fn register_state_stream(
        &self,
        view_id: &str,
        attachment_epoch: u64,
        cancel: StateStreamCancel,
    ) -> Result<()> {
        self.authority
            .lock()
            .unwrap()
            .register_state_stream(view_id, attachment_epoch, cancel)
    }

    /// Release attach watermarks whose fencing connections have all
    /// terminated. See `ViewAuthority::gc_attach_watermarks`.
    pub fn gc_attach_watermarks(&self, client_id: &str, terminated_through_conn_id: u64) -> usize {
        self.authority
            .lock()
            .unwrap()
            .gc_attach_watermarks(client_id, terminated_through_conn_id)
    }

    /// Outstanding attach watermarks held for a client. See
    /// `ViewAuthority::attach_watermark_count`.
    pub fn attach_watermark_count(&self, client_id: &str) -> usize {
        self.authority
            .lock()
            .unwrap()
            .attach_watermark_count(client_id)
    }

    pub fn view_attachment_epoch(&self, view_id: &str) -> Option<u64> {
        self.authority.lock().unwrap().attachment_epoch(view_id)
    }

    pub fn has_active_views(&self) -> bool {
        self.authority.lock().unwrap().has_views()
    }

    pub fn claim_control(
        &self,
        view_id: &str,
        client_id: &str,
        cols: u16,
        rows: u16,
    ) -> Result<ControlChanged> {
        let mut authority = self.authority.lock().unwrap();
        let previous_size = authority.size();
        let mut next = authority.clone();
        let changed = next.claim_control(view_id, client_id, cols, rows)?;
        if changed.size_changed {
            self.apply_resize(cols, rows, changed.layout_epoch, previous_size)?;
        }
        *authority = next;
        let snapshot = authority.control_snapshot();
        drop(authority);
        let _ = self.control_tx.send(changed.clone());
        self.announce_control_state(snapshot);
        Ok(changed)
    }

    /// [`Session::claim_control`] fenced by the claimant's attachment epoch and,
    /// when `expected_control_revision` is `Some`, by a compare-and-swap on the
    /// control revision.
    ///
    /// A rejection is an `Ok` carrying the state to announce — the loser needs
    /// to see it to decide between retrying and standing down — and leaves the
    /// terminal size untouched.
    pub fn claim_control_checked(
        &self,
        view_id: &str,
        client_id: &str,
        attachment_epoch: u64,
        cols: u16,
        rows: u16,
        expected_control_revision: Option<u64>,
    ) -> Result<ControlClaim> {
        let mut authority = self.authority.lock().unwrap();
        let previous_size = authority.size();
        let mut next = authority.clone();
        let claim = next.claim_control_checked(
            view_id,
            client_id,
            attachment_epoch,
            cols,
            rows,
            expected_control_revision,
        )?;
        let ControlClaim::Granted(changed) = claim else {
            return Ok(claim);
        };
        if changed.size_changed {
            self.apply_resize(cols, rows, changed.layout_epoch, previous_size)?;
        }
        *authority = next;
        let snapshot = authority.control_snapshot();
        drop(authority);
        let _ = self.control_tx.send(changed.clone());
        self.announce_control_state(snapshot);
        Ok(ControlClaim::Granted(changed))
    }

    /// [`Session::resize_view`] with the attachment-epoch check, so a
    /// superseded incarnation cannot resize the terminal its successor owns.
    #[allow(clippy::too_many_arguments)]
    pub fn resize_view_checked(
        &self,
        view_id: &str,
        client_id: &str,
        attachment_epoch: u64,
        control_epoch: u64,
        resize_sequence: u64,
        cols: u16,
        rows: u16,
    ) -> Result<bool> {
        let mut authority = self.authority.lock().unwrap();
        let previous_size = authority.size();
        let Some(prepared) = authority.prepare_resize_checked(
            view_id,
            client_id,
            attachment_epoch,
            control_epoch,
            resize_sequence,
            cols,
            rows,
        )?
        else {
            return Ok(false);
        };
        if prepared.size_changed() {
            self.apply_resize(cols, rows, prepared.layout_epoch(), previous_size)?;
        }
        authority.commit_resize(view_id, prepared);
        Ok(prepared.size_changed())
    }

    #[allow(clippy::too_many_arguments)]
    pub fn resize_view(
        &self,
        view_id: &str,
        client_id: &str,
        control_epoch: u64,
        resize_sequence: u64,
        cols: u16,
        rows: u16,
    ) -> Result<bool> {
        let mut authority = self.authority.lock().unwrap();
        let previous_size = authority.size();
        let Some(prepared) = authority.prepare_resize(
            view_id,
            client_id,
            control_epoch,
            resize_sequence,
            cols,
            rows,
        )?
        else {
            return Ok(false);
        };
        if prepared.size_changed() {
            self.apply_resize(cols, rows, prepared.layout_epoch(), previous_size)?;
        }
        authority.commit_resize(view_id, prepared);
        Ok(prepared.size_changed())
    }

    pub fn control_state(&self) -> (Option<ControllerState>, u16, u16, u64) {
        let authority = self.authority.lock().unwrap();
        let (cols, rows) = authority.size();
        (
            authority.controller().cloned(),
            cols,
            rows,
            authority.layout_epoch(),
        )
    }

    /// The revisioned controller state, including "no controller" — the
    /// observation [`ControlChanged`] structurally cannot carry.
    pub fn control_snapshot(&self) -> ControlSnapshot {
        self.authority.lock().unwrap().control_snapshot()
    }

    pub fn subscribe_control(&self) -> broadcast::Receiver<ControlChanged> {
        self.control_tx.subscribe()
    }

    /// Every controller change, clears included. `subscribe_control` reports
    /// claims only, so a viewer watching it alone can never learn that the
    /// controller went away.
    pub fn subscribe_control_state(&self) -> broadcast::Receiver<ControlSnapshot> {
        self.control_state_tx.subscribe()
    }

    fn announce_control_state(&self, snapshot: ControlSnapshot) {
        let _ = self.control_state_tx.send(snapshot);
    }

    /// Re-announce the current controller state on **both** channels.
    ///
    /// This is the repair path — a rejected resize, a subscriber that lagged —
    /// so it has to reach the revisioned channel the state streams actually
    /// watch, not only the legacy one. A repair that publishes solely to
    /// `control_tx` cannot fix a lagged `control_state_tx` consumer by
    /// construction.
    ///
    /// The snapshot goes out even when there is no controller: that is exactly
    /// the state the legacy frame cannot express, and therefore the one most
    /// likely to need repairing. The legacy emission keeps its original
    /// controller-only behaviour for consumers that cannot represent a clear.
    pub fn announce_control(&self) {
        let authority = self.authority.lock().unwrap();
        let snapshot = authority.control_snapshot();
        let (cols, rows) = authority.size();
        let legacy = authority
            .controller()
            .cloned()
            .map(|controller| ControlChanged {
                controller,
                cols,
                rows,
                layout_epoch: authority.layout_epoch(),
                size_changed: false,
            });
        drop(authority);
        if let Some(changed) = legacy {
            let _ = self.control_tx.send(changed);
        }
        self.announce_control_state(snapshot);
    }

    pub fn refresh(&self) -> Result<()> {
        let _operation = self.model_operation.lock().unwrap();
        let update = self.model.lock().unwrap().refresh(RenderRequest::Full)?;
        self.execute_update(update, _operation);
        Ok(())
    }

    fn authorize_and_enqueue(
        &self,
        view_id: &str,
        client_id: &str,
        attachment_epoch: u64,
        input_sequence: u64,
        operation: InputOperation,
        counts_as_human_input: bool,
    ) -> Result<()> {
        let _lifecycle = self.lifecycle.lock().unwrap();
        self.refuse_after_release()?;
        let consumes = operation.consumes_session();
        if !self.authority.lock().unwrap().authorize_input(
            view_id,
            client_id,
            attachment_epoch,
            input_sequence,
        )? {
            return Ok(());
        }
        let mut order = self.input_order.lock().unwrap();
        self.input_tx
            .try_send(operation)
            .map_err(input_queue_refusal)?;
        if consumes {
            self.mark_input_used();
        }
        if counts_as_human_input {
            order.record_input(true);
        } else {
            order.record_input(false);
        }
        Ok(())
    }

    fn refuse_after_release(&self) -> Result<()> {
        anyhow::ensure!(!self.released.load(Ordering::Acquire), "session is closing");
        Ok(())
    }

    fn mark_input_used(&self) {
        let next = {
            let mut summary = self.summary.lock().unwrap();
            if summary.input_used == Some(true) {
                return;
            }
            summary.input_used = Some(true);
            SessionMetadata::of(&summary)
        };
        let _ = self.metadata_tx.send(next);
    }

    /// The caller holds the registry write lock through this and removal.
    /// Attachment, human input and automation all take `lifecycle` first, so a
    /// successful check seals the session before another client can use it.
    pub fn release_if(self: &Arc<Self>, condition: ReleaseCondition) -> Result<ReleaseResult> {
        let _lifecycle = self.lifecycle.lock().unwrap();
        if matches!(condition, ReleaseCondition::Unused) {
            if self.summary.lock().unwrap().input_used != Some(false) {
                return Ok(ReleaseResult::Used);
            }
            if self.program_kind != ResolvedProgramKind::InteractiveShell {
                return Ok(ReleaseResult::NotShell);
            }
        }
        if self.has_active_views() {
            return Ok(ReleaseResult::Attached);
        }
        if !self.has_exited() {
            match condition {
                ReleaseCondition::Exited => return Ok(ReleaseResult::Running),
                ReleaseCondition::Unused => {
                    self.sample_activity();
                    if self.summary.lock().unwrap().activity.kind != SessionActivityKind::ShellIdle
                    {
                        return Ok(ReleaseResult::Busy);
                    }
                }
            }
        }
        self.terminate(TerminationSource::Application)?;
        // Retained sessions can be terminated without being released. Seal
        // this owner decision independently of the process termination ladder.
        self.released.store(true, Ordering::Release);
        Ok(ReleaseResult::Released)
    }

    pub fn automation_state(&self) -> u64 {
        self.input_order.lock().unwrap().human_input_epoch()
    }

    pub fn automation_input(
        &self,
        expected_human_input_epoch: u64,
        operation: AutomationInputOperation,
    ) -> Result<AutomationInputResult> {
        let _lifecycle = self.lifecycle.lock().unwrap();
        self.refuse_after_release()?;
        let consumes = match &operation {
            AutomationInputOperation::Text { text } => !text.is_empty(),
            AutomationInputOperation::Paste { text, submit } => !text.is_empty() || *submit,
            AutomationInputOperation::Interrupt => true,
        };
        let mut order = self.input_order.lock().unwrap();
        if !order.accepts_automation(expected_human_input_epoch) {
            return Ok(AutomationInputResult {
                accepted: false,
                human_input_epoch: order.human_input_epoch(),
                input_sequence: None,
            });
        }
        self.input_tx
            .try_send(InputOperation::Automation(operation))
            .map_err(input_queue_refusal)?;
        if consumes {
            self.mark_input_used();
        }
        let input_sequence = order.record_input(false);
        Ok(AutomationInputResult {
            accepted: true,
            human_input_epoch: order.human_input_epoch(),
            input_sequence: Some(input_sequence),
        })
    }

    pub fn send_text(
        &self,
        view_id: &str,
        client_id: &str,
        attachment_epoch: u64,
        input_sequence: u64,
        text: String,
    ) -> Result<()> {
        self.authorize_and_enqueue(
            view_id,
            client_id,
            attachment_epoch,
            input_sequence,
            InputOperation::Text(text),
            true,
        )
    }

    pub fn paste(
        &self,
        view_id: &str,
        client_id: &str,
        attachment_epoch: u64,
        input_sequence: u64,
        text: String,
    ) -> Result<()> {
        self.authorize_and_enqueue(
            view_id,
            client_id,
            attachment_epoch,
            input_sequence,
            InputOperation::Paste(text),
            true,
        )
    }

    pub fn key(
        &self,
        view_id: &str,
        client_id: &str,
        attachment_epoch: u64,
        input_sequence: u64,
        input: KeyInput,
    ) -> Result<()> {
        self.authorize_and_enqueue(
            view_id,
            client_id,
            attachment_epoch,
            input_sequence,
            InputOperation::Key(input),
            true,
        )
    }

    pub fn mouse(
        &self,
        view_id: &str,
        client_id: &str,
        attachment_epoch: u64,
        input_sequence: u64,
        input: MouseInput,
    ) -> Result<()> {
        self.authorize_and_enqueue(
            view_id,
            client_id,
            attachment_epoch,
            input_sequence,
            InputOperation::Mouse(input),
            true,
        )
    }

    pub fn focus(
        &self,
        view_id: &str,
        client_id: &str,
        attachment_epoch: u64,
        input_sequence: u64,
        focused: bool,
    ) -> Result<()> {
        self.authorize_and_enqueue(
            view_id,
            client_id,
            attachment_epoch,
            input_sequence,
            InputOperation::Focus(focused),
            false,
        )
    }

    pub fn scroll(
        &self,
        view_id: &str,
        client_id: &str,
        attachment_epoch: u64,
        input_sequence: u64,
        rows: isize,
    ) -> Result<()> {
        self.authorize_and_enqueue(
            view_id,
            client_id,
            attachment_epoch,
            input_sequence,
            InputOperation::Scroll(rows),
            true,
        )
    }

    pub fn scroll_to(
        &self,
        view_id: &str,
        client_id: &str,
        attachment_epoch: u64,
        input_sequence: u64,
        row: usize,
    ) -> Result<()> {
        self.authorize_and_enqueue(
            view_id,
            client_id,
            attachment_epoch,
            input_sequence,
            InputOperation::ScrollTo(row),
            true,
        )
    }

    pub fn interrupt(
        &self,
        view_id: &str,
        client_id: &str,
        attachment_epoch: u64,
        input_sequence: u64,
    ) -> Result<()> {
        self.authorize_and_enqueue(
            view_id,
            client_id,
            attachment_epoch,
            input_sequence,
            InputOperation::Interrupt,
            true,
        )
    }

    /// Encodes an input operation and applies whatever it does to the model,
    /// returning the bytes the PTY should receive. Nothing here writes: the
    /// input actor lets the session go before the write, which can wait on a
    /// peer that never reads. Holding model_operation across that write would
    /// freeze output and exit as well.
    fn prepare_input(&self, operation: InputOperation) -> Result<Vec<u8>> {
        match operation {
            InputOperation::Shutdown => Ok(Vec::new()),
            InputOperation::Text(text) => Ok(text.into_bytes()),
            InputOperation::Paste(text) => self.model.lock().unwrap().encode_paste(&text),
            InputOperation::Key(input) => self.encode_key_input(&input),
            InputOperation::Mouse(input) => self.encode_mouse_input(&input),
            InputOperation::Scroll(rows) => self.apply_scroll(rows),
            InputOperation::ScrollTo(row) => self.apply_scroll_to(row),
            InputOperation::Focus(focused) => self.model.lock().unwrap().encode_focus(focused),
            InputOperation::Interrupt => Ok(b"\x03".to_vec()),
            InputOperation::Automation(operation) => self.encode_automation_input(operation),
        }
    }

    fn encode_automation_input(&self, operation: AutomationInputOperation) -> Result<Vec<u8>> {
        match operation {
            AutomationInputOperation::Text { text } => Ok(text.into_bytes()),
            AutomationInputOperation::Paste { text, submit } => {
                let mut model = self.model.lock().unwrap();
                let mut bytes = model.encode_paste(&text)?;
                if submit {
                    bytes.extend_from_slice(&model.encode_key("Enter", "", 0, 0, 1, true)?);
                }
                Ok(bytes)
            }
            AutomationInputOperation::Interrupt => Ok(b"\x03".to_vec()),
        }
    }

    fn encode_key_input(&self, input: &KeyInput) -> Result<Vec<u8>> {
        let mut mods = 0_u16;
        if input.shift {
            mods |= 1 << 0;
        }
        if input.control {
            mods |= 1 << 1;
        }
        if input.alt {
            mods |= 1 << 2;
        }
        if input.meta {
            mods |= 1 << 3;
        }
        let action = match input.action {
            KeyAction::Up => 0,
            KeyAction::Down if input.repeat => 2,
            KeyAction::Down => 1,
        };
        let text = if !matches!(input.action, KeyAction::Up)
            && input.key.chars().count() == 1
            && !input.key.chars().any(char::is_control)
        {
            input.key.as_str()
        } else {
            ""
        };
        self.model.lock().unwrap().encode_key(
            &input.code,
            text,
            input.unshifted_codepoint,
            mods,
            action,
            input.option_as_alt,
        )
    }

    fn encode_mouse_input(&self, input: &MouseInput) -> Result<Vec<u8>> {
        let action = match input.action {
            MouseAction::Press => 0,
            MouseAction::Release => 1,
            MouseAction::Motion => 2,
        };
        let mut mods = 0_u16;
        if input.shift {
            mods |= 1 << 0;
        }
        if input.control {
            mods |= 1 << 1;
        }
        if input.alt {
            mods |= 1 << 2;
        }
        if input.meta {
            mods |= 1 << 3;
        }
        self.model.lock().unwrap().encode_mouse(
            action,
            input.button,
            mods,
            input.x,
            input.y,
            input.screen_width,
            input.screen_height,
            input.cell_width,
            input.cell_height,
            input.padding_left,
            input.padding_top,
        )
    }

    /// Scrolls the viewport, or, on an alternate screen that asked for it,
    /// returns the arrow keys that scroll the program instead.
    fn apply_scroll(&self, rows: isize) -> Result<Vec<u8>> {
        let operation = self.model_operation.lock().unwrap();
        if rows == 0 {
            return Ok(Vec::new());
        }
        let (update, alternate_input) = {
            let mut model = self.model.lock().unwrap();
            if model.alternate_scroll() {
                let code = if rows < 0 { "ArrowUp" } else { "ArrowDown" };
                let mut input = Vec::new();
                for _ in 0..rows.unsigned_abs().min(100) {
                    input.extend_from_slice(&model.encode_key(code, "", 0, 0, 1, true)?);
                }
                (None, input)
            } else {
                (Some(model.scroll(rows, RenderRequest::Damage)?), Vec::new())
            }
        };
        if let Some(update) = update {
            self.execute_update(update, operation);
        } else {
            drop(operation);
        }
        Ok(alternate_input)
    }

    fn apply_scroll_to(&self, row: usize) -> Result<Vec<u8>> {
        let _operation = self.model_operation.lock().unwrap();
        let update = self
            .model
            .lock()
            .unwrap()
            .scroll_to(row, RenderRequest::Damage)?;
        self.execute_update(update, _operation);
        Ok(Vec::new())
    }

    fn apply_resize(
        &self,
        cols: u16,
        rows: u16,
        layout_epoch: u64,
        previous_size: (u16, u16),
    ) -> Result<()> {
        let _operation = self.model_operation.lock().unwrap();
        self.process.resize(cols, rows)?;
        let update =
            match self
                .model
                .lock()
                .unwrap()
                .resize(cols, rows, layout_epoch, RenderRequest::Full)
            {
                Ok(update) => update,
                Err(error) => {
                    let _ = self.process.resize(previous_size.0, previous_size.1);
                    return Err(error);
                }
            };
        self.execute_update(update, _operation);
        Ok(())
    }

    pub fn set_colors(
        &self,
        foreground: [u8; 3],
        background: [u8; 3],
        cursor: [u8; 3],
    ) -> Result<()> {
        let _operation = self.model_operation.lock().unwrap();
        let update = self.model.lock().unwrap().set_colors(
            foreground,
            background,
            cursor,
            RenderRequest::Full,
        )?;
        self.execute_update(update, _operation);
        Ok(())
    }

    pub fn set_appearance(
        &self,
        foreground: [u8; 3],
        background: [u8; 3],
        cursor: [u8; 3],
        palette: &[(u8, [u8; 3])],
    ) -> Result<()> {
        let _operation = self.model_operation.lock().unwrap();
        let update = self.model.lock().unwrap().set_appearance(
            foreground,
            background,
            cursor,
            palette,
            RenderRequest::Full,
        )?;
        self.execute_update(update, _operation);
        Ok(())
    }

    /// Colors a host tells this session: as [`Session::set_appearance`]
    /// with a `palette`, which is then the whole of what the terminal holds
    /// over Ghostty's defaults, and as [`Session::set_colors`] without one,
    /// which leaves the palette as it is. The session is host-colored from
    /// then on, so a configuration reload leaves its colors alone.
    pub fn set_host_colors(
        &self,
        foreground: [u8; 3],
        background: [u8; 3],
        cursor: [u8; 3],
        palette: Option<&[(u8, [u8; 3])]>,
    ) -> Result<()> {
        let _operation = self.model_operation.lock().unwrap();
        let update = match palette {
            Some(palette) => self.model.lock().unwrap().set_appearance(
                foreground,
                background,
                cursor,
                palette,
                RenderRequest::Full,
            )?,
            None => self.model.lock().unwrap().set_colors(
                foreground,
                background,
                cursor,
                RenderRequest::Full,
            )?,
        };
        self.host_colored.store(true, Ordering::Release);
        self.execute_update(update, _operation);
        Ok(())
    }

    /// The configuration's colors after a reload, as
    /// [`Session::set_appearance`], unless a host has told this session its
    /// own; then nothing changes.
    pub(crate) fn set_configured_appearance(
        &self,
        foreground: [u8; 3],
        background: [u8; 3],
        cursor: [u8; 3],
        palette: &[(u8, [u8; 3])],
    ) -> Result<()> {
        let _operation = self.model_operation.lock().unwrap();
        if self.host_colored.load(Ordering::Acquire) {
            return Ok(());
        }
        let update = self.model.lock().unwrap().set_appearance(
            foreground,
            background,
            cursor,
            palette,
            RenderRequest::Full,
        )?;
        self.execute_update(update, _operation);
        Ok(())
    }

    /// Terminate, bounded by `deadline`.
    ///
    /// The deadline lands in the latch before the ladder is asked to start, so
    /// it applies whether this call begins the ladder or finds one already
    /// running: `terminate` is idempotent and no-ops in the latter case, but
    /// the deadline still compresses the ladder in place. A session already
    /// terminating therefore keeps its original `TerminationSource` — the
    /// first requester's stamp is the honest one — while still concluding
    /// inside the new bound.
    pub fn terminate_within(
        self: &Arc<Self>,
        source: TerminationSource,
        deadline: Instant,
    ) -> Result<()> {
        self.exit_latch.set_deadline(deadline);
        self.terminate(source)
    }

    pub fn terminate(self: &Arc<Self>, source: TerminationSource) -> Result<()> {
        if self.has_exited() {
            return Ok(());
        }
        if self.termination_started.swap(true, Ordering::AcqRel) {
            return Ok(());
        }
        *self.requested_termination.lock().unwrap() = Some(source);
        self.summary.lock().unwrap().requested_termination = Some(source);
        #[cfg(unix)]
        let termination_tree = {
            let root_pid = self.process.pid.and_then(|pid| i32::try_from(pid).ok());
            let mut tree = self.process.tree.clone().or_else(|| {
                self.process
                    .pid
                    .and_then(unix_process_tree::ProcessTree::capture)
            });
            if let Some(tree) = &mut tree {
                tree.refresh();
            }
            (root_pid, tree)
        };
        {
            let mut order = self.input_order.lock().unwrap();
            if self.input_tx.try_send(InputOperation::Interrupt).is_ok() {
                order.record_input(false);
            }
            // A full input queue must not delay the independent signal ladder.
            // In particular, never fall back to a synchronous PTY write here.
        }
        // Reply producers stop waiting for capacity, but their replies are
        // still delivered: the terminal may be waiting on one itself (ConPTY
        // asks for the cursor position as it starts and waits for the answer).
        // The queue closes when the session concludes.
        self.replies.stop_waiting();
        let session = Arc::clone(self);
        if let Err(error) = thread::Builder::new()
            .name(format!("pty-terminate-{}", session.id()))
            .spawn(move || {
                // Each rung returns the moment the session concludes, so the
                // escalator never outlives the child by more than one grace —
                // and returns early on a deadline, so a shutdown can compress a
                // ladder that is already running.
                #[cfg(unix)]
                let graces = scaled_graces(session.exit_latch.deadline());
                #[cfg(unix)]
                let [interrupt_grace, terminate_grace, force_eof_grace] = graces;
                #[cfg(unix)]
                let (root_pid, mut process_tree) = termination_tree;
                #[cfg(not(unix))]
                let interrupt_grace = INTERRUPT_GRACE;
                match session.exit_latch.wait_phase(interrupt_grace) {
                    PhaseWait::Exited => {
                        #[cfg(unix)]
                        if !process_tree
                            .as_mut()
                            .is_some_and(|tree| tree.has_live_members())
                        {
                            return;
                        }
                        #[cfg(not(unix))]
                        return;
                    }
                    PhaseWait::GraceElapsed => {}
                    // Nothing gentler is affordable; fall through to the sweep.
                    PhaseWait::DeadlineReached => {}
                }
                #[cfg(unix)]
                {
                    // Every group is discovered from a currently verified
                    // process identity. No cached PID or PGID crosses a grace
                    // period and becomes authority for a later signal.
                    // A deadline at any rung skips straight to the end: the
                    // remaining graces are courtesies the budget cannot afford.
                    let mut jump = false;
                    if let Some(tree) = &mut process_tree {
                        tree.signal(libc::SIGTERM, "terminate", &session.id());
                    } else if let Some(root_pid) = root_pid {
                        // Without a birth identity, only address the root while
                        // the reader proves it has not yet been reaped.
                        let _ = unsafe { libc::kill(root_pid, libc::SIGTERM) };
                    }
                    let mut terminate_deadline = Instant::now() + terminate_grace;
                    if let Some(overall_deadline) = session.exit_latch.deadline() {
                        terminate_deadline = terminate_deadline.min(overall_deadline);
                    }
                    match session.exit_latch.wait_phase(terminate_grace) {
                        PhaseWait::Exited => {
                            if !process_tree
                                .as_mut()
                                .is_some_and(|tree| tree.wait_for_exit(terminate_deadline))
                            {
                                return;
                            }
                        }
                        PhaseWait::GraceElapsed => {}
                        PhaseWait::DeadlineReached => jump = true,
                    }
                    if let Some(tree) = &mut process_tree {
                        tree.signal(libc::SIGKILL, "sweep", &session.id());
                    } else {
                        let _ = session.process.child.lock().unwrap().kill();
                    }
                    if !jump {
                        match session.exit_latch.wait_phase(force_eof_grace) {
                            PhaseWait::Exited => return,
                            PhaseWait::GraceElapsed | PhaseWait::DeadlineReached => {}
                        }
                    }
                    // A process that escaped both the verified descendant
                    // snapshot and signalled groups can still hold the slave;
                    // the session itself must nevertheless conclude.
                    session.process.force_reader_shutdown();
                }
                #[cfg(windows)]
                {
                    // The interrupt above is this platform's graceful step, so
                    // there is no second signal to wait out before sweeping.
                    match &session.process.tree {
                        // Reaches whatever the session started, which
                        // `Child::kill` on its own would leave running.
                        Some(tree) => {
                            if let Err(error) = tree.terminate() {
                                eprintln!(
                                    "[ghosttea] failed to sweep process tree {}: {error:#}",
                                    session.id()
                                );
                            }
                        }
                        None => {
                            let _ = session.process.child.lock().unwrap().kill();
                        }
                    }
                }
                #[cfg(not(any(unix, windows)))]
                {
                    let _ = session.process.child.lock().unwrap().kill();
                }
            })
        {
            self.termination_started.store(false, Ordering::Release);
            return Err(error.into());
        }
        Ok(())
    }
}

// Test probes of a session's colors. Unix-only, like the tests that use them:
// there the long-running test child prints nothing that could interleave.

/// An OSC 11 query: "what is your default background?".
#[cfg(all(test, unix))]
pub(crate) const OSC_11_QUERY: &[u8] = b"\x1b]11;?\x1b\\";

/// What a terminal whose default background is `background` answers
/// [`OSC_11_QUERY`] with, so a test compares a session's answer against it
/// without spelling Ghostty's reply format.
#[cfg(all(test, unix))]
pub(crate) fn osc_11_answer(background: [u8; 3]) -> Vec<u8> {
    let mut terminal = ghosttea_vt::GhosttyTerminalCore::new(20, 4, 100).unwrap();
    terminal
        .set_colors([0, 0, 0], background, [0, 0, 0])
        .unwrap();
    terminal.feed(OSC_11_QUERY);
    let answer = terminal.take_pty_response();
    assert!(!answer.is_empty(), "a terminal answers OSC 11");
    answer
}

#[cfg(all(test, unix))]
impl Session {
    /// Feed `bytes` as though the child wrote them, and return what the
    /// terminal answers and how its screen then reads. Neither reaches the
    /// child or a viewer, and `model_operation` is held throughout, so the
    /// child's own output cannot land in between.
    pub(crate) fn probe(&self, bytes: &[u8]) -> (Vec<u8>, LogicalTerminalSnapshot) {
        let _operation = self.model_operation.lock().unwrap();
        let update = self
            .model
            .lock()
            .unwrap()
            .feed(bytes, RenderRequest::Full)
            .unwrap();
        let mut answer: Vec<u8> = Vec::new();
        let mut screen = None;
        for effect in update {
            match effect {
                TerminalEffect::WriteToTransport(reply) => answer.extend(reply),
                TerminalEffect::LogicalSnapshotReady(snapshot) => screen = Some(snapshot),
                _ => {}
            }
        }
        (answer, screen.expect("a full render carries the screen"))
    }
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    #[test]
    fn blocked_paste_does_not_hold_the_model_or_prevent_termination() {
        let session = Session::spawn(
            SpawnOptions {
                creation_id: None,
                executable: "/bin/sh".into(),
                args: vec!["-c".into(), "stty -echo; exec sleep 30".into()],
                cwd: None,
                env: HashMap::new(),
                environment: Some(SessionEnvironment::Clean {
                    variables: HashMap::from([("PATH".into(), "/usr/bin:/bin".into())]),
                }),
                cols: 80,
                rows: 24,
                persistence: Persistence::KeepUntilExit,
                program_kind: SessionProgramKind::Application,
                owner_id: None,
                scrollback_bytes: None,
                colors: None,
            },
            FrameHub::new(16),
            Arc::new(Mutex::new(TextEngine::discover().unwrap())),
            Arc::new(|_, _| {}),
        )
        .unwrap();
        // Lines, not one long line: XNU drops canonical input past the line
        // limit rather than block the writer, so a paste with no line end never
        // fills a macOS PTY (1 MiB of `x` is written in about 38 ms). Complete
        // lines fill the queue the child never reads, and the writer blocks.
        assert!(
            session
                .input_tx
                .try_send(InputOperation::Paste(
                    format!("{}\n", "x".repeat(1023)).repeat(1024)
                ))
                .is_ok()
        );
        // Wait for the actor to enter write_all, without depending on a fast host.
        let deadline = Instant::now() + Duration::from_secs(5);
        while session.process.writer.try_lock().is_ok() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        assert!(
            session.process.writer.try_lock().is_err(),
            "paste must fill the PTY"
        );
        // The reader holds model_operation while it feeds each batch of output,
        // and the paste is echoed until `stty -echo` runs, so the reader can be
        // feeding that echo at the instant the writer blocks. What must hold is
        // that the model comes free while the write stays blocked, so wait for
        // it rather than sample one instant.
        let deadline = Instant::now() + Duration::from_secs(5);
        while session.model_operation.try_lock().is_err() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(1));
        }
        let model_available = session.model_operation.try_lock().is_ok();
        let still_blocked = session.process.writer.try_lock().is_err();
        // The input actor let the session go before the write that does not
        // return: only this test and the frame thread, which holds it until end
        // of file, keep it now.
        let holders_while_blocked = Arc::strong_count(&session);
        // Also exercise the former synchronous fallback with a full input queue.
        while session.input_tx.try_send(InputOperation::Interrupt).is_ok() {}
        session
            .terminate_within(
                TerminationSource::User,
                Instant::now() + Duration::from_secs(1),
            )
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while !session.has_exited() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        assert!(
            model_available,
            "a blocked write must leave the model available"
        );
        assert!(
            still_blocked,
            "the model must come free while the write is still blocked"
        );
        assert_eq!(
            holders_while_blocked, 2,
            "a paste's blocked write must not keep the session alive"
        );
        assert!(
            session.has_exited(),
            "termination must bypass a blocked input actor"
        );
    }

    #[cfg(unix)]
    fn shell_session(script: &str) -> Arc<Session> {
        Session::spawn(
            SpawnOptions {
                creation_id: None,
                executable: "/bin/sh".into(),
                args: vec!["-c".into(), script.into()],
                cwd: None,
                env: HashMap::new(),
                environment: Some(SessionEnvironment::Clean {
                    variables: HashMap::from([("PATH".into(), "/usr/bin:/bin".into())]),
                }),
                cols: 80,
                rows: 24,
                persistence: Persistence::KeepUntilExit,
                program_kind: SessionProgramKind::Application,
                owner_id: None,
                scrollback_bytes: None,
                colors: None,
            },
            FrameHub::new(16),
            Arc::new(Mutex::new(TextEngine::discover().unwrap())),
            Arc::new(|_, _| {}),
        )
        .unwrap()
    }

    #[cfg(unix)]
    fn unused_shell() -> Arc<Session> {
        let mut options: SpawnOptions = serde_json::from_value(serde_json::json!({
            "executable": "/bin/sh", "args": ["-i"], "cols": 80, "rows": 24,
            "programKind": "interactive-shell", "persistence": "keep-until-exit",
            "creationId": "birth-for-pane-a"
        }))
        .unwrap();
        options.environment = Some(SessionEnvironment::Clean {
            variables: HashMap::from([("PATH".into(), "/usr/bin:/bin".into())]),
        });
        let session = Session::spawn(
            options,
            FrameHub::new(8),
            Arc::new(Mutex::new(TextEngine::discover().unwrap())),
            Arc::new(|_, _| {}),
        )
        .unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            session.sample_activity();
            if session.summary().activity.kind == SessionActivityKind::ShellIdle {
                break;
            }
            assert!(Instant::now() < deadline, "shell did not become idle");
            thread::sleep(Duration::from_millis(5));
        }
        session
    }

    #[cfg(unix)]
    #[test]
    fn lifecycle_release_checks_all_views_and_seals_against_late_attach() {
        let session = unused_shell();
        assert_eq!(
            session.summary().creation_id.as_deref(),
            Some("birth-for-pane-a")
        );
        session.attach_view("pane", "desktop").unwrap();
        session.attach_view("mirror", "phone").unwrap();
        session.detach_view("pane", "desktop");
        assert_eq!(
            session.release_if(ReleaseCondition::Unused).unwrap(),
            ReleaseResult::Attached
        );
        session.detach_view("mirror", "phone");
        assert_eq!(
            session.release_if(ReleaseCondition::Unused).unwrap(),
            ReleaseResult::Released
        );
        assert!(session.attach_view("late", "phone").is_err());
        assert!(
            session
                .attach_view_without_snapshot("late", "phone", ViewAccess::ReadWrite)
                .is_err()
        );
        assert!(
            session
                .automation_input(
                    0,
                    AutomationInputOperation::Text {
                        text: "late".into()
                    }
                )
                .is_err()
        );
        stop(&session);
    }

    #[cfg(unix)]
    #[test]
    fn lifecycle_terminated_session_keeps_final_output_attachable_until_release() {
        let session = unused_shell();
        stop(&session);
        let deadline = Instant::now() + Duration::from_secs(5);
        while !session.has_concluded() {
            assert!(
                Instant::now() < deadline,
                "terminated session did not conclude"
            );
            thread::sleep(Duration::from_millis(5));
        }
        assert!(session.termination_started.load(Ordering::Acquire));
        assert!(!session.released.load(Ordering::Acquire));

        session.attach_view("final-output", "desktop").unwrap();
        session
            .take_over_view("remote-output", "phone", ViewAccess::ReadWrite, 1, 1, None)
            .unwrap();
        assert_eq!(
            session.release_if(ReleaseCondition::Exited).unwrap(),
            ReleaseResult::Attached
        );
        session.detach_view("final-output", "desktop");
        session.detach_view("remote-output", "phone");
        assert_eq!(
            session.release_if(ReleaseCondition::Exited).unwrap(),
            ReleaseResult::Released
        );
        assert!(session.attach_view("late", "desktop").is_err());
        assert!(
            session
                .take_over_view("late", "phone", ViewAccess::ReadWrite, 1, 1, None)
                .is_err()
        );
    }

    #[cfg(unix)]
    #[test]
    fn lifecycle_input_from_another_client_or_automation_consumes_unused_shell() {
        for human in [true, false] {
            let session = unused_shell();
            if human {
                let epoch = session.attach_view("phone", "remote").unwrap();
                session.claim_control("phone", "remote", 80, 24).unwrap();
                session
                    .send_text("phone", "remote", epoch, 1, "x".into())
                    .unwrap();
                session.detach_view("phone", "remote");
            } else {
                session
                    .automation_input(0, AutomationInputOperation::Text { text: "x".into() })
                    .unwrap();
            }
            assert_eq!(session.summary().input_used, Some(true));
            assert_eq!(
                session.release_if(ReleaseCondition::Unused).unwrap(),
                ReleaseResult::Used
            );
            assert!(!session.termination_started.load(Ordering::Acquire));
            stop(&session);
        }
    }

    #[cfg(unix)]
    #[test]
    fn lifecycle_input_racing_release_is_never_accepted_then_killed_as_unused() {
        for _ in 0..12 {
            let session = unused_shell();
            let barrier = Arc::new(std::sync::Barrier::new(2));
            let typing = Arc::clone(&session);
            let ready = Arc::clone(&barrier);
            let input = thread::spawn(move || {
                ready.wait();
                typing.automation_input(0, AutomationInputOperation::Text { text: "x".into() })
            });
            barrier.wait();
            let result = session.release_if(ReleaseCondition::Unused).unwrap();
            let accepted = input.join().unwrap().is_ok();
            assert_eq!(accepted, result == ReleaseResult::Used);
            stop(&session);
        }
    }

    #[cfg(unix)]
    fn next_metadata(changes: &mut broadcast::Receiver<SessionMetadata>) -> SessionMetadata {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match changes.try_recv() {
                Ok(metadata) => return metadata,
                Err(broadcast::error::TryRecvError::Empty) if Instant::now() < deadline => {
                    thread::sleep(Duration::from_millis(10));
                }
                Err(error) => panic!("no metadata announcement: {error:?}"),
            }
        }
    }

    #[cfg(unix)]
    fn stop(session: &Arc<Session>) {
        session
            .terminate_within(
                TerminationSource::User,
                Instant::now() + Duration::from_secs(1),
            )
            .unwrap();
    }

    /// Enqueue until the session refuses, at most 4,096 times, and return the
    /// refusal.
    #[cfg(unix)]
    fn first_refusal(mut enqueue: impl FnMut() -> Result<()>) -> anyhow::Error {
        for _ in 0..4096 {
            if let Err(refusal) = enqueue() {
                return refusal;
            }
        }
        panic!("the input queue never filled behind a write the program never reads");
    }

    /// `refusal` is G17's typed carrier for the input stage, with `code` and
    /// the message this refusal had before it was typed.
    #[cfg(unix)]
    fn assert_input_refusal(refusal: &anyhow::Error, code: &str, message: &str) {
        let failure = refusal
            .downcast_ref::<ControlFailure>()
            .unwrap_or_else(|| panic!("an untyped input refusal: {refusal:#}"));
        assert_eq!(
            (failure.stage, failure.code, failure.os_error),
            ("input", Some(code), None)
        );
        assert_eq!(refusal.to_string(), message);
    }

    /// Input past a full queue is refused with G17's typed carrier on both
    /// enqueue paths, automation and a view's own input, and keeps its
    /// message. The child never reads, so the paste blocks the input actor in
    /// its write and nothing queued behind it drains: the first refusal on
    /// each path is the full queue, however soon the actor took the paste.
    #[cfg(unix)]
    #[test]
    fn a_full_input_queue_refuses_with_a_typed_code() {
        let session = shell_session("stty -echo; exec sleep 30");
        let epoch = session.attach_view("pane", "desktop").unwrap();
        // Lines, as in the blocked-paste test above: a line with no end never
        // fills a macOS PTY.
        session
            .automation_input(
                0,
                AutomationInputOperation::Paste {
                    text: format!("{}\n", "x".repeat(1023)).repeat(1024),
                    submit: false,
                },
            )
            .unwrap();
        let automation = first_refusal(|| {
            let text = AutomationInputOperation::Text { text: "x".into() };
            session.automation_input(0, text).map(drop)
        });
        let mut sequence = 0;
        let human = first_refusal(|| {
            sequence += 1;
            session.send_text("pane", "desktop", epoch, sequence, "x".into())
        });
        stop(&session);
        for refusal in [&automation, &human] {
            assert_input_refusal(
                refusal,
                "input-queue-full",
                "terminal input queue unavailable: sending on a full channel",
            );
        }
    }

    /// The input actor ends with its session, and input after it is refused as
    /// closed with the same typed carrier.
    #[cfg(unix)]
    #[test]
    fn a_closed_input_queue_refuses_with_a_typed_code() {
        let session = shell_session("exec sleep 30");
        stop(&session);
        // The actor drops the queue's receiver once it takes the Shutdown the
        // reader sends at end of file. A probe queues at most one operation,
        // so one every 10 ms for 5 s stays far inside the queue's 1,024 slots.
        let deadline = Instant::now() + Duration::from_secs(5);
        while !matches!(
            session.input_tx.try_send(InputOperation::Shutdown),
            Err(mpsc::TrySendError::Disconnected(_))
        ) {
            assert!(
                Instant::now() < deadline,
                "the input actor outlived its session"
            );
            thread::sleep(Duration::from_millis(10));
        }
        let refusal = session
            .automation_input(0, AutomationInputOperation::Interrupt)
            .expect_err("a closed input queue must refuse");
        assert_input_refusal(
            &refusal,
            "input-closed",
            "terminal input queue unavailable: sending on a closed channel",
        );
    }

    /// The summary records everything the terminal reports, but a reader of
    /// the working directory hears only about the directory and the title: a
    /// resize and an identical repeat announce nothing.
    #[cfg(unix)]
    #[test]
    fn metadata_is_announced_only_when_the_directory_or_title_changes() {
        let session = shell_session("exec sleep 30");
        let mut changes = session.subscribe_metadata();
        // Hold the model so the reader thread cannot apply output in between.
        let operation = session.model_operation.lock().unwrap();
        let start = session.metadata();
        let resized = TerminalMetadata {
            cols: 100,
            rows: 30,
            title: start.title.clone(),
            cwd: start.cwd.clone(),
        };
        session.apply_metadata(resized.clone());
        session.apply_metadata(resized.clone());
        assert!(
            matches!(
                changes.try_recv(),
                Err(broadcast::error::TryRecvError::Empty)
            ),
            "a resize or a repeat is not a metadata change"
        );
        assert_eq!(
            (session.summary().cols, session.summary().rows),
            (100, 30),
            "the summary still records the geometry"
        );

        let titled = TerminalMetadata {
            title: Some("build".into()),
            ..resized
        };
        session.apply_metadata(titled.clone());
        assert_eq!(
            changes.try_recv().unwrap(),
            SessionMetadata {
                input_used: Some(false),
                cwd: start.cwd.clone(),
                title: Some("build".into()),
            },
            "a title change alone carries the unchanged directory"
        );

        session.apply_metadata(TerminalMetadata {
            cwd: Some("file://localhost/tmp/elsewhere".into()),
            ..titled
        });
        assert_eq!(
            changes.try_recv().unwrap(),
            SessionMetadata {
                input_used: Some(false),
                cwd: Some("file://localhost/tmp/elsewhere".into()),
                title: Some("build".into()),
            }
        );
        assert!(matches!(
            changes.try_recv(),
            Err(broadcast::error::TryRecvError::Empty)
        ));
        drop(operation);
        stop(&session);
    }

    /// A shell's OSC 7 reaches a subscriber as one announcement, the same
    /// directory reported again as none, and a title as one that keeps the
    /// directory. The script waits for a line before each step, so nothing is
    /// printed before the subscription exists.
    #[cfg(unix)]
    #[test]
    fn a_printed_osc_7_announces_the_new_directory_once() {
        let session = shell_session(concat!(
            "stty -echo; ",
            "read step; printf '\\033]7;file://localhost/tmp/ghosttea-metadata\\033\\\\'; ",
            "read step; printf '\\033]7;file://localhost/tmp/ghosttea-metadata\\033\\\\'; ",
            "read step; printf '\\033]2;ghosttea metadata\\033\\\\'; ",
            "exec sleep 30",
        ));
        let mut changes = session.subscribe_metadata();
        let step = || {
            session
                .input_tx
                .try_send(InputOperation::Text("\r".into()))
                .unwrap();
        };

        step();
        let directory = next_metadata(&mut changes);
        assert_eq!(
            directory.cwd.as_deref(),
            Some("file://localhost/tmp/ghosttea-metadata")
        );

        // Had the repeated OSC 7 announced anything, it would arrive here
        // first, still without the title.
        step();
        step();
        assert_eq!(
            next_metadata(&mut changes),
            SessionMetadata {
                input_used: Some(false),
                cwd: directory.cwd.clone(),
                title: Some("ghosttea metadata".into()),
            }
        );
        stop(&session);
    }

    /// The Windows integration fixtures create a session, then subscribe and
    /// attach before reading the marker it printed. Their programs return
    /// immediately, so the session has to outlive its child by long enough for
    /// those round trips. Shortening this silently breaks them, in a way that
    /// looks like a lost marker rather than a timing change.
    #[cfg(windows)]
    #[test]
    fn windows_sessions_outlive_a_fast_child() {
        assert!(
            super::EXIT_DRAIN >= std::time::Duration::from_millis(100),
            "the fixtures need a session to stay attachable for at least 100ms"
        );
    }

    use super::*;

    fn spawn_options_json(scrollback_bytes: serde_json::Value) -> serde_json::Value {
        serde_json::json!({
            "executable": "/bin/sh",
            "args": [],
            "cols": 80,
            "rows": 24,
            "persistence": "keep-until-exit",
            "scrollbackBytes": scrollback_bytes,
        })
    }

    #[test]
    fn scrollback_override_accepts_zero_and_the_safe_integer_ceiling() {
        let zero: SpawnOptions = serde_json::from_value(spawn_options_json(0.into())).unwrap();
        assert_eq!(zero.scrollback_bytes, Some(0));
        let maximum: SpawnOptions =
            serde_json::from_value(spawn_options_json(MAX_JSON_SAFE_INTEGER.into())).unwrap();
        assert_eq!(maximum.scrollback_bytes, Some(MAX_JSON_SAFE_INTEGER));
    }

    /// The Option policy rides each key, and a key that does not name it keeps
    /// Option acting as Alt, the encoding every client got before the field.
    #[test]
    fn key_input_reads_option_as_alt_and_defaults_to_alt() {
        let key = |option_as_alt: Option<bool>| -> KeyInput {
            let mut json = serde_json::json!({
                "type": "down",
                "key": "@",
                "code": "KeyL",
                "repeat": false,
                "shift": false,
                "control": false,
                "alt": true,
                "meta": false,
                "unshiftedCodepoint": 108,
            });
            if let Some(option_as_alt) = option_as_alt {
                json["optionAsAlt"] = option_as_alt.into();
            }
            serde_json::from_value(json).unwrap()
        };
        assert!(key(None).option_as_alt);
        assert!(key(Some(true)).option_as_alt);
        assert!(!key(Some(false)).option_as_alt);
    }

    #[test]
    fn color_hint_follows_the_background_and_yields_to_the_caller() {
        let options = |environment: serde_json::Value| -> SpawnOptions {
            let mut json = spawn_options_json(0.into());
            json["environment"] = environment;
            serde_json::from_value(json).unwrap()
        };
        let mut light = options(serde_json::json!({ "mode": "clean", "variables": {} }));
        light.hint_color_scheme([0xef, 0xf1, 0xf5]);
        let Some(SessionEnvironment::Clean { variables }) = &light.environment else {
            panic!()
        };
        assert_eq!(variables["COLORFGBG"], "0;15");

        let mut dark: SpawnOptions = serde_json::from_value(spawn_options_json(0.into())).unwrap();
        dark.hint_color_scheme([0x1e, 0x1e, 0x2e]);
        assert_eq!(dark.env["COLORFGBG"], "15;0");

        let mut chosen = options(serde_json::json!({
            "mode": "inherit",
            "overrides": { "COLORFGBG": "7;4" }
        }));
        chosen.hint_color_scheme([0xff, 0xff, 0xff]);
        let Some(SessionEnvironment::Inherit { overrides }) = &chosen.environment else {
            panic!()
        };
        assert_eq!(overrides["COLORFGBG"], "7;4");
    }

    /// A host that names `colors` at create is the hint's source, over the
    /// configuration's background, and a caller's own `COLORFGBG` still wins.
    #[test]
    fn color_hint_follows_the_hosts_background_when_it_names_colors() {
        let colored = |background: [u8; 3]| -> serde_json::Value {
            let mut json = spawn_options_json(0.into());
            json["colors"] = serde_json::json!({
                "foreground": [0x4c, 0x4f, 0x69],
                "background": background,
                "cursor": [0xdc, 0x8a, 0x78],
            });
            json
        };
        let mut light: SpawnOptions = serde_json::from_value(colored([0xef, 0xf1, 0xf5])).unwrap();
        light.hint_color_scheme([0x28, 0x2c, 0x34]);
        assert_eq!(light.env["COLORFGBG"], "0;15");

        let mut dark: SpawnOptions = serde_json::from_value(colored([0x1e, 0x1e, 0x2e])).unwrap();
        dark.hint_color_scheme([0xff, 0xff, 0xff]);
        assert_eq!(dark.env["COLORFGBG"], "15;0");

        let mut chosen = colored([0xef, 0xf1, 0xf5]);
        chosen["environment"] = serde_json::json!({
            "mode": "inherit",
            "overrides": { "COLORFGBG": "7;4" }
        });
        let mut chosen: SpawnOptions = serde_json::from_value(chosen).unwrap();
        chosen.hint_color_scheme([0x28, 0x2c, 0x34]);
        let Some(SessionEnvironment::Inherit { overrides }) = &chosen.environment else {
            panic!()
        };
        assert_eq!(overrides["COLORFGBG"], "7;4");
    }

    /// `colors` is optional, so a create written before protocol 1.20 parses
    /// as it did. Its palette is optional too, and is `[index, [r, g, b]]`
    /// pairs; an index that is not one of the 256 slots does not parse.
    #[test]
    fn spawn_options_read_optional_session_colors() {
        let legacy: SpawnOptions = serde_json::from_value(spawn_options_json(0.into())).unwrap();
        assert_eq!(legacy.colors, None);

        let mut json = spawn_options_json(0.into());
        json["colors"] = serde_json::json!({
            "foreground": [1, 2, 3],
            "background": [4, 5, 6],
            "cursor": [7, 8, 9],
        });
        let unpainted: SpawnOptions = serde_json::from_value(json.clone()).unwrap();
        assert_eq!(
            unpainted.colors,
            Some(SessionColors {
                foreground: [1, 2, 3],
                background: [4, 5, 6],
                cursor: [7, 8, 9],
                palette: Vec::new(),
            })
        );

        json["colors"]["palette"] = serde_json::json!([[1, [0x12, 0x34, 0x56]], [255, [0, 0, 0]]]);
        let painted: SpawnOptions = serde_json::from_value(json.clone()).unwrap();
        assert_eq!(
            painted.colors.unwrap().palette,
            vec![(1, [0x12, 0x34, 0x56]), (255, [0, 0, 0])]
        );

        json["colors"]["palette"] = serde_json::json!([[256, [0, 0, 0]]]);
        assert!(serde_json::from_value::<SpawnOptions>(json).is_err());
    }

    /// Colors named in the options are in the terminal when `spawn` returns,
    /// with nothing said afterwards: a color query is answered from them, a
    /// slot they name resolves to their color, and the session is
    /// host-colored from birth.
    #[cfg(unix)]
    #[test]
    fn colors_named_at_spawn_are_in_the_terminal_before_anything_is_said() {
        let background = [0xef, 0xf1, 0xf5];
        let session = Session::spawn(
            SpawnOptions {
                creation_id: None,
                executable: "/bin/sh".into(),
                args: vec!["-c".into(), "exec sleep 30".into()],
                cwd: None,
                env: HashMap::new(),
                environment: Some(SessionEnvironment::Clean {
                    variables: HashMap::from([("PATH".into(), "/usr/bin:/bin".into())]),
                }),
                cols: 80,
                rows: 24,
                persistence: Persistence::KeepUntilExit,
                program_kind: SessionProgramKind::Application,
                owner_id: None,
                scrollback_bytes: None,
                colors: Some(SessionColors {
                    foreground: [0x4c, 0x4f, 0x69],
                    background,
                    cursor: [0xdc, 0x8a, 0x78],
                    palette: vec![(1, [0x12, 0x34, 0x56])],
                }),
            },
            FrameHub::new(16),
            Arc::new(Mutex::new(TextEngine::discover().unwrap())),
            Arc::new(|_, _| {}),
        )
        .unwrap();
        assert!(session.host_colored.load(Ordering::Acquire));

        let mut asked = OSC_11_QUERY.to_vec();
        asked.extend_from_slice(b"\x1b[H\x1b[31m1");
        let (answer, screen) = session.probe(&asked);
        assert_eq!(answer, osc_11_answer(background));
        let painted = screen.rows[0]
            .cells
            .iter()
            .find(|cell| cell.column == 0)
            .and_then(|cell| cell.style.foreground);
        assert_eq!(painted, Some([0x12, 0x34, 0x56]));
        stop(&session);
    }

    #[test]
    fn scrollback_override_rejects_negative_fractional_and_unsafe_numbers() {
        for value in [
            serde_json::json!(-1),
            serde_json::json!(1.5),
            serde_json::Value::Null,
            serde_json::json!(MAX_JSON_SAFE_INTEGER + 1),
        ] {
            assert!(serde_json::from_value::<SpawnOptions>(spawn_options_json(value)).is_err());
        }
    }

    #[test]
    fn spawn_error_codes_are_typed_not_string_parsed() {
        let missing = std::io::Error::from(std::io::ErrorKind::NotFound);
        assert_eq!(
            spawn_error_code(Some(&missing)),
            Some("executable-not-found")
        );
        let denied = std::io::Error::from(std::io::ErrorKind::PermissionDenied);
        assert_eq!(spawn_error_code(Some(&denied)), Some("permission-denied"));

        #[cfg(unix)]
        for raw in [libc::EMFILE, libc::ENFILE] {
            let exhausted = std::io::Error::from_raw_os_error(raw);
            assert_eq!(
                spawn_error_code(Some(&exhausted)),
                Some("file-descriptor-exhausted"),
            );
            assert_eq!(exhausted.raw_os_error(), Some(raw));
        }
    }

    /// A session whose exit evidence the test controls directly — the pty is
    /// irrelevant to the precedence rules and would only make them slow.
    struct FakeSession {
        exited: bool,
        exit_code: Option<i32>,
    }

    impl FakeSession {
        fn running() -> Arc<Self> {
            Arc::new(Self {
                exited: false,
                exit_code: None,
            })
        }

        fn exited(code: Option<i32>) -> Arc<Self> {
            Arc::new(Self {
                exited: true,
                exit_code: code,
            })
        }
    }

    impl SessionEndEvidence for FakeSession {
        fn has_exited(&self) -> bool {
            self.exited
        }

        fn observed_exit_code(&self) -> Option<i32> {
            self.exit_code
        }
    }

    struct TestClock(Mutex<u64>);

    impl TestClock {
        fn new() -> Arc<Self> {
            Arc::new(Self(Mutex::new(1_000)))
        }

        fn advance(&self, millis: u64) {
            *self.0.lock().unwrap() += millis;
        }
    }

    impl TombstoneClock for TestClock {
        fn now_ms(&self) -> u64 {
            *self.0.lock().unwrap()
        }
    }

    fn registry_of(
        entries: Vec<(&str, Arc<FakeSession>)>,
    ) -> RwLock<HashMap<String, Arc<FakeSession>>> {
        RwLock::new(
            entries
                .into_iter()
                .map(|(id, session)| (id.to_owned(), session))
                .collect(),
        )
    }

    #[test]
    fn an_observed_exit_outranks_the_path_that_removed_the_session() {
        let tombstones = SessionTombstones::new();
        // The close command wins the race, but the process is already gone:
        // the truthful cause is the exit, not the close.
        let registry = registry_of(vec![("session", FakeSession::exited(Some(3)))]);
        assert!(tombstones.remove_with_cause(&registry, "session").is_some());
        assert_eq!(
            tombstones
                .lookup("session")
                .map(|tombstone| tombstone.cause),
            Some(SessionEndCause::Exited { code: Some(3) })
        );
    }

    #[test]
    fn a_session_removed_while_running_is_recorded_as_closed() {
        let tombstones = SessionTombstones::new();
        let registry = registry_of(vec![("session", FakeSession::running())]);
        assert!(tombstones.remove_with_cause(&registry, "session").is_some());
        assert_eq!(
            tombstones
                .lookup("session")
                .map(|tombstone| tombstone.cause),
            Some(SessionEndCause::Closed)
        );
    }

    #[test]
    fn the_first_writer_commits_and_later_removals_do_not_overwrite() {
        let tombstones = SessionTombstones::new();
        let registry = registry_of(vec![("session", FakeSession::running())]);
        tombstones.remove_with_cause(&registry, "session");

        // A racing path arriving late finds nothing to remove...
        assert!(tombstones.remove_with_cause(&registry, "session").is_none());
        // ...and even if the id is somehow present again with different
        // evidence, the first verdict stands.
        registry
            .write()
            .unwrap()
            .insert("session".to_owned(), FakeSession::exited(Some(9)));
        assert!(tombstones.remove_with_cause(&registry, "session").is_some());
        assert_eq!(
            tombstones
                .lookup("session")
                .map(|tombstone| tombstone.cause),
            Some(SessionEndCause::Closed)
        );
    }

    #[test]
    fn tombstones_are_bounded_and_evict_least_recently_used_first() {
        let tombstones = SessionTombstones::new();
        let registry = registry_of(vec![]);
        for index in 0..TOMBSTONE_CAPACITY {
            let session_id = format!("session-{index}");
            registry
                .write()
                .unwrap()
                .insert(session_id.clone(), FakeSession::running());
            tombstones.remove_with_cause(&registry, &session_id);
        }
        assert_eq!(tombstones.len(), TOMBSTONE_CAPACITY);

        // Reading the oldest entry makes it recent, so the next one along is
        // what the cap sheds.
        assert!(tombstones.lookup("session-0").is_some());
        registry
            .write()
            .unwrap()
            .insert("overflow".to_owned(), FakeSession::running());
        tombstones.remove_with_cause(&registry, "overflow");

        assert_eq!(tombstones.len(), TOMBSTONE_CAPACITY);
        assert!(tombstones.lookup("session-0").is_some());
        assert!(tombstones.lookup("session-1").is_none());
        assert!(tombstones.lookup("overflow").is_some());
    }

    #[test]
    fn tombstones_expire_after_their_ttl() {
        let clock = TestClock::new();
        let tombstones = SessionTombstones::with_clock(clock.clone());
        let registry = registry_of(vec![("session", FakeSession::exited(Some(0)))]);
        tombstones.remove_with_cause(&registry, "session");

        clock.advance(TOMBSTONE_TTL_MS - 1);
        assert!(tombstones.lookup("session").is_some());

        clock.advance(1);
        assert!(tombstones.lookup("session").is_none());
        assert_eq!(tombstones.len(), 0);
        // An outage longer than the TTL leaves no evidence, and the honest
        // answer is `Unknown` rather than a guess.
        assert_eq!(
            tombstones.session_status(&registry, "session"),
            SessionStatus::Unknown
        );
    }

    #[test]
    fn session_status_prefers_the_registry_over_any_tombstone() {
        let tombstones = SessionTombstones::new();
        let registry = registry_of(vec![("session", FakeSession::exited(Some(0)))]);
        // Still listed and attachable, so still `Live` — a viewer resuming
        // onto it must not be told the session ended.
        assert_eq!(
            tombstones.session_status(&registry, "session"),
            SessionStatus::Live
        );
        assert_eq!(
            tombstones.session_status(&registry, "never-existed"),
            SessionStatus::Unknown
        );

        tombstones.remove_with_cause(&registry, "session");
        assert_eq!(
            tombstones.session_status(&registry, "session"),
            SessionStatus::Ended {
                cause: SessionEndCause::Exited { code: Some(0) },
            }
        );
    }

    /// §4.2.3: the clear announcement is the entire reason `ControlState`
    /// exists, and a detach is how a controller most often goes away.
    #[cfg(unix)]
    #[test]
    fn detaching_the_controller_announces_the_clear_on_both_detach_paths() {
        let frames = FrameHub::new(8);
        let session = Session::spawn(
            SpawnOptions {
                creation_id: None,
                executable: "/bin/sh".into(),
                args: vec!["-c".into(), "sleep 30".into()],
                cwd: None,
                env: HashMap::new(),
                environment: Some(SessionEnvironment::Clean {
                    variables: HashMap::from([("PATH".into(), "/usr/bin:/bin".into())]),
                }),
                cols: 80,
                rows: 24,
                persistence: Persistence::KeepUntilExit,
                program_kind: SessionProgramKind::Application,
                owner_id: None,
                scrollback_bytes: None,
                colors: None,
            },
            frames,
            Arc::new(Mutex::new(TextEngine::discover().unwrap())),
            Arc::new(move |_, _| {}),
        )
        .unwrap();

        let controlling = session.attach_view("a", "client").unwrap();
        session.claim_control("a", "client", 100, 30).unwrap();
        let mut states = session.subscribe_control_state();
        let claimed = session.control_snapshot().control_revision;

        // The epoch-conditional path the host uses.
        assert!(session.detach_view_if_epoch("a", "client", controlling));
        let cleared = states
            .try_recv()
            .expect("an epoch-conditional detach that clears control must announce it");
        assert!(cleared.controller.is_none());
        assert!(
            cleared.control_revision > claimed,
            "a clear is a controller change and must move the revision"
        );

        // The legacy path any other caller may still use.
        session.attach_view("b", "client").unwrap();
        session.claim_control("b", "client", 100, 30).unwrap();
        let claimed = states
            .try_recv()
            .expect("a claim announces")
            .control_revision;
        assert!(session.detach_view("b", "client"));
        let cleared = states
            .try_recv()
            .expect("the legacy detach path must announce the clear too");
        assert!(cleared.controller.is_none());
        assert!(cleared.control_revision > claimed);

        // A detach that clears nothing stays quiet — the guard's actual job,
        // and the reason it cannot be replaced by announcing unconditionally.
        session.attach_view("c", "client").unwrap();
        assert!(session.detach_view("c", "client"));
        assert!(
            matches!(
                states.try_recv(),
                Err(broadcast::error::TryRecvError::Empty)
            ),
            "detaching a non-controlling view is not a controller change"
        );

        session
            .terminate(TerminationSource::ServiceShutdown)
            .unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn tracked_selection_updates_are_isolated_per_view() {
        let frames = FrameHub::new(8);
        let session = Session::spawn(
            SpawnOptions {
                creation_id: None,
                executable: "/bin/sh".into(),
                args: vec!["-c".into(), "sleep 30".into()],
                cwd: None,
                env: HashMap::new(),
                environment: Some(SessionEnvironment::Clean {
                    variables: HashMap::from([("PATH".into(), "/usr/bin:/bin".into())]),
                }),
                cols: 12,
                rows: 3,
                persistence: Persistence::KeepUntilExit,
                program_kind: SessionProgramKind::Application,
                owner_id: None,
                scrollback_bytes: None,
                colors: None,
            },
            frames,
            Arc::new(Mutex::new(TextEngine::discover().unwrap())),
            Arc::new(move |_, _| {}),
        )
        .unwrap();
        session.attach_view("view-a", "client").unwrap();
        session.attach_view("view-b", "client").unwrap();
        let mut view_a = session.subscribe_selection("view-a");
        let mut view_b = session.subscribe_selection("view-b");

        {
            let _operation = session.model_operation.lock().unwrap();
            let update = session
                .model
                .lock()
                .unwrap()
                .feed(b"\x1b[?1049hfirst\r\nsecond\r\nthird", RenderRequest::None)
                .unwrap();
            session.execute_update(update, _operation);
        }
        assert_eq!(
            session.selection_text("view-a", 0, 1, 5, 1, false).unwrap(),
            "second"
        );
        assert!(view_a.has_changed().unwrap());
        assert_eq!(view_a.borrow_and_update().unwrap().anchor.row, 1);
        assert!(!view_b.has_changed().unwrap());

        assert_eq!(
            session.selection_text("view-b", 0, 2, 4, 2, false).unwrap(),
            "third"
        );
        assert!(!view_a.has_changed().unwrap());
        assert!(view_b.has_changed().unwrap());
        assert_eq!(view_b.borrow_and_update().unwrap().anchor.row, 2);

        {
            let _operation = session.model_operation.lock().unwrap();
            let update = session
                .model
                .lock()
                .unwrap()
                .feed(b"\x1b[1S", RenderRequest::None)
                .unwrap();
            session.execute_update(update, _operation);
        }
        assert!(view_a.has_changed().unwrap());
        assert!(view_b.has_changed().unwrap());
        assert_eq!(view_a.borrow_and_update().unwrap().anchor.row, 0);
        assert_eq!(view_b.borrow_and_update().unwrap().anchor.row, 1);

        assert!(session.detach_view("view-a", "client"));
        assert_eq!(session.selection_snapshot("view-a"), None);
        assert_eq!(session.selection_snapshot("view-b").unwrap().anchor.row, 1);
        session
            .terminate(TerminationSource::ServiceShutdown)
            .unwrap();
    }

    /// Writes `output` into the session's model as the frame thread would.
    #[cfg(unix)]
    fn feed_model(session: &Session, output: &[u8]) {
        let _operation = session.model_operation.lock().unwrap();
        let update = session
            .model
            .lock()
            .unwrap()
            .feed(output, RenderRequest::None)
            .unwrap();
        session.execute_update(update, _operation);
    }

    /// Whether the session holds a selection publisher for `view_id`, which
    /// every later frame announces.
    #[cfg(unix)]
    fn publishes_selection(session: &Session, view_id: &str) -> bool {
        session.selection_txs.lock().unwrap().contains_key(view_id)
    }

    /// A selection read fenced on its attachment (RV #94): a detached or
    /// superseded incarnation reads nothing, and its refused read tracks no
    /// selection and recreates no publisher for a view that is gone. The
    /// unfenced read is the hazard, and is the last witness here.
    #[cfg(unix)]
    #[test]
    fn a_fenced_selection_read_refuses_a_detached_or_superseded_view_and_never_resurrects_it() {
        let session = shell_session("exec sleep 30");
        feed_model(&session, b"first\r\nsecond");

        let first = session.attach_view("pane", "desktop").unwrap();
        assert_eq!(
            session
                .selection_text_for_attachment("pane", "desktop", first, 0, 1, 5, 1, false)
                .unwrap(),
            "second"
        );
        assert!(session.selection_snapshot("pane").is_some());
        assert!(publishes_selection(&session, "pane"));
        assert!(
            session
                .selection_text_for_attachment("pane", "phone", first, 0, 1, 5, 1, false)
                .is_err(),
            "another client must not read through this view"
        );

        // Detached: the read is refused, and leaves nothing behind.
        assert!(session.detach_view("pane", "desktop"));
        assert_eq!(session.selection_snapshot("pane"), None);
        assert!(!publishes_selection(&session, "pane"));
        assert!(
            session
                .selection_text_for_attachment("pane", "desktop", first, 0, 1, 5, 1, false)
                .is_err(),
            "a detached view must not read"
        );
        assert_eq!(
            session.selection_snapshot("pane"),
            None,
            "a refused read must not track a selection for a detached view"
        );
        assert!(
            !publishes_selection(&session, "pane"),
            "a refused read must not recreate a detached view's publisher"
        );

        // Re-attached: only the new incarnation's epoch reads.
        let second = session.attach_view("pane", "desktop").unwrap();
        assert_ne!(second, first);
        assert!(
            session
                .selection_text_for_attachment("pane", "desktop", first, 0, 1, 5, 1, false)
                .is_err(),
            "a detached incarnation's epoch must not read through its successor"
        );
        assert_eq!(
            session
                .selection_text_for_attachment("pane", "desktop", second, 0, 0, 4, 0, false)
                .unwrap(),
            "first"
        );

        // Superseded by a takeover while still attached: only the live
        // incarnation reads.
        let third = session
            .take_over_view("pane", "desktop", ViewAccess::ReadWrite, 1, 1, None)
            .unwrap()
            .attachment_epoch;
        assert!(
            session
                .selection_text_for_attachment("pane", "desktop", second, 0, 0, 4, 0, false)
                .is_err(),
            "a superseded incarnation must not read"
        );
        assert_eq!(
            session
                .selection_text_for_attachment("pane", "desktop", third, 0, 0, 4, 0, false)
                .unwrap(),
            "first"
        );

        // A selection is a read, not input: a read-only view reads.
        let watching = session
            .attach_view_with_access("mirror", "phone", ViewAccess::ReadOnly)
            .unwrap();
        assert_eq!(
            session
                .selection_text_for_attachment("mirror", "phone", watching, 0, 1, 5, 1, false)
                .unwrap(),
            "second"
        );

        // The hazard the fence closes: the unfenced read tracks a selection,
        // and recreates the publisher, of a view that is gone.
        assert!(session.detach_view("pane", "desktop"));
        assert_eq!(
            session.selection_text("pane", 0, 1, 5, 1, false).unwrap(),
            "second"
        );
        assert!(session.selection_snapshot("pane").is_some());
        assert!(publishes_selection(&session, "pane"));
        stop(&session);
    }

    /// The fenced read takes the authority before `model_operation`, as a
    /// checked claim does, so the two complete together on one session. A
    /// claim that resizes holds the authority while it waits for the model; a
    /// read that took the model first would then wait for the authority while
    /// holding the model, and neither could return.
    #[cfg(unix)]
    #[test]
    fn a_fenced_read_and_a_checked_claim_on_one_session_both_complete() {
        let session = shell_session("exec sleep 30");
        feed_model(&session, b"first");
        let pane = session.attach_view("pane", "desktop").unwrap();
        let mirror = session
            .attach_view_with_access("mirror", "phone", ViewAccess::ReadOnly)
            .unwrap();

        // Hold the model, as the frame thread does through each batch.
        let operation = session.model_operation.lock().unwrap();
        let claiming = Arc::clone(&session);
        let claim = thread::spawn(move || {
            claiming.claim_control_checked("pane", "desktop", pane, 100, 30, None)
        });
        // The claim resizes, so it holds the authority and waits for the model.
        let deadline = Instant::now() + Duration::from_secs(5);
        while session.authority.try_lock().is_ok() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(1));
        }
        assert!(
            session.authority.try_lock().is_err(),
            "the claim must hold the authority while it waits for the model"
        );
        let barrier = Arc::new(std::sync::Barrier::new(2));
        let reading = Arc::clone(&session);
        let ready = Arc::clone(&barrier);
        let read = thread::spawn(move || {
            ready.wait();
            reading.selection_text_for_attachment("mirror", "phone", mirror, 0, 0, 4, 0, false)
        });
        barrier.wait();
        drop(operation);

        // Bounded only to report a deadlock rather than hang on it.
        let deadline = Instant::now() + Duration::from_secs(10);
        while !(claim.is_finished() && read.is_finished()) && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        assert!(
            claim.is_finished() && read.is_finished(),
            "a fenced read and a checked claim on one session must both complete"
        );
        let ControlClaim::Granted(changed) = claim.join().unwrap().unwrap() else {
            panic!("a claim with no expected revision must be granted");
        };
        assert_eq!(
            (changed.cols, changed.rows, changed.size_changed),
            (100, 30, true)
        );
        assert_eq!(read.join().unwrap().unwrap(), "first");
        stop(&session);
    }

    /// The repair path exists to fix a consumer that missed a change — a
    /// rejected resize, a lagged state stream. Publishing it only to the
    /// legacy channel cannot repair the revisioned one that actually lagged.
    #[cfg(unix)]
    #[test]
    fn control_repair_announcements_reach_revisioned_subscribers() {
        let frames = FrameHub::new(8);
        let session = Session::spawn(
            SpawnOptions {
                creation_id: None,
                executable: "/bin/sh".into(),
                args: vec!["-c".into(), "sleep 30".into()],
                cwd: None,
                env: HashMap::new(),
                environment: Some(SessionEnvironment::Clean {
                    variables: HashMap::from([("PATH".into(), "/usr/bin:/bin".into())]),
                }),
                cols: 80,
                rows: 24,
                persistence: Persistence::KeepUntilExit,
                program_kind: SessionProgramKind::Application,
                owner_id: None,
                scrollback_bytes: None,
                colors: None,
            },
            frames,
            Arc::new(Mutex::new(TextEngine::discover().unwrap())),
            Arc::new(move |_, _| {}),
        )
        .unwrap();

        session.attach_view("a", "client").unwrap();
        session.claim_control("a", "client", 100, 30).unwrap();
        let mut states = session.subscribe_control_state();
        let mut legacy = session.subscribe_control();

        session.announce_control();
        let repaired = states
            .try_recv()
            .expect("a control repair must reach the revisioned channel");
        assert_eq!(
            repaired.controller.map(|controller| controller.view_id),
            Some("a".to_owned())
        );
        assert!(repaired.control_revision >= 1);
        assert!(
            legacy.try_recv().is_ok(),
            "legacy subscribers must keep being served"
        );

        // The repair a legacy-only announcement can never deliver: after the
        // controller goes away there is nothing for `ControlChanged` to carry,
        // so the revisioned channel is the only one that can state it.
        assert!(session.detach_view("a", "client"));
        let _ = states.try_recv();
        let _ = legacy.try_recv();

        session.announce_control();
        let repaired = states
            .try_recv()
            .expect("a no-controller repair must still announce");
        assert!(repaired.controller.is_none());
        assert!(
            matches!(
                legacy.try_recv(),
                Err(broadcast::error::TryRecvError::Empty)
            ),
            "the legacy frame structurally cannot say 'no controller'"
        );

        session
            .terminate(TerminationSource::ServiceShutdown)
            .unwrap();
    }

    /// Drains every packet waiting for `packets` and counts the forced full
    /// renders among them: the full, catalog-reset frames that an attach or a
    /// [`Session::refresh`] publishes.
    #[cfg(unix)]
    fn forced_full_renders(packets: &mut broadcast::Receiver<crate::FramePacket>) -> usize {
        let forced = ghosttea_core::frame::FULL_SNAPSHOT | ghosttea_core::frame::CATALOG_RESET;
        let mut count = 0;
        loop {
            match packets.try_recv() {
                Ok(packet) => {
                    let flags = u16::from_le_bytes(packet[6..8].try_into().unwrap());
                    if (flags & forced) == forced {
                        count += 1;
                    }
                }
                Err(broadcast::error::TryRecvError::Empty) => return count,
                Err(error) => panic!("the frame hub lost packets: {error}"),
            }
        }
    }

    /// A host whose consumer forces its own seed attaches without a render, so
    /// the attach costs that one forced full render and not two (RV #92). The
    /// classic attach keeps seeding ghosttea's own clients with its snapshot.
    #[cfg(unix)]
    #[test]
    fn attach_without_snapshot_publishes_nothing_and_attaches_the_view() {
        let frames = FrameHub::new(8);
        let session = Session::spawn(
            SpawnOptions {
                creation_id: None,
                executable: "/bin/sh".into(),
                args: vec!["-c".into(), "sleep 30".into()],
                cwd: None,
                env: HashMap::new(),
                environment: Some(SessionEnvironment::Clean {
                    variables: HashMap::from([("PATH".into(), "/usr/bin:/bin".into())]),
                }),
                cols: 80,
                rows: 24,
                persistence: Persistence::KeepUntilExit,
                program_kind: SessionProgramKind::Application,
                owner_id: None,
                scrollback_bytes: None,
                colors: None,
            },
            frames.clone(),
            Arc::new(Mutex::new(TextEngine::discover().unwrap())),
            Arc::new(move |_, _| {}),
        )
        .unwrap();
        // `sleep` writes nothing, so every frame counted below is a forced one.
        let (mut packets, _) = frames.subscribe();
        let before = frames.current_ordinal();

        let epoch = session
            .attach_view_without_snapshot("pane", "desktop", ViewAccess::ReadWrite)
            .unwrap();
        assert_eq!(
            frames.current_ordinal(),
            before,
            "a quiet attach must publish no frame"
        );
        assert_eq!(forced_full_renders(&mut packets), 0);
        assert_eq!(session.view_attachment_epoch("pane"), Some(epoch));
        assert!(session.has_active_views());

        // The consumer's own seed is the one full render this attach costs.
        session.refresh().unwrap();
        assert_eq!(forced_full_renders(&mut packets), 1);
        assert_eq!(frames.current_ordinal(), before + 1);

        // ghosttea's own clients keep the attach that seeds them.
        session.attach_view("mirror", "phone").unwrap();
        assert_eq!(forced_full_renders(&mut packets), 1);
        assert_eq!(frames.current_ordinal(), before + 2);

        session
            .terminate(TerminationSource::ServiceShutdown)
            .unwrap();
    }

    #[cfg(unix)]
    fn wait_for_activity(
        session: &Session,
        expected: SessionActivityKind,
        timeout: Duration,
    ) -> bool {
        let started = Instant::now();
        while started.elapsed() < timeout {
            let _ = session.sample_activity();
            if session.summary().activity.kind == expected {
                return true;
            }
            thread::sleep(Duration::from_millis(20));
        }
        false
    }

    #[test]
    fn clean_environment_contains_only_explicit_variables_and_terminal_contract() {
        let mut command = CommandBuilder::new("test");
        configure_environment(
            &mut command,
            HashMap::new(),
            Some(SessionEnvironment::Clean {
                variables: HashMap::from([
                    ("PATH".to_owned(), "/usr/bin:/bin".to_owned()),
                    ("AGENT_TOKEN".to_owned(), "allowed".to_owned()),
                ]),
            }),
            &[],
        );
        assert_eq!(
            command.get_env("PATH"),
            Some(std::ffi::OsStr::new("/usr/bin:/bin"))
        );
        assert_eq!(
            command.get_env("AGENT_TOKEN"),
            Some(std::ffi::OsStr::new("allowed"))
        );
        assert_eq!(
            command.get_env("TERM"),
            Some(std::ffi::OsStr::new("xterm-256color"))
        );
        assert_eq!(command.get_env("GHOSTTEA_AUTH_TOKEN"), None);
    }

    #[test]
    fn identifies_service_environment_that_must_not_be_inherited() {
        assert!(is_private_service_environment("GHOSTTEA_AUTH_TOKEN", &[]));
        assert!(is_private_service_environment(
            "GHOSTTEA_TRUFFLE_CAPABILITY",
            &[],
        ));
        assert!(is_private_service_environment("TRUFFLE_TEST_AUTHKEY", &[]));
        assert!(is_private_service_environment(
            "FIELD_CONTROL_TOKEN",
            &["FIELD_".to_owned()],
        ));
        assert!(!is_private_service_environment(
            "HOME",
            &["FIELD_".to_owned()],
        ));
        assert!(!is_private_service_environment(
            "CLAUDE_CODE_OAUTH_TOKEN",
            &["FIELD_".to_owned()],
        ));

        let case_variants = [
            ("Ghosttea_Auth_Token", Vec::new()),
            ("Ghosttea_Truffle_Capability", Vec::new()),
            ("Terminald_Auth_Token", Vec::new()),
            ("Terminald_Truffle_Capability", Vec::new()),
            ("Field_Control_Token", vec!["FIELD_".to_owned()]),
        ];
        for (key, extra_prefixes) in case_variants {
            assert_eq!(
                is_private_service_environment(key, &extra_prefixes),
                cfg!(windows),
                "case-variant environment key {key} must follow the host platform's rules"
            );
        }
    }

    #[test]
    fn strips_host_private_prefixes_from_an_inherited_command() {
        let mut command = CommandBuilder::new("test");
        command.env("FIELD_CONTROL_TOKEN", "private");
        command.env("Field_Native_Terminal_Mirror_Write", "private-variant");
        command.env("CLAUDE_CODE_OAUTH_TOKEN", "agent-owned");
        remove_private_service_environment(
            &mut command,
            [
                "FIELD_CONTROL_TOKEN".to_owned(),
                "Field_Native_Terminal_Mirror_Write".to_owned(),
                "CLAUDE_CODE_OAUTH_TOKEN".to_owned(),
            ],
            &["FIELD_".to_owned()],
        );
        assert_eq!(command.get_env("FIELD_CONTROL_TOKEN"), None);
        assert_eq!(
            command.get_env("Field_Native_Terminal_Mirror_Write"),
            if cfg!(windows) {
                None
            } else {
                Some(std::ffi::OsStr::new("private-variant"))
            }
        );
        assert_eq!(
            command.get_env("CLAUDE_CODE_OAUTH_TOKEN"),
            Some(std::ffi::OsStr::new("agent-owned"))
        );
    }

    #[test]
    fn classifies_requested_and_observed_exit_outcomes() {
        assert_eq!(classify_exit(Some(0), None, None), ExitOutcome::Completed);
        assert_eq!(classify_exit(Some(2), None, None), ExitOutcome::Crashed);
        assert_eq!(
            classify_exit(None, Some("Terminated"), None),
            ExitOutcome::Signaled
        );
        assert_eq!(
            classify_exit(None, Some("Killed"), Some(TerminationSource::Application)),
            ExitOutcome::ApplicationTerminated
        );
    }

    #[test]
    fn resolves_explicit_and_auto_program_kinds_without_mistaking_shell_scripts_for_prompts() {
        assert_eq!(
            resolve_program_kind(SessionProgramKind::InteractiveShell, "/bin/custom", &[]),
            ResolvedProgramKind::InteractiveShell
        );
        assert_eq!(
            resolve_program_kind(SessionProgramKind::Auto, "/bin/zsh", &[]),
            ResolvedProgramKind::InteractiveShell
        );
        assert_eq!(
            resolve_program_kind(
                SessionProgramKind::Auto,
                "/bin/sh",
                &["-c".into(), "sleep 1".into()]
            ),
            ResolvedProgramKind::Application
        );
        assert_eq!(
            resolve_program_kind(SessionProgramKind::Auto, "/usr/bin/vim", &[]),
            ResolvedProgramKind::Unknown
        );
    }

    #[cfg(unix)]
    #[test]
    fn classifies_process_groups_only_when_program_identity_supports_the_inference() {
        assert_eq!(
            classify_process_group_activity(
                ResolvedProgramKind::InteractiveShell,
                Some(10),
                Some(10)
            ),
            SessionActivityKind::ShellIdle
        );
        assert_eq!(
            classify_process_group_activity(
                ResolvedProgramKind::InteractiveShell,
                Some(10),
                Some(20)
            ),
            SessionActivityKind::ForegroundJob
        );
        assert_eq!(
            classify_process_group_activity(ResolvedProgramKind::Application, Some(10), Some(10)),
            SessionActivityKind::ForegroundJob
        );
        assert_eq!(
            classify_process_group_activity(ResolvedProgramKind::Unknown, Some(10), Some(10)),
            SessionActivityKind::Unknown
        );
        assert_eq!(
            classify_process_group_activity(ResolvedProgramKind::Unknown, Some(10), Some(20)),
            SessionActivityKind::ForegroundJob
        );
    }

    /// An interactive bash ignores SIGTERM, and a `sleep 30 &` it starts sits
    /// in its own process group — outside both the root and foreground groups.
    /// Termination must both conclude the session and kill that descendant.
    #[cfg(unix)]
    #[test]
    fn terminate_sweeps_background_descendants_outside_the_terminal_groups() {
        if !Path::new("/bin/bash").exists() {
            eprintln!("skipping: /bin/bash unavailable");
            return;
        }
        let frames = FrameHub::new(8);
        let (exited_tx, exited_rx) = mpsc::channel();
        let session = Session::spawn(
            SpawnOptions {
                creation_id: None,
                executable: "/bin/bash".into(),
                args: vec!["--norc".into(), "--noprofile".into(), "-i".into()],
                cwd: None,
                env: HashMap::new(),
                environment: Some(SessionEnvironment::Clean {
                    variables: HashMap::from([("PATH".into(), "/usr/bin:/bin".into())]),
                }),
                cols: 80,
                rows: 24,
                persistence: Persistence::TerminateWithApp,
                program_kind: SessionProgramKind::InteractiveShell,
                owner_id: None,
                scrollback_bytes: None,
                colors: None,
            },
            frames,
            Arc::new(Mutex::new(TextEngine::discover().unwrap())),
            Arc::new(move |_, _| {
                let _ = exited_tx.send(());
            }),
        )
        .unwrap();
        let view_id = "background-holder-view";
        let client_id = "background-holder-client";
        let attachment_epoch = session.attach_view(view_id, client_id).unwrap();
        let directory = tempfile::tempdir().unwrap();
        let pid_path = directory.path().join("background.pid");
        session
            .send_text(
                view_id,
                client_id,
                attachment_epoch,
                1,
                format!("sleep 30 & echo $! > '{}'\n", pid_path.display()),
            )
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        let background_pid = loop {
            if let Ok(contents) = std::fs::read_to_string(&pid_path)
                && let Ok(pid) = contents.trim().parse::<i32>()
            {
                break pid;
            }
            assert!(
                Instant::now() < deadline,
                "shell did not report its background pid"
            );
            thread::sleep(Duration::from_millis(25));
        };
        session.terminate(TerminationSource::User).unwrap();
        exited_rx
            .recv_timeout(Duration::from_secs(15))
            .expect("session did not conclude while a background child held the pty");
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let alive = unsafe { libc::kill(background_pid, 0) } == 0;
            if !alive {
                break;
            }
            if Instant::now() >= deadline {
                let _ = unsafe { libc::kill(background_pid, libc::SIGKILL) };
                panic!("background descendant {background_pid} survived terminal termination");
            }
            thread::sleep(Duration::from_millis(25));
        }
    }

    /// The class a session was created with is visible from the outside and
    /// can be rewritten while it runs — the two halves re-policy needs.
    #[cfg(unix)]
    #[test]
    fn persistence_is_reported_and_can_be_reclassified_while_running() {
        let frames = FrameHub::new(8);
        let session = Session::spawn(
            SpawnOptions {
                creation_id: None,
                executable: "/bin/sh".into(),
                args: vec!["-c".into(), "sleep 30".into()],
                cwd: None,
                env: HashMap::new(),
                environment: Some(SessionEnvironment::Clean {
                    variables: HashMap::from([("PATH".into(), "/usr/bin:/bin".into())]),
                }),
                cols: 80,
                rows: 24,
                persistence: Persistence::KeepUntilExit,
                program_kind: SessionProgramKind::Application,
                owner_id: None,
                scrollback_bytes: None,
                colors: None,
            },
            frames,
            Arc::new(Mutex::new(TextEngine::discover().unwrap())),
            Arc::new(move |_, _| {}),
        )
        .unwrap();

        assert_eq!(session.persistence(), Some(Persistence::KeepUntilExit));
        assert_eq!(
            session.summary().persistence,
            Some(Persistence::KeepUntilExit),
            "the summary is the surface an observer reads the class from"
        );

        session.set_persistence(Persistence::KeepUntilExplicitClose);

        assert_eq!(
            session.persistence(),
            Some(Persistence::KeepUntilExplicitClose)
        );
        assert_eq!(
            session.summary().persistence,
            Some(Persistence::KeepUntilExplicitClose),
            "a reclassification must be visible to observers, not only internally"
        );

        session
            .terminate(TerminationSource::ServiceShutdown)
            .unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn naturally_exited_sessions_release_under_churn() {
        let frames = FrameHub::new(8);
        let text_engine = Arc::new(Mutex::new(TextEngine::discover().unwrap()));
        let mut sessions = Vec::with_capacity(128);
        for index in 0..128 {
            let (exited_tx, exited_rx) = mpsc::channel();
            let session = Session::spawn(
                SpawnOptions {
                    creation_id: None,
                    executable: "/bin/sh".into(),
                    args: vec!["-c".into(), "exit 0".into()],
                    cwd: None,
                    env: HashMap::new(),
                    environment: Some(SessionEnvironment::Clean {
                        variables: HashMap::from([("PATH".into(), "/usr/bin:/bin".into())]),
                    }),
                    cols: 80,
                    rows: 24,
                    persistence: Persistence::KeepUntilExit,
                    program_kind: SessionProgramKind::Application,
                    owner_id: None,
                    scrollback_bytes: None,
                    colors: None,
                },
                frames.clone(),
                Arc::clone(&text_engine),
                Arc::new(move |_, _| {
                    let _ = exited_tx.send(());
                }),
            )
            .unwrap_or_else(|error| {
                // A host that has run out of pseudo-terminals fails here with a
                // bare `openpty` errno, which reads as a defect in this crate.
                // It is not one: the pool is machine-wide and shared with every
                // terminal, editor and test running, and the sessions above
                // release theirs on drop. Say which of the two it is, because
                // the message alone sends a reader looking in the wrong place.
                panic!(
                    "spawning churn session {index} of 128 failed: {error:#}\n\
                     an `openpty` failure here means the host's pty pool is \
                     exhausted rather than this crate retaining terminals; \
                     `sysctl kern.tty.ptmx_max` is the ceiling it hit"
                )
            });
            sessions.push(Arc::downgrade(&session));
            exited_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("short-lived session did not report exit");
            drop(session);
        }

        let started = Instant::now();
        while sessions.iter().any(|session| session.strong_count() > 0)
            && started.elapsed() < Duration::from_secs(5)
        {
            thread::yield_now();
        }
        assert!(
            sessions.iter().all(|session| session.strong_count() == 0),
            "one or more exited sessions are still retained by a per-session actor"
        );
    }

    #[cfg(unix)]
    #[test]
    fn observes_real_shell_foreground_jobs_interrupts_pipelines_and_background_jobs() {
        // Without the account's startup files: zsh greets an account that has
        // none with a questionnaire, which would read the lines typed below.
        let (shell, args) = if Path::new("/bin/zsh").exists() {
            ("/bin/zsh", vec!["-f".into()])
        } else {
            ("/bin/sh", Vec::new())
        };
        let frames = FrameHub::new(8);
        let (exited_tx, exited_rx) = mpsc::channel();
        let session = Session::spawn(
            SpawnOptions {
                creation_id: None,
                executable: shell.into(),
                args,
                cwd: None,
                env: HashMap::new(),
                environment: Some(SessionEnvironment::Clean {
                    variables: HashMap::from([("PATH".into(), "/usr/bin:/bin".into())]),
                }),
                cols: 80,
                rows: 24,
                persistence: Persistence::TerminateWithApp,
                program_kind: SessionProgramKind::InteractiveShell,
                owner_id: None,
                scrollback_bytes: None,
                colors: None,
            },
            frames,
            Arc::new(Mutex::new(TextEngine::discover().unwrap())),
            Arc::new(move |_, _| {
                let _ = exited_tx.send(());
            }),
        )
        .unwrap();
        let view_id = "activity-test-view";
        let client_id = "activity-test-client";
        let attachment_epoch = session.attach_view(view_id, client_id).unwrap();

        assert!(wait_for_activity(
            &session,
            SessionActivityKind::ShellIdle,
            Duration::from_secs(2)
        ));
        let mut changes = session.subscribe_activity();
        assert!(session.sample_activity().is_none());
        assert!(matches!(
            changes.try_recv(),
            Err(broadcast::error::TryRecvError::Empty)
        ));

        session
            .send_text(
                view_id,
                client_id,
                attachment_epoch,
                1,
                "sleep 5 | cat\n".into(),
            )
            .unwrap();
        assert!(wait_for_activity(
            &session,
            SessionActivityKind::ForegroundJob,
            Duration::from_secs(2)
        ));
        session
            .interrupt(view_id, client_id, attachment_epoch, 2)
            .unwrap();
        assert!(wait_for_activity(
            &session,
            SessionActivityKind::ShellIdle,
            Duration::from_secs(2)
        ));

        session
            .send_text(view_id, client_id, attachment_epoch, 3, "sleep 1\n".into())
            .unwrap();
        assert!(wait_for_activity(
            &session,
            SessionActivityKind::ForegroundJob,
            Duration::from_secs(2)
        ));
        assert!(wait_for_activity(
            &session,
            SessionActivityKind::ShellIdle,
            Duration::from_secs(3)
        ));

        session
            .send_text(view_id, client_id, attachment_epoch, 4, "cat\n".into())
            .unwrap();
        assert!(wait_for_activity(
            &session,
            SessionActivityKind::ForegroundJob,
            Duration::from_secs(2)
        ));
        session
            .interrupt(view_id, client_id, attachment_epoch, 5)
            .unwrap();
        assert!(wait_for_activity(
            &session,
            SessionActivityKind::ShellIdle,
            Duration::from_secs(2)
        ));

        session
            .send_text(
                view_id,
                client_id,
                attachment_epoch,
                6,
                "sleep 1 &\n".into(),
            )
            .unwrap();
        thread::sleep(Duration::from_millis(250));
        let _ = session.sample_activity();
        assert!(wait_for_activity(
            &session,
            SessionActivityKind::ShellIdle,
            Duration::from_secs(2)
        ));

        session
            .terminate(TerminationSource::ServiceShutdown)
            .unwrap();
        exited_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("shell did not exit during test cleanup");
        assert!(session.sample_activity().is_none());
    }
}

#[cfg(all(test, unix))]
mod reply_delivery_tests {
    use super::*;

    struct ProbeWriter {
        bytes: Arc<Mutex<Vec<u8>>>,
        started: mpsc::Sender<()>,
        gate: mpsc::Receiver<()>,
        done: mpsc::Sender<()>,
        first: bool,
    }
    impl Write for ProbeWriter {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            if self.first {
                self.first = false;
                self.started.send(()).unwrap();
                self.gate.recv_timeout(Duration::from_secs(10)).unwrap();
            }
            self.bytes.lock().unwrap().extend_from_slice(bytes);
            if bytes == b"\x1b[0n" {
                self.done.send(()).unwrap();
            }
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn replies_survive_a_full_input_queue() {
        let session = Session::spawn(
            SpawnOptions {
                creation_id: None,
                executable: "/bin/sh".into(),
                args: vec!["-c".into(), "exec sleep 30".into()],
                cwd: None,
                env: HashMap::new(),
                environment: Some(SessionEnvironment::Clean {
                    variables: HashMap::from([("PATH".into(), "/usr/bin:/bin".into())]),
                }),
                cols: 80,
                rows: 24,
                persistence: Persistence::KeepUntilExit,
                program_kind: SessionProgramKind::Application,
                owner_id: None,
                scrollback_bytes: None,
                colors: None,
            },
            FrameHub::new(16),
            Arc::new(Mutex::new(TextEngine::discover().unwrap())),
            Arc::new(|_, _| {}),
        )
        .unwrap();
        let bytes = Arc::new(Mutex::new(Vec::new()));
        let (started_tx, started_rx) = mpsc::channel();
        let (gate_tx, gate_rx) = mpsc::channel();
        let (done_tx, done_rx) = mpsc::channel();
        *session.process.writer.lock().unwrap() = Box::new(ProbeWriter {
            bytes: bytes.clone(),
            started: started_tx,
            gate: gate_rx,
            done: done_tx,
            first: true,
        });
        session
            .input_tx
            .send(InputOperation::Text("X".into()))
            .unwrap();
        started_rx.recv_timeout(Duration::from_secs(10)).unwrap();
        for _ in 0..1024 {
            session
                .input_tx
                .try_send(InputOperation::Text("x".into()))
                .unwrap();
        }
        let mut update = TerminalUpdate::new();
        update.push(TerminalEffect::WriteToTransport(b"\x1b[0n".to_vec()));
        let (complete_tx, complete_rx) = mpsc::channel();
        let apply = {
            let session = session.clone();
            thread::spawn(move || {
                session.execute_update(update, session.model_operation.lock().unwrap());
                complete_tx.send(()).unwrap();
            })
        };
        complete_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        // The session's other threads take the model for moments of their own.
        // A reply that kept it across the full queue would keep it until the
        // gate opens below, so wait for it rather than sample one instant.
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut model_available = false;
        while !model_available && Instant::now() < deadline {
            model_available = session.model_operation.try_lock().is_ok();
            thread::sleep(Duration::from_millis(1));
        }
        assert!(
            model_available,
            "a reply must not keep the model while the input queue is full"
        );
        gate_tx.send(()).unwrap();
        apply.join().unwrap();
        done_rx.recv_timeout(Duration::from_secs(10)).unwrap();
        let delivered = bytes.lock().unwrap().windows(4).any(|w| w == b"\x1b[0n");
        session
            .terminate_within(
                TerminationSource::User,
                Instant::now() + Duration::from_millis(100),
            )
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while !session.has_exited() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        assert!(
            delivered,
            "terminal status response was lost when the user-input queue was full"
        );
    }

    #[test]
    fn termination_cancels_reply_backpressure_without_holding_the_model() {
        let session = Session::spawn(
            SpawnOptions {
                creation_id: None,
                executable: "/bin/sh".into(),
                args: vec!["-c".into(), "exec sleep 30".into()],
                cwd: None,
                env: HashMap::new(),
                environment: Some(SessionEnvironment::Clean {
                    variables: HashMap::from([("PATH".into(), "/usr/bin:/bin".into())]),
                }),
                cols: 80,
                rows: 24,
                persistence: Persistence::KeepUntilExit,
                program_kind: SessionProgramKind::Application,
                owner_id: None,
                scrollback_bytes: None,
                colors: None,
            },
            FrameHub::new(16),
            Arc::new(Mutex::new(TextEngine::discover().unwrap())),
            Arc::new(|_, _| {}),
        )
        .unwrap();
        let (started_tx, started_rx) = mpsc::channel();
        let (gate_tx, gate_rx) = mpsc::channel();
        let (done_tx, _done_rx) = mpsc::channel();
        let written = Arc::new(Mutex::new(Vec::new()));
        *session.process.writer.lock().unwrap() = Box::new(ProbeWriter {
            bytes: written.clone(),
            started: started_tx,
            gate: gate_rx,
            done: done_tx,
            first: true,
        });
        let replies_written = || {
            written
                .lock()
                .unwrap()
                .windows(b"reply".len())
                .filter(|window| *window == b"reply")
                .count()
        };
        let reply =
            || std::iter::once(TerminalEffect::WriteToTransport(b"reply".to_vec())).collect();
        session.execute_update(reply(), session.model_operation.lock().unwrap());
        started_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        session.execute_update(reply(), session.model_operation.lock().unwrap());
        let (entered_tx, entered_rx) = mpsc::channel();
        let (complete_tx, complete_rx) = mpsc::channel();
        let producer = {
            let session = session.clone();
            thread::spawn(move || {
                let operation = session.model_operation.lock().unwrap();
                entered_tx.send(()).unwrap();
                session.execute_update(reply(), operation);
                complete_tx.send(()).unwrap();
            })
        };
        entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while session.model_operation.try_lock().is_err() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(1));
        }
        let model_available = session.model_operation.try_lock().is_ok();
        let backpressured = matches!(complete_rx.try_recv(), Err(mpsc::TryRecvError::Empty));
        session
            .terminate_within(
                TerminationSource::User,
                Instant::now() + Duration::from_millis(100),
            )
            .unwrap();
        // Termination stops the parked producer waiting; it does not drop its
        // reply.
        complete_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        // The writer is still inside its first write, and the session must
        // conclude anyway.
        let deadline = Instant::now() + Duration::from_secs(5);
        while !session.has_exited() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        let concluded_while_writing = session.has_exited();
        gate_tx.send(()).unwrap();
        producer.join().unwrap();
        // Once the write returns, the released producer's reply follows the two
        // before it.
        let deadline = Instant::now() + Duration::from_secs(5);
        while replies_written() < 3 && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        assert!(
            backpressured,
            "the reply writer and its one queue slot must bound pending work"
        );
        assert!(model_available, "reply backpressure must release the model");
        assert!(
            concluded_while_writing,
            "termination must release blocked reply producers and conclude while a reply write never returns"
        );
        assert_eq!(
            replies_written(),
            3,
            "termination must stop reply producers waiting, never their delivery"
        );
    }
}
