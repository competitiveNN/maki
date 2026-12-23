//! `maki.model.set` must land on the session its `session` target names, never
//! silently on the focused tab: the goal plugin moves a background judge
//! session's model while the user keeps working in another one.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use arc_swap::{ArcSwap, ArcSwapOption};
use maki_agent::permissions::PermissionManager;
use maki_agent::session::Resumed;
use maki_agent::{HostPrompt, McpConfigErrors, McpSnapshotReader, ToolOutputLines, UiWaker};
use maki_config::project::{self, TrustMode, TrustState};
use maki_config::{AgentConfig, ModelPolicy, PermissionsConfig, UiConfig};
use maki_lua::{
    EventHandle, HintReader, InputRulesReader, KeymapReader, LuaCommandReader, ModelRequest,
    UiAction, UiReply,
};
use maki_providers::models_cache::ModelList;
use maki_providers::provider::{Provider, from_model, from_model_fallback};
use maki_providers::{Model, Timeouts};
use maki_storage::StateDir;
use maki_storage::id::{MakiId, SessionRef};
use ratatui::layout::Rect;
use ratatui::{Terminal, TerminalOptions, Viewport};
use tempfile::TempDir;
use tokio::sync::Notify;
use tokio::sync::mpsc::unbounded_channel;
use tokio::sync::oneshot;
use tokio_util::task::{AbortOnDropHandle, TaskTracker};

use crate::agent::model_slots::tests::{OTHER_SPEC, STARTUP_SPEC, slots};
use crate::agent::{AgentDeps, AgentHandles, ModelSlot};
use crate::app::App;
use crate::app::tasks::TaskWatch;
use crate::components::model_picker::PickerMemory;
use crate::components::test_model;
use crate::event_loop::{
    EventLoop, Focus, InputMode, RunNotificationState, SessionRuntime, SessionStatus, SlotWaiters,
    SpawnCtx,
};
use crate::input::InputReader;
use crate::storage_writer::StorageWriter;
use crate::{AppSession, OpenSession};

fn test_terminal() -> Terminal<ratatui::backend::CrosstermBackend<std::io::Stdout>> {
    Terminal::with_options(
        ratatui::backend::CrosstermBackend::new(std::io::stdout()),
        TerminalOptions {
            viewport: Viewport::Fixed(Rect::new(0, 0, 80, 24)),
        },
    )
    .expect("test terminal opens without a controlling terminal")
}

/// The spec the focused tab starts on, distinct from the background tab's, so
/// whose model the answer reports is visible.
fn focused_spec() -> String {
    test_model().spec()
}

fn spec_slot(spec: &str) -> Arc<ModelSlot> {
    let mut model = Model::from_spec(spec).expect("the spec parses");
    let provider: Arc<dyn Provider> =
        Arc::from(from_model(&mut model, Timeouts::default()).expect("the provider builds"));
    Arc::new(ModelSlot { model, provider })
}

