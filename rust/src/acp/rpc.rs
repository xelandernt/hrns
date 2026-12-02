use std::collections::HashSet;
use std::ops::ControlFlow;
#[cfg(not(target_family = "wasm"))]
use std::path::Path;
use std::path::PathBuf;
#[cfg(not(target_family = "wasm"))]
use std::sync::{Arc, Mutex};

use agent_client_protocol::v1::ConnectionTo;
use agent_client_protocol::v1::schema::{
    DeleteSessionRequest, ListSessionsRequest, RequestPermissionOutcome, RequestPermissionRequest,
    RequestPermissionResponse, SelectedPermissionOutcome, SessionId, SessionInfo,
};
use agent_client_protocol::{Agent, Error, ErrorCode, UntypedMessage};
use serde::Serialize;
use serde_json::{Map, Value};

#[cfg(not(target_family = "wasm"))]
use crate::client_io::{self, ClientIo, ClientIoError};

use super::ExecutionState;
#[cfg(not(target_family = "wasm"))]
use super::{ExecutionStatus, session_activity};

pub(super) struct SessionMeta {
    pub(super) skills: Vec<crate::skills::Skill>,
    pub(super) subagents: Vec<crate::subagents::SubAgent>,
    pub(super) execution: Option<ExecutionState>,
}

pub(super) fn extract_session_meta(meta: Option<Map<String, Value>>) -> SessionMeta {
    let skills = meta
        .as_ref()
        .map(crate::skills::catalog)
        .unwrap_or_default();
    let subagents = meta
        .as_ref()
        .map(crate::subagents::catalog)
        .unwrap_or_default();
    let execution = meta
        .and_then(|mut meta| meta.remove("hrns/session/state"))
        .and_then(|state| serde_json::from_value(state).ok());
    SessionMeta {
        skills,
        subagents,
        execution,
    }
}

