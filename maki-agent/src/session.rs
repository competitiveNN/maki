//! The one vocabulary every driver uses to talk about a persisted session.

use std::sync::Arc;

use arc_swap::ArcSwap;
use maki_providers::{ContextGauge, Message, TokenUsage};
use maki_storage::StateDir;
use maki_storage::frame::StoredFrame;
use maki_storage::id::{MakiId, SessionRef};
use maki_storage::sessions::{
    SAVE_FAILED, Session, SessionClaim, SessionError, SessionMeta, StoredMode, StoredThinking,
};
use thiserror::Error;
use tracing::warn;

use crate::agent::{
    History, HistorySnapshot, RunContextBuilder, SharedHeader, SharedMessages, publish_live_session,
};
use crate::types::EventSender;
use crate::{
    AgentInput, AgentMode, AgentRunParams, RunLedger, RunTotals, SessionMailbox, ToolOutput,
};

pub const NOTHING_TO_STORE: &str = "session has no messages, nothing to store";

/// The one spelling of a persisted maki session. It cannot live in
/// maki-storage: [`ToolOutput`] is ours, and maki-storage must not depend on us.
pub type StoredSession = Session<Message, TokenUsage, ToolOutput>;

/// Drops text outputs the main transcript's `ToolResult` already carries
/// verbatim. A structured output still needs its `Out` record: the result text
/// cannot rebuild its display. A text output with plugin state, one whose
/// text is not the stored result, or one carrying instructions the result
/// text does not hold stays too: the result is built from `as_text()`, which
/// appends instructions, so a result without them would lose the instruction
/// segments a reload rebuilds from the record. `loaded_tools` on the record
/// stays too: the result block copies it, but a tool_search/call that loaded
/// deferred tools rebuilds its display from the record's list, so dropping
/// it loses the load names. `Markdown` and `ReadDir` stay too: they are
/// display flavors the result text does not carry (the reload synthesizes a
/// `Plain` row without the record). An id that also appears in a
/// subagent transcript stays regardless: a task tab renders its rows from the
/// Out records after a reload, so a shared id must not lose its record just
/// because the main transcript duplicates it. Idempotent.
/// Whether [`prune_duplicate_tool_outputs`] would drop any Out record.
/// The shared-Arc flush gates test this first, so an unchanged flush
/// keeps its allocation instead of paying `Arc::make_mut` for zero change.
pub fn has_duplicate_tool_outputs(session: &StoredSession) -> bool {
    // Ids a subagent transcript carries: their Out records are the task
    // tab's display source, so the main transcript's duplicate never drops
    // them. (Ids are unique per call in practice; this guards the mixed
    // case the doc above promises.) Both call and result blocks count: a
    // transcript row renders from the record either way.
    let subagent_ids: std::collections::HashSet<&str> = session
        .subagent_messages()
        .values()
        .flat_map(|msgs| msgs.iter())
        .flat_map(|m| &m.content)
        .filter_map(|block| match block {
            maki_providers::ContentBlock::ToolUse { id, .. } => Some(id.as_str()),
            maki_providers::ContentBlock::ToolResult { tool_use_id, .. } => {
                Some(tool_use_id.as_str())
            }
            _ => None,
        })
        .collect();
    session.messages().iter().flat_map(|m| &m.content).any(|block| {
        let maki_providers::ContentBlock::ToolResult {
            tool_use_id,
            content,
            ..
        } = block
        else {
            return false;
        };
        if subagent_ids.contains(tool_use_id.as_str()) {
            return false;
        }
        let Some(output) = session.tool_outputs().get(tool_use_id) else {
            return false;
        };
        let text = match output.as_ref() {
            // Only Plain drops: Markdown and ReadDir are display flavors the
            // result text does not carry, so a reload would rebuild the row
            // as Plain and lose the rendering (and ReadDir's annotation).
            ToolOutput::Plain(t)
                if t.state.is_none()
                    && t.instructions.as_deref().is_none_or(|b| b.is_empty())
                    && t.loaded_tools.is_empty() =>
            {
                &t.text
            }
            ToolOutput::Batch { text } => text,
            _ => return false,
        };
        text.as_str() == content.as_ref()
    })
}

pub fn prune_duplicate_tool_outputs(session: &mut StoredSession) {
    // Ids a subagent transcript carries: their Out records are the task
    // tab's display source, so the main transcript's duplicate never drops
    // them. (Ids are unique per call in practice; this guards the mixed
    // case the doc above promises.) Both call and result blocks count: a
    // transcript row renders from the record either way.
    let subagent_ids: std::collections::HashSet<&str> = session
        .subagent_messages()
        .values()
        .flat_map(|msgs| msgs.iter())
        .flat_map(|m| &m.content)
        .filter_map(|block| match block {
            maki_providers::ContentBlock::ToolUse { id, .. } => Some(id.as_str()),
            maki_providers::ContentBlock::ToolResult { tool_use_id, .. } => {
                Some(tool_use_id.as_str())
            }
            _ => None,
        })
        .collect();
    let mut duplicated = std::collections::HashSet::new();
    for message in session.messages() {
        for block in &message.content {
            let maki_providers::ContentBlock::ToolResult {
                tool_use_id,
                content,
                ..
            } = block
            else {
                continue;
            };
            let Some(output) = session.tool_outputs().get(tool_use_id) else {
                continue;
            };
            let text = match output.as_ref() {
                // Only Plain drops: Markdown and ReadDir are display flavors
                // the result text does not carry, so a reload would rebuild
                // the row as Plain and lose the rendering (and ReadDir's
                // annotation).
                ToolOutput::Plain(t)
                    if t.state.is_none()
                        && t.instructions.as_deref().is_none_or(|b| b.is_empty())
                        && t.loaded_tools.is_empty() =>
                {
                    &t.text
                }
                ToolOutput::Batch { text } => text,
                _ => continue,
            };
            if text.as_str() == content.as_ref() && !subagent_ids.contains(tool_use_id.as_str()) {
                duplicated.insert(tool_use_id.clone());
            }
        }
    }
    session
        .tool_outputs_mut()
        .retain(|id, _| !duplicated.contains(id));
}

/// Legacy session files carry full before/after snapshots in every diff
/// output (hundreds of MB on the largest). Shrink each to its
/// changed-region excerpt right after a load, so the stored session a
/// run continues stays small in RAM and on the next rewrite; the
/// excerpt renders the same diff. Also caps oversized plain-text outputs
/// at [`crate::types::MAX_STORED_OUTPUT_BYTES`]. Every loader that resumes or forks a
/// session calls this; one-shot export reads deliberately do not, since
/// an export is a faithful transcript.
pub fn prune_diff_outputs(session: &mut StoredSession) {
    // Duplicates before caps: capping first rewrites the text, after which it
    // no longer equals the transcript's ToolResult and the redundant Out
    // record survives at the cap instead of dropping entirely.
    prune_duplicate_tool_outputs(session);
    for output in session.tool_outputs_mut().values_mut() {
        // Under-cap outputs keep their allocation: `Arc::make_mut` here would
        // deep-clone shared outputs (the UI writer's session Arc is shared
        // with the live tab) on every persist, for zero change.
        if !output.needs_prune() {
            continue;
        }
        let output = Arc::make_mut(output);
        output.prune_diff_snapshots();
        output.prune_oversized_text();
    }
}

/// The one write funnel for a stored session: shrink any full diff
/// snapshots in RAM, then persist through the claim's cheapest writer
/// (an append with a live cursor, a full rewrite otherwise). Load-side
/// pruning already shrinks a resumed session; this keeps a session that
/// reached RAM another way (import, a fork copy, a faithful read saved
/// again) from putting full snapshots back on disk. Pruning is idempotent,
/// so a session the loaders and the creation site already shrank pays one
/// pass and writes nothing new.
pub fn persist_stored(
    session: &mut StoredSession,
    claim: &SessionClaim,
) -> Result<(), SessionError> {
    prune_diff_outputs(session);
    claim.persist(session)
}

