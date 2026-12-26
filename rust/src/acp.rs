mod actions;
mod btw;
#[cfg(not(target_family = "wasm"))]
pub(crate) mod key_login;
mod messages;
mod rpc;
mod tool_view;
mod tools;
mod types;

use std::collections::HashMap;
use std::future::Future;
use std::path::PathBuf;
#[cfg(not(target_family = "wasm"))]
use std::sync::{Arc, Mutex};

use agent_client_protocol::v1::schema::{
    AgentCapabilities, AuthCapabilities, AuthMethod, AuthenticateRequest,
    BooleanConfigOptionCapabilities, ClientCapabilities, ClientSessionCapabilities,
    CompactionCapabilities, CompleteElicitationNotification, ContentBlock,
    CreateElicitationRequest, CreateElicitationResponse, ElicitationCapabilities,
    ElicitationFormCapabilities, ElicitationUrlCapabilities, FileSystemCapabilities,
    ForkSessionRequest, ForkSessionResponse, Implementation, InitializeRequest, InitializeResponse,
    LoadSessionRequest, McpServer, NewSessionRequest, NoticeCapabilities, PlanCapabilities,
    PromptRequest, RequestPermissionRequest, RequestPermissionResponse, SessionConfigOption,
    SessionConfigOptionsCapabilities, SessionCursorsCapabilities, SessionId, SubagentCapabilities,
};
#[cfg(not(target_family = "wasm"))]
use agent_client_protocol::v1::schema::{
    SessionConfigId, SessionConfigOptionValue, SetSessionConfigOptionRequest,
};
use agent_client_protocol::v1::{ActiveSession, ConnectionTo, SessionMessage};
use agent_client_protocol::{
    Agent, Client, Dispatch, DynamicHandlerGuard, Error, ErrorCode, HandleDispatchFrom, Handled,
    RequestCancellationHandle, Responder, schema::ProtocolVersion, util::MatchDispatchFrom,
};
use futures::channel::{mpsc, oneshot};
use futures::future::LocalBoxFuture;
use futures::stream::FuturesUnordered;
use futures::{FutureExt, StreamExt, select_biased};
use serde_json::{Map, Value};

#[cfg(not(target_family = "wasm"))]
use crate::client_io::ClientIo;
use crate::elicitation::{self, ElicitationReply};
#[cfg(not(target_family = "wasm"))]
use crate::mcp_types::{AcpMcpRequest, AcpMcpResponse};

pub use rpc::request_error;
pub use tool_view::{ToolDisplay, ToolView, short_header};
pub use tools::status_label;
pub use types::{
    Action, Actions, AgentCommand, ApiKeyEndpoint, ApiKeyLoginSubmission, ApprovalScript,
    AuthChoice, Browse, BrowseInfo, ClientIoMode, CompactionEvent, CompactionPhase, ConnectTarget,
    Connection, CursorAnchorKind, CursorEvent, DiffOutput, Event, Events, ExecutionState,
    ExecutionStatus, ModelChange, NoticeEvent, NoticeLevel, PermissionChoice, PermissionRequest,
    PlanContent, PlanUpdateEvent, ProfileId, ProviderEdit, ProviderInfo, Services, SessionActivity,
    SessionConnection, SessionPage, SessionTarget, ShellExit, ShellUpdate, SubagentEvent,
    SubagentPhase, SubagentStreamEvent, TerminalAuthRequest, session_activity,
};

use rpc::{find_workspace, needs_workspace, respond};
use tools::ToolState;
use types::API_KEY_LOGIN_META;

type PermissionFuture = LocalBoxFuture<
    'static,
    (
        RequestPermissionRequest,
        Responder<RequestPermissionResponse>,
        Option<usize>,
    ),
>;

type ElicitationFuture =
    LocalBoxFuture<'static, (Responder<CreateElicitationResponse>, ElicitationReply)>;

type McpJobFuture = LocalBoxFuture<'static, Event>;
type AuthJobFuture = LocalBoxFuture<'static, Event>;
type PromptResult = (
    u64,
    Result<agent_client_protocol::v1::schema::PromptResponse, Error>,
);

struct SessionFeatures {
    list_supported: bool,
    fork_supported: bool,
    close_supported: bool,
    delete_supported: bool,
    title_supported: bool,
    prompt_echo_supported: bool,
    provider_editor: bool,
    provider_routing: bool,
}

enum SessionHandle<'a> {
    Active(ActiveSession<'a, Agent>),
    Forked {
        session_id: SessionId,
        connection: ConnectionTo<Agent>,
        update_rx: mpsc::UnboundedReceiver<SessionMessage>,
        update_tx: mpsc::UnboundedSender<SessionMessage>,
        _handler_guard: DynamicHandlerGuard<Agent>,
    },
}

