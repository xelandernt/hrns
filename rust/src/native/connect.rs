//! The chat connection: what it connects to, and the worker loop that keeps it open.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Duration;

use agent_client_protocol::{AcpAgent, AcpAgentConfig, Channel};
use futures::channel::mpsc;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::protocol::{WebSocketConfig, frame::coding::CloseCode};

use super::{profiles, websocket};
use crate::acp::{
    self, Actions, ClientIoMode, Connection, Event, Events, ProfileId, Services, SessionConnection,
    SessionTarget,
};
use crate::socket;

/// A command line the TUI launches, with the environment it adds.
#[derive(Clone, PartialEq, Eq)]
pub(super) struct Process {
    pub command: String,
    pub args: Vec<String>,
    pub env: BTreeMap<String, String>,
}

#[derive(Clone, PartialEq, Eq)]
pub(super) enum Target {
    Remote { url: String, token: Option<String> },
    Local(Process),
    Stdio(Process),
}

impl Process {
    /// The built-in agent when the launcher did not say how this installation starts it.
    pub(super) fn default_builtin() -> Self {
        Self {
            command: "hrns".into(),
            args: vec!["agent".into(), "--local-endpoint".into()],
            env: BTreeMap::new(),
        }
    }
}

/// Requests for the worker's chat connection.
pub(super) enum Request {
    Session(Connection),
    /// Replace the connection with `endpoint` and open `target` there.
    Open {
        endpoint: Box<profiles::Endpoint>,
        target: SessionTarget,
    },
}

pub(super) fn url_host(url: &str) -> &str {
    url.split_once("://")
        .and_then(|(_, rest)| rest.split(['/', '?', '#']).next())
        .and_then(|authority| authority.rsplit('@').next())
        .unwrap_or("remote")
}

/// How the status bar names a connection: its profile, or the host it reaches.
pub(super) fn destination(endpoint: &profiles::Endpoint) -> String {
    match (&endpoint.profile, &endpoint.target) {
        (ProfileId::Saved(name), _) => name.clone(),
        (_, Target::Remote { url, .. }) => url_host(url).to_owned(),
        _ => "local".into(),
    }
}

pub(super) async fn supervise(
    session: SessionTarget,
    mut endpoint: profiles::Endpoint,
    actions: &mut Actions,
    events: Events,
    mut requests: mpsc::UnboundedReceiver<Request>,
    mut stop: mpsc::UnboundedReceiver<()>,
    services: Services,
) {
    use futures::{FutureExt, StreamExt, select_biased};
    let mut session = SessionConnection::new(session);
    loop {
        let request = {
            let (scoped_events, scoped_receiver) = mpsc::unbounded();
            let mut scoped_receiver = scoped_receiver.fuse();
            let connection = connect(
                &endpoint,
                session.begin_attempt(),
                actions,
                scoped_events,
                services.clone(),
            )
            .fuse();
            futures::pin_mut!(connection);
            loop {
                select_biased! {
                    _ = stop.next() => return,
                    request = requests.next() => break Ok(request),
                    event = scoped_receiver.select_next_some() => session.forward(event, &events),
                    result = connection => break Err(result),
                }
            }
        };
        let request = match request {
            Ok(request) => request,
            Err(result) => {
                if session.finish(result, &events) {
                    continue;
                }
                select_biased! {
                    _ = stop.next() => return,
                    request = requests.next() => request,
                }
            }
        };
        let Some(request) = request else { return };
        apply(&mut endpoint, &mut session, request, &events);
    }
}

