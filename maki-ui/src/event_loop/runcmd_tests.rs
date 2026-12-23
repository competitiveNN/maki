//! `maki.api.run_command` must run against the session named by its `session`
//! target, never silently against the focused tab.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use arc_swap::{ArcSwap, ArcSwapOption};
use maki_agent::session::Resumed;
use maki_agent::{HostPrompt, McpConfigErrors, McpSnapshotReader, ToolOutputLines, UiWaker};
use maki_agent::permissions::PermissionManager;
use maki_config::project::{self, TrustMode, TrustState};
use maki_config::{AgentConfig, ModelPolicy, PermissionsConfig, UiConfig};
use maki_lua::{
    EventHandle, HintReader, InputRulesReader, KeymapReader, LuaCommandReader, PluginPermissions,
    PluginReach, UiAction,
};
use maki_providers::models_cache::ModelList;
use maki_providers::provider::{from_model_fallback, Provider};
use maki_providers::Timeouts;
use maki_storage::id::{MakiId, SessionRef};
use maki_storage::StateDir;
use ratatui::layout::Rect;
use ratatui::{Terminal, TerminalOptions, Viewport};
use tempfile::TempDir;
use tokio::sync::mpsc::unbounded_channel;
use tokio::sync::{Notify, oneshot};
use tokio_util::task::{AbortOnDropHandle, TaskTracker};

use crate::agent::{AgentDeps, AgentHandles, ModelSlot};
use crate::agent::model_slots::ModelSlots;
use crate::app::tasks::TaskWatch;
use crate::components::model_picker::PickerMemory;
use crate::components::test_model;
use crate::event_loop::{
    EventLoop, Focus, InputMode, RunNotificationState, SessionRuntime, SessionStatus, SlotWaiters,
    SpawnCtx,
};
use crate::app::App;
use crate::input::InputReader;
use crate::storage_writer::StorageWriter;
use crate::{AppSession, OpenSession};

/// `/btw` without a question only flashes on the app it ran against, so the
/// flash is a per-tab signal of which tab acted.
const BTW_EMPTY: &str = "/btw";
const BTW_FLASH: &str = "Usage: /btw <question>";

fn trusted() -> PluginReach {
    PluginReach::new(PluginPermissions::trusted())
}

fn test_terminal() -> Terminal<ratatui::backend::CrosstermBackend<std::io::Stdout>> {
    Terminal::with_options(
        ratatui::backend::CrosstermBackend::new(std::io::stdout()),
        TerminalOptions {
            viewport: Viewport::Fixed(Rect::new(0, 0, 80, 24)),
        },
    )
    .expect("test terminal opens without a controlling terminal")
}

fn model_slot() -> Arc<ModelSlot> {
    let mut model = test_model();
    let provider: Arc<dyn Provider> =
        Arc::from(from_model_fallback(&mut model, Timeouts::default()));
    Arc::new(ModelSlot { model, provider })
}

/// Shared resources every tab is built with, mirroring what the loop owns.
struct Shared {
    dir: StateDir,
    writer: Arc<StorageWriter>,
    policy: Arc<ModelPolicy>,
    perms: Arc<PermissionManager>,
    available_models: Arc<ArcSwapOption<ModelList>>,
    picker_memory: Arc<PickerMemory>,
    lua_event_handle: EventHandle,
}

