//! Session persistence with append-only JSONL log format.
//!
//! Each session is stored as `{uuid}.jsonl`, one JSON record per line. The format is
//! crash-safe: on load, any trailing run of unparseable lines is discarded (a partial
//! flush may corrupt multiple trailing records). `SessionLog` tracks cursor state to
//! enable O(delta) incremental saves.

use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, BufWriter, Cursor, ErrorKind, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::UNIX_EPOCH;

use serde_json::Value;
use tracing::{info, warn};
use uuid::Uuid;

use crate::frame::StoredFrame;
use crate::id::{MakiId, MakiIdParseError};
use crate::paths::{canonical_key, session_task_logs_dir};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::lock::{Lock, LockError};
use crate::{StateDir, StorageError, atomic_write, now_epoch, plans};

const SESSION_VERSION: u32 = 1;
/// 3: messages write `kind` as a bare tag with `facts` beside it, records a
/// v2 reader would skip. Bump it only when an older build would lose data
/// reading the new shape. Additive changes (new fields, new block types) need
/// no bump.
const LOG_FORMAT_VERSION: u32 = 3;
/// v2 only nests `kind` differently, and messages still read that.
const OLDEST_LOG_FORMAT_VERSION: u32 = 2;
/// The refusal is all a user who rolled back across a format bump gets, so
/// it says which way to go and which format it found.
const NEWER_LOG_FORMAT: &str = "written by a newer maki, log format";
pub const SESSIONS_DIR: &str = "sessions";
const CWD_INDEX_FILE: &str = "cwd_latest.json";
const MAX_CWD_INDEX_ENTRIES: usize = 256;
const SCAN_CACHE_FILE: &str = "scan_cache.json";
/// Printed on stderr when a transcript never reached disk. Nobody reads a
/// `warn!` in a scripted run or a status bar that is about to close, and the
/// next `-c` would quietly continue a session missing a turn.
pub const SAVE_FAILED: &str = "maki: failed to save session ";
const DEFAULT_TITLE: &str = "New session";
const MAX_TITLE_LEN: usize = 60;
const EPOCH_CHANGED: &str = "messages were rewritten";
const FILE_CHANGED_UNDERNEATH: &str = "file changed underneath";
const CURSOR_AHEAD: &str = "cursor ahead of session";
const FRAME_DROPPED: &str = "frame was dropped";
const LOG_BLOATED: &str = "too many stale meta records";
/// Every append leaves a whole meta record behind and only the last one is ever
/// read. Past this many, the log is rewritten and they all go away at once.
const MAX_APPENDS: usize = 512;

/// Frame appends between meta records when meta's structural fields are
/// unchanged. A meta record carries the whole history (subagents, per-model
/// usage), so writing it every append multiplies the log; the loader keeps
/// only the last one.
const META_EVERY_APPENDS: usize = 8;
/// Where a rewrite that drops turns parks the log first, as `archive/<id>/`.
const ARCHIVE_DIR: &str = "archive";
/// Beside `<seq>.jsonl`, what sealed that window.
const ARCHIVE_META_EXT: &str = "meta";
/// How many archives a session keeps. Compaction and rewind each park the
/// log they replace, and past this the oldest windows are the oldest
/// history: every rewrite would otherwise park another full copy forever.
const MAX_ARCHIVES_PER_SESSION: usize = 3;
/// Byte budget for one session's archives. A count alone cannot bound a
/// session whose windows are huge: three pruned windows plus a legacy one
/// were measured at 49MB. The newest window is the one recovery needs, so
/// it stays even when it alone exceeds this.
const MAX_ARCHIVE_BYTES_PER_SESSION: u64 = 64 * 1024 * 1024;
/// Where plugins keep session-scoped data, as `data/<id>/<plugin>/`, swept on
/// delete without knowing the contents, installed plugin or not.
pub const DATA_DIR: &str = "data";
/// Where [`SessionClaim`] keeps its lock files, as `locks/<id>`. Not `<id>.lock`
/// next to the log, because [`session_entries`] reads the sessions dir on every
/// scan and would wade through one lock file per session.
const LOCKS_DIR: &str = "locks";
/// A `msg` line starts with this. Matching the prefix beats parsing the log.
const MSG_PREFIX: &[u8] = br#"{"t":"msg""#;
/// The two thinking modes that are neither an effort level nor a token count.
/// `Display`, `parse_setting` and the provider's thinking picker all spell
/// them from here, so every surface offers exactly the strings the parser accepts.
pub const THINKING_OFF: &str = "off";
pub const THINKING_ADAPTIVE: &str = "adaptive";

/// Hands out the token that tags one append-only run of a message list.
/// Process wide, so two runs never pick the same number.
static EPOCH: AtomicU64 = AtomicU64::new(1);

pub fn next_epoch() -> u64 {
    EPOCH.fetch_add(1, Ordering::Relaxed)
}

#[derive(Debug, thiserror::Error)]
pub enum SessionError {
    #[error(transparent)]
    Storage(#[from] StorageError),
    #[error("incompatible session version {found} (expected {expected})")]
    VersionMismatch { found: u32, expected: u32 },
    #[error(
        "session log {newer} {found}; this build reads up to {latest}",
        newer = NEWER_LOG_FORMAT,
        latest = LOG_FORMAT_VERSION
    )]
    NewerLogFormat { found: u32 },
    #[error("session ID mismatch: log owns {log_id}, got {given_id}")]
    IdMismatch { log_id: MakiId, given_id: MakiId },
    #[error("{0}")]
    Invalid(String),
    #[error("session log {path} has header id {raw_id:?} that is not a valid id: {source}")]
    CorruptHeaderId {
        path: String,
        raw_id: String,
        source: MakiIdParseError,
    },
    #[error("session log {path} has no header record")]
    MissingHeader { path: String },
    #[error("session log diverged ({reason}); rewrite required")]
    LogDiverged { reason: &'static str },
    #[error("session {id} is open in another maki process")]
    Busy { id: MakiId },
    #[error("session {given_id} cannot be written while holding the claim on {claim_id}")]
    ClaimMismatch { claim_id: MakiId, given_id: MakiId },
}

impl SessionError {
    /// "Nothing was ever written here", as opposed to "something is there and
    /// this process could not read it". A caller that creates a session when
    /// the load fails has to tell the two apart, or it answers an unreadable
    /// session by overwriting it.
    pub fn is_not_found(&self) -> bool {
        matches!(self, Self::Storage(StorageError::NotFound(_)))
    }

    /// Another maki owns this session. Unlike other read failures, the caller
    /// must not answer this one by starting a new session: the transcript is
    /// fine, it just belongs to someone else, and moving on quietly would hide
    /// the conflict.
    pub fn is_busy(&self) -> bool {
        matches!(self, Self::Busy { .. })
    }
}

/// The right to write one session. Every write takes one and reads the id out
/// of it, so "which session may I replace" has exactly one answer.
///
/// Take it before reading the transcript, not just before writing. Two runs
/// that both read first would still take turns clobbering each other, and the
/// second would build a whole conversation on a stale copy. That is why
/// [`Session::claim_and_load`] and [`Session::claim_latest`] do both in one go.
///
/// Clones share one lock, released when the last clone drops. That is how a
/// snapshot queued for the writer thread keeps its session locked until it
/// lands, without the process ever claiming the same id twice.
///
/// The lock is `flock(2)` on unix and `LockFileEx` on windows, through `fs4`.
/// Both belong to the open file, not the process, so claiming twice in one
/// process conflicts just like two processes do. That is why holders clone
/// instead of claiming again, and why the tests need no second process. With
/// per-process `fcntl` locks those tests would pass without proving anything.
#[derive(Clone)]
pub struct SessionClaim(Arc<ClaimInner>);

struct ClaimInner {
    id: MakiId,
    /// Lets [`Drop`] check whether the id ever got a transcript.
    dir: PathBuf,
    /// `None` where the filesystem cannot lock (some NFS, 9p, a read-only state
    /// dir). Refusing to run there would break setups that work today, so the
    /// claim still gates every write but protects nothing.
    lock: Option<Lock>,
    origin: ClaimOrigin,
    /// Where [`SessionClaim::persist`] appends next. It lives on the claim
    /// because a cursor is only safe while nobody else can write the file. Kept
    /// past its claim, it could append to a file another process replaced.
    cursor: Mutex<Option<SessionLog>>,
}

/// Every write goes to [`jsonl_path`], so only an id an older maki wrote can
/// have a legacy-named transcript. A minted id never has one, and its last
/// claim can skip scanning the sessions dir for it.
enum ClaimOrigin {
    Fresh,
    Existing,
}

impl fmt::Debug for SessionClaim {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SessionClaim")
            .field("id", &self.0.id)
            .field("locked", &self.0.lock.is_some())
            .finish()
    }
}

impl SessionClaim {
    fn new(id: MakiId, dir: PathBuf, lock: Option<Lock>, origin: ClaimOrigin) -> Self {
        Self(Arc::new(ClaimInner {
            id,
            dir,
            lock,
            origin,
            cursor: Mutex::default(),
        }))
    }

    pub fn acquire(id: MakiId, dir: &StateDir) -> Result<Self, SessionError> {
        Self::acquire_in(id, &dir.ensure_subdir(SESSIONS_DIR)?)
    }

    /// Retries for a moment before calling the session busy. Claims are dropped
    /// and retaken all the time (a tab swaps sessions, a delete retakes what a
    /// closed tab let go), and a tool or MCP server caught between fork and
    /// exec still holds a copy of the fd we just closed. A real holder outlasts
    /// the retry, see [`Lock::acquire_retrying`].
    pub fn acquire_in(id: MakiId, dir: &Path) -> Result<Self, SessionError> {
        Self::from_lock(
            id,
            dir,
            Lock::acquire_retrying(&lock_path(dir, id)),
            ClaimOrigin::Existing,
        )
    }

    /// [`Self::acquire`] with the retry on the tokio timer instead of a
    /// sleeping thread.
    pub async fn acquire_async(id: MakiId, dir: &StateDir) -> Result<Self, SessionError> {
        let sessions_dir = dir.path().join(SESSIONS_DIR);
        tokio::fs::create_dir_all(&sessions_dir)
            .await
            .map_err(StorageError::from)?;
        let lock = Lock::acquire_retrying_async(lock_path(&sessions_dir, id)).await;
        Self::from_lock(id, &sessions_dir, lock, ClaimOrigin::Existing)
    }

    fn from_lock(
        id: MakiId,
        dir: &Path,
        lock: Result<Lock, LockError>,
        origin: ClaimOrigin,
    ) -> Result<Self, SessionError> {
        match lock {
            Ok(lock) => Ok(Self::new(id, dir.to_path_buf(), Some(lock), origin)),
            Err(LockError::Held { .. }) => Err(SessionError::Busy { id }),
            Err(LockError::Io { path, source }) => {
                warn!(
                    error = %source,
                    path = %path.display(),
                    session_id = %id,
                    "cannot lock session; concurrent writes to it are unprotected"
                );
                Ok(Self::new(id, dir.to_path_buf(), None, origin))
            }
        }
    }

    /// A claim on a newly minted id. Nobody else can hold an id nobody has seen,
    /// so this never fails.
    pub fn fresh(dir: &StateDir) -> Self {
        let id = MakiId::generate();
        let sessions_dir = dir.path().join(SESSIONS_DIR);
        let lock = Lock::acquire(&lock_path(&sessions_dir, id));
        Self::from_lock(id, &sessions_dir, lock, ClaimOrigin::Fresh).unwrap_or_else(|e| {
            warn!(error = %e, session_id = %id, "fresh session left unprotected");
            Self::new(id, sessions_dir, None, ClaimOrigin::Fresh)
        })
    }

    /// Whether a writer holds `id` right now. Unlike [`Self::acquire`] it
    /// never waits and never takes the claim, so a reader asking is never
    /// slowed down and never gets in a writer's way.
    pub fn is_held(id: MakiId, dir: &StateDir) -> bool {
        let path = lock_path(&dir.path().join(SESSIONS_DIR), id);
        matches!(Lock::acquire_shared(&path), Err(LockError::Held { .. }))
    }

    pub fn id(&self) -> MakiId {
        self.0.id
    }

    /// Writes `session` the cheapest sound way: an append while the cursor this
    /// claim keeps still describes the file, a full rewrite otherwise.
    pub fn persist<M, U, T>(&self, session: &Session<M, U, T>) -> Result<(), SessionError>
    where
        M: Serialize + DeserializeOwned,
        U: Serialize,
        T: Serialize,
    {
        let mut cursor = self.0.cursor.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(log) = cursor.as_mut() {
            // A failed append replaces the file back to the last full record,
            // so the cursor still fits. Keeping it saves a second full write,
            // the last thing a failing disk needs. Only divergence makes it
            // stale.
            match log.append(self, session) {
                Err(SessionError::LogDiverged { .. }) => {}
                appended => return appended,
            }
        }
        *cursor = None;
        *cursor = Some(SessionLog::rewrite_claimed(&self.0.dir, self, session)?);
        Ok(())
    }

    pub fn persist_flush_meta<M, U, T>(
        &self,
        session: &Session<M, U, T>,
    ) -> Result<(), SessionError>
    where
        M: Serialize + DeserializeOwned,
        U: Serialize,
        T: Serialize,
    {
        let mut cursor = self.0.cursor.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(log) = cursor.as_mut() {
            match log.append_inner(self, session, true) {
                Err(SessionError::LogDiverged { .. }) => {}
                appended => return appended,
            }
        }
        *cursor = None;
        *cursor = Some(SessionLog::rewrite_claimed(&self.0.dir, self, session)?);
        Ok(())
    }

    /// For writes that bypass [`Self::persist`], which leave the cursor
    /// pointing at a file that is gone.
    fn forget_cursor(&self) {
        *self.0.cursor.lock().unwrap_or_else(PoisonError::into_inner) = None;
    }

    /// The one check between a claim and a write.
    fn allows(&self, id: MakiId) -> Result<(), SessionError> {
        match self.0.id == id {
            true => Ok(()),
            false => Err(SessionError::ClaimMismatch {
                claim_id: self.0.id,
                given_id: id,
            }),
        }
    }
}

impl Drop for ClaimInner {
    /// Every run claims an id before it knows if a turn will happen, so a maki
    /// opened and quit leaves a lock file for an id with no session, and so
    /// does a delete. The last holder is the only one who knows nothing will
    /// write the id again, so it removes the file. Otherwise `locks/` grows by
    /// one file per session ever created.
    ///
    /// The flock is still held here, since fields drop after this body, so a
    /// process that opened the file before the unlink has to wait for us. It
    /// then locks a file nobody else can find. That is harmless, because only
    /// ids without a transcript get here and there is nothing to clobber.
    fn drop(&mut self) {
        if self.lock.is_some() && !self.has_transcript() {
            let _ = fs::remove_file(lock_path(&self.dir, self.id));
        }
    }
}

impl ClaimInner {
    fn has_transcript(&self) -> bool {
        match self.origin {
            ClaimOrigin::Fresh => jsonl_path(&self.dir, self.id).exists(),
            ClaimOrigin::Existing => locate_session_file(&self.dir, self.id).is_some(),
        }
    }
}

fn locks_dir(dir: &Path) -> PathBuf {
    dir.join(LOCKS_DIR)
}

fn lock_path(dir: &Path, id: MakiId) -> PathBuf {
    locks_dir(dir).join(id.to_string())
}

/// Per-model token breakdown entry. Mirrors the four usage counters tracked by
/// the active provider; kept storage-local to avoid a circular dependency on
/// `maki-providers`.
#[derive(Debug, Default, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct StoredTokenUsage {
    #[serde(default)]
    pub input: u64,
    #[serde(default)]
    pub output: u64,
    #[serde(default)]
    pub cache_creation: u64,
    #[serde(default)]
    pub cache_read: u64,
    /// What the turns billed, in USD. Prices move (some providers by the hour),
    /// so re-pricing these counters later would be fiction. `None` on unpriced
    /// models, and on entries written before we recorded it until the next load
    /// settles an estimate into them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost: Option<f64>,
    /// What the same turn would have billed at the provider's published list
    /// price, kept only for subsidised (flat-subscription) models. `None`
    /// on every ordinary turn, and on entries written before this field
    /// existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subsidised_list_cost: Option<f64>,
}

impl StoredTokenUsage {
    pub fn total_input(&self) -> u64 {
        self.input
            .saturating_add(self.cache_read)
            .saturating_add(self.cache_creation)
    }

    pub fn total(&self) -> u64 {
        self.total_input().saturating_add(self.output)
    }
}

impl std::ops::AddAssign for StoredTokenUsage {
    fn add_assign(&mut self, rhs: Self) {
        self.input = self.input.saturating_add(rhs.input);
        self.output = self.output.saturating_add(rhs.output);
        self.cache_creation = self.cache_creation.saturating_add(rhs.cache_creation);
        self.cache_read = self.cache_read.saturating_add(rhs.cache_read);
        add_cost(&mut self.cost, rhs.cost);
        add_cost(&mut self.subsidised_list_cost, rhs.subsidised_list_cost);
    }
}

/// The one way costs are summed, re-exported by `maki-providers` so every
/// running total agrees: `None` until the first priced turn shows up, and from
/// there it only grows.
pub fn add_cost(total: &mut Option<f64>, addend: Option<f64>) {
    if let Some(addend) = addend {
        *total = Some(total.unwrap_or_default() + addend);
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SessionMeta {
    #[serde(default)]
    pub mode: Option<StoredMode>,
    #[serde(default)]
    pub plan_path: Option<String>,
    /// The plan was shown for review. Older builds set it on the first write,
    /// and the name stays so their session files still load.
    #[serde(default)]
    pub plan_written: bool,
    #[serde(default)]
    pub session_rules: Vec<StoredRule>,
    #[serde(default)]
    pub context_size: u32,
    /// Per-session override of the model's own context window, in tokens.
    /// `None` means the catalog value for the spec applies.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_draft: Option<String>,
    /// The plugins that changed `input_draft`, `None` when none did. Enter
    /// weighs them before it runs the draft as a command or a shell line.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_draft_writers: Option<StoredWriters>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub queued_messages: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking: Option<StoredThinking>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub fast: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub workflow: bool,
    /// `None` when the user never set yolo for this session, which is what
    /// makes `--yolo` a property of the invocation rather than of the log.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub yolo: Option<bool>,
    /// Background tasks the model holds a receipt for and has not read the
    /// result of. Whatever is left here on resume died with the process that
    /// ran it, and the model is told so instead of waiting forever.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pending_background: Vec<String>,
}

/// Messages plus the token of the run they belong to. Comparing tokens tells
/// an append from a rewrite, with no need to diff the lists.
#[derive(Clone)]
pub struct HistorySnapshot<M> {
    pub epoch: u64,
    pub messages: Arc<Vec<M>>,
    /// The prefix the messages were sent under. They are only valid together,
    /// so every owner of a transcript saves both.
    pub frame: Option<Arc<StoredFrame>>,
    /// In memory only: a resumed process rebuilds it from `frame`.
    pub tools: Option<SessionTools>,
    /// What the user typed for the first message, when a layer's rewrite of
    /// it still holds it whole. The default title names the session after
    /// this instead of the context a layer wrapped around it. In memory only:
    /// the title it produced is what gets saved.
    pub title_source: Option<Arc<str>>,
}

/// The `tools` array the messages went out with, so a reader sending its own
/// request on top of them lands on the same cache prefix. Only on the model it
/// was fitted for: another has no cache to hit, and may 400 on deferred entries.
#[derive(Clone)]
pub struct SessionTools {
    pub model: String,
    pub wire: Arc<Value>,
}

impl<M> HistorySnapshot<M> {
    pub fn new(messages: Vec<M>) -> Self {
        Self {
            epoch: next_epoch(),
            messages: Arc::new(messages),
            frame: None,
            tools: None,
            title_source: None,
        }
    }
}

impl<M> Default for HistorySnapshot<M> {
    fn default() -> Self {
        Self::new(Vec::new())
    }
}

/// The conversation collections are private so every change goes through a
/// mutator that classifies itself: `revision` says "this needs writing",
/// `epoch` says "append cursors into the log are void". The other fields stay
/// public because the meta record is rewritten in full on every append, so
/// they hold no cursor to spoil. `cwd` and `model` are the exception: they
/// live in the header record, which only a rewrite touches, so changes must
/// go through their setters.
///
/// [`SessionMeta`] is the part the owner mirrors from its own live state and
/// hands over whole on every checkpoint. Whatever the session maintains itself
/// gets a field of its own instead, so a checkpoint never copies it out and
/// back in only to compare it against itself.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Session<M, U, T> {
    pub version: u32,
    pub id: MakiId,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub symbol: Option<String>,
    pub cwd: String,
    pub model: String,
    messages: Arc<Vec<M>>,
    pub token_usage: U,
    #[serde(default = "HashMap::new")]
    tool_outputs: HashMap<String, Arc<T>>,
    #[serde(default = "HashMap::new", skip_serializing_if = "HashMap::is_empty")]
    subagent_messages: HashMap<String, Arc<Vec<M>>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    subagents: Vec<StoredSubagent>,
    /// Per-model usage, keyed by the model `provider/id` spec so one id served
    /// by two providers stays two rows. Sessions written before spec keys kept
    /// bare ids in the meta record's `usage_by_model`; those rows are re-keyed
    /// when the session loads, so one key format is all anything ever reads.
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    usage_by_spec: HashMap<String, StoredTokenUsage>,
    #[serde(flatten)]
    pub meta: SessionMeta,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    frame: Option<Arc<StoredFrame>>,
    pub created_at: u64,
    pub updated_at: u64,
    /// Last time the transcript changed, unix seconds. Unlike `updated_at`,
    /// which every UI edit (a draft keystroke, a model swap, opening the tab)
    /// moves, this only answers "when did the user or the agent last say
    /// something", so a picker can show a date that focusing never rewrites.
    /// 0 only in a file written before the field existed; loading backfills it
    /// from `updated_at`, and a fresh session starts at `created_at`.
    #[serde(default)]
    pub last_message_at: u64,
    /// Bumped by every mutation, so a checkpoint knows if there is anything
    /// to write.
    #[serde(skip)]
    revision: u64,
    /// Bumped by every mutation except `meta`, so a checkpoint can tell a tool
    /// result, which has to reach disk now, from a keystroke in the draft,
    /// which can wait for the keystrokes behind it.
    #[serde(skip)]
    content_revision: u64,
    /// The append-only run `messages` belongs to, adopted from the producer's
    /// snapshot or minted fresh when this session rewrites them itself. Once
    /// it changes, every append cursor into the log is void.
    #[serde(skip, default = "next_epoch")]
    epoch: u64,
    /// Bumped when this session rewrites a collection in place (replaced
    /// messages, tool outputs or subagent histories). Kept apart from
    /// `epoch` so `set_history` adopting a producer's snapshot can never
    /// erase a locally minted void: cursor validity is the pair.
    #[serde(skip)]
    rewrites: u64,
    /// Why the next rewrite that drops turns would park the log. Set by the
    /// mutator that dropped messages, read when the archive is written, and
    /// never serialized: a loaded session has dropped nothing.
    #[serde(skip)]
    sealed_by: SealedBy,
}

#[derive(Serialize)]
pub struct SessionSummary {
    pub id: MakiId,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub symbol: Option<String>,
    pub cwd: String,
    pub updated_at: u64,
    /// See [`Session::last_message_at`]. 0 when the file predates the field.
    pub last_message_at: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum StoredEffect {
    Allow,
    Deny,
}

/// What the plugins that wrote a draft held, kept only as far as a reload
/// can vouch for it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum StoredWriters {
    /// Each of them could send a prompt, which takes `agent` and
    /// `session_write`, like the sender of a turn a rewind or a fork brought
    /// back.
    Agent,
    /// Their grants were lost, so they hold nothing. A value from a newer
    /// maki lands here too, so it costs the draft its writers and not the
    /// whole meta line.
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum StoredMode {
    Build,
    Plan,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredRule {
    pub tool: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
    pub effect: StoredEffect,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ThinkingParseError {
    #[error(
        "unknown thinking value {0:?} (use off, adaptive, minimal, low, medium, high, xhigh, max, or a token budget)"
    )]
    Unknown(String),
    #[error("thinking budget must be greater than zero")]
    BudgetZero,
}

/// Floor for every token budget sent to a provider; some APIs reject smaller values.
pub const MIN_THINKING_BUDGET: u32 = 1024;

/// Thinking effort level. Declaration order is intensity order: the `Ord`
/// derive and [`Effort::ALL`] rely on it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Effort {
    Minimal,
    Low,
    Medium,
    High,
    XHigh,
    Max,
}

impl Effort {
    pub const ALL: [Self; 6] = [
        Self::Minimal,
        Self::Low,
        Self::Medium,
        Self::High,
        Self::XHigh,
        Self::Max,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Minimal => "minimal",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::XHigh => "xhigh",
            Self::Max => "max",
        }
    }

    /// Percentage of the model's max thinking budget this level spends.
    pub const fn percent(self) -> u32 {
        match self {
            Self::Minimal => 10,
            Self::Low => 20,
            Self::Medium => 40,
            Self::High => 60,
            Self::XHigh => 80,
            Self::Max => 100,
        }
    }

    /// `percent` of `max`, clamped to `[MIN_THINKING_BUDGET, max]`.
    /// A `max` below the floor is raised to it.
    pub fn budget(self, max: u32) -> u32 {
        let max = max.max(MIN_THINKING_BUDGET);
        let tokens = (u64::from(max) * u64::from(self.percent()) / 100) as u32;
        tokens.clamp(MIN_THINKING_BUDGET, max)
    }

    /// Inverse of [`Self::budget`]: the lowest level whose percentage covers
    /// `n` tokens out of `max`. Budgets at or above `max` map to `Max`.
    pub fn from_budget(n: u32, max: u32) -> Self {
        let pct = u64::from(n).saturating_mul(100) / u64::from(max.max(1));
        Self::ALL
            .into_iter()
            .find(|e| u64::from(e.percent()) >= pct)
            .unwrap_or(Self::Max)
    }

    /// Nearest level a provider accepts: exact match keeps `self`, otherwise
    /// the closest lower supported level, otherwise the lowest supported.
    /// An empty `supported` list returns `self` unchanged (dynamic model
    /// listings may not declare supported efforts).
    pub fn snap(self, supported: &[Self]) -> Self {
        if supported.is_empty() || supported.contains(&self) {
            return self;
        }
        supported
            .iter()
            .rev()
            .find(|&&e| e < self)
            .copied()
            .unwrap_or(supported[0])
    }
}

