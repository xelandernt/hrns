mod agents_actions;
mod agents_profiles;
mod agents_view;
mod btw;
mod commands;
mod completion;
mod events;
#[cfg(not(target_family = "wasm"))]
mod file_completion;
mod input;
mod mcp_view;
mod picker;
mod plan;
mod providers;
mod queue;
mod render;
mod sessions;
mod shell;
mod status_words;
mod subagent_sessions;
#[cfg(not(target_family = "wasm"))]
mod transcript_pointer;

#[cfg(not(target_family = "wasm"))]
pub(crate) use render::{draw_choice_list, draw_modal_frame};

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};

use agent_client_protocol::v1::schema::{AuthMethod, SessionConfigOption};
use futures::channel::{mpsc, oneshot};
use ratatui::layout::Rect;

use self::plan::{PlanPanel, PlanState};
use crate::acp::{
    Action, AgentCommand, AuthChoice, Browse, ClientIoMode, ConnectTarget, ExecutionState,
    PermissionRequest, PlanUpdateEvent, ProfileId, SessionTarget, TerminalAuthRequest,
};
use crate::attachments::{Attachment, ShellResult};
use crate::composer::Composer;
use crate::elicitation::{ElicitationReply, ElicitationState};
#[cfg(not(target_family = "wasm"))]
use crate::mcp_types::AuthAction;
use crate::mcp_types::{ConsentDecision, Health};
use crate::preferences::{ApprovalKey, ApprovalMode, DetailsMode, Preferences};
use crate::skills::Skill;
use crate::subagents::SubAgent;
use crate::theme::{self, Palette};
use crate::transcript::Transcript;

use completion::{command_spans, is_local_command, queued_tail_offset, slash_command};
use queue::{PendingPrompt, QueuedCommandOutcome, QueuedEntry};

#[derive(Clone, Copy)]
pub enum CopyTarget {
    Command,
    Btw(u64),
}

pub enum CopyOutcome {
    #[cfg(any(windows, target_os = "macos", target_family = "wasm"))]
    Copied,
    #[cfg(not(target_family = "wasm"))]
    Sent,
}

pub enum LocalEffect {
    Copy {
        text: String,
        target: CopyTarget,
    },
    OpenUrl(String),
    TerminalAuth {
        request: TerminalAuthRequest,
        respond: Option<oneshot::Sender<AuthChoice>>,
    },
    Export {
        path: Option<String>,
        default_name: String,
        content: String,
    },
    Attach(String),
    /// Collect the local working-tree diff; the answer arrives as `Event::Diff`.
    #[cfg_attr(target_family = "wasm", allow(dead_code))]
    Diff {
        request: u64,
        session: Option<String>,
        workspace: PathBuf,
    },
    /// Run a user's shell command in `workspace`; progress arrives as `Event::Shell`.
    #[cfg_attr(target_family = "wasm", allow(dead_code))]
    RunShell {
        id: u64,
        command: String,
        workspace: PathBuf,
    },
    #[cfg_attr(target_family = "wasm", allow(dead_code))]
    StopShell(u64),
    Reconnect,
    Switch(SessionTarget),
    /// `request` identifies the change; see `App::connection_resolved`.
    Connect {
        request: u64,
        target: ConnectTarget,
    },
    /// Move the chat connection to a profile and open `target` there.
    #[cfg_attr(target_family = "wasm", allow(dead_code))]
    OpenProfile {
        request: u64,
        profile: ProfileId,
        target: SessionTarget,
    },
    /// Read the saved profile names; the answer arrives through `App::profiles_loaded`.
    LoadProfiles,
    #[cfg_attr(target_family = "wasm", allow(dead_code))]
    Browse(Browse),
    SavePreferences(Preferences),
    #[cfg(not(target_family = "wasm"))]
    SaveCodeModeDefault {
        enabled: bool,
        applies_next_turn: bool,
    },
    /// Record the session a remote connection resumes on its next launch.
    #[cfg(not(target_family = "wasm"))]
    RememberSession {
        profile: ProfileId,
        session: String,
        cwd: PathBuf,
    },
}