/// One tab, built the way the loop builds one: an app plus an agent handle and
/// a shell channel. Returns the runtime and the session id the tab owns.
fn tab(shared: &Shared, cwd: &str) -> (SessionRuntime, MakiId) {
    let slot = model_slot();
    let cell = Arc::new(ArcSwap::from(Arc::clone(&slot)));

    let session = AppSession::new("test-model", cwd);
    let id = session.id;
    let open = OpenSession::claimed(session, &shared.dir);
    let resumed = Resumed {
        id: SessionRef::from(id),
        history: vec![],
        context_size: 0,
        frame: None,
        session: None,
    };
    let deps = AgentDeps {
        mcp_handle: None,
        mcp_config_errors: McpConfigErrors::new(PathBuf::new()),
        timeouts: Timeouts::default(),
        model_policy: Arc::clone(&shared.policy),
        host_prompt: Arc::new(HostPrompt::new(None, None)),
    };
    let handles = AgentHandles::spawn(
        &cell,
        resumed,
        AgentConfig::default(),
        ToolOutputLines::default(),
        &shared.perms,
        shared.lua_event_handle.clone(),
        deps,
    );
    let mut app = App::new(
        &slot.model,
        open,
        shared.dir.clone(),
        Arc::clone(&shared.available_models),
        Arc::clone(&shared.picker_memory),
        McpSnapshotReader::empty(),
        McpConfigErrors::new(PathBuf::new()),
        LuaCommandReader::empty(),
        KeymapReader::empty(),
        HintReader::empty(),
        InputRulesReader::empty(),
        Arc::clone(&shared.writer),
        UiConfig::default(),
        100,
        Arc::new(shared.perms.fork()),
        Arc::from([]),
        shared.lua_event_handle.clone(),
    );
    handles.apply_to_app(&mut app);
    let (shell_tx, shell_rx) = unbounded_channel();
    let last_title = app.state.session.title.clone();
    (
        SessionRuntime {
            app,
            handles,
            shell_tx,
            shell_rx,
            last_status: SessionStatus::Idle,
            last_title,
            last_tasks: TaskWatch::default(),
            notifications: RunNotificationState::default(),
            slot: cell,
            base: slot,
        },
        id,
    )
}

/// Two tabs on one loop: slot 0 is focused, slot 1 is in the background.
fn build_two_tabs(
    terminal: &mut Terminal<ratatui::backend::CrosstermBackend<std::io::Stdout>>,
) -> (EventLoop<'_>, MakiId) {
    let tmp = TempDir::new().unwrap();
    let dir = StateDir::from_path(tmp.path().to_path_buf());
    let writer = Arc::new(StorageWriter::new(dir.clone(), unbounded_channel().0));
    let perms = Arc::new(PermissionManager::new(
        PermissionsConfig {
            yolo: false,
            ..Default::default()
        },
        PathBuf::from("/tmp/maki-runcmd-session-target-test"),
        project::resolve_noninteractive(
            Path::new("/tmp/maki-runcmd-session-target-test"),
            TrustMode::Session,
        )
        .project_config,
        Arc::default(),
    ));
    let policy = Arc::new(ModelPolicy::default());
    let available_models = Arc::new(ArcSwapOption::<ModelList>::empty());
    let picker_memory = Arc::new(PickerMemory::new(vec![], BTreeSet::new()));
    let lua_event_handle = EventHandle::disconnected_for_test();

    let shared = Shared {
        dir: dir.clone(),
        writer: Arc::clone(&writer),
        policy: Arc::clone(&policy),
        perms: Arc::clone(&perms),
        available_models,
        picker_memory,
        lua_event_handle: lua_event_handle.clone(),
    };
    let slots = ModelSlots::new(model_slot(), Arc::clone(&policy), Timeouts::default());
    let ctx = SpawnCtx {
        storage: dir,
        config: AgentConfig::default(),
        ui_config: UiConfig::default(),
        input_history_size: 100,
        permissions: perms,
        timeouts: Timeouts::default(),
        custom_commands: Arc::from([]),
        lua_command_reader: LuaCommandReader::empty(),
        keymap_reader: KeymapReader::empty(),
        hint_reader: HintReader::empty(),
        input_rules_reader: InputRulesReader::empty(),
        lua_event_handle,
        mcp_handle: None,
        mcp_config_errors: McpConfigErrors::new(PathBuf::new()),
        available_models: Arc::new(ArcSwapOption::<ModelList>::empty()),
        picker_memory: Arc::clone(&shared.picker_memory),
        storage_writer: writer,
        model_policy: policy,
        trust: TrustState::Inert,
        host_prompt: Arc::new(HostPrompt::new(None, None)),
    };
    let (focused_rt, _) = tab(&shared, "/tmp/maki-runcmd-focused");
    let (bg_rt, bg_id) = tab(&shared, "/tmp/maki-runcmd-background");
    let (warn_tx, warn_rx) = unbounded_channel::<String>();
    let (_, ui_action_rx) = unbounded_channel::<UiAction>();
    let models_fetched = Arc::new(Notify::new());
    (
        EventLoop {
            terminal,
            sessions: vec![focused_rt, bg_rt],
            focused: 0,
            last_focus: None,
            last_mode: InputMode::Insert,
            focus: Focus::default(),
            notifier: None,
            program_status: None,
            ctx,
            slots,
            input: InputReader::headless(),
            warn_rx,
            warn_tx,
            models_fetched,
            ui_action_rx,
            ui_waker: UiWaker::default(),
            pack: None,
            opening: None,
            queued_focus: Default::default(),
            waiting: SlotWaiters::default(),
            stored_writes: TaskTracker::new(),
            cwd_lost: false,
            last_cwd_check: None,
            _model_fetch_task: AbortOnDropHandle::new(tokio::spawn(async {})),
        },
        bg_id,
    )
}