impl fmt::Display for Effort {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for Effort {
    type Err = ThinkingParseError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::ALL
            .into_iter()
            .find(|e| e.as_str() == s)
            .ok_or_else(|| ThinkingParseError::Unknown(s.to_string()))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase", tag = "kind")]
pub enum StoredThinking {
    Off,
    Adaptive,
    Effort { level: Effort },
    Budget { tokens: u32 },
}

impl StoredThinking {
    /// The one string-to-thinking parser: `/thinking`, `always_thinking`
    /// config, and the Lua agent API all delegate here.
    pub fn parse_setting(input: &str) -> Result<Self, ThinkingParseError> {
        match input.trim() {
            THINKING_OFF => Ok(Self::Off),
            THINKING_ADAPTIVE => Ok(Self::Adaptive),
            other => {
                if let Ok(level) = other.parse::<Effort>() {
                    return Ok(Self::Effort { level });
                }
                match other.parse::<u32>() {
                    Ok(0) => Err(ThinkingParseError::BudgetZero),
                    Ok(n) => Ok(Self::Budget { tokens: n }),
                    Err(_) => Err(ThinkingParseError::Unknown(other.to_string())),
                }
            }
        }
    }
}

/// Inverse of [`StoredThinking::parse_setting`].
impl fmt::Display for StoredThinking {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Off => f.write_str(THINKING_OFF),
            Self::Adaptive => f.write_str(THINKING_ADAPTIVE),
            Self::Effort { level } => f.write_str(level.as_str()),
            Self::Budget { tokens } => write!(f, "{tokens}"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StoredSubagent {
    pub tool_use_id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Absent on subagents written before this was recorded, and the one flag
    /// that says whether `fast` below is the subagent's or just a default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking: Option<StoredThinking>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub fast: bool,
    /// The plugin that opened it, absent on a task a tool call spawned.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plugin: Option<Arc<str>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost: Option<f64>,
    /// Unix seconds. Absent on subagents written before they were recorded,
    /// and `ended_at` on one killed mid-run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_at: Option<u64>,
}

pub trait TitleSource {
    fn first_user_text(&self) -> Option<&str>;
}

/// A pasted code block bakes `\n` into a title and skews width-based padding
/// in single-line UI like the picker, so every title entry point calls this.
/// Titles reach terminals as they are (`maki session list`), and an imported
/// one may hold anything, so control characters split words too. An ESC or
/// BEL left in could write the clipboard (OSC 52) or fake a link.
pub fn normalize_title(title: &str) -> String {
    title
        .split(|c: char| c.is_whitespace() || c.is_control())
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

pub fn generate_title<M: TitleSource>(messages: &[M]) -> String {
    title_from(messages.iter().find_map(|m| m.first_user_text()))
}

fn title_from(text: Option<&str>) -> String {
    let Some(text) = text.map(str::trim).filter(|t| !t.is_empty()) else {
        return DEFAULT_TITLE.into();
    };
    let text = normalize_title(text);

    if text.len() <= MAX_TITLE_LEN {
        return text;
    }

    let boundary = text.floor_char_boundary(MAX_TITLE_LEN);
    let truncated = &text[..boundary];
    match truncated.rfind(' ') {
        Some(pos) if pos > MAX_TITLE_LEN / 2 => format!("{}…", &truncated[..pos]),
        _ => format!("{truncated}…"),
    }
}

// -- JSONL record types --

// `Meta` is the log's full-metadata record; boxing it would fight the
// `#[serde(flatten)]` on `meta` and buys nothing on a deserialize-only type.
#[allow(clippy::large_enum_variant)]
#[derive(Serialize, Deserialize)]
#[serde(tag = "t")]
enum LogRecord<M, U, T> {
    #[serde(rename = "header")]
    Header {
        v: u32,
        id: MakiId,
        model: String,
        cwd: String,
        created_at: u64,
    },
    #[serde(rename = "msg")]
    Msg { d: M },
    #[serde(rename = "out")]
    Out { id: String, d: T },
    #[serde(rename = "sub_msg")]
    SubMsg { sub: String, d: M },
    /// Written only when the frame changes. The last one wins on load.
    #[serde(rename = "frame")]
    Frame { d: Arc<StoredFrame> },
    #[serde(rename = "meta")]
    Meta {
        title: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        symbol: Option<String>,
        token_usage: U,
        updated_at: u64,
        /// See [`Session::last_message_at`]. 0 in a file written before the
        /// field existed.
        #[serde(default)]
        last_message_at: u64,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        subagents: Vec<StoredSubagent>,
        #[serde(default, skip_serializing_if = "HashMap::is_empty")]
        usage_by_spec: HashMap<String, StoredTokenUsage>,
        #[serde(default, skip_serializing)]
        usage_by_model: HashMap<String, StoredTokenUsage>,
        #[serde(flatten)]
        meta: Box<SessionMeta>,
    },
}

// -- SessionLog: append-only persistence --

pub struct SessionLog {
    session_id: MakiId,
    file: File,
    /// The live log's path, so a failed append can roll back through a rename
    /// instead of `set_len` on the file readers may already have mapped.
    path: PathBuf,
    /// The session's `(epoch, rewrites)` at the last write. Appending is
    /// sound only while both stay the same.
    saved_epoch: u64,
    saved_rewrites: u64,
    /// Length of the file after the last write. Anything else means someone
    /// truncated, deleted or wrote it, and an append would corrupt it.
    saved_len: u64,
    saved_msg_count: usize,
    appends: usize,
    saved_tool_ids: HashSet<String>,
    saved_sub_msg_counts: HashMap<String, usize>,
    /// Serialized trailing meta record; lets `append` persist meta-only
    /// changes (title, draft, updated_at) instead of dropping them.
    saved_meta: Vec<u8>,
    /// Structural meta at the last meta write, to tell a real change from a
    /// counter bump.
    saved_structural: StructuralMeta,
    /// Frame appends since the last meta record.
    appends_since_meta: usize,
    saved_frame: Option<Arc<StoredFrame>>,
}

/// The meta fields whose change must reach disk on the next append. Token
/// usage and timestamps are left out: they move every turn, and the last meta
/// record (or the next rewrite) carries them.
#[derive(Clone, PartialEq)]
struct StructuralMeta {
    title: String,
    symbol: Option<String>,
    subagents: Vec<StoredSubagent>,
    usage_by_model: HashMap<String, StoredTokenUsage>,
    meta: SessionMeta,
}

impl StructuralMeta {
    fn of<M, U, T>(session: &Session<M, U, T>) -> Self {
        Self {
            title: session.title.clone(),
            symbol: session.symbol.clone(),
            subagents: session.subagents.clone(),
            usage_by_model: session.usage_by_model.clone(),
            meta: session.meta.clone(),
        }
    }

    fn changed<M, U, T>(&self, session: &Session<M, U, T>) -> bool {
        self.title != session.title
            || self.symbol != session.symbol
            || self.subagents != session.subagents
            || self.usage_by_model != session.usage_by_model
            || self.meta != session.meta
    }
}

fn sub_msg_snapshot<M>(map: &HashMap<String, Arc<Vec<M>>>) -> HashMap<String, usize> {
    map.iter().map(|(k, v)| (k.clone(), v.len())).collect()
}

/// Compaction and rewind hand the log a message list without some turns it
/// holds, and writing that out would lose them. So the old file first gets a
/// second name under `archive/<id>/`, where it stays until the session is
/// deleted: the turns compaction drops are history too. Its own path is
/// untouched until the rename, so [`SessionLog::rewrite`] keeps its
/// crash-safety promise.
fn archive_if_dropping<M, U, T>(dir: &Path, session: &Session<M, U, T>)
where
    M: Serialize + DeserializeOwned,
{
    let path = jsonl_path(dir, session.id);
    if !log_holds_dropped_messages(&path, &session.messages) {
        return;
    }

    let archive_dir = dir.join(ARCHIVE_DIR).join(session.id.to_string());
    if let Err(e) = fs::create_dir_all(&archive_dir) {
        warn!(error = %e, session_id = %session.id, "cannot create session archive dir");
        return;
    }
    let next = next_archive_seq(&archive_dir);
    let archive_path = archive_dir.join(format!("{next}.jsonl"));
    if let Err(e) = link_archive(&path, &archive_path) {
        warn!(
            error = %e,
            session_id = %session.id,
            "cannot archive session log before dropping rewrite"
        );
        return;
    }
    // The live log is about to be renamed away. If the archive's directory
    // entry is not durable by then, a crash frees the only inode holding the
    // dropped turns, which is the loss this whole function exists to prevent.
    crate::sync_parent_dir(&archive_path);
    write_archive_meta(&archive_path, session.sealed_by, session.updated_at);
    prune_archives(&archive_dir);
    info!(
        session_id = %session.id,
        new_msgs = session.messages.len(),
        sealed_by = session.sealed_by.as_str(),
        archive = %archive_path.display(),
        "archived session log before dropping rewrite"
    );
}

/// Whether `next` lacks messages `prev` holds: it is shorter, or its head
/// changed, which is where compaction puts its summary. The summary plus the
/// kept tail can be as long as the turns it replaced, so the count alone
/// misses it. Edits further in, like thinking unbound by a new frame, drop
/// nothing.
fn drops_messages<M: PartialEq>(prev: &[M], next: &[M]) -> bool {
    next.len() < prev.len() || prev.first().is_some_and(|head| next.first() != Some(head))
}

/// The message half of a [`LogRecord::Msg`] line, so reading one needs no
/// `U` or `T`.
#[derive(Deserialize)]
struct MsgLine<M> {
    d: M,
}

/// [`drops_messages`] with the log on disk as `prev`, which matters when
/// writes were coalesced or the file came from another run. A longer log stops
/// the scan at the first line past `next`. A growing one still walks to EOF
/// once per rewrite, so it reads into one reused byte buffer instead of a
/// `String` per line, which used to show up next to the write itself. A
/// missing or unreadable file answers no: nobody should lose a save because
/// the old file would not read.
fn log_holds_dropped_messages<M>(path: &Path, next: &[M]) -> bool
where
    M: Serialize + DeserializeOwned,
{
    let Ok(file) = fs::File::open(path) else {
        return false;
    };
    let mut reader = BufReader::new(file);
    let mut line = Vec::new();
    let mut count = 0;
    loop {
        line.clear();
        match reader.read_until(b'\n', &mut line) {
            Ok(0) | Err(_) => return false,
            Ok(_) => {}
        }
        if !line.starts_with(MSG_PREFIX) {
            continue;
        }
        count += 1;
        if count > next.len() || (count == 1 && head_changed(&line, &next[0])) {
            return true;
        }
    }
}

/// Every headless process starts with a rewrite, so a wrong yes here would
/// copy the whole log into the archive on each run. That is why the old head is read
/// and written again the way this build writes it: a head an older build
/// wrote in another shape is still the same head. A head this build cannot
/// read gives no verdict and leaves it to the count.
fn head_changed<M>(line: &[u8], next_head: &M) -> bool
where
    M: Serialize + DeserializeOwned,
{
    let Ok(MsgLine { d: head }) = serde_json::from_slice::<MsgLine<M>>(line) else {
        return false;
    };
    serde_json::to_vec(&head).ok() != serde_json::to_vec(next_head).ok()
}

/// The archive is a second name for the log's current inode. The rewrite
/// renames a fresh file over the path, so the old bytes stay whole under the
/// new name and not one of them is copied. Filesystems with no links (FAT32 on
/// a stick) fall back to a plain copy.
fn link_archive(from: &Path, to: &Path) -> Result<(), std::io::Error> {
    if fs::hard_link(from, to).is_err() {
        // `create_new` first: the name is only free if the seq scan saw every
        // archive, and `fs::copy` would truncate the one it collided with.
        OpenOptions::new().write(true).create_new(true).open(to)?;
        fs::copy(from, to).inspect_err(|_| {
            let _ = fs::remove_file(to);
        })?;
    }
    Ok(())
}

/// The next `<seq>.jsonl`, counting up from the newest name already there. A
/// number cannot step back the way a clock does after an NTP fix or a suspend,
/// so the order is always the truth. The mtime says when.
fn next_archive_seq(archive_dir: &Path) -> u64 {
    let Ok(entries) = fs::read_dir(archive_dir) else {
        return 1;
    };
    let newest = entries.flatten().filter_map(|entry| {
        let path = entry.path();
        if !is_jsonl(&path) {
            return None;
        }
        path.file_stem()?.to_str()?.parse::<u64>().ok()
    });
    newest.max().map_or(1, |seq| seq + 1)
}

/// What sealed a window: the rewrite that parked its log under
/// `archive/<id>/`. Recorded beside the file, because the archive is the old
/// log and cannot say why it was replaced.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SealedBy {
    /// The turns were summarized away.
    Compaction,
    /// The turns were cut off.
    Rewind,
    /// Written before this build recorded the reason, or replaced by a path
    /// that did not drop messages.
    #[default]
    #[serde(other)]
    Unknown,
}

impl SealedBy {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Unknown => "unknown",
            Self::Compaction => "compaction",
            Self::Rewind => "rewind",
        }
    }
}

/// An archived window without its messages, so listing windows never parses
/// a transcript.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ArchiveWindow {
    pub seq: u64,
    pub sealed_at: u64,
    pub sealed_by: SealedBy,
}

/// What sealed an archive, written next to it as `<seq>.meta`.
#[derive(Serialize, Deserialize)]
struct ArchiveMeta {
    #[serde(default)]
    sealed_by: SealedBy,
    #[serde(default)]
    sealed_at: u64,
}

/// The session's archived windows, oldest first.
fn archives_oldest_first(archive_dir: &Path) -> Vec<ArchiveWindow> {
    let Ok(entries) = fs::read_dir(archive_dir) else {
        return Vec::new();
    };
    let mut windows: Vec<ArchiveWindow> = entries
        .flatten()
        .filter_map(|entry| {
            let path = entry.path();
            if !is_jsonl(&path) {
                return None;
            }
            let meta = read_archive_meta(&path);
            Some(ArchiveWindow {
                seq: path.file_stem()?.to_str()?.parse().ok()?,
                sealed_at: meta.sealed_at,
                sealed_by: meta.sealed_by,
            })
        })
        .collect();
    windows.sort_unstable_by_key(|window| window.seq);
    windows
}

fn archive_meta_path(archive: &Path) -> PathBuf {
    archive.with_extension(ARCHIVE_META_EXT)
}

/// An archive written before the sidecar existed answers `Unknown` and the
/// time its file was last written, which is the closest thing to a seal time
/// it still holds.
fn read_archive_meta(archive: &Path) -> ArchiveMeta {
    let path = archive_meta_path(archive);
    let fallback_meta = || ArchiveMeta {
        sealed_by: SealedBy::Unknown,
        sealed_at: file_signature(archive).map_or(0, |(_, mtime_ms)| mtime_ms / 1000),
    };
    let file = match File::open(&path) {
        Ok(f) => f,
        Err(_) => return fallback_meta(),
    };
    let mapped = unsafe { memmap2::Mmap::map(&file) }.ok();
    let fallback;
    let bytes: &[u8] = match mapped.as_ref() {
        Some(m) => m.as_ref(),
        None => {
            fallback = match fs::read(&path) {
                Ok(b) => b,
                Err(_) => return fallback_meta(),
            };
            &fallback
        }
    };
    serde_json::from_slice(bytes).unwrap_or_else(|_| fallback_meta())
}

fn write_archive_meta(archive: &Path, sealed_by: SealedBy, sealed_at: u64) {
    let meta = ArchiveMeta {
        sealed_by,
        sealed_at,
    };
    let path = archive_meta_path(archive);
    let written = serde_json::to_vec(&meta)
        .map_err(StorageError::from)
        .and_then(|data| atomic_write(&path, &data));
    match written {
        Ok(()) => crate::sync_parent_dir(&path),
        Err(e) => warn!(
            error = %e,
            archive = %archive.display(),
            "cannot record what sealed a session archive"
        ),
    }
}

/// Keep the newest [`MAX_ARCHIVES_PER_SESSION`] archives of one session under
/// [`MAX_ARCHIVE_BYTES_PER_SESSION`], and drop `<seq>.meta` sidecars without
/// their log. Called once a new archive lands, so retention costs one
/// directory scan per archive, never per rewrite. A sidecar of a pruned log
/// goes with it. The newest archive always stays: it holds the turns the
/// live session no longer has.
fn prune_archives(archive_dir: &Path) {
    let Ok(entries) = fs::read_dir(archive_dir) else {
        return;
    };
    // (seq, bytes), oldest first.
    let mut archives: Vec<(u64, u64)> = Vec::new();
    let mut metas: Vec<u64> = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(seq) = path
            .file_stem()
            .and_then(|stem| stem.to_str())
            .and_then(|stem| stem.parse().ok())
        else {
            continue;
        };
        if is_jsonl(&path) {
            let bytes = entry.metadata().map(|m| m.len()).unwrap_or(0);
            archives.push((seq, bytes));
        } else if path.extension().is_some_and(|e| e == ARCHIVE_META_EXT) {
            metas.push(seq);
        }
    }
    archives.sort_unstable_by_key(|(seq, _)| *seq);
    // Count cap, then byte cap: both only ever drop from the oldest end.
    let mut keep_from = archives.len().saturating_sub(MAX_ARCHIVES_PER_SESSION);
    let mut total: u64 = archives[keep_from..].iter().map(|(_, bytes)| bytes).sum();
    while keep_from + 1 < archives.len() && total > MAX_ARCHIVE_BYTES_PER_SESSION {
        total -= archives[keep_from].1;
        keep_from += 1;
    }
    for (seq, _) in &archives[..keep_from] {
        for path in [
            archive_dir.join(format!("{seq}.jsonl")),
            archive_dir.join(format!("{seq}.{ARCHIVE_META_EXT}")),
        ] {
            if let Err(e) = fs::remove_file(&path)
                && e.kind() != ErrorKind::NotFound
            {
                warn!(error = %e, archive = %path.display(), "cannot prune an old session archive");
            }
        }
    }
    let kept: HashSet<u64> = archives[keep_from..].iter().map(|(seq, _)| *seq).collect();
    for seq in &metas {
        if kept.contains(seq) {
            continue;
        }
        let path = archive_dir.join(format!("{seq}.{ARCHIVE_META_EXT}"));
        if let Err(e) = fs::remove_file(&path)
            && e.kind() != ErrorKind::NotFound
        {
            warn!(error = %e, archive = %path.display(), "cannot prune an orphan archive meta");
        }
    }
}

impl SessionLog {
    /// Starts the file over: writes the whole log through a rename, so a crash
    /// mid-write leaves the old one intact, then claims the cwd index and
    /// sweeps pre-jsonl leftovers. A rewrite that drops messages (compaction,
    /// rewind) parks the previous file under `archive/<id>/` first, and the
    /// archives go only when the session is deleted. The only
    /// way to get a usable cursor onto a file this process did not write: a
    /// cursor read back from disk describes the session that was loaded, never
    /// the live one.
    ///
    /// Drops the claim's own cursor, since its file is the one renamed over.
    pub fn rewrite<M, U, T>(
        dir: &Path,
        claim: &SessionClaim,
        session: &Session<M, U, T>,
    ) -> Result<Self, SessionError>
    where
        M: Serialize + DeserializeOwned,
        U: Serialize,
        T: Serialize,
    {
        claim.forget_cursor();
        Self::rewrite_claimed(dir, claim, session)
    }

    /// [`Self::rewrite`] for [`SessionClaim::persist`], which holds the cursor
    /// it is about to replace.
    fn rewrite_claimed<M, U, T>(
        dir: &Path,
        claim: &SessionClaim,
        session: &Session<M, U, T>,
    ) -> Result<Self, SessionError>
    where
        M: Serialize + DeserializeOwned,
        U: Serialize,
        T: Serialize,
    {
        claim.allows(session.id)?;
        let log = Self::write_canonical(dir, session)?;
        update_cwd_index(dir, &session.cwd, session.id)?;
        Ok(log)
    }

    /// [`Self::rewrite`] without claiming the cwd index: migrating a legacy
    /// file on load must not make that session the cwd's latest. Private, so a
    /// claim is the only way in.
    fn write_canonical<M, U, T>(
        dir: &Path,
        session: &Session<M, U, T>,
    ) -> Result<Self, SessionError>
    where
        M: Serialize + DeserializeOwned,
        U: Serialize,
        T: Serialize,
    {
        fs::create_dir_all(dir).map_err(StorageError::from)?;
        let path = jsonl_path(dir, session.id);
        let tmp = path.with_extension("jsonl.tmp");

        let mut tmp_file = File::create(&tmp).map_err(StorageError::from)?;
        write_full_session(&mut tmp_file, session)?;
        tmp_file.sync_data().map_err(StorageError::from)?;
        // Last thing before the rename: only a write that lands may archive
        // the log it replaces.
        archive_if_dropping(dir, session);
        fs::rename(&tmp, &path).map_err(StorageError::from)?;
        crate::sync_parent_dir(&path);

        if let Err(e) = remove_legacy_files(dir, session.id) {
            warn!(error = %e, "legacy session files remain after rewrite");
        }
        let file = OpenOptions::new()
            .append(true)
            .open(&path)
            .map_err(StorageError::from)?;
        Ok(Self::cursor_from(session, path.clone(), file))
    }

    /// A failed append can leave partial bytes. Rolling them back with
    /// `File::set_len` truncates the live log in place, which is a SIGBUS for
    /// any reader already mapping it (sessions are read through `mmap`, so
    /// clean pages vanish under an open mapping). Land a new inode holding the
    /// last good prefix instead: the old one stays whole for readers.
    fn roll_back_to_last_record(&mut self) -> Result<(), SessionError> {
        // Nothing past the cursor: the write failed before it landed, or the
        // file is already as short as the cursor believes.
        let current_len = self.file.metadata().map(|m| m.len()).unwrap_or_default();
        if current_len <= self.saved_len {
            return Ok(());
        }

        let tmp = self.path.with_extension("jsonl.rollback");
        let source = File::open(&self.path).map_err(StorageError::from)?;
        let rollback = (|| -> Result<u64, StorageError> {
            let mut out = File::create(&tmp).map_err(StorageError::from)?;
            let copied = std::io::copy(&mut source.take(self.saved_len), &mut out)?;
            if copied != self.saved_len {
                return Err(StorageError::Io(std::io::Error::other(
                    "session log shortened before its failed append could roll back",
                )));
            }
            out.sync_data().map_err(StorageError::from)?;
            Ok(copied)
        })();
        if let Err(e) = rollback {
            let _ = fs::remove_file(&tmp);
            return Err(e.into());
        }

        if let Err(e) = fs::rename(&tmp, &self.path) {
            let _ = fs::remove_file(&tmp);
            return Err(StorageError::from(e).into());
        }
        crate::sync_parent_dir(&self.path);
        self.file = OpenOptions::new()
            .append(true)
            .open(&self.path)
            .map_err(StorageError::from)?;
        Ok(())
    }

    pub fn session_id(&self) -> MakiId {
        self.session_id
    }

    /// The claim looks redundant, since a log only comes from [`Self::rewrite`],
    /// which took one. It is here so a log kept after its claim was dropped
    /// cannot append.
    pub fn append<M, U, T>(
        &mut self,
        claim: &SessionClaim,
        session: &Session<M, U, T>,
    ) -> Result<(), SessionError>
    where
        M: Serialize,
        U: Serialize,
        T: Serialize,
    {
        self.append_inner(claim, session, false)
    }

    /// [`Self::append`] with the meta record forced out alongside any frames.
    /// Turn boundaries call this: the throttle may lag counters between
    /// intra-turn checkpoints, but a settled turn's token usage must reach
    /// disk, or the picker, export and resume all read a stale bill.
    fn append_inner<M, U, T>(
        &mut self,
        claim: &SessionClaim,
        session: &Session<M, U, T>,
        force_meta: bool,
    ) -> Result<(), SessionError>
    where
        M: Serialize,
        U: Serialize,
        T: Serialize,
    {
        claim.allows(session.id)?;
        self.require_same_id(session)?;
        self.ensure_appendable(session)?;

        let mut buf = Vec::new();
        let mut new_msg_count = self.saved_msg_count;
        let mut new_tool_ids = Vec::new();

        for msg in &session.messages[self.saved_msg_count..] {
            append_record(&mut buf, &LogRecord::<&M, &U, &T>::Msg { d: msg })?;
            new_msg_count += 1;
        }

        for (id, output) in &session.tool_outputs {
            if !self.saved_tool_ids.contains(id) {
                append_record(
                    &mut buf,
                    &LogRecord::<&M, &U, &T>::Out {
                        id: id.clone(),
                        d: output,
                    },
                )?;
                new_tool_ids.push(id.clone());
            }
        }

        let mut new_sub_counts: Vec<(String, usize)> = Vec::new();
        for (sub_id, msgs) in &session.subagent_messages {
            let saved = self.saved_sub_msg_counts.get(sub_id).copied().unwrap_or(0);
            for msg in &msgs[saved..] {
                append_record(
                    &mut buf,
                    &LogRecord::<&M, &U, &T>::SubMsg {
                        sub: sub_id.clone(),
                        d: msg,
                    },
                )?;
            }
            if msgs.len() > saved {
                new_sub_counts.push((sub_id.clone(), msgs.len()));
            }
        }

        let frame_changed = session.frame != self.saved_frame;
        if frame_changed && let Some(frame) = &session.frame {
            append_frame::<M, U, T>(&mut buf, frame)?;
        }

        let frames_written = !buf.is_empty();
        let structural_changed = StructuralMeta::changed(&self.saved_structural, session);
        let mut meta_bytes: Option<Vec<u8>> = if !frames_written {
            Some(meta_record(session)?)
        } else {
            None
        };
        let write_meta = force_meta
            || if frames_written {
                structural_changed || self.appends_since_meta >= META_EVERY_APPENDS
            } else {
                meta_bytes.as_ref().unwrap() != &self.saved_meta
            };
        if !frames_written && !write_meta {
            return Ok(());
        }
        let (meta_to_save, structural_to_save) = if write_meta {
            let m = match meta_bytes.take() {
                Some(m) => m,
                None => meta_record(session)?,
            };
            let s = StructuralMeta::of(session);
            buf.extend_from_slice(&m);
            (Some(m), Some(s))
        } else {
            (None, None)
        };

        if let Err(e) = self
            .file
            .write_all(&buf)
            .and_then(|()| self.file.sync_data())
        {
            // A failed write can leave partial bytes; roll back to the last
            // record boundary so the file matches the unadvanced cursors and
            // a retry appends cleanly instead of duplicating records. The
            // rollback replaces the file rather than shrinking it in place:
            // a reader may hold a mapping of these bytes.
            let _ = self.roll_back_to_last_record();
            return Err(StorageError::from(e).into());
        }

        self.saved_len += buf.len() as u64;
        self.appends += 1;
        self.saved_msg_count = new_msg_count;
        self.saved_tool_ids.extend(new_tool_ids);
        for (sub_id, count) in new_sub_counts {
            self.saved_sub_msg_counts.insert(sub_id, count);
        }
        if write_meta {
            if let Some(m) = meta_to_save { self.saved_meta = m; }
            if let Some(s) = structural_to_save { self.saved_structural = s; }
            self.appends_since_meta = 0;
        } else if frames_written {
            self.appends_since_meta += 1;
        }
        if frame_changed {
            self.saved_frame = session.frame.clone();
        }

        Ok(())
    }

    fn cursor_from<M, U, T>(session: &Session<M, U, T>, path: PathBuf, file: File) -> Self
    where
        M: Serialize,
        U: Serialize,
        T: Serialize,
    {
        let saved_len = file.metadata().map(|m| m.len()).unwrap_or_default();
        Self {
            session_id: session.id,
            file,
            path,
            saved_epoch: session.epoch,
            saved_rewrites: session.rewrites,
            saved_len,
            saved_msg_count: session.messages.len(),
            appends: 0,
            saved_tool_ids: session.tool_outputs.keys().cloned().collect(),
            saved_sub_msg_counts: sub_msg_snapshot(&session.subagent_messages),
            saved_meta: meta_record(session).unwrap_or_default(),
            saved_structural: StructuralMeta::of(session),
            appends_since_meta: 0,
            saved_frame: session.frame.clone(),
        }
    }

    fn require_same_id<M, U, T>(&self, session: &Session<M, U, T>) -> Result<(), SessionError> {
        if session.id != self.session_id {
            return Err(SessionError::IdMismatch {
                log_id: self.session_id,
                given_id: session.id,
            });
        }
        Ok(())
    }

    /// Ok only while every cursor still describes the file, which is what makes
    /// `saved_len` the file length and the rest of the cursors its content, and
    /// while appending is still cheaper than starting the file over.
    fn ensure_appendable<M, U, T>(&self, session: &Session<M, U, T>) -> Result<(), SessionError> {
        let reason = if session.epoch != self.saved_epoch || session.rewrites != self.saved_rewrites
        {
            EPOCH_CHANGED
        } else if self.file.metadata().map_err(StorageError::from)?.len() != self.saved_len {
            FILE_CHANGED_UNDERNEATH
        } else if self.appends >= MAX_APPENDS {
            LOG_BLOATED
        } else if session.frame.is_none() && self.saved_frame.is_some() {
            FRAME_DROPPED
        } else if self.cursor_ahead(session) {
            // Nothing shrinks a session without minting a new epoch, so this
            // should never fire. It stays because the slices in `append` would
            // panic instead of corrupting if it ever does.
            CURSOR_AHEAD
        } else {
            return Ok(());
        };
        Err(SessionError::LogDiverged { reason })
    }

    fn cursor_ahead<M, U, T>(&self, session: &Session<M, U, T>) -> bool {
        self.saved_msg_count > session.messages.len()
            || self
                .saved_tool_ids
                .iter()
                .any(|id| !session.tool_outputs.contains_key(id))
            || self.saved_sub_msg_counts.iter().any(|(sub, &count)| {
                session
                    .subagent_messages
                    .get(sub)
                    .is_none_or(|msgs| count > msgs.len())
            })
    }
}

fn append_frame<M, U, T>(buf: &mut impl Write, frame: &Arc<StoredFrame>) -> Result<(), SessionError>
where
    M: Serialize,
    U: Serialize,
    T: Serialize,
{
    append_record(
        buf,
        &LogRecord::<&M, &U, &T>::Frame {
            d: Arc::clone(frame),
        },
    )
}

fn meta_record<M, U, T>(session: &Session<M, U, T>) -> Result<Vec<u8>, SessionError>
where
    M: Serialize,
    U: Serialize,
    T: Serialize,
{
    let mut buf = Vec::new();
    append_record(
        &mut buf,
        &LogRecord::<&M, &U, &T>::Meta {
            title: session.title.clone(),
            symbol: session.symbol.clone(),
            token_usage: &session.token_usage,
            updated_at: session.updated_at,
            last_message_at: session.last_message_at,
            subagents: session.subagents.clone(),
            usage_by_spec: session.usage_by_spec.clone(),
            usage_by_model: HashMap::new(),
            meta: Box::new(session.meta.clone()),
        },
    )?;
    Ok(buf)
}

fn write_full_session<M, U, T>(
    file: &mut File,
    session: &Session<M, U, T>,
) -> Result<(), SessionError>
where
    M: Serialize,
    U: Serialize,
    T: Serialize,
{
    // Stream through a fixed buffer instead of one session-sized Vec.
    let mut out = BufWriter::new(&*file);
    append_record(
        &mut out,
        &LogRecord::<&M, &U, &T>::Header {
            v: LOG_FORMAT_VERSION,
            id: session.id,
            model: session.model.clone(),
            cwd: session.cwd.clone(),
            created_at: session.created_at,
        },
    )?;
    for msg in session.messages.iter() {
        append_record(&mut out, &LogRecord::<&M, &U, &T>::Msg { d: msg })?;
    }
    for (id, output) in &session.tool_outputs {
        append_record(
            &mut out,
            &LogRecord::<&M, &U, &T>::Out {
                id: id.clone(),
                d: output,
            },
        )?;
    }
    for (sub_id, msgs) in &session.subagent_messages {
        for msg in msgs.iter() {
            append_record(
                &mut out,
                &LogRecord::<&M, &U, &T>::SubMsg {
                    sub: sub_id.clone(),
                    d: msg,
                },
            )?;
        }
    }
    if let Some(frame) = &session.frame {
        append_frame::<M, U, T>(&mut out, frame)?;
    }
    out.write_all(&meta_record(session)?)
        .map_err(StorageError::from)?;
    out.flush().map_err(StorageError::from)?;
    Ok(())
}

fn append_record<W: Write>(buf: &mut W, record: &impl Serialize) -> Result<(), SessionError> {
    serde_json::to_writer(&mut *buf, record).map_err(StorageError::from)?;
    buf.write_all(b"\n").map_err(StorageError::from)?;
    Ok(())
}

/// Tag-only probe used to classify a line that failed the strict `LogRecord`
/// parse: distinguishes a header with a bad id from a genuinely unknown record.
#[derive(Deserialize)]
#[serde(tag = "t", rename_all = "lowercase")]
enum RawTag {
    Header {
        id: String,
    },
    #[serde(other)]
    Other,
}

/// A newer log is refused whole rather than read record by record: the
/// records this build cannot parse would be skipped, and its next rewrite
/// would make that loss permanent.
fn check_log_format(v: u32) -> Result<(), SessionError> {
    if v > LOG_FORMAT_VERSION {
        return Err(SessionError::NewerLogFormat { found: v });
    }
    if v < OLDEST_LOG_FORMAT_VERSION {
        return Err(SessionError::VersionMismatch {
            found: v,
            expected: LOG_FORMAT_VERSION,
        });
    }
    Ok(())
}

/// Rows written before spec keys used to sit next to their `provider/id`
/// twin and split one model's spend across two rows. The old field name is
/// the format marker - every key in it predates spec keys, even when the
/// model id itself contains a slash - so each one gains the session's own
/// provider, the same assumption the per-model cost always made. A spec with
/// no provider half keeps the rows verbatim rather than misattributing them.
fn rekey_bare_usage(
    model: &str,
    spec_rows: &mut HashMap<String, StoredTokenUsage>,
    bare_rows: HashMap<String, StoredTokenUsage>,
) {
    let Some((provider, _)) = model.split_once('/') else {
        spec_rows.extend(bare_rows);
        return;
    };
    for (id, usage) in bare_rows {
        *spec_rows.entry(format!("{provider}/{id}")).or_default() += usage;
    }
}

#[allow(dead_code)] // kept for in-crate callers/tests; load path uses load_jsonl_reader
fn load_jsonl<M, U, T>(data: &[u8], display_path: &str) -> Result<Session<M, U, T>, SessionError>
where
    M: DeserializeOwned,
    U: DeserializeOwned + Default,
    T: DeserializeOwned,
{
    load_jsonl_reader(data, display_path)
}