#[derive(Clone)]
pub struct Startup {
    pub client_io: ClientIoMode,
    pub theme: Option<String>,
    #[cfg(not(target_family = "wasm"))]
    pub code_mode_default: Option<bool>,
    /// The profile tab the startup connection belongs to.
    pub profile: ProfileId,
}

impl Default for Startup {
    fn default() -> Self {
        Self {
            client_io: ClientIoMode::Off,
            theme: None,
            #[cfg(not(target_family = "wasm"))]
            code_mode_default: None,
            profile: ProfileId::AdHoc(String::new()),
        }
    }
}

#[derive(Clone, Copy)]
pub enum Key {
    Text(char),
    Enter,
    Newline,
    Backspace,
    Delete,
    Left,
    EditQueuedPrompt,
    Right,
    Home,
    End,
    HistoryUp,
    HistoryDown,
    ScrollUp,
    ScrollDown,
    TranscriptScrollUp,
    TranscriptScrollDown,
    LatestOutput,
    Tab,
    BackTab,
    ToggleTools,
    ToggleSidebar,
    CancelSubagent,
    #[cfg_attr(target_family = "wasm", allow(dead_code))]
    ClearLine,
    Agents,
    NewSession,
    RenameSession,
    Reconnect,
    Escape,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SuggestionKind {
    LocalCommand,
    AgentCommand,
    Skill,
    SubAgent,
    #[cfg_attr(target_family = "wasm", allow(dead_code))]
    File,
}

struct Suggestion {
    insert: String,
    description: String,
    kind: SuggestionKind,
}

fn path_match_rank(path: &str, query: &str) -> Option<u8> {
    let name = path.rsplit('/').next()?;
    if path == query || name == query {
        return Some(0);
    }
    if name.starts_with(query) {
        return Some(1);
    }
    if path.contains(query) {
        return Some(2);
    }
    let mut path = path.chars();
    query
        .chars()
        .all(|ch| path.any(|candidate| candidate == ch))
        .then_some(3)
}

fn session_workspace_path(workspace: &Path, path: &str, remote: bool) -> PathBuf {
    if remote {
        PathBuf::from(path)
    } else {
        workspace.join(path)
    }
}

struct Completion {
    items: Vec<Suggestion>,
    selected: usize,
    replace_from: usize,
    file: Option<FileCompletion>,
}

struct FileCompletion {
    #[cfg(not(target_family = "wasm"))]
    range: std::ops::Range<usize>,
    status: Option<&'static str>,
}

#[derive(Clone, Copy, Debug)]
struct ScrollBar {
    area: Rect,
    /// The thumb's length in cells.
    thumb: u16,
    /// The furthest the view can scroll, in rows.
    max_top: usize,
}

#[derive(Clone, Copy)]
enum ScrollDrag {
    Transcript(u16),
    Plan(u16),
    PlanResize {
        frame_width: u16,
        initial_width: u16,
    },
}

pub struct PendingElicitation {
    pub session_scoped: bool,
    pub session_label: Option<String>,
    pub state: ElicitationState,
    pub respond: Option<oneshot::Sender<ElicitationReply>>,
}

struct PendingApproval {
    request: PermissionRequest,
    session_label: Option<String>,
    selected: usize,
    detail_scroll: usize,
    script_scroll: Option<usize>,
    script_focused: bool,
    detail_height: usize,
    script_height: usize,
    preview_cache: Option<ApprovalPreviewCache>,
    script_cache: Option<ApprovalPreviewCache>,
}

struct ApprovalPreviewCache {
    width: usize,
    is_light: bool,
    lines: Vec<ratatui::text::Line<'static>>,
    call_row: usize,
}

impl PendingApproval {
    fn preview_lines(
        &mut self,
        width: usize,
        palette: &crate::theme::Palette,
    ) -> &[ratatui::text::Line<'static>] {
        let width = width.max(1);
        let stale = self
            .preview_cache
            .as_ref()
            .is_none_or(|cache| cache.width != width || cache.is_light != palette.is_light);
        if stale {
            let lines = crate::app::render::approval_preview_lines(&self.request, width, palette);
            self.preview_cache = Some(ApprovalPreviewCache {
                width,
                is_light: palette.is_light,
                lines,
                call_row: 0,
            });
        }
        self.preview_cache
            .as_ref()
            .map_or(&[], |cache| cache.lines.as_slice())
    }
}

#[derive(Default)]
struct SessionInput {
    draft: Composer,
    queue: VecDeque<QueuedEntry>,
    attachments: Vec<Attachment>,
    shell_context: Vec<ShellResult>,
}

pub struct PendingMcpConsent {
    pub name: String,
    pub transport: String,
    pub target: String,
    pub respond: oneshot::Sender<ConsentDecision>,
    selected: usize,
}

pub(super) const DIFF_READING_STATUS: &str = "Reading working tree changes…";

const MCP_CONSENT_CHOICES: [(&str, ConsentDecision); 4] = [
    ("Allow once", ConsentDecision::Once),
    ("Allow for this connection", ConsentDecision::Session),
    ("Always allow", ConsentDecision::Always),
    ("Deny", ConsentDecision::Deny),
];

const COMMANDS: &[(&str, &str)] = &[
    ("/help", "List commands"),
    ("/agents", "Open the Agents view"),
    ("/sessions", "Open the Agents view"),
    ("/new", "Start a new session"),
    ("/fork", "Fork the current session"),
    ("/load", "Load a session by id"),
    ("/rename", "Rename the current session"),
    ("/close", "Close a session"),
    ("/delete", "Delete the current or a saved session"),
    ("/models", "Search and select a model"),
    ("/model", "Select a model"),
    ("/effort", "Select reasoning effort"),
    ("/providers", "Browse providers"),
    ("/login", "Authenticate with the agent or a provider"),
    ("/provider", "Add, edit or remove a provider"),
    ("/permissions", "Show or set the approval mode"),
    ("/code-mode", "Configure Code Mode for this or all sessions"),
    ("/yolo", "Auto-approve tools and collapse agent actions"),
    ("/details", "Choose how much agent activity to show"),
    ("/settings", "Show or set terminal settings"),
    ("/theme", "Show or select a theme"),
    ("/mcp", "Show MCP server health"),
    ("/plan", "Show or close the current plan"),
    ("/find", "Find transcript text"),
    ("/previous", "Select the previous prompt"),
    ("/next", "Select the next prompt"),
    ("/copy", "Copy the latest reply"),
    ("/export", "Export the conversation as Markdown"),
    ("/diff", "Show working tree changes"),
    ("/shells", "List background shell commands"),
    ("/connect", "Connect to an ACP endpoint"),
    ("/reconnect", "Reconnect the transport"),
    ("/queue", "Queue a follow-up message or command"),
    ("/edit-queue", "Edit the last queued item"),
    ("/clear-queue", "Clear the local queue"),
    ("/attach", "Stage a file"),
    ("/detach", "Remove a staged file"),
    ("/skills", "Browse and insert skills"),
    (
        "/subagents",
        "Browse subagent roles or inspect child sessions",
    ),
    ("/subagent", "Inspect a subagent child session"),
    ("/sidebar", "Toggle the activity sidebar"),
    ("/thoughts", "Show or collapse reasoning"),
    ("/agent", "Run an advertised agent command"),
];

const DETAILS_CHOICES: [(&str, &str); 6] = [
    ("on", "On for this session"),
    ("less", "Less for this session"),
    ("off", "Off for this session"),
    ("always-on", "Always on"),
    ("always-less", "Always less"),
    ("always-off", "Always off"),
];

const CODE_MODE_CHOICES: [(&str, &str); 4] = [
    ("on", "On for this session"),
    ("off", "Off for this session"),
    ("always-on", "Always on"),
    ("always-off", "Always off"),
];

#[derive(Clone, Copy)]
struct PendingCodeMode {
    enabled: bool,
    save: bool,
}

#[derive(Clone, Copy, Default)]
struct AgentFeatures {
    attachments: bool,
    load: bool,
    fork: bool,
    close: bool,
    delete: bool,
    title: bool,
    prompt_echo: bool,
    managed_sessions: bool,
    provider_editor: bool,
    provider_routing: bool,
    terminal_auth: bool,
}

#[derive(Default)]
struct ViewportState {
    area: Rect,
    scroll_bar: Option<ScrollBar>,
    scroll_drag: Option<ScrollDrag>,
    bar_hover: bool,
    follow_area: Option<Rect>,
    follow_hover: bool,
    follow_pressed: bool,
}

impl ViewportState {
    fn clear_geometry(&mut self) {
        self.area = Rect::default();
        self.scroll_bar = None;
        self.scroll_drag = None;
        self.follow_area = None;
        self.follow_pressed = false;
    }
}

#[derive(Default)]
struct UsageState {
    context: Option<(u64, u64)>,
    cost: Option<String>,
    last_tokens: Option<u64>,
}

impl UsageState {
    fn clear(&mut self) {
        self.context = None;
        self.cost = None;
        self.last_tokens = None;
    }
}

#[derive(Clone, Copy, Debug)]
struct CursorState {
    anchor: crate::acp::CursorAnchorKind,
    forkable: bool,
}

/// A prepared connection change on its way to a ready session. Prompts queue until it ends.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ConnectionChange {
    /// Sent to the connection worker, which has not switched yet.
    Applying,
    /// The worker switched and is opening the new session.
    Connecting,
}

