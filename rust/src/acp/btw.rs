use std::path::PathBuf;

use agent_client_protocol::v1::schema::{
    CancelNotification, CloseSessionRequest, ContentBlock, Cost, CreateElicitationRequest,
    ForkSessionRequest, RequestPermissionOutcome, RequestPermissionRequest,
    RequestPermissionResponse, SessionId, SessionNotification, SessionUpdate, StopReason,
    TextContent,
};
use agent_client_protocol::v1::{ConnectionTo, SessionMessage};
use agent_client_protocol::{Agent, Error, util::MatchDispatch};
use futures::FutureExt;
use futures::channel::oneshot;
use futures::future::LocalBoxFuture;
use futures::stream::FuturesUnordered;

use crate::elicitation;

use super::rpc::{delete_session, request_error};
use super::tools::{content_text, format_cost, parse_notice};
use super::{Event, Events, NonChildSessions, SessionFeatures, SessionHandle, send_fork_request};

pub(super) type BtwCleanupFuture = LocalBoxFuture<'static, ()>;

pub(super) struct ActiveBtw {
    pub(super) request_id: u64,
    session: SessionHandle<'static>,
    cancel_requested: bool,
    /// Cumulative cost inherited from the parent session via the fork's initial
    /// `UsageUpdate`, subtracted from later updates so the modal displays only
    /// the one-time `/btw` spend.
    baseline_cost: Option<(f64, String)>,
    saw_output: bool,
}

impl ActiveBtw {
    pub(super) async fn read_update(&mut self) -> Result<SessionMessage, Error> {
        self.session.read_update().await
    }

    pub(super) fn session_id(&self) -> &SessionId {
        self.session.session_id()
    }
}

pub(super) enum BtwStartOutcome {
    Started(Box<ActiveBtw>),
    Failed { request_id: u64, message: String },
    Cancelled,
}

pub(super) type BtwStartFuture = LocalBoxFuture<'static, BtwStartOutcome>;

fn is_cancelled(cancelled: &mut oneshot::Receiver<()>) -> bool {
    // `futures::channel::oneshot::Receiver::try_recv` returns `Ok(None)` while
    // the sender is still alive and nothing has been sent yet.
    !matches!(cancelled.try_recv(), Ok(None))
}

#[allow(clippy::too_many_arguments)]
pub(super) fn spawn_btw_start(
    request_id: u64,
    question: String,
    parent_session_id: SessionId,
    cwd: PathBuf,
    connection: ConnectionTo<Agent>,
    close_supported: bool,
    delete_supported: bool,
    non_child_sessions: NonChildSessions,
    mut cancelled: oneshot::Receiver<()>,
) -> BtwStartFuture {
    async move {
        let request = ForkSessionRequest::new(parent_session_id, &cwd);
        let (mut handle, response) =
            match send_fork_request(&connection, request, &non_child_sessions).await {
                Ok(forked) => forked,
                Err(error) => {
                    if is_cancelled(&mut cancelled) {
                        return BtwStartOutcome::Cancelled;
                    }
                    return BtwStartOutcome::Failed {
                        request_id,
                        message: request_error(&error),
                    };
                }
            };
        if is_cancelled(&mut cancelled) {
            drop(handle);
            cleanup_fork(
                connection,
                response.session_id,
                close_supported,
                delete_supported,
                non_child_sessions,
            )
            .await;
            return BtwStartOutcome::Cancelled;
        }
        let prompt = vec![ContentBlock::Text(TextContent::new(format!(
            "/btw {question}"
        )))];
        if let Err(error) = handle.send_prompt_blocks(prompt) {
            drop(handle);
            cleanup_fork(
                connection,
                response.session_id,
                close_supported,
                delete_supported,
                non_child_sessions,
            )
            .await;
            return BtwStartOutcome::Failed {
                request_id,
                message: request_error(&error),
            };
        }
        BtwStartOutcome::Started(Box::new(ActiveBtw {
            request_id,
            session: handle,
            cancel_requested: false,
            baseline_cost: None,
            saw_output: false,
        }))
    }
    .boxed_local()
}

pub(super) fn spawn_btw_cleanup(
    btw: ActiveBtw,
    connection: ConnectionTo<Agent>,
    features: &SessionFeatures,
    non_child_sessions: NonChildSessions,
    cancel_first: bool,
) -> BtwCleanupFuture {
    let session_id = btw.session_id().clone();
    let close_supported = features.close_supported;
    let delete_supported = features.delete_supported;
    async move {
        if cancel_first && !btw.cancel_requested {
            let _ = connection.send_notification(CancelNotification::new(session_id.clone()));
        }
        drop(btw);
        cleanup_fork(
            connection,
            session_id,
            close_supported,
            delete_supported,
            non_child_sessions,
        )
        .await;
    }
    .boxed_local()
}

