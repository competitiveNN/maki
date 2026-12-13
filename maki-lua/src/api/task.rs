//! `maki.task`. The host keeps the subagent transcripts, so a plugin only needs
//! to list the tasks and show one.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use maki_agent::{Activity, SessionMailbox};
use maki_lua_macro::{lua_fn, lua_table};
use maki_providers::{ContentBlock, Message, RequestOptions};
use maki_storage::id::MakiId;
use maki_storage::now_epoch;
use mlua::{Either as LuaEither, Lua, LuaSerdeExt, Result as LuaResult, Table, UserDataRef, Value};
use tokio::sync::mpsc::UnboundedSender;

use crate::api::agent::{delivery, plugin_input};
use crate::api::session::newest_messages_table;
use crate::api::util::command::{TaskRequest, UiAction, ui_json_roundtrip};
use crate::api::util::convert::{TableExt, json_to_lua_bounded};
use crate::api::util::ctx::LuaCtx;
use crate::api::util::pair::{Pair, err_pair, try_pair};
use crate::background::{BackgroundTasks, WaitOutcome};
use crate::plugin_permissions::PluginPermissions;
use crate::runtime::{CANCEL_ABANDON_AFTER, is_user_action};

const USER_ACTION_ERR: &str = "stopping a task requires a user command or keybind";
const TASK_ID_ERR: &str = "stop(ctx, id): id must be a string";
const STOP_OPTS_ERR: &str = "stop(id, opts): opts must be a table";
const LAST_KEY: &str = "last";
const NAME_KEY: &str = "name";
const NAMES_SEP: &str = ", ";
const TIMEOUT_KEY: &str = "timeout";
const ACTIVITY_KEY: &str = "activity";
const ID_KEY: &str = "id";
const LAST_MESSAGE_AT_KEY: &str = "last_message_at";
const IDLE_SECS_KEY: &str = "idle_secs";
const PENDING_KEY: &str = "pending";
const PENDING_TRUNCATED_KEY: &str = "pending_truncated";
const STARTED_AT_KEY: &str = "started_at";
const RUNNING_SECS_KEY: &str = "running_secs";
const WAITING_ON_KEY: &str = "waiting_on";
const INPUT_KEY: &str = "input";
const WORKING_ACTIVITY: &str = "working";
const WAITING_ACTIVITY: &str = "waiting";
const IDLE_ACTIVITY: &str = "idle";
/// Pending tool calls past this are dropped oldest-first; the rest still fit
/// one llm_output.
const MAX_PENDING: usize = 16;
const KIND_KEY: &str = "kind";
const OUTPUT_KEY: &str = "output";
const FINISHED_KIND: &str = "finished";
const STILL_RUNNING_KIND: &str = "still_running";
/// No `timeout` option: the call's own deadline decides, which a moved call
/// has none of, so this only bounds a wait nobody can end.
const WAIT_INDEFINITE: Duration = Duration::from_secs(3600);

async fn roundtrip(
    lua: Lua,
    tx: Option<UnboundedSender<UiAction>>,
    req: TaskRequest,
) -> LuaResult<Pair<Value>> {
    ui_json_roundtrip(&lua, tx.as_ref(), |reply_tx| UiAction::Task {
        req,
        reply_tx,
    })
    .await
}

/// Lists the focused session's chats in chat order. Entry 1 is always the main
/// chat, with id `"main"` and no `status`: its work is the session's own, and
/// `maki.session.live()` already reports that. The rest are subagents: one a
/// tool spawned has its tool call's id, one a plugin opened with
/// [maki.agent.session](#maki-agent-session) has its session id and a
/// `plugin` field.
///
/// @return (table|nil, string|nil) Array of `{id, session, name, focused, status?, plugin?,
///   tool?, parent?, part?, wrapper?, started_at?, ended_at?, cost?}`, or nil and an error.
///   `status` is `"working"`, `"idle"` (a plugin task between prompts), `"done"`,
///   `"error"` or `"cancelled"`. `session` is the chat session that `stop()` asks for.
///   `tool` is the tool whose call the task runs, like `"task"` or `"bash"`, and is
///   absent on a session a plugin opened on its own. `parent` is the id of the call
///   the task runs under, like a `batch`, which is listed only once it moved. `part`
///   is true for a piece listed with `ctx:set_parts()`: stopping it stops its whole
///   call, while a subagent the call started stops alone. `wrapper` is true for a
///   call that `/tasks` replaces with the tasks under it, so it gets no row and does
///   not count as running. `started_at` and `ended_at` are Unix seconds: when the
///   task started or moved, and when it finished. Tasks saved before they were
///   recorded lack them. `cost` is what a subagent billed so far, in dollars. The
///   main chat has none of the three.
/// @example
/// for _, t in ipairs(maki.task.list() or {}) do
///   print(t.name, t.status or "main")
/// end
#[lua_fn]
async fn list(lua: Lua, #[ctx] tx: Option<UnboundedSender<UiAction>>) -> LuaResult<Pair<Value>> {
    roundtrip(lua, tx, TaskRequest::List).await
}

/// Shows a task's transcript, the way the chat cycling keys do. An id from
/// another session returns an error instead of landing on the wrong task.
///
/// @param id string Task id, as returned by `list()`. `"main"` is the main chat.
/// @return (boolean|nil, string|nil) true on success, or nil and an error.
/// @example
/// local _, err = maki.task.focus("main")
#[lua_fn]
async fn focus(
    lua: Lua,
    #[ctx] tx: Option<UnboundedSender<UiAction>>,
    id: String,
) -> LuaResult<Pair<Value>> {
    roundtrip(lua, tx, TaskRequest::Focus { id }).await
}

/// Deletes a finished task and its saved transcript. Refuses the main chat and
/// running tasks. Deleting the focused task moves focus to the chat before it.
///
/// @param id string Task id, as returned by `list()`.
/// @return (boolean|nil, string|nil) true on success, or nil and an error.
/// @example
/// local _, err = maki.task.remove("toolu_01")
#[lua_fn(guard = SessionWrite)]
async fn remove(
    lua: Lua,
    #[ctx] tx: Option<UnboundedSender<UiAction>>,
    id: String,
) -> LuaResult<Pair<Value>> {
    roundtrip(lua, tx, TaskRequest::Remove { id }).await
}