#[derive(Debug, Error)]
pub enum StoreError {
    #[error("{NOTHING_TO_STORE}")]
    Empty,
    #[error(transparent)]
    Session(#[from] SessionError),
}

/// Writes a session nobody holds yet, under its own claim, which drops once
/// it is on disk.
pub fn store_new(session: StoredSession, dir: &StateDir) -> Result<MakiId, StoreError> {
    let claim = SessionClaim::acquire(session.id, dir)?;
    save_new(session, &claim, dir)
}

/// Every new session reaches the disk through here. One with no messages is
/// refused, since the picker and `--continue` would offer it as a dead entry.
/// The check runs on what is about to be written, so a history that repaired
/// down to nothing is caught too.
pub fn save_new(
    mut session: StoredSession,
    claim: &SessionClaim,
    dir: &StateDir,
) -> Result<MakiId, StoreError> {
    if session.messages().is_empty() {
        return Err(StoreError::Empty);
    }
    prune_diff_outputs(&mut session);
    session.save(claim, dir)?;
    Ok(session.id)
}

/// What a session says about itself besides its transcript: what export and
/// `maki.session.read` answer with.
#[derive(Debug, Clone, PartialEq)]
pub struct SessionHeader {
    pub cwd: String,
    /// Empty until a turn picks one.
    pub model: String,
    pub title: String,
    pub symbol: Option<String>,
    pub mode: Option<StoredMode>,
    pub thinking: Option<StoredThinking>,
    pub fast: bool,
    pub usage: TokenUsage,
    pub context_size: u32,
    pub updated_at: u64,
    /// Last transcript change, unix seconds. See `Session::last_message_at`.
    pub last_message_at: u64,
    /// A turn is running. Always false for a session read from disk.
    pub working: bool,
}

impl SessionHeader {
    pub fn of(session: &StoredSession) -> Self {
        Self {
            cwd: session.cwd.clone(),
            model: session.model.clone(),
            title: session.title.clone(),
            symbol: session.symbol.clone(),
            mode: session.meta.mode,
            thinking: session.meta.thinking,
            fast: session.meta.fast,
            usage: session.token_usage,
            context_size: session.meta.context_size,
            updated_at: session.updated_at,
            last_message_at: session.last_message_at,
            working: false,
        }
    }
}

/// A transcript a driver starts from. The id comes from the caller, because
/// every entry point resolves one and reports it before the run starts, and a
/// second answer minted here would not be the one the user was told.
pub struct Resumed {
    pub id: SessionRef,
    /// The transcript to run on. It is moved out of [`Self::session`] when
    /// there is one, so the two never hold two copies of it.
    pub history: Vec<Message>,
    /// The provider's last prompt count for `history`, so a resumed run budgets
    /// from a measurement instead of an estimate.
    pub context_size: u32,
    /// The prefix `history` was sent under, so the next request can extend it
    /// instead of starting the cache and the model's reasoning over.
    pub frame: Option<Arc<StoredFrame>>,
    /// The stored session `history` came out of, if the driver read one. The
    /// run writes back into it, so the title, spending and meta survive without
    /// a second parse of the file. `None` when nothing is stored under the id
    /// yet, or when the driver owns the session and persists it itself.
    pub session: Option<StoredSession>,
}

impl Resumed {
    /// A session nothing has been stored for yet. Not [`Default`], because
    /// minting an id is a decision, and reaching for it by accident writes a
    /// transcript under an id nobody reported.
    pub fn fresh() -> Self {
        Self::empty(SessionRef::generate())
    }

    /// A run under `id` with nothing read from disk for it.
    pub fn empty(id: SessionRef) -> Self {
        Self {
            id,
            history: Vec::new(),
            context_size: 0,
            frame: None,
            session: None,
        }
    }

    /// A run continuing a session the driver already loaded.
    pub fn stored(id: SessionRef, mut session: StoredSession) -> Self {
        Self {
            id,
            history: session.drain_messages(),
            context_size: session.meta.context_size,
            frame: session.frame().cloned(),
            session: Some(session),
        }
    }
}

/// Everything a session run owns: what it said, how big that is, what it
/// spent, and where it is written. [`AgentRunParams`] already wants `history`
/// and `gauge` under one owner, and the store joins them so a driver cannot
/// hold a transcript it never persists.
///
/// The transcript is only reachable through [`Self::turn`] or
/// [`Self::turn_as_before`], whose guard writes it back when it drops, so
/// "built an agent and forgot to persist it" is not a mistake a driver can
/// make.
///
/// Work moved off a turn can keep spending after the last turn ended.
/// Dropping the track writes that spend, so a driver drops it once the work
/// is stopped.
pub struct SessionTrack {
    history: History,
    gauge: ContextGauge,
    store: SessionStore,
    /// Every turn's ledger is its child, so a round lands here once, when it
    /// is paid, even from work that moved off a turn that ended long ago.
    spend: Arc<RunLedger>,
    /// What the session had spent before this process opened it.
    opened_usage: TokenUsage,
    /// The part of `spend` some turn's ledger reported.
    reported: RunTotals,
}

impl SessionTrack {
    /// Built once the provider resolves, so a run that never started leaves no
    /// file behind.
    ///
    /// Takes the claim by value, so nobody else can write the session for as
    /// long as this track can. It also names the dir the run writes to, the
    /// one its history was read from.
    ///
    /// Holds `mailbox`, so the live session outlives the last write, which
    /// stores the receipts still in it.
    ///
    /// Publishes the transcript and the settings under the session's id, so
    /// `maki.session.messages`, `export` and `read` work under a headless
    /// driver too, before anything is saved.
    ///
    /// Bills the session to `spend`, which the driver keeps to read what this
    /// process spent once nothing can add to it.
    pub fn open(
        resumed: Resumed,
        claim: SessionClaim,
        mailbox: SessionMailbox,
        spend: Arc<RunLedger>,
        cwd: &str,
    ) -> Self {
        let mirror: SharedMessages = Arc::new(ArcSwap::from_pointee(HistorySnapshot::default()));
        let store = SessionStore::open(claim, mailbox, resumed.session, cwd);
        publish_live_session(resumed.id.id(), &mirror, &store.header);
        Self {
            opened_usage: store.session.token_usage,
            store,
            history: History::restored(resumed.history)
                .with_frame(resumed.frame)
                .with_mirror(mirror),
            gauge: ContextGauge::restored(resumed.context_size),
            spend,
            reported: RunTotals::default(),
        }
    }

    /// One turn against this transcript. The returned guard is the only way to
    /// reach [`AgentRunParams`] and it persists on drop. An
    /// [`Agent`](crate::Agent) built from it borrows the guard, so borrowck
    /// puts the write after the run without the driver arranging it.
    ///
    /// The spec lands here rather than at the end because a driver picks its
    /// model before it builds the agent. Since this is the only path to a
    /// write, no stored session can carry a spec no turn ran on.
    ///
    /// The settings come from `input` for the same reason: they are what the
    /// turn really runs under, so readers and the saved file never report a
    /// mode the driver switched away from.
    ///
    /// The turn's ledger opens with what moved work spent that no turn
    /// reported yet. Moved work sends no events a frontend sees, so this
    /// turn's `Done` is where that spend shows up.
    pub fn turn(&mut self, model_spec: String, input: &AgentInput) -> SessionTurn<'_> {
        let meta = &mut Arc::make_mut(&mut self.store.session).meta;
        meta.mode = Some(match input.mode {
            AgentMode::Build => StoredMode::Build,
            AgentMode::Plan(_) => StoredMode::Plan,
        });
        meta.thinking = Some(input.thinking.into());
        meta.fast = input.fast;
        meta.workflow = input.workflow;
        self.turn_as_before(model_spec)
    }

    /// A [`Self::turn`] with no input, like a `/compact`, so the settings
    /// stay what the last turn ran under.
    pub fn turn_as_before(&mut self, model_spec: String) -> SessionTurn<'_> {
        let unreported = self.spend.totals().since(&self.reported);
        let ledger = RunLedger::carrying(&self.spend, unreported);
        Arc::make_mut(&mut self.store.session).set_model(model_spec);
        self.store.publish_header(true);
        SessionTurn {
            track: self,
            ledger,
        }
    }

    /// Puts what the session spent on it, and writes it when that or the
    /// transcript moved since the last write. A turn that changed nothing
    /// writes nothing: a write would move `updated_at`, which reorders
    /// `--continue`, stamp a model no turn ran on, and commit the
    /// restore-time repair over the only copy of the transcript.
    fn settle(&mut self) {
        let mut usage = self.opened_usage;
        usage += self.spend.totals().usage;
        if usage == self.store.session.token_usage && !self.history.has_unsaved() {
            return;
        }
        let history = &mut self.history;
        let store = &mut self.store;
        match store.record_turn(history.snapshot(), self.gauge.size(), usage) {
            Ok(()) => history.mark_saved(),
            // Only headless runs save through here (the TUI has its own
            // writer), so printing cannot tear a drawn frame.
            Err(e) => {
                warn!(error = %e, session_id = %store.session.id, "failed to persist session");
                eprintln!("{SAVE_FAILED}{}: {e}", store.session.id);
            }
        }
    }
}

impl Drop for SessionTrack {
    fn drop(&mut self) {
        self.settle();
    }
}

/// A turn in progress. See [`SessionTrack::turn`].
pub struct SessionTurn<'a> {
    track: &'a mut SessionTrack,
    ledger: Arc<RunLedger>,
}

impl SessionTurn<'_> {
    /// What the turn's agent bills to. The session's spend holds all of it,
    /// so the agent must be built with this one.
    pub fn ledger(&self) -> Arc<RunLedger> {
        Arc::clone(&self.ledger)
    }

    /// The tool catalog the last prompt ran with, stored ones included, so a
    /// turn with no input of its own keeps the frame that prompt had.
    pub fn workflow(&self) -> bool {
        self.track.store.session.meta.workflow
    }

    pub fn run_params(
        &mut self,
        event_tx: EventSender,
        context: RunContextBuilder,
    ) -> AgentRunParams<'_> {
        AgentRunParams {
            history: &mut self.track.history,
            gauge: &mut self.track.gauge,
            event_tx,
            context,
        }
    }
}

