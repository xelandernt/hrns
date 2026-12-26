use std::collections::HashMap;
use std::path::PathBuf;

use agent_client_protocol::JsonRpcNotification;
use agent_client_protocol::v1::schema::{
    AuthMethod, AuthMethodAgent, DisableProviderRequest, PermissionOptionKind, PlanEntry,
    SessionConfigId, SessionConfigOption, SessionConfigOptionCategory, SessionConfigOptionValue,
    SessionInfo, SetProviderRequest, ToolKind,
};
use futures::channel::{mpsc, oneshot};
use serde::{Deserialize, Serialize};

use crate::attachments::{Attachment, Prompt};
use crate::elicitation::{ElicitationReply, Prompt as ElicitationPrompt};
use crate::highlight::diff::DetailBlock;
#[cfg(not(target_family = "wasm"))]
use crate::mcp_types::AuthAction;
use crate::mcp_types::{ConsentDecision, Health};
use crate::skills::Skill;
use crate::subagents::SubAgent;

use super::tool_view::ToolDisplay;

#[derive(Clone, Debug, Deserialize, Serialize, JsonRpcNotification)]
#[notification(method = "_hrns/session/state")]
#[serde(rename_all = "camelCase")]
pub struct ExecutionState {
    pub session_id: String,
    pub revision: u64,
    pub status: ExecutionStatus,
    #[serde(default)]
    pub active_turn_id: Option<String>,
    #[serde(default)]
    pub last_outcome: Option<String>,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ExecutionStatus {
    Idle,
    Running,
    Waiting,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionActivity {
    pub status: ExecutionStatus,
    pub attached_elsewhere: bool,
}

pub fn session_activity(info: &SessionInfo) -> Option<SessionActivity> {
    let activity = info.meta.as_ref()?.get("hrns/session/activity")?;
    SessionActivity::deserialize(activity).ok()
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ClientIoMode {
    #[default]
    Off,
    #[cfg_attr(target_family = "wasm", allow(dead_code))]
    Read,
    #[cfg_attr(target_family = "wasm", allow(dead_code))]
    All,
}

impl ClientIoMode {
    #[cfg_attr(target_family = "wasm", allow(dead_code))]
    pub fn parse(value: &str) -> Self {
        match value {
            "read" => Self::Read,
            "all" => Self::All,
            _ => Self::Off,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Read => "read",
            Self::All => "all",
        }
    }

    pub(crate) fn reads(self) -> bool {
        matches!(self, Self::Read | Self::All)
    }

    pub(crate) fn writes(self) -> bool {
        matches!(self, Self::All)
    }

    pub(crate) fn terminal(self) -> bool {
        matches!(self, Self::All)
    }
}

#[cfg_attr(target_family = "wasm", allow(dead_code))]
#[derive(Clone, Default)]
pub struct Services {
    pub client_io: ClientIoMode,
    pub approval_scope: String,
    pub config_path: Option<PathBuf>,
    pub remote: bool,
    pub local_provider_management: bool,
    pub managed_sessions: bool,
    pub terminal_auth: bool,
    #[cfg(not(target_family = "wasm"))]
    pub(crate) api_key_login: Option<super::key_login::RemoteApiKeyLogin>,
    #[cfg(not(target_family = "wasm"))]
    pub model_options_profile: Option<crate::model_options::ModelOptionsProfile>,
}

pub enum Action {
    Prompt {
        id: u64,
        prompt: Prompt,
    },
    Cancel,
    CancelSubagent(String),
    /// Send the user's words to a subagent. The main session takes them as a `/tell` prompt.
    TellSubagent {
        session_id: String,
        text: String,
    },
    /// Send the agent's own command that stops one of its background shell commands.
    StopAgentShell {
        prompt: String,
    },
    SetOption {
        id: SessionConfigId,
        value: SessionConfigOptionValue,
        category: SessionConfigOptionCategory,
        model_change: Option<ModelChange>,
    },
    ListSessions {
        request_id: u64,
        cursor: Option<String>,
        cwd: Option<PathBuf>,
    },
    PrepareSwitch(SessionTarget),
    #[cfg(not(target_family = "wasm"))]
    CheckQuit,
    #[cfg(not(target_family = "wasm"))]
    StopForQuit,
    #[cfg(not(target_family = "wasm"))]
    PruneForQuit {
        discard: Option<String>,
    },
    CloseSession(String),
    DeleteSession(String),
    SetSessionTitle {
        id: String,
        title: String,
    },
    ForkSession {
        cursor_id: Option<String>,
    },
    AskBtw {
        request_id: u64,
        question: String,
    },
    CancelBtw,
    ListProviders,
    ListProviderRoutes,
    SetProviderRoute(SetProviderRequest),
    DisableProviderRoute(DisableProviderRequest),
    SaveProvider(ProviderEdit),
    RemoveProvider(String),
    Authenticate {
        method_id: String,
    },
    SubmitApiKey(ApiKeyLoginSubmission),
    CancelAuthenticate,
    #[cfg(not(target_family = "wasm"))]
    McpAuthenticate {
        name: String,
        action: AuthAction,
    },
    #[cfg(not(target_family = "wasm"))]
    McpTools(String),
}

#[derive(Clone, Copy)]
pub enum ModelChange {
    Explicit { choose_effort: bool },
    Provider,
}

pub struct PermissionChoice {
    pub name: String,
    pub kind: PermissionOptionKind,
}

pub struct ApprovalScript {
    pub source: Option<String>,
    pub call_sites: Vec<ScriptCallSite>,
    pub inferred: bool,
}

pub struct ScriptCallSite {
    pub line: usize,
    pub end_line: usize,
}

pub struct PermissionRequest {
    pub session_id: String,
    pub tool_call_id: String,
    pub title: String,
    pub kind: Option<ToolKind>,
    pub detail_blocks: Vec<DetailBlock>,
    pub shell: bool,
    pub script: Option<ApprovalScript>,
    pub options: Vec<PermissionChoice>,
    pub respond: oneshot::Sender<Option<usize>>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SubagentPhase {
    Running,
    RequiresAction,
    Idle,
    Cancelled,
    Failed(Option<String>),
    Unknown,
}

#[derive(Clone, Debug)]
pub struct SubagentEvent {
    pub session_id: String,
    pub title: Option<String>,
    pub description: Option<String>,
    pub can_cancel: Option<bool>,
    pub state: Option<SubagentPhase>,
    pub model: Option<String>,
    pub effort: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NoticeLevel {
    Info,
    Warning,
    Error,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NoticeEvent {
    pub severity: NoticeLevel,
    pub title: String,
    pub description: Option<String>,
}

pub enum SubagentStreamEvent {
    Tool { id: String, display: ToolDisplay },
    UserChunk(String),
    Chunk(String),
    Thought(String),
    SessionMessage { incoming: bool, text: String },
    SessionMessageChunk(String),
    Notice(NoticeEvent),
}

#[cfg_attr(target_family = "wasm", allow(dead_code))]
#[derive(Clone, Debug)]
pub struct TerminalAuthRequest {
    pub method_id: String,
    pub args: Vec<String>,
    pub env: HashMap<String, String>,
}

pub(crate) const API_KEY_LOGIN_META: &str = "hrns/providers/api-key-login";

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(target_family = "wasm", allow(dead_code))]
pub struct ApiKeyEndpoint {
    pub provider_id: String,
    pub path: String,
}

impl ApiKeyEndpoint {
    pub(crate) fn from_method(method: &AuthMethodAgent) -> Option<Self> {
        let endpoint = method.meta.as_ref()?.get(API_KEY_LOGIN_META)?;
        serde_json::from_value(endpoint.clone()).ok()
    }
}

#[cfg_attr(target_family = "wasm", allow(dead_code))]
pub struct ApiKeyLoginSubmission {
    pub method_id: String,
    pub endpoint: ApiKeyEndpoint,
    pub key: String,
}

/// Reply sent from the TUI back to `open_session_with_auth` after an `AUTH_REQUIRED` prompt.
pub enum AuthChoice {
    Agent(AuthMethodAgent),
    ApiKey(ApiKeyLoginSubmission),
    TerminalFinished(Result<(), String>),
    Cancelled,
}

#[derive(Deserialize)]
pub struct ProviderInfo {
    pub id: String,
    pub api_type: String,
    pub base_url: String,
    pub models: Vec<String>,
    pub aws_profile: Option<String>,
    pub aws_region: Option<String>,
    pub login_methods: Vec<String>,
    pub setup_message: Option<String>,
}

#[derive(Deserialize)]
pub(super) struct ProviderList {
    pub(super) providers: Vec<ProviderInfo>,
}

#[derive(Serialize)]
pub struct ProviderEdit {
    pub id: String,
    pub create: bool,
    pub api_type: String,
    pub base_url: String,
    pub models: Option<Vec<String>>,
    pub aws_profile: Option<String>,
    pub aws_region: Option<String>,
}

#[derive(Clone, Debug)]
pub struct AgentCommand {
    pub name: String,
    pub description: String,
    pub input_hint: Option<String>,
}

impl AgentCommand {
    pub fn hint_suffix(&self) -> String {
        self.input_hint
            .as_deref()
            .filter(|hint| !hint.is_empty())
            .map_or(String::new(), |hint| format!(" <{hint}>"))
    }

    pub fn description_with_hint(&self) -> String {
        match self.input_hint.as_deref().filter(|hint| !hint.is_empty()) {
            Some(hint) => format!("{}  <{hint}>", self.description),
            None => self.description.clone(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CompactionPhase {
    InProgress,
    Completed,
    Failed,
    Cancelled,
}

#[derive(Clone, Debug)]
pub struct CompactionEvent {
    pub id: String,
    pub status: CompactionPhase,
    pub summary: Option<String>,
    pub clear_summary: bool,
    pub error: Option<String>,
}

#[derive(Clone, Debug)]
pub enum PlanContent {
    Items(Vec<PlanEntry>),
    Markdown {
        content: String,
        path: Option<String>,
    },
}

impl PlanContent {
    pub fn is_empty(&self) -> bool {
        match self {
            Self::Items(entries) => entries.is_empty(),
            Self::Markdown { content, .. } => content.trim().is_empty(),
        }
    }
}

#[derive(Clone, Debug)]
pub enum PlanUpdateEvent {
    Upsert { id: String, content: PlanContent },
    Removed(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CursorAnchorKind {
    BeforeUserMessage,
    AfterAgentMessage,
    AfterToolCall,
    Other,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CursorEvent {
    pub cursor_id: String,
    pub anchor: Option<CursorAnchorKind>,
    pub forkable: Option<bool>,
}

pub enum Event {
    Ready {
        session: String,
        approval_scope: String,
        workspace: PathBuf,
        remote: bool,
        client_io: ClientIoMode,
        attachments_supported: bool,
        loaded: bool,
        load_supported: bool,
        fork_supported: bool,
        close_supported: bool,
        delete_supported: bool,
        title_supported: bool,
        prompt_echo_supported: bool,
        managed_sessions: bool,
        provider_editor: bool,
        provider_routing: bool,
        terminal_auth: bool,
        auth_methods: Vec<AuthMethod>,
        execution: Option<ExecutionState>,
    },
    AuthRequired {
        methods: Vec<AuthMethod>,
        respond: oneshot::Sender<AuthChoice>,
    },
    Authenticated {
        method_id: String,
        result: Result<(), String>,
    },
    Execution(ExecutionState),
    Options(Vec<SessionConfigOption>),
    ConfigOptionSet {
        id: SessionConfigId,
        result: Result<Vec<SessionConfigOption>, String>,
    },
    ModelSelected {
        change: ModelChange,
        result: Result<Vec<SessionConfigOption>, String>,
    },
    AgentCommands(Vec<AgentCommand>),
    Compaction(CompactionEvent),
    CompactionSummaryChunk {
        id: String,
        text: String,
    },
    Skills(Vec<Skill>),
    SubAgents(Vec<SubAgent>),
    SessionTitle(Option<String>),
    Mode(String),
    Providers(Result<Vec<ProviderInfo>, String>),
    ProviderRoutes(Result<Vec<agent_client_protocol::v1::schema::ProviderInfo>, String>),
    ProviderChanged(Result<(), String>),
    LoadingAttachment,
    Attachment(Result<Box<Attachment>, String>),
    Plan(PlanUpdateEvent),
    Usage {
        context: Option<(u64, u64)>,
        cost: Option<String>,
    },
    #[cfg_attr(target_family = "wasm", allow(dead_code))]
    Diff {
        request: u64,
        session: Option<String>,
        result: Result<DiffOutput, String>,
    },
    /// Progress of a shell command the user ran in the TUI.
    #[cfg_attr(target_family = "wasm", allow(dead_code))]
    Shell {
        id: u64,
        update: ShellUpdate,
    },
    Sessions {
        request_id: u64,
        result: Result<SessionPage, String>,
    },
    SwitchPrepared(Result<SessionTarget, String>),
    #[cfg(not(target_family = "wasm"))]
    QuitChecked(Result<bool, String>),
    #[cfg(not(target_family = "wasm"))]
    QuitStopped(Result<(), String>),
    #[cfg(not(target_family = "wasm"))]
    QuitDeleted,
    SessionClosed(String),
    SessionDeleteResult {
        id: String,
        result: Result<(), String>,
    },
    SessionTitleResult {
        id: String,
        result: Result<String, String>,
    },
    SessionForked {
        session: String,
        options: Option<Vec<SessionConfigOption>>,
        skills: Vec<Skill>,
        subagents: Vec<SubAgent>,
        execution: Option<ExecutionState>,
    },
    SessionForkFailed(String),
    Cursor(CursorEvent),
    BtwChunk {
        request_id: u64,
        text: String,
    },
    BtwNotice {
        request_id: u64,
        notice: NoticeEvent,
    },
    BtwCost {
        request_id: u64,
        cost: String,
    },
    BtwFinished {
        request_id: u64,
        cancelled: bool,
    },
    BtwError {
        request_id: u64,
        message: String,
    },
    Tool {
        id: String,
        display: ToolDisplay,
    },
    SubagentUpdated(SubagentEvent),
    /// The agent answered an `Action::TellSubagent`, after any update that it caused.
    SubagentTold {
        session_id: String,
        text: String,
        result: Result<(), String>,
    },
    SubagentStream {
        session_id: String,
        event: SubagentStreamEvent,
    },
    UserChunk {
        text: String,
        message_id: Option<String>,
        separate_block: bool,
    },
    Chunk {
        text: String,
        message_id: Option<String>,
    },
    Thought(String),
    CommandStatus(String),
    Notice(NoticeEvent),
    Warning(String),
    End {
        prompt_id: Option<u64>,
        interrupted: bool,
        total_tokens: Option<u64>,
        message_id: Option<String>,
    },
    Error(String),
    Connecting,
    SwitchReplayReset,
    ConnectionChanged {
        label: String,
        profile: ProfileId,
    },
    /// The Agents view's browsing connection opened; `generation` names the browse it belongs to.
    #[cfg_attr(target_family = "wasm", allow(dead_code))]
    BrowseReady {
        generation: u64,
        info: BrowseInfo,
    },
    #[cfg_attr(target_family = "wasm", allow(dead_code))]
    BrowseFailed {
        generation: u64,
        error: String,
    },
    Disconnected,
    /// A connection attempt ended while no session had opened since launch; carries the reason.
    StartFailed(String),
    Permission(PermissionRequest),
    Elicitation {
        session_id: Option<String>,
        prompt: ElicitationPrompt,
        respond: oneshot::Sender<ElicitationReply>,
    },
    ElicitationCompleted {
        elicitation_id: String,
    },
    #[cfg_attr(target_family = "wasm", allow(dead_code))]
    McpConsent {
        name: String,
        transport: String,
        target: String,
        respond: oneshot::Sender<ConsentDecision>,
    },
    #[cfg_attr(target_family = "wasm", allow(dead_code))]
    McpHealth(Vec<Health>),
    #[cfg(not(target_family = "wasm"))]
    McpAuthenticated {
        name: String,
        action: AuthAction,
        result: Result<(), String>,
    },
    #[cfg(not(target_family = "wasm"))]
    McpTools {
        name: String,
        result: Result<Vec<String>, String>,
    },
    #[cfg(not(target_family = "wasm"))]
    CodeModeDefaultLoaded(Option<bool>),
    #[cfg(not(target_family = "wasm"))]
    CodeModeDefaultSaved {
        enabled: bool,
        applies_next_turn: bool,
        result: Result<(), String>,
    },
}

pub struct SessionPage {
    pub items: Vec<SessionInfo>,
    pub cursor: Option<String>,
}

/// A collected working-tree diff, already laid out as transcript detail blocks.
pub struct DiffOutput {
    pub summary: String,
    pub blocks: Vec<DetailBlock>,
}

pub enum Connection {
    Reconnect,
    Switch(SessionTarget),
    /// The web client's `/connect`; the native client resolves it into an endpoint first.
    #[cfg_attr(not(target_family = "wasm"), allow(dead_code))]
    Connect(ConnectTarget),
}

/// Which connection a profile tab in the Agents view stands for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProfileId {
    /// The built-in hrns runtime, shown as `local`.
    Builtin,
    /// A `[profile.<name>]` table in the configuration document.
    Saved(String),
    /// A connection from the command line or `/connect`; it belongs to no file.
    AdHoc(String),
}

impl ProfileId {
    pub fn label(&self) -> &str {
        match self {
            Self::Builtin => "local",
            Self::Saved(name) | Self::AdHoc(name) => name,
        }
    }
}

/// What a browsing connection reports once it is initialized.
#[derive(Clone, Debug)]
pub struct BrowseInfo {
    pub managed_sessions: bool,
    /// Where a new session on this profile starts unless another path is chosen.
    pub workspace: PathBuf,
    pub remote: bool,
}

/// Requests for the Agents view's browsing connection, which lists another profile's sessions
/// without touching the chat connection.
#[cfg_attr(target_family = "wasm", allow(dead_code))]
pub enum Browse {
    Open {
        generation: u64,
        profile: ProfileId,
    },
    List {
        generation: u64,
        request_id: u64,
        cursor: Option<String>,
    },
    Close,
}

pub struct ConnectTarget {
    pub endpoint: String,
    pub cwd: Option<PathBuf>,
}

#[derive(Clone)]
pub struct SessionTarget {
    pub cwd: Option<PathBuf>,
    pub session: Option<String>,
}

const NOT_OPENED: &str = "Disconnected before the session opened";

pub struct SessionConnection {
    target: SessionTarget,
    previous: Option<SessionTarget>,
    warning: Option<String>,
    ready: bool,
    /// Whether any session has opened since launch.
    opened: bool,
}

impl SessionConnection {
    pub fn new(target: SessionTarget) -> Self {
        Self {
            target,
            previous: None,
            warning: None,
            ready: false,
            opened: false,
        }
    }

    pub fn begin_attempt(&mut self) -> SessionTarget {
        self.ready = false;
        self.target.clone()
    }

    pub fn switch(&mut self, target: SessionTarget, can_restore: bool) {
        self.previous = (can_restore && self.ready && self.target.session.is_some())
            .then(|| self.target.clone());
        self.target = target;
    }

    pub fn forward(&mut self, event: Event, events: &Events) {
        match &event {
            Event::Ready {
                session,
                workspace,
                load_supported,
                ..
            } => {
                if *load_supported {
                    self.target.cwd = Some(workspace.clone());
                    self.target.session = Some(session.clone());
                }
                self.ready = true;
                self.opened = true;
                self.previous = None;
            }
            Event::SessionForked { session, .. } if self.target.session.is_some() => {
                self.target.session = Some(session.clone());
            }
            _ => {}
        }
        let _ = events.unbounded_send(event);
        if self.ready
            && let Some(warning) = self.warning.take()
        {
            let _ = events.unbounded_send(Event::Warning(warning));
        }
    }

    /// Returns true when the previous session should be reattached immediately.
    pub fn finish(&mut self, result: Result<(), String>, events: &Events) -> bool {
        self.ready = false;
        if let Some(previous) = self.previous.take() {
            self.target = previous;
            let reason = result.err().unwrap_or_else(|| NOT_OPENED.into());
            self.warning = Some(format!("Could not switch sessions: {reason}"));
            let _ = events.unbounded_send(Event::SwitchReplayReset);
            return true;
        }
        if self.opened {
            if let Err(error) = result {
                let _ = events.unbounded_send(Event::Error(error));
            }
            let _ = events.unbounded_send(Event::Disconnected);
        } else {
            // The launch has no session to fall back to, so the app offers the profile's others.
            let reason = result.err().unwrap_or_else(|| NOT_OPENED.into());
            let _ = events.unbounded_send(Event::StartFailed(reason));
        }
        if let Some(warning) = self.warning.take() {
            let _ = events.unbounded_send(Event::Warning(warning));
        }
        false
    }
}

pub type Events = mpsc::UnboundedSender<Event>;
pub type Actions = mpsc::UnboundedReceiver<Action>;

/// The latest output of a user's shell command, and how it ended once it has.
#[cfg_attr(target_family = "wasm", allow(dead_code))]
pub struct ShellUpdate {
    pub output: String,
    /// Whether the start of the output was dropped to stay within the limit.
    pub truncated: bool,
    /// `None` while the command runs; an error when it could not be started or watched.
    pub finished: Option<Result<ShellExit, String>>,
}

#[cfg_attr(target_family = "wasm", allow(dead_code))]
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ShellExit {
    Code(i32),
    Signal(String),
}