impl SessionHandle<'_> {
    fn session_id(&self) -> &SessionId {
        match self {
            Self::Active(session) => session.session_id(),
            Self::Forked { session_id, .. } => session_id,
        }
    }

    fn connection(&self) -> &ConnectionTo<Agent> {
        match self {
            Self::Active(session) => session.connection(),
            Self::Forked { connection, .. } => connection,
        }
    }

    fn send_prompt_blocks(&mut self, prompt: Vec<ContentBlock>) -> Result<(), Error> {
        match self {
            Self::Active(session) => session.send_prompt_blocks(prompt),
            Self::Forked {
                session_id,
                connection,
                update_tx,
                ..
            } => {
                let update_tx = update_tx.clone();
                connection
                    .prepare_request(PromptRequest::new(session_id.clone(), prompt))
                    .on_receiving_result(async move |result| {
                        let _ = update_tx.unbounded_send(SessionMessage::PromptResponse(result));
                        Ok(())
                    })
            }
        }
    }

    fn send_tracked_prompt(
        &self,
        prompt_id: u64,
        prompt: Vec<ContentBlock>,
        result_tx: mpsc::UnboundedSender<PromptResult>,
    ) -> Result<(), Error> {
        self.connection()
            .prepare_request(PromptRequest::new(self.session_id().clone(), prompt))
            .on_receiving_result(async move |result| {
                let _ = result_tx.unbounded_send((prompt_id, result));
                Ok(())
            })
    }

    async fn read_update(&mut self) -> Result<SessionMessage, Error> {
        match self {
            Self::Active(session) => session.read_update().await,
            Self::Forked { update_rx, .. } => update_rx
                .next()
                .await
                .ok_or_else(|| Error::internal_error().data("session channel closed unexpectedly")),
        }
    }
}

struct ForkedSessionHandler {
    session_id: SessionId,
    update_tx: mpsc::UnboundedSender<SessionMessage>,
}

impl HandleDispatchFrom<Agent> for ForkedSessionHandler {
    async fn handle_dispatch_from(
        &mut self,
        message: Dispatch,
        cx: agent_client_protocol::ConnectionTo<Agent>,
    ) -> Result<Handled<Dispatch>, Error> {
        MatchDispatchFrom::new(message, &cx)
            .if_dispatch_from(Agent, async |message: Dispatch| {
                let target_session = message
                    .message()
                    .and_then(|msg| msg.params().get("sessionId"))
                    .and_then(Value::as_str);
                if target_session == Some(self.session_id.0.as_ref()) {
                    self.update_tx
                        .unbounded_send(SessionMessage::Message(message.into_protocol()?))
                        .map_err(|_| {
                            Error::internal_error().data("forked session channel closed")
                        })?;
                    return Ok(Handled::Yes);
                }
                Ok(Handled::No {
                    message,
                    retry: false,
                })
            })
            .await
            .done()
    }

    fn describe_chain(&self) -> impl std::fmt::Debug {
        format!("ForkedSessionHandler({})", self.session_id)
    }
}

async fn send_fork_request(
    connection: &ConnectionTo<Agent>,
    request: ForkSessionRequest,
    non_child_sessions: &NonChildSessions,
) -> Result<(SessionHandle<'static>, ForkSessionResponse), Error> {
    let (done_tx, done_rx) = oneshot::channel();
    let conn = connection.clone();
    let non_child = non_child_sessions.clone();
    connection
        .prepare_request(request)
        .on_receiving_result(async move |result| {
            let outcome = result.and_then(|response| {
                non_child.insert(response.session_id.to_string());
                let (update_tx, update_rx) = mpsc::unbounded();
                let handler = ForkedSessionHandler {
                    session_id: response.session_id.clone(),
                    update_tx: update_tx.clone(),
                };
                let guard = conn.add_dynamic_handler(handler)?;
                let handle = SessionHandle::Forked {
                    session_id: response.session_id.clone(),
                    connection: conn,
                    update_rx,
                    update_tx,
                    _handler_guard: guard,
                };
                Ok((handle, response))
            });
            let _ = done_tx.send(outcome);
            Ok(())
        })?;
    done_rx
        .await
        .map_err(|_| Error::internal_error().data("fork session response channel closed"))?
}

/// Tracks session IDs that belong to top-level/forked sessions (the active parent
/// session and any live `/btw` fork), so `ChildSessionRouter` never steals their
/// messages while still capturing every child subagent message without relying on
/// dynamic-handler registration order.
#[derive(Clone, Default)]
struct NonChildSessions {
    ids: std::sync::Arc<std::sync::Mutex<std::collections::HashSet<String>>>,
}

impl NonChildSessions {
    fn insert(&self, session_id: String) {
        if let Ok(mut set) = self.ids.lock() {
            set.insert(session_id);
        }
    }

    fn remove(&self, session_id: &str) {
        if let Ok(mut set) = self.ids.lock() {
            set.remove(session_id);
        }
    }

    fn replace_parent(&self, old_parent: &str, new_parent: String) {
        if let Ok(mut set) = self.ids.lock() {
            set.remove(old_parent);
            set.insert(new_parent);
        }
    }

    fn contains(&self, session_id: &str) -> bool {
        self.ids
            .lock()
            .map(|set| set.contains(session_id))
            .unwrap_or(false)
    }
}