async fn cleanup_fork(
    connection: ConnectionTo<Agent>,
    session_id: SessionId,
    close_supported: bool,
    delete_supported: bool,
    non_child_sessions: NonChildSessions,
) {
    if close_supported {
        let _ = connection
            .send_request(CloseSessionRequest::new(session_id.clone()))
            .block_task()
            .await;
    }
    if delete_supported {
        let _ = delete_session(&connection, session_id.to_string()).await;
    }
    non_child_sessions.remove(session_id.0.as_ref());
}

pub(super) async fn handle_btw_update(
    active: &mut Option<ActiveBtw>,
    update: SessionMessage,
    events: &Events,
    connection: &ConnectionTo<Agent>,
    features: &SessionFeatures,
    non_child_sessions: &NonChildSessions,
    cleanups: &mut FuturesUnordered<BtwCleanupFuture>,
) -> Result<(), Error> {
    let Some(btw) = active.as_mut() else {
        return Ok(());
    };
    let request_id = btw.request_id;
    match update {
        SessionMessage::PromptResponse(result) => {
            let event = match result {
                Ok(response) => Event::BtwFinished {
                    request_id,
                    cancelled: response.stop_reason == StopReason::Cancelled,
                },
                Err(error) => Event::BtwError {
                    request_id,
                    message: request_error(&error),
                },
            };
            let _ = events.unbounded_send(event);
            if let Some(finished) = active.take() {
                cleanups.push(spawn_btw_cleanup(
                    finished,
                    connection.clone(),
                    features,
                    non_child_sessions.clone(),
                    false,
                ));
            }
        }
        SessionMessage::Message(dispatch) => {
            dispatch_btw_message(btw, dispatch.into_raw(), events).await?;
        }
        _ => {}
    }
    Ok(())
}

async fn dispatch_btw_message(
    btw: &mut ActiveBtw,
    dispatch: agent_client_protocol::Dispatch,
    events: &Events,
) -> Result<(), Error> {
    let request_id = btw.request_id;
    MatchDispatch::new(dispatch)
        .if_notification(async |notification: SessionNotification| {
            match notification.update {
                SessionUpdate::UserMessageChunk(_) => {
                    btw.saw_output = true;
                }
                SessionUpdate::AgentMessageChunk(chunk) => {
                    btw.saw_output = true;
                    if let Some(text) = content_text(&chunk.content) {
                        let _ = events.unbounded_send(Event::BtwChunk {
                            request_id,
                            text: text.into_owned(),
                        });
                    }
                }
                SessionUpdate::Notice(notice) => {
                    btw.saw_output = true;
                    if let Some(notice) = parse_notice(notice) {
                        let _ = events.unbounded_send(Event::BtwNotice { request_id, notice });
                    }
                }
                SessionUpdate::UsageUpdate(usage) => {
                    if let Some(cost) = usage.cost.as_ref() {
                        if !btw.saw_output && btw.baseline_cost.is_none() {
                            if cost.amount.is_finite() {
                                btw.baseline_cost = Some((cost.amount, cost.currency.clone()));
                            }
                        } else {
                            let delta = match &btw.baseline_cost {
                                Some((base_amount, base_currency))
                                    if *base_currency == cost.currency
                                        && cost.amount.is_finite() =>
                                {
                                    let diff = (cost.amount - base_amount).max(0.0);
                                    Cost::new(diff, cost.currency.clone())
                                }
                                _ => cost.clone(),
                            };
                            if let Some(formatted) = format_cost(&delta) {
                                let _ = events.unbounded_send(Event::BtwCost {
                                    request_id,
                                    cost: formatted,
                                });
                            }
                        }
                    }
                }
                _ => {}
            }
            Ok(())
        })
        .await
        .if_request(async |_request: RequestPermissionRequest, responder| {
            // /btw is strictly tool-free; cancel any unexpected permission request.
            responder.respond(RequestPermissionResponse::new(
                RequestPermissionOutcome::Cancelled,
            ))
        })
        .await
        .if_request(async |_request: CreateElicitationRequest, responder| {
            responder.respond(elicitation::decline())
        })
        .await
        .otherwise_ignore()
}

pub(super) fn cancel_active_btw(
    active: &mut Option<ActiveBtw>,
    pending_cancel: &mut Option<oneshot::Sender<()>>,
    connection: &ConnectionTo<Agent>,
    features: &SessionFeatures,
    non_child_sessions: &NonChildSessions,
    cleanups: &mut FuturesUnordered<BtwCleanupFuture>,
) {
    if let Some(cancel) = pending_cancel.take() {
        let _ = cancel.send(());
    }
    if let Some(mut btw) = active.take() {
        let _ = connection.send_notification(CancelNotification::new(btw.session_id().clone()));
        btw.cancel_requested = true;
        cleanups.push(spawn_btw_cleanup(
            btw,
            connection.clone(),
            features,
            non_child_sessions.clone(),
            false,
        ));
    }
}