fn apply(
    endpoint: &mut profiles::Endpoint,
    session: &mut SessionConnection,
    request: Request,
    events: &Events,
) {
    match request {
        Request::Session(Connection::Reconnect) => {}
        Request::Session(Connection::Switch(next)) => {
            session.switch(next, !matches!(endpoint.target, Target::Stdio(_)))
        }
        // The effect handler resolves `/connect` targets into `Request::Open`, so this changes
        // nothing and must not announce a connection attempt.
        Request::Session(Connection::Connect(_)) => return,
        Request::Open {
            endpoint: next,
            target,
        } => {
            *endpoint = *next;
            session.switch(target, false);
            let _ = events.unbounded_send(Event::ConnectionChanged {
                label: destination(endpoint),
                profile: endpoint.profile.clone(),
            });
        }
    }
    let _ = events.unbounded_send(Event::Connecting);
}

/// Resolve a `/connect` target. `local` reuses a local startup target, otherwise the built-in
/// runtime as its tab resolves it; a URL is an ad-hoc remote without credentials.
pub(super) fn connection_target(
    resolver: &profiles::Resolver,
    next: &acp::ConnectTarget,
) -> Result<profiles::Endpoint, String> {
    let startup = resolver.startup();
    if next.endpoint == "local" {
        let mut endpoint = match startup.target {
            Target::Local(_) | Target::Stdio(_) => startup.clone(),
            Target::Remote { .. } => resolver.resolve(&ProfileId::Builtin)?,
        };
        if let Some(cwd) = &next.cwd {
            endpoint.workspace = std::path::absolute(cwd).map_err(|error| error.to_string())?;
        }
        return Ok(endpoint);
    }
    let uri = next
        .endpoint
        .parse::<tokio_tungstenite::tungstenite::http::Uri>()
        .map_err(|_| "Invalid ACP endpoint")?;
    let host = uri.host().ok_or("Invalid ACP endpoint")?;
    let loopback = matches!(host, "127.0.0.1" | "localhost" | "[::1]");
    if !(uri.scheme_str() == Some("wss") || uri.scheme_str() == Some("ws") && loopback)
        || uri
            .authority()
            .is_some_and(|authority| authority.as_str().contains('@'))
        || uri.query().is_some()
        || next.endpoint.contains('#')
    {
        return Err("Use a wss:// ACP endpoint without credentials, query or fragment (ws:// works on loopback)".into());
    }
    let cwd = next.cwd.clone().unwrap_or_else(|| PathBuf::from("/"));
    if !cwd.is_absolute() {
        return Err("Enter an absolute remote workspace path".into());
    }
    if let Target::Remote { url, .. } = &startup.target
        && *url == next.endpoint
    {
        // The startup endpoint keeps its credentials and saved model options.
        return Ok(profiles::Endpoint {
            workspace: cwd,
            ..startup.clone()
        });
    }
    Ok(profiles::Endpoint {
        profile: ProfileId::AdHoc(host.to_owned()),
        target: Target::Remote {
            url: next.endpoint.clone(),
            token: None,
        },
        client_io: ClientIoMode::Off,
        model_options: None,
        workspace: cwd,
    })
}

/// Start a local Harness server and return its WebSocket URL, bearer token and store id.
pub(super) async fn local_endpoint(process: &Process) -> Result<(String, String, String), String> {
    let output = tokio::process::Command::new(&process.command)
        .args(&process.args)
        .envs(&process.env)
        .kill_on_drop(true)
        .output()
        .await
        .map_err(|error| format!("Could not start the local Harness server: {error}"))?;
    if !output.status.success() {
        return Err(String::from_utf8_lossy(&output.stderr).trim().to_owned());
    }
    #[derive(serde::Deserialize)]
    struct Endpoint {
        port: u16,
        token: String,
        store_id: String,
    }
    let endpoint: Endpoint =
        serde_json::from_slice(&output.stdout).map_err(|_| "Invalid local Harness endpoint")?;
    Ok((
        format!("ws://127.0.0.1:{}/acp/agent", endpoint.port),
        endpoint.token,
        endpoint.store_id,
    ))
}