struct ChildSessionRouter {
    non_child_sessions: NonChildSessions,
    tx: mpsc::UnboundedSender<(String, agent_client_protocol::v1::Dispatch)>,
}

impl HandleDispatchFrom<Agent> for ChildSessionRouter {
    async fn handle_dispatch_from(
        &mut self,
        message: Dispatch,
        cx: agent_client_protocol::ConnectionTo<Agent>,
    ) -> Result<Handled<Dispatch>, Error> {
        MatchDispatchFrom::new(message, &cx)
            .if_dispatch_from(Agent, async |message: Dispatch| {
                let target = message
                    .message()
                    .and_then(|msg| {
                        let method = msg.method();
                        let routable = matches!(
                            method,
                            "session/update"
                                | "session/request_permission"
                                | "elicitation/create"
                                | "fs/read_text_file"
                                | "fs/write_text_file"
                                | "terminal/create"
                                | "terminal/output"
                                | "terminal/wait_for_exit"
                                | "terminal/kill"
                                | "terminal/release"
                        );
                        if !routable {
                            return None;
                        }
                        msg.params()
                            .get("sessionId")
                            .and_then(Value::as_str)
                            .or_else(|| {
                                msg.params()
                                    .get("mode")
                                    .and_then(|mode| mode.get("sessionId"))
                                    .and_then(Value::as_str)
                            })
                    })
                    .map(str::to_owned);
                if let Some(session_id) = target
                    && !self.non_child_sessions.contains(&session_id)
                {
                    self.tx
                        .unbounded_send((session_id, message.into_protocol()?))
                        .map_err(|_| {
                            Error::internal_error().data("child session channel closed")
                        })?;
                    return Ok(Handled::Yes);
                }
                Ok(Handled::No {
                    message,
                    retry: false,
                })
            })
            .await
            .done()
    }

    fn describe_chain(&self) -> impl std::fmt::Debug {
        "ChildSessionRouter"
    }
}

struct SessionRunner<'a> {
    session: SessionHandle<'a>,
    cwd: PathBuf,
    mcp_servers: Vec<McpServer>,
    events: Events,
    #[cfg_attr(target_family = "wasm", allow(dead_code))]
    services: Services,
    features: SessionFeatures,
    #[cfg(not(target_family = "wasm"))]
    provider: crate::mcp::Provider,
    #[cfg(not(target_family = "wasm"))]
    io: Arc<Mutex<ClientIo>>,
    permissions: FuturesUnordered<PermissionFuture>,
    elicitations: FuturesUnordered<ElicitationFuture>,
    mcp_jobs: FuturesUnordered<McpJobFuture>,
    auth_jobs: FuturesUnordered<AuthJobFuture>,
    auth_cancel: Option<RequestCancellationHandle>,
    btw: Option<btw::ActiveBtw>,
    btw_active_request: Option<u64>,
    btw_start_cancel: Option<oneshot::Sender<()>>,
    btw_starts: FuturesUnordered<btw::BtwStartFuture>,
    btw_cleanups: FuturesUnordered<btw::BtwCleanupFuture>,
    tools: HashMap<String, ToolState>,
    prompt_result_tx: mpsc::UnboundedSender<PromptResult>,
    prompt_result_rx: mpsc::UnboundedReceiver<PromptResult>,
    /// Answers to messages for subagents.
    told_tx: mpsc::UnboundedSender<Event>,
    told_rx: mpsc::UnboundedReceiver<Event>,
    non_child_sessions: NonChildSessions,
    child_tools: HashMap<String, HashMap<String, ToolState>>,
    child_rx: mpsc::UnboundedReceiver<(String, agent_client_protocol::v1::Dispatch)>,
    _child_guard: DynamicHandlerGuard<Agent>,
}

pub async fn connect(
    transport: impl agent_client_protocol::ConnectTo<Client> + 'static,
    target: SessionTarget,
    actions: &mut Actions,
    events: Events,
    services: Services,
) -> Result<(), Error> {
    let notifications = events.clone();
    let complete_events = events.clone();
    let elicit_events = events.clone();
    #[cfg(not(target_family = "wasm"))]
    let provider = crate::mcp::Provider::default();
    #[cfg(not(target_family = "wasm"))]
    let request_provider = provider.clone();
    let client = Client
        .v1()
        .name("hrns")
        .on_receive_notification(
            async move |state: ExecutionState, _| {
                let _ = notifications.unbounded_send(Event::Execution(state));
                Ok(())
            },
            agent_client_protocol::on_receive_notification!(),
        )
        .on_receive_notification(
            async move |notification: CompleteElicitationNotification, _| {
                let _ = complete_events.unbounded_send(Event::ElicitationCompleted {
                    elicitation_id: notification.elicitation_id.0.to_string(),
                });
                Ok(())
            },
            agent_client_protocol::on_receive_notification!(),
        )
        .on_receive_request(
            async move |request: CreateElicitationRequest, responder, cx| {
                handle_connection_elicitation(request, responder, cx, &elicit_events)
            },
            agent_client_protocol::on_receive_request!(),
        );
    #[cfg(not(target_family = "wasm"))]
    let client = client.on_receive_request(
        async move |request: AcpMcpRequest, responder, cx| {
            let provider = request_provider.clone();
            let connection = cx.clone();
            cx.spawn(async move {
                let cancellation = responder.cancellation();
                let response = provider.request(request.0, connection, cancellation).await;
                let _ = match response {
                    Ok(response) => responder.respond(AcpMcpResponse(response)),
                    Err(error) => responder.respond_with_error(error),
                };
                Ok(())
            })
        },
        agent_client_protocol::on_receive_request!(),
    );
    client
        .connect_with(transport, |connection: ConnectionTo<Agent>| async move {
            run_connection(
                connection,
                target,
                actions,
                events,
                services,
                #[cfg(not(target_family = "wasm"))]
                provider,
            )
            .await
        })
        .await
}