/// Stops a task in the focused session, the same way Esc in its tab does. A
/// plugin task can be stopped while idle, even before its first prompt. The
/// main chat, a finished task, or an unknown id returns an error.
///
/// Only the user may stop a task, so this works in a command the user typed
/// or a key they pressed. Tools, hooks, autocmds, `maki.async` tasks, and
/// commands run through `maki.api.run_command` get an error instead, or any
/// plugin could stop work that is not its own.
///
/// From a tool handler, `stop(ctx, id)` is the model's stop. It stops a
/// background task (a command or subagent) that the calling agent moved,
/// which is allowed because the tool call belongs to a turn the user started.
/// A subagent stopped this way ends its pending `:prompt()` with
/// `"stopped by parent agent"`.
///
/// It waits up to 5 seconds for the final reply and returns it, and the agent
/// gets no notice of the end. A later reply reaches the agent as a quiet
/// notice instead. A subagent nested in a moved call, like a `task` in a
/// `batch`, stops alone and returns at once, because that call's result
/// reports what it did. A task another agent moved, a finished task or an
/// unknown id returns an error that lists the agent's running tasks.
///
/// @param id string|LuaCtx Task id, as returned by `list()`. Or the handler's
///   ctx, for the model's stop.
/// @param opts table|string `session` (string), the chat session of the
///   `list()` row. If the user switched sessions since, this returns an error
///   rather than stopping a task with the same id in the other session. With a
///   ctx: the background task id.
/// @return (boolean|table|nil, string|nil) true on success, or nil and an
///   error. With a ctx, success is `{name, output?, parent?}`: the task's
///   name in `/tasks`, the final reply unless it was late, and the id of the
///   call a nested subagent ran in.
/// @example
/// local _, err = maki.task.stop(task.id, { session = task.session })
/// -- in a tool handler
/// local stopped, err = maki.task.stop(ctx, input.id)
#[lua_fn]
async fn stop(
    lua: Lua,
    #[ctx] tx: Option<UnboundedSender<UiAction>>,
    id: LuaEither<UserDataRef<LuaCtx>, String>,
    opts: Value,
) -> LuaResult<Pair<Value>> {
    let id = match id {
        LuaEither::Left(ctx) => {
            let Value::String(task_id) = opts else {
                return Err(mlua::Error::runtime(TASK_ID_ERR));
            };
            let task_id = String::from(&*task_id.to_str()?);
            let asker = try_pair!(asker(&ctx, "maki.task.stop"));
            drop(ctx);
            let stopped = try_pair!(
                BackgroundTasks::of(&lua)
                    .stop_by_model(asker, &task_id, CANCEL_ABANDON_AFTER)
                    .await
            );
            return Ok((Some(lua.to_value(&stopped)?), None));
        }
        LuaEither::Right(id) => id,
    };
    if !is_user_action(&lua) {
        return Ok(err_pair(USER_ACTION_ERR));
    }
    let Value::Table(opts) = opts else {
        return Err(mlua::Error::runtime(STOP_OPTS_ERR));
    };
    let session = opts.get::<String>("session")?;
    roundtrip(lua, tx, TaskRequest::Stop { id, session }).await
}

/// Whose tasks `stop`, `send` and `messages` may touch from a tool handler:
/// the mailbox its agent reads. `None` outside a run.
fn asker(ctx: &LuaCtx, method: &str) -> Result<Option<MakiId>, String> {
    let agent = ctx.agent().ok_or_else(|| ctx.cap_err(method))?;
    Ok(agent.mailbox.as_ref().map(SessionMailbox::session_id))
}

/// Seconds → `Duration`, clamping huge/infinite values instead of panicking:
/// `from_secs_f64` rejects anything whose `as_secs` (rounded) exceeds
/// `u64::MAX`, and `Duration::MAX.as_secs_f64()` itself rounds up to 2^64, so
/// a model-supplied `timeout` at that boundary must land on `MAX`, not panic.
fn timeout_duration(secs: f64) -> Duration {
    Duration::try_from_secs_f64(secs.max(0.0)).unwrap_or(Duration::MAX)
}

/// Waits for a background call the calling agent moved to finish, as if it
/// had never moved: this call blocks until the moved call's final reply
/// exists and returns it, and the run gets no notice of the end. This is
/// how a model that moved a call with `ctx:background()` (a batch, say)
/// puts itself back into wait mode once it has nothing else to do. With
/// `timeout` (seconds) the wait gives up after that long, the call keeps
/// running, and its result still arrives as a message.
///
/// Only a moved call can be waited for: a subagent nested in one, like a
/// `task` in a `batch`, has no final reply of its own, and its result
/// arrives with the call's. A call another agent moved, a stopped or
/// finished call, or an unknown id returns an error that lists the agent's
/// running tasks.
///
/// @param ctx LuaCtx The tool handler's ctx.
/// @param id string Task id, from its receipt.
/// @param opts table? Optional fields:
///   `timeout` (number?) seconds to wait before giving up. Default: none,
///   the call's own deadline decides.
/// @return (table|nil, string|nil) `{kind = "finished", name, output}` with
///   the call's final reply, `{kind = "still_running", name}` when the
///   timeout hit, or nil and an error.
/// @example
/// local waited, err = maki.task.wait(ctx, input.id)
/// if waited and waited.kind == "finished" then
///   return waited.output
/// end
#[lua_fn]
async fn wait(
    lua: Lua,
    ctx: UserDataRef<LuaCtx>,
    id: String,
    opts: Option<Table>,
) -> LuaResult<Pair<Table>> {
    // Read the raw value first: `opt::<f64>` goes through Lua coercion, so
    // a numeric string would pass as a number. Only a real Lua number (or
    // an integer) counts; anything else present is an error, not a wait.
    // `maki.NIL` counts as absent, like every `TableExt::opt` read.
    let timeout = match opts.as_ref().and_then(|opts| opts.raw_get::<Value>(TIMEOUT_KEY).ok()) {
        None | Some(Value::Nil) => None,
        Some(other) if other.is_null() => None,
        Some(Value::Number(n)) => Some(n),
        Some(Value::Integer(n)) => Some(n as f64),
        Some(other) => {
            return Ok(err_pair(format!(
                "maki.task.wait: timeout must be a number, got {}",
                other.type_name()
            )));
        }
    };
    let asker = try_pair!(asker(&ctx, "maki.task.wait"));
    drop(ctx);
    let wait = timeout.map_or(WAIT_INDEFINITE, timeout_duration);
    let outcome = try_pair!(
        BackgroundTasks::of(&lua)
            .wait_by_model(asker, &id, wait)
            .await
    );
    let waited = lua.create_table()?;
    match outcome {
        WaitOutcome::Finished { name, output } => {
            waited.set(KIND_KEY, FINISHED_KIND)?;
            waited.set(NAME_KEY, name)?;
            waited.set(OUTPUT_KEY, output)?;
        }
        WaitOutcome::StillRunning { name } => {
            waited.set(KIND_KEY, STILL_RUNNING_KIND)?;
            waited.set(NAME_KEY, name)?;
        }
    }
    Ok((Some(waited), None))
}

