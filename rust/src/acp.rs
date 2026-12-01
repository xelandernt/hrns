mod actions;
mod btw;
mod messages;
mod rpc;
mod tools;
mod types;

use std::collections::{BTreeMap, HashMap};
use std::future::Future;
use std::path::PathBuf;
#[cfg(not(target_family = "wasm"))]
use std::sync::{Arc, Mutex};

use agent_client_protocol::v1::schema::{
    AgentCapabilities, BooleanConfigOptionCapabilities, ClientCapabilities,
    ClientSessionCapabilities, CompactionCapabilities, ContentBlock, CreateElicitationRequest,
    CreateElicitationResponse, ElicitationCapabilities, ElicitationContentValue,
    ElicitationFormCapabilities, FileSystemCapabilities, ForkSessionRequest, ForkSessionResponse,
    Implementation, InitializeRequest, InitializeResponse, LoadSessionRequest, McpServer,
    NewSessionRequest, NoticeCapabilities, PlanCapabilities, PromptRequest,
    RequestPermissionRequest, RequestPermissionResponse, SessionConfigOption,
    SessionConfigOptionsCapabilities, SessionId, SubagentCapabilities,
};
use agent_client_protocol::v1::{ActiveSession, ConnectionTo, SessionMessage};
use agent_client_protocol::{
    Agent, Client, Dispatch, DynamicHandlerGuard, Error, ErrorCode, HandleDispatchFrom, Handled,
    Responder, schema::ProtocolVersion, util::MatchDispatchFrom,
};
use futures::channel::{mpsc, oneshot};
use futures::future::LocalBoxFuture;
use futures::stream::FuturesUnordered;
use futures::{FutureExt, StreamExt, select_biased};
use serde_json::{Map, Value};

#[cfg(not(target_family = "wasm"))]
use crate::client_io::ClientIo;
use crate::elicitation;
#[cfg(not(target_family = "wasm"))]
use crate::mcp_types::{AcpMcpRequest, AcpMcpResponse};

pub use rpc::request_error;
pub use tools::{ToolDisplay, status_label};
pub use types::{
    Action, Actions, AgentCommand, ClientIoMode, CompactionEvent, CompactionPhase, ConnectTarget,
    Connection, Event, Events, ExecutionState, ExecutionStatus, LoginMethod, ModelChange,
    NoticeEvent, NoticeLevel, PermissionChoice, PermissionRequest, PlanContent, PlanUpdateEvent,
    ProviderEdit, ProviderInfo, ProviderLoginState, Services, SessionActivity, SessionConnection,
    SessionPage, SessionTarget, SubagentEvent, SubagentPhase, SubagentStreamEvent,
    session_activity,
};

use rpc::{find_workspace, needs_workspace, respond};
use tools::ToolState;

type PermissionFuture = LocalBoxFuture<
    'static,
    (
        RequestPermissionRequest,
        Responder<RequestPermissionResponse>,
        Option<usize>,
    ),
>;

type ElicitationFuture = LocalBoxFuture<
    'static,
    (
        Responder<CreateElicitationResponse>,
        Option<BTreeMap<String, ElicitationContentValue>>,
    ),
>;

type McpJobFuture = LocalBoxFuture<'static, Event>;