/// One page request on a browsing connection.
#[cfg(not(target_family = "wasm"))]
pub struct BrowsePage {
    /// The App's session-list request this page answers.
    pub request_id: u64,
    pub cursor: Option<String>,
}

/// Serve the Agents view's browsing connection: initialize, report what the agent supports,
/// then answer session-list pages until `pages` closes. It never opens a session.
#[cfg(not(target_family = "wasm"))]
pub async fn browse(
    transport: impl agent_client_protocol::ConnectTo<Client> + 'static,
    generation: u64,
    mut pages: mpsc::UnboundedReceiver<BrowsePage>,
    events: Events,
    mut info: BrowseInfo,
) -> Result<(), Error> {
    use agent_client_protocol::v1::schema::ListSessionsRequest;

    Client
        .v1()
        .name("hrns")
        .connect_with(transport, |connection: ConnectionTo<Agent>| async move {
            // A list-only client: it advertises no capability, so the agent asks it for nothing.
            let initialized = connection
                .send_request(
                    InitializeRequest::new(ProtocolVersion::V1)
                        .client_capabilities(ClientCapabilities::new())
                        .client_info(Implementation::new("hrns", env!("CARGO_PKG_VERSION"))),
                )
                .block_task()
                .await?;
            let list_supported = initialized
                .agent_capabilities
                .session_capabilities
                .list
                .is_some();
            info.managed_sessions &= meta_flag(initialized.meta.as_ref(), "hrns/session/activity");
            let _ = events.unbounded_send(Event::BrowseReady { generation, info });
            while let Some(BrowsePage { request_id, cursor }) = pages.next().await {
                let result = if list_supported {
                    connection
                        .send_request(ListSessionsRequest::new().cursor(cursor))
                        .block_task()
                        .await
                        .map(|page| SessionPage {
                            items: page.sessions,
                            cursor: page.next_cursor,
                        })
                        .map_err(|error| request_error(&error))
                } else {
                    Err("The agent does not advertise session listing".into())
                };
                let _ = events.unbounded_send(Event::Sessions { request_id, result });
            }
            Ok(())
        })
        .await
}

fn handle_connection_elicitation(
    request: CreateElicitationRequest,
    responder: agent_client_protocol::v1::Responder<CreateElicitationResponse>,
    cx: ConnectionTo<Agent>,
    events: &Events,
) -> Result<(), Error> {
    let Some(prompt) = elicitation::display(&request) else {
        return responder.respond(elicitation::decline());
    };
    let session_id = elicitation_session_id(&request);
    let (sender, receiver) = oneshot::channel();
    let _ = events.unbounded_send(Event::Elicitation {
        session_id,
        prompt,
        respond: sender,
    });
    cx.spawn(async move {
        let reply = receiver.await.unwrap_or(ElicitationReply::Cancel);
        let _ = responder.respond(reply.into_response());
        Ok(())
    })
}

pub(super) fn elicitation_session_id(request: &CreateElicitationRequest) -> Option<String> {
    use agent_client_protocol::v1::schema::{ElicitationScope, ElicitationSessionScope};
    match request.scope() {
        ElicitationScope::Session(ElicitationSessionScope { session_id, .. }) => {
            Some(session_id.to_string())
        }
        _ => None,
    }
}

fn respond_elicitation(
    responder: Responder<CreateElicitationResponse>,
    reply: ElicitationReply,
) -> Result<(), Error> {
    responder.respond(reply.into_response())
}