fn startup_slot() -> Arc<ModelSlot> {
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
fn tab(shared: &Shared, cwd: &str, slot: Arc<ModelSlot>) -> (SessionRuntime, MakiId) {
    let cell = Arc::new(ArcSwap::from(Arc::clone(&slot)));

    let session = AppSession::new(&slot.model.spec(), cwd);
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

/// Two tabs on one loop: slot 0 is focused on `focused_spec()`, slot 1 is in
/// the background on `OTHER_SPEC`. The picked spec is already built, so a pick
/// settles the moment it is made.
fn build_two_tabs(
    terminal: &mut Terminal<ratatui::backend::CrosstermBackend<std::io::Stdout>>,
) -> (EventLoop<'_>, MakiId, String, String) {
    let tmp = TempDir::new().unwrap();
    let dir = StateDir::from_path(tmp.path().to_path_buf());
    let writer = Arc::new(StorageWriter::new(dir.clone(), unbounded_channel().0));
    let perms = Arc::new(PermissionManager::new(
        PermissionsConfig {
            yolo: false,
            ..Default::default()
        },
        PathBuf::from("/tmp/maki-model-set-session-target-test"),
        project::resolve_noninteractive(
            Path::new("/tmp/maki-model-set-session-target-test"),
            TrustMode::Session,
        )
        .project_config,
        Arc::default(),
    ));
    let policy = Arc::new(ModelPolicy::default());
    let picker_memory = Arc::new(PickerMemory::new(vec![], BTreeSet::new()));
    let lua_event_handle = EventHandle::disconnected_for_test();

    let shared = Shared {
        dir: dir.clone(),
        writer: Arc::clone(&writer),
        policy: Arc::clone(&policy),
        perms: Arc::clone(&perms),
        available_models: Arc::new(ArcSwapOption::<ModelList>::empty()),
        picker_memory: Arc::clone(&picker_memory),
        lua_event_handle: lua_event_handle.clone(),
    };
    let focused = focused_spec();
    let (focused_rt, _) = tab(&shared, "/tmp/maki-model-set-focused", startup_slot());
    let (bg_rt, bg_id) = tab(
        &shared,
        "/tmp/maki-model-set-background",
        spec_slot(OTHER_SPEC),
    );
    let (warn_tx, warn_rx) = unbounded_channel::<String>();
    let (_, ui_action_rx) = unbounded_channel::<UiAction>();
    let models_fetched = Arc::new(Notify::new());
    let slots = slots(ModelPolicy::default());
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
            ctx: SpawnCtx {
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
                picker_memory,
                storage_writer: writer,
                model_policy: policy,
                trust: TrustState::Inert,
                host_prompt: Arc::new(HostPrompt::new(None, None)),
            },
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
        focused,
        OTHER_SPEC.to_owned(),
    )
}

fn set_model(el: &mut EventLoop<'_>, session: Option<String>) -> oneshot::Receiver<UiReply> {
    let req = ModelRequest::Set {
        spec: Some(STARTUP_SPEC.to_owned()),
        thinking: None,
        fast: None,
        context_window: None,
        session,
    };
    let (reply_tx, reply_rx) = oneshot::channel();
    el.handle_ui_action(UiAction::Model { req, reply_tx });
    reply_rx
}

fn bg_index(el: &EventLoop<'_>, bg_id: &MakiId) -> usize {
    let idx = el
        .sessions
        .iter()
        .position(|rt| rt.id() == *bg_id)
        .expect("the background tab is live");
    assert_ne!(idx, el.focused);
    idx
}

#[tokio::test]
async fn model_set_lands_on_the_named_background_session() {
    let mut terminal = test_terminal();
    let (mut el, bg_id, focused, _) = build_two_tabs(&mut terminal);
    let reply_rx = set_model(&mut el, Some(bg_id.to_string()));

    let state = reply_rx
        .await
        .expect("the UI answers model.set")
        .expect("the pick lands");
    assert_eq!(state["spec"], STARTUP_SPEC);

    let bg = bg_index(&el, &bg_id);
    assert_eq!(el.sessions[bg].app.state.model.spec(), STARTUP_SPEC);
    assert_eq!(el.sessions[el.focused].app.state.model.spec(), focused);
}

#[tokio::test]
async fn model_set_without_session_lands_on_the_focused_session() {
    let mut terminal = test_terminal();
    let (mut el, bg_id, _focused, background) = build_two_tabs(&mut terminal);
    let reply_rx = set_model(&mut el, None);

    let state = reply_rx
        .await
        .expect("the UI answers model.set")
        .expect("the pick lands");
    assert_eq!(state["spec"], STARTUP_SPEC);

    assert_eq!(el.sessions[el.focused].app.state.model.spec(), STARTUP_SPEC);
    let bg = bg_index(&el, &bg_id);
    assert_eq!(el.sessions[bg].app.state.model.spec(), background);
}

#[tokio::test]
async fn model_set_unknown_session_errors_and_changes_nothing() {
    let mut terminal = test_terminal();
    let (mut el, bg_id, focused, background) = build_two_tabs(&mut terminal);
    let ghost = MakiId::generate().to_string();
    let reply_rx = set_model(&mut el, Some(ghost));

    let err = reply_rx
        .await
        .expect("the UI answers model.set")
        .unwrap_err();
    assert_eq!(err, super::NOT_LIVE_ERR);

    assert_eq!(el.sessions[el.focused].app.state.model.spec(), focused);
    let bg = bg_index(&el, &bg_id);
    assert_eq!(el.sessions[bg].app.state.model.spec(), background);
}

/// Settings alone, no spec: the answer is the named session's model state, so
/// it reports that session's model rather than the focused one's.
#[tokio::test]
async fn model_settings_alone_land_on_the_named_session() {
    let mut terminal = test_terminal();
    let (mut el, bg_id, focused, background) = build_two_tabs(&mut terminal);

    let req = ModelRequest::Set {
        spec: None,
        thinking: None,
        fast: Some(false),
        context_window: None,
        session: Some(bg_id.to_string()),
    };
    let (reply_tx, reply_rx) = oneshot::channel();
    el.handle_ui_action(UiAction::Model { req, reply_tx });
    let state = reply_rx
        .await
        .expect("the UI answers model.set")
        .expect("settings apply");
    assert_eq!(state["spec"], background);

    let ghost = MakiId::generate().to_string();
    let (reply_tx, reply_rx) = oneshot::channel();
    el.handle_ui_action(UiAction::Model {
        req: ModelRequest::Set {
            spec: None,
            thinking: None,
            fast: None,
            context_window: None,
            session: Some(ghost),
        },
        reply_tx,
    });
    assert_eq!(
        reply_rx
            .await
            .expect("the UI answers model.set")
            .unwrap_err(),
        super::NOT_LIVE_ERR
    );

    let bg = bg_index(&el, &bg_id);
    assert_eq!(el.sessions[bg].app.state.model.spec(), background);
    assert_eq!(el.sessions[el.focused].app.state.model.spec(), focused);
}