impl Drop for SessionTurn<'_> {
    fn drop(&mut self) {
        self.track.reported += self.ledger.totals();
        self.track.settle();
        self.track.store.publish_header(false);
    }
}

struct SessionStore {
    claim: SessionClaim,
    mailbox: SessionMailbox,
    /// An `Arc` because [`Session::checkpoint`] adopts into one. Nothing else
    /// holds it between turns, so editing it copies nothing.
    session: Arc<StoredSession>,
    /// `session`'s header as readers see it, republished whenever it moves.
    header: SharedHeader,
}

impl SessionStore {
    /// Opening touches no file: the driver either read the session already or
    /// there is nothing under the id to read. A session nothing was written for
    /// yet is held in memory until [`Self::record_turn`] has something to
    /// store, so every file on disk has a transcript in it. The blank model
    /// spec is [`SessionTrack::turn`]'s to fill, and it runs before any write.
    fn open(
        claim: SessionClaim,
        mailbox: SessionMailbox,
        stored: Option<StoredSession>,
        cwd: &str,
    ) -> Self {
        let session = stored.unwrap_or_else(|| {
            let mut session = StoredSession::new("", cwd);
            session.id = claim.id();
            session
        });
        Self {
            claim,
            mailbox,
            header: Arc::new(ArcSwap::from_pointee(SessionHeader::of(&session))),
            session: Arc::new(session),
        }
    }

    fn publish_header(&self, working: bool) {
        self.header.store(Arc::new(SessionHeader {
            working,
            ..SessionHeader::of(&self.session)
        }));
    }