async fn run_connection(
    connection: ConnectionTo<Agent>,
    target: SessionTarget,
    actions: &mut Actions,
    events: Events,
    services: Services,
    #[cfg(not(target_family = "wasm"))] provider: crate::mcp::Provider,
) -> Result<(), Error> {
    let mut initialized = initialize_connection(&connection, &services).await?;
    initialized.auth_methods.retain(|method| match method {
        AuthMethod::Agent(agent)
            if agent
                .meta
                .as_ref()
                .is_some_and(|meta| meta.contains_key(API_KEY_LOGIN_META)) =>
        {
            ApiKeyEndpoint::from_method(agent).is_some_and(|endpoint| {
                #[cfg(not(target_family = "wasm"))]
                {
                    services
                        .api_key_login
                        .as_ref()
                        .is_some_and(|login| login.submission_url(&endpoint).is_some())
                }
                #[cfg(target_family = "wasm")]
                {
                    let _ = endpoint;
                    false
                }
            })
        }
        _ => true,
    });
    let provider_editor = services.local_provider_management
        && meta_flag(initialized.meta.as_ref(), "hrns/providers/manage");
    let managed_sessions =
        services.managed_sessions && meta_flag(initialized.meta.as_ref(), "hrns/session/activity");
    let prompt_echo_supported = meta_flag(initialized.meta.as_ref(), "hrns/prompt/echo");
    let caps = &initialized.agent_capabilities;
    let features = SessionFeatures {
        list_supported: caps.session_capabilities.list.is_some(),
        fork_supported: caps.session_capabilities.fork.is_some(),
        close_supported: caps.session_capabilities.close.is_some(),
        delete_supported: caps.session_capabilities.delete.is_some(),
        title_supported: caps.session_capabilities.title.is_some(),
        prompt_echo_supported,
        provider_editor,
        provider_routing: !provider_editor && caps.providers.is_some(),
    };

    #[cfg(not(target_family = "wasm"))]
    let mcp_servers = provider
        .prepare(
            services.config_path.as_deref(),
            &events,
            caps.mcp_capabilities.acp,
        )
        .await;
    #[cfg(target_family = "wasm")]
    let mcp_servers: Vec<McpServer> = Vec::new();

    let (child_tx, child_rx) = mpsc::unbounded();
    let non_child_sessions = NonChildSessions::default();
    if let Some(id) = target.session.as_ref() {
        non_child_sessions.insert(id.clone());
    }
    let child_guard = connection.add_dynamic_handler(ChildSessionRouter {
        non_child_sessions: non_child_sessions.clone(),
        tx: child_tx,
    })?;

    let loaded = target.session.is_some();
    let (session, cwd, options, meta) = open_session_with_auth(
        &connection,
        target,
        &initialized,
        mcp_servers.clone(),
        &services,
        actions,
        &events,
    )
    .await?;
    non_child_sessions.insert(session.session_id().to_string());

    #[cfg(not(target_family = "wasm"))]
    let io = Arc::new(Mutex::new(ClientIo::new(
        services.client_io,
        session.session_id().to_string(),
        &cwd,
    )));

    let options = options.unwrap_or_default();
    #[cfg(not(target_family = "wasm"))]
    let options = if !loaded && let Some(profile) = &services.model_options_profile {
        profile
            .restore(session.connection(), session.session_id(), options, &events)
            .await
    } else {
        options
    };

    #[cfg(not(target_family = "wasm"))]
    let options = {
        let config_path = services.config_path.clone();
        let configured_code_mode = tokio::task::spawn_blocking(move || {
            crate::config_file::code_mode_default(config_path.as_deref())
        })
        .await;
        let configured_code_mode = match configured_code_mode {
            Ok(Ok(value)) => {
                let _ = events.unbounded_send(Event::CodeModeDefaultLoaded(value));
                value
            }
            Ok(Err(error)) => {
                let _ = events.unbounded_send(Event::Warning(format!(
                    "Could not read the saved Code Mode default: {error}"
                )));
                None
            }
            Err(error) => {
                let _ = events.unbounded_send(Event::Warning(format!(
                    "Could not read the saved Code Mode default: {error}"
                )));
                None
            }
        };
        if !loaded
            && let Some(enabled) = configured_code_mode
            && let Some(current) = crate::options::code_mode(&options)
            && current != enabled
        {
            let request = SetSessionConfigOptionRequest::new(
                session.session_id().clone(),
                SessionConfigId::new(crate::options::CODE_MODE_CONFIG_ID),
                SessionConfigOptionValue::value_id(if enabled { "on" } else { "off" }),
            );
            match session
                .connection()
                .send_request(request)
                .block_task()
                .await
            {
                Ok(response) => response.config_options,
                Err(error) => {
                    let _ = events.unbounded_send(Event::Warning(format!(
                        "Could not apply the saved Code Mode default: {}",
                        request_error(&error)
                    )));
                    options
                }
            }
        } else {
            options
        }
    };

    emit_ready(
        &events,
        session.session_id(),
        &cwd,
        &services,
        caps,
        &features,
        managed_sessions,
        loaded,
        options,
        initialized.auth_methods,
        meta,
    );

    let (prompt_result_tx, prompt_result_rx) = mpsc::unbounded();
    let (told_tx, told_rx) = mpsc::unbounded();
    let mut runner = SessionRunner {
        session: SessionHandle::Active(session),
        cwd,
        mcp_servers,
        events,
        services,
        features,
        #[cfg(not(target_family = "wasm"))]
        provider,
        #[cfg(not(target_family = "wasm"))]
        io,
        permissions: FuturesUnordered::new(),
        elicitations: FuturesUnordered::new(),
        mcp_jobs: FuturesUnordered::new(),
        auth_jobs: FuturesUnordered::new(),
        auth_cancel: None,
        btw: None,
        btw_active_request: None,
        btw_start_cancel: None,
        btw_starts: FuturesUnordered::new(),
        btw_cleanups: FuturesUnordered::new(),
        tools: HashMap::new(),
        prompt_result_tx,
        prompt_result_rx,
        told_tx,
        told_rx,
        non_child_sessions,
        child_tools: HashMap::new(),
        child_rx,
        _child_guard: child_guard,
    };
    runner.run(actions).await
}

