#[cfg(not(target_family = "wasm"))]
use std::sync::Arc;

#[cfg(not(target_family = "wasm"))]
use agent_client_protocol::JsonRpcResponse;
use agent_client_protocol::v1::SessionMessage;
#[cfg(not(target_family = "wasm"))]
use agent_client_protocol::v1::schema::TerminalId;
use agent_client_protocol::v1::schema::{
    CreateElicitationRequest, CreateElicitationResponse, CreateTerminalRequest,
    CreateTerminalResponse, KillTerminalRequest, KillTerminalResponse, ReadTextFileRequest,
    ReadTextFileResponse, ReleaseTerminalRequest, ReleaseTerminalResponse,
    RequestPermissionRequest, RequestPermissionResponse, SessionNotification, StopReason,
    TerminalOutputRequest, TerminalOutputResponse, WaitForTerminalExitRequest,
    WaitForTerminalExitResponse, WriteTextFileRequest, WriteTextFileResponse,
};
use agent_client_protocol::{Dispatch, Error, Responder, util::MatchDispatch};
use futures::FutureExt;
use futures::channel::oneshot;
use serde::Deserialize;

#[cfg(not(target_family = "wasm"))]
use crate::client_io::{ClientIo, ClientIoError};
use crate::elicitation::{self, ElicitationReply};

use super::rpc::request_error;
#[cfg(not(target_family = "wasm"))]
use super::rpc::{exit_status, wait_for_terminal_exit, with_client_io, with_client_io_blocking};
use super::tools::{subagent_stream_update, text_update};
use super::types::{ApprovalScript, ScriptCallSite};
use super::{Event, PermissionChoice, PermissionRequest, SessionRunner, elicitation_session_id};

#[derive(Deserialize)]
struct CodeCallMetadata {
    script_id: String,
    line: Option<usize>,
    end_line: Option<usize>,
    #[serde(default)]
    candidates: Vec<(usize, usize)>,
    #[serde(default)]
    inferred: bool,
}