/// Messages a background subagent that the calling agent moved, the way the
/// `task_message` tool does. The subagent reads it as an interrupt from its
/// parent once its current turn ends, and one still waiting for a slot reads
/// it with its first prompt.
///
/// With `interrupt` it does not wait for the turn to end, nor for the calls
/// the subagent moved. The reply stops and running tools are cancelled (bash
/// returns what it printed so far), then the subagent reads the message and
/// carries on with its history intact. With no turn running the message
/// waits like any other.
///
/// {id} can also name a subagent nested in a call the agent moved, like a
/// `task` in a `batch`. The id of the call itself messages every subagent
/// still running in it.
///
/// @param ctx LuaCtx The tool handler's ctx.
/// @param id string Task id, from its receipt.
/// @param text string The message.
/// @param opts table? Optional fields:
///   `interrupt` (boolean?) - cut its current turn short. Default: `false`.
/// @return (table|nil, string|nil) `{name}`, the task's name in `/tasks`
///   (comma-separated when it reached several), or nil and
///   `"no running background subagent with id <id>; running: ..."`.
/// @example
/// local sent, err = maki.task.send(ctx, input.id, input.message)
/// if not sent then return { llm_output = err, is_error = true } end
/// return "Message queued for " .. sent.name .. "."
#[lua_fn]
async fn send(
    lua: Lua,
    ctx: UserDataRef<LuaCtx>,
    id: String,
    text: String,
    opts: Option<Table>,
) -> LuaResult<Pair<Table>> {
    let delivery = delivery(opts.as_ref());
    let asker = try_pair!(asker(&ctx, "maki.task.send"));
    // A sent message never picks the run's settings, so these are inert.
    let input = || plugin_input(text.clone(), RequestOptions::default());
    let names = try_pair!(BackgroundTasks::of(&lua).send(asker, &id, input, delivery));
    let sent = lua.create_table()?;
    sent.set(NAME_KEY, names.join(NAMES_SEP))?;
    Ok((Some(sent), None))
}

/// Reads the transcript of a background subagent that the calling agent
/// moved, oldest first, while it works. The messages have the shape
/// `maki.session.messages` returns. It takes the ids `send(ctx, id)` takes,
/// except the id of a call, since it reads one subagent. Works without an
/// interactive UI.
///
/// @param ctx LuaCtx The tool handler's ctx.
/// @param id string Task id, from its receipt.
/// @param opts table? `last` (integer?) only the newest `last` messages.
/// @return (table|nil, string|nil) Array of messages, or nil and
///   `"no running background subagent with id <id>; running: ..."`.
/// @example
/// local msgs = maki.task.messages(ctx, input.id, { last = 1 })
/// local last = msgs and msgs[1]
/// if last and last.content[1].type == "text" then
///   print(last.content[1].text)
/// end
#[lua_fn(guard = SessionRead)]
async fn messages(
    lua: Lua,
    ctx: UserDataRef<LuaCtx>,
    id: String,
    opts: Option<Table>,
) -> LuaResult<Pair<Table>> {
    let last = opts
        .map(|opts| opts.opt::<usize>(LAST_KEY))
        .transpose()?
        .flatten();
    let asker = try_pair!(asker(&ctx, "maki.task.messages"));
    drop(ctx);
    let control = try_pair!(BackgroundTasks::of(&lua).subagent(asker, &id));
    let history = Arc::clone(&control.transcript().load().messages);
    Ok((
        Some(newest_messages_table(&lua, &history, last).await?),
        None,
    ))
}

/// Newest answered-against stamp: the last message's `created_at` (epoch ms),
/// scanned backwards past unstamped ones. 0 when none carries one.
fn last_message_at(messages: &[Message]) -> u64 {
    messages
        .iter()
        .rev()
        .find_map(|message| message.created_at)
        .map_or(0, |ms| ms / 1000)
}

struct Pending<'a> {
    id: &'a str,
    name: &'a str,
    input: &'a serde_json::Value,
}

/// Tool calls no `ToolResult` anywhere answers, in transcript order.
fn pending_calls<'a>(messages: &'a [Message]) -> Vec<Pending<'a>> {
    let answered: HashSet<&str> = messages
        .iter()
        .flat_map(|message| &message.content)
        .filter_map(|block| match block {
            ContentBlock::ToolResult { tool_use_id, .. } => Some(tool_use_id.as_str()),
            _ => None,
        })
        .collect();
    messages
        .iter()
        .flat_map(|message| &message.content)
        .filter_map(|block| match block {
            ContentBlock::ToolUse {
                id, name, input, ..
            } if !answered.contains(id.as_str()) => Some(Pending { id, name, input }),
            _ => None,
        })
        .collect()
}

/// Reports a moved subagent's activity, idle time and unanswered tool calls,
/// so its parent can decide whether to keep waiting or stop it. Resolved like
/// `messages`: only a subagent the calling agent's run reached. A subagent
/// waiting on calls it moved reports them in `waiting_on`.
///
/// @param ctx LuaCtx The tool handler's ctx.
/// @param id string Task id, from its receipt.
/// @return (table|nil, string|nil) `{id, name, activity, last_message_at,
///   idle_secs?, started_at, running_secs, pending, pending_truncated?,
///   waiting_on}` or nil and an error. `activity` is `"working"`,
///   `"waiting"` (its answer waits on calls it moved) or `"idle"`.
///   `last_message_at` and `started_at` are Unix seconds (0 when the
///   transcript has no stamped message yet). `idle_secs` counts from the
///   last transcript message and is absent then. `pending` is the tool calls
///   with no result yet, `{id, name, input}` each, newest 16 when more are
///   out. `waiting_on` names the moved calls it waits on.
/// @example
/// local info, err = maki.task.inspect(ctx, input.id)
/// if info and info.activity == "waiting" then print(info.waiting_on[1]) end
#[lua_fn(guard = SessionRead)]
async fn inspect(lua: Lua, ctx: UserDataRef<LuaCtx>, id: String) -> LuaResult<Pair<Table>> {
    let asker = try_pair!(asker(&ctx, "maki.task.inspect"));
    drop(ctx);
    let registry = BackgroundTasks::of(&lua);
    let snapshot = try_pair!(registry.subagent_snapshot(asker, &id, |messages| {
        pending_calls(messages)
            .iter()
            .map(|call| call.id.to_owned())
            .collect()
    }));
    let (info, control, probe, waiting_on) = (
        snapshot.info,
        snapshot.control,
        snapshot.messages,
        snapshot.waiting_on,
    );
    let pending = pending_calls(&probe);
    let now = now_epoch();
    let last_at = last_message_at(&probe);
    let activity = match control.activity() {
        Activity::Running => WORKING_ACTIVITY,
        Activity::Waiting => WAITING_ACTIVITY,
        Activity::Idle => IDLE_ACTIVITY,
    };
    let out = lua.create_table()?;
    out.set(ID_KEY, info.id.as_str())?;
    out.set(NAME_KEY, info.name.as_str())?;
    out.set(ACTIVITY_KEY, activity)?;
    out.set(LAST_MESSAGE_AT_KEY, last_at)?;
    if last_at > 0 {
        out.set(IDLE_SECS_KEY, now.saturating_sub(last_at))?;
    }
    out.set(STARTED_AT_KEY, info.started_at)?;
    out.set(RUNNING_SECS_KEY, now.saturating_sub(info.started_at))?;
    let kept = pending.len().saturating_sub(MAX_PENDING);
    let calls = lua.create_table_with_capacity(pending.len() - kept, 0)?;
    for (index, call) in pending[kept..].iter().enumerate() {
        let row = lua.create_table_with_capacity(0, 3)?;
        row.set(ID_KEY, call.id)?;
        row.set(NAME_KEY, call.name)?;
        row.set(INPUT_KEY, json_to_lua_bounded(&lua, call.input)?)?;
        calls.raw_set(index + 1, row)?;
    }
    calls.set_metatable(Some(lua.array_metatable()))?;
    out.set(PENDING_KEY, calls)?;
    if kept > 0 {
        out.set(PENDING_TRUNCATED_KEY, true)?;
    }
    let waiting = lua.create_table_with_capacity(waiting_on.len(), 0)?;
    for (index, call) in waiting_on.iter().enumerate() {
        waiting.raw_set(index + 1, call.as_str())?;
    }
    waiting.set_metatable(Some(lua.array_metatable()))?;
    out.set(WAITING_ON_KEY, waiting)?;
    Ok((Some(out), None))
}