pub struct App {
    destination: String,
    workspace: Option<PathBuf>,
    remote: bool,
    session: Option<String>,
    session_title: Option<String>,
    mode: Option<String>,
    status: &'static str,
    /// Shown in place of "Streaming"; picked anew for each turn.
    streaming_word: &'static str,
    command_status: Option<String>,
    ready: bool,
    turns: usize,
    next_prompt_id: u64,
    next_diff_request: u64,
    pending_diff_request: Option<u64>,
    execution: Option<ExecutionState>,
    pending_prompts: VecDeque<PendingPrompt>,
    queue: VecDeque<QueuedEntry>,
    attachments: Vec<Attachment>,
    attachment_reads: usize,
    shell: shell::ShellState,
    /// Shell results the agent has not seen yet; they go out with the next message.
    shell_context: Vec<ShellResult>,
    features: AgentFeatures,
    session_inputs: HashMap<String, SessionInput>,
    session_details: HashMap<String, DetailsMode>,
    auth_methods: Vec<AuthMethod>,
    loaded: bool,
    /// The current session produced a user turn, so quitting keeps it.
    prompted: bool,
    preparing_switch: bool,
    forking: bool,
    fork_trim_entries: Option<usize>,
    committed_entries: usize,
    cursors: HashMap<String, CursorState>,
    last_turn_cursor: Option<String>,
    ending_current_session: bool,
    approval_scope: Option<String>,
    draft: Composer,
    transcript: Transcript,
    viewport: ViewportState,
    #[cfg(not(target_family = "wasm"))]
    transcript_pointer: transcript_pointer::TranscriptPointer,
    approvals: VecDeque<PendingApproval>,
    elicitations: VecDeque<PendingElicitation>,
    mcp_consent: VecDeque<PendingMcpConsent>,
    mcp_grants: HashSet<String>,
    mcp_health: Vec<Health>,
    #[cfg(not(target_family = "wasm"))]
    mcp_authentication: Option<(String, AuthAction)>,
    local_effects: VecDeque<LocalEffect>,
    options: Vec<SessionConfigOption>,
    commands: Vec<AgentCommand>,
    skills: Vec<Skill>,
    subagents: Vec<SubAgent>,
    child_sessions: subagent_sessions::SubagentSessions,
    completion: Option<Completion>,
    #[cfg(not(target_family = "wasm"))]
    file_search: file_completion::Search,
    plans: PlanState,
    replay_plans: Vec<PlanUpdateEvent>,
    plan_panel: PlanPanel,
    usage: UsageState,
    providers: Option<providers::Dialog>,
    selected_provider: Option<providers::Selected>,
    model_change_pending: bool,
    pending_code_modes: VecDeque<PendingCodeMode>,
    #[cfg(not(target_family = "wasm"))]
    saving_code_mode_defaults: usize,
    #[cfg(not(target_family = "wasm"))]
    code_mode_default: Option<bool>,
    session_code_mode_override: HashSet<String>,
    open_agents_after_delete: Option<String>,
    picker: Option<picker::Picker>,
    btw: Option<btw::BtwModal>,
    btw_request: u64,
    session_request: u64,
    /// The profile the chat connection belongs to.
    profile: ProfileId,
    /// Saved profile names, as last read from the configuration document.
    saved_profiles: Vec<String>,
    browse_generation: u64,
    connection_request: u64,
    /// The connection change still being prepared; only the latest one may happen.
    pending_connection: Option<u64>,
    /// How far a prepared connection change has got, until its session is ready.
    switching: Option<ConnectionChange>,
    /// The Agents view's open browsing connection, if any.
    browsing: Option<u64>,
    /// The session last recorded for the next launch, so it is recorded once. It is also the
    /// session known to be reopenable after its connection drops.
    #[cfg(not(target_family = "wasm"))]
    remembered_session: Option<String>,
    preferences: Preferences,
    theme: String,
    approval_mode: ApprovalMode,
    approval_preference: Option<ApprovalKey>,
    client_io: ClientIoMode,
    activity: VecDeque<String>,
    actions: mpsc::UnboundedSender<Action>,
}