#[cfg(not(target_family = "wasm"))]
pub(super) async fn wait_for_terminal_exit(
    io: &Mutex<ClientIo>,
    session_id: &str,
    terminal_id: &str,
) -> Result<client_io::Exit, Error> {
    loop {
        let status = with_client_io(io, |io| io.wait_for_exit(session_id, terminal_id))?;
        if let Some(exit) = status {
            return Ok(exit);
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
}

#[cfg(not(target_family = "wasm"))]
pub(super) async fn with_client_io_blocking<T: Send + 'static>(
    io: Arc<Mutex<ClientIo>>,
    operation: impl FnOnce(&mut ClientIo) -> Result<T, ClientIoError> + Send + 'static,
) -> Result<T, Error> {
    tokio::task::spawn_blocking(move || with_client_io(&io, operation))
        .await
        .map_err(|_| Error::new(ErrorCode::INTERNAL_ERROR, "client I/O task failed"))?
}

#[cfg(not(target_family = "wasm"))]
pub(super) fn with_client_io<T>(
    io: &Mutex<ClientIo>,
    operation: impl FnOnce(&mut ClientIo) -> Result<T, ClientIoError>,
) -> Result<T, Error> {
    let mut io = io
        .lock()
        .map_err(|_| Error::new(ErrorCode::INTERNAL_ERROR, "client I/O is unavailable"))?;
    operation(&mut io).map_err(io_error)
}

#[cfg(not(target_family = "wasm"))]
fn io_error(error: ClientIoError) -> Error {
    match error {
        ClientIoError::NotAdvertised(_) => Error::method_not_found(),
        ClientIoError::Invalid(message) => Error::new(ErrorCode::INVALID_PARAMS, message),
    }
}

#[cfg(not(target_family = "wasm"))]
pub(super) fn exit_status(
    exit: client_io::Exit,
) -> agent_client_protocol::v1::schema::TerminalExitStatus {
    let status = agent_client_protocol::v1::schema::TerminalExitStatus::new();
    let status = match exit.code {
        Some(code) => status.exit_code(u32::try_from(code).unwrap_or(0)),
        None => status,
    };
    match exit.signal {
        Some(signal) => status.signal(signal),
        None => status,
    }
}

pub(super) async fn provider_call<T: serde::de::DeserializeOwned>(
    connection: &ConnectionTo<Agent>,
    method: &str,
    params: impl Serialize,
) -> Result<T, String> {
    let request = UntypedMessage::new(&format!("_hrns/providers/{method}"), &params)
        .map_err(|error| error.message)?;
    let result = connection
        .send_request(request)
        .block_task()
        .await
        .map_err(|error| request_error(&error))?;
    serde_json::from_value(result).map_err(|_| "Invalid local provider response".into())
}

async fn visit_session_pages<T>(
    connection: &ConnectionTo<Agent>,
    cwd: Option<PathBuf>,
    mut visit: impl FnMut(Vec<SessionInfo>) -> ControlFlow<T>,
) -> Result<Option<T>, Error> {
    let mut cursor = None;
    let mut visited = HashSet::new();
    loop {
        let page = connection
            .send_request(ListSessionsRequest::new().cursor(cursor).cwd(cwd.clone()))
            .block_task()
            .await?;
        if let ControlFlow::Break(found) = visit(page.sessions) {
            return Ok(Some(found));
        }
        let Some(next) = page.next_cursor else {
            return Ok(None);
        };
        if !visited.insert(next.clone()) {
            return Err(Error::new(
                ErrorCode::INTERNAL_ERROR,
                "The agent returned a repeated session-list cursor",
            ));
        }
        cursor = Some(next);
    }
}

pub(super) async fn find_workspace(
    connection: &ConnectionTo<Agent>,
    id: &SessionId,
) -> Result<PathBuf, Error> {
    visit_session_pages(connection, None, |sessions| {
        match sessions
            .into_iter()
            .find(|session| &session.session_id == id)
        {
            Some(session) => ControlFlow::Break(session.cwd),
            None => ControlFlow::Continue(()),
        }
    })
    .await?
    .ok_or_else(|| {
        Error::new(
            ErrorCode::INVALID_PARAMS,
            "The agent did not list that session; provide its workspace with --cwd",
        )
    })
}

#[cfg(not(target_family = "wasm"))]
pub(super) async fn only_active_session(
    connection: &ConnectionTo<Agent>,
    current: &SessionId,
) -> Result<bool, Error> {
    flush_prompts(connection).await?;
    let mut current_active = false;
    let other_active = visit_session_pages(connection, None, |sessions| {
        for info in &sessions {
            if session_activity(info)
                .is_some_and(|activity| !matches!(activity.status, ExecutionStatus::Idle))
            {
                if &info.session_id != current {
                    return ControlFlow::Break(());
                }
                current_active = true;
            }
        }
        ControlFlow::Continue(())
    })
    .await?
    .is_some();
    Ok(!other_active && current_active)
}

/// Discard the session the client opened and every untitled session left in its workspace.
#[cfg(not(target_family = "wasm"))]
pub(super) async fn prune_for_quit(
    connection: &ConnectionTo<Agent>,
    current: &SessionId,
    cwd: &Path,
    discard: Option<String>,
    supported: bool,
) {
    if !supported {
        return;
    }
    let sweep = untitled_sessions(connection, current, cwd)
        .await
        .unwrap_or_default();
    for id in discard.into_iter().chain(sweep) {
        let _ = delete_session(connection, id).await;
    }
}

/// The sessions in `cwd` that never received a title and that no client is using.
#[cfg(not(target_family = "wasm"))]
async fn untitled_sessions(
    connection: &ConnectionTo<Agent>,
    current: &SessionId,
    cwd: &Path,
) -> Result<Vec<String>, Error> {
    let mut ids = Vec::new();
    visit_session_pages(connection, Some(cwd.to_path_buf()), |sessions| {
        for info in sessions {
            let in_use = session_activity(&info).is_some_and(|activity| {
                activity.attached_elsewhere || !matches!(activity.status, ExecutionStatus::Idle)
            });
            let untitled = info.title.as_deref().is_none_or(str::is_empty);
            if untitled && !in_use && &info.session_id != current {
                ids.push(info.session_id.to_string());
            }
        }
        ControlFlow::<()>::Continue(())
    })
    .await?;
    Ok(ids)
}

pub(super) async fn delete_session(
    connection: &ConnectionTo<Agent>,
    id: String,
) -> Result<(), String> {
    match connection
        .send_request(DeleteSessionRequest::new(id))
        .block_task()
        .await
    {
        Ok(_) => Ok(()),
        Err(error) if error.code == ErrorCode::RESOURCE_NOT_FOUND => Ok(()),
        Err(error) => Err(request_error(&error)),
    }
}

pub(super) async fn flush_prompts(connection: &ConnectionTo<Agent>) -> Result<(), Error> {
    let request = UntypedMessage::new("_hrns/session/flush", serde_json::json!({}))?;
    connection.send_request(request).block_task().await?;
    Ok(())
}

pub fn request_error(error: &Error) -> String {
    error
        .data
        .as_ref()
        .and_then(|data| {
            data.get("reason")
                .or_else(|| data.get("details"))
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|text| !text.is_empty())
        })
        .map(str::to_owned)
        .unwrap_or_else(|| error.message.clone())
}

pub(super) fn needs_workspace() -> Error {
    Error::new(
        ErrorCode::INVALID_PARAMS,
        "Provide the saved session workspace with --cwd or the browser cwd parameter",
    )
}

pub(super) fn respond(
    request: RequestPermissionRequest,
    responder: agent_client_protocol::Responder<RequestPermissionResponse>,
    option: Option<usize>,
) -> Result<(), Error> {
    let outcome = option.and_then(|index| request.options.get(index)).map_or(
        RequestPermissionOutcome::Cancelled,
        |option| {
            RequestPermissionOutcome::Selected(SelectedPermissionOutcome::new(
                option.option_id.clone(),
            ))
        },
    );
    responder.respond(RequestPermissionResponse::new(outcome))
}