fn load_jsonl_reader<M, U, T, R>(
    mut reader: R,
    display_path: &str,
) -> Result<Session<M, U, T>, SessionError>
where
    M: DeserializeOwned,
    U: DeserializeOwned + Default,
    T: DeserializeOwned,
    R: BufRead,
{
    let mut line_count = 0usize;

    let mut id: Option<MakiId> = None;
    let mut model = String::new();
    let mut cwd = String::new();
    let mut created_at = 0u64;
    let mut messages: Vec<M> = Vec::new();
    let mut tool_outputs = HashMap::new();
    let mut subagent_messages: HashMap<String, Vec<M>> = HashMap::new();
    let mut title = DEFAULT_TITLE.to_string();
    let mut symbol: Option<String> = None;
    let mut token_usage = U::default();
    let mut updated_at = 0u64;
    let mut last_message_at = 0u64;
    let mut subagents = Vec::new();
    let mut usage_by_spec = HashMap::new();
    let mut usage_by_model = HashMap::new();
    let mut meta = SessionMeta::default();
    let mut frame = None;
    let mut got_header = false;
    let mut line = Vec::new();

    loop {
        line.clear();
        let n = reader
            .read_until(b'\n', &mut line)
            .map_err(StorageError::from)?;
        if n == 0 {
            break;
        }
        line_count += 1;
        if line.last() == Some(&b'\n') {
            line.pop();
            if line.last() == Some(&b'\r') {
                line.pop();
            }
        }
        if line.is_empty() {
            continue;
        }
        let record: LogRecord<M, U, T> = match serde_json::from_slice(&line) {
            Ok(r) => r,
            Err(e) => {
                if !got_header
                    && let Ok(RawTag::Header { id: raw_id }) = serde_json::from_slice(&line)
                    && let Err(source) = raw_id.parse::<MakiId>()
                {
                    return Err(SessionError::CorruptHeaderId {
                        path: display_path.to_string(),
                        raw_id,
                        source,
                    });
                }
                warn!(
                    path = display_path,
                    error = %e,
                    line = line_count,
                    "skipping unrecognized JSONL record",
                );
                continue;
            }
        };
        match record {
            LogRecord::Header {
                v,
                id: h_id,
                model: h_model,
                cwd: h_cwd,
                created_at: h_created,
            } => {
                check_log_format(v)?;
                id = Some(h_id);
                model = h_model;
                cwd = h_cwd;
                created_at = h_created;
                got_header = true;
            }
            LogRecord::Msg { d } => messages.push(d),
            LogRecord::Out { id: out_id, d } => {
                tool_outputs.insert(out_id, Arc::new(d));
            }
            LogRecord::SubMsg { sub, d } => {
                subagent_messages.entry(sub).or_default().push(d);
            }
            LogRecord::Frame { d } => frame = Some(d),
            LogRecord::Meta {
                title: m_title,
                symbol: m_symbol,
                token_usage: m_usage,
                updated_at: m_updated,
                last_message_at: m_last_message_at,
                subagents: m_subagents,
                usage_by_spec: m_usage_by_spec,
                usage_by_model: m_usage_by_model,
                meta: m_meta,
            } => {
                title = m_title;
                symbol = m_symbol;
                token_usage = m_usage;
                updated_at = m_updated;
                last_message_at = m_last_message_at;
                subagents = m_subagents;
                usage_by_spec = m_usage_by_spec;
                usage_by_model = m_usage_by_model;
                meta = *m_meta;
            }
        }
        // A huge record must not pin a huge buffer for the rest of the scan.
        if line.capacity() > 256 * 1024 {
            line.shrink_to(64 * 1024);
        }
    }

    // Not `NotFound`: the file is there and this is the user's only copy of
    // whatever is in it. A caller that creates a session when nothing was ever
    // written must not take this for an empty slot.
    let id = id.ok_or_else(|| SessionError::MissingHeader {
        path: display_path.to_string(),
    })?;

    rekey_bare_usage(&model, &mut usage_by_spec, usage_by_model);
    messages.shrink_to_fit();
    tool_outputs.shrink_to_fit();
    subagent_messages.shrink_to_fit();
    subagents.shrink_to_fit();
    meta.session_rules.shrink_to_fit();
    meta.pending_background.shrink_to_fit();
    meta.queued_messages.shrink_to_fit();

    Ok(Session {
        version: SESSION_VERSION,
        id,
        title,
        symbol,
        cwd,
        model,
        messages: Arc::new(messages),
        token_usage,
        tool_outputs,
        subagent_messages: subagent_messages
            .into_iter()
            .map(|(id, msgs)| (id, Arc::new(msgs)))
            .collect(),
        subagents,
        usage_by_spec,
        meta,
        frame,
        created_at,
        updated_at,
        // A file written before the field existed has no answer of its own.
        // Its last write is the closest thing to one, and freezing it here
        // keeps a later UI edit (a draft, a model swap, opening the tab)
        // from moving the date the picker shows.
        last_message_at: if last_message_at == 0 {
            updated_at
        } else {
            last_message_at
        },
        revision: 0,
        content_revision: 0,
        epoch: next_epoch(),
        rewrites: 0,
        sealed_by: SealedBy::Unknown,
    })
}

// -- CWD index --

fn load_cwd_index(dir: &Path) -> HashMap<String, String> {
    let path = dir.join(CWD_INDEX_FILE);
    let file = match File::open(&path) {
        Ok(f) => f,
        Err(_) => return HashMap::new(),
    };
    // mmap so the raw bytes page out instead of sitting in anonymous heap.
    let mapped = unsafe { memmap2::Mmap::map(&file) }.ok();
    let fallback;
    let bytes: &[u8] = match mapped.as_ref() {
        Some(m) => m.as_ref(),
        None => {
            fallback = match fs::read(&path) {
                Ok(b) => b,
                Err(_) => return HashMap::new(),
            };
            &fallback
        }
    };
    serde_json::from_slice(bytes).unwrap_or_default()
}

/// The directories sessions were recorded in, most recently used first and at
/// most `limit` of them.
///
/// The index is append only and the caller pays filesystem work per entry, so
/// a limit is what keeps a long history off a startup path. Order comes from
/// the session id, which is a UUIDv7 and carries the time it was made, so a
/// history over the limit keeps the directories somebody still works in. A
/// legacy v4 id has no time in it and sorts last.
///
/// Keys go through `canonical_key`, because the index holds whatever string a
/// session was saved with while callers compare against canonicalized paths: a
/// symlinked home would otherwise hide a folder's own history from it. A key
/// that is not valid UTF-8 is dropped, because the callers store what they get
/// back as text and a lossy path must never stand in for a real one.
pub(crate) fn recorded_cwds(sessions_dir: &Path, limit: usize) -> Vec<String> {
    let mut entries: Vec<(Option<(u64, u32)>, String)> = load_cwd_index(sessions_dir)
        .into_iter()
        .map(|(cwd, session_id)| (session_time(&session_id), cwd))
        .collect();
    entries.sort_unstable_by(|left, right| right.0.cmp(&left.0).then_with(|| left.1.cmp(&right.1)));
    entries.truncate(limit);
    entries
        .into_iter()
        .filter_map(|(_, cwd)| canonical_key(Path::new(&cwd)).to_str().map(str::to_owned))
        .collect()
}

/// The newest session for `cwd`, settled from the index and headers so no
/// transcript is parsed before the caller has claimed the right to write it.
fn latest_id_in(cwd: &str, dir: &Path) -> Result<Option<MakiId>, SessionError> {
    let cached = load_cwd_index(dir)
        .remove(cwd)
        .and_then(|s| match s.parse::<MakiId>() {
            Ok(id) => Some(id),
            Err(e) => {
                warn!(error = %e, cwd, "indexed session id unparseable; rescanning");
                None
            }
        });
    if let Some(id) = cached {
        match locate_session_file(dir, id).is_some() {
            true => return Ok(Some(id)),
            false => warn!(cwd, session_id = %id, "indexed session missing on disk; rescanning"),
        }
    }

    Ok(scan_headers(Some(cwd), dir)?
        .into_iter()
        .max_by_key(|s| s.updated_at)
        .map(|s| s.id))
}

fn session_time(session_id: &str) -> Option<(u64, u32)> {
    let id: MakiId = session_id.parse().ok()?;
    Some(Uuid::from_bytes(*id.as_bytes()).get_timestamp()?.to_unix())
}

fn update_cwd_index(dir: &Path, cwd: &str, session_id: MakiId) -> Result<(), StorageError> {
    let mut index = load_cwd_index(dir);
    let id_str = session_id.to_string();
    if index.get(cwd).is_some_and(|v| *v == id_str) {
        return Ok(());
    }
    index.insert(cwd.to_string(), id_str);
    trim_cwd_index(&mut index);
    atomic_write(&dir.join(CWD_INDEX_FILE), &serde_json::to_vec(&index)?)
}

/// Keep the index bounded by dropping the oldest directories first; age comes
/// from the session id, a UUIDv7 that carries its creation time.
fn trim_cwd_index(index: &mut HashMap<String, String>) {
    if index.len() <= MAX_CWD_INDEX_ENTRIES {
        return;
    }
    let mut entries: Vec<(Option<u64>, String, String)> = index
        .iter()
        .map(|(cwd, id)| (session_time(id).map(|(secs, _)| secs), cwd.clone(), id.clone()))
        .collect();
    // Newest first; None sorts below Some, so ids without a time (legacy v4)
    // sink to the tail and are evicted first by the truncate below.
    entries.sort_unstable_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    entries.truncate(MAX_CWD_INDEX_ENTRIES);
    index.clear();
    for (_, cwd, id) in entries {
        index.insert(cwd, id);
    }
}

fn jsonl_path(dir: &Path, id: MakiId) -> PathBuf {
    dir.join(format!("{id}.jsonl"))
}

fn is_jsonl(path: &Path) -> bool {
    path.extension().is_some_and(|e| e == "jsonl")
}

fn remove_legacy_files(dir: &Path, id: MakiId) -> Result<bool, SessionError> {
    let mut removed = false;
    for legacy in find_legacy_files(dir, id) {
        removed |= try_remove(&legacy)?;
    }
    Ok(removed)
}

/// Moving a legacy-named file to its canonical name is a write like any other,
/// so it needs a claim. A plain read has none to lend and takes its own. A
/// session another process owns is left for that process to migrate.
fn migrate_legacy<M, U, T>(dir: &Path, session: &Session<M, U, T>, held: Option<&SessionClaim>)
where
    M: Serialize + DeserializeOwned,
    U: Serialize,
    T: Serialize,
{
    let claim = match held {
        Some(claim) => claim.clone(),
        None => match SessionClaim::acquire_in(session.id, dir) {
            Ok(claim) => claim,
            Err(e) => {
                info!(error = %e, session_id = %session.id, "legacy session left for its writer to migrate");
                return;
            }
        },
    };
    if let Err(e) = claim
        .allows(session.id)
        .and_then(|()| SessionLog::write_canonical(dir, session).map(drop))
    {
        warn!(error = %e, "failed migrate to canonical jsonl; keeping legacy file");
    }
}

fn try_remove(path: &Path) -> Result<bool, StorageError> {
    match fs::remove_file(path) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e.into()),
    }
}

fn remove_from_cwd_index(dir: &Path, session_id: MakiId) -> Result<(), StorageError> {
    let mut index = load_cwd_index(dir);
    let before = index.len();
    index.retain(|_, v| v.parse::<MakiId>() != Ok(session_id));
    if index.len() != before {
        atomic_write(&dir.join(CWD_INDEX_FILE), &serde_json::to_vec(&index)?)?;
    }
    Ok(())
}

// -- Header scanning for session list --

#[derive(Deserialize)]
struct JsonlHeader {
    v: u32,
    id: MakiId,
    cwd: String,
    #[serde(default)]
    created_at: u64,
}

#[derive(Deserialize)]
#[serde(tag = "t", rename_all = "snake_case")]
enum ScanRecord {
    Meta {
        title: String,
        #[serde(default)]
        symbol: Option<String>,
        updated_at: u64,
        #[serde(default)]
        last_message_at: u64,
    },
    #[serde(other)]
    Other,
}

/// Cached scan result for one session file, keyed by file name and validated
/// by (size, mtime): stale entries are rescanned, deleted files pruned.
/// `header: None` marks files that failed to scan (wrong version, foreign
/// format), so they are not re-read on every list either.
#[derive(Serialize, Deserialize)]
struct ScanCacheEntry {
    size: u64,
    mtime_ms: u64,
    header: Option<ScannedHeader>,
}

#[derive(Serialize, Deserialize)]
struct ScannedHeader {
    id: MakiId,
    cwd: String,
    title: String,
    #[serde(default)]
    symbol: Option<String>,
    updated_at: u64,
    /// `None` only in a cache written before the field existed; such an entry
    /// is stale on arrival and gets one rescan, because a 0 here would make
    /// the picker fall back to `updated_at` forever.
    #[serde(default)]
    last_message_at: Option<u64>,
}

type ScanCache = HashMap<String, ScanCacheEntry>;

fn load_scan_cache(dir: &Path) -> ScanCache {
    let path = dir.join(SCAN_CACHE_FILE);
    let file = match File::open(&path) {
        Ok(f) => f,
        Err(_) => return ScanCache::default(),
    };
    // mmap so the raw bytes page out instead of sitting in anonymous heap.
    let mapped = unsafe { memmap2::Mmap::map(&file) }.ok();
    let fallback;
    let bytes: &[u8] = match mapped.as_ref() {
        Some(m) => m.as_ref(),
        None => {
            fallback = match fs::read(&path) {
                Ok(b) => b,
                Err(_) => return ScanCache::default(),
            };
            &fallback
        }
    };
    serde_json::from_slice(bytes).unwrap_or_default()
}

fn file_signature(path: &Path) -> Option<(u64, u64)> {
    let meta = fs::metadata(path).ok()?;
    let mtime_ms = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as u64)?;
    Some((meta.len(), mtime_ms))
}

fn scan_headers(cwd: Option<&str>, dir: &Path) -> Result<Vec<SessionSummary>, StorageError> {
    let mut cache = load_scan_cache(dir);
    let mut fresh = ScanCache::new();
    let mut dirty = false;
    let mut out = Vec::new();
    for path in session_entries(dir)? {
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let Some((size, mtime_ms)) = file_signature(&path) else {
            continue;
        };
        let entry = match cache.remove(name) {
            Some(e)
                if e.size == size
                    && e.mtime_ms == mtime_ms
                    && e.header
                        .as_ref()
                        .is_none_or(|h| h.last_message_at.is_some()) =>
            {
                e
            }
            _ => {
                dirty = true;
                ScanCacheEntry {
                    size,
                    mtime_ms,
                    header: scan_jsonl_header(&path),
                }
            }
        };
        if let Some(h) = &entry.header
            && cwd.is_none_or(|c| h.cwd == c)
        {
            out.push(SessionSummary {
                id: h.id,
                title: normalize_title(&h.title),
                symbol: h.symbol.clone(),
                cwd: h.cwd.clone(),
                updated_at: h.updated_at,
                last_message_at: h.last_message_at.unwrap_or(h.updated_at),
            });
        }
        fresh.insert(name.to_owned(), entry);
    }
    // Leftover cache entries belong to deleted files; rewriting prunes them.
    if (dirty || !cache.is_empty())
        && let Ok(data) = serde_json::to_vec(&fresh)
        && let Err(e) = atomic_write(&dir.join(SCAN_CACHE_FILE), &data)
    {
        warn!(error = %e, "failed to write session scan cache");
    }
    Ok(out)
}

const TAIL_BUF: u64 = 4096;

fn scan_jsonl_header(path: &Path) -> Option<ScannedHeader> {
    let mut file = File::open(path).ok()?;
    let header: JsonlHeader = {
        let mut reader = BufReader::new(&file);
        let mut line = String::new();
        reader.read_line(&mut line).ok()?;
        serde_json::from_str(line.trim_end()).ok()?
    };
    check_log_format(header.v).ok()?;

    let (title, symbol, updated_at, last_message_at) =
        read_last_meta(&mut file).unwrap_or_else(|| (DEFAULT_TITLE.to_string(), None, 0, 0));

    Some(ScannedHeader {
        id: header.id,
        cwd: header.cwd,
        title,
        symbol,
        updated_at,
        // Same backfill as loading the file: a log written before the field
        // existed has only its last write to date the conversation by.
        last_message_at: Some(if last_message_at == 0 {
            updated_at
        } else {
            last_message_at
        }),
    })
}

fn read_last_meta(file: &mut File) -> Option<(String, Option<String>, u64, u64)> {
    let len = file.seek(SeekFrom::End(0)).ok()?;
    let mut tail = TAIL_BUF.min(len);
    loop {
        file.seek(SeekFrom::End(-(tail as i64))).ok()?;
        let mut buf = vec![0u8; tail as usize];
        file.read_exact(&mut buf).ok()?;

        let content = buf.strip_suffix(b"\n").unwrap_or(&buf);
        if let Some(nl) = content.iter().rposition(|&b| b == b'\n') {
            let last_line = &content[nl + 1..];
            if let Ok(ScanRecord::Meta {
                title,
                symbol,
                updated_at,
                last_message_at,
            }) = serde_json::from_slice(last_line)
            {
                return Some((title, symbol, updated_at, last_message_at));
            }
            return None;
        }

        if tail >= len {
            return None;
        }
        tail = (tail * 2).min(len);
    }
}

fn session_entries(dir: &Path) -> Result<Vec<PathBuf>, StorageError> {
    Ok(fs::read_dir(dir)?
        .map(|e| e.map(|e| e.path()))
        .collect::<Result<Vec<_>, _>>()?
        .into_iter()
        .filter(|p| is_jsonl(p))
        .collect())
}

fn find_legacy_files(dir: &Path, id: MakiId) -> Vec<PathBuf> {
    let canonical = id.to_string();
    session_entries(dir)
        .unwrap_or_default()
        .into_iter()
        .filter(|p| {
            p.file_stem()
                .and_then(|s| s.to_str())
                .is_some_and(|s| s != canonical && s.parse::<MakiId>() == Ok(id))
        })
        .collect()
}

fn locate_session_file(dir: &Path, id: MakiId) -> Option<PathBuf> {
    let path = jsonl_path(dir, id);
    if path.exists() {
        return Some(path);
    }
    find_legacy_files(dir, id).into_iter().next()
}

fn load_session_at<M, U, T>(path: &Path) -> Result<Session<M, U, T>, SessionError>
where
    M: DeserializeOwned,
    U: DeserializeOwned + Default,
    T: DeserializeOwned,
{
    let file = File::open(path).map_err(StorageError::from)?;
    let display = path.display().to_string();
    let _intern = crate::intern::Scope::enter();
    // Map the JSONL when the filesystem allows it: the parsed session is
    // identical either way, but the raw bytes then ride as clean file pages the
    // kernel can evict and re-read, instead of anonymous heap they cannot
    // leave. Fallback covers empty and special files, which have no mapping.
    // Safe against maki's own writes: reads never shrink the live log in
    // place — a rewrite, and a failed append's rollback, land a new inode by
    // rename, and a plain append only grows it. A mapping's own fd therefore
    // describes an inode no maki writer can truncate out from under it.
    // Truncating a file from outside maki while it is mapped is still a
    // SIGBUS, and that contract belongs to `Mmap`, not this call site.
    let mapped = unsafe { memmap2::Mmap::map(&file) }.ok();
    let mut session: Session<M, U, T> = match mapped.as_ref().map(|m| m.as_ref()) {
        Some(bytes) => load_jsonl_reader(Cursor::new(bytes), &display),
        // Large capacity: JSONL lines can be multi-MB (tool outputs/images) and
        // the default 8KB BufReader would issue many tiny reads per line.
        None => load_jsonl_reader(BufReader::with_capacity(256 * 1024, file), &display),
    }?;
    session.title = normalize_title(&session.title);
    // Freshly loaded: unique Arcs, but avoid Clone bounds from make_mut.
    if let Some(v) = Arc::get_mut(&mut session.messages) {
        v.shrink_to_fit();
    }
    session.tool_outputs.shrink_to_fit();
    for msgs in session.subagent_messages.values_mut() {
        if let Some(v) = Arc::get_mut(msgs) {
            v.shrink_to_fit();
        }
    }
    session.subagent_messages.shrink_to_fit();
    session.usage_by_spec.shrink_to_fit();
    session.subagents.shrink_to_fit();
    session.meta.session_rules.shrink_to_fit();
    session.meta.pending_background.shrink_to_fit();
    session.meta.queued_messages.shrink_to_fit();
    Ok(session)
}

// -- Session impl --