impl App {
    pub fn new(
        destination: String,
        actions: mpsc::UnboundedSender<Action>,
        preferences: Preferences,
        startup: Startup,
    ) -> Self {
        let mut transcript = Transcript::new();
        transcript.show_thoughts(preferences.show_thoughts);
        transcript.set_details_mode(preferences.details);
        let theme = startup
            .theme
            .filter(|name| theme::NAMES.contains(&name.as_str()))
            .or_else(|| {
                preferences
                    .theme
                    .clone()
                    .filter(|name| theme::NAMES.contains(&name.as_str()))
            })
            .unwrap_or_else(|| theme::DEFAULT.into());
        Self {
            destination,
            workspace: None,
            remote: false,
            session: None,
            session_title: None,
            mode: None,
            status: "Connecting",
            streaming_word: status_words::pick(""),
            command_status: None,
            ready: false,
            turns: 0,
            next_prompt_id: 1,
            next_diff_request: 0,
            pending_diff_request: None,
            execution: None,
            pending_prompts: VecDeque::new(),
            queue: VecDeque::new(),
            attachments: Vec::new(),
            attachment_reads: 0,
            shell: shell::ShellState::default(),
            shell_context: Vec::new(),
            features: AgentFeatures::default(),
            session_inputs: HashMap::new(),
            session_details: HashMap::new(),
            auth_methods: Vec::new(),
            loaded: false,
            prompted: false,
            preparing_switch: false,
            forking: false,
            fork_trim_entries: None,
            committed_entries: 0,
            cursors: HashMap::new(),
            last_turn_cursor: None,
            ending_current_session: false,
            approval_scope: None,
            draft: Composer::default(),
            transcript,
            viewport: ViewportState::default(),
            #[cfg(not(target_family = "wasm"))]
            transcript_pointer: transcript_pointer::TranscriptPointer::default(),
            approvals: VecDeque::new(),
            elicitations: VecDeque::new(),
            mcp_consent: VecDeque::new(),
            mcp_grants: HashSet::new(),
            mcp_health: Vec::new(),
            #[cfg(not(target_family = "wasm"))]
            mcp_authentication: None,
            local_effects: VecDeque::new(),
            options: Vec::new(),
            commands: Vec::new(),
            skills: Vec::new(),
            subagents: Vec::new(),
            child_sessions: subagent_sessions::SubagentSessions::default(),
            completion: None,
            #[cfg(not(target_family = "wasm"))]
            file_search: file_completion::Search::default(),
            plans: PlanState::default(),
            replay_plans: Vec::new(),
            plan_panel: PlanPanel::default(),
            usage: UsageState::default(),
            providers: None,
            selected_provider: None,
            model_change_pending: false,
            pending_code_modes: VecDeque::new(),
            #[cfg(not(target_family = "wasm"))]
            saving_code_mode_defaults: 0,
            #[cfg(not(target_family = "wasm"))]
            code_mode_default: startup.code_mode_default,
            session_code_mode_override: HashSet::new(),
            open_agents_after_delete: None,
            picker: None,
            btw: None,
            btw_request: 0,
            session_request: 0,
            profile: startup.profile,
            saved_profiles: Vec::new(),
            browse_generation: 0,
            connection_request: 0,
            pending_connection: None,
            switching: None,
            browsing: None,
            #[cfg(not(target_family = "wasm"))]
            remembered_session: None,
            preferences,
            theme,
            approval_mode: ApprovalMode::Ask,
            approval_preference: None,
            client_io: startup.client_io,
            activity: VecDeque::new(),
            actions,
        }
    }