    /// `context_size` travels with the messages, since a resumed session seeds
    /// its gauge from it. Stored without one, the next process is back to
    /// estimating a transcript this one had measured.
    ///
    /// An empty transcript is not a session, the same rule [`save_new`]
    /// holds a new one to. An empty log is one the picker offers and `--continue`
    /// resolves to, so a run killed before its first turn would leave a dead
    /// entry behind for good. The same guard stops a history that sanitized
    /// down to nothing from replacing the copy it was restored from.
    ///
    /// The receipts still unsettled go with the transcript that holds them,
    /// so a process that dies with work out leaves a resume something to
    /// tell the model.
    ///
    /// The transcript is adopted the way the TUI's writer adopts it, so after
    /// this process's first write a turn that only grew it is an append.
    fn record_turn(
        &mut self,
        snapshot: &HistorySnapshot,
        context_size: u32,
        usage: TokenUsage,
    ) -> Result<(), SessionError> {
        if snapshot.messages.is_empty() {
            Arc::make_mut(&mut self.session).token_usage = usage;
            return Ok(());
        }
        let meta = SessionMeta {
            context_size,
            pending_background: self.mailbox.unsettled(),
            ..self.session.meta.clone()
        };
        StoredSession::checkpoint(&mut self.session, Some(snapshot), meta, usage, |m| {
            m.tool_uses().map(|(id, _, _)| id.to_owned()).collect()
        });
        // The save funnel: never persist full diff snapshots, whatever
        // reached RAM this turn. checkpoint deep-copies only on a real
        // change and early-returns otherwise, leaving the Arc the UI
        // writer holds shared, so detach only when a prune would change
        // something (or the Arc is already unique and detaching is free):
        // oversized outputs (`needs_prune`) and duplicate Out records the
        // transcript already carries both count.
        // Turn end flushes the meta record: intra-turn checkpoints may lag
        // counters, a settled turn's bill must reach disk (throttle is in
        // SessionLog::append).
        if Arc::get_mut(&mut self.session).is_some()
            || self
                .session
                .tool_outputs()
                .values()
                .any(|output| output.needs_prune())
            || has_duplicate_tool_outputs(&self.session)
        {
            prune_diff_outputs(Arc::make_mut(&mut self.session));
        }
        self.claim.persist_flush_meta(&self.session)
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use maki_providers::{ContentBlock, Role};
    use maki_storage::frame::PromptFacts;
    use maki_storage::id::MakiId;
    use maki_storage::sessions::{SESSIONS_DIR, generate_title};
    use tempfile::TempDir;
    use test_case::test_case;
    use tokio::sync::mpsc::unbounded_channel;

    use crate::tools::RequestTools;
    use crate::{BackgroundNotice, InputSource, RunContext, SessionDefaults, TaskEnd};

    use super::*;
    use crate::agent::testing::sync_builder;
    use crate::agent::{live_header, live_history};

    const SESSION_ID: &str = "01965087-4c71-7f00-8000-000000000000";
    const CWD: &str = "/project";
    const MODEL_SPEC: &str = "anthropic/claude-test";
    const OTHER_SPEC: &str = "other/model";
    const CONTEXT_SIZE: u32 = 42_000;
    const PROMPT: &str = "fix the login bug";
    const WRAPPED_PROMPT: &str = "Memories: the login uses OAuth.\n\nfix the login bug";
    const OBSERVATION: &str = "build failed";
    const TITLE: &str = "a title the user set";
    const PLAN_PATH: &str = "/plans/plan.md";
    const NO_EMPTY_FILE: &str = "a session with no transcript must not be on disk";
    const NO_EMPTY_LATEST: &str = "an empty session must not be what --continue resolves to";
    const NOT_WIPED: &str = "an empty history must not replace the transcript it came from";
    const UNTOUCHED: &str = "a run that changed nothing must not rewrite the log";
    const RETRIED: &str = "a turn a failed write dropped has to reach disk on the next one";
    const REPAIRED: &str = "a turn that ran on the repaired transcript has to store it repaired";
    const APPENDED: &str =
        "a later turn must append to the file the first one wrote, not replace it";
    const LINKED_LOG: &str = "linked.jsonl";
    const ORPHAN_TOOL_ID: &str = "tool-nobody-called";
    const ORPHAN_RESULT: &str = "ok";
    const FRAME_SYSTEM: &str = "system the session was sent under";
    const FRAME_FINGERPRINT: &str = "0123456789abcdef";
    const FRAME_MCP_TOOL: &str = "srv__tool";
    const FRAME_KEPT: &str = "a resumed process must send the prefix the transcript was sent under";
    const THINKING: StoredThinking = StoredThinking::Adaptive;
    const TURN_INPUT_TOKENS: u64 = 1_000;
    const TURNS: u64 = 2;
    const SETTINGS_TRACKED: &str = "readers and the file must report what the last turn ran under";
    const USAGE_SUMMED: &str =
        "every turn's bill must add up on the session, in memory and on disk";
    const BACKGROUND_TASK_ID: &str = "toolu_bg";
    const BACKGROUND_RESULT: &str = "build finished";
    const UNSETTLED_STORED: &str = "a receipt the model still waits on must reach the meta";
    const SETTLED_CLEARED: &str = "a result a run read must leave the meta";
    const TURN_COST: f64 = 0.25;
    const LATE_COST: f64 = 0.5;
    const LATE_INPUT_TOKENS: u64 = 300;
    const LATE_REPORTED: &str = "the next turn must report what moved work spent after its turn";
    const LATE_REPORTED_ONCE: &str = "late spend already reported must not be billed twice";
    const LATE_STORED: &str =
        "what moved work spent after the last turn must count once, with no turn to carry it";

    fn session_id() -> MakiId {
        SESSION_ID.parse().unwrap()
    }

    fn log_path(tmp: &TempDir) -> PathBuf {
        tmp.path()
            .join(SESSIONS_DIR)
            .join(format!("{}.jsonl", session_id()))
    }

    /// Stores a prompt followed by a tool result with no call in front of it,
    /// which is what a transcript cut off mid-turn leaves behind, and reopens
    /// it. [`History::restored`] drops the orphan, so the reopened run holds a
    /// repaired copy that differs from the file.
    fn reopen_with_orphan(tmp: &TempDir) -> SessionTrack {
        let orphan = Message {
            role: Role::User,
            content: vec![ContentBlock::tool_result(
                ORPHAN_TOOL_ID,
                ORPHAN_RESULT,
                false,
            )],
            ..Default::default()
        };
        push_turn(&mut track_on(tmp), MODEL_SPEC, |params| {
            params.history.push(Message::user(PROMPT.into()));
            params.history.push(orphan);
        });
        open_track(
            Resumed::stored(SessionRef::from(session_id()), load(tmp)),
            claim(tmp),
        )
    }

    fn state_dir(tmp: &TempDir) -> StateDir {
        StateDir::from_path(tmp.path().to_path_buf())
    }

    fn load(tmp: &TempDir) -> StoredSession {
        StoredSession::load(session_id(), &state_dir(tmp)).unwrap()
    }

    fn resumed() -> Resumed {
        Resumed::empty(SessionRef::from(session_id()))
    }

    fn claim(tmp: &TempDir) -> SessionClaim {
        SessionClaim::acquire(session_id(), &state_dir(tmp)).expect("nothing else holds it")
    }

    fn open_track(resumed: Resumed, claim: SessionClaim) -> SessionTrack {
        let mailbox = SessionMailbox::register(resumed.id.id());
        SessionTrack::open(resumed, claim, mailbox, Arc::default(), CWD)
    }

    fn track_on(tmp: &TempDir) -> SessionTrack {
        open_track(resumed(), claim(tmp))
    }

    fn input(mode: AgentMode) -> AgentInput {
        let defaults = SessionDefaults {
            fast: true,
            workflow: false,
            thinking: Some(THINKING),
        };
        AgentInput::from_defaults(
            PROMPT.into(),
            mode,
            Vec::new(),
            defaults,
            InputSource::Headless,
        )
    }

    fn run_params<'a>(turn: &'a mut SessionTurn<'_>) -> AgentRunParams<'a> {
        turn.run_params(
            EventSender::new(unbounded_channel().0, 0),
            sync_builder(|_, _| RunContext::fixed(String::new(), RequestTools::default())),
        )
    }

    fn push_turn(track: &mut SessionTrack, spec: &str, edit: impl FnOnce(AgentRunParams<'_>)) {
        let mut turn = track.turn(spec.to_owned(), &input(AgentMode::Build));
        edit(run_params(&mut turn));
    }

    fn push_prompt(track: &mut SessionTrack, spec: &str, text: &str) {
        push_turn(track, spec, |params| {
            params.history.push(Message::user(text.into()))
        });
    }

    /// A run killed before its first turn has to leave nothing behind, neither
    /// a file under its id nor something for `--continue` to land on. `maki -p`
    /// is the reason: it is short, scripted and interrupted often, and the
    /// previous session in the directory has to stay the one `-c` finds.
    #[test_case(false ; "a run that never took a turn")]
    #[test_case(true ; "a turn that produced no messages")]
    fn a_run_with_no_transcript_leaves_nothing_behind(took_turn: bool) {
        let tmp = TempDir::new().unwrap();
        let mut track = track_on(&tmp);
        if took_turn {
            push_turn(&mut track, MODEL_SPEC, |_| {});
        }
        drop(track);

        assert!(
            StoredSession::load(session_id(), &state_dir(&tmp)).is_err(),
            "{NO_EMPTY_FILE}"
        );
        assert!(
            StoredSession::claim_latest(CWD, &state_dir(&tmp))
                .expect("an empty store is readable")
                .is_none(),
            "{NO_EMPTY_LATEST}"
        );
    }

    /// A legacy file's full before/after snapshots shrink to the changed
    /// region when the loaded session is pruned, at every loader that
    /// resumes or forks it.
    #[test]
    fn prune_diff_outputs_shrinks_a_loaded_sessions_snapshots() {
        let before: Vec<String> = (0..5_000).map(|i| format!("filler {i}")).collect();
        let mut after = before.clone();
        after[2_500] = "CHANGED".into();
        let mut session = StoredSession::new(MODEL_SPEC, CWD);
        session.insert_tool_output(
            "toolu_diff".into(),
            Arc::new(ToolOutput::Diff {
                path: "big.rs".into(),
                before: before.join("\n"),
                after: after.join("\n"),
                summary: "edited big".into(),
            }),
        );
        prune_diff_outputs(&mut session);
        let (ptr, total, changed) = {
            let output = session.tool_outputs().get("toolu_diff").unwrap();
            let ToolOutput::Diff { before, after, .. } = output.as_ref() else {
                panic!("variant changed")
            };
            (
                Arc::as_ptr(output),
                before.len() + after.len(),
                after.contains("CHANGED") && !before.contains("CHANGED"),
            )
        };
        assert!(
            total <= crate::diff::MAX_SNAPSHOT_BYTES,
            "a loaded session keeps no full snapshots"
        );
        assert!(changed);
        prune_diff_outputs(&mut session);
        let again = session.tool_outputs().get("toolu_diff").unwrap();
        assert_eq!(
            Arc::as_ptr(again),
            ptr,
            "pruning a pruned session is a no-op"
        );
    }

    /// Oversized plain text is capped by the same prune pass as diff
    /// snapshots, so a resumed session never keeps megabytes of output the
    /// model only saw truncated.
    #[test]
    fn prune_diff_outputs_caps_oversized_plain_text() {
        let mut session = StoredSession::new(MODEL_SPEC, CWD);
        session.insert_tool_output(
            "toolu_plain".into(),
            Arc::new(ToolOutput::Plain("p".repeat(1_000_000).into())),
        );
        prune_diff_outputs(&mut session);
        let (ptr, len, marked) = {
            let output = session.tool_outputs().get("toolu_plain").unwrap();
            let ToolOutput::Plain(t) = output.as_ref() else {
                panic!("variant changed")
            };
            (
                Arc::as_ptr(output),
                t.text.len(),
                t.text.ends_with(crate::types::TRUNCATED_MARKER),
            )
        };
        assert!(
            len <= crate::types::MAX_STORED_OUTPUT_BYTES,
            "a loaded session keeps no oversized plain text"
        );
        assert!(marked);
        prune_diff_outputs(&mut session);
        let again = session.tool_outputs().get("toolu_plain").unwrap();
        assert_eq!(
            Arc::as_ptr(again),
            ptr,
            "pruning a pruned session is a no-op"
        );
    }

    /// An under-cap output shared with another holder (the UI writer's
    /// session Arc is shared with the live tab) must keep its allocation on
    /// the FIRST prune pass too: `Arc::make_mut` before the cap check cloned
    /// every tool output on every flush for zero change.
    #[test]
    fn prune_leaves_shared_under_cap_outputs_untouched() {
        let mut session = StoredSession::new(MODEL_SPEC, CWD);
        session.insert_tool_output(
            "toolu_small".into(),
            Arc::new(ToolOutput::Plain("small output".into())),
        );
        let shared = Arc::clone(session.tool_outputs().get("toolu_small").unwrap());
        let ptr = Arc::as_ptr(&shared);

        prune_diff_outputs(&mut session);

        let after = session.tool_outputs().get("toolu_small").unwrap();
        assert_eq!(Arc::as_ptr(after), ptr, "under-cap output was cloned");
        assert!(Arc::ptr_eq(after, &shared), "session no longer shares it");
    }

    /// A tool result already carries its text, so the Out record beside it is
    /// pure duplication. Structured outputs stay: their result text cannot
    /// rebuild the display, and a text output with plugin state needs it too.
    #[test]
    fn save_funnel_skips_text_outputs_the_transcript_duplicates() {
        let tmp = TempDir::new().unwrap();
        let dir = state_dir(&tmp);
        let mut session = StoredSession::new(MODEL_SPEC, CWD);
        session.id = session_id();
        let mut stateful = crate::types::TextOutput::from("stateful output");
        stateful.state = Some(serde_json::json!({ "cursor": 1 }));
        let outputs = [
            ("toolu_plain", ToolOutput::Plain("plain output".into())),
            (
                "toolu_read",
                ToolOutput::ReadCode {
                    path: "a.rs".into(),
                    start_line: 1,
                    lines: vec!["fn a() {}".into()],
                    total_lines: 1,
                    instructions: None,
                },
            ),
            ("toolu_state", ToolOutput::Plain(stateful)),
        ];
        for (id, output) in outputs {
            session.push_message(Message {
                role: Role::User,
                content: vec![ContentBlock::tool_result(id, output.as_text(), false)],
                ..Default::default()
            });
            session.insert_tool_output(id.into(), Arc::new(output));
        }

        let claim = SessionClaim::acquire(session_id(), &dir).expect("claim the session");
        persist_stored(&mut session, &claim).expect("save writes the log");

        let loaded = StoredSession::load(session_id(), &dir).expect("reload");
        assert!(!loaded.tool_outputs().contains_key("toolu_plain"));
        assert!(loaded.tool_outputs().contains_key("toolu_read"));
        assert!(loaded.tool_outputs().contains_key("toolu_state"));
        assert!(loaded.messages().iter().flat_map(|m| &m.content).any(|b| {
            matches!(b, ContentBlock::ToolResult { content, .. } if content.as_ref() == "plain output")
        }));
    }

    /// An oversized duplicate must drop entirely, not survive at the cap:
    /// capping first rewrites the text so it no longer equals the
    /// transcript's ToolResult, defeating the duplicate prune.
    #[test]
    fn prune_drops_oversized_duplicates_before_capping() {
        let mut session = StoredSession::new(MODEL_SPEC, CWD);
        let big = "d".repeat(crate::types::MAX_STORED_OUTPUT_BYTES * 2);
        session.push_message(Message {
            role: Role::User,
            content: vec![ContentBlock::tool_result("toolu_big", big.clone(), false)],
            ..Default::default()
        });
        session.insert_tool_output(
            "toolu_big".into(),
            Arc::new(ToolOutput::Plain(big.into())),
        );

        prune_diff_outputs(&mut session);

        assert!(
            !session.tool_outputs().contains_key("toolu_big"),
            "oversized duplicate survived as a capped copy"
        );
    }

    /// An id the main transcript duplicates but a subagent transcript also
    /// carries keeps its Out record: the task tab renders from it.
    #[test]
    fn prune_keeps_outputs_a_subagent_transcript_also_carries() {
        let mut session = StoredSession::new(MODEL_SPEC, CWD);
        session.push_message(Message {
            role: Role::User,
            content: vec![ContentBlock::tool_result(
                "toolu_shared",
                "shared output",
                false,
            )],
            ..Default::default()
        });
        session.insert_tool_output(
            "toolu_shared".into(),
            Arc::new(ToolOutput::Plain("shared output".into())),
        );
        session.set_subagent_messages(
            BACKGROUND_TASK_ID.into(),
            vec![Message {
                role: Role::User,
                content: vec![ContentBlock::tool_result(
                    "toolu_shared",
                    "shared output",
                    false,
                )],
                ..Default::default()
            }],
            |m| m.tool_uses().map(|(id, _, _)| id.to_owned()).collect(),
        );

        prune_diff_outputs(&mut session);

        assert!(
            session.tool_outputs().contains_key("toolu_shared"),
            "subagent-carried output was dropped as a main-transcript duplicate"
        );
    }

    /// A subagent transcript carries the result text of its own calls too, and
    /// the task tab's row after a reload reads the Out record beside it.
    #[test]
    fn save_funnel_keeps_outputs_only_a_subagent_transcript_carries() {
        let tmp = TempDir::new().unwrap();
        let dir = state_dir(&tmp);
        let mut session = StoredSession::new(MODEL_SPEC, CWD);
        session.id = session_id();
        session.push_message(Message::user(PROMPT.into()));
        session.insert_tool_output(
            "toolu_sub".into(),
            Arc::new(ToolOutput::Plain("sub output".into())),
        );
        session.set_subagent_messages(
            BACKGROUND_TASK_ID.into(),
            vec![Message {
                role: Role::User,
                content: vec![ContentBlock::tool_result("toolu_sub", "sub output", false)],
                ..Default::default()
            }],
            |m| m.tool_uses().map(|(id, _, _)| id.to_owned()).collect(),
        );

        let claim = SessionClaim::acquire(session_id(), &dir).expect("claim the session");
        persist_stored(&mut session, &claim).expect("save writes the log");

        let loaded = StoredSession::load(session_id(), &dir).expect("reload");
        assert!(loaded.tool_outputs().contains_key("toolu_sub"));
    }

    /// A giant diff output reaches disk only as an excerpt: the save funnel
    /// prunes before the first (full-rewrite) write, and a second persist on
    /// the append cursor leaves the file pruned and byte-unchanged. The raw
    /// bytes never carry the full snapshots.
    #[test]
    fn save_funnel_persists_pruned_diff_snapshots() {
        let tmp = TempDir::new().unwrap();
        let dir = state_dir(&tmp);
        let id = session_id();

        let before: Vec<String> = (0..5_000).map(|i| format!("filler {i}")).collect();
        let mut after = before.clone();
        after[2_500] = "CHANGED".into();
        // A line only the full tail of the snapshots contains; the excerpt
        // keeps the changed region around line 2500, never line 4999.
        let giant_tail = "filler 4999";

        let mut session = StoredSession::new(MODEL_SPEC, CWD);
        session.id = id;
        session.push_message(Message::user(PROMPT.into()));
        session.insert_tool_output(
            "toolu_diff".into(),
            Arc::new(ToolOutput::Diff {
                path: "big.rs".into(),
                before: before.join("\n"),
                after: after.join("\n"),
                summary: "edited big".into(),
            }),
        );

        let claim = SessionClaim::acquire(id, &dir).expect("claim the session");

        // First persist has no cursor, so it is the full-rewrite writer.
        persist_stored(&mut session, &claim).expect("first save writes the log");

        let path = log_path(&tmp);
        let bytes = std::fs::read(&path).expect("session file exists after save");
        let raw = String::from_utf8_lossy(&bytes);
        assert!(
            !raw.contains(giant_tail),
            "the persisted log must not carry the full before snapshot"
        );
        assert!(
            raw.contains("CHANGED"),
            "the excerpt keeps the changed line"
        );

        // Read back through the public loader: the stored pair is within cap.
        let loaded = StoredSession::load(id, &dir).expect("reload");
        let output = loaded
            .tool_outputs()
            .get("toolu_diff")
            .expect("out record persisted");
        let ToolOutput::Diff { before, after, .. } = output.as_ref() else {
            panic!("variant changed");
        };
        assert!(
            before.len() + after.len() <= crate::diff::MAX_SNAPSHOT_BYTES,
            "persisted snapshot stays within the excerpt cap"
        );

        // Idempotence: a second funnel pass runs on the append cursor, writes
        // no new record, and the file stays pruned.
        let len_after_first = bytes.len();
        persist_stored(&mut session, &claim).expect("second save");
        let bytes2 = std::fs::read(&path).expect("file after second save");
        assert_eq!(
            len_after_first,
            bytes2.len(),
            "an unchanged append writes no record"
        );
        assert!(
            !String::from_utf8_lossy(&bytes2).contains(giant_tail),
            "the second write must not reintroduce the full snapshot"
        );
    }

    /// The same guard from the other side: once a transcript is stored, a turn
    /// that ends with an empty history leaves it alone instead of emptying the
    /// only copy of it.
    #[test]
    fn an_empty_history_does_not_wipe_a_stored_transcript() {
        let tmp = TempDir::new().unwrap();
        let mut track = track_on(&tmp);
        push_prompt(&mut track, MODEL_SPEC, PROMPT);
        push_turn(&mut track, MODEL_SPEC, |params| params.history.truncate(0));

        assert_eq!(load(&tmp).messages().len(), 1, "{NOT_WIPED}");
    }

    /// What a driver pushes through `run_params` is on disk once the turn ends,
    /// under the id, cwd, spec, title and measured size a resumed run reads
    /// back. Nothing here calls a save, ending the turn is the save.
    ///
    /// The observation is in there because it is the message kind a transcript
    /// can lose silently: it is not part of the model's reply, so nothing
    /// downstream complains when it fails to round trip.
    #[test]
    fn a_finished_turn_round_trips_through_disk() {
        let tmp = TempDir::new().unwrap();
        let mut track = track_on(&tmp);
        let messages = vec![
            Message::user(PROMPT.into()),
            Message::observation(OBSERVATION.into()),
        ];
        push_turn(&mut track, MODEL_SPEC, |params| {
            for message in &messages {
                params.history.push(message.clone());
            }
            *params.gauge = ContextGauge::restored(CONTEXT_SIZE);
        });

        let loaded = load(&tmp);
        assert_eq!(loaded.id, session_id());
        assert_eq!(loaded.cwd, CWD);
        assert_eq!(loaded.model, MODEL_SPEC);
        assert_eq!(loaded.title, generate_title(&messages));
        assert_eq!(loaded.messages().len(), 2);
        assert!(loaded.messages()[1].is_observation());
        assert_eq!(
            loaded.meta.context_size, CONTEXT_SIZE,
            "a resumed session seeds its gauge from this, so it has to be stored"
        );
    }

    /// Headless runs save only through `record_turn`, so the typed text has
    /// to reach the title through it while the log keeps the rewrite.
    #[test]
    fn a_wrapped_prompt_saves_the_typed_title() {
        let tmp = TempDir::new().unwrap();
        let mut track = track_on(&tmp);
        push_turn(&mut track, MODEL_SPEC, |params| {
            params.history.offer_title_source(PROMPT, WRAPPED_PROMPT);
            params.history.push(Message::user(WRAPPED_PROMPT.into()));
        });

        let loaded = load(&tmp);
        assert_eq!(loaded.title, PROMPT);
        assert_eq!(loaded.messages()[0].user_text(), Some(WRAPPED_PROMPT));
    }

    /// `updated_at` counts whole seconds, so a rewrite in the same second as
    /// the seed could leave the bytes as they were. The orphan closes that
    /// gap: the reopened history has already dropped it, so any rewrite at
    /// all changes the file.
    #[test_case(0 ; "a run that took no turn")]
    #[test_case(1 ; "a turn that changed nothing")]
    fn a_run_that_changed_nothing_leaves_the_file_alone(turns: usize) {
        let tmp = TempDir::new().unwrap();
        let mut track = reopen_with_orphan(&tmp);
        let before = std::fs::read(log_path(&tmp)).unwrap();

        for _ in 0..turns {
            push_turn(&mut track, OTHER_SPEC, |_| {});
        }
        drop(track);

        assert_eq!(
            std::fs::read(log_path(&tmp)).unwrap(),
            before,
            "{UNTOUCHED}"
        );
    }

    /// Compaction lands on the store as a shorter list, and the tool state
    /// of the turns it dropped has to go with them: otherwise it rides every
    /// later rewrite and lands in each archive again.
    #[test]
    fn record_turn_drops_tool_state_the_summary_dropped() {
        fn call(id: &str) -> Message {
            Message {
                role: Role::Assistant,
                content: vec![ContentBlock::tool_use(id, "bash", serde_json::json!({}))],
                ..Default::default()
            }
        }
        fn output() -> Arc<ToolOutput> {
            Arc::new(ToolOutput::Plain("output".into()))
        }
        let tmp = TempDir::new().unwrap();
        let mut track = track_on(&tmp);
        let session = Arc::make_mut(&mut track.store.session);
        session.insert_tool_output("gone".into(), output());
        session.insert_tool_output("kept".into(), output());

        track
            .store
            .record_turn(
                &HistorySnapshot::new(vec![call("gone"), call("kept")]),
                CONTEXT_SIZE,
                TokenUsage::default(),
            )
            .unwrap();
        assert!(load(&tmp).tool_outputs().contains_key("gone"));

        track
            .store
            .record_turn(
                &HistorySnapshot::new(vec![Message::user("summary".into()), call("kept")]),
                CONTEXT_SIZE,
                TokenUsage::default(),
            )
            .unwrap();
        let compacted = load(&tmp);
        assert!(!compacted.tool_outputs().contains_key("gone"));
        assert!(compacted.tool_outputs().contains_key("kept"));
    }

    /// A task moved to the background saves its transcript only when the
    /// prompt ends, so a plain appended turn must not prune the state it
    /// holds under ids the log has never seen.
    #[test]
    fn record_turn_keeps_state_of_runs_beside_the_chat() {
        let tmp = TempDir::new().unwrap();
        let mut track = track_on(&tmp);
        Arc::make_mut(&mut track.store.session)
            .insert_tool_output("live".into(), Arc::new(ToolOutput::Plain("x".into())));
        Arc::make_mut(&mut track.store.session).set_subagent_messages(
            BACKGROUND_TASK_ID.into(),
            vec![Message {
                role: Role::User,
                content: vec![ContentBlock::tool_result("live", "x", false)],
                ..Default::default()
            }],
            |m| m.tool_uses().map(|(id, _, _)| id.to_owned()).collect(),
        );

        track
            .store
            .record_turn(
                &HistorySnapshot::new(vec![Message::user("next turn".into())]),
                CONTEXT_SIZE,
                TokenUsage::default(),
            )
            .unwrap();

        assert!(load(&tmp).tool_outputs().contains_key("live"));
    }

    /// Regression: a flush whose checkpoint changed nothing must not
    /// deep-clone the session to prune it. checkpoint early-returns
    /// without detaching the Arc the UI writer still holds, so an
    /// unconditional `Arc::make_mut` here copied the whole session on
    /// every such flush; under-cap outputs need no prune pass at all.
    #[test]
    fn a_no_change_flush_does_not_clone_the_shared_session() {
        let tmp = TempDir::new().unwrap();
        let mut track = track_on(&tmp);
        Arc::make_mut(&mut track.store.session)
            .insert_tool_output("small".into(), Arc::new(ToolOutput::Plain("x".into())));
        let snapshot =
            HistorySnapshot::new(vec![Message::user(PROMPT.into())]);
        track
            .store
            .record_turn(&snapshot, CONTEXT_SIZE, TokenUsage::default())
            .unwrap();

        let held = Arc::clone(&track.store.session);
        track
            .store
            .record_turn(&snapshot, CONTEXT_SIZE, TokenUsage::default())
            .unwrap();

        assert!(
            Arc::ptr_eq(&track.store.session, &held),
            "a no-change flush deep-cloned the shared session"
        );
    }

    /// Regression (r168): a text output whose `text` equals the ToolResult
    /// but which carries instructions must keep its Out record. The
    /// equality guard compares only `t.text`, yet `as_text()` appends the
    /// instructions, so a result built from `as_text()` differs and this
    /// output stays too. A result holding only the bare text drops the
    /// record and with it the instruction segments the reload rebuilds
    /// from `owned_instructions()`.
    #[test]
    fn prune_keeps_an_output_whose_instructions_the_result_omits() {
        let mut with_instructions = crate::types::TextOutput::from("read output");
        with_instructions.instructions = Some(vec![crate::types::InstructionBlock {
            path: "AGENTS.md".into(),
            content: "do stuff".into(),
        }]);
        let mut session = StoredSession::new(MODEL_SPEC, CWD);
        session.push_message(Message {
            role: Role::User,
            content: vec![ContentBlock::tool_result(
                "toolu_instr",
                "read output",
                false,
            )],
            ..Default::default()
        });
        session.insert_tool_output(
            "toolu_instr".into(),
            Arc::new(ToolOutput::Plain(with_instructions)),
        );

        prune_diff_outputs(&mut session);

        assert!(
            session.tool_outputs().contains_key("toolu_instr"),
            "an output carrying instructions the result text lacks was dropped"
        );
    }

    /// Regression (r169): equality via `t.text` alone dropped records whose
    /// `loaded_tools` the result text does not carry; the load names live
    /// only on the record. An empty `Some(vec![])` instructions carries
    /// nothing, so its record is a true duplicate and must still drop.
    #[test]
    fn prune_keeps_loaded_tools_and_drops_empty_instruction_duplicates() {
        let mut session = StoredSession::new(MODEL_SPEC, CWD);
        let mut loaded = crate::types::TextOutput::from("search output");
        loaded.loaded_tools = vec!["srv__fetch".into()];
        session.push_message(Message {
            role: Role::User,
            content: vec![ContentBlock::ToolResult {
                tool_use_id: "toolu_loaded".into(),
                content: "search output".into(),
                is_error: false,
                loaded_tools: vec!["srv__fetch".into()],
            }],
            ..Default::default()
        });
        session.insert_tool_output(
            "toolu_loaded".into(),
            Arc::new(ToolOutput::Plain(loaded)),
        );
        let mut empty_instr = crate::types::TextOutput::from("read output");
        empty_instr.instructions = Some(vec![]);
        session.push_message(Message {
            role: Role::User,
            content: vec![ContentBlock::tool_result("toolu_empty", "read output", false)],
            ..Default::default()
        });
        session.insert_tool_output(
            "toolu_empty".into(),
            Arc::new(ToolOutput::Plain(empty_instr)),
        );

        prune_diff_outputs(&mut session);

        assert!(
            session.tool_outputs().contains_key("toolu_loaded"),
            "an output carrying loaded_tools was dropped as a duplicate"
        );
        assert!(
            !session.tool_outputs().contains_key("toolu_empty"),
            "an empty-instructions duplicate must still drop"
        );
    }

    /// Regression (r170): `Markdown` is a display flavor, not text. The
    /// ToolResult carries only the words, so dropping the record loses the
    /// flavor a reload rebuilds the row from (`build_loaded_tool` then
    /// synthesizes `Plain`). `ReadDir` differs the same way: its flavor
    /// decides the "N entries" annotation a reload recomputes.
    #[test]
    fn prune_keeps_markdown_and_readdir_flavor_duplicates() {
        let mut session = StoredSession::new(MODEL_SPEC, CWD);
        session.push_message(Message {
            role: Role::User,
            content: vec![ContentBlock::tool_result(
                "toolu_md",
                "# Title\n\nbody",
                false,
            )],
            ..Default::default()
        });
        session.insert_tool_output(
            "toolu_md".into(),
            Arc::new(ToolOutput::Markdown("# Title\n\nbody".into())),
        );
        session.push_message(Message {
            role: Role::User,
            content: vec![ContentBlock::tool_result("toolu_dir", "a.rs\nb.rs", false)],
            ..Default::default()
        });
        session.insert_tool_output(
            "toolu_dir".into(),
            Arc::new(ToolOutput::ReadDir("a.rs\nb.rs".into())),
        );
        session.push_message(Message {
            role: Role::User,
            content: vec![ContentBlock::tool_result("toolu_plain", "plain body", false)],
            ..Default::default()
        });
        session.insert_tool_output(
            "toolu_plain".into(),
            Arc::new(ToolOutput::Plain("plain body".into())),
        );

        prune_diff_outputs(&mut session);

        assert!(
            session.tool_outputs().contains_key("toolu_md"),
            "a Markdown output was dropped as a duplicate, losing its flavor"
        );
        assert!(
            matches!(
                session.tool_outputs().get("toolu_md").map(Arc::as_ref),
                Some(ToolOutput::Markdown(_))
            ),
            "the Markdown record must survive intact"
        );
        assert!(
            session.tool_outputs().contains_key("toolu_dir"),
            "a ReadDir output was dropped as a duplicate, losing its flavor"
        );
        assert!(
            !session.tool_outputs().contains_key("toolu_plain"),
            "a Plain duplicate must still drop"
        );
    }

    /// Regression (r168): the no-change flush gate only consulted
    /// `needs_prune` (size caps), so a flush whose checkpoint changed
    /// nothing never ran the duplicate prune: a duplicate Out record the
    /// transcript already carries survived on disk (and in RAM) forever
    /// on the shared-Arc path, while `persist_stored` dropped it. The
    /// gate must also fire when a duplicate would be pruned.
    #[test]
    fn a_no_change_flush_prunes_a_duplicate_without_cloning_when_shared() {
        let tmp = TempDir::new().unwrap();
        let mut track = track_on(&tmp);
        let snapshot = HistorySnapshot::new(vec![
            Message::user(PROMPT.into()),
            Message {
                role: Role::User,
                content: vec![ContentBlock::tool_result("dup", "x", false)],
                ..Default::default()
            },
        ]);
        track
            .store
            .record_turn(&snapshot, CONTEXT_SIZE, TokenUsage::default())
            .unwrap();
        assert!(!track.store.session.tool_outputs().contains_key("dup"));

        // A duplicate lands beside the settled transcript (as a turn's
        // tool completion inserts it before the UI writer takes its
        // snapshot), and the writer holds the Arc. The next flush
        // changes no message, meta or usage, so checkpoint
        // early-returns; the gate alone decides whether the duplicate
        // prune runs.
        Arc::make_mut(&mut track.store.session).insert_tool_output(
            "dup".into(),
            Arc::new(ToolOutput::Plain("x".into())),
        );
        let held = Arc::clone(&track.store.session);
        track
            .store
            .record_turn(&snapshot, CONTEXT_SIZE, TokenUsage::default())
            .unwrap();

        assert!(
            !Arc::ptr_eq(&track.store.session, &held),
            "pruning a duplicate must detach the shared session once"
        );
        assert!(
            !track.store.session.tool_outputs().contains_key("dup"),
            "no-change flush left the duplicate Out record in place"
        );
        assert!(
            !load(&tmp).tool_outputs().contains_key("dup"),
            "no-change flush persisted the duplicate Out record"
        );
    }

    #[test]
    fn a_turn_that_changed_something_writes_the_repair_with_it() {
        let tmp = TempDir::new().unwrap();
        push_prompt(&mut reopen_with_orphan(&tmp), OTHER_SPEC, "second");

        let has_tool_result = load(&tmp)
            .messages()
            .iter()
            .flat_map(|m| &m.content)
            .any(|b| matches!(b, ContentBlock::ToolResult { .. }));
        assert!(!has_tool_result, "{REPAIRED}");
    }

    /// The second turn changes nothing, so only the flag the failed write
    /// left set can make it save.
    #[test]
    fn a_failed_save_is_retried_by_the_next_turn() {
        let tmp = TempDir::new().unwrap();
        let mut track = track_on(&tmp);
        // A directory where the rewrite puts its temp file: `File::create`
        // cannot replace it, so the save fails before anything lands.
        let blocker = log_path(&tmp).with_extension("jsonl.tmp");
        std::fs::create_dir(&blocker).unwrap();
        push_prompt(&mut track, MODEL_SPEC, PROMPT);
        assert!(
            StoredSession::load(session_id(), &state_dir(&tmp)).is_err(),
            "the blocked write cannot have landed"
        );

        std::fs::remove_dir(&blocker).unwrap();
        push_turn(&mut track, MODEL_SPEC, |_| {});
        drop(track);

        assert_eq!(load(&tmp).messages().len(), 1, "{RETRIED}");
    }

    /// A hard link keeps the inode the first turn wrote, which a rename-based
    /// rewrite would leave behind.
    #[test_case(true ; "a turn that grew the transcript")]
    #[test_case(false ; "a turn that only paid")]
    fn a_later_turn_appends_to_the_file_the_first_wrote(grows: bool) {
        let tmp = TempDir::new().unwrap();
        let mut track = track_on(&tmp);
        push_prompt(&mut track, MODEL_SPEC, PROMPT);
        let linked = tmp.path().join(LINKED_LOG);
        std::fs::hard_link(log_path(&tmp), &linked).unwrap();
        let first = std::fs::read(&linked).unwrap();

        let mut turn = track.turn(MODEL_SPEC.into(), &input(AgentMode::Build));
        turn.ledger().add(tokens(TURN_INPUT_TOKENS), None, None);
        if grows {
            run_params(&mut turn)
                .history
                .push(Message::user(OBSERVATION.into()));
        }
        drop(turn);

        let second = std::fs::read(&linked).unwrap();
        assert!(
            second.len() > first.len() && second.starts_with(&first),
            "{APPENDED}"
        );
        assert_eq!(second, std::fs::read(log_path(&tmp)).unwrap(), "{APPENDED}");
    }

    /// The next process continues the transcript instead of starting one
    /// beside it, which is the whole point of `-c` and `-r`. The title and plan
    /// are set only in memory, so they reach disk only if the run writes back
    /// into the session it was handed rather than reading the file again.
    #[test]
    fn reopening_resumes_the_stored_session() {
        let tmp = TempDir::new().unwrap();
        push_prompt(&mut track_on(&tmp), MODEL_SPEC, PROMPT);
        let mut stored = load(&tmp);
        stored.set_title(TITLE.to_owned());
        stored.meta.plan_path = Some(PLAN_PATH.to_owned());

        let mut track = open_track(
            Resumed::stored(SessionRef::from(session_id()), stored),
            claim(&tmp),
        );
        push_prompt(&mut track, OTHER_SPEC, PROMPT);

        let loaded = load(&tmp);
        assert_eq!(loaded.messages().len(), 2);
        assert_eq!(loaded.model, OTHER_SPEC);
        assert_eq!(loaded.title, TITLE);
        assert_eq!(loaded.meta.plan_path.as_deref(), Some(PLAN_PATH));
    }

    /// A turn that never touches the frame still saves the transcript, and
    /// must save the frame next to it. Otherwise every resume starts a new
    /// prefix and loses the cache and the thinking.
    #[test]
    fn the_frame_survives_a_resume_and_the_next_turn() {
        let tmp = TempDir::new().unwrap();
        let frame = Arc::new(StoredFrame::new(
            FRAME_SYSTEM.into(),
            FRAME_FINGERPRINT.into(),
            Some(PromptFacts {
                cwd: CWD.into(),
                ..Default::default()
            }),
            vec![serde_json::json!({ "name": FRAME_MCP_TOOL })],
        ));
        let resumed = Resumed {
            history: vec![Message::user(PROMPT.into())],
            frame: Some(Arc::clone(&frame)),
            ..resumed()
        };
        let mut track = open_track(resumed, claim(&tmp));
        push_prompt(&mut track, MODEL_SPEC, OBSERVATION);
        drop(track);

        let stored = load(&tmp);
        assert_eq!(stored.frame(), Some(&frame), "{FRAME_KEPT}");
        let reopened = open_track(
            Resumed::stored(SessionRef::from(session_id()), stored),
            claim(&tmp),
        );
        assert_eq!(reopened.history.frame(), Some(&frame), "{FRAME_KEPT}");
    }

    /// `maki.session.messages` under a headless driver reads what the track
    /// publishes, so the restored transcript and every turn after it have to
    /// be there, and gone once the run ends. The id is minted so no other test
    /// holding the shared one can publish over it.
    #[test]
    fn open_publishes_the_live_transcript_until_dropped() {
        let tmp = TempDir::new().unwrap();
        let id = MakiId::generate();
        let resumed = Resumed {
            history: vec![Message::user(PROMPT.into())],
            ..Resumed::empty(SessionRef::from(id))
        };
        let claim = SessionClaim::acquire(id, &state_dir(&tmp)).expect("nothing else holds it");
        let mut track = open_track(resumed, claim);

        let restored = live_history(id).expect("an open track is live");
        assert_eq!(restored.len(), 1);
        assert_eq!(restored[0].user_text(), Some(PROMPT));

        push_prompt(&mut track, MODEL_SPEC, OBSERVATION);
        let pushed = live_history(id).expect("an open track is live");
        assert_eq!(pushed.len(), 2);
        assert_eq!(pushed[1].user_text(), Some(OBSERVATION));

        drop(track);
        assert!(live_history(id).is_none());
    }

    /// Export and `read` of a headless session answer from this before the
    /// first save, so it has to follow the turn: the model it runs on, the
    /// title it earned, and whether one is running.
    #[test]
    fn open_publishes_the_header_and_each_turn_moves_it() {
        let tmp = TempDir::new().unwrap();
        let id = MakiId::generate();
        let claim = SessionClaim::acquire(id, &state_dir(&tmp)).expect("nothing else holds it");
        let mut track = open_track(Resumed::empty(SessionRef::from(id)), claim);

        let opened = live_header(id).expect("an open track publishes its header");
        assert_eq!(opened.cwd, CWD);
        assert!(!opened.working);

        let turn = track.turn(MODEL_SPEC.into(), &input(AgentMode::Build));
        let running = live_header(id).unwrap();
        assert_eq!(running.model, MODEL_SPEC);
        assert!(running.working);
        drop(turn);

        push_prompt(&mut track, MODEL_SPEC, PROMPT);
        let finished = live_header(id).unwrap();
        assert!(!finished.working);
        assert_eq!(
            finished.title,
            generate_title(&[Message::user(PROMPT.into())])
        );

        drop(track);
        assert!(live_header(id).is_none());
    }

    /// A process that dies with work out leaves only the meta to say so, and
    /// a result a run has read is no longer something to report lost.
    #[test]
    fn each_turn_stores_the_receipts_still_unsettled() {
        let tmp = TempDir::new().unwrap();
        let id = MakiId::generate();
        let mailbox = SessionMailbox::register(id);
        let claim = SessionClaim::acquire(id, &state_dir(&tmp)).expect("nothing else holds it");
        let mut track = open_track(Resumed::empty(SessionRef::from(id)), claim);
        let stored = || StoredSession::load(id, &state_dir(&tmp)).unwrap();

        mailbox.track(BACKGROUND_TASK_ID);
        push_prompt(&mut track, MODEL_SPEC, PROMPT);
        assert_eq!(
            stored().meta.pending_background,
            [BACKGROUND_TASK_ID],
            "{UNSETTLED_STORED}"
        );

        mailbox.settle(
            BACKGROUND_TASK_ID,
            Some(BackgroundNotice {
                markdown: false,
                text: BACKGROUND_RESULT.into(),
                display: None,
                wake: true,
                end: TaskEnd::Finished,
            }),
        );
        push_turn(&mut track, MODEL_SPEC, |params| {
            for notice in mailbox.drain() {
                params.history.push(notice);
            }
        });
        assert!(
            stored().meta.pending_background.is_empty(),
            "{SETTLED_CLEARED}"
        );
    }

    /// A headless driver keeps no other record of its settings or its spend,
    /// so the turn has to put them on the session, where `read`, `export` and
    /// the next resume look.
    #[test]
    fn each_turn_records_its_settings_and_adds_its_usage() {
        let tmp = TempDir::new().unwrap();
        let id = MakiId::generate();
        let claim = SessionClaim::acquire(id, &state_dir(&tmp)).expect("nothing else holds it");
        let mut track = open_track(Resumed::empty(SessionRef::from(id)), claim);
        let usage = TokenUsage {
            input: TURN_INPUT_TOKENS,
            ..Default::default()
        };
        for _ in 0..TURNS {
            let mut turn = track.turn(MODEL_SPEC.into(), &input(AgentMode::Plan(PLAN_PATH.into())));
            turn.ledger().add(usage, None, None);
            run_params(&mut turn)
                .history
                .push(Message::user(PROMPT.into()));
        }

        let header = live_header(id).unwrap();
        let stored = SessionHeader::of(&StoredSession::load(id, &state_dir(&tmp)).unwrap());
        for header in [&*header, &stored] {
            assert_eq!(header.mode, Some(StoredMode::Plan), "{SETTINGS_TRACKED}");
            assert_eq!(header.thinking, Some(THINKING), "{SETTINGS_TRACKED}");
            assert!(header.fast, "{SETTINGS_TRACKED}");
            assert_eq!(
                header.usage.input,
                TURN_INPUT_TOKENS * TURNS,
                "{USAGE_SUMMED}"
            );
        }
    }

    #[test]
    fn a_turn_that_pays_on_an_empty_history_still_reports_its_usage() {
        let tmp = TempDir::new().unwrap();
        let id = MakiId::generate();
        let claim = SessionClaim::acquire(id, &state_dir(&tmp)).expect("nothing else holds it");
        let mut track = open_track(Resumed::empty(SessionRef::from(id)), claim);

        let turn = track.turn(MODEL_SPEC.into(), &input(AgentMode::Build));
        turn.ledger().add(tokens(TURN_INPUT_TOKENS), None, None);
        drop(turn);

        assert_eq!(
            live_header(id).unwrap().usage.input,
            TURN_INPUT_TOKENS,
            "{USAGE_SUMMED}"
        );
    }

    fn tokens(input: u64) -> TokenUsage {
        TokenUsage {
            input,
            ..Default::default()
        }
    }

    /// A turn that pays its own round and moves work off, which keeps billing
    /// the turn's ledger through the one returned.
    fn turn_leaving_moved_work(track: &mut SessionTrack) -> Arc<RunLedger> {
        let mut turn = track.turn(MODEL_SPEC.into(), &input(AgentMode::Build));
        turn.ledger()
            .add(tokens(TURN_INPUT_TOKENS), Some(TURN_COST), None);
        run_params(&mut turn)
            .history
            .push(Message::user(PROMPT.into()));
        RunLedger::child(&turn.ledger())
    }

    /// A moved subagent keeps billing the ledger of the turn it left after
    /// that turn reported, and its events reach no frontend. The next turn
    /// reports the late spend, once, and the session stores it.
    #[test]
    fn moved_work_spend_lands_on_the_next_turn_once() {
        let tmp = TempDir::new().unwrap();
        let mut track = track_on(&tmp);
        let moved = turn_leaving_moved_work(&mut track);
        moved.add(tokens(LATE_INPUT_TOKENS), Some(LATE_COST), None);

        let reports: Vec<RunTotals> = (0..TURNS)
            .map(|_| {
                let mut turn = track.turn(MODEL_SPEC.into(), &input(AgentMode::Build));
                run_params(&mut turn)
                    .history
                    .push(Message::user(PROMPT.into()));
                turn.ledger().totals()
            })
            .collect();

        assert_eq!(reports[0].usage.input, LATE_INPUT_TOKENS, "{LATE_REPORTED}");
        assert_eq!(reports[0].cost, Some(LATE_COST), "{LATE_REPORTED}");
        assert_eq!(reports[1].usage.input, 0, "{LATE_REPORTED_ONCE}");
        assert_eq!(reports[1].cost, None, "{LATE_REPORTED_ONCE}");
        assert_eq!(
            SessionHeader::of(&load(&tmp)).usage.input,
            TURN_INPUT_TOKENS + LATE_INPUT_TOKENS,
            "{USAGE_SUMMED}"
        );
    }

    /// Moved work can pay while a later turn runs. That turn's ledger is not
    /// the one it bills, so the turn after reports it.
    #[test]
    fn spend_during_a_later_turn_is_reported_by_the_next() {
        let tmp = TempDir::new().unwrap();
        let mut track = track_on(&tmp);
        let moved = turn_leaving_moved_work(&mut track);
        let during = {
            let turn = track.turn(MODEL_SPEC.into(), &input(AgentMode::Build));
            moved.add(tokens(LATE_INPUT_TOKENS), Some(LATE_COST), None);
            turn.ledger().totals()
        };
        let next = track
            .turn(MODEL_SPEC.into(), &input(AgentMode::Build))
            .ledger()
            .totals();

        assert_eq!(during.usage.input, 0, "{LATE_REPORTED_ONCE}");
        assert_eq!(next.usage.input, LATE_INPUT_TOKENS, "{LATE_REPORTED}");
    }

    /// Work moved off the last turn keeps paying until it is stopped, and no
    /// turn may come to carry it: `-p` lapsing, a stopped task, a closed
    /// session. Dropping the track stores it, and the driver's spend reads
    /// it, each once, also when a later turn already carried part of it.
    #[test_case(0 ; "no turn after the move")]
    #[test_case(1 ; "a turn carried part of it")]
    fn spend_after_the_last_turn_lands_when_the_track_drops(turns_after_move: u32) {
        let tmp = TempDir::new().unwrap();
        let spend = Arc::<RunLedger>::default();
        let mailbox = SessionMailbox::register(session_id());
        let mut track =
            SessionTrack::open(resumed(), claim(&tmp), mailbox, Arc::clone(&spend), CWD);
        let moved = turn_leaving_moved_work(&mut track);
        for _ in 0..turns_after_move {
            moved.add(tokens(LATE_INPUT_TOKENS), Some(LATE_COST), None);
            push_prompt(&mut track, MODEL_SPEC, PROMPT);
        }
        moved.add(tokens(LATE_INPUT_TOKENS), Some(LATE_COST), None);
        drop(track);

        let late_rounds = u64::from(turns_after_move) + 1;
        let expected_input = TURN_INPUT_TOKENS + LATE_INPUT_TOKENS * late_rounds;
        assert_eq!(
            SessionHeader::of(&load(&tmp)).usage.input,
            expected_input,
            "{LATE_STORED}"
        );
        let spent = spend.totals();
        assert_eq!(spent.usage.input, expected_input, "{LATE_STORED}");
        assert_eq!(
            spent.cost,
            Some(TURN_COST + LATE_COST * late_rounds as f64),
            "{LATE_STORED}"
        );
    }

    /// `-p` lapsing with a moved call out: the driver's mailbox clones are
    /// gone by the time late spend makes the dropped track write. That write
    /// must still store the receipt, or a resume never tells the model its
    /// task was lost.
    #[test]
    fn the_last_write_keeps_receipts_after_the_driver_lets_go() {
        let tmp = TempDir::new().unwrap();
        let id = MakiId::generate();
        let mailbox = SessionMailbox::register(id);
        let claim = SessionClaim::acquire(id, &state_dir(&tmp)).expect("nothing else holds it");
        let mut track = SessionTrack::open(
            Resumed::empty(SessionRef::from(id)),
            claim,
            mailbox.clone(),
            Arc::default(),
            CWD,
        );
        mailbox.track(BACKGROUND_TASK_ID);
        let moved = turn_leaving_moved_work(&mut track);
        drop(mailbox);

        moved.add(tokens(LATE_INPUT_TOKENS), Some(LATE_COST), None);
        drop(track);

        let stored = StoredSession::load(id, &state_dir(&tmp)).unwrap();
        assert_eq!(
            stored.token_usage.input,
            TURN_INPUT_TOKENS + LATE_INPUT_TOKENS,
            "{LATE_STORED}"
        );
        assert_eq!(
            stored.meta.pending_background,
            [BACKGROUND_TASK_ID],
            "{UNSETTLED_STORED}"
        );
    }
}