lua_table! {
    /// The subagents of the focused session and their transcripts. Tasks are
    /// spawned by the `task` tool and addressed by an id that survives a reload.
    /// Without an interactive UI every function returns
    /// `nil, "no interactive UI attached"`, except the ones that take a tool
    /// handler's ctx: they reach the background tasks its agent moved.
    "maki.task" => pub(crate) fn create_task_table(
        tx: Option<UnboundedSender<UiAction>>,
        perms: &PluginPermissions,
    ),
    DOCS [list(tx), focus(tx), remove(perms, tx), stop(tx), wait, send, messages(perms),
        inspect(perms)]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::util::command::{NO_UI_ERR, UiReply};
    use crate::api::util::fake_picker::{DOWN, ESC, PAGE_DOWN, UP, load_picker};
    use mlua::Table;
    use serde_json::json;
    use std::thread::JoinHandle;
    use test_case::test_case;
    use tokio::sync::mpsc::UnboundedReceiver;
    use tokio::sync::mpsc::UnboundedSender;
    use tokio::sync::mpsc::unbounded_channel;

    use crate::background::{BackgroundInfo, BackgroundTask, Fire, Kind};
    use crate::runtime::{TaskCell, TaskScope, run_command_scoped};
    use maki_agent::AgentMode;
    use maki_agent::cancel::CancelToken;
    use maki_agent::tools::test_support::{stub_ctx_with, stub_seed};
    use maki_agent::{Activity, SessionControl, SessionMailbox};
    use maki_providers::{ContentBlock, Message, Role};
    use maki_storage::sessions::HistorySnapshot;

    const TASK_ID: &str = "toolu_01";
    const DONE_ID: &str = "toolu_02";
    const ERROR_ID: &str = "toolu_03";
    const MAIN_ID: &str = "main";
    const MAIN_NAME: &str = "chat";
    const SUBAGENT_NAME: &str = "explore repo";
    const WORKING_STATUS: &str = "working";
    const DONE_STATUS: &str = "done";
    const ERROR_STATUS: &str = "error";
    const NIL_STATUS: &str = "nil";
    const CHAT_SESSION: &str = "chat-session";
    const JOB_ID: u32 = 7;
    const UNKNOWN_TASK_ERR: &str = "unknown task: toolu_01";
    const NO_REQUEST_ERR: &str = "expected a task request";
    const LIST_CALL: &str = "return task.list()";
    const FOCUS_CALL: &str = "return task.focus('toolu_01')";
    const REMOVE_CALL: &str = "return task.remove('toolu_01')";
    const STOP_CALL: &str = "return task.stop('toolu_01', {session='chat-session'})";
    const LIST_SCRIPT: &str = "
        local tasks = task.list()
        local ids, statuses = {}, {}
        for i, t in ipairs(tasks) do
            ids[i] = t.id
            statuses[i] = tostring(t.status)
        end
        return table.concat(ids, ','), table.concat(statuses, ','), tasks[1].name
    ";
    const CTRL_S: &str = "<C-s>";
    /// In `TASK_NAME` but not in the main chat's name.
    const VIM_UP: &str = "k";
    const TASK_NAME: &str = "work";
    const OLDEST_ID: &str = "toolu_04";
    const MIDDLE_ID: &str = "toolu_05";
    const NEWEST_ID: &str = "toolu_06";
    const SPAWN_ORDER: [&str; 3] = [OLDEST_ID, MIDDLE_ID, NEWEST_ID];

    fn lua_with_task(tx: Option<UnboundedSender<UiAction>>) -> Lua {
        let lua = Lua::new();
        let t = create_task_table(&lua, tx, &PluginPermissions::trusted()).unwrap();
        lua.globals().set("task", t).unwrap();
        lua
    }

    /// Answers the first request with {reply} and hands it back to assert on.
    /// Join only after dropping the `Lua` that holds the sender, or a missing
    /// request parks the thread forever.
    fn spawn_host(mut rx: UnboundedReceiver<UiAction>, reply: UiReply) -> JoinHandle<TaskRequest> {
        std::thread::spawn(move || {
            let Some(UiAction::Task { req, reply_tx }) = rx.blocking_recv() else {
                panic!("{NO_REQUEST_ERR}");
            };
            reply_tx.send(reply).unwrap();
            req
        })
    }

    #[test_case(LIST_CALL ; "list")]
    #[test_case(FOCUS_CALL ; "focus")]
    #[test_case(REMOVE_CALL ; "remove")]
    #[tokio::test]
    async fn without_ui_returns_error_pair(code: &str) {
        let lua = lua_with_task(None);
        let (val, err): (Value, Option<String>) = lua.load(code).eval_async().await.unwrap();
        assert!(val.is_nil());
        assert_eq!(err.as_deref(), Some(NO_UI_ERR));
    }

    /// A stale id should be visible but not fatal: the host's `Err` comes back
    /// as the `(nil, err)` pair, word for word, without raising into the plugin.
    #[test_case(LIST_CALL ; "list")]
    #[test_case(FOCUS_CALL ; "focus")]
    #[test_case(REMOVE_CALL ; "remove")]
    #[tokio::test]
    async fn host_error_reply_surfaces_as_error_pair(code: &str) {
        let (tx, rx) = unbounded_channel::<UiAction>();
        let lua = lua_with_task(Some(tx));
        let host = spawn_host(rx, Err(UNKNOWN_TASK_ERR.to_owned()));

        let (val, err): (Value, Option<String>) = lua
            .load(code)
            .eval_async()
            .await
            .expect("error reply must not throw");
        assert!(val.is_nil());
        assert_eq!(err.as_deref(), Some(UNKNOWN_TASK_ERR));

        drop(lua);
        host.join().unwrap();
    }

    /// `plugins/task/picker_rows.lua` spots the main chat with `if not task.status`,
    /// so a missing key has to stay missing on the Lua side.
    #[tokio::test]
    async fn list_passes_host_array_through_unchanged() {
        let (tx, rx) = unbounded_channel::<UiAction>();
        let lua = lua_with_task(Some(tx));
        let host = spawn_host(
            rx,
            Ok(json!([
                { "id": MAIN_ID, "name": MAIN_NAME, "focused": true },
                { "id": TASK_ID, "name": SUBAGENT_NAME, "status": WORKING_STATUS, "focused": false },
                { "id": DONE_ID, "name": SUBAGENT_NAME, "status": DONE_STATUS, "focused": false },
                { "id": ERROR_ID, "name": SUBAGENT_NAME, "status": ERROR_STATUS, "focused": false },
            ])),
        );

        let (ids, statuses, main_name): (String, String, String) =
            lua.load(LIST_SCRIPT).eval_async().await.unwrap();
        assert_eq!(ids, format!("{MAIN_ID},{TASK_ID},{DONE_ID},{ERROR_ID}"));
        assert_eq!(
            statuses,
            format!("{NIL_STATUS},{WORKING_STATUS},{DONE_STATUS},{ERROR_STATUS}")
        );
        assert_eq!(main_name, MAIN_NAME);

        drop(lua);
        assert!(matches!(host.join().unwrap(), TaskRequest::List));
    }

    #[tokio::test]
    async fn focus_roundtrips_through_ui_channel() {
        let (tx, mut rx) = unbounded_channel::<UiAction>();
        let lua = lua_with_task(Some(tx));
        std::thread::spawn(move || {
            let Some(UiAction::Task {
                req: TaskRequest::Focus { id },
                reply_tx,
            }) = rx.blocking_recv()
            else {
                panic!("expected focus request");
            };
            reply_tx.send(Ok(json!({ "focused": id }))).unwrap();
        });
        let (val, err): (Table, Option<String>) = lua
            .load(format!("return task.focus('{TASK_ID}')"))
            .eval_async()
            .await
            .unwrap();
        assert_eq!(err, None);
        assert_eq!(val.get::<String>("focused").unwrap(), TASK_ID);
    }

    #[tokio::test]
    async fn remove_roundtrips_through_ui_channel() {
        let (tx, rx) = unbounded_channel::<UiAction>();
        let lua = lua_with_task(Some(tx));
        let host = spawn_host(rx, Ok(json!(true)));

        let (val, err): (bool, Option<String>) = lua.load(REMOVE_CALL).eval_async().await.unwrap();
        assert!(val);
        assert_eq!(err, None);

        drop(lua);
        assert!(matches!(host.join().unwrap(), TaskRequest::Remove { id } if id == TASK_ID));
    }

    #[tokio::test]
    async fn stop_from_a_user_command_roundtrips_through_ui_channel() {
        let (tx, rx) = unbounded_channel::<UiAction>();
        let lua = lua_with_task(Some(tx));
        let host = spawn_host(rx, Ok(json!(true)));

        let (val, err): (bool, Option<String>) =
            run_command_scoped(&lua, 0, lua.load(STOP_CALL).eval_async())
                .await
                .unwrap();
        assert!(val);
        assert_eq!(err, None);

        drop(lua);
        assert!(matches!(
            host.join().unwrap(),
            TaskRequest::Stop { id, session } if id == TASK_ID && session == CHAT_SESSION
        ));
    }

    enum Caller {
        Hook,
        CommandAlias,
        ChildOfUserCommand,
    }

    #[test_case(Caller::Hook ; "hook_outside_any_command")]
    #[test_case(Caller::CommandAlias ; "command_run_by_run_command")]
    #[test_case(Caller::ChildOfUserCommand ; "task_nested_in_a_user_command")]
    #[tokio::test]
    async fn stop_without_user_authority_never_reaches_the_host(caller: Caller) {
        let (tx, rx) = unbounded_channel::<UiAction>();
        let lua = lua_with_task(Some(tx));
        let stop = lua.load(STOP_CALL).eval_async();
        let (val, err): (Value, Option<String>) = async {
            match caller {
                Caller::Hook => stop.await,
                Caller::CommandAlias => run_command_scoped(&lua, 1, stop).await,
                Caller::ChildOfUserCommand => {
                    run_command_scoped(&lua, 0, async {
                        let child =
                            TaskScope::new(&lua, TaskCell::new(CancelToken::none(), None, None));
                        child.scope_future(stop).await
                    })
                    .await
                }
            }
        }
        .await
        .unwrap();
        assert!(val.is_nil());
        assert_eq!(err.as_deref(), Some(USER_ACTION_ERR));
        assert!(rx.is_empty());
    }

    /// A refusal means the rows on screen are stale, so the picker flashes it
    /// and lists again either way.
    #[test_case(None ; "stopped")]
    #[test_case(Some(UNKNOWN_TASK_ERR) ; "refused")]
    fn tasks_picker_stops_the_selected_row_and_refreshes(stop_error: Option<&str>) {
        let lua = picker_lua(stop_error, &[DOWN, CTRL_S, ESC], &[TASK_ID], false);
        lua.load("open_tasks()").exec().unwrap();

        let globals = lua.globals();
        assert_eq!(globals.get::<String>("stopped_id").unwrap(), TASK_ID);
        assert_eq!(
            globals.get::<String>("stopped_session").unwrap(),
            CHAT_SESSION
        );
        assert_eq!(globals.get::<u32>("list_calls").unwrap(), 2);
        assert_eq!(
            globals.get::<Option<String>>("flashed").unwrap().as_deref(),
            stop_error
        );
    }

    /// Rows are main, then the running tasks newest first, and Ctrl+S stops
    /// whatever the keys left selected. `k` would move up with vim keys, but
    /// here the filter takes it. It hides main, so the newest task is left
    /// selected.
    #[test_case(&[DOWN], NEWEST_ID ; "down_from_main_selects_the_next_row")]
    #[test_case(&[UP], OLDEST_ID ; "up_from_the_first_row_wraps_to_the_last")]
    #[test_case(&[PAGE_DOWN], OLDEST_ID ; "page_down_clamps_to_the_last_row")]
    #[test_case(&[VIM_UP], NEWEST_ID ; "a_letter_filters_instead_of_moving")]
    fn tasks_picker_keys_move_the_selection(moves: &[&str], selected: &str) {
        let keys: Vec<&str> = moves.iter().copied().chain([CTRL_S, ESC, ESC]).collect();
        let lua = picker_lua(None, &keys, &SPAWN_ORDER, false);
        lua.load("open_tasks()").exec().unwrap();

        assert_eq!(lua.globals().get::<String>("stopped_id").unwrap(), selected);
    }

    /// A shared job is listed and stopped by the picker even though another
    /// plugin started it, and stopping a job never touches the task path.
    #[test]
    fn tasks_picker_stops_a_listed_job() {
        let lua = picker_lua(None, &[DOWN, DOWN, CTRL_S, ESC], &[TASK_ID], true);
        lua.load("open_tasks()").exec().unwrap();

        let globals = lua.globals();
        assert_eq!(globals.get::<u32>("stopped_job").unwrap(), JOB_ID);
        assert!(
            globals
                .get::<Option<String>>("stopped_id")
                .unwrap()
                .is_none()
        );
        assert_eq!(globals.get::<u32>("list_calls").unwrap(), 2);
    }

    const PENDING_ID: &str = "toolu_pending";
    const ANSWERED_ID: &str = "toolu_answered";
    const STAMP_MS: u64 = 1_700_000_100_900;
    const OLDER_STAMP_MS: u64 = 1_700_000_000_000;

    fn use_block(id: &str, name: &str) -> ContentBlock {
        ContentBlock::ToolUse {
            id: id.into(),
            name: name.into(),
            input: json!({ "command": name }),
            thought_signature: None,
            input_error: None,
        }
    }

    fn result_block(id: &str) -> ContentBlock {
        ContentBlock::ToolResult {
            tool_use_id: id.into(),
            content: "ok".into(),
            is_error: false,
            loaded_tools: Vec::new(),
        }
    }

    fn stamped(role: Role, content: Vec<ContentBlock>, created_at: Option<u64>) -> Message {
        Message {
            role,
            content,
            created_at,
            ..Default::default()
        }
    }

    fn ids<'a>(pending: &[Pending<'a>]) -> Vec<&'a str> {
        pending.iter().map(|call| call.id).collect()
    }

    /// Regression: `Duration::MAX.as_secs_f64()` rounds up to 2^64, past
    /// `Duration::MAX`, so the old `<= MAX.as_secs_f64()` guard still called
    /// `from_secs_f64` on a panicking value. Model-supplied huge/infinite
    /// timeouts clamp to `MAX`; negative/NaN clamp to zero.
    #[test]
    fn wait_timeout_clamps_huge_and_infinite_values_instead_of_panicking() {
        assert_eq!(timeout_duration(Duration::MAX.as_secs_f64()), Duration::MAX);
        assert_eq!(timeout_duration(f64::INFINITY), Duration::MAX);
        assert_eq!(timeout_duration(1.9e19), Duration::MAX);
        assert_eq!(timeout_duration(-5.0), Duration::ZERO);
        assert_eq!(timeout_duration(f64::NAN), Duration::ZERO);
        assert_eq!(timeout_duration(1.5), Duration::from_secs_f64(1.5));
    }

    /// Regression: a non-numeric `timeout` must be an error, not silently
    /// treated as no timeout — that left the wait parked for the full
    /// indefinite hour instead of telling the caller its argument was bad.
    #[tokio::test]
    async fn wait_with_a_non_numeric_timeout_errors_instead_of_waiting() {
        let (lua, _chat) = inspect_lua(inspect_control(true), false);
        let (waited, err): (Option<Table>, Option<String>) = lua
            .load("return task.wait(ctx, 'toolu_missing', { timeout = 'soon' })")
            .eval_async()
            .await
            .unwrap();
        assert!(waited.is_none(), "a bad timeout must not wait");
        let err = err.expect("an error naming the bad timeout");
        assert!(err.contains("timeout"), "{err}");
    }

    /// Regression: mlua reads an `f64` through Lua coercion, so a numeric
    /// string like `"30"` would slip past the number check and wait 30 s
    /// instead of erroring like every other non-number. Only real numbers
    /// pass; strings error even when they parse.
    #[tokio::test]
    async fn wait_with_a_string_timeout_errors_instead_of_coercing() {
        let (lua, _chat) = inspect_lua(inspect_control(true), false);
        let (waited, err): (Option<Table>, Option<String>) = lua
            .load("return task.wait(ctx, 'toolu_missing', { timeout = '30' })")
            .eval_async()
            .await
            .unwrap();
        assert!(waited.is_none(), "a string timeout must not wait");
        let err = err.expect("an error naming the bad timeout");
        assert!(err.contains("timeout"), "{err}");
    }

    /// Regression: `maki.NIL` (a JSON null a layer carried through) must
    /// read as an absent timeout, like every `TableExt::opt` read — the
    /// raw-value match used for type strictness matched only `nil`, so
    /// the sentinel errored as "got lightuserdata" instead of waiting
    /// with the call's own deadline.
    #[tokio::test]
    async fn wait_with_a_nil_sentinel_timeout_reads_as_absent() {
        let (lua, _chat) = inspect_lua(inspect_control(true), false);
        lua.globals()
            .set("nil_sentinel", mlua::Value::NULL)
            .unwrap();
        let (waited, err): (Option<Table>, Option<String>) = lua
            .load("return task.wait(ctx, 'toolu_missing', { timeout = nil_sentinel })")
            .eval_async()
            .await
            .unwrap();
        // Absent timeout => proceeds to id lookup, which errors naming
        // the missing task, NOT the timeout type.
        let err = err.expect("missing-id error");
        assert!(
            !err.contains("timeout must be a number"),
            "NIL sentinel must count as absent, got: {err}"
        );
        assert!(waited.is_none());
    }

    /// A boolean timeout is a type error too, never Lua truthiness.
    #[tokio::test]
    async fn wait_with_a_bool_timeout_errors_instead_of_coercing() {
        let (lua, _chat) = inspect_lua(inspect_control(true), false);
        let (waited, err): (Option<Table>, Option<String>) = lua
            .load("return task.wait(ctx, 'toolu_missing', { timeout = true })")
            .eval_async()
            .await
            .unwrap();
        assert!(waited.is_none());
        let err = err.expect("error naming bad timeout");
        assert!(err.contains("timeout"), "{err}");
    }

    #[test]
    fn pending_excludes_answered_calls_anywhere() {
        let messages = vec![
            stamped(
                Role::Assistant,
                vec![
                    use_block(ANSWERED_ID, "read"),
                    use_block(PENDING_ID, "bash"),
                ],
                Some(STAMP_MS),
            ),
            stamped(Role::User, vec![result_block(ANSWERED_ID)], None),
        ];
        let pending = pending_calls(&messages);
        assert_eq!(ids(&pending), [PENDING_ID]);
        assert_eq!(pending[0].name, "bash");
    }

    #[test]
    fn pending_keeps_transcript_order_and_duplicates() {
        let messages = vec![
            stamped(Role::Assistant, vec![use_block(PENDING_ID, "bash")], None),
            stamped(Role::Assistant, vec![use_block(PENDING_ID, "bash")], None),
            stamped(Role::User, vec![result_block("orphan")], None),
        ];
        assert_eq!(ids(&pending_calls(&messages)), [PENDING_ID, PENDING_ID]);
        assert!(pending_calls(&[]).is_empty());
    }

    /// One answered copy suppresses every duplicate of the same id, and a
    /// result anywhere in the transcript counts, even before its use (hi
    /// store order is restored history, not call order).
    #[test]
    fn an_answered_duplicate_and_an_early_result_are_not_pending() {
        let messages = vec![
            stamped(Role::User, vec![result_block(ANSWERED_ID)], None),
            stamped(Role::Assistant, vec![use_block(ANSWERED_ID, "read")], None),
            stamped(Role::Assistant, vec![use_block(ANSWERED_ID, "read")], None),
        ];
        assert!(pending_calls(&messages).is_empty());
    }

    /// Over the cap the newest calls survive and the overflow is flagged.
    #[test]
    fn pending_truncation_keeps_the_newest_calls() {
        let messages = (0..20)
            .map(|n| {
                stamped(
                    Role::Assistant,
                    vec![use_block(&format!("toolu_p{n}"), "bash")],
                    None,
                )
            })
            .collect::<Vec<_>>();
        let pending = pending_calls(&messages);
        assert_eq!(pending.len(), 20);
        // The newest 16 are toolu_p4..tool_p19.
        assert_eq!(pending[4].id, "toolu_p4");
        assert_eq!(pending[19].id, "toolu_p19");
    }

    #[test_case(None, 0 ; "empty")]
    #[test_case(Some(vec![stamped(Role::User, vec![], None)]), 0 ; "unstamped")]
    #[test_case(
        Some(vec![stamped(Role::User, vec![], Some(STAMP_MS))]),
        STAMP_MS / 1000 ; "millis_to_secs"
    )]
    #[test_case(
        Some(vec![
            stamped(Role::User, vec![], Some(OLDER_STAMP_MS)),
            stamped(Role::Assistant, vec![], None),
        ]),
        OLDER_STAMP_MS / 1000 ; "scans_past_unstamped_tail"
    )]
    #[test_case(
        Some(vec![
            stamped(Role::User, vec![], Some(OLDER_STAMP_MS)),
            stamped(Role::Assistant, vec![], Some(STAMP_MS)),
        ]),
        STAMP_MS / 1000 ; "newest_stamp_wins"
    )]
    fn last_message_at_picks_the_newest_stamp(messages: Option<Vec<Message>>, expected: u64) {
        let messages = messages.unwrap_or_default();
        assert_eq!(last_message_at(&messages), expected);
    }

    const INSPECT_CALL_ID: &str = "toolu_inspect";
    const CALL_ID_T: &str = "toolu_task";
    const UNKNOWN_ID: &str = "toolu_missing";

    fn inspect_control(has_stamps: bool) -> Arc<SessionControl> {
        let control = Arc::new(SessionControl::default());
        let messages = if has_stamps {
            vec![
                stamped(Role::User, vec![], Some(OLDER_STAMP_MS)),
                stamped(
                    Role::Assistant,
                    vec![
                        use_block(ANSWERED_ID, "read"),
                        use_block(PENDING_ID, "bash"),
                    ],
                    Some(STAMP_MS),
                ),
                stamped(Role::User, vec![result_block(ANSWERED_ID)], None),
            ]
        } else {
            vec![stamped(
                Role::User,
                vec![use_block(PENDING_ID, "bash")],
                None,
            )]
        };
        control
            .transcript()
            .store(Arc::new(HistorySnapshot::new(messages)));
        control
    }

    fn call_entry(
        chat: MakiId,
        id: &str,
        name: &str,
        tool: &str,
        control: Option<Arc<SessionControl>>,
        mailbox: Option<SessionMailbox>,
        started_at: u64,
    ) -> BackgroundTask {
        BackgroundTask {
            info: BackgroundInfo {
                id: id.to_owned(),
                plugin: Arc::from("test"),
                name: name.to_owned(),
                kind: Kind::Call {
                    tool: Arc::from(tool),
                },
                started_at,
                cost: None,
            },
            session: chat,
            task: None,
            stopped: None,
            control,
            replied: false,
            cancel: Fire::Owned(CancelToken::new().0),
            mailbox,
        }
    }

    /// A lua with the task table seeded like a coordinator's moved `task`
    /// call: a live chat, a handler ctx reading the chat's mailbox, and the
    /// registry holding the call entry (with {control}) plus, when
    /// {with_sibling}, a running `bash` sibling call in the same chat.
    fn inspect_lua(control: Arc<SessionControl>, with_sibling: bool) -> (Lua, MakiId) {
        let lua = Lua::new();
        let chat = MakiId::generate();
        let mailbox = SessionMailbox::register(chat);
        let _seed = mailbox.publish_seed(stub_seed(chat));
        let task = create_task_table(&lua, None, &PluginPermissions::trusted()).unwrap();
        lua.globals().set("task", task).unwrap();
        let mut ctx = stub_ctx_with(&AgentMode::Build, None, Some(INSPECT_CALL_ID));
        ctx.mailbox = Some(mailbox.clone());
        let ctx = lua.create_userdata(LuaCtx::handler(&ctx)).unwrap();
        lua.globals().set("ctx", ctx).unwrap();
        let registry = crate::background::BackgroundTasks::of(&lua);
        registry
            .register(call_entry(
                chat,
                CALL_ID_T,
                SUBAGENT_NAME,
                "task",
                Some(control),
                Some(mailbox.clone()),
                OLDER_STAMP_MS / 1000,
            ))
            .unwrap();
        if with_sibling {
            registry
                .register(call_entry(
                    chat,
                    PENDING_ID,
                    "run tests",
                    "bash",
                    None,
                    Some(mailbox),
                    OLDER_STAMP_MS / 1000,
                ))
                .unwrap();
        }
        (lua, chat)
    }

    async fn inspect_call(lua: &Lua, id: &str) -> (Option<Table>, Option<String>) {
        lua.globals().set("inspect_id", id).unwrap();
        lua.load("return task.inspect(ctx, inspect_id)")
            .eval_async()
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn inspect_reads_a_moved_subagent() {
        let (lua, _chat) = inspect_lua(inspect_control(true), true);
        let (info, err) = inspect_call(&lua, CALL_ID_T).await;
        assert_eq!(err, None);
        let info = info.expect("inspect succeeds");
        assert_eq!(info.get::<String>("id").unwrap(), CALL_ID_T);
        assert_eq!(info.get::<String>("name").unwrap(), SUBAGENT_NAME);
        assert_eq!(info.get::<String>("activity").unwrap(), "idle");
        assert_eq!(info.get::<u64>("last_message_at").unwrap(), STAMP_MS / 1000);
        assert!(info.get::<u64>("idle_secs").unwrap() > 0);
        assert_eq!(
            info.get::<u64>("started_at").unwrap(),
            OLDER_STAMP_MS / 1000
        );
        assert!(info.get::<u64>("running_secs").unwrap() > 0);
        let pending: Table = info.get("pending").unwrap();
        assert_eq!(pending.raw_len(), 1);
        let call: Table = pending.get(1).unwrap();
        assert_eq!(call.get::<String>("id").unwrap(), PENDING_ID);
        assert_eq!(call.get::<String>("name").unwrap(), "bash");
        let input: Table = call.get("input").unwrap();
        assert_eq!(input.get::<String>("command").unwrap(), "bash");
        assert!(!info.contains_key("pending_truncated").unwrap());
        let waiting_on: Table = info.get("waiting_on").unwrap();
        assert_eq!(waiting_on.raw_len(), 0, "idle awaits nothing");
    }

    /// A subagent whose answer waits on its own moved calls names them, and
    /// only those in the same chat; a sibling in another chat is not named.
    #[tokio::test]
    async fn inspect_names_what_a_waiting_subagent_waits_on() {
        let control = inspect_control(true);
        control.set_activity(Activity::Waiting);
        let (lua, chat) = inspect_lua(control, true);
        let mailbox = SessionMailbox::open(chat).unwrap();
        let other = MakiId::generate();
        let _other_live = SessionMailbox::register(other);
        let _other_seed = _other_live.publish_seed(stub_seed(other));
        let registry = crate::background::BackgroundTasks::of(&lua);
        registry
            .register(call_entry(
                other,
                "toolu_foreign",
                "foreign",
                "bash",
                None,
                Some(mailbox),
                OLDER_STAMP_MS / 1000,
            ))
            .unwrap();
        let (info, err) = inspect_call(&lua, CALL_ID_T).await;
        assert_eq!(err, None);
        let info = info.expect("inspect succeeds");
        assert_eq!(info.get::<String>("activity").unwrap(), "waiting");
        let waiting: Table = info.get("waiting_on").unwrap();
        assert_eq!(waiting.raw_len(), 1);
        assert_eq!(waiting.get::<String>(1).unwrap(), PENDING_ID);
    }

    /// No unanswered calls: `pending` is still an (empty) array.
    #[tokio::test]
    async fn inspect_reports_no_pending_calls() {
        let control = Arc::new(SessionControl::default());
        let messages = vec![
            stamped(
                Role::Assistant,
                vec![use_block(ANSWERED_ID, "read")],
                Some(STAMP_MS),
            ),
            stamped(Role::User, vec![result_block(ANSWERED_ID)], None),
        ];
        control
            .transcript()
            .store(Arc::new(HistorySnapshot::new(messages)));
        let (lua, _chat) = inspect_lua(control, false);
        let (info, err) = inspect_call(&lua, CALL_ID_T).await;
        assert_eq!(err, None);
        let info = info.expect("inspect succeeds");
        let pending: Table = info.get("pending").unwrap();
        assert_eq!(pending.raw_len(), 0);
        assert!(!info.contains_key("pending_truncated").unwrap());
    }

    /// Past the cap only the newest calls are reported and flagged.
    #[tokio::test]
    async fn inspect_truncates_pending_to_the_newest_calls() {
        let control = Arc::new(SessionControl::default());
        let messages = (0..20)
            .map(|n| {
                stamped(
                    Role::Assistant,
                    vec![use_block(&format!("toolu_p{n}"), "bash")],
                    Some(STAMP_MS),
                )
            })
            .collect::<Vec<_>>();
        control
            .transcript()
            .store(Arc::new(HistorySnapshot::new(messages)));
        let (lua, _chat) = inspect_lua(control, false);
        let (info, err) = inspect_call(&lua, CALL_ID_T).await;
        assert_eq!(err, None);
        let info = info.expect("inspect succeeds");
        assert!(info.get::<bool>("pending_truncated").unwrap_or(false));
        let pending: Table = info.get("pending").unwrap();
        assert_eq!(pending.raw_len(), 16);
        let first: Table = pending.get(1).unwrap();
        assert_eq!(first.get::<String>("id").unwrap(), "toolu_p4");
    }

    /// Regression (r172): a pending call's `input` converted with the
    /// unbounded exact path, so one moved call carrying a multi-MB input
    /// copied it whole into the shared Lua heap — the size `inspect`'s
    /// 16-row cap was written to prevent. The bounded path caps it and
    /// flags the cut on the input table.
    #[tokio::test]
    async fn inspect_bounds_a_pending_call_huge_input() {
        let control = Arc::new(SessionControl::default());
        let huge = "x".repeat(4 * 1024 * 1024);
        let mut block = use_block(PENDING_ID, "bash");
        let ContentBlock::ToolUse { input, .. } = &mut block else {
            unreachable!()
        };
        *input = json!({ "command": huge });
        control
            .transcript()
            .store(Arc::new(HistorySnapshot::new(vec![stamped(
                Role::Assistant,
                vec![block],
                Some(STAMP_MS),
            )])));
        let (lua, _chat) = inspect_lua(control, false);
        let (info, err) = inspect_call(&lua, CALL_ID_T).await;
        assert_eq!(err, None);
        let info = info.expect("inspect succeeds");
        let pending: Table = info.get("pending").unwrap();
        let row: Table = pending.get(1).unwrap();
        let input: Table = row.get("input").unwrap();
        let command: String = input.get("command").unwrap();
        assert!(
            command.len() <= 256 * 1024,
            "unbounded input copied whole: {} bytes",
            command.len()
        );
        assert_eq!(input.get::<bool>("truncated").unwrap(), true);
    }

    #[tokio::test]
    async fn inspect_without_a_stamp_omits_idle_secs() {
        let (lua, _chat) = inspect_lua(inspect_control(false), false);
        let (info, err) = inspect_call(&lua, CALL_ID_T).await;
        assert_eq!(err, None);
        let info = info.expect("inspect succeeds");
        assert_eq!(info.get::<u64>("last_message_at").unwrap(), 0);
        assert!(!info.contains_key("idle_secs").unwrap());
    }

    #[tokio::test]
    async fn inspect_unknown_id_lists_the_running_subagents() {
        let (lua, _chat) = inspect_lua(inspect_control(true), true);
        let (info, err) = inspect_call(&lua, UNKNOWN_ID).await;
        assert!(info.is_none());
        let err = err.expect("an error");
        assert!(err.contains("no running background subagent"), "{err}");
        assert!(err.contains(CALL_ID_T), "{err}");
    }

    #[tokio::test]
    async fn inspect_refuses_another_runs_subagent() {
        let (lua, _chat) = inspect_lua(inspect_control(true), false);
        let stranger = SessionMailbox::register(MakiId::generate());
        let mut ctx = stub_ctx_with(&AgentMode::Build, None, Some(INSPECT_CALL_ID));
        ctx.mailbox = Some(stranger);
        let ctx = lua.create_userdata(LuaCtx::handler(&ctx)).unwrap();
        lua.globals().set("ctx", ctx).unwrap();
        let (info, err) = inspect_call(&lua, CALL_ID_T).await;
        assert!(info.is_none());
        let err = err.expect("an error");
        assert!(err.contains("no running background subagent"), "{err}");
        assert!(err.contains("none running"), "{err}");
    }

    /// Runs `plugins/task/picker.lua` against a fake `maki` that lists the main
    /// chat, then {task_ids} in spawn order and, when {with_job}, one shared
    /// job, and presses {keys}.
    fn picker_lua(
        stop_error: Option<&str>,
        keys: &[&str],
        task_ids: &[&str],
        with_job: bool,
    ) -> Lua {
        let lua = Lua::new();
        let globals = lua.globals();
        globals
            .set(
                "task_ids",
                lua.create_sequence_from(task_ids.iter().copied()).unwrap(),
            )
            .unwrap();
        globals.set("task_name", TASK_NAME).unwrap();
        globals.set("chat_session", CHAT_SESSION).unwrap();
        globals.set("stop_error", stop_error).unwrap();
        globals.set("with_job", with_job).unwrap();
        load_picker(
            &lua,
            keys,
            r#"
            local tasks = {{id = 'main', session = chat_session, name = 'chat', focused = true}}
            for _, id in ipairs(task_ids) do
                tasks[#tasks + 1] = {id = id, session = chat_session, name = task_name, status = 'working'}
            end
            local jobs = with_job and {{id = 7, command = 'cargo test', status = 'running'}} or {{}}
            list_calls = 0
            maki = {
                task = {
                    list = function() list_calls = list_calls + 1; return tasks end,
                    focus = function() return true end,
                    stop = function(id, opts)
                        stopped_id, stopped_session = id, opts.session
                        if stop_error then return nil, stop_error end
                        return true
                    end,
                },
                session = {current = function() return chat_session end},
                fn = {
                    joblist = function(_) return jobs end,
                    jobstop = function(id) stopped_job = id end,
                },
                ui = {
                    buf = function() return {set_lines = function() end} end,
                    open_win = function() return fake_win(picker_keys) end,
                    display_width = function(s) return #s end,
                    flash = function(s) flashed = s end,
                },
                api = {
                    create_autocmd = function() end,
                    register_command = function(opts) open_tasks = opts.handler end,
                },
                keymap = {set = function() end},
            }
        "#,
            &[(
                "picker_rows",
                include_str!("../../../plugins/task/picker_rows.lua"),
            )],
            include_str!("../../../plugins/task/picker.lua"),
        );
        lua
    }
}