    pub(super) fn has_modal_elicitation(&self) -> bool {
        self.elicitations
            .front()
            .is_some_and(|pending| !pending.session_scoped)
    }

    pub(super) fn has_docked_elicitation(&self) -> bool {
        self.elicitations
            .front()
            .is_some_and(|pending| pending.session_scoped)
    }

    pub fn copy_finished(&mut self, target: CopyTarget, result: Result<CopyOutcome, String>) {
        match target {
            CopyTarget::Btw(request_id) => {
                if let Some(modal) = &mut self.btw
                    && modal.request_id == request_id
                {
                    modal.copy_result = Some(result);
                }
            }
            CopyTarget::Command => match result {
                #[cfg(any(windows, target_os = "macos", target_family = "wasm"))]
                Ok(CopyOutcome::Copied) => self.command_status = Some("Copied".into()),
                #[cfg(not(target_family = "wasm"))]
                Ok(CopyOutcome::Sent) => {
                    self.command_status = Some("Sent to terminal · try pasting".into());
                }
                Err(error) => self.transcript.push(
                    crate::transcript::Role::Error,
                    format!("Could not copy to the clipboard: {error}"),
                ),
            },
        }
    }

    pub fn palette(&self) -> Palette {
        theme::palette(&self.theme)
    }

    /// The terminal window title for the current session, or `None` when disabled.
    #[cfg(not(target_family = "wasm"))]
    pub fn terminal_title(&self) -> Option<String> {
        if !self.preferences.terminal_title {
            return None;
        }
        // Titles are sanitized when they arrive from the agent; only the length is
        // capped here, since other agents may not limit it the way hrns does.
        Some(match self.session_title.as_deref() {
            Some(title) => format!("hrns | {}", title.chars().take(240).collect::<String>()),
            None => "hrns".to_owned(),
        })
    }

    #[cfg(not(target_family = "wasm"))]
    pub fn animating(&self) -> bool {
        self.status_busy()
            || self.transcript.animating_actions()
            || self.btw.as_ref().is_some_and(|modal| modal.streaming)
    }

    /// Whether the current state is in progress, which animates its status-bar label.
    fn status_busy(&self) -> bool {
        matches!(
            self.status,
            "Streaming" | "Cancelling" | "Connecting" | "Reconnecting" | "Forking"
        )
    }

    /// The text shown for the current state: the turn's word while the agent runs.
    fn status_label(&self) -> &'static str {
        if self.status == "Streaming" {
            self.streaming_word
        } else {
            self.status
        }
    }

    /// Enters the running state. A turn that starts from idle gets a fresh word.
    fn set_streaming(&mut self) {
        if self.status == "Connected" {
            self.streaming_word = status_words::pick(self.streaming_word);
        }
        self.status = "Streaming";
    }
}