async fn connect(
    endpoint: &profiles::Endpoint,
    target: SessionTarget,
    actions: &mut Actions,
    events: Events,
    mut services: Services,
) -> Result<(), String> {
    services.client_io = endpoint.client_io;
    services.model_options_profile = endpoint.model_options.clone();
    match &endpoint.target {
        Target::Local(process) => {
            services.managed_sessions = true;
            services.terminal_auth = true;
            let (url, token, store_id) = local_endpoint(process).await?;
            services.local_provider_management = true;
            services.approval_scope = format!("store:{store_id}");
            let ws = open_websocket(websocket_request(&url, Some(&token))?).await?;
            over_websocket(ws, |transport| {
                acp::connect(transport, target, actions, events, services)
            })
            .await
        }
        Target::Stdio(process) => {
            let identity = serde_json::to_string(&(&process.command, &process.args))
                .map_err(|error| error.to_string())?;
            services.approval_scope = format!("stdio:{identity}");
            services.terminal_auth = true;
            services.local_provider_management =
                profiles::is_builtin(&process.command, &process.args);
            let agent = AcpAgent::new(
                AcpAgentConfig::new(process.command.clone())
                    .args(process.args.clone())
                    .envs(process.env.clone()),
            );
            acp::connect(agent, target, actions, events, services)
                .await
                .map_err(|error| error.message)
        }
        Target::Remote { url, token } => {
            services.remote = true;
            services.managed_sessions = true;
            services.approval_scope = format!("websocket:{url}");
            if let Some(token) = token {
                services.api_key_login = acp::key_login::RemoteApiKeyLogin::new(url, token);
            }
            let ws = open_websocket(websocket_request(url, token.as_deref())?).await?;
            over_websocket(ws, |transport| {
                acp::connect(transport, target, actions, events, services)
            })
            .await
        }
    }
}

type WebSocket =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

pub(super) fn websocket_request(
    url: &str,
    token: Option<&str>,
) -> Result<tokio_tungstenite::tungstenite::handshake::client::Request, String> {
    let mut request = url
        .into_client_request()
        .map_err(|_| "Invalid ACP endpoint")?;
    let uri = request.uri();
    if uri.scheme_str() != Some("wss") && !uri.host().is_some_and(websocket::is_loopback) {
        return Err("Use wss:// for remote ACP connections".into());
    }
    if let Some(token) = token {
        let mut header = format!("Bearer {token}")
            .parse::<tokio_tungstenite::tungstenite::http::HeaderValue>()
            .map_err(|_| "Invalid ACP bearer token")?;
        header.set_sensitive(true);
        request.headers_mut().insert("authorization", header);
    }
    Ok(request)
}

pub(super) async fn open_websocket(
    request: tokio_tungstenite::tungstenite::handshake::client::Request,
) -> Result<WebSocket, String> {
    // Match the Harness WebSocket bridge's message limit even for unfragmented frames.
    let config = WebSocketConfig::default().max_frame_size(Some(64 * 1024 * 1024));
    tokio::time::timeout(Duration::from_secs(15), websocket::open(request, config))
        .await
        .map_err(|_| "Timed out connecting to the ACP endpoint")?
}

/// Run an ACP client over `ws` until either side ends.
pub(super) async fn over_websocket<F>(
    ws: WebSocket,
    client: impl FnOnce(Channel) -> F,
) -> Result<(), String>
where
    F: std::future::Future<Output = Result<(), agent_client_protocol::Error>>,
{
    let (transport, bridge) = Channel::duplex();
    let (wire, session) = futures::join!(
        socket::pump(ws, bridge, |text| Message::Text(text.into()), message_text),
        client(transport),
    );
    wire?;
    session.map_err(|error| acp::request_error(&error))
}

fn message_text(message: Message) -> Result<Option<String>, String> {
    match message {
        Message::Text(text) => Ok(Some(text.to_string())),
        Message::Binary(_) => Err("The ACP endpoint sent a binary WebSocket frame".into()),
        Message::Close(Some(frame)) if frame.code != CloseCode::Normal => Err(format!(
            "ACP WebSocket closed ({}) {}",
            frame.code, frame.reason
        )),
        _ => Ok(None),
    }
}