async fn initialize_connection(
    connection: &ConnectionTo<Agent>,
    services: &Services,
) -> Result<InitializeResponse, Error> {
    let info = Implementation::new("hrns", env!("CARGO_PKG_VERSION"));
    let capabilities = ClientCapabilities::new()
        .fs(FileSystemCapabilities::new()
            .read_text_file(services.client_io.reads())
            .write_text_file(services.client_io.writes()))
        .terminal(services.client_io.terminal())
        .session(
            ClientSessionCapabilities::new()
                .compaction(CompactionCapabilities::new())
                .notices(NoticeCapabilities::new())
                .cursors(SessionCursorsCapabilities::new())
                .config_options(
                    SessionConfigOptionsCapabilities::new()
                        .boolean(BooleanConfigOptionCapabilities::new()),
                ),
        )
        .plan(PlanCapabilities::new())
        .subagents(SubagentCapabilities::new())
        .elicitation(
            ElicitationCapabilities::new()
                .form(ElicitationFormCapabilities::new())
                .url(ElicitationUrlCapabilities::new()),
        );
    let capabilities = if services.terminal_auth {
        capabilities.auth(AuthCapabilities::new().terminal(true))
    } else {
        capabilities
    };
    #[cfg(not(target_family = "wasm"))]
    let capabilities = if services.api_key_login.is_some() {
        capabilities.meta(Map::from_iter([(
            API_KEY_LOGIN_META.into(),
            Value::Bool(true),
        )]))
    } else {
        capabilities
    };
    connection
        .send_request(
            InitializeRequest::new(ProtocolVersion::V1)
                .client_capabilities(capabilities)
                .client_info(info),
        )
        .block_task()
        .await
}

fn meta_flag(meta: Option<&Map<String, Value>>, key: &str) -> bool {
    meta.and_then(|meta| meta.get(key))
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

async fn submit_remote_key(services: &Services, submission: ApiKeyLoginSubmission) -> Event {
    #[cfg(not(target_family = "wasm"))]
    let result = if let Some(login) = &services.api_key_login {
        login.submit(submission.endpoint, submission.key).await
    } else {
        Err("API-key sign-in requires an authenticated HTTPS connection".into())
    };
    #[cfg(target_family = "wasm")]
    let result = {
        let _ = services;
        Err("Remote API-key sign-in is unavailable in this client".into())
    };
    Event::Authenticated {
        method_id: submission.method_id,
        result,
    }
}

async fn open_session_with_auth<'a>(
    connection: &'a ConnectionTo<Agent>,
    target: SessionTarget,
    initialized: &InitializeResponse,
    mcp_servers: Vec<McpServer>,
    services: &Services,
    actions: &mut Actions,
    events: &Events,
) -> Result<
    (
        ActiveSession<'a, Agent>,
        PathBuf,
        Option<Vec<SessionConfigOption>>,
        Option<Map<String, Value>>,
    ),
    Error,
> {
    let caps = &initialized.agent_capabilities;
    let auth_methods = &initialized.auth_methods;
    loop {
        match open_session(connection, target.clone(), caps, mcp_servers.clone()).await {
            Ok(opened) => return Ok(opened),
            Err(error) if error.code == ErrorCode::AUTH_REQUIRED && !auth_methods.is_empty() => {
                let (sender, receiver) = oneshot::channel();
                let _ = events.unbounded_send(Event::AuthRequired {
                    methods: auth_methods.clone(),
                    respond: sender,
                });
                let chosen = receiver.await.unwrap_or(AuthChoice::Cancelled);
                match chosen {
                    AuthChoice::Cancelled => return Err(error),
                    AuthChoice::TerminalFinished(outcome) => {
                        // On error, loop back to re-prompt the user via the auth picker.
                        // On Ok(()), retry opening the session immediately.
                        if outcome.is_err() {
                            continue;
                        }
                    }
                    AuthChoice::ApiKey(submission) => {
                        let event = submit_remote_key(services, submission).await;
                        let succeeded =
                            matches!(&event, Event::Authenticated { result: Ok(()), .. });
                        let _ = events.unbounded_send(event);
                        if !succeeded {
                            continue;
                        }
                    }
                    AuthChoice::Agent(agent_method) => {
                        let method_id = agent_method.id.0.to_string();
                        let sent =
                            connection.send_request(AuthenticateRequest::new(agent_method.id));
                        let cancel_handle = sent.cancellation_handle();
                        let request_fut = sent.block_task().fuse();
                        futures::pin_mut!(request_fut);
                        let reply = loop {
                            select_biased! {
                                reply = request_fut => break reply,
                                action = actions.next().fuse() => match action {
                                    Some(Action::CancelAuthenticate) => {
                                        let _ = cancel_handle.cancel();
                                    }
                                    Some(_) => {}
                                    None => {
                                        let _ = cancel_handle.cancel();
                                        return Err(error);
                                    }
                                },
                            }
                        };
                        match reply {
                            Ok(_) => {
                                let _ = events.unbounded_send(Event::Authenticated {
                                    method_id,
                                    result: Ok(()),
                                });
                            }
                            Err(auth_error) => {
                                let message = request_error(&auth_error);
                                let _ = events.unbounded_send(Event::Authenticated {
                                    method_id,
                                    result: Err(message),
                                });
                            }
                        }
                    }
                }
            }
            Err(error) => return Err(error),
        }
    }
}