struct SessionFeatures {
    list_supported: bool,
    fork_supported: bool,
    close_supported: bool,
    delete_supported: bool,
    title_supported: bool,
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
    btw: Option<btw::ActiveBtw>,
    btw_active_request: Option<u64>,
    btw_start_cancel: Option<oneshot::Sender<()>>,
    btw_starts: FuturesUnordered<btw::BtwStartFuture>,
    btw_cleanups: FuturesUnordered<btw::BtwCleanupFuture>,
    tools: HashMap<String, ToolState>,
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
        .on_receive_request(
            async move |request: CreateElicitationRequest, responder, _cx| {
                handle_connection_elicitation(request, responder, &elicit_events).await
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

async fn handle_connection_elicitation(
    request: CreateElicitationRequest,
    responder: agent_client_protocol::v1::Responder<CreateElicitationResponse>,
    events: &Events,
) -> Result<(), Error> {
    let Some(form) = elicitation::display(&request) else {
        return responder.respond(elicitation::decline());
    };
    let session_id = elicitation_session_id(&request);
    let (sender, receiver) = oneshot::channel();
    let _ = events.unbounded_send(Event::Elicitation {
        session_id,
        form,
        respond: sender,
    });
    match receiver.await.ok().flatten() {
        Some(answers) => responder.respond(elicitation::accept(answers)),
        None => responder.respond(elicitation::decline()),
    }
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
    answers: Option<BTreeMap<String, ElicitationContentValue>>,
) -> Result<(), Error> {
    match answers {
        Some(answers) => responder.respond(elicitation::accept(answers)),
        None => responder.respond(elicitation::decline()),
    }
}

async fn run_connection(
    connection: ConnectionTo<Agent>,
    target: SessionTarget,
    actions: &mut Actions,
    events: Events,
    services: Services,
    #[cfg(not(target_family = "wasm"))] provider: crate::mcp::Provider,
) -> Result<(), Error> {
    let initialized = initialize_connection(&connection, &services).await?;
    let provider_editor = services.local_provider_management
        && meta_flag(initialized.meta.as_ref(), "hrns/providers/manage");
    let managed_sessions =
        services.managed_sessions && meta_flag(initialized.meta.as_ref(), "hrns/session/activity");
    let caps = initialized.agent_capabilities;
    let features = SessionFeatures {
        list_supported: caps.session_capabilities.list.is_some(),
        fork_supported: caps.session_capabilities.fork.is_some(),
        close_supported: caps.session_capabilities.close.is_some(),
        delete_supported: caps.session_capabilities.delete.is_some(),
        title_supported: caps.session_capabilities.title.is_some(),
        provider_editor,
        provider_routing: !provider_editor && caps.providers.is_some(),
    };

    #[cfg(not(target_family = "wasm"))]
    let mcp_servers = provider
        .prepare(
            services.mcp_config.as_deref(),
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
    let (session, cwd, options, meta) =
        open_session(&connection, target, &caps, mcp_servers.clone()).await?;
    non_child_sessions.insert(session.session_id().to_string());

    #[cfg(not(target_family = "wasm"))]
    let io = Arc::new(Mutex::new(ClientIo::new(
        services.client_io,
        session.session_id().to_string(),
        &cwd,
    )));

    let options = options.unwrap_or_default();
    #[cfg(not(target_family = "wasm"))]
    let options = if !loaded && let Some(profile) = &services.effort_profile {
        profile
            .restore(
                session.connection(),
                session.session_id(),
                options,
                false,
                &events,
            )
            .await
    } else {
        options
    };

    emit_ready(
        &events,
        session.session_id(),
        &cwd,
        &services,
        &caps,
        &features,
        managed_sessions,
        loaded,
        options,
        meta,
    );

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
        btw: None,
        btw_active_request: None,
        btw_start_cancel: None,
        btw_starts: FuturesUnordered::new(),
        btw_cleanups: FuturesUnordered::new(),
        tools: HashMap::new(),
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
                .config_options(
                    SessionConfigOptionsCapabilities::new()
                        .boolean(BooleanConfigOptionCapabilities::new()),
                ),
        )
        .plan(PlanCapabilities::new())
        .subagents(SubagentCapabilities::new())
        .elicitation(ElicitationCapabilities::new().form(ElicitationFormCapabilities::new()));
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
    meta: Option<Map<String, Value>>,
) {
    let _ = events.unbounded_send(Event::Options(options));
    let skills = meta
        .as_ref()
        .map(crate::skills::catalog)
        .unwrap_or_default();
    let _ = events.unbounded_send(Event::Skills(skills));
    let subagents = meta
        .as_ref()
        .map(crate::subagents::catalog)
        .unwrap_or_default();
    let _ = events.unbounded_send(Event::SubAgents(subagents));
    let execution = meta
        .and_then(|mut meta| meta.remove("hrns/session/state"))
        .and_then(|state| serde_json::from_value(state).ok());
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
        managed_sessions,
        provider_editor: features.provider_editor,
        provider_routing: features.provider_routing,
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
                child = self.child_rx.next().fuse() => {
                    if let Some((child_session_id, dispatch)) = child {
                        self.handle_child_dispatch(child_session_id, dispatch.into_raw()).await?;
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