impl SessionRunner<'_> {
    pub(super) fn handle_prompt_response(
        &self,
        prompt_id: Option<u64>,
        result: Result<agent_client_protocol::v1::schema::PromptResponse, Error>,
    ) {
        let (interrupted, total_tokens, message_id) = match result {
            Ok(response) => {
                let message_id = response
                    .meta
                    .as_ref()
                    .and_then(|meta| meta.get("hrns/prompt/messageId"))
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_owned);
                (
                    response.stop_reason == StopReason::Cancelled,
                    response.usage.map(|usage| usage.total_tokens),
                    message_id,
                )
            }
            Err(error) => {
                self.send_event(Event::Error(request_error(&error)));
                (true, None, None)
            }
        };
        self.send_event(Event::End {
            prompt_id,
            interrupted,
            total_tokens,
            message_id,
        });
    }

    pub(super) async fn handle_update(&mut self, update: SessionMessage) -> Result<(), Error> {
        match update {
            SessionMessage::PromptResponse(result) => {
                self.handle_prompt_response(None, result);
            }
            SessionMessage::Message(dispatch) => {
                self.dispatch_session_message(dispatch.into_raw()).await?;
            }
            _ => {}
        }
        Ok(())
    }

    async fn dispatch_session_message(&mut self, dispatch: Dispatch) -> Result<(), Error> {
        MatchDispatch::new(dispatch)
            .if_notification(async |notification: SessionNotification| {
                if let Some(event) = text_update(notification.update, &mut self.tools) {
                    self.send_event(event);
                }
                Ok(())
            })
            .await
            .if_request(async |request: RequestPermissionRequest, responder| {
                self.enqueue_permission(request, responder);
                Ok(())
            })
            .await
            .if_request(async |request: CreateElicitationRequest, responder| {
                self.enqueue_elicitation(request, responder)
            })
            .await
            .if_request(async |request: ReadTextFileRequest, responder| {
                self.handle_read_text_file(request, responder)
            })
            .await
            .if_request(async |request: WriteTextFileRequest, responder| {
                self.handle_write_text_file(request, responder)
            })
            .await
            .if_request(async |request: CreateTerminalRequest, responder| {
                self.handle_create_terminal(request, responder)
            })
            .await
            .if_request(async |request: TerminalOutputRequest, responder| {
                self.handle_terminal_output(request, responder)
            })
            .await
            .if_request(async |request: WaitForTerminalExitRequest, responder| {
                self.handle_wait_for_terminal_exit(request, responder)
            })
            .await
            .if_request(async |request: KillTerminalRequest, responder| {
                self.handle_kill_terminal(request, responder)
            })
            .await
            .if_request(async |request: ReleaseTerminalRequest, responder| {
                self.handle_release_terminal(request, responder)
            })
            .await
            .otherwise_ignore()
    }

    pub(super) async fn handle_child_dispatch(
        &mut self,
        child_session_id: String,
        dispatch: Dispatch,
    ) -> Result<(), Error> {
        // An update for the active session can arrive on the wire before the client learns
        // the new session id from `session/new` or `session/fork`; route it to the parent.
        if child_session_id == self.session.session_id().0.as_ref() {
            return self.dispatch_session_message(dispatch).await;
        }
        MatchDispatch::new(dispatch)
            .if_notification(async |notification: SessionNotification| {
                let tools = self
                    .child_tools
                    .entry(child_session_id.clone())
                    .or_default();
                if let Some(event) =
                    subagent_stream_update(&child_session_id, notification.update, tools)
                {
                    self.send_event(event);
                }
                Ok(())
            })
            .await
            .if_request(async |request: RequestPermissionRequest, responder| {
                self.enqueue_permission(request, responder);
                Ok(())
            })
            .await
            .if_request(async |request: CreateElicitationRequest, responder| {
                self.enqueue_elicitation(request, responder)
            })
            .await
            .if_request(async |request: ReadTextFileRequest, responder| {
                self.handle_read_text_file(request, responder)
            })
            .await
            .if_request(async |request: WriteTextFileRequest, responder| {
                self.handle_write_text_file(request, responder)
            })
            .await
            .if_request(async |request: CreateTerminalRequest, responder| {
                self.handle_create_terminal(request, responder)
            })
            .await
            .if_request(async |request: TerminalOutputRequest, responder| {
                self.handle_terminal_output(request, responder)
            })
            .await
            .if_request(async |request: WaitForTerminalExitRequest, responder| {
                self.handle_wait_for_terminal_exit(request, responder)
            })
            .await
            .if_request(async |request: KillTerminalRequest, responder| {
                self.handle_kill_terminal(request, responder)
            })
            .await
            .if_request(async |request: ReleaseTerminalRequest, responder| {
                self.handle_release_terminal(request, responder)
            })
            .await
            .otherwise_ignore()
    }

    fn enqueue_permission(
        &mut self,
        request: RequestPermissionRequest,
        responder: Responder<RequestPermissionResponse>,
    ) {
        let (sender, receiver) = oneshot::channel();
        let session_id = request.session_id.to_string();
        let tool_call_id = request.tool_call.tool_call_id.to_string();
        let tools = if session_id == self.session.session_id().0.as_ref() {
            Some(&self.tools)
        } else {
            self.child_tools.get(&session_id)
        };
        let mut state = tools
            .and_then(|tools| tools.get(&tool_call_id))
            .cloned()
            .unwrap_or_default();
        state.apply(&request.tool_call);
        let script = request
            .tool_call
            .meta
            .as_ref()
            .and_then(|meta| meta.get("hrns/code_mode/call"))
            .and_then(|meta| CodeCallMetadata::deserialize(meta).ok())
            .map(|meta| ApprovalScript {
                source: tools
                    .and_then(|tools| tools.get(&meta.script_id))
                    .and_then(super::tools::ToolState::script_source),
                call_sites: meta
                    .line
                    .map(|line| (line, meta.end_line.unwrap_or(line)))
                    .into_iter()
                    .chain(meta.candidates)
                    .filter(|&(line, _)| line > 0)
                    .map(|(line, end_line)| ScriptCallSite {
                        line,
                        end_line: end_line.max(line),
                    })
                    .collect(),
                inferred: meta.inferred,
            });
        if script
            .as_ref()
            .and_then(|script| script.source.as_ref())
            .is_some()
        {
            state.remove_code_excerpt();
        }
        let mut display = state.display();
        let operation = if display.shell {
            "Run"
        } else {
            display.title.as_str()
        };
        let mut title = if display.subject.is_empty() {
            operation.to_owned()
        } else {
            format!("{operation} {}", display.subject)
        };
        if let Some(prefix) = request
            .tool_call
            .fields
            .title
            .as_deref()
            .and_then(leading_bracket_prefix)
            && !title.contains(prefix)
        {
            title = format!("{prefix} {title}");
        }
        title.retain(|ch| !ch.is_control());
        display.prepare_detail();
        self.send_event(Event::Permission(PermissionRequest {
            session_id,
            tool_call_id,
            title,
            kind: request.tool_call.fields.kind,
            detail: display.detail,
            detail_blocks: display.detail_blocks,
            shell: display.shell,
            script,
            options: request
                .options
                .iter()
                .map(|option| PermissionChoice {
                    name: option.name.clone(),
                    kind: option.kind,
                })
                .collect(),
            respond: sender,
        }));
        self.permissions
            .push(async move { (request, responder, receiver.await.ok().flatten()) }.boxed_local());
    }

    fn enqueue_elicitation(
        &mut self,
        request: CreateElicitationRequest,
        responder: Responder<CreateElicitationResponse>,
    ) -> Result<(), Error> {
        let Some(prompt) = elicitation::display(&request) else {
            return responder.respond(elicitation::decline());
        };
        let session_id = elicitation_session_id(&request);
        let (sender, receiver) = oneshot::channel();
        self.send_event(Event::Elicitation {
            session_id,
            prompt,
            respond: sender,
        });
        self.elicitations.push(
            async move {
                (
                    responder,
                    receiver.await.unwrap_or(ElicitationReply::Cancel),
                )
            }
            .boxed_local(),
        );
        Ok(())
    }

    #[cfg(not(target_family = "wasm"))]
    fn spawn_blocking_client_io<T, R>(
        &self,
        responder: Responder<R>,
        operation: impl FnOnce(&mut ClientIo) -> Result<T, ClientIoError> + Send + 'static,
        response: impl FnOnce(T) -> R + Send + 'static,
    ) -> Result<(), Error>
    where
        T: Send + 'static,
        R: JsonRpcResponse + Send + 'static,
    {
        let io = Arc::clone(&self.io);
        self.session.connection().spawn(async move {
            let result = with_client_io_blocking(io, operation).await;
            let _ = match result {
                Ok(value) => responder.respond(response(value)),
                Err(error) => responder.respond_with_error(error),
            };
            Ok(())
        })
    }

    fn handle_read_text_file(
        &self,
        request: ReadTextFileRequest,
        responder: Responder<ReadTextFileResponse>,
    ) -> Result<(), Error> {
        #[cfg(not(target_family = "wasm"))]
        {
            self.spawn_blocking_client_io(
                responder,
                move |io| {
                    io.read(
                        &request.session_id.to_string(),
                        &request.path,
                        request.line,
                        request.limit,
                    )
                },
                ReadTextFileResponse::new,
            )
        }
        #[cfg(target_family = "wasm")]
        {
            let _ = request;
            responder.respond_with_error(Error::method_not_found())
        }
    }

    fn handle_write_text_file(
        &self,
        request: WriteTextFileRequest,
        responder: Responder<WriteTextFileResponse>,
    ) -> Result<(), Error> {
        #[cfg(not(target_family = "wasm"))]
        {
            self.spawn_blocking_client_io(
                responder,
                move |io| {
                    io.write(
                        &request.session_id.to_string(),
                        &request.path,
                        &request.content,
                    )
                },
                |()| WriteTextFileResponse::new(),
            )
        }
        #[cfg(target_family = "wasm")]
        {
            let _ = request;
            responder.respond_with_error(Error::method_not_found())
        }
    }

    fn handle_create_terminal(
        &self,
        request: CreateTerminalRequest,
        responder: Responder<CreateTerminalResponse>,
    ) -> Result<(), Error> {
        #[cfg(not(target_family = "wasm"))]
        {
            self.spawn_blocking_client_io(
                responder,
                move |io| {
                    let env = request
                        .env
                        .iter()
                        .map(|variable| (variable.name.clone(), variable.value.clone()))
                        .collect::<Vec<_>>();
                    io.create_terminal(
                        &request.session_id.to_string(),
                        &request.command,
                        &request.args,
                        &env,
                        request.cwd.as_deref(),
                        request.output_byte_limit,
                    )
                },
                |id| CreateTerminalResponse::new(TerminalId::new(id)),
            )
        }
        #[cfg(target_family = "wasm")]
        {
            let _ = request;
            responder.respond_with_error(Error::method_not_found())
        }
    }

    fn handle_terminal_output(
        &self,
        request: TerminalOutputRequest,
        responder: Responder<TerminalOutputResponse>,
    ) -> Result<(), Error> {
        #[cfg(not(target_family = "wasm"))]
        {
            let result = with_client_io(&self.io, |io| {
                io.terminal_output(
                    &request.session_id.to_string(),
                    &request.terminal_id.to_string(),
                )
            });
            match result {
                Ok((output, truncated, status)) => responder.respond(
                    TerminalOutputResponse::new(output, truncated)
                        .exit_status(status.map(exit_status)),
                ),
                Err(error) => responder.respond_with_error(error),
            }
        }
        #[cfg(target_family = "wasm")]
        {
            let _ = request;
            responder.respond_with_error(Error::method_not_found())
        }
    }

    fn handle_wait_for_terminal_exit(
        &self,
        request: WaitForTerminalExitRequest,
        responder: Responder<WaitForTerminalExitResponse>,
    ) -> Result<(), Error> {
        #[cfg(not(target_family = "wasm"))]
        {
            let io = Arc::clone(&self.io);
            self.session.connection().spawn(async move {
                let session_id = request.session_id.to_string();
                let terminal_id = request.terminal_id.to_string();
                let cancellation = responder.cancellation();
                let result = tokio::select! {
                    biased;
                    _ = cancellation.cancelled() => Err(Error::request_cancelled()),
                    result = wait_for_terminal_exit(&io, &session_id, &terminal_id) => result,
                };
                let _ = match result {
                    Ok(exit) => {
                        responder.respond(WaitForTerminalExitResponse::new(exit_status(exit)))
                    }
                    Err(error) => responder.respond_with_error(error),
                };
                Ok(())
            })
        }
        #[cfg(target_family = "wasm")]
        {
            let _ = request;
            responder.respond_with_error(Error::method_not_found())
        }
    }

    fn handle_kill_terminal(
        &self,
        request: KillTerminalRequest,
        responder: Responder<KillTerminalResponse>,
    ) -> Result<(), Error> {
        #[cfg(not(target_family = "wasm"))]
        {
            self.spawn_blocking_client_io(
                responder,
                move |io| {
                    io.kill_terminal(
                        &request.session_id.to_string(),
                        &request.terminal_id.to_string(),
                    )
                },
                |()| KillTerminalResponse::new(),
            )
        }
        #[cfg(target_family = "wasm")]
        {
            let _ = request;
            responder.respond_with_error(Error::method_not_found())
        }
    }

    fn handle_release_terminal(
        &self,
        request: ReleaseTerminalRequest,
        responder: Responder<ReleaseTerminalResponse>,
    ) -> Result<(), Error> {
        #[cfg(not(target_family = "wasm"))]
        {
            self.spawn_blocking_client_io(
                responder,
                move |io| {
                    io.release_terminal(
                        &request.session_id.to_string(),
                        &request.terminal_id.to_string(),
                    )
                },
                |()| ReleaseTerminalResponse::new(),
            )
        }
        #[cfg(target_family = "wasm")]
        {
            let _ = request;
            responder.respond_with_error(Error::method_not_found())
        }
    }
}

fn leading_bracket_prefix(title: &str) -> Option<&str> {
    let rest = title.strip_prefix('[')?;
    let end = rest.find("] ")?;
    (end > 0).then_some(&title[..=end + 1])
}