#[tokio::test]
async fn run_command_runs_on_named_background_session() {
    let mut terminal = test_terminal();
    let (mut el, bg_id) = build_two_tabs(&mut terminal);

    let (reply_tx, reply_rx) = oneshot::channel::<Result<(), String>>();
    el.handle_ui_action(UiAction::RunCommand {
        cmdline: BTW_EMPTY.to_string(),
        depth: 0,
        caller: trusted(),
        session: Some(bg_id.to_string()),
        reply_tx,
    });
    let result = reply_rx.await.expect("the UI answers run_command");
    assert!(result.is_ok());

    assert_eq!(el.sessions[el.focused].app.status_bar.flash_text(), None);
    assert_eq!(
        el.sessions
            .iter()
            .position(|rt| rt.id() == bg_id)
            .map(|idx| el.sessions[idx].app.status_bar.flash_text()),
        Some(Some(BTW_FLASH))
    );
}

#[tokio::test]
async fn run_command_without_session_runs_on_focused_session() {
    let mut terminal = test_terminal();
    let (mut el, bg_id) = build_two_tabs(&mut terminal);

    let (reply_tx, reply_rx) = oneshot::channel::<Result<(), String>>();
    el.handle_ui_action(UiAction::RunCommand {
        cmdline: BTW_EMPTY.to_string(),
        depth: 0,
        caller: trusted(),
        session: None,
        reply_tx,
    });
    let result = reply_rx.await.expect("the UI answers run_command");
    assert!(result.is_ok());

    assert_eq!(el.sessions[el.focused].app.status_bar.flash_text(), Some(BTW_FLASH));
    let bg_idx = el
        .sessions
        .iter()
        .position(|rt| rt.id() == bg_id)
        .expect("background tab exists");
    assert_ne!(bg_idx, el.focused);
    assert_eq!(el.sessions[bg_idx].app.status_bar.flash_text(), None);
}

#[tokio::test]
async fn run_command_unknown_session_errors_and_runs_nowhere() {
    let mut terminal = test_terminal();
    let (mut el, _) = build_two_tabs(&mut terminal);
    let ghost = MakiId::generate().to_string();

    let (reply_tx, reply_rx) = oneshot::channel::<Result<(), String>>();
    el.handle_ui_action(UiAction::RunCommand {
        cmdline: BTW_EMPTY.to_string(),
        depth: 0,
        caller: trusted(),
        session: Some(ghost),
        reply_tx,
    });
    let err = reply_rx
        .await
        .expect("the UI answers run_command")
        .unwrap_err();
    assert_eq!(err, super::NOT_LIVE_ERR);

    assert_eq!(el.sessions[el.focused].app.status_bar.flash_text(), None);
    let other = 1 - el.focused;
    assert_eq!(el.sessions[other].app.status_bar.flash_text(), None);
}