async fn open_session<'a>(
    connection: &'a ConnectionTo<Agent>,
    target: SessionTarget,
    caps: &AgentCapabilities,
    mcp_servers: Vec<McpServer>,
) -> Result<
    (
        ActiveSession<'a, Agent>,
        PathBuf,
        Option<Vec<SessionConfigOption>>,
        Option<Map<String, Value>>,
    ),
    Error,
> {
    if let Some(id) = target.session {
        if !caps.load_session {
            return Err(Error::new(
                ErrorCode::INVALID_PARAMS,
                "The agent does not support loading sessions",
            ));
        }
        let id = SessionId::new(id);
        let cwd = match target.cwd {
            Some(cwd) => cwd,
            None if caps.session_capabilities.list.is_some() => {
                find_workspace(connection, &id).await?
            }
            None => return Err(needs_workspace()),
        };
        let setup = connection
            .load_session_from(LoadSessionRequest::new(id, &cwd).mcp_servers(mcp_servers))
            .block_task()
            .start_session()
            .await?;
        Ok((
            setup.session,
            cwd,
            setup.response.config_options,
            setup.response.meta,
        ))
    } else {
        let cwd = target.cwd.ok_or_else(needs_workspace)?;
        let setup = connection
            .build_session_from(NewSessionRequest::new(&cwd).mcp_servers(mcp_servers))
            .block_task()
            .start_session()
            .await?;
        Ok((
            setup.session,
            cwd,
            setup.response.config_options,
            setup.response.meta,
        ))
    }
}

#[allow(clippy::too_many_arguments)]
fn emit_ready(
    events: &Events,
    session_id: &SessionId,
    cwd: &std::path::Path,
    services: &Services,
    caps: &AgentCapabilities,
    features: &SessionFeatures,
    managed_sessions: bool,
    loaded: bool,
    options: Vec<SessionConfigOption>,
    auth_methods: Vec<AuthMethod>,
    meta: Option<Map<String, Value>>,
) {
    let _ = events.unbounded_send(Event::Options(options));
    let rpc::SessionMeta {
        skills,
        subagents,
        execution,
    } = rpc::extract_session_meta(meta);
    let _ = events.unbounded_send(Event::Skills(skills));
    let _ = events.unbounded_send(Event::SubAgents(subagents));
    let _ = events.unbounded_send(Event::Ready {
        session: session_id.to_string(),
        approval_scope: services.approval_scope.clone(),
        workspace: cwd.to_path_buf(),
        remote: services.remote,
        client_io: services.client_io,
        attachments_supported: caps.prompt_capabilities.embedded_context,
        loaded,
        load_supported: caps.load_session,
        fork_supported: features.fork_supported,
        close_supported: features.close_supported,
        delete_supported: features.delete_supported,
        title_supported: features.title_supported,
        prompt_echo_supported: features.prompt_echo_supported,
        managed_sessions,
        provider_editor: features.provider_editor,
        provider_routing: features.provider_routing,
        terminal_auth: services.terminal_auth,
        auth_methods,
        execution,
    });
}

async fn next_or_pending<F: Future>(futures: &mut FuturesUnordered<F>) -> Option<F::Output> {
    if futures.is_empty() {
        std::future::pending().await
    } else {
        futures.next().await
    }
}

async fn next_btw_update(btw: &mut Option<btw::ActiveBtw>) -> Result<SessionMessage, Error> {
    match btw {
        Some(active) => active.read_update().await,
        None => std::future::pending().await,
    }
}