impl<M, U, T> Session<M, U, T>
where
    M: Serialize + DeserializeOwned + TitleSource + Clone,
    U: Serialize + DeserializeOwned + Default,
    T: Serialize + DeserializeOwned,
{
    pub fn new(model: &str, cwd: &str) -> Self {
        let now = now_epoch();
        Self {
            version: SESSION_VERSION,
            id: MakiId::generate(),
            title: DEFAULT_TITLE.into(),
            symbol: None,
            cwd: cwd.into(),
            model: model.into(),
            messages: Arc::default(),
            token_usage: U::default(),
            tool_outputs: HashMap::new(),
            subagent_messages: HashMap::new(),
            subagents: Vec::new(),
            usage_by_spec: HashMap::new(),
            meta: SessionMeta {
                mode: Some(StoredMode::Build),
                ..Default::default()
            },
            frame: None,
            created_at: now,
            updated_at: now,
            last_message_at: now,
            revision: 0,
            content_revision: 0,
            epoch: next_epoch(),
            rewrites: 0,
            sealed_by: SealedBy::Unknown,
        }
    }

    pub fn messages(&self) -> &[M] {
        &self.messages
    }

    /// The transcript itself rather than a copy, for a reader that keeps it
    /// past the borrow.
    pub fn shared_messages(&self) -> &Arc<Vec<M>> {
        &self.messages
    }

    pub fn take_messages(self) -> Vec<M> {
        Arc::unwrap_or_clone(self.messages)
    }

    /// Takes the transcript and leaves the session empty. It is for a caller
    /// that runs on the messages and later writes back into the session, which
    /// would otherwise have to copy every message to hold both.
    pub fn drain_messages(&mut self) -> Vec<M> {
        Arc::unwrap_or_clone(std::mem::take(&mut self.messages))
    }

    pub fn tool_outputs(&self) -> &HashMap<String, Arc<T>> {
        &self.tool_outputs
    }

    pub fn tool_outputs_mut(&mut self) -> &mut HashMap<String, Arc<T>> {
        &mut self.tool_outputs
    }

    pub fn frame(&self) -> Option<&Arc<StoredFrame>> {
        self.frame.as_ref()
    }

    /// For owners that write whole transcripts instead of mirroring a
    /// [`HistorySnapshot`].
    pub fn set_frame(&mut self, frame: Option<Arc<StoredFrame>>) {
        if self.frame == frame {
            return;
        }
        self.frame = frame;
        self.touch();
    }

    pub fn subagent_messages(&self) -> &HashMap<String, Arc<Vec<M>>> {
        &self.subagent_messages
    }

    pub fn revision(&self) -> u64 {
        self.revision
    }

    pub fn content_revision(&self) -> u64 {
        self.content_revision
    }

    fn touch(&mut self) {
        self.content_revision += 1;
        self.touch_soft();
    }

    /// Only UI state moved, so the write can wait for company. Everything a
    /// crash would lose for good goes through `touch`, which is the default a
    /// new mutator gets by not thinking about it.
    fn touch_soft(&mut self) {
        self.updated_at = now_epoch();
        self.revision += 1;
    }

    /// The transcript itself moved: a message landed, or a rewind or a
    /// compaction replaced it. Only these mutators call this, so the date a
    /// picker shows follows the conversation and never a UI edit.
    fn touch_messages(&mut self) {
        self.last_message_at = now_epoch();
    }

    /// Adopts the conversation date of the session this one mirrors, like a
    /// goal judge and the session it judges: the pair shows one date, so
    /// whichever member moved last dates both. Forward only, so a stale
    /// member can never re-date one that has moved on. Meta-only, so it
    /// leaves `content_revision` alone.
    pub fn share_message_date(&mut self, at: u64) {
        if at > self.last_message_at {
            self.last_message_at = at;
            self.touch_soft();
        }
    }

    /// Every append cursor into the log is void from here on. Counted in
    /// `rewrites`, which snapshot adoption never touches, so a same-frame
    /// `set_history` cannot erase the void before the writer sees it.
    fn rewrite(&mut self) {
        self.rewrites += 1;
        self.touch();
    }

    /// [`Self::rewrite`] for local changes to `messages`: they also leave the
    /// producer's run, so the epoch is minted fresh. Once this state is
    /// saved, re-adopting a stale run snapshot keeps diverging instead of
    /// splicing its tail onto a rewound log.
    fn rewrite_messages(&mut self) {
        self.epoch = next_epoch();
        self.rewrite();
    }

    /// This transcript as a session of its own, under a new id and in the
    /// directory the forking run works in, so `--continue` there finds the fork
    /// and the original keeps its own place in the index.
    ///
    /// Everything the transcript needs to render travels along, tool outputs
    /// and subagent histories included. Spending does not: the fork is billed
    /// for the turns it runs, and counting the original's again would bill them
    /// twice. The epoch is minted fresh because no append cursor into the file
    /// this was read from says anything about the new one.
    ///
    /// The fork runs beside the original, so nothing the original still owns
    /// can be shared. Queued prompts stay behind, or both would run them. The
    /// plan is copied into a file of its own, or planning in one would write
    /// over the other's.
    pub fn fork(mut self, id: MakiId, cwd: &str, storage: &StateDir) -> Result<Self, StorageError> {
        self.meta.queued_messages.clear();
        if let Some(plan_path) = &mut self.meta.plan_path {
            let own_path = plans::new_plan_path(storage)?;
            // A plan mode session that has not written its plan yet has no file.
            if let Err(e) = fs::copy(&*plan_path, &own_path)
                && e.kind() != ErrorKind::NotFound
            {
                return Err(e.into());
            }
            *plan_path = own_path.to_string_lossy().into_owned();
        }
        self.id = id;
        self.cwd = cwd.into();
        self.token_usage = U::default();
        self.usage_by_spec.clear();
        self.created_at = now_epoch();
        self.rewrite_messages();
        Ok(self)
    }

    pub fn push_message(&mut self, msg: M) {
        Arc::make_mut(&mut self.messages).push(msg);
        self.touch_messages();
        self.touch();
    }

    pub fn replace_messages(&mut self, messages: Vec<M>)
    where
        M: PartialEq,
    {
        if drops_messages(&self.messages, &messages) {
            self.sealed_by = SealedBy::Compaction;
        }
        let mut messages = messages;
        messages.shrink_to_fit();
        self.messages = Arc::new(messages);
        self.touch_messages();
        self.rewrite_messages();
    }

    pub fn truncate_messages(&mut self, len: usize) {
        if len >= self.messages.len() {
            return;
        }
        // make_mut left the Vec uniquely owned, so releasing the tail's capacity is safe.
        let msgs = Arc::make_mut(&mut self.messages);
        msgs.truncate(len);
        msgs.shrink_to_fit();
        self.sealed_by = SealedBy::Rewind;
        self.touch_messages();
        self.rewrite_messages();
    }

    /// Adopting a producer's snapshot inherits its run token, so the log's
    /// cursors survive exactly when the snapshot was an append.
    fn set_history(&mut self, snapshot: &HistorySnapshot<M>)
    where
        M: PartialEq,
    {
        // Only compaction drops turns from a producer's history. A snapshot
        // from the same run is an append, so it skips the compare.
        if snapshot.epoch != self.epoch && drops_messages(&self.messages, &snapshot.messages) {
            self.sealed_by = SealedBy::Compaction;
        }
        // The conversation date moves only when the conversation did. A
        // snapshot adopted on a reload carries the SAME messages under a new
        // epoch, and a frame-only snapshot changes no message at all: both
        // must leave the date alone, or reopening a tab would read as "just
        // now". Comparing the tail instead of the whole log keeps this O(1)
        // per adoption: within one epoch a history only ever grows, so a
        // different length or a different last message is the whole change.
        let transcript_changed = self.messages.len() != snapshot.messages.len()
            || self.messages.last() != snapshot.messages.last();
        self.messages = Arc::clone(&snapshot.messages);
        self.frame = snapshot.frame.clone();
        self.epoch = snapshot.epoch;
        if transcript_changed {
            self.touch_messages();
        }
        self.touch();
    }

    /// Applies everything the owner mirrors from live state. It takes an `Arc`
    /// and checks for a real change first because `Arc::make_mut` deep-copies
    /// the whole session while the writer still holds the last snapshot, and an
    /// idle session should not pay for that every frame.
    pub fn checkpoint(
        this: &mut Arc<Self>,
        history: Option<&HistorySnapshot<M>>,
        meta: SessionMeta,
        token_usage: U,
        tool_ids: impl Fn(&M) -> Vec<String>,
    ) where
        M: Clone + PartialEq,
        U: PartialEq + Clone,
        T: Clone,
    {
        let history = history.filter(|h| {
            !Arc::ptr_eq(&this.messages, &h.messages)
                || this.frame.as_ref().map(Arc::as_ptr) != h.frame.as_ref().map(Arc::as_ptr)
        });
        if history.is_none() && this.meta == meta && this.token_usage == token_usage {
            return;
        }
        // A checkpoint every frame of a streaming turn is a pure append, so
        // skipping the scan keeps it from walking the transcript twice. A
        // same-run shrink truncates, so only the tail can hold ids it dropped;
        // an adoption from another run is rare and may scan the whole log.
        let dropped = match history {
            Some(h) if h.epoch != this.epoch => this.dropped_tool_ids(&h.messages, &tool_ids),
            Some(h) if h.messages.len() < this.messages.len() => {
                Self::lost_ids(&this.messages[h.messages.len()..], &h.messages, &tool_ids)
            }
            _ => HashSet::new(),
        };
        let snapshot = history.map(|h| (h.epoch, h.messages.as_slice()));
        let history_shrank =
            snapshot.is_some_and(|(_, messages)| messages.len() < this.messages.len());
        // Compaction is the only adoption that shrinks the log, and the only
        // one that can strand state: a run beside the chat keeps ids the log
        // has never seen, so a plain append must not prune them.
        let orphans = snapshot.is_some_and(|(epoch, messages)| {
            epoch != this.epoch
                && messages.len() < this.messages.len()
                && this.has_orphan_tool_state(messages, &tool_ids)
        });
        let session = Arc::make_mut(this);
        if let Some(snapshot) = history {
            let previous = session.messages.clone();
            session.set_history(snapshot);
            // Compaction drops turns from the snapshot, so the state they
            // held goes with them and every later rewrite and archive stays
            // at the session stretch it belongs to. Only those ids are
            // pruned: a run beside the chat is not in the transcript yet and
            // must survive the appends its parent keeps making.
            session.drop_tool_state_of(&dropped, &tool_ids);
            if orphans {
                session.prune_orphans(&tool_ids);
            }
            if history_shrank {
                session.retain_live_tool_ids(&previous, &tool_ids);
            }
            // The title comes from the messages, so it goes stale exactly when
            // they move.
            session.update_title_if_default(snapshot.title_source.as_deref());
        }
        session.set_meta(meta);
        session.set_token_usage(token_usage);
    }

    /// A change under an existing id is not expressible as an append, so it
    /// voids the cursors; a new id is a pure append.
    pub fn insert_tool_output(&mut self, id: String, output: Arc<T>) {
        if self.tool_outputs.insert(id, output).is_some() {
            self.rewrite();
        } else {
            self.touch();
        }
    }

    /// A transcript that only grew is appended like the main log. A plugin
    /// task hands its whole history over after every prompt, so without this
    /// each prompt would rewrite the session file. Anything else (a
    /// compaction, a rewritten turn) still starts the file over, and a
    /// replacement drops the outputs only the replaced copy used, the way a
    /// compaction of the main log drops the state of its dropped turns.
    pub fn set_subagent_messages(
        &mut self,
        id: String,
        msgs: Vec<M>,
        tool_ids: impl Fn(&M) -> Vec<String>,
    ) where
        M: PartialEq,
    {
        let grew = match self.subagent_messages.get(&id) {
            Some(old) if msgs.starts_with(old) => {
                if msgs.len() == old.len() {
                    return;
                }
                true
            }
            Some(old) => {
                // A subagent that compacted leaves its internal tool ids
                // behind, and nothing else ever reads a replaced transcript,
                // so their outputs go now and not into every later archive.
                let stale = Self::lost_ids(old, &msgs, &tool_ids);
                self.tool_outputs.retain(|id, _| !stale.contains(id));
                false
            }
            None => true,
        };
        self.subagent_messages.insert(id, Arc::new(msgs));
        if grew { self.touch() } else { self.rewrite() }
    }

    fn set_token_usage(&mut self, usage: U)
    where
        U: PartialEq,
    {
        if self.token_usage == usage {
            return;
        }
        self.token_usage = usage;
        self.touch();
    }

    fn set_meta(&mut self, meta: SessionMeta) {
        if self.meta == meta {
            return;
        }
        self.meta = meta;
        self.touch_soft();
    }

    pub fn subagents(&self) -> &[StoredSubagent] {
        &self.subagents
    }

    pub fn set_subagents(&mut self, subagents: Vec<StoredSubagent>) {
        if self.subagents == subagents {
            return;
        }
        self.subagents = subagents;
        self.touch();
    }

    /// An append cannot take a transcript back out of the log, so this is a
    /// rewrite. The subagent's tool outputs live in the shared map and are
    /// most of its weight, so they go too.
    pub fn remove_subagent(&mut self, id: &str, tool_ids: impl Fn(&M) -> Vec<String>) {
        let removed = self.subagent_messages.remove(id);
        if let Some(msgs) = &removed {
            let stale: HashSet<String> = msgs.iter().flat_map(&tool_ids).collect();
            self.tool_outputs
                .retain(|tool_id, _| !stale.contains(tool_id));
        }
        let len = self.subagents.len();
        self.subagents.retain(|sa| sa.tool_use_id != id);
        if removed.is_some() || self.subagents.len() != len {
            self.rewrite();
        }
    }

    /// The tool ids `new` loses against `old`.
    fn lost_ids(old: &[M], new: &[M], tool_ids: &impl Fn(&M) -> Vec<String>) -> HashSet<String> {
        let kept: HashSet<String> = new.iter().flat_map(tool_ids).collect();
        old.iter()
            .flat_map(tool_ids)
            .filter(|id| !kept.contains(id))
            .collect()
    }

    /// The tool ids the turns behind `new` lose against this log. A pure
    /// append loses none, so only a compaction or a rewritten log ever
    /// yields a non-empty set.
    fn dropped_tool_ids(&self, new: &[M], tool_ids: impl Fn(&M) -> Vec<String>) -> HashSet<String> {
        Self::lost_ids(&self.messages, new, &tool_ids)
    }

    fn retain_live_tool_ids(&mut self, old: &[M], tool_ids: impl Fn(&M) -> Vec<String>) {
        let kept: HashSet<String> = old.iter().flat_map(|m| tool_ids(m).into_iter()).collect();
        let live: HashSet<String> = self.messages.iter().flat_map(&tool_ids).collect();
        let stale: HashSet<String> = kept.difference(&live).cloned().collect();
        if stale.is_empty() {
            return;
        }
        // Keep every still-running run listed in `subagents`, plugin or not:
        // its transcript is unreachable from the log while it runs, so
        // filtering to plugin runs here drops live state on any shrink.
        // A finished plugin run beside the chat stays for the same reason
        // `has_orphan_tool_state` counts it live. A finished non-plugin
        // listed run whose call left the log is an orphan again, and ids
        // `drop_tool_state_of` dropped are gone from the list either way.
        let mut keep: HashSet<String> = self
            .subagents
            .iter()
            .filter(|sa| sa.ended_at.is_none() || sa.plugin.is_some())
            .map(|sa| sa.tool_use_id.clone())
            .collect();
        keep.extend(self.messages.iter().flat_map(&tool_ids));
        let subagent_ids: Vec<String> = self
            .subagent_messages
            .keys()
            .filter(|k| keep.contains(k.as_str()))
            .cloned()
            .collect();
        keep.extend(subagent_ids);
        self.subagent_messages
            .retain(|id, _| keep.contains(id.as_str()));
    }

    /// Whether the state is reachable from the transcript: an id a result
    /// block holds is not a call id, so it cannot be compared directly. A
    /// still-running run (or a plugin run beside the chat) stays listed; a
    /// finished non-plugin run counts only when a remaining turn names its
    /// call — counting it live merely because it is listed would strand it
    /// forever, since `prune_orphans` keeps it only while running.
    fn reachable(&self, messages: &[M], id: &str, tool_ids: &impl Fn(&M) -> Vec<String>) -> bool {
        messages.iter().any(|m| tool_ids(m).iter().any(|t| t == id))
            || self
                .subagents
                .iter()
                .any(|sa| sa.tool_use_id == id && (sa.ended_at.is_none() || sa.plugin.is_some()))
    }

    /// Whether state is unreachable from the transcript. A call whose result
    /// has not landed yet keeps the id of its use, but the next turn can
    /// renumber it, so anything the old transcript could not hold is pruned too.
    fn has_orphan_tool_state(&self, messages: &[M], tool_ids: &impl Fn(&M) -> Vec<String>) -> bool {
        if self.tool_outputs.is_empty()
            && self.subagent_messages.is_empty()
            && self.subagents.is_empty()
        {
            return false;
        }
        let live: HashSet<String> = messages
            .iter()
            .flat_map(tool_ids)
            .chain(
                self.subagent_messages
                    .iter()
                    .filter(|(id, _)| self.reachable(messages, id, tool_ids))
                    .flat_map(|(_, msgs)| msgs.iter())
                    .flat_map(tool_ids),
            )
            .chain(
                self.subagents
                    .iter()
                    .filter(|sa| {
                        sa.plugin.is_some() || self.reachable(messages, &sa.tool_use_id, tool_ids)
                    })
                    .map(|sa| sa.tool_use_id.clone()),
            )
            .collect();
        self.subagent_messages.keys().any(|id| !live.contains(id))
            || self
                .subagents
                .iter()
                .any(|sa| !live.contains(&sa.tool_use_id))
            || self.tool_outputs.keys().any(|id| !live.contains(id))
    }

    /// Drops the state the given calls held the way [`Self::remove_subagent`]
    /// does for one: their transcripts, the tool state those transcripts
    /// referenced, and their own outputs. Only ids that left the log are in
    /// scope, so runs living beside the chat (a task moved to the background,
    /// a plugin run whose transcript arrives when its prompt ends) keep their
    /// state while they are live. Does not touch the cursors; the caller's
    /// log replacement already voided them when it matters.
    fn drop_tool_state_of(
        &mut self,
        dropped: &HashSet<String>,
        tool_ids: impl Fn(&M) -> Vec<String>,
    ) {
        if dropped.is_empty() {
            return;
        }
        let mut stale = dropped.clone();
        for id in dropped {
            if let Some(msgs) = self.subagent_messages.remove(id) {
                stale.extend(msgs.iter().flat_map(&tool_ids));
            }
        }
        self.subagents
            .retain(|sa| !dropped.contains(&sa.tool_use_id));
        self.tool_outputs.retain(|id, _| !stale.contains(id));
    }

    pub fn usage_by_spec(&self) -> &HashMap<String, StoredTokenUsage> {
        &self.usage_by_spec
    }

    /// For settling costs on load; every other write goes through
    /// [`Self::add_model_usage`].
    pub fn usage_by_spec_mut(&mut self) -> &mut HashMap<String, StoredTokenUsage> {
        self.touch();
        &mut self.usage_by_spec
    }

    pub fn set_title(&mut self, title: String) {
        if self.title == title {
            return;
        }
        self.title = title;
        self.touch();
    }

    /// Sets the session's identifying symbol. Immutable once set: a second
    /// call leaves the value untouched and returns `false`.
    pub fn set_symbol(&mut self, symbol: String) -> bool {
        if self.symbol.is_some() {
            return false;
        }
        self.symbol = Some(symbol);
        self.touch();
        true
    }

    /// Header field: appends never rewrite the header, so the change voids
    /// the cursors to force a full rewrite.
    pub fn set_cwd(&mut self, cwd: String) {
        if self.cwd == cwd {
            return;
        }
        self.cwd = cwd;
        self.rewrite();
    }

    /// Header field, see [`Self::set_cwd`].
    pub fn set_model(&mut self, model: String) {
        if self.model == model {
            return;
        }
        self.model = model;
        self.rewrite();
    }

    /// A per-session override of the model's own context window; `None`
    /// restores it. It rides the `meta` record, which appends carry, so the
    /// log is not rewritten for it.
    pub fn set_context_window(&mut self, window: Option<u32>) {
        if self.meta.context_window == window {
            return;
        }
        self.meta.context_window = window;
        self.touch();
    }

    pub fn add_model_usage(&mut self, model: &str, provider: &str, usage: StoredTokenUsage) {
        let key = if provider.is_empty() {
            model.to_owned()
        } else {
            format!("{provider}/{model}")
        };
        *self.usage_by_spec.entry(key).or_default() += usage;
        self.touch();
    }

    /// After `messages` loses turns (rewind), state keyed by tool_use_id can
    /// point at calls that no longer exist. On restore that shows up as ghost
    /// subagent tabs and leaked tool outputs, and every later rewrite and
    /// archive would carry them again, so this drops everything not reachable
    /// from `messages`. A still-running run listed in `subagents` stays: its
    /// transcript is unreachable from the log while it runs. A finished
    /// plugin run beside the chat stays too (the same keep `has_orphan_tool_state`
    /// grants it). A finished non-plugin listed run whose call is gone is
    /// unreachable again — that is what keeps a rewound finished task from
    /// resurrecting on fork, whose stored metadata copies the list verbatim.
    ///
    /// If you add another field keyed by tool_use_id, prune it here too.
    pub fn prune_orphans(&mut self, tool_ids: impl Fn(&M) -> Vec<String>) {
        let mut kept: HashSet<String> = self.messages.iter().flat_map(&tool_ids).collect();
        kept.extend(
            self.subagents
                .iter()
                .filter(|sa| sa.ended_at.is_none() || sa.plugin.is_some())
                .map(|sa| sa.tool_use_id.clone()),
        );
        self.subagent_messages.retain(|id, _| kept.contains(id));
        self.subagents.retain(|sa| kept.contains(&sa.tool_use_id));

        let live: HashSet<String> = self
            .subagent_messages
            .values()
            .flat_map(|msgs| msgs.iter())
            .flat_map(&tool_ids)
            .chain(kept)
            .collect();
        self.tool_outputs.retain(|id, _| live.contains(id));
        self.rewrite();
    }

    pub fn save(&mut self, claim: &SessionClaim, dir: &StateDir) -> Result<(), SessionError> {
        let sessions_dir = dir.ensure_subdir(SESSIONS_DIR)?;
        self.save_to(claim, &sessions_dir)
    }

    pub fn save_to(&mut self, claim: &SessionClaim, dir: &Path) -> Result<(), SessionError> {
        self.updated_at = now_epoch();
        // A session whose date is still unknown (a log written before the
        // field existed, with nothing in it to date the conversation by) takes
        // this write as its answer, and the file carries it from here on.
        if self.last_message_at == 0 {
            self.last_message_at = self.updated_at;
        }
        SessionLog::rewrite(dir, claim, self)?;
        Ok(())
    }

    pub fn load(id: MakiId, dir: &StateDir) -> Result<Self, SessionError> {
        let sessions_dir = dir.ensure_subdir(SESSIONS_DIR)?;
        Self::load_from(id, &sessions_dir)
    }

    /// Whether the id names a session on disk, without paying to parse it. A
    /// file that exists but no longer loads still answers `true`, because the
    /// question callers ask is "would writing here destroy something". Asking
    /// must not create the directory it looks in, so this is the one entry
    /// point that joins the path instead of ensuring it.
    pub fn exists(id: MakiId, dir: &StateDir) -> bool {
        locate_session_file(&dir.path().join(SESSIONS_DIR), id).is_some()
    }

    /// The session's archived windows, oldest first, labeled with the
    /// sequence numbers their filenames carry and what sealed each one. Reads
    /// only names and sidecars, so it never parses a transcript and never
    /// creates the directory it looks in.
    pub fn archive_windows(id: MakiId, dir: &StateDir) -> Vec<ArchiveWindow> {
        Self::archive_windows_in(id, &dir.path().join(SESSIONS_DIR))
    }

    pub fn archive_windows_in(id: MakiId, dir: &Path) -> Vec<ArchiveWindow> {
        archives_oldest_first(&dir.join(ARCHIVE_DIR).join(id.to_string()))
    }

    /// One archived window by the sequence number its filename carries.
    pub fn archive(id: MakiId, seq: u64, dir: &StateDir) -> Result<Option<Self>, SessionError> {
        Self::archive_in(id, seq, &dir.path().join(SESSIONS_DIR))
    }

    pub fn archive_in(id: MakiId, seq: u64, dir: &Path) -> Result<Option<Self>, SessionError> {
        let path = dir
            .join(ARCHIVE_DIR)
            .join(id.to_string())
            .join(format!("{seq}.jsonl"));
        if !path.exists() {
            return Ok(None);
        }
        load_session_at(&path).map(Some)
    }

    /// When the session began, from its header record alone. `None` when the
    /// file is missing or its header no longer parses.
    pub fn started_at(id: MakiId, dir: &StateDir) -> Option<u64> {
        Self::started_at_in(id, &dir.path().join(SESSIONS_DIR))
    }

    pub fn started_at_in(id: MakiId, dir: &Path) -> Option<u64> {
        let path = locate_session_file(dir, id)?;
        let mut file = File::open(path).ok()?;
        let mut line = String::new();
        BufReader::new(&mut file).read_line(&mut line).ok()?;
        let header: JsonlHeader = serde_json::from_str(line.trim_end()).ok()?;
        Some(header.created_at)
    }

    pub fn load_from(id: MakiId, dir: &Path) -> Result<Self, SessionError> {
        Self::read_from(id, dir, None)
    }

    /// Reads a session this process means to write, lock first. Reading first
    /// leaves a window for someone to replace the transcript before the claim.
    /// It also means a conflict shows up before the user has typed anything.
    pub fn claim_and_load(
        id: MakiId,
        dir: &StateDir,
    ) -> Result<(Self, SessionClaim), SessionError> {
        Self::claim_and_load_from(id, &dir.ensure_subdir(SESSIONS_DIR)?)
    }

    pub fn claim_and_load_from(
        id: MakiId,
        dir: &Path,
    ) -> Result<(Self, SessionClaim), SessionError> {
        let claim = SessionClaim::acquire_in(id, dir)?;
        let session = Self::read_from(id, dir, Some(&claim))?;
        Ok((session, claim))
    }

    /// Rereads a session under a claim this process already holds. Claiming
    /// again would conflict with ourselves, and letting go first would let
    /// another process in.
    pub fn load_claimed(claim: &SessionClaim, dir: &StateDir) -> Result<Self, SessionError> {
        Self::read_from(claim.id(), &dir.ensure_subdir(SESSIONS_DIR)?, Some(claim))
    }

    /// A held claim is passed down so a legacy migration, which is a write,
    /// does not try to take a lock this process already has.
    fn read_from(
        id: MakiId,
        dir: &Path,
        claim: Option<&SessionClaim>,
    ) -> Result<Self, SessionError> {
        let Some(path) = locate_session_file(dir, id) else {
            return Err(StorageError::NotFound(id.to_string()).into());
        };
        let session = load_session_at::<M, U, T>(&path)?;
        if path != jsonl_path(dir, id) {
            migrate_legacy(dir, &session, claim);
        }
        Ok(session)
    }

    pub fn list(cwd: &str, dir: &StateDir) -> Result<Vec<SessionSummary>, SessionError> {
        let sessions_dir = dir.ensure_subdir(SESSIONS_DIR)?;
        Self::list_in(cwd, &sessions_dir)
    }

    pub fn list_in(cwd: &str, dir: &Path) -> Result<Vec<SessionSummary>, SessionError> {
        let mut summaries = scan_headers(Some(cwd), dir)?;
        summaries.sort_unstable_by_key(|s| Reverse(s.updated_at));
        Ok(summaries)
    }

    pub fn list_all(dir: &StateDir) -> Result<Vec<SessionSummary>, SessionError> {
        let sessions_dir = dir.ensure_subdir(SESSIONS_DIR)?;
        Self::list_all_in(&sessions_dir)
    }

    pub fn list_all_in(dir: &Path) -> Result<Vec<SessionSummary>, SessionError> {
        let mut summaries = scan_headers(None, dir)?;
        summaries.sort_unstable_by_key(|s| Reverse(s.updated_at));
        Ok(summaries)
    }

    /// What `--continue` resolves to. The id comes from headers alone, so the
    /// transcript is only parsed under the lock.
    pub fn claim_latest(
        cwd: &str,
        dir: &StateDir,
    ) -> Result<Option<(Self, SessionClaim)>, SessionError> {
        Self::claim_latest_in(cwd, &dir.ensure_subdir(SESSIONS_DIR)?)
    }

    pub fn claim_latest_in(
        cwd: &str,
        dir: &Path,
    ) -> Result<Option<(Self, SessionClaim)>, SessionError> {
        let Some(id) = latest_id_in(cwd, dir)? else {
            return Ok(None);
        };
        Self::claim_and_load_from(id, dir).map(Some)
    }

    /// The session `--continue` points at, claiming nothing. For a run that
    /// writes somewhere else and only needs to know what to copy.
    pub fn latest_id(cwd: &str, dir: &StateDir) -> Result<Option<MakiId>, SessionError> {
        latest_id_in(cwd, &dir.ensure_subdir(SESSIONS_DIR)?)
    }

    /// Reads a session another process may be writing, to copy it. Takes no
    /// lock and never writes: a legacy file stays for its owner to migrate, and
    /// a torn last line is dropped in memory like on any load.
    pub fn read_only(id: MakiId, dir: &StateDir) -> Result<Self, SessionError> {
        Self::read_only_from(id, &dir.path().join(SESSIONS_DIR))
    }

    pub fn read_only_from(id: MakiId, dir: &Path) -> Result<Self, SessionError> {
        let path =
            locate_session_file(dir, id).ok_or_else(|| StorageError::NotFound(id.to_string()))?;
        load_session_at(&path)
    }

    /// `typed` stands in for the first message's text, which may hold a
    /// layer's rewrite of what the user typed.
    pub fn update_title_if_default(&mut self, typed: Option<&str>) {
        if self.title == DEFAULT_TITLE {
            let title = title_from(
                typed.or_else(|| self.messages.iter().find_map(|m| m.first_user_text())),
            );
            self.set_title(title);
        }
    }

    pub fn delete(claim: &SessionClaim, dir: &StateDir) -> Result<(), SessionError> {
        let sessions_dir = dir.ensure_subdir(SESSIONS_DIR)?;
        Self::delete_from(claim, &sessions_dir)?;
        // Bash logs moved under data/<id>. Sweep the old location too.
        let task_logs = session_task_logs_dir(dir.path(), claim.id());
        if let Err(e) = fs::remove_dir_all(&task_logs)
            && e.kind() != ErrorKind::NotFound
        {
            warn!(error = %e, session_id = %claim.id(), "task logs remain after delete");
        }
        Ok(())
    }

    pub fn delete_from(claim: &SessionClaim, dir: &Path) -> Result<(), SessionError> {
        let id = claim.id();
        // The lock file stays. Another holder of this claim may still write the
        // id, and the last one to let go removes it.
        claim.forget_cursor();
        let mut removed = try_remove(&jsonl_path(dir, id))?;
        removed |= remove_legacy_files(dir, id)?;
        // Backups and plugin data, not the session: failing to sweep them
        // must not fail a delete whose log is already gone, and their
        // presence alone does not make a session exist.
        for kind in [ARCHIVE_DIR, DATA_DIR] {
            if let Err(e) = fs::remove_dir_all(dir.join(kind).join(id.to_string()))
                && e.kind() != ErrorKind::NotFound
            {
                warn!(error = %e, dir = kind, session_id = %id, "session files remain after delete");
            }
        }
        if !removed {
            return Err(StorageError::NotFound(id.to_string()).into());
        }
        remove_from_cwd_index(dir, id)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::Effort;
    use super::StoredFrame;
    use super::StoredThinking;
    use super::ThinkingParseError;
    #[cfg(unix)]
    use super::canonical_key;
    use super::{
        ARCHIVE_DIR, CWD_INDEX_FILE, DATA_DIR, DEFAULT_TITLE, LOG_BLOATED, MAX_APPENDS,
        MAX_ARCHIVE_BYTES_PER_SESSION, MAX_ARCHIVES_PER_SESSION, MAX_TITLE_LEN, MSG_PREFIX,
        SESSION_VERSION, SESSIONS_DIR, SealedBy, StoredSubagent, TAIL_BUF, generate_title,
        is_jsonl, jsonl_path, load_cwd_index, lock_path, locks_dir, next_epoch, update_cwd_index,
        write_full_session,
    };
    use super::{
        ArchiveWindow, HistorySnapshot, LOG_FORMAT_VERSION, NEWER_LOG_FORMAT,
        OLDEST_LOG_FORMAT_VERSION, SCAN_CACHE_FILE, Session, SessionClaim, SessionError,
        SessionLog, SessionMeta, StorageError, StoredWriters, TitleSource, check_log_format,
    };
    use crate::StateDir;
    use crate::frame::PromptFacts;
    use crate::id::MakiId;
    use crate::paths::session_task_logs_dir;
    use serde_json::{Value, json};
    use std::collections::{BTreeMap, HashMap};
    use std::fs::{self, OpenOptions};
    use std::io::Write;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tempfile::TempDir;
    use test_case::test_case;

    type TestSession = Session<Value, Value, Value>;

    const LEGACY_HEX_ID: &str = "550e8400-e29b-41d4-a716-446655440000";
    const SONNET_COST: f64 = 0.42;
    const HAIKU_COST: f64 = 0.08;
    const TAMPERED_TITLE: &str = "tampered cached title";
    const LOCK_WHILE_HELD: &str = "a held claim is a lock file another process can see";
    const NO_ORPHAN_LOCK: &str = "an id with no transcript must not leave a lock behind";
    const LEGACY_LOCK_KEPT: &str = "a transcript under a legacy name still needs its lock file";
    const UNCLAIMED: &str = "a session nothing else is writing";
    const READ_UNDER_CLAIM: &str = "the transcript must be read under a claim still held";
    const SHARED_CLAIM_HELD: &str = "a claim is held until its last clone drops";
    const BUSY_ONLY_WHILE_HELD: &str = "a session is busy exactly while another claim holds it";
    const PENDING_DRAFT: &str = "half typed thought";
    const QUEUED_PROMPT: &str = "and then the tests";
    const FORK_PLAN: &str = "1. split the parser";
    /// Two of these already break the byte budget.
    const EXISTING_ARCHIVE_SEQ: u64 = 7;
    const ALL_RECORDED: usize = usize::MAX;
    const FRAME_TAG: &str = r#""t":"frame""#;
    const FRAME_SYSTEM: &str = "system";
    const NEXT_FRAME_SYSTEM: &str = "system after compaction";
    const LATE_MCP_TOOLS: [&str; 3] = ["github__search", "linear__issue", "sentry__events"];
    const TYPED_PROMPT: &str = "fix the login bug";
    const REWRITTEN_PROMPT: &str = "memories: the login uses OAuth. fix the login bug";

    impl TitleSource for Value {
        fn first_user_text(&self) -> Option<&str> {
            if self.get("role")?.as_str()? != "user" {
                return None;
            }
            self.get("content")?.as_array()?.iter().find_map(|b| {
                if b.get("type")?.as_str()? == "text" {
                    let text = b.get("text")?.as_str()?;
                    (!text.is_empty()).then_some(text)
                } else {
                    None
                }
            })
        }
    }

    fn user_message(text: &str) -> Value {
        text_message("user", text)
    }

    /// The test messages carry no tool calls, so a checkpoint never finds
    /// ids it dropped and leaves all state alone.
    fn no_tool_ids(_: &Value) -> Vec<String> {
        Vec::new()
    }

    fn assistant_message(text: &str) -> Value {
        text_message("assistant", text)
    }

    fn text_message(role: &str, text: &str) -> Value {
        serde_json::json!({
            "role": role,
            "content": [{"type": "text", "text": text}]
        })
    }

    fn claim_id(dir: &Path, id: MakiId) -> SessionClaim {
        SessionClaim::acquire_in(id, dir).expect(UNCLAIMED)
    }

    fn claim_for(dir: &Path, session: &TestSession) -> SessionClaim {
        claim_id(dir, session.id)
    }

    fn claim_in(dir: &StateDir, session: &TestSession) -> SessionClaim {
        SessionClaim::acquire(session.id, dir).expect(UNCLAIMED)
    }

    fn claim_new_id(dir: &StateDir) -> SessionClaim {
        SessionClaim::acquire(MakiId::generate(), dir).expect(UNCLAIMED)
    }

    fn write_legacy_jsonl(path: &Path, session: &TestSession) {
        let mut file = std::fs::File::create(path).unwrap();
        write_full_session(&mut file, session).unwrap();
    }

    fn append_raw_msg(path: &Path, message: Value) {
        let record = serde_json::to_string(&serde_json::json!({"t":"msg","d": message})).unwrap();
        let mut file = OpenOptions::new().append(true).open(path).unwrap();
        file.write_all(record.as_bytes()).unwrap();
        file.write_all(b"\n").unwrap();
    }

    /// Compaction reaches the UI's writer as a smaller snapshot through
    /// `checkpoint`, and the state its dropped turns held must not ride the
    /// rewrite and every later archive.
    #[test]
    fn checkpoint_adoption_drops_state_orphaned_by_compaction() {
        fn ids(m: &Value) -> Vec<String> {
            m.as_str().into_iter().map(str::to_owned).collect()
        }
        let mut plain: TestSession = Session::new("model", "/p");
        plain.push_message("gone".into());
        plain.push_message("kept".into());
        plain.insert_tool_output("gone".into(), Arc::new(Value::Null));
        plain.insert_tool_output("kept".into(), Arc::new(Value::Null));
        let mut session = Arc::new(plain);
        let snapshot = HistorySnapshot::new(vec![Value::from("kept")]);
        let meta = session.meta.clone();

        Session::checkpoint(&mut session, Some(&snapshot), meta, Value::Null, ids);

        assert!(session.tool_outputs().contains_key("kept"));
        assert!(!session.tool_outputs().contains_key("gone"));
    }

    /// Compaction adopts a shorter snapshot, and any state no remaining turn
    /// reaches goes with it: otherwise it rides every rewrite and archive.
    #[test]
    fn checkpoint_adoption_prunes_orphans_after_compaction() {
        fn ids(m: &Value) -> Vec<String> {
            m.as_str().into_iter().map(str::to_owned).collect()
        }
        let mut plain: TestSession = Session::new("model", "/p");
        plain.push_message("kept".into());
        plain.push_message("dropped".into());
        plain.insert_tool_output("kept".into(), Arc::new(Value::Null));
        plain.insert_tool_output("orphan".into(), Arc::new(Value::Null));
        let mut session = Arc::new(plain);
        let snapshot = HistorySnapshot::new(vec![Value::from("kept")]);
        let meta = session.meta.clone();

        Session::checkpoint(&mut session, Some(&snapshot), meta, Value::Null, ids);

        assert!(session.tool_outputs().contains_key("kept"));
        assert!(!session.tool_outputs().contains_key("orphan"));
    }

    /// A finished run whose id no remaining turn names as a call: a
    /// workflow session's synthetic id, which no ToolDone matches. Its
    /// transcript, listing and inner outputs are unreachable after a
    /// compaction shrink, so all of it goes — `has_orphan_tool_state` must
    /// not count a finished run live merely because it is still listed,
    /// or it rides every rewrite and archive forever.
    #[test]
    fn checkpoint_adoption_prunes_a_finished_task_compaction_dropped() {
        fn ids(m: &Value) -> Vec<String> {
            m.as_str().into_iter().map(str::to_owned).collect()
        }
        let mut plain: TestSession = Session::new("model", "/p");
        plain.push_message("kept".into());
        plain.push_message("dropped".into());
        plain.subagent_messages.insert(
            "task-done".into(),
            Arc::new(vec![Value::from("inner-tool")]),
        );
        plain.subagents.push(StoredSubagent {
            tool_use_id: "task-done".into(),
            name: "worker".into(),
            model: None,
            thinking: None,
            fast: false,
            plugin: None,
            cost: None,
            started_at: None,
            ended_at: Some(1),
        });
        plain.insert_tool_output("task-done".into(), Arc::new(Value::Null));
        plain.insert_tool_output("inner-tool".into(), Arc::new(Value::Null));
        let mut session = Arc::new(plain);
        let snapshot = HistorySnapshot::new(vec![Value::from("kept")]);
        let meta = session.meta.clone();

        Session::checkpoint(&mut session, Some(&snapshot), meta, Value::Null, ids);

        assert!(
            !session.subagent_messages().contains_key("task-done"),
            "unreachable finished task transcript must prune"
        );
        assert!(
            session.subagents().is_empty(),
            "unreachable finished task must leave the listing"
        );
        assert!(
            !session.tool_outputs().contains_key("task-done"),
            "unreachable finished task output must prune"
        );
        assert!(
            !session.tool_outputs().contains_key("inner-tool"),
            "unreachable finished task inner output must prune"
        );
    }

    /// A task moved to the background saves its transcript only when the
    /// prompt ends, so its ids stay unreachable from the log while it runs.
    /// Pruning the ids an append lost (none) instead of everything
    /// unreachable keeps it alive across its parent's turns.
    #[test]
    fn checkpoint_adoption_keeps_state_of_runs_beside_the_chat() {
        fn ids(m: &Value) -> Vec<String> {
            m.as_str().into_iter().map(str::to_owned).collect()
        }
        let mut plain: TestSession = Session::new("model", "/p");
        plain.push_message("turn-one".into());
        plain
            .subagent_messages
            .insert("live-task".into(), Arc::new(vec![Value::from("live-tool")]));
        plain.subagents.push(StoredSubagent {
            tool_use_id: "live-task".into(),
            name: "live".into(),
            model: None,
            thinking: None,
            fast: false,
            plugin: None,
            cost: None,
            started_at: None,
            ended_at: None,
        });
        plain.insert_tool_output("live-task".into(), Arc::new(Value::Null));
        plain.insert_tool_output("live-tool".into(), Arc::new(Value::Null));
        let mut session = Arc::new(plain);
        let snapshot = HistorySnapshot::new(vec![Value::from("turn-one"), Value::from("turn-two")]);
        let meta = session.meta.clone();

        Session::checkpoint(&mut session, Some(&snapshot), meta, Value::Null, ids);

        assert!(session.subagent_messages.contains_key("live-task"));
        assert!(session.tool_outputs().contains_key("live-task"));
        assert!(session.tool_outputs().contains_key("live-tool"));
    }

    /// A shrink (compaction/rewind) must not drop a background run's
    /// transcript while its tab is still listed: `retain_live_tool_ids` and
    /// `prune_orphans` keep every listed subagent, not just plugin ones.
    /// Regression: both filtered to `plugin.is_some()`, so a shrink silently
    /// lost a live background transcript and orphaned its tool outputs.
    #[test]
    fn checkpoint_shrink_keeps_background_run_beside_the_chat() {
        fn ids(m: &Value) -> Vec<String> {
            m.as_str().into_iter().map(str::to_owned).collect()
        }
        let mut plain: TestSession = Session::new("model", "/p");
        plain.push_message("turn-one".into());
        plain.push_message("turn-two".into());
        plain
            .subagent_messages
            .insert("live-task".into(), Arc::new(vec![Value::from("live-tool")]));
        plain.subagents.push(StoredSubagent {
            tool_use_id: "live-task".into(),
            name: "live".into(),
            model: None,
            thinking: None,
            fast: false,
            plugin: None,
            cost: None,
            started_at: None,
            ended_at: None,
        });
        plain.insert_tool_output("live-task".into(), Arc::new(Value::Null));
        plain.insert_tool_output("live-tool".into(), Arc::new(Value::Null));
        plain.insert_tool_output("orphan".into(), Arc::new(Value::Null));
        let mut session = Arc::new(plain);
        // Shrink while keeping the first turn; the background run is not in
        // the log, so only the listed-subagent keep-set saves it.
        let snapshot = HistorySnapshot::new(vec![Value::from("turn-one")]);
        let meta = session.meta.clone();

        Session::checkpoint(&mut session, Some(&snapshot), meta, Value::Null, ids);

        assert!(session.subagent_messages.contains_key("live-task"));
        assert!(session.tool_outputs().contains_key("live-task"));
        assert!(session.tool_outputs().contains_key("live-tool"));
        assert!(!session.tool_outputs().contains_key("orphan"));
    }

    /// A subagent that compacts on its own replaces its transcript, and
    /// nothing reads a replaced copy again, so the outputs only it used go
    /// with it instead of riding every later archive.
    #[test]
    fn subagent_compaction_drops_the_outputs_it_lost() {
        fn ids(m: &Value) -> Vec<String> {
            m.as_str().into_iter().map(str::to_owned).collect()
        }
        let mut session: TestSession = Session::new("model", "/p");
        session.set_subagent_messages(
            "sub-1".into(),
            vec![Value::from("gone"), Value::from("kept")],
            ids,
        );
        session.insert_tool_output("gone".into(), Arc::new(Value::Null));
        session.insert_tool_output("kept".into(), Arc::new(Value::Null));

        session.set_subagent_messages("sub-1".into(), vec![Value::from("kept")], ids);
        assert!(!session.tool_outputs().contains_key("gone"));
        assert!(session.tool_outputs().contains_key("kept"));

        session.set_subagent_messages(
            "sub-1".into(),
            vec![Value::from("kept"), Value::from("more")],
            ids,
        );
        assert!(session.tool_outputs().contains_key("kept"));
    }

    #[test]
    fn prune_orphans_drops_unreachable_tool_state() {
        fn ids(m: &Value) -> Vec<String> {
            vec![m.as_str().unwrap().to_owned()]
        }
        fn subagent(id: &str, plugin: Option<&str>, ended_at: Option<u64>) -> StoredSubagent {
            StoredSubagent {
                tool_use_id: id.into(),
                name: "sub".into(),
                model: None,
                thinking: None,
                fast: false,
                plugin: plugin.map(Arc::from),
                cost: None,
                started_at: None,
                ended_at,
            }
        }

        let mut session: TestSession = Session::new("model", "/p");
        session.push_message("task-live".into());
        for (task, tool) in [
            ("task-live", "sub-tool"),
            ("task-stale", "stale-sub-tool"),
            ("session-monitor", "monitor-tool"),
            ("plugin-done", "plugin-tool"),
            ("ghost", "ghost-tool"),
        ] {
            session
                .subagent_messages
                .insert(task.into(), Arc::new(vec![tool.into()]));
        }
        session.set_subagents(vec![
            subagent("task-live", None, None),
            subagent("task-stale", None, Some(1)),
            subagent("session-monitor", Some("ci"), None),
            // Finished plugin run beside the chat: its call never enters
            // the log, so compaction/rewind cannot orphan it, and
            // `has_orphan_tool_state` counts it live. It must survive.
            subagent("plugin-done", Some("ci"), Some(1)),
        ]);
        for id in [
            "task-live",
            "sub-tool",
            "task-stale",
            "stale-sub-tool",
            "monitor-tool",
            "plugin-done",
            "plugin-tool",
            "ghost",
            "ghost-tool",
            "orphan",
        ] {
            session.insert_tool_output(id.into(), Arc::new(Value::Null));
        }

        session.prune_orphans(ids);

        // Running listed runs stay (live, plugin monitor), as does a
        // finished plugin run beside the chat; a finished non-plugin
        // listed run whose call is gone, an unlisted `ghost`, and their
        // outputs drop.
        let mut transcripts: Vec<_> = session.subagent_messages().keys().collect();
        transcripts.sort();
        assert_eq!(transcripts, ["plugin-done", "session-monitor", "task-live"]);
        let subagent_ids: Vec<_> = session
            .subagents()
            .iter()
            .map(|sa| sa.tool_use_id.as_str())
            .collect();
        assert_eq!(
            subagent_ids,
            ["task-live", "session-monitor", "plugin-done"]
        );
        let mut outputs: Vec<_> = session.tool_outputs().keys().cloned().collect();
        outputs.sort();
        assert_eq!(
            outputs,
            [
                "monitor-tool",
                "plugin-done",
                "plugin-tool",
                "sub-tool",
                "task-live"
            ]
        );
    }

    #[test]
    fn roundtrip_save_load() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut session: TestSession =
            Session::new("anthropic/claude-sonnet-4", "/home/test/project");
        session.push_message(user_message("hello"));
        session.set_subagent_messages(
            "tool-1".into(),
            vec![user_message("sub-prompt"), assistant_message("sub-reply")],
            no_tool_ids,
        );
        session.save_to(&claim_for(dir, &session), dir).unwrap();

        let loaded = TestSession::load_from(session.id, dir).unwrap();
        assert_eq!(loaded.id, session.id);
        assert_eq!(loaded.model, "anthropic/claude-sonnet-4");
        assert_eq!(loaded.cwd, "/home/test/project");
        assert_eq!(loaded.messages().len(), 1);
        assert_eq!(loaded.version, SESSION_VERSION);
        assert_eq!(loaded.subagent_messages["tool-1"].len(), 2);
    }

    /// Regression: the load funnels parse through a file mapping so the raw
    /// JSONL bytes ride as evictable file pages instead of anonymous heap. The
    /// mapped path must return the same session the buffered one did.
    #[test]
    fn load_parses_a_mapped_session_file() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut session: TestSession = Session::new("anthropic/claude-sonnet-4", "/project");
        session.push_message(user_message("mapped hello"));
        session.insert_tool_output("toolu_1".into(), Arc::new(json!({"text": "out"})));
        session.save_to(&claim_for(dir, &session), dir).unwrap();

        let loaded = TestSession::load_from(session.id, dir).unwrap();
        assert_eq!(loaded.messages().len(), 1);
        assert_eq!(loaded.messages()[0], user_message("mapped hello"));
        assert_eq!(loaded.tool_outputs()["toolu_1"], Arc::new(json!({"text": "out"})));
    }

    /// A file with no length has no mapping: the fallback must take it and
    /// answer with the same error the buffered path always did, not a panic or
    /// a silently empty session.
    #[test]
    fn an_unmappable_session_file_falls_back_to_the_buffered_reader() {
        let tmp = TempDir::new().unwrap();
        let session: TestSession = Session::new("anthropic/claude-sonnet-4", "/project");
        let path = jsonl_path(tmp.path(), session.id);
        std::fs::write(&path, b"").unwrap();

        let error = TestSession::read_only_from(session.id, tmp.path()).unwrap_err();
        assert!(
            matches!(error, super::SessionError::Storage(StorageError::NotFound(_)))
                || matches!(error, super::SessionError::MissingHeader { .. }),
            "an empty session file must still fail the documented way: {error:?}"
        );
    }

    /// The rewind picker's archive reads travel the same mapping: a sealed
    /// window has to load whole, from its archive file.
    #[test]
    fn archive_in_loads_a_mapped_archive_file() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut session: TestSession = Session::new("anthropic/claude-sonnet-4", "/project");
        session.push_message(user_message("sealed away"));
        let archive_dir = dir.join(super::ARCHIVE_DIR).join(session.id.to_string());
        std::fs::create_dir_all(&archive_dir).unwrap();
        write_full_session(
            &mut std::fs::File::create(archive_dir.join("3.jsonl")).unwrap(),
            &session,
        )
        .unwrap();

        let loaded = TestSession::archive_in(session.id, 3, dir).unwrap().unwrap();
        assert_eq!(loaded.messages(), session.messages());
    }

    /// The mapping must tolerate what a torn flush leaves behind the last
    /// good record: a non-UTF8 line and a partial final line. Those bytes ride
    /// the mapped file, not a BufReader, and the same skip-and-drop rule the
    /// buffered path always used has to hold.
    #[test]
    fn a_mapped_jsonl_file_drops_a_non_utf8_and_partial_tail() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut session: TestSession = Session::new("anthropic/claude-sonnet-4", "/project");
        session.push_message(user_message("before the tail"));
        session.save_to(&claim_for(dir, &session), dir).unwrap();

        let path = jsonl_path(dir, session.id);
        let mut file = OpenOptions::new().append(true).open(&path).unwrap();
        file.write_all(b"{\xff\xfe not json}\n").unwrap();
        file.write_all(b"{\"t\":\"msg\"").unwrap();
        file.sync_all().unwrap();
        drop(file);

        let loaded = TestSession::load_from(session.id, dir).unwrap();
        assert_eq!(loaded.messages(), [user_message("before the tail")]);
    }

    /// Regression for the in-place rollback `set_len`: sessions are read
    /// through a file mapping, so a failed append that shrinks the live log
    /// takes pages out from under that mapping. The rollback has to land a new
    /// inode holding the last good prefix, leaving the old one whole for any
    /// reader already mapped.
    #[cfg(unix)]
    #[test]
    fn a_failed_append_rolls_back_by_replacing_the_mapped_file() {
        use std::os::unix::fs::MetadataExt;
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut session: TestSession = Session::new("anthropic/claude-sonnet-4", "/project");
        session.push_message(user_message("kept"));
        let mut log = SessionLog::rewrite(dir, &claim_for(dir, &session), &session).unwrap();
        let path = jsonl_path(dir, session.id);
        let good_len = fs::metadata(&path).unwrap().len();
        let inode_before = fs::metadata(&path).unwrap().ino();

        // The partial tail a failed append leaves past the cursor.
        let mut file = OpenOptions::new().append(true).open(&path).unwrap();
        file.write_all(b"{\"t\":\"msg\"").unwrap();
        file.sync_all().unwrap();
        drop(file);

        log.roll_back_to_last_record().unwrap();
        let after = fs::metadata(&path).unwrap();
        assert_eq!(after.len(), good_len, "rollback restores the last record");
        assert_ne!(
            after.ino(),
            inode_before,
            "rollback must replace the file, never truncate it under a mapping"
        );
        assert!(
            !path.with_extension("jsonl.rollback").exists(),
            "the rollback temp file must be renamed away"
        );
        let loaded = TestSession::load_from(session.id, dir).unwrap();
        assert_eq!(loaded.messages(), [user_message("kept")]);
    }

    /// The symbol lives in the meta record, so both writes a session makes
    /// have to carry it: the rewrite that first lands it and the appends
    /// after it, which is what a run that sets it mid-turn produces.
    #[test]
    fn a_set_symbol_survives_the_rewrite_and_the_appends_after_it() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut session: TestSession = Session::new("anthropic/claude-sonnet-4", "/project");
        let claim = claim_for(dir, &session);
        session.push_message(user_message("before the symbol"));
        session.save_to(&claim, dir).unwrap();

        assert!(session.set_symbol("🦀".to_string()), "the first symbol is taken");
        assert!(
            !session.set_symbol("🐦".to_string()),
            "a second symbol leaves the first one alone"
        );
        session.push_message(assistant_message("after the symbol"));
        claim.persist(&session).unwrap();
        claim.persist_flush_meta(&session).unwrap();

        let loaded = TestSession::load_from(session.id, dir).unwrap();
        assert_eq!(loaded.symbol.as_deref(), Some("🦀"));
        assert_eq!(loaded.messages().len(), 2);
        let listed = TestSession::list_all_in(dir).unwrap();
        let row = listed
            .iter()
            .find(|s| s.id == session.id)
            .expect("the session is listed");
        assert_eq!(
            row.symbol.as_deref(),
            Some("🦀"),
            "the picker reads the symbol off the last meta record"
        );
    }

    #[test]
    fn roundtrip_usage_by_spec() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut session: TestSession = Session::new("anthropic/claude-sonnet-4", "/project");
        session.add_model_usage(
            "claude-sonnet-4",
            "anthropic",
            super::StoredTokenUsage {
                input: 100,
                output: 20,
                cache_creation: 5,
                cache_read: 40,
                cost: Some(SONNET_COST),
                ..Default::default()
            },
        );
        session.add_model_usage(
            "claude-haiku-4",
            "anthropic",
            super::StoredTokenUsage {
                input: 30,
                output: 10,
                cost: Some(HAIKU_COST),
                ..Default::default()
            },
        );
        session.save_to(&claim_for(dir, &session), dir).unwrap();

        let loaded = TestSession::load_from(session.id, dir).unwrap();
        let sonnet = &loaded.usage_by_spec()["anthropic/claude-sonnet-4"];
        assert_eq!(sonnet.input, 100);
        assert_eq!(sonnet.output, 20);
        assert_eq!(sonnet.cache_read, 40);
        assert_eq!(sonnet.total_input(), 145);
        assert_eq!(sonnet.cost, Some(SONNET_COST));
        assert_eq!(
            loaded.usage_by_spec()["anthropic/claude-haiku-4"].total(),
            40
        );
        assert_eq!(
            loaded.usage_by_spec()["anthropic/claude-haiku-4"].cost,
            Some(HAIKU_COST)
        );
    }

    /// Two providers serving one model id must stay two rows, so spend from one
    /// never lands under the other - the whole reason rows are keyed by spec.
    #[test]
    fn same_model_on_two_providers_stays_two_rows() {
        let mut session: TestSession = Session::new("anthropic/claude-sonnet-4", "/project");
        session.add_model_usage("claude-sonnet-4", "anthropic", usage(100, None));
        session.add_model_usage("claude-sonnet-4", "cliproxy", usage(30, None));
        assert_eq!(session.usage_by_spec().len(), 2);
        assert_eq!(
            session.usage_by_spec()["anthropic/claude-sonnet-4"].input,
            100
        );
        assert_eq!(
            session.usage_by_spec()["cliproxy/claude-sonnet-4"].input,
            30
        );
    }

    /// A per-model entry accumulates every turn for the life of the session.
    /// It has to keep counting past u32::MAX and round-trip that value, so a
    /// long `/usage` history never saturates.
    #[test]
    fn per_model_usage_counts_past_u32_max_and_roundtrips() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut session: TestSession = Session::new("anthropic/claude-sonnet-4", "/project");
        let mut acc = super::StoredTokenUsage {
            input: u32::MAX as u64,
            ..Default::default()
        };
        acc += super::StoredTokenUsage {
            input: 1_000,
            ..Default::default()
        };
        assert_eq!(acc.total(), u32::MAX as u64 + 1_000);
        session.add_model_usage("claude-sonnet-4", "anthropic", acc);
        session.save_to(&claim_for(dir, &session), dir).unwrap();

        let loaded = TestSession::load_from(session.id, dir).unwrap();
        assert_eq!(
            loaded.usage_by_spec()["anthropic/claude-sonnet-4"].total(),
            u32::MAX as u64 + 1_000
        );
    }

    /// A turn that reports no price must not erase what was already billed.
    #[test_case(None, None, None ; "unpriced_stays_unpriced")]
    #[test_case(None, Some(SONNET_COST), Some(SONNET_COST) ; "first_price_starts_the_total")]
    #[test_case(Some(SONNET_COST), Some(HAIKU_COST), Some(SONNET_COST + HAIKU_COST) ; "priced_turns_accumulate")]
    #[test_case(Some(SONNET_COST), None, Some(SONNET_COST) ; "unpriced_turn_keeps_the_total")]
    fn add_cost_only_grows_a_total(
        mut total: Option<f64>,
        addend: Option<f64>,
        expected: Option<f64>,
    ) {
        super::add_cost(&mut total, addend);
        assert_eq!(total, expected);
    }

    fn usage(input: u64, cost: Option<f64>) -> super::StoredTokenUsage {
        super::StoredTokenUsage {
            input,
            cost,
            ..Default::default()
        }
    }

    fn saved_usage_by_spec(dir: &Path, id: MakiId) -> Value {
        let text = fs::read_to_string(jsonl_path(dir, id)).unwrap();
        let meta = text
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .find(|record| record["t"] == "meta")
            .expect("saved session has a meta record");
        meta["usage_by_spec"].clone()
    }

    /// Session files predate `cost`, so an entry without the key loads unpriced
    /// with its counters intact, and saving it back must not mint one: older
    /// builds still read these files.
    #[test]
    fn legacy_usage_entry_loads_unpriced_and_stays_that_way_on_disk() {
        let id: MakiId = LEGACY_HEX_ID.parse().unwrap();
        let json = format!(
            r#"{{"t":"header","v":2,"id":"{LEGACY_HEX_ID}","model":"m","cwd":"/","created_at":0}}
{{"t":"meta","title":"t","token_usage":null,"updated_at":0,"usage_by_model":{{"m":{{"input":7,"output":3}}}}}}"#
        );
        let tmp = TempDir::new().unwrap();
        fs::write(tmp.path().join(format!("{LEGACY_HEX_ID}.jsonl")), json).unwrap();

        let mut loaded = TestSession::load_from(id, tmp.path()).unwrap();
        let entry = loaded.usage_by_spec()["m"];
        assert_eq!(entry.cost, None, "no key means unpriced, not free");
        assert_eq!((entry.input, entry.output), (7, 3));

        let dir = tmp.path().join("rewritten");
        fs::create_dir(&dir).unwrap();
        loaded.save_to(&claim_for(&dir, &loaded), &dir).unwrap();
        assert!(
            saved_usage_by_spec(&dir, id)["m"].get("cost").is_none(),
            "an unpriced entry writes no cost key"
        );
    }

    /// What a turn billed is written verbatim, read back verbatim, and keeps
    /// adding up after a reload. A later unpriced turn must not throw away what
    /// the earlier ones paid.
    #[test]
    fn recorded_costs_survive_a_reload_and_keep_adding_up() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut session: TestSession = Session::new("anthropic/claude-sonnet-4", "/project");
        session.add_model_usage(
            "claude-sonnet-4",
            "anthropic",
            usage(100, Some(SONNET_COST)),
        );
        session.add_model_usage("claude-haiku-4", "anthropic", usage(30, None));
        session.save_to(&claim_for(dir, &session), dir).unwrap();

        let on_disk = saved_usage_by_spec(dir, session.id);
        assert_eq!(
            on_disk["anthropic/claude-sonnet-4"]["cost"],
            Value::from(SONNET_COST)
        );

        let mut loaded = TestSession::load_from(session.id, dir).unwrap();
        loaded.add_model_usage("claude-sonnet-4", "anthropic", usage(50, None));
        loaded.add_model_usage("claude-haiku-4", "anthropic", usage(10, Some(HAIKU_COST)));

        let sonnet = loaded.usage_by_spec()["anthropic/claude-sonnet-4"];
        assert_eq!((sonnet.input, sonnet.cost), (150, Some(SONNET_COST)));
        let haiku = loaded.usage_by_spec()["anthropic/claude-haiku-4"];
        assert_eq!((haiku.input, haiku.cost), (40, Some(HAIKU_COST)));
    }

    #[test]
    fn usage_by_spec_absent_on_legacy_session() {
        let id: MakiId = LEGACY_HEX_ID.parse().unwrap();
        let json = format!(
            r#"{{"t":"header","v":2,"id":"{LEGACY_HEX_ID}","model":"m","cwd":"/","created_at":0}}
{{"t":"meta","title":"t","token_usage":null,"updated_at":0}}"#
        );
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join(format!("{LEGACY_HEX_ID}.jsonl"));
        fs::write(&path, json).unwrap();
        let loaded = TestSession::load_from(id, tmp.path()).unwrap();
        assert!(loaded.usage_by_spec().is_empty());
    }

    /// A pre-spec session resumed under a provider: its bare rows gain that
    /// provider's prefix, even when the model id itself holds a slash - the
    /// legacy field name is the marker that the whole key is a bare id.
    #[test]
    fn legacy_bare_rows_gain_the_session_provider_on_load() {
        let id: MakiId = LEGACY_HEX_ID.parse().unwrap();
        let json = format!(
            r#"{{"t":"header","v":2,"id":"{LEGACY_HEX_ID}","model":"nvidia/openai/gpt-oss-120b","cwd":"/","created_at":0}}
{{"t":"meta","title":"t","token_usage":null,"updated_at":0,"usage_by_model":{{"openai/gpt-oss-120b":{{"input":7,"output":3}}}}}}"#
        );
        let tmp = TempDir::new().unwrap();
        fs::write(tmp.path().join(format!("{LEGACY_HEX_ID}.jsonl")), json).unwrap();

        let loaded = TestSession::load_from(id, tmp.path()).unwrap();
        let usage = &loaded.usage_by_spec()["nvidia/openai/gpt-oss-120b"];
        assert_eq!((usage.input, usage.output), (7, 3));
        assert_eq!(loaded.usage_by_spec().len(), 1);
    }

    /// The resumed session keeps spending on the same model: the re-keyed
    /// row and the new turns land in one row instead of splitting the
    /// model's spend across two.
    #[test]
    fn resumed_spending_merges_into_the_rekeyed_row() {
        let id: MakiId = LEGACY_HEX_ID.parse().unwrap();
        let json = format!(
            r#"{{"t":"header","v":2,"id":"{LEGACY_HEX_ID}","model":"anthropic/claude-sonnet-4","cwd":"/","created_at":0}}
{{"t":"meta","title":"t","token_usage":null,"updated_at":0,"usage_by_model":{{"claude-sonnet-4":{{"input":7,"output":3}}}}}}"#
        );
        let tmp = TempDir::new().unwrap();
        fs::write(tmp.path().join(format!("{LEGACY_HEX_ID}.jsonl")), json).unwrap();

        let mut loaded = TestSession::load_from(id, tmp.path()).unwrap();
        loaded.add_model_usage("claude-sonnet-4", "anthropic", usage(5, None));

        let rows = loaded.usage_by_spec();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows["anthropic/claude-sonnet-4"].input, 12);
    }

    /// `subagents` and `usage_by_model` moved off `SessionMeta` onto the
    /// session, which must not move them in the file: they were flattened into
    /// the meta record and they still sit there.
    #[test]
    fn session_owned_fields_keep_their_place_in_the_meta_record() {
        let id: MakiId = LEGACY_HEX_ID.parse().unwrap();
        let meta_line = concat!(
            r#"{"t":"meta","title":"t","token_usage":null,"updated_at":0,"fast":true,"#,
            r#""subagents":[{"tool_use_id":"t1","name":"child"}],"#,
            r#""usage_by_model":{"m":{"input":7,"output":3}}}"#,
        );
        let json = format!(
            r#"{{"t":"header","v":2,"id":"{LEGACY_HEX_ID}","model":"m","cwd":"/","created_at":0}}
{meta_line}"#
        );
        let tmp = TempDir::new().unwrap();
        fs::write(tmp.path().join(format!("{LEGACY_HEX_ID}.jsonl")), json).unwrap();

        let mut loaded = TestSession::load_from(id, tmp.path()).unwrap();
        assert_eq!(loaded.subagents()[0].name, "child");
        assert_eq!(loaded.usage_by_spec()["m"].total(), 10);
        assert!(loaded.meta.fast, "flattened meta still parses alongside");

        let dir = tmp.path().join("rewritten");
        fs::create_dir(&dir).unwrap();
        loaded.save_to(&claim_for(&dir, &loaded), &dir).unwrap();
        let reloaded = TestSession::load_from(id, &dir).unwrap();
        assert_same_session(&reloaded, &loaded);
        assert_eq!(reloaded.subagents(), loaded.subagents());
        assert_eq!(reloaded.usage_by_spec(), loaded.usage_by_spec());
    }

    /// A fork opens with the conversation it copied, in the directory that
    /// asked for it, owing nothing for the turns it did not run.
    #[test]
    fn fork_carries_the_transcript_and_none_of_the_spending() {
        const FORK_CWD: &str = "/project/fork";
        const TOOL_ID: &str = "tool-1";
        let mut session: TestSession = Session::new("m", "/project");
        session.push_message(user_message("first"));
        session.insert_tool_output(TOOL_ID.into(), Arc::new(Value::from("out")));
        session.token_usage = Value::from(1_000);
        session.add_model_usage("m", "p", usage(1_000, Some(SONNET_COST)));
        let id = MakiId::generate();
        let tmp = TempDir::new().unwrap();

        let forked = session
            .fork(id, FORK_CWD, &StateDir::from_path(tmp.path().to_path_buf()))
            .unwrap();

        assert_eq!(forked.id, id);
        assert_eq!(forked.cwd, FORK_CWD);
        assert_eq!(forked.messages().len(), 1);
        assert!(forked.tool_outputs().contains_key(TOOL_ID));
        assert_eq!(forked.token_usage, Value::default());
        assert!(forked.usage_by_spec().is_empty());
    }

    /// A fork runs beside the original, so it leaves the queue to the original
    /// and plans in a file of its own, starting from the plan so far if there
    /// is one.
    #[test_case(Some(FORK_PLAN) ; "written_plan_is_copied")]
    #[test_case(None ; "unwritten_plan_gets_a_fresh_path")]
    fn fork_shares_neither_the_queue_nor_the_plan_file(plan: Option<&str>) {
        let tmp = TempDir::new().unwrap();
        let original_plan = tmp.path().join("original.md");
        if let Some(plan) = plan {
            fs::write(&original_plan, plan).unwrap();
        }
        let mut session: TestSession = Session::new("m", "/project");
        session.meta.queued_messages = vec![QUEUED_PROMPT.into()];
        session.meta.plan_path = Some(original_plan.to_string_lossy().into_owned());

        let forked = session
            .fork(
                MakiId::generate(),
                "/project",
                &StateDir::from_path(tmp.path().to_path_buf()),
            )
            .unwrap();

        assert!(forked.meta.queued_messages.is_empty());
        let fork_plan = PathBuf::from(forked.meta.plan_path.unwrap());
        assert_ne!(fork_plan, original_plan);
        assert_eq!(fs::read_to_string(&fork_plan).ok().as_deref(), plan);
    }

    #[test]
    fn roundtrip_jsonl_incremental() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut session: TestSession = Session::new("m", "/project");
        session.push_message(user_message("first"));

        let mut log = SessionLog::rewrite(dir, &claim_for(dir, &session), &session).unwrap();

        session.push_message(assistant_message("reply"));
        session.push_message(user_message("second"));
        session.tool_outputs.insert(
            "tool-1".into(),
            Arc::new(serde_json::json!({"result": "ok"})),
        );
        session
            .subagent_messages
            .insert("sub-1".into(), Arc::new(vec![user_message("sub-prompt")]));
        log.append(&claim_for(dir, &session), &session).unwrap();

        Arc::make_mut(session.subagent_messages.get_mut("sub-1").unwrap())
            .push(assistant_message("sub-reply"));
        session
            .subagent_messages
            .insert("sub-2".into(), Arc::new(vec![user_message("sub-2-prompt")]));
        log.append(&claim_for(dir, &session), &session).unwrap();

        let loaded = TestSession::load_from(session.id, dir).unwrap();
        assert_eq!(loaded.messages().len(), 3);
        assert_eq!(loaded.tool_outputs().len(), 1);
        assert!(loaded.tool_outputs().contains_key("tool-1"));
        assert_eq!(loaded.subagent_messages["sub-1"].len(), 2);
        assert_eq!(loaded.subagent_messages["sub-2"].len(), 1);
    }

    /// The mirror re-adopts the run's snapshot on every checkpoint; that must
    /// not erase the void minted by a same-frame in-place replacement, or the
    /// writer appends onto a stale prefix and persists a mixed transcript.
    #[test]
    fn snapshot_adoption_does_not_erase_a_local_rewrite() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut session: Arc<TestSession> = Arc::new(Session::new("m", "/project"));
        let run = HistorySnapshot {
            epoch: next_epoch(),
            messages: Arc::new(vec![user_message("hi")]),
            frame: None,
            tools: None,
            title_source: None,
        };
        let meta = session.meta.clone();
        Session::checkpoint(
            &mut session,
            Some(&run),
            meta.clone(),
            Value::Null,
            no_tool_ids,
        );
        Arc::make_mut(&mut session).set_subagent_messages(
            "sub-1".into(),
            vec![user_message("old")],
            no_tool_ids,
        );
        let mut log = SessionLog::rewrite(dir, &claim_for(dir, &session), &session).unwrap();

        Arc::make_mut(&mut session).set_subagent_messages(
            "sub-1".into(),
            vec![user_message("new")],
            no_tool_ids,
        );
        let advanced = HistorySnapshot {
            epoch: run.epoch,
            messages: Arc::new(vec![user_message("hi"), assistant_message("reply")]),
            frame: None,
            tools: None,
            title_source: None,
        };
        Session::checkpoint(
            &mut session,
            Some(&advanced),
            meta,
            Value::Null,
            no_tool_ids,
        );
        write_through(&mut log, dir, &session);

        let loaded = TestSession::load_from(session.id, dir).unwrap();
        assert_same_session(&loaded, &session);
    }

    fn frame_with_system(system: &str) -> StoredFrame {
        StoredFrame::new(
            system.into(),
            "hash".into(),
            Some(PromptFacts {
                date: "2026-10-02".into(),
                cwd: "/project".into(),
                model: "m".into(),
                instructions: " \n".into(),
                hints: BTreeMap::from([("memory/tags".into(), "rust, cache".into())]),
            }),
            Vec::new(),
        )
    }

    /// The agent sets a frame, or grows it with late MCP tools, without adding
    /// a message. That snapshot still has to reach disk, or a resumed session
    /// sends tools its thinking was never signed under. A frame that stayed
    /// the same is not written again when the next message comes.
    #[test]
    fn frame_only_snapshots_are_checkpointed_and_appended() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut produced = HistorySnapshot::new(vec![user_message("hi")]);
        let mut session: Arc<TestSession> = Arc::new(Session::new("m", "/project"));
        let meta = session.meta.clone();
        Session::checkpoint(
            &mut session,
            Some(&produced),
            meta.clone(),
            Value::Null,
            no_tool_ids,
        );
        let mut log = SessionLog::rewrite(dir, &claim_for(dir, &session), &session).unwrap();

        let mut frame = frame_with_system(FRAME_SYSTEM);
        for name in LATE_MCP_TOOLS {
            frame
                .mcp_tools
                .push(json!({"name": name, "input_schema": {"type": "object"}}));
            produced.frame = Some(Arc::new(frame.clone()));
            Session::checkpoint(
                &mut session,
                Some(&produced),
                meta.clone(),
                Value::Null,
                no_tool_ids,
            );
            log.append(&claim_for(dir, &session), &session).unwrap();
        }
        produced.messages = Arc::new(vec![user_message("hi"), assistant_message("reply")]);
        Session::checkpoint(
            &mut session,
            Some(&produced),
            meta,
            Value::Null,
            no_tool_ids,
        );
        log.append(&claim_for(dir, &session), &session).unwrap();

        let raw = fs::read_to_string(jsonl_path(dir, session.id)).unwrap();
        assert_eq!(raw.matches(FRAME_TAG).count(), LATE_MCP_TOOLS.len());
        let loaded = TestSession::load_from(session.id, dir).unwrap();
        assert_same_session(&loaded, &session);
    }

    /// Compaction drops the frame and may set the next one before the writer
    /// runs. An append cannot erase a frame record, so the log must never let
    /// the old one win on load.
    #[test_case(None ; "dropped_loads_none")]
    #[test_case(Some(NEXT_FRAME_SYSTEM) ; "replaced_after_a_drop_loads_the_new_one")]
    fn a_dropped_frame_is_never_resurrected_by_the_log(next_system: Option<&str>) {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut session: TestSession = Session::new("m", "/project");
        session.push_message(user_message("hi"));
        session.set_frame(Some(Arc::new(frame_with_system(FRAME_SYSTEM))));
        let mut log = SessionLog::rewrite(dir, &claim_for(dir, &session), &session).unwrap();

        session.set_frame(None);
        let next = next_system.map(|system| Arc::new(frame_with_system(system)));
        session.set_frame(next.clone());
        write_through(&mut log, dir, &session);
        session.push_message(assistant_message("reply"));
        write_through(&mut log, dir, &session);

        let loaded = TestSession::load_from(session.id, dir).unwrap();
        assert_eq!(loaded.frame(), next.as_ref());
        assert_same_session(&loaded, &session);
    }

    #[test]
    fn replacing_subagent_messages_rewrites_the_log() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut session: TestSession = Session::new("m", "/project");
        let mut log = SessionLog::rewrite(dir, &claim_for(dir, &session), &session).unwrap();

        session.set_subagent_messages("sub-1".into(), vec![user_message("old")], no_tool_ids);
        write_through(&mut log, dir, &session);

        session.set_subagent_messages("sub-1".into(), vec![user_message("new")], no_tool_ids);
        write_through(&mut log, dir, &session);

        let loaded = TestSession::load_from(session.id, dir).unwrap();
        assert_same_session(&loaded, &session);
    }

    /// The whole transcript comes back after every prompt of a plugin task.
    /// One that only grew appends its tail; one handed over unchanged is not
    /// even a write.
    #[test]
    fn extending_subagent_messages_appends_to_the_log() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut session: TestSession = Session::new("m", "/project");
        let mut log = SessionLog::rewrite(dir, &claim_for(dir, &session), &session).unwrap();
        session.set_subagent_messages("sub-1".into(), vec![user_message("first")], no_tool_ids);
        write_through(&mut log, dir, &session);
        let (rewrites, revision) = (session.rewrites, session.revision);

        session.set_subagent_messages("sub-1".into(), vec![user_message("first")], no_tool_ids);
        assert_eq!(session.revision, revision);

        session.set_subagent_messages(
            "sub-1".into(),
            vec![user_message("first"), assistant_message("reply")],
            no_tool_ids,
        );
        assert_eq!(session.rewrites, rewrites);
        assert!(session.revision > revision);
        log.append(&claim_for(dir, &session), &session).unwrap();

        let loaded = TestSession::load_from(session.id, dir).unwrap();
        assert_eq!(loaded.subagent_messages["sub-1"].len(), 2);
        assert_same_session(&loaded, &session);
    }

    #[test]
    fn log_asks_for_a_rewrite_once_appends_pile_up() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut session: TestSession = Session::new("m", "/project");
        let mut log = SessionLog::rewrite(dir, &claim_for(dir, &session), &session).unwrap();

        for i in 0..MAX_APPENDS {
            session.push_message(user_message(&format!("m{i}")));
            log.append(&claim_for(dir, &session), &session).unwrap();
        }
        session.push_message(user_message("one too many"));

        assert!(matches!(
            log.append(&claim_for(dir, &session), &session),
            Err(SessionError::LogDiverged {
                reason: LOG_BLOATED
            })
        ));
    }

    /// `cwd` and `model` live in the header record, so changing them must
    /// diverge the log into a rewrite, which also refreshes the cwd index.
    #[test]
    fn cwd_and_model_changes_survive_reload_through_a_rewrite() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut session: TestSession = Session::new("m", "/old");
        session.push_message(user_message("hi"));
        let mut log = SessionLog::rewrite(dir, &claim_for(dir, &session), &session).unwrap();

        session.set_model("m2".into());
        session.set_cwd("/new".into());
        assert!(matches!(
            log.append(&claim_for(dir, &session), &session),
            Err(SessionError::LogDiverged { .. })
        ));
        drop(SessionLog::rewrite(dir, &claim_for(dir, &session), &session).unwrap());

        let loaded = TestSession::load_from(session.id, dir).unwrap();
        assert_eq!(loaded.model, "m2");
        assert_eq!(loaded.cwd, "/new");
        assert_eq!(
            load_cwd_index(dir).get("/new"),
            Some(&session.id.to_string())
        );
    }

    /// The window rides the `meta` record, which appends carry, so it needs
    /// no rewrite and no cursor reset.
    #[test]
    fn context_window_changes_append() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut session: TestSession = Session::new("m", "/cwd");
        session.push_message(user_message("hi"));
        let mut log = SessionLog::rewrite(dir, &claim_for(dir, &session), &session).unwrap();

        session.set_context_window(Some(50_000));
        log.append(&claim_for(dir, &session), &session)
            .expect("a meta change appends");
        assert_eq!(
            TestSession::load_from(session.id, dir)
                .unwrap()
                .meta
                .context_window,
            Some(50_000)
        );

        session.set_context_window(None);
        log.append(&claim_for(dir, &session), &session)
            .expect("lifting the cap appends too");
        assert_eq!(
            TestSession::load_from(session.id, dir)
                .unwrap()
                .meta
                .context_window,
            None
        );
    }

    #[test]
    fn append_wrong_session_returns_id_mismatch() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let session_a: TestSession = Session::new("m", "/project");
        let session_b: TestSession = Session::new("m", "/project");
        let mut log = SessionLog::rewrite(dir, &claim_for(dir, &session_a), &session_a).unwrap();

        let err = log
            .append(&claim_for(dir, &session_b), &session_b)
            .unwrap_err();
        assert!(matches!(err, SessionError::IdMismatch { .. }));
    }

    #[test]
    fn crash_recovery_truncated_line() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut session: TestSession = Session::new("m", "/project");
        session.push_message(user_message("survives"));
        session.save_to(&claim_for(dir, &session), dir).unwrap();

        let path = jsonl_path(dir, session.id);
        let mut file = OpenOptions::new().append(true).open(&path).unwrap();
        file.write_all(b"{\"t\":\"msg\",\"d\":{\"trun").unwrap();

        let loaded = TestSession::load_from(session.id, dir).unwrap();
        assert_eq!(loaded.messages().len(), 1);
    }

    #[test]
    fn rewind_compact() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut session: TestSession = Session::new("m", "/project");
        for i in 0..10 {
            session.push_message(user_message(&format!("msg-{i}")));
        }
        session.set_subagent_messages(
            "sub-1".into(),
            vec![user_message("sub-prompt"), assistant_message("sub-reply")],
            no_tool_ids,
        );
        drop(SessionLog::rewrite(dir, &claim_for(dir, &session), &session).unwrap());

        session.truncate_messages(5);
        session.tool_outputs.clear();
        session.subagent_messages.remove("sub-1");
        let mut log = SessionLog::rewrite(dir, &claim_for(dir, &session), &session).unwrap();

        session.push_message(user_message("after-compact-1"));
        session.push_message(user_message("after-compact-2"));
        session.push_message(user_message("after-compact-3"));
        log.append(&claim_for(dir, &session), &session).unwrap();

        let loaded = TestSession::load_from(session.id, dir).unwrap();
        assert_eq!(loaded.messages().len(), 8);
        assert!(loaded.subagent_messages().is_empty());
    }

    fn archive_dir_for(dir: &Path, id: MakiId) -> PathBuf {
        dir.join(ARCHIVE_DIR).join(id.to_string())
    }

    fn archive_paths(dir: &Path, id: MakiId) -> Vec<PathBuf> {
        let mut paths = fs::read_dir(archive_dir_for(dir, id))
            .unwrap()
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| is_jsonl(path))
            .collect::<Vec<_>>();
        paths.sort();
        paths
    }

    fn msg_line_count(path: &Path) -> usize {
        fs::read(path)
            .unwrap()
            .split(|&b| b == b'\n')
            .filter(|line| line.starts_with(MSG_PREFIX))
            .count()
    }

    #[test]
    fn rewrite_dropping_messages_archives_the_old_file() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut session: TestSession = Session::new("model", "/p");
        for i in 0..5 {
            session.push_message(user_message(&format!("turn {i}")));
        }
        session.save_to(&claim_for(dir, &session), dir).unwrap();

        session.replace_messages(vec![user_message("summary")]);
        session.save_to(&claim_for(dir, &session), dir).unwrap();

        let live = TestSession::load_from(session.id, dir).unwrap();
        assert_eq!(live.messages().len(), 1);
        let archives = archive_paths(dir, session.id);
        assert_eq!(archives.len(), 1);
        assert_eq!(msg_line_count(&archives[0]), 5);
    }

    #[test]
    fn rewrite_without_shrink_does_not_archive() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut session: TestSession = Session::new("model", "/p");
        session.push_message(user_message("one"));
        session.save_to(&claim_for(dir, &session), dir).unwrap();

        session.push_message(user_message("two"));
        session.save_to(&claim_for(dir, &session), dir).unwrap();

        assert!(!archive_dir_for(dir, session.id).exists());
    }

    /// A summary pair can replace two turns and keep the count. That still
    /// parks the old log, but only once: a later run with the same head must
    /// not, even at the same count.
    #[test]
    fn compaction_keeping_the_count_archives_once() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut session: Arc<TestSession> = Arc::new(Session::new("m", "/project"));
        let claim = claim_for(dir, &session);
        let adopt = |session: &mut Arc<TestSession>, messages: Vec<Value>| {
            let snapshot = HistorySnapshot::new(messages);
            let meta = session.meta.clone();
            Session::checkpoint(session, Some(&snapshot), meta, Value::Null, no_tool_ids);
            claim.persist(&**session).unwrap();
        };
        let turns = vec![user_message("one huge prompt"), assistant_message("reply")];
        let compacted = vec![user_message("so far?"), assistant_message("summary")];

        adopt(&mut session, turns.clone());
        adopt(&mut session, compacted.clone());
        adopt(&mut session, compacted);

        let windows = TestSession::archive_windows_in(session.id, dir);
        assert_eq!(windows.len(), 1);
        assert_eq!(windows[0].sealed_by, SealedBy::Compaction);
        let archived = TestSession::archive_in(session.id, windows[0].seq, dir)
            .unwrap()
            .unwrap();
        assert_eq!(archived.messages(), turns.as_slice());
    }

    /// An older build may have written the same head in other bytes. Every
    /// headless process starts with a rewrite, so that must not park the log.
    #[test]
    fn head_in_other_bytes_does_not_archive() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut session: TestSession = Session::new("model", "/p");
        session.push_message(user_message("one"));
        session.save_to(&claim_for(dir, &session), dir).unwrap();
        let path = jsonl_path(dir, session.id);
        let log = fs::read_to_string(&path).unwrap();
        let respelled = log.replacen(r#""one""#, r#""\u006fne""#, 1);
        assert_ne!(respelled, log);
        fs::write(&path, respelled).unwrap();

        session.save_to(&claim_for(dir, &session), dir).unwrap();

        assert!(!archive_dir_for(dir, session.id).exists());
    }

    #[test]
    fn archived_file_round_trips() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut session: TestSession = Session::new("model", "/p");
        let pre: Vec<Value> = (0..3).map(|i| user_message(&format!("turn {i}"))).collect();
        for msg in &pre {
            session.push_message(msg.clone());
        }
        session.save_to(&claim_for(dir, &session), dir).unwrap();

        session.replace_messages(vec![assistant_message("summary")]);
        session.save_to(&claim_for(dir, &session), dir).unwrap();

        let scratch = TempDir::new().unwrap();
        let archives = archive_paths(dir, session.id);
        assert_eq!(archives.len(), 1);
        fs::copy(
            &archives[0],
            scratch.path().join(format!("{}.jsonl", session.id)),
        )
        .unwrap();
        let archived = TestSession::load_from(session.id, scratch.path()).unwrap();
        assert_eq!(archived.messages(), pre.as_slice());
    }

    /// Five shrink rounds park five windows, but only the newest
    /// [`MAX_ARCHIVES_PER_SESSION`] stay: the older ones hold the oldest
    /// history and the live session already carries everything the current
    /// window needs.
    #[test]
    fn archives_accumulate_across_rewrites() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut session: TestSession = Session::new("model", "/p");
        session.push_message(user_message("seed"));
        session.save_to(&claim_for(dir, &session), dir).unwrap();
        for round in 1..=5 {
            for _ in 0..round {
                session.push_message(user_message(&format!("turn {round}")));
            }
            session.save_to(&claim_for(dir, &session), dir).unwrap();
            session.replace_messages(vec![user_message(&format!("summary {round}"))]);
            session.save_to(&claim_for(dir, &session), dir).unwrap();
        }

        let archives = archive_paths(dir, session.id);
        assert_eq!(archives.len(), MAX_ARCHIVES_PER_SESSION);
        let counts: Vec<usize> = archives.iter().map(|p| msg_line_count(p)).collect();
        assert_eq!(counts, [4, 5, 6]);

        // The newest window is intact: it holds the turns round 5 dropped,
        // which is the history the live session no longer has.
        let windows = TestSession::archive_windows_in(session.id, dir);
        let newest = TestSession::archive_in(session.id, windows.last().unwrap().seq, dir)
            .unwrap()
            .unwrap();
        let texts: Vec<String> = newest
            .messages()
            .iter()
            .filter_map(|m| {
                m["content"]
                    .as_array()
                    .and_then(|c| c.first())
                    .and_then(|block| block["text"].as_str())
                    .map(String::from)
            })
            .collect();
        assert_eq!(
            texts.last().map(String::as_str),
            Some("turn 5"),
            "the newest window is the one round 5 parked"
        );
        assert_eq!(newest.messages().len(), 6, "seed plus round 5's turns");
    }

    /// Retention also sweeps sidecars without their log: a `.meta` an
    /// aborted write left behind goes with the archive it describes.
    #[test]
    fn pruning_an_archive_takes_its_meta_and_sweeps_orphans() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut session: TestSession = Session::new("model", "/p");
        session.push_message(user_message("one"));
        session.push_message(user_message("two"));
        session.save_to(&claim_for(dir, &session), dir).unwrap();
        for round in 1..=5 {
            session.replace_messages(vec![user_message(&format!("summary {round}"))]);
            session.save_to(&claim_for(dir, &session), dir).unwrap();
            session.push_message(user_message(&format!("turn {round}")));
            session.save_to(&claim_for(dir, &session), dir).unwrap();
        }
        let archive_dir = archive_dir_for(dir, session.id);
        fs::write(archive_dir.join("9.meta"), "{}").unwrap();

        session.replace_messages(vec![user_message("summary again")]);
        session.save_to(&claim_for(dir, &session), dir).unwrap();

        let archives = archive_paths(dir, session.id);
        assert_eq!(archives.len(), MAX_ARCHIVES_PER_SESSION);
        assert!(!archive_dir.join("9.meta").exists(), "orphan meta swept");
        for window in TestSession::archive_windows_in(session.id, dir) {
            assert!(
                archive_dir.join(format!("{}.meta", window.seq)).exists(),
                "kept window {} lost its sidecar",
                window.seq
            );
        }
    }

    /// A count alone cannot bound a session whose windows are huge. Past the
    /// byte budget the oldest archives go too, but never the newest: it holds
    /// the turns the live session no longer has.
    #[test]
    fn archive_retention_caps_total_bytes_but_keeps_the_newest() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut session: TestSession = Session::new("model", "/p");
        session.push_message(user_message("seed"));
        session.save_to(&claim_for(dir, &session), dir).unwrap();
        let archive_round = |session: &mut TestSession, round: usize| {
            session.push_message(user_message(&format!("turn {round}")));
            session.save_to(&claim_for(dir, session), dir).unwrap();
            session.replace_messages(vec![user_message(&format!("summary {round}"))]);
            session.save_to(&claim_for(dir, session), dir).unwrap();
        };
        for round in 0..MAX_ARCHIVES_PER_SESSION {
            archive_round(&mut session, round);
        }
        let archive_dir = archive_dir_for(dir, session.id);
        let archives = archive_paths(dir, session.id);
        assert_eq!(archives.len(), MAX_ARCHIVES_PER_SESSION);

        // Push the set over the budget with sparse files: their apparent size
        // counts, no bytes are actually written.
        let pad = |path: &Path, len: u64| {
            OpenOptions::new()
                .write(true)
                .open(path)
                .unwrap()
                .set_len(len)
                .unwrap();
        };
        for path in &archives {
            pad(path, MAX_ARCHIVE_BYTES_PER_SESSION / 2 + 1);
        }
        archive_round(&mut session, 9);

        let kept = archive_paths(dir, session.id);
        assert_eq!(
            kept,
            vec![archive_dir.join("3.jsonl"), archive_dir.join("4.jsonl")],
            "the oldest window goes past the byte budget"
        );
        assert!(!archive_dir.join("2.meta").exists(), "pruned sidecar");
        assert!(archive_dir.join("3.meta").exists(), "kept sidecar");
        assert!(archive_dir.join("4.meta").exists(), "kept sidecar");

        // The newest may alone exceed the budget: recovery needs it, so it
        // stays and the ones before it go.
        pad(&kept[1], MAX_ARCHIVE_BYTES_PER_SESSION + 1);
        archive_round(&mut session, 10);

        let kept = archive_paths(dir, session.id);
        assert_eq!(kept, vec![archive_dir.join("5.jsonl")]);
    }

    /// A new name has to beat every name already there, or a fresh archive
    /// would land on an old one and lose the turns it holds.
    #[test]
    fn archive_names_count_up_from_the_newest() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut session: TestSession = Session::new("model", "/p");
        session.push_message(user_message("one"));
        session.push_message(user_message("two"));
        session.save_to(&claim_for(dir, &session), dir).unwrap();

        let archive_dir = archive_dir_for(dir, session.id);
        fs::create_dir_all(&archive_dir).unwrap();
        let existing = archive_dir.join(format!("{EXISTING_ARCHIVE_SEQ}.jsonl"));
        fs::write(&existing, "").unwrap();

        session.replace_messages(vec![user_message("summary")]);
        session.save_to(&claim_for(dir, &session), dir).unwrap();

        let fresh = archive_dir.join(format!("{}.jsonl", EXISTING_ARCHIVE_SEQ + 1));
        assert_eq!(
            archive_paths(dir, session.id),
            vec![existing, fresh.clone()]
        );
        assert_eq!(msg_line_count(&fresh), 2);
    }

    #[test]
    fn delete_removes_legacy_task_logs_of_that_session_only() {
        let tmp = TempDir::new().unwrap();
        let state = StateDir::from_path(tmp.path().to_path_buf());
        let sessions_dir = state.ensure_subdir(SESSIONS_DIR).unwrap();
        let mut doomed: TestSession = Session::new("model", "/p");
        let mut kept: TestSession = Session::new("model", "/p");
        for session in [&mut doomed, &mut kept] {
            session
                .save_to(&claim_for(&sessions_dir, session), &sessions_dir)
                .unwrap();
            let logs = session_task_logs_dir(tmp.path(), session.id);
            fs::create_dir_all(&logs).unwrap();
            fs::write(logs.join("call.log"), "output").unwrap();
        }

        TestSession::delete(&claim_id(&sessions_dir, doomed.id), &state).unwrap();

        assert!(!session_task_logs_dir(tmp.path(), doomed.id).exists());
        assert!(
            session_task_logs_dir(tmp.path(), kept.id)
                .join("call.log")
                .exists()
        );
    }

    #[test]
    fn delete_removes_archive_dir() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut session: TestSession = Session::new("model", "/p");
        session.push_message(user_message("one"));
        session.push_message(user_message("two"));
        session.save_to(&claim_for(dir, &session), dir).unwrap();
        session.replace_messages(vec![user_message("summary")]);
        session.save_to(&claim_for(dir, &session), dir).unwrap();
        let archive_dir = archive_dir_for(dir, session.id);
        assert!(archive_dir.exists());

        TestSession::delete_from(&claim_id(dir, session.id), dir).unwrap();
        assert!(!archive_dir.exists());
        assert!(!jsonl_path(dir, session.id).exists());
    }

    #[test]
    fn delete_removes_data_dir_of_that_session_only() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut session: TestSession = Session::new("model", "/p");
        session.push_message(user_message("one"));
        session.save_to(&claim_for(dir, &session), dir).unwrap();
        let data_dir = dir.join(DATA_DIR).join(session.id.to_string());
        let foreign = dir.join(DATA_DIR).join("other-session");
        for keyed in [&data_dir, &foreign] {
            fs::create_dir_all(keyed.join("notes")).unwrap();
            fs::write(keyed.join("notes/scratch.md"), "a note").unwrap();
        }

        TestSession::delete_from(&claim_id(dir, session.id), dir).unwrap();
        assert!(!data_dir.exists());
        assert!(foreign.join("notes/scratch.md").exists());
    }

    /// A rewind drops the tail for good, so the slack it left behind goes
    /// too instead of riding along for the rest of the session.
    #[test]
    fn truncate_messages_releases_dropped_capacity() {
        let mut messages: Vec<Value> = Vec::with_capacity(64);
        for i in 0..10 {
            messages.push(user_message(&format!("msg-{i}")));
        }
        let mut session: TestSession = Session::new("model", "/p");
        session.replace_messages(messages);

        session.truncate_messages(3);

        assert_eq!(session.messages().len(), 3);
        let msgs = &session.messages;
        assert_eq!(msgs.len(), 3);
        assert_eq!(msgs.capacity(), 3);
    }

    /// Loaded sessions should not retain Vec growth slack from JSONL parsing.
    #[test]
    fn load_shrinks_message_capacity() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut session: TestSession = Session::new("model", "/p");
        for i in 0..10 {
            session.push_message(user_message(&format!("msg-{i}")));
        }
        session.save_to(&claim_for(dir, &session), dir).unwrap();
        let mut loaded = TestSession::load_from(session.id, dir).unwrap();
        assert_eq!(loaded.messages().len(), 10);
        assert_eq!(Arc::strong_count(loaded.shared_messages()), 1);
        let v = Arc::get_mut(&mut loaded.messages).expect("unique after load");
        assert_eq!(v.capacity(), v.len());
    }

    #[test]
    fn archives_list_windows_oldest_first_with_what_sealed_them() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut session: TestSession = Session::new("model", "/p");
        session.push_message(user_message("one"));
        session.push_message(user_message("two"));
        session.save_to(&claim_for(dir, &session), dir).unwrap();
        // Shrink rewrite parks the full log under archive/1/.
        session.replace_messages(vec![user_message("summary")]);
        session.save_to(&claim_for(dir, &session), dir).unwrap();
        session.push_message(user_message("later"));
        session.save_to(&claim_for(dir, &session), dir).unwrap();
        // A rewind parks the second window under archive/2/.
        session.truncate_messages(1);
        session.save_to(&claim_for(dir, &session), dir).unwrap();
        // A file that is not a window still lists by name; reading it fails
        // without hiding the ones that parse.
        fs::write(
            archive_dir_for(dir, session.id).join("3.jsonl"),
            "CORRUPT\n",
        )
        .unwrap();

        let windows = TestSession::archive_windows_in(session.id, dir);
        let seqs: Vec<u64> = windows.iter().map(|window| window.seq).collect();
        assert_eq!(seqs, [1, 2, 3]);
        assert_eq!(windows[0].sealed_by, SealedBy::Compaction);
        assert_eq!(windows[1].sealed_by, SealedBy::Rewind);

        let first = TestSession::archive_in(session.id, 1, dir)
            .unwrap()
            .unwrap();
        assert_eq!(first.messages().len(), 2);
        let second = TestSession::archive_in(session.id, 2, dir)
            .unwrap()
            .unwrap();
        assert_eq!(second.messages().len(), 2);
        assert!(
            TestSession::archive_in(session.id, 9, dir)
                .unwrap()
                .is_none()
        );
        assert!(TestSession::archive_in(session.id, 3, dir).is_err());
    }

    #[test]
    fn archive_windows_lists_metadata_without_parsing_messages() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut session: TestSession = Session::new("model", "/p");
        session.push_message(user_message("one"));
        session.push_message(user_message("two"));
        session.save_to(&claim_for(dir, &session), dir).unwrap();
        session.replace_messages(vec![user_message("summary")]);
        session.save_to(&claim_for(dir, &session), dir).unwrap();

        let windows = TestSession::archive_windows_in(session.id, dir);
        assert_eq!(
            windows,
            [ArchiveWindow {
                seq: 1,
                sealed_at: session.updated_at,
                sealed_by: SealedBy::Compaction,
            }]
        );
    }

    /// An archive written before the sidecar existed still lists, with the
    /// closest seal time its file still carries.
    #[test]
    fn an_archive_without_a_sidecar_answers_unknown() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut session: TestSession = Session::new("model", "/p");
        session.push_message(user_message("one"));
        session.push_message(user_message("two"));
        session.save_to(&claim_for(dir, &session), dir).unwrap();
        session.replace_messages(vec![user_message("summary")]);
        session.save_to(&claim_for(dir, &session), dir).unwrap();
        fs::remove_file(archive_dir_for(dir, session.id).join("1.meta")).unwrap();

        let windows = TestSession::archive_windows_in(session.id, dir);
        assert_eq!(windows.len(), 1);
        assert_eq!(windows[0].sealed_by, SealedBy::Unknown);
        assert_ne!(windows[0].sealed_at, 0);
    }

    #[test]
    fn started_at_reads_the_header_alone() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut session: TestSession = Session::new("model", "/p");
        session.created_at = 42;
        session.push_message(user_message("one"));
        session.save_to(&claim_for(dir, &session), dir).unwrap();

        assert_eq!(TestSession::started_at_in(session.id, dir), Some(42));
        assert_eq!(TestSession::started_at_in(MakiId::generate(), dir), None);
    }

    /// A rename with no new messages must survive restart, while a no-op
    /// append must not grow the file.
    #[test]
    fn append_writes_meta_only_when_it_changed() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut session: TestSession = Session::new("m", "/project");
        session.push_message(user_message("hi"));
        let mut log = SessionLog::rewrite(dir, &claim_for(dir, &session), &session).unwrap();

        let path = jsonl_path(dir, session.id);
        let size_before = fs::metadata(&path).unwrap().len();
        log.append(&claim_for(dir, &session), &session).unwrap();
        assert_eq!(fs::metadata(&path).unwrap().len(), size_before);

        session.title = "renamed".into();
        session.updated_at = 42;
        log.append(&claim_for(dir, &session), &session).unwrap();

        let loaded = TestSession::load_from(session.id, dir).unwrap();
        assert_eq!(loaded.title, "renamed");
        assert_eq!(loaded.updated_at, 42);
    }

    /// A meta record repeats the whole history, so one per append bloats the
    /// log. Counter-only changes must ride along with the cadence instead.
    #[test]
    fn append_throttles_meta_when_only_counters_change() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut session: TestSession = Session::new("m", "/project");
        session.push_message(user_message("start"));
        let mut log = SessionLog::rewrite(dir, &claim_for(dir, &session), &session).unwrap();

        let appends = 40;
        for i in 0..appends {
            session.token_usage = json!({ "input": i, "output": i });
            session.push_message(assistant_message(&format!("turn {i}")));
            log.append(&claim_for(dir, &session), &session).unwrap();
        }

        let path = jsonl_path(dir, session.id);
        let text = fs::read_to_string(&path).unwrap();
        let meta_lines = text.lines().filter(|l| l.contains(r#""t":"meta""#)).count();
        assert!(
            meta_lines <= appends / 4,
            "{meta_lines} meta lines for {appends} appends"
        );

        // A rewrite writes the full meta, so the last counters survive.
        SessionLog::rewrite(dir, &claim_for(dir, &session), &session).unwrap();
        let loaded = TestSession::load_from(session.id, dir).unwrap();
        assert_eq!(loaded.token_usage, session.token_usage);
    }

    /// Regression: `persist` throttles counter-only meta, so a settled
    /// turn's bill can lag on disk; `persist_flush_meta` must force it out
    /// even inside the throttle window (the TUI writer and agent funnel
    /// both route settled state through it).
    #[test]
    fn persist_flush_meta_forces_counters_inside_throttle_window() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut session: TestSession = Session::new("m", "/project");
        let claim = claim_for(dir, &session);
        session.push_message(user_message("start"));
        claim.persist(&session).unwrap();

        // One frame-appending checkpoint inside the throttle window:
        // counters change, no structural field does.
        session.token_usage = json!({ "input": 99, "output": 99 });
        session.push_message(assistant_message("turn"));
        claim.persist(&session).unwrap();

        let lagged = TestSession::load_from(session.id, dir).unwrap();
        assert_ne!(lagged.token_usage, session.token_usage);

        claim.persist_flush_meta(&session).unwrap();
        let flushed = TestSession::load_from(session.id, dir).unwrap();
        assert_eq!(flushed.token_usage, session.token_usage);
    }

    #[test]
    fn load_nonexistent_returns_not_found() {
        let tmp = TempDir::new().unwrap();
        let id = MakiId::generate();
        let err = TestSession::load_from(id, tmp.path()).unwrap_err();
        assert!(matches!(
            err,
            SessionError::Storage(StorageError::NotFound(_))
        ));
    }

    #[test_case("550e8400-e29b-41d4-a716-446655440000")]
    #[test_case("550e8400e29b41d4a716446655440000")]
    fn load_legacy_hex_filename_migrates_to_canonical(legacy: &str) {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();

        let id: MakiId = legacy.parse().unwrap();
        let mut session: TestSession = Session::new("m", "/project");
        session.id = id;
        session.push_message(user_message("legacy"));
        let legacy_path = dir.join(format!("{legacy}.jsonl"));
        write_legacy_jsonl(&legacy_path, &session);

        let loaded = TestSession::load_from(id, dir).unwrap();
        assert_eq!(loaded.id, id);
        assert_eq!(loaded.messages().len(), 1);

        assert!(!legacy_path.exists());
        let canonical = jsonl_path(dir, id);
        assert!(canonical.exists());
    }

    #[test]
    fn list_filters_by_cwd() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut s1: TestSession = Session::new("m", "/project-a");
        let mut s2: TestSession = Session::new("m", "/project-b");
        let mut s3: TestSession = Session::new("m", "/project-a");
        s1.save_to(&claim_for(dir, &s1), dir).unwrap();
        s2.save_to(&claim_for(dir, &s2), dir).unwrap();
        s3.save_to(&claim_for(dir, &s3), dir).unwrap();

        let list = TestSession::list_in("/project-a", dir).unwrap();
        assert_eq!(list.len(), 2);
        assert!(list.iter().all(|s| s.id != s2.id && s.cwd == "/project-a"));
    }

    #[test]
    fn list_all_spans_cwds_newest_first() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        // `SessionLog::rewrite` persists `updated_at` verbatim; `save_to`
        // would stamp both sessions with the same wall-clock second.
        let mut older: TestSession = Session::new("m", "/project-a");
        older.updated_at = 100;
        SessionLog::rewrite(dir, &claim_for(dir, &older), &older).unwrap();
        let mut newer: TestSession = Session::new("m", "/project-b");
        newer.updated_at = 200;
        SessionLog::rewrite(dir, &claim_for(dir, &newer), &newer).unwrap();

        let list = TestSession::list_all_in(dir).unwrap();
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].id, newer.id);
        assert_eq!(list[0].cwd, "/project-b");
        assert_eq!(list[1].id, older.id);
        assert_eq!(list[1].cwd, "/project-a");
    }

    /// Rewrites the scan-cache title of `id` without touching the session
    /// file, so a later list showing [`TAMPERED_TITLE`] proves it was served
    /// from the cache instead of re-reading the file.
    fn tamper_cached_title(dir: &Path, id: MakiId) {
        let cache_path = dir.join(SCAN_CACHE_FILE);
        let mut cache: Value = serde_json::from_slice(&fs::read(&cache_path).unwrap()).unwrap();
        let entry = cache
            .as_object_mut()
            .unwrap()
            .get_mut(&format!("{id}.jsonl"))
            .expect("session missing from scan cache");
        entry["header"]["title"] = TAMPERED_TITLE.into();
        fs::write(&cache_path, serde_json::to_vec(&cache).unwrap()).unwrap();
    }

    /// One scan must cache headers of every cwd, so reopening the picker
    /// here or in another project never re-reads unchanged files.
    #[test]
    fn list_serves_all_cwds_from_cache_after_one_scan() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut a: TestSession = Session::new("m", "/project-a");
        a.save_to(&claim_for(dir, &a), dir).unwrap();
        let mut b: TestSession = Session::new("m", "/project-b");
        b.save_to(&claim_for(dir, &b), dir).unwrap();
        TestSession::list_in("/project-a", dir).unwrap();

        tamper_cached_title(dir, a.id);
        tamper_cached_title(dir, b.id);
        let list_a = TestSession::list_in("/project-a", dir).unwrap();
        assert_eq!(list_a[0].title, TAMPERED_TITLE);
        let list_b = TestSession::list_in("/project-b", dir).unwrap();
        assert_eq!(list_b[0].title, TAMPERED_TITLE);
    }

    #[test]
    fn list_rescans_changed_file_and_prunes_deleted() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut s1: TestSession = Session::new("m", "/project");
        s1.push_message(user_message("hi"));
        let mut log = SessionLog::rewrite(dir, &claim_for(dir, &s1), &s1).unwrap();
        let s2: TestSession = Session::new("m", "/project");
        SessionLog::rewrite(dir, &claim_for(dir, &s2), &s2).unwrap();
        TestSession::list_in("/project", dir).unwrap();

        s1.title = "renamed".into();
        log.append(&claim_for(dir, &s1), &s1).unwrap();
        TestSession::delete_from(&claim_id(dir, s2.id), dir).unwrap();

        let list = TestSession::list_in("/project", dir).unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].title, "renamed");
        let cache: Value =
            serde_json::from_slice(&fs::read(dir.join(SCAN_CACHE_FILE)).unwrap()).unwrap();
        assert_eq!(cache.as_object().unwrap().len(), 1, "deleted entry pruned");
    }

    #[test]
    fn dirty_persisted_title_normalized_on_list_and_load() {
        const NORMALIZED: &str = "line one line two";
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut s: TestSession = Session::new("m", "/project");
        s.push_message(user_message("hi"));
        let mut log = SessionLog::rewrite(dir, &claim_for(dir, &s), &s).unwrap();
        s.title = "line one\n\n\tline two".into();
        log.append(&claim_for(dir, &s), &s).unwrap();

        let list = TestSession::list_in("/project", dir).unwrap();
        assert_eq!(list[0].title, NORMALIZED);
        assert_eq!(TestSession::load_from(s.id, dir).unwrap().title, NORMALIZED);
    }

    #[test_case(Some(b"{ not json".as_slice()) ; "corrupt_cache")]
    #[test_case(None ; "missing_cache")]
    fn list_survives_bad_scan_cache(content: Option<&[u8]>) {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut s: TestSession = Session::new("m", "/project");
        s.save_to(&claim_for(dir, &s), dir).unwrap();
        if let Some(content) = content {
            fs::write(dir.join(SCAN_CACHE_FILE), content).unwrap();
        }

        let list = TestSession::list_in("/project", dir).unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].id, s.id);
    }

    fn save_with_time(session: &mut TestSession, dir: &Path, time: u64) {
        session.updated_at = time;
        SessionLog::rewrite(dir, &claim_for(dir, session), session).unwrap();
        update_cwd_index(dir, &session.cwd, session.id).unwrap();
    }

    #[test]
    fn latest_returns_most_recent_for_cwd() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut s1: TestSession = Session::new("m", "/project");
        s1.title = "first".into();
        save_with_time(&mut s1, dir, 1000);

        let mut s2: TestSession = Session::new("m", "/other");
        save_with_time(&mut s2, dir, 2000);

        let mut s3: TestSession = Session::new("m", "/project");
        s3.title = "latest".into();
        save_with_time(&mut s3, dir, 3000);

        let latest = TestSession::claim_latest_in("/project", dir)
            .unwrap()
            .unwrap()
            .0;
        assert_eq!(latest.title, "latest");
    }

    #[test]
    fn latest_falls_back_when_index_stale() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut session: TestSession = Session::new("m", "/project");
        session.save_to(&claim_for(dir, &session), dir).unwrap();

        let index_path = dir.join(CWD_INDEX_FILE);
        let stale: HashMap<String, String> = [("/project".into(), "deleted-id".into())].into();
        fs::write(&index_path, serde_json::to_vec(&stale).unwrap()).unwrap();

        let latest = TestSession::claim_latest_in("/project", dir)
            .unwrap()
            .unwrap()
            .0;
        assert_eq!(latest.id, session.id);
    }

    #[test_case("short title", "short title" ; "short_passthrough")]
    #[test_case("", DEFAULT_TITLE ; "empty_defaults")]
    #[test_case(
        "This is a very long title that exceeds the sixty character limit and should be truncated at a word boundary",
        "This is a very long title that exceeds the sixty character…"
        ; "long_truncates_at_word"
    )]
    #[test_case("one\n\ntwo\t three", "one two three" ; "whitespace_collapses")]
    #[test_case("a\u{1b}]52;c;eA==\u{7}b\u{9b}c", "a ]52;c;eA== b c" ; "control_characters_never_reach_a_terminal")]
    fn title_extraction(input: &str, expected: &str) {
        let messages: Vec<Value> = if input.is_empty() {
            vec![]
        } else {
            vec![user_message(input)]
        };
        assert_eq!(generate_title(&messages), expected);
    }

    /// Forks, rewinds and restores carry no typed text, so they name the
    /// session after the first message as it stands.
    #[test_case(Some(TYPED_PROMPT), TYPED_PROMPT ; "typed_text_names_it_over_the_rewrite")]
    #[test_case(None, REWRITTEN_PROMPT ; "without_typed_text_the_message_names_it")]
    fn checkpoint_titles_from_the_typed_text_first(typed: Option<&str>, expected: &str) {
        let mut session: Arc<TestSession> = Arc::new(Session::new("m", "/project"));
        let mut snapshot = HistorySnapshot::new(vec![user_message(REWRITTEN_PROMPT)]);
        snapshot.title_source = typed.map(Arc::from);
        let meta = session.meta.clone();
        Session::checkpoint(
            &mut session,
            Some(&snapshot),
            meta,
            Value::Null,
            no_tool_ids,
        );
        assert_eq!(session.title, expected);
    }

    #[test]
    fn delete_removes_file_and_cwd_index() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut s1: TestSession = Session::new("m", "/project");
        s1.save_to(&claim_for(dir, &s1), dir).unwrap();
        let mut s2: TestSession = Session::new("m", "/other");
        s2.save_to(&claim_for(dir, &s2), dir).unwrap();

        TestSession::delete_from(&claim_id(dir, s1.id), dir).unwrap();
        assert!(!jsonl_path(dir, s1.id).exists());
        let index = load_cwd_index(dir);
        assert!(!index.values().any(|v| *v == s1.id.to_string()));
        assert_eq!(index.get("/other"), Some(&s2.id.to_string()));
    }

    /// Clones share one lock, so a snapshot still queued keeps its session
    /// busy after the tab that sent it let go.
    #[test]
    fn a_claim_stays_busy_until_its_last_clone_drops() {
        let tmp = TempDir::new().unwrap();
        let id = MakiId::generate();
        let claim = claim_id(tmp.path(), id);
        let queued = claim.clone();

        drop(claim);
        let err = SessionClaim::acquire_in(id, tmp.path()).unwrap_err();
        assert!(
            matches!(err, SessionError::Busy { id: busy } if busy == id),
            "{SHARED_CLAIM_HELD}"
        );

        drop(queued);
        SessionClaim::acquire_in(id, tmp.path()).expect(SHARED_CLAIM_HELD);
    }

    #[test_case(true ; "busy_while_held")]
    #[test_case(false ; "claims_a_free_one")]
    #[tokio::test]
    async fn acquire_async_claims_only_a_free_session(held: bool) {
        let tmp = TempDir::new().unwrap();
        let state = StateDir::from_path(tmp.path().to_path_buf());
        let id = MakiId::generate();
        let _holder = held.then(|| SessionClaim::acquire(id, &state).expect(UNCLAIMED));

        match (held, SessionClaim::acquire_async(id, &state).await) {
            (true, Err(SessionError::Busy { id: busy })) => assert_eq!(busy, id),
            (false, Ok(_claim)) => assert!(SessionClaim::is_held(id, &state), "{LOCK_WHILE_HELD}"),
            (held, claimed) => panic!("{BUSY_ONLY_WHILE_HELD}: held {held}, got {claimed:?}"),
        }
    }

    #[test]
    fn a_claim_does_not_cover_another_session() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut mine: TestSession = Session::new("m", "/project");
        let theirs: TestSession = Session::new("m", "/project");

        let err = mine.save_to(&claim_for(dir, &theirs), dir).unwrap_err();

        assert!(matches!(err, SessionError::ClaimMismatch { .. }));
        assert!(!jsonl_path(dir, mine.id).exists());
    }

    /// A plain file where `locks/` belongs stands in for NFS or a read-only
    /// state dir. Maki still writes there, just without the protection.
    #[test]
    fn a_session_is_still_written_where_locking_is_impossible() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        fs::write(locks_dir(dir), "").unwrap();
        let mut session: TestSession = Session::new("m", "/project");
        session.push_message(user_message("hi"));

        let claim = SessionClaim::acquire_in(session.id, dir).expect("an unprotected claim");
        session.save_to(&claim, dir).unwrap();

        assert_eq!(
            TestSession::load_from(session.id, dir).unwrap().messages(),
            session.messages()
        );
    }

    /// A maki opened and quit never writes, and no delete will ever come for
    /// its id, so the claim must take its lock file along. A written session
    /// keeps its lock file, or a process already waiting on it could end up
    /// holding a lock nobody else can see.
    #[test_case(claim_new_id, false ; "an id nothing was written under")]
    #[test_case(claim_new_id, true ; "a written session")]
    #[test_case(SessionClaim::fresh, false ; "a fresh id nothing was written under")]
    #[test_case(SessionClaim::fresh, true ; "a fresh id with a transcript")]
    fn the_last_claim_keeps_its_lock_file_only_for_a_written_session(
        take_claim: fn(&StateDir) -> SessionClaim,
        written: bool,
    ) {
        let tmp = TempDir::new().unwrap();
        let storage = StateDir::from_path(tmp.path().to_path_buf());
        let dir = tmp.path().join(SESSIONS_DIR);
        let claim = take_claim(&storage);
        let mut session: TestSession = Session::new("m", "/project");
        session.id = claim.id();
        assert!(lock_path(&dir, session.id).exists(), "{LOCK_WHILE_HELD}");
        if written {
            session.save_to(&claim, &dir).unwrap();
        }

        drop(claim);

        assert_eq!(lock_path(&dir, session.id).exists(), written);
    }

    #[test]
    fn a_claim_on_a_legacy_named_session_keeps_its_lock_file() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let id: MakiId = LEGACY_HEX_ID.parse().unwrap();
        let mut session: TestSession = Session::new("m", "/project");
        session.id = id;
        write_legacy_jsonl(&dir.join(format!("{LEGACY_HEX_ID}.jsonl")), &session);

        drop(claim_id(dir, id));

        assert!(lock_path(dir, id).exists(), "{LEGACY_LOCK_KEPT}");
    }

    #[test]
    fn claim_and_load_refuses_a_held_session() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut session: TestSession = Session::new("m", "/project");
        session.push_message(user_message("hi"));
        session.save_to(&claim_for(dir, &session), dir).unwrap();
        let _elsewhere = claim_id(dir, session.id);

        let err = TestSession::claim_and_load_from(session.id, dir).unwrap_err();

        assert!(err.is_busy(), "{err}");
    }

    #[test]
    fn claim_latest_hands_back_the_claim_it_read_under() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut session: TestSession = Session::new("m", "/project");
        session.push_message(user_message("hi"));
        session.save_to(&claim_for(dir, &session), dir).unwrap();

        let (latest, claim) = TestSession::claim_latest_in("/project", dir)
            .unwrap()
            .expect("the session is the cwd's latest");

        assert_eq!(latest.id, session.id);
        assert_eq!(claim.id(), session.id);
        assert!(
            SessionClaim::acquire_in(session.id, dir).is_err(),
            "{READ_UNDER_CLAIM}"
        );
    }

    /// Copying a session must not touch it, whoever holds it. A plain load
    /// would migrate this legacy file in place.
    #[test_case(false ; "a free session")]
    #[test_case(true ; "a session another process holds")]
    fn read_only_leaves_the_file_as_it_found_it(held_elsewhere: bool) {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let id: MakiId = LEGACY_HEX_ID.parse().unwrap();
        let mut session: TestSession = Session::new("m", "/project");
        session.id = id;
        session.push_message(user_message("legacy"));
        let legacy_path = dir.join(format!("{LEGACY_HEX_ID}.jsonl"));
        write_legacy_jsonl(&legacy_path, &session);
        let before = fs::read(&legacy_path).unwrap();
        let _elsewhere = held_elsewhere.then(|| claim_id(dir, id));

        let read = TestSession::read_only_from(id, dir).unwrap();

        assert_eq!(read.messages().len(), 1);
        assert_eq!(fs::read(&legacy_path).unwrap(), before);
        assert!(!jsonl_path(dir, id).exists());
    }

    /// Unlinking the lock while another holder still writes the id would let a
    /// third process lock a fresh file next to it.
    #[test]
    fn a_delete_leaves_the_lock_file_to_the_last_holder() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut session: TestSession = Session::new("m", "/project");
        let claim = claim_for(dir, &session);
        session.save_to(&claim, dir).unwrap();
        let other_holder = claim.clone();

        TestSession::delete_from(&claim, dir).unwrap();
        drop(claim);
        assert!(lock_path(dir, session.id).exists(), "{LOCK_WHILE_HELD}");

        drop(other_holder);
        assert!(!lock_path(dir, session.id).exists(), "{NO_ORPHAN_LOCK}");
    }

    /// The rewrite renames a new file over the one the cursor holds open, so an
    /// append through that cursor would land in a file nothing reads.
    #[test]
    fn persist_after_a_rewrite_lands_in_the_live_file() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut session: TestSession = Session::new("m", "/project");
        let claim = claim_for(dir, &session);
        session.push_message(user_message("first"));
        claim.persist(&session).unwrap();
        session.push_message(user_message("second"));
        session.save_to(&claim, dir).unwrap();

        session.push_message(user_message("third"));
        claim.persist(&session).unwrap();

        assert_eq!(
            TestSession::load_from(session.id, dir).unwrap().messages(),
            session.messages()
        );
    }

    #[test]
    fn delete_nonexistent_returns_not_found() {
        let tmp = TempDir::new().unwrap();
        let id = MakiId::generate();
        let err = TestSession::delete_from(&claim_id(tmp.path(), id), tmp.path()).unwrap_err();
        assert!(matches!(
            err,
            SessionError::Storage(StorageError::NotFound(_))
        ));
    }

    #[test_case("550e8400-e29b-41d4-a716-446655440000")]
    #[test_case("550e8400e29b41d4a716446655440000")]
    fn delete_legacy_hex_filename_removes_file(legacy: &str) {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();

        let id: MakiId = legacy.parse().unwrap();
        let mut session: TestSession = Session::new("m", "/project");
        session.id = id;
        session.push_message(user_message("legacy"));
        let legacy_path = dir.join(format!("{legacy}.jsonl"));
        write_legacy_jsonl(&legacy_path, &session);

        TestSession::delete_from(&claim_id(dir, id), dir).unwrap();
        assert!(!legacy_path.exists());
        let canonical = jsonl_path(dir, id);
        assert!(!canonical.exists());
    }

    #[test]
    fn rewrite_removes_legacy_named_files() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();

        let id: MakiId = LEGACY_HEX_ID.parse().unwrap();
        let mut session: TestSession = Session::new("m", "/project");
        session.id = id;
        session.push_message(user_message("legacy"));

        let legacy_jsonl = dir.join(format!("{LEGACY_HEX_ID}.jsonl"));
        write_legacy_jsonl(&legacy_jsonl, &session);

        let _log = SessionLog::rewrite(dir, &claim_for(dir, &session), &session).unwrap();

        assert!(!legacy_jsonl.exists());
        assert!(jsonl_path(dir, id).exists());
    }

    #[test]
    fn load_migration_does_not_steal_latest_pointer() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();

        let mut newest: TestSession = Session::new("m", "/project");
        newest.title = "newest".into();
        save_with_time(&mut newest, dir, 3000);

        let mut older: TestSession = Session::new("m", "/project");
        older.id = LEGACY_HEX_ID.parse().unwrap();
        older.title = "older".into();
        older.updated_at = 1000;
        let legacy_path = dir.join(format!("{LEGACY_HEX_ID}.jsonl"));
        write_legacy_jsonl(&legacy_path, &older);

        // Opening the older session migrates it to canonical jsonl, but must not
        // repoint cwd→latest at it.
        let loaded = TestSession::load_from(older.id, dir).unwrap();
        assert_eq!(loaded.title, "older");
        assert!(!legacy_path.exists());

        let latest = TestSession::claim_latest_in("/project", dir)
            .unwrap()
            .unwrap()
            .0;
        assert_eq!(latest.title, "newest");
    }

    #[test]
    fn load_surfaces_corrupt_header_id() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let id = MakiId::generate();
        let mut session: TestSession = Session::new("m", "/project");
        session.id = id;

        let path = jsonl_path(dir, id);
        write_legacy_jsonl(&path, &session);

        let corrupted =
            fs::read_to_string(&path)
                .unwrap()
                .replacen(&id.to_string(), "not-a-valid-id", 1);
        fs::write(&path, corrupted).unwrap();

        let err = TestSession::load_from(id, dir).unwrap_err();
        assert!(matches!(err, SessionError::CorruptHeaderId { .. }));
    }

    #[test]
    fn remove_from_cwd_index_matches_legacy_hex_value() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();

        let legacy = "550e8400-e29b-41d4-a716-446655440000";
        let id: MakiId = legacy.parse().unwrap();
        let mut session: TestSession = Session::new("m", "/project");
        session.id = id;

        let mut index: HashMap<String, String> = HashMap::new();
        index.insert("/project".into(), legacy.to_string());
        fs::write(
            dir.join(CWD_INDEX_FILE),
            serde_json::to_vec(&index).unwrap(),
        )
        .unwrap();

        super::remove_from_cwd_index(dir, session.id).unwrap();
        let after = load_cwd_index(dir);
        assert!(!after.contains_key("/project"));
    }

    #[test]
    fn recorded_cwds_lists_the_directory_a_session_ran_in() {
        const SESSION_CWD: &str = "/project/src";
        let tmp = TempDir::new().unwrap();
        let state = StateDir::from_path(tmp.path().to_path_buf());
        let mut session: TestSession = Session::new("m", SESSION_CWD);
        session.save(&claim_in(&state, &session), &state).unwrap();

        assert_eq!(
            super::recorded_cwds(&state.path().join(SESSIONS_DIR), ALL_RECORDED),
            vec![SESSION_CWD.to_owned()]
        );
    }

    /// The freeze that reads this index pays filesystem work per entry, and
    /// the index only ever grows, so it has to stop somewhere. It stops at the
    /// oldest sessions, which are the directories nobody opens any more.
    #[test]
    fn recorded_cwds_keeps_the_most_recent_within_the_limit() {
        const LIMIT: usize = 3;
        const OLD: &str = "/project/old";
        const NEWER: &str = "/project/newer";
        const NEWEST: &str = "/project/newest";
        const FORGOTTEN: &str = "/project/forgotten";
        const SESSIONS: [(&str, &str); 4] = [
            (OLD, "017f0000-0000-7000-8000-000000000001"),
            (NEWER, "018f0000-0000-7000-8000-000000000002"),
            (NEWEST, "019f0000-0000-7000-8000-000000000003"),
            // A version 4 id from before time-ordered ids, which says nothing
            // about when it was used and so goes last.
            (FORGOTTEN, LEGACY_HEX_ID),
        ];
        let tmp = TempDir::new().unwrap();
        for (cwd, id) in SESSIONS {
            update_cwd_index(tmp.path(), cwd, id.parse().unwrap()).unwrap();
        }

        assert_eq!(
            super::recorded_cwds(tmp.path(), LIMIT),
            vec![NEWEST.to_owned(), NEWER.to_owned(), OLD.to_owned()]
        );
    }

    /// Memory stays bounded: past the cap the update path drops the oldest
    /// directories and keeps the newest.
    #[test]
    fn updating_the_cwd_index_drops_its_oldest_directories() {
        const LIMIT: usize = super::MAX_CWD_INDEX_ENTRIES;
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let oldest = "/project/oldest";
        let mut sessions: Vec<(String, MakiId)> = vec![(
            oldest.to_owned(),
            "017f0000-0000-7000-8000-000000000000".parse().unwrap(),
        )];
        for i in 0..LIMIT {
            let id = MakiId::generate();
            sessions.push((format!("/project/dir-{i:04}"), id));
        }
        // Insert oldest first so every newer directory outranks it.
        for (cwd, id) in &sessions {
            update_cwd_index(dir, cwd, *id).unwrap();
        }

        let index = load_cwd_index(dir);
        assert_eq!(index.len(), LIMIT);
        assert!(!index.contains_key(oldest));
        for (cwd, id) in sessions.iter().skip(1) {
            assert_eq!(index.get(cwd), Some(&id.to_string()));
        }
    }

    #[test]
    #[cfg(unix)]
    fn recorded_cwds_resolves_a_session_recorded_through_a_symlink() {
        const PROJECT_DIR: &str = "project";
        const LINK_NAME: &str = "link";
        let tmp = TempDir::new().unwrap();
        let state = StateDir::from_path(tmp.path().join("state"));
        let root = tmp.path().join(PROJECT_DIR);
        fs::create_dir_all(&root).unwrap();
        let link = tmp.path().join(LINK_NAME);
        std::os::unix::fs::symlink(&root, &link).unwrap();

        let mut session: TestSession = Session::new("m", link.to_str().unwrap());
        session.save(&claim_in(&state, &session), &state).unwrap();

        assert_eq!(
            super::recorded_cwds(&state.path().join(SESSIONS_DIR), ALL_RECORDED),
            vec![canonical_key(&root).to_str().unwrap().to_owned()]
        );
    }

    #[test]
    fn title_unicode_safe() {
        let input = "あ".repeat(100);
        let title = generate_title(&[user_message(&input)]);
        assert!(title.len() <= MAX_TITLE_LEN * 4);
        assert!(title.is_char_boundary(title.len()));
    }

    /// A torn tail is what a crash mid-append leaves behind, and the file is
    /// the only thing standing between the user and their conversation, so the
    /// cursor `rewrite` hands back must describe the file it just wrote.
    #[test]
    fn rewrite_replaces_a_torn_file_and_keeps_appending() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut session: TestSession = Session::new("m", "/project");
        session.push_message(user_message("first"));
        drop(SessionLog::rewrite(dir, &claim_for(dir, &session), &session).unwrap());

        let path = jsonl_path(dir, session.id);
        let mut file = OpenOptions::new().append(true).open(&path).unwrap();
        file.write_all(b"{\"t\":\"msg\",\"d\":{\"trun").unwrap();
        drop(file);

        session.push_message(assistant_message("reply"));
        let mut log = SessionLog::rewrite(dir, &claim_for(dir, &session), &session).unwrap();
        session.push_message(user_message("second"));
        log.append(&claim_for(dir, &session), &session).unwrap();
        drop(log);

        let reloaded = TestSession::load_from(session.id, dir).unwrap();
        assert_same_session(&reloaded, &session);
    }

    #[test]
    fn load_newer_version_jsonl_names_the_format() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let found = LOG_FORMAT_VERSION + 1;
        let bad_header = serde_json::json!({
            "t": "header",
            "v": found,
            "id": "01965087-4c71-7f00-8000-000000000000",
            "model": "m",
            "cwd": "/tmp",
            "created_at": 0
        });
        let id: MakiId = "01965087-4c71-7f00-8000-000000000000".parse().unwrap();
        let path = jsonl_path(dir, id);
        fs::write(&path, format!("{}\n", bad_header)).unwrap();

        let err = TestSession::load_from(id, dir).unwrap_err();
        assert!(matches!(err, SessionError::NewerLogFormat { found: f } if f == found));
        let message = err.to_string();
        assert!(
            message.contains(&format!("{NEWER_LOG_FORMAT} {found}")),
            "{message}"
        );
    }

    #[test_case(OLDEST_LOG_FORMAT_VERSION, true      ; "oldest_still_read")]
    #[test_case(LOG_FORMAT_VERSION, true             ; "current_read")]
    #[test_case(OLDEST_LOG_FORMAT_VERSION - 1, false ; "older_than_oldest_refused")]
    #[test_case(LOG_FORMAT_VERSION + 1, false        ; "newer_refused")]
    fn log_format_versions_this_build_reads(v: u32, readable: bool) {
        assert_eq!(check_log_format(v).is_ok(), readable);
    }

    #[test_case(StoredThinking::Off ; "off")]
    #[test_case(StoredThinking::Adaptive ; "adaptive")]
    #[test_case(StoredThinking::Effort { level: Effort::XHigh } ; "effort")]
    #[test_case(StoredThinking::Budget { tokens: 4096 } ; "budget")]
    fn stored_thinking_serde_round_trip(variant: StoredThinking) {
        let json = serde_json::to_string(&variant).unwrap();
        let parsed: StoredThinking = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed, variant);
    }

    #[test_case("off", Ok(StoredThinking::Off) ; "off")]
    #[test_case("adaptive", Ok(StoredThinking::Adaptive) ; "adaptive")]
    #[test_case(" adaptive ", Ok(StoredThinking::Adaptive) ; "trims_whitespace")]
    #[test_case("4096", Ok(StoredThinking::Budget { tokens: 4096 }) ; "valid_budget")]
    #[test_case("1", Ok(StoredThinking::Budget { tokens: 1 }) ; "minimum_budget")]
    #[test_case("0", Err(ThinkingParseError::BudgetZero) ; "budget_zero")]
    #[test_case("fast", Err(ThinkingParseError::Unknown("fast".into())) ; "garbage")]
    #[test_case("high", Ok(StoredThinking::Effort { level: Effort::High }) ; "effort_level")]
    fn parse_setting(input: &str, expected: Result<StoredThinking, ThinkingParseError>) {
        assert_eq!(StoredThinking::parse_setting(input), expected);
    }

    // Six ascending values in a six-variant enum also proves ALL is complete.
    #[test]
    fn effort_all_ascending_with_increasing_percent() {
        for pair in Effort::ALL.windows(2) {
            assert!(pair[0] < pair[1], "ALL must be ascending");
            assert!(
                pair[0].percent() < pair[1].percent(),
                "percent must be strictly increasing"
            );
        }
    }

    #[test]
    fn effort_wire_strings_round_trip() {
        let expected = ["minimal", "low", "medium", "high", "xhigh", "max"];
        for (e, s) in Effort::ALL.into_iter().zip(expected) {
            assert_eq!(e.as_str(), s);
            assert_eq!(s.parse::<Effort>(), Ok(e));
        }
    }

    #[test_case(Effort::High, &[Effort::Low, Effort::Medium, Effort::High], Effort::High ; "exact_match")]
    #[test_case(Effort::Max, &[Effort::Low, Effort::Medium, Effort::High], Effort::High ; "downgrade_to_nearest_lower")]
    #[test_case(Effort::Minimal, &[Effort::Low, Effort::Medium], Effort::Low ; "below_lowest_takes_lowest")]
    #[test_case(Effort::Medium, &[], Effort::Medium ; "empty_supported_keeps_self")]
    #[test_case(Effort::Max, &[Effort::High, Effort::XHigh], Effort::XHigh ; "glm_max_snaps_to_xhigh")]
    fn effort_snap(level: Effort, supported: &[Effort], expected: Effort) {
        assert_eq!(level.snap(supported), expected);
    }

    #[test_case(Effort::Minimal, 32_768, 3_276 ; "minimal_ten_percent")]
    #[test_case(Effort::Medium, 32_768, 13_107 ; "medium_forty_percent")]
    #[test_case(Effort::Max, 32_768, 32_768 ; "max_full_budget")]
    #[test_case(Effort::Minimal, 4_096, 1_024 ; "small_max_floors_at_min")]
    #[test_case(Effort::Max, 512, 1_024 ; "tiny_max_raised_to_floor")]
    fn effort_budget(level: Effort, max: u32, expected: u32) {
        assert_eq!(level.budget(max), expected);
    }

    #[test_case(32_768, 32_768, Effort::Max ; "full_budget_is_max")]
    #[test_case(64_000, 32_768, Effort::Max ; "above_max_is_max")]
    #[test_case(0, 32_768, Effort::Minimal ; "zero_is_minimal")]
    #[test_case(13_107, 32_768, Effort::Medium ; "forty_percent_is_medium")]
    #[test_case(1_024, 0, Effort::Max ; "zero_max_saturates")]
    fn effort_from_budget(n: u32, max: u32, expected: Effort) {
        assert_eq!(Effort::from_budget(n, max), expected);
    }

    #[test]
    fn effort_budget_round_trips_at_realistic_max() {
        const MAX: u32 = 32_768;
        for e in Effort::ALL {
            assert_eq!(Effort::from_budget(e.budget(MAX), MAX), e);
        }
    }

    #[test]
    fn session_meta_backward_compat_defaults() {
        let json = r#"{"mode":"build"}"#;
        let meta: super::SessionMeta = serde_json::from_str(json).unwrap();
        assert!(meta.thinking.is_none());
        assert!(!meta.fast);
        assert!(!meta.workflow);
        assert!(meta.yolo.is_none());
    }

    #[test]
    fn session_meta_persists_through_save_load() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut session: TestSession = Session::new("m", "/project");
        session.meta.thinking = Some(StoredThinking::Budget { tokens: 8192 });
        session.meta.fast = true;
        session.meta.workflow = true;
        session.meta.yolo = Some(true);
        session.save_to(&claim_for(dir, &session), dir).unwrap();

        let loaded = TestSession::load_from(session.id, dir).unwrap();
        assert_eq!(
            loaded.meta.thinking,
            Some(StoredThinking::Budget { tokens: 8192 })
        );
        assert!(loaded.meta.fast);
        assert!(loaded.meta.workflow);
        assert_eq!(loaded.meta.yolo, Some(true));
    }

    #[test]
    fn crash_recovery_preserves_tool_outputs_around_corrupt_line() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut session: TestSession = Session::new("m", "/project");
        session.push_message(user_message("first"));
        session
            .tool_outputs
            .insert("t1".into(), Arc::new(serde_json::json!({"result": "ok"})));
        let mut log = SessionLog::rewrite(dir, &claim_for(dir, &session), &session).unwrap();
        log.append(&claim_for(dir, &session), &session).unwrap();

        let path = jsonl_path(dir, session.id);
        let mut file = OpenOptions::new().append(true).open(&path).unwrap();
        file.write_all(b"CORRUPT\n").unwrap();
        drop(file);
        append_raw_msg(&path, user_message("second"));

        let loaded = TestSession::load_from(session.id, dir).unwrap();
        assert_eq!(loaded.messages().len(), 2);
        assert!(loaded.tool_outputs().contains_key("t1"));
    }

    /// A log whose header is unreadable is not an empty slot: the file is
    /// there, and a caller that creates a session on `NotFound` would write
    /// over whatever it holds.
    #[test]
    fn corrupt_header_line_only_is_not_reported_as_missing() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let id: MakiId = "01965087-4c71-7f00-8000-000000000000".parse().unwrap();
        let path = jsonl_path(dir, id);
        fs::write(&path, "NOT_A_HEADER\n").unwrap();

        let err = TestSession::load_from(id, dir).unwrap_err();
        assert!(matches!(err, SessionError::MissingHeader { .. }), "{err}");
        assert!(!err.is_not_found());
    }

    #[test]
    fn empty_file_reports_missing_header() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let id: MakiId = "01965087-4c71-7f00-8000-000000000001".parse().unwrap();
        let path = jsonl_path(dir, id);
        fs::write(&path, b"").unwrap();

        let err = TestSession::load_from(id, dir).unwrap_err();
        assert!(matches!(err, SessionError::MissingHeader { .. }), "{err}");
        assert!(!err.is_not_found());
    }

    #[test]
    fn load_tolerates_missing_trailing_newline() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut session: TestSession = Session::new("m", "/project");
        session.push_message(user_message("one"));
        session.push_message(user_message("two"));
        session.save_to(&claim_for(dir, &session), dir).unwrap();

        let path = jsonl_path(dir, session.id);
        let mut bytes = fs::read(&path).unwrap();
        assert_eq!(bytes.pop(), Some(b'\n'));
        fs::write(&path, &bytes).unwrap();

        let loaded = TestSession::load_from(session.id, dir).unwrap();
        assert_eq!(loaded.messages().len(), 2);
        assert_eq!(loaded.cwd, "/project");
    }

    #[test]
    fn empty_lines_in_jsonl_are_skipped() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut session: TestSession = Session::new("m", "/project");
        session.push_message(user_message("msg"));
        session.save_to(&claim_for(dir, &session), dir).unwrap();

        let path = jsonl_path(dir, session.id);
        let mut file = OpenOptions::new().append(true).open(&path).unwrap();
        file.write_all(b"\n\n\n").unwrap();
        drop(file);
        append_raw_msg(&path, user_message("after"));

        let loaded = TestSession::load_from(session.id, dir).unwrap();
        assert_eq!(loaded.messages().len(), 2);
    }

    #[test_case(br#"{"t":"future_type","d":{}}"# ; "unknown_type")]
    #[test_case(br#"{"t":"frame","d":{"system":"s"}}"# ; "malformed_frame")]
    fn unparseable_record_is_skipped(record: &[u8]) {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut session: TestSession = Session::new("m", "/project");
        session.push_message(user_message("first"));
        session.save_to(&claim_for(dir, &session), dir).unwrap();

        let path = jsonl_path(dir, session.id);
        let mut file = OpenOptions::new().append(true).open(&path).unwrap();
        file.write_all(record).unwrap();
        file.write_all(b"\n").unwrap();
        drop(file);
        append_raw_msg(&path, user_message("second"));

        let loaded = TestSession::load_from(session.id, dir).unwrap();
        assert_eq!(loaded.messages().len(), 2);
    }

    #[test]
    fn scan_returns_latest_title_after_multiple_appends() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut session: TestSession = Session::new("m", "/project");
        session.push_message(user_message("first"));
        let mut log = SessionLog::rewrite(dir, &claim_for(dir, &session), &session).unwrap();

        session.title = "v1".into();
        session.push_message(assistant_message("reply"));
        log.append(&claim_for(dir, &session), &session).unwrap();

        session.title = "v2".into();
        session.push_message(user_message("second"));
        log.append(&claim_for(dir, &session), &session).unwrap();

        let list = TestSession::list_in("/project", dir).unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].title, "v2");
    }

    #[test]
    fn scan_returns_default_title_for_header_only_file() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let session: TestSession = Session::new("m", "/project");
        let path = jsonl_path(dir, session.id);
        let header = serde_json::json!({"t":"header","v":2,"id":session.id,"model":"m","cwd":"/project","created_at":0});
        fs::write(&path, format!("{}\n", header)).unwrap();

        let list = TestSession::list_in("/project", dir).unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].title, DEFAULT_TITLE);
    }

    #[test]
    fn scan_handles_large_meta_record() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut session: TestSession = Session::new("m", "/project");
        session.push_message(user_message("msg"));
        let mut log = SessionLog::rewrite(dir, &claim_for(dir, &session), &session).unwrap();

        session.title = "big-meta".into();
        session.meta.input_draft = Some("x".repeat(TAIL_BUF as usize * 2));
        session.push_message(assistant_message("reply"));
        log.append(&claim_for(dir, &session), &session).unwrap();

        let list = TestSession::list_in("/project", dir).unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].title, "big-meta");
    }

    // -- The log never guesses --

    const PROPERTY_SEED: u64 = 0x2545_F491_4F6C_DD1D;
    const PROPERTY_STEPS: usize = 500;
    const MUTATION_KINDS: u64 = 10;
    const EXTERNAL_TRUNCATION: u64 = 12;

    /// Deterministic xorshift so a failure is always the same failure.
    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }

        fn below(&mut self, n: u64) -> u64 {
            self.next() % n
        }
    }

    fn tool_message(id: &str) -> Value {
        serde_json::json!({ "role": "assistant", "tool": id })
    }

    fn tool_ids(m: &Value) -> Vec<String> {
        m.get("tool")
            .and_then(Value::as_str)
            .map(|s| vec![s.to_owned()])
            .unwrap_or_default()
    }

    /// What the storage writer does: append while the epoch holds, rewrite the
    /// whole file otherwise.
    fn write_through(log: &mut SessionLog, dir: &Path, session: &TestSession) {
        let claim = claim_for(dir, session);
        match log.append(&claim, session) {
            Err(SessionError::LogDiverged { .. }) => {
                *log = SessionLog::rewrite(dir, &claim, session).unwrap()
            }
            other => other.unwrap(),
        }
    }

    #[track_caller]
    fn assert_same_session(loaded: &TestSession, expected: &TestSession) {
        assert_eq!(loaded.messages(), expected.messages(), "messages");
        assert_eq!(loaded.tool_outputs(), expected.tool_outputs(), "outputs");
        assert_eq!(
            loaded.subagent_messages(),
            expected.subagent_messages(),
            "subagent messages",
        );
        assert_eq!(loaded.title, expected.title, "title");
        assert_eq!(loaded.meta, expected.meta, "meta");
        assert_eq!(loaded.frame(), expected.frame(), "frame");
        assert_eq!(loaded.updated_at, expected.updated_at, "updated_at");
        assert_eq!(
            loaded.last_message_at, expected.last_message_at,
            "last_message_at",
        );
    }

    fn mutate(session: &mut TestSession, rng: &mut Rng, step: usize) {
        let slot = format!("t{}", rng.below(4));
        match rng.below(MUTATION_KINDS) {
            0 => session.push_message(user_message(&format!("msg-{step}"))),
            1 => {
                session.push_message(tool_message(&slot));
                session.push_message(assistant_message("reply"));
            }
            2 => session.insert_tool_output(slot, Arc::new(Value::from(format!("out-{step}")))),
            3 => {
                let len = rng.below(4) as usize;
                let msgs = (0..len)
                    .map(|i| user_message(&format!("sub-{i}")))
                    .collect();
                session.set_subagent_messages(slot, msgs, no_tool_ids);
            }
            4 => {
                let len = session.messages().len();
                session.truncate_messages(len.saturating_sub(1 + rng.below(3) as usize));
            }
            5 => session.replace_messages(vec![user_message(&format!("fresh-{step}"))]),
            6 => session.prune_orphans(tool_ids),
            7 => session.set_frame(Some(Arc::new(StoredFrame::new(
                format!("system-{step}"),
                format!("hash-{step}"),
                Default::default(),
                Vec::new(),
            )))),
            8 => session.set_frame(None),
            _ => {
                session.set_title(format!("title-{step}"));
                session.set_meta(SessionMeta {
                    input_draft: Some(format!("draft-{step}")),
                    ..session.meta.clone()
                });
            }
        }
    }

    /// Every mutation kind in random order, snapshots dropped here and there
    /// like the writer coalescing them, and the file clobbered now and then.
    /// Whatever the script, reloading must give back the live session.
    #[test]
    fn random_mutation_script_round_trips_through_the_log() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut session: TestSession = Session::new("m", "/project");
        let mut log = SessionLog::rewrite(dir, &claim_for(dir, &session), &session).unwrap();
        let mut rng = Rng(PROPERTY_SEED);

        for step in 0..PROPERTY_STEPS {
            mutate(&mut session, &mut rng, step);
            // Dropping a snapshot is what coalescing does, and the next write
            // must still land on a file that matches.
            if rng.below(3) == 0 {
                continue;
            }
            if rng.below(EXTERNAL_TRUNCATION) == 0 {
                let path = jsonl_path(dir, session.id);
                let len = std::fs::metadata(&path).unwrap().len();
                OpenOptions::new()
                    .write(true)
                    .open(&path)
                    .unwrap()
                    .set_len(len / 2)
                    .unwrap();
            }
            write_through(&mut log, dir, &session);
        }
        write_through(&mut log, dir, &session);

        let loaded = TestSession::load_from(session.id, dir).unwrap();
        assert_same_session(&loaded, &session);
    }

    #[test]
    fn externally_truncated_log_is_rewritten_not_appended() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut session: TestSession = Session::new("m", "/project");
        session.push_message(user_message("hello"));
        let mut log = SessionLog::rewrite(dir, &claim_for(dir, &session), &session).unwrap();

        let path = jsonl_path(dir, session.id);
        OpenOptions::new()
            .write(true)
            .open(&path)
            .unwrap()
            .set_len(0)
            .unwrap();

        session.push_message(assistant_message("reply"));
        assert!(matches!(
            log.append(&claim_for(dir, &session), &session),
            Err(SessionError::LogDiverged { .. }),
        ));
        drop(SessionLog::rewrite(dir, &claim_for(dir, &session), &session).unwrap());

        let loaded = TestSession::load_from(session.id, dir).unwrap();
        assert_same_session(&loaded, &session);
    }

    /// `Arc::make_mut` deep-copies the session while the writer holds the last
    /// snapshot, and a checkpoint that changes nothing must not pay for it.
    #[test]
    fn unchanged_checkpoint_does_not_clone_the_session() {
        let mut session: TestSession = Session::new("m", "/project");
        session.push_message(user_message("hello"));
        let snapshot = HistorySnapshot::new(session.messages().to_vec());
        let mut session = Arc::new(session);
        let meta = session.meta.clone();
        Session::checkpoint(
            &mut session,
            Some(&snapshot),
            meta.clone(),
            Value::Null,
            no_tool_ids,
        );

        let held = Arc::clone(&session);
        Session::checkpoint(
            &mut session,
            Some(&snapshot),
            meta.clone(),
            Value::Null,
            no_tool_ids,
        );
        assert!(Arc::ptr_eq(&held, &session), "no change, no clone");

        Session::checkpoint(
            &mut session,
            Some(&snapshot),
            SessionMeta {
                input_draft: Some("draft".into()),
                ..meta
            },
            Value::Null,
            no_tool_ids,
        );
        assert!(!Arc::ptr_eq(&held, &session));
        assert_eq!(session.meta.input_draft.as_deref(), Some("draft"));
        assert!(session.revision() > held.revision());
    }

    /// What the owner types sits in `meta`, so `content_revision` is what tells
    /// a keystroke, which can wait for the ones behind it, from a tool result,
    /// which has to be on disk before the next crash.
    #[test]
    fn a_meta_only_change_leaves_content_revision_alone() {
        let mut session: TestSession = Session::new("m", "/project");
        let (revision, content) = (session.revision(), session.content_revision());

        session.set_meta(SessionMeta {
            input_draft: Some(PENDING_DRAFT.into()),
            ..session.meta.clone()
        });
        assert!(session.revision() > revision, "still needs writing");
        assert_eq!(session.content_revision(), content, "but it can wait");

        session.push_message(user_message("hello"));
        assert!(session.content_revision() > content);
    }

    /// A writer kind only a newer maki knows must not lose this one the meta
    /// line it sits in.
    #[test_case("agent", StoredWriters::Agent ; "known")]
    #[test_case("from_the_future", StoredWriters::Unknown ; "from_a_newer_maki")]
    fn draft_writers_load(stored: &str, loaded: StoredWriters) {
        let mut meta = serde_json::to_value(SessionMeta::default()).unwrap();
        meta["input_draft_writers"] = json!(stored);

        let meta: SessionMeta = serde_json::from_value(meta).unwrap();

        assert_eq!(meta.input_draft_writers, Some(loaded));
    }

    /// A mutator called with the value already there is not a change, and a
    /// truncate that cuts nothing must leave the epoch alone or every open
    /// cursor into the log dies for nothing.
    #[test]
    fn no_op_mutators_leave_the_session_and_its_cursors_alone() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut session: TestSession = Session::new("m", "/project");
        session.push_message(user_message("a"));
        session.push_message(assistant_message("b"));
        let mut log = SessionLog::rewrite(dir, &claim_for(dir, &session), &session).unwrap();
        let (revision, updated_at, epoch) = (session.revision(), session.updated_at, session.epoch);

        session.set_title(session.title.clone());
        session.set_meta(session.meta.clone());
        session.truncate_messages(session.messages().len());
        session.truncate_messages(session.messages().len() + 1);

        assert_eq!(session.revision(), revision);
        assert_eq!(session.updated_at, updated_at);
        assert_eq!(session.epoch, epoch);

        session.push_message(user_message("c"));
        log.append(&claim_for(dir, &session), &session).unwrap();
        let loaded = TestSession::load_from(session.id, dir).unwrap();
        assert_same_session(&loaded, &session);
    }

    /// A checkpoint runs every frame while a turn streams, and only a
    /// snapshot from another run (or one that shrank) can have dropped a
    /// turn. The lost-id scan walks both transcripts, so an append from the
    /// run this session already holds must skip it, while a rewritten log
    /// still loses the state its dropped turns held.
    #[test]
    fn an_append_from_the_same_run_scans_for_no_lost_ids() {
        let scans = Arc::new(AtomicUsize::new(0));
        // Test messages are {role, content:[{type:text,text}]} objects, so the
        // counting extractor reads the text block as the stand-in tool id.
        let counting = {
            let scans = Arc::clone(&scans);
            move |m: &Value| -> Vec<String> {
                scans.fetch_add(1, Ordering::Relaxed);
                m.get("content")
                    .and_then(|c| c.as_array())
                    .and_then(|blocks| blocks.first())
                    .and_then(|b| b.get("text"))
                    .and_then(|t| t.as_str())
                    .into_iter()
                    .map(str::to_owned)
                    .collect()
            }
        };
        let mut produced = HistorySnapshot::new(vec![user_message("turn-one")]);
        let mut session: Arc<TestSession> = Arc::new(Session::new("m", "/project"));
        let meta = session.meta.clone();

        Session::checkpoint(
            &mut session,
            Some(&produced),
            meta.clone(),
            Value::Null,
            &counting,
        );
        assert_eq!(
            scans.load(Ordering::Relaxed),
            1,
            "the first adoption compares against an empty log"
        );

        for step in 0..3 {
            Arc::make_mut(&mut produced.messages).push(assistant_message(&format!("reply-{step}")));
            Session::checkpoint(
                &mut session,
                Some(&produced),
                meta.clone(),
                Value::Null,
                &counting,
            );
            assert_eq!(session.messages().len(), 2 + step, "the append did land");
        }
        assert_eq!(
            scans.load(Ordering::Relaxed),
            1,
            "an append from the same run cannot drop an id, so it scans for none"
        );

        Arc::make_mut(&mut session).insert_tool_output("turn-one".into(), Arc::new(Value::Null));
        Arc::make_mut(&mut session).insert_tool_output("reply-0".into(), Arc::new(Value::Null));
        let rewritten = HistorySnapshot::new(vec![user_message("turn-one")]);
        let before = scans.load(Ordering::Relaxed);
        Session::checkpoint(&mut session, Some(&rewritten), meta, Value::Null, &counting);
        assert!(
            scans.load(Ordering::Relaxed) > before,
            "a rewritten log did scan"
        );
        assert!(!session.tool_outputs().contains_key("reply-0"));
        assert!(session.tool_outputs().contains_key("turn-one"));
    }

    /// Every frame checkpoints, so a checkpoint that only grew the message list
    /// must stay a small append instead of rewriting the whole file.
    #[test]
    fn successive_checkpoints_from_one_run_stay_appendable() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut produced = HistorySnapshot::new(vec![user_message("a")]);
        let mut session: Arc<TestSession> = Arc::new(Session::new("m", "/project"));
        let meta = session.meta.clone();
        Session::checkpoint(
            &mut session,
            Some(&produced),
            meta.clone(),
            Value::Null,
            no_tool_ids,
        );

        let mut log = SessionLog::rewrite(dir, &claim_for(dir, &session), &session).unwrap();
        for step in 0..3 {
            Arc::make_mut(&mut produced.messages).push(assistant_message(&format!("reply-{step}")));
            Session::checkpoint(
                &mut session,
                Some(&produced),
                meta.clone(),
                Value::Null,
                no_tool_ids,
            );
            log.append(&claim_for(dir, &session), &session).unwrap();
        }

        let loaded = TestSession::load_from(session.id, dir).unwrap();
        assert_same_session(&loaded, &session);
    }

    /// The writer keeps the previous snapshot alive, so the UI ends up mutating
    /// a deep copy from `Arc::make_mut`. The copy inherits the run token, so the
    /// cursors the writer holds still describe it.
    #[test]
    fn append_cursor_survives_the_clone_arc_make_mut_hands_the_ui() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut base: TestSession = Session::new("m", "/project");
        base.push_message(user_message("a"));
        let mut log = SessionLog::rewrite(dir, &claim_for(dir, &base), &base).unwrap();

        let mut session = Arc::new(base);
        let held = Arc::clone(&session);
        let live = Arc::make_mut(&mut session);
        live.push_message(assistant_message("b"));
        live.insert_tool_output("t1".into(), Arc::new(Value::from("out")));
        live.set_subagent_messages("s1".into(), vec![user_message("sub")], no_tool_ids);

        log.append(&claim_for(dir, &session), &session).unwrap();

        assert_eq!(held.messages().len(), 1, "the writer's snapshot is frozen");
        let loaded = TestSession::load_from(session.id, dir).unwrap();
        assert_same_session(&loaded, &session);
    }

    /// The corruption the epoch exists for. A rewind mints a new run, so a
    /// snapshot still in flight carries the pre-rewind messages: longer than
    /// the rewritten log, yet sharing only its head. Going by length alone
    /// would splice its tail on and leave disk holding `[a, d, c]` while the
    /// session holds `[a, b, c]`.
    #[test]
    fn stale_snapshot_after_a_rewind_is_rewritten_not_spliced() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let produced = HistorySnapshot::new(vec![
            user_message("a"),
            assistant_message("b"),
            user_message("c"),
        ]);
        let mut session: Arc<TestSession> = Arc::new(Session::new("m", "/project"));
        let meta = session.meta.clone();
        Session::checkpoint(
            &mut session,
            Some(&produced),
            meta.clone(),
            Value::Null,
            no_tool_ids,
        );
        let mut log = SessionLog::rewrite(dir, &claim_for(dir, &session), &session).unwrap();

        let live = Arc::make_mut(&mut session);
        live.truncate_messages(1);
        live.push_message(user_message("d"));
        write_through(&mut log, dir, &session);

        Session::checkpoint(
            &mut session,
            Some(&produced),
            meta,
            Value::Null,
            no_tool_ids,
        );
        let path = jsonl_path(dir, session.id);
        let size_before = fs::metadata(&path).unwrap().len();
        assert!(matches!(
            log.append(&claim_for(dir, &session), &session),
            Err(SessionError::LogDiverged { .. }),
        ));
        assert_eq!(
            fs::metadata(&path).unwrap().len(),
            size_before,
            "a refused append must not have written half of itself"
        );
        drop(SessionLog::rewrite(dir, &claim_for(dir, &session), &session).unwrap());

        let loaded = TestSession::load_from(session.id, dir).unwrap();
        assert_same_session(&loaded, &session);
    }
    /// The picker's date, and the bug it came from: `updated_at` moves on ANY
    /// write, so focusing a session (which opens it, restores a draft, adopts a
    /// model) rewrote the date under the user's eyes. A session nobody had spoken
    /// in since yesterday said "just now" the moment it was looked at. The
    /// conversation date must move only when the transcript does.
    #[test]
    fn last_message_at_only_moves_with_the_transcript() {
        let mut session: TestSession = Session::new("model", "/p");

        // A fresh session has nothing to date itself by but its creation.
        assert_eq!(session.last_message_at, session.created_at);

        session.push_message(user_message("hello"));
        let after_message = session.last_message_at;
        assert!(after_message >= session.created_at, "a message lands");

        // UI-only writes: a draft, the mode, the yolo toggle, a model swap. None
        // of them is a word the user or the agent said, so none may move the date.
        let mut meta = session.meta.clone();
        meta.input_draft = Some("half typed thought".into());
        session.set_meta(meta);
        session.set_title("a title".into());
        session.set_model("other/model".into());
        assert_eq!(
            session.last_message_at, after_message,
            "a UI write must not move the conversation date",
        );
        assert!(
            session.updated_at >= session.last_message_at,
            "updated_at is the one that moves on a UI write",
        );

        // Reloading a session re-adopts the SAME messages under a new epoch: the
        // transcript did not move, so neither may the date.
        let before_adopt = session.last_message_at;
        let snapshot = HistorySnapshot::new(session.messages().to_vec());
        let mut shared = Arc::new(session);
        let meta = shared.meta.clone();
        Session::checkpoint(&mut shared, Some(&snapshot), meta, Value::Null, no_tool_ids);
        let session = Arc::try_unwrap(shared).unwrap();
        assert_eq!(
            session.last_message_at, before_adopt,
            "adopting an unchanged transcript under a new epoch is not a new message",
        );

        // An append to that same run IS a new message.
        let mut session = session;
        session.push_message(assistant_message("hi"));
        assert!(
            session.last_message_at >= after_message,
            "a new message moves the date",
        );
    }

    /// The date survives the round trip through disk, and rides the meta record
    /// the picker's list scan reads from the file's tail.
    #[test]
    fn last_message_at_round_trips_and_feeds_the_list() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut session: TestSession = Session::new("model", "/p");
        session.push_message(user_message("hello"));

        let claim = claim_for(dir, &session);
        SessionLog::rewrite(dir, &claim, &session).unwrap();
        drop(claim);

        let text = fs::read_to_string(jsonl_path(dir, session.id)).unwrap();
        let meta = text
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .find(|record| record["t"] == "meta")
            .expect("saved session has a meta record");
        assert_eq!(
            meta["last_message_at"].as_u64(),
            Some(session.last_message_at),
            "the meta record carries the conversation date",
        );

        let loaded = TestSession::load_from(session.id, dir).unwrap();
        assert_eq!(loaded.last_message_at, session.last_message_at, "reload");

        let listed = TestSession::list_in("/p", dir).unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(
            listed[0].last_message_at, session.last_message_at,
            "the list scan dates the session by its conversation",
        );
    }

    /// A log written before the field existed has no answer of its own: its last
    /// write is the closest thing to one, and it is frozen there so a later UI
    /// edit still cannot move the date.
    #[test]
    fn a_legacy_log_backfills_last_message_at_from_updated_at() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let legacy: MakiId = "550e8400-e29b-41d4-a716-446655440000".parse().unwrap();
        let path = jsonl_path(dir, legacy);
        fs::create_dir_all(dir).unwrap();
        fs::write(
        &path,
        concat!(
            r#"{"t":"header","v":3,"id":"550e8400-e29b-41d4-a716-446655440000","model":"m","cwd":"/p","created_at":100}"#,
            "\n",
            r#"{"t":"meta","title":"t","token_usage":null,"updated_at":500,"usage_by_model":{}}"#,
            "\n",
        ),
    )
    .unwrap();
        let loaded = TestSession::load_from(legacy, dir).unwrap();
        assert_eq!(
            loaded.last_message_at, 500,
            "a legacy log is dated by its last write, once",
        );

        let listed = TestSession::list_in("/p", dir).unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].last_message_at, 500);
    }

    /// A session and the session it mirrors (a goal judge and the session it
    /// judges) show one date, so whichever of the pair moved last dates both.
    /// A stale member never re-dates one that has moved on, and the adopted
    /// date rides the meta record like any other.
    #[test]
    fn share_message_date_adopts_the_pairs_date_forward_only() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut session: TestSession = Session::new("model", "/p");
        session.push_message(user_message("hello"));

        let claim = claim_for(dir, &session);
        SessionLog::rewrite(dir, &claim, &session).unwrap();
        drop(claim);
        let pair_date = session.last_message_at + 500;

        // The transcript moved on after the pair: the mirror's stale date must
        // not drag it back, and a date-only write is not a content change.
        let content = session.content_revision();
        let own_date = session.last_message_at;
        session.share_message_date(pair_date - 900);
        assert_eq!(
            session.last_message_at, own_date,
            "an older date is refused"
        );
        assert_eq!(
            session.content_revision(),
            content,
            "a date-only write leaves content_revision alone",
        );

        // A newer date is adopted, and it survives the round trip and the scan.
        session.share_message_date(pair_date);
        assert_eq!(session.last_message_at, pair_date);

        let claim = claim_for(dir, &session);
        SessionLog::rewrite(dir, &claim, &session).unwrap();
        drop(claim);
        let loaded = TestSession::load_from(session.id, dir).unwrap();
        assert_eq!(loaded.last_message_at, pair_date, "reload");
        let listed = TestSession::list_in("/p", dir).unwrap();
        assert_eq!(listed[0].last_message_at, pair_date, "list scan");
    }
}