impl SessionRunner<'_> {
    pub(super) fn send_event(&self, event: Event) {
        let _ = self.events.unbounded_send(event);
    }

    async fn run(&mut self, actions: &mut Actions) -> Result<(), Error> {
        let connection = self.session.connection().clone();
        let mut peer_closed = false;
        loop {
            select_biased! {
                permission = next_or_pending(&mut self.permissions).fuse() => {
                    if let Some((request, responder, option)) = permission {
                        respond(request, responder, option)?;
                    }
                }
                elicitation = next_or_pending(&mut self.elicitations).fuse() => {
                    if let Some((responder, answers)) = elicitation {
                        respond_elicitation(responder, answers)?;
                    }
                }
                event = next_or_pending(&mut self.mcp_jobs).fuse() => {
                    if let Some(event) = event {
                        self.send_event(event);
                    }
                }
                event = next_or_pending(&mut self.auth_jobs).fuse() => {
                    if let Some(event) = event {
                        if self.auth_jobs.is_empty() {
                            self.auth_cancel = None;
                        }
                        self.send_event(event);
                    }
                }
                () = next_or_pending(&mut self.btw_cleanups).map(|_| ()).fuse() => {}
                started = next_or_pending(&mut self.btw_starts).fuse() => {
                    if let Some(outcome) = started {
                        match outcome {
                            btw::BtwStartOutcome::Started(active) => {
                                if self.btw_active_request == Some(active.request_id) {
                                    if let Some(previous) = self.btw.replace(*active) {
                                        self.btw_cleanups.push(btw::spawn_btw_cleanup(
                                            previous,
                                            connection.clone(),
                                            &self.features,
                                            self.non_child_sessions.clone(),
                                            true,
                                        ));
                                    }
                                } else {
                                    // Request was cancelled or superseded while fork was in flight.
                                    self.btw_cleanups.push(btw::spawn_btw_cleanup(
                                        *active,
                                        connection.clone(),
                                        &self.features,
                                        self.non_child_sessions.clone(),
                                        true,
                                    ));
                                }
                            }
                            btw::BtwStartOutcome::Failed { request_id, message } => {
                                if self.btw_active_request == Some(request_id) {
                                    self.btw_active_request = None;
                                    self.send_event(Event::BtwError { request_id, message });
                                }
                            }
                            btw::BtwStartOutcome::Cancelled => {}
                        }
                    }
                }
                btw_update = next_btw_update(&mut self.btw).fuse() => {
                    match btw_update {
                        Ok(update) => {
                            btw::handle_btw_update(
                                &mut self.btw,
                                update,
                                &self.events,
                                &connection,
                                &self.features,
                                &self.non_child_sessions,
                                &mut self.btw_cleanups,
                            )
                            .await?;
                            if self.btw.is_none() {
                                self.btw_active_request = None;
                            }
                        }
                        Err(error) => {
                            if let Some(active) = self.btw.take() {
                                let request_id = active.request_id;
                                if self.btw_active_request == Some(request_id) {
                                    self.btw_active_request = None;
                                }
                                self.btw_cleanups.push(btw::spawn_btw_cleanup(
                                    active,
                                    connection.clone(),
                                    &self.features,
                                    self.non_child_sessions.clone(),
                                    true,
                                ));
                                self.send_event(Event::BtwError {
                                    request_id,
                                    message: request_error(&error),
                                });
                            }
                        }
                    }
                }
                action = actions.next().fuse() => match action {
                    Some(action) => self.handle_action(action).await?,
                    None => break,
                },
                update = self.session.read_update().fuse() => {
                    self.handle_update(update?).await?;
                }
                prompt_result = self.prompt_result_rx.next().fuse() => {
                    if let Some((prompt_id, result)) = prompt_result {
                        self.handle_prompt_response(Some(prompt_id), result);
                    }
                }
                child = self.child_rx.next().fuse() => {
                    if let Some((child_session_id, dispatch)) = child {
                        self.handle_child_dispatch(child_session_id, dispatch.into_raw()).await?;
                    }
                }
                // After the child's updates, which show whether the message arrived.
                told = self.told_rx.next().fuse() => {
                    if let Some(event) = told {
                        self.send_event(event);
                    }
                }
                _ = connection.incoming_closed().fuse() => {
                    peer_closed = true;
                    break;
                }
            }
        }
        self.btw_active_request = None;
        btw::cancel_active_btw(
            &mut self.btw,
            &mut self.btw_start_cancel,
            &connection,
            &self.features,
            &self.non_child_sessions,
            &mut self.btw_cleanups,
        );
        if !peer_closed {
            self.drain_btw_cleanups(&connection).await;
        }
        Ok(())
    }

    async fn drain_btw_cleanups(&mut self, connection: &ConnectionTo<Agent>) {
        let drain = async {
            while let Some(outcome) = self.btw_starts.next().await {
                if let btw::BtwStartOutcome::Started(active) = outcome {
                    self.btw_cleanups.push(btw::spawn_btw_cleanup(
                        *active,
                        connection.clone(),
                        &self.features,
                        self.non_child_sessions.clone(),
                        true,
                    ));
                }
            }
            while self.btw_cleanups.next().await.is_some() {}
        };
        #[cfg(not(target_family = "wasm"))]
        let _ = tokio::time::timeout(std::time::Duration::from_secs(2), drain).await;
        #[cfg(target_family = "wasm")]
        drain.await;
    }
}
