use std::path::PathBuf;

use agent_client_protocol::Error;
use agent_client_protocol::v1::schema::{
    AuthMethodId, AuthenticateRequest, CancelNotification, CloseSessionRequest, ContentBlock,
    CursorId, ForkSessionRequest, ListProvidersRequest, ListSessionsRequest, PromptRequest,
    SessionConfigId, SessionConfigOptionCategory, SessionConfigOptionValue, SessionId,
    SetSessionConfigOptionRequest, SetSessionTitleRequest,
};
use futures::FutureExt;
use futures::channel::oneshot;
use serde_json::{Map, Value, json};

use super::btw::{cancel_active_btw, spawn_btw_start};
use super::rpc::{delete_session, flush_prompts, provider_call, request_error};
#[cfg(not(target_family = "wasm"))]
use super::rpc::{only_active_session, prune_for_quit};
use super::tools::sanitize_title;
use super::types::ProviderList;
use super::{Action, Event, ModelChange, SessionPage, SessionRunner, send_fork_request};

impl SessionRunner<'_> {
    pub(super) async fn handle_action(&mut self, action: Action) -> Result<(), Error> {
        match action {
            #[cfg(not(target_family = "wasm"))]
            Action::McpAuthenticate { name, action } => {
                let provider = self.provider.clone();
                self.mcp_jobs.push(
                    async move {
                        let result = provider.authenticate(&name, action).await;
                        Event::McpAuthenticated {
                            name,
                            action,
                            result,
                        }
                    }
                    .boxed_local(),
                );
            }
            #[cfg(not(target_family = "wasm"))]
            Action::McpTools(name) => {
                let provider = self.provider.clone();
                self.mcp_jobs.push(
                    async move {
                        let result = provider.tools(&name).await;
                        Event::McpTools { name, result }
                    }
                    .boxed_local(),
                );
            }
            Action::Prompt { id, prompt } => self.session.send_tracked_prompt(
                id,
                prompt.into_blocks(),
                self.prompt_result_tx.clone(),
            )?,
            Action::Cancel => {
                self.session
                    .connection()
                    .send_notification(CancelNotification::new(
                        self.session.session_id().clone(),
                    ))?;
            }
            Action::CancelSubagent(child_session_id) => {
                self.session
                    .connection()
                    .send_notification(CancelNotification::new(SessionId::new(child_session_id)))?;
            }
            Action::TellSubagent { session_id, text } => {
                let told_tx = self.told_tx.clone();
                let prompt = ContentBlock::from(format!("/tell {session_id} {text}"));
                self.session
                    .connection()
                    .send_request(PromptRequest::new(
                        self.session.session_id().clone(),
                        vec![prompt],
                    ))
                    .on_receiving_result(async move |result| {
                        let _ = told_tx.unbounded_send(Event::SubagentTold {
                            session_id,
                            text,
                            result: result.map(drop).map_err(|error| request_error(&error)),
                        });
                        Ok(())
                    })?;
            }
            Action::StopAgentShell { prompt } => {
                let told_tx = self.told_tx.clone();
                self.session
                    .connection()
                    .send_request(PromptRequest::new(
                        self.session.session_id().clone(),
                        vec![ContentBlock::from(prompt)],
                    ))
                    .on_receiving_result(async move |result| {
                        if let Err(error) = result {
                            let _ = told_tx.unbounded_send(Event::Warning(format!(
                                "The command was not stopped: {}",
                                request_error(&error)
                            )));
                        }
                        Ok(())
                    })?;
            }
            Action::SetOption {
                id,
                value,
                category,
                model_change,
            } => {
                self.handle_set_option(id, value, category, model_change)
                    .await;
            }
            Action::ListSessions {
                request_id,
                cursor,
                cwd,
            } => self.handle_list_sessions(request_id, cursor, cwd).await,
            Action::PrepareSwitch(target) => {
                let result = flush_prompts(self.session.connection())
                    .await
                    .map(|()| target)
                    .map_err(|error| request_error(&error));
                self.send_event(Event::SwitchPrepared(result));
            }
            #[cfg(not(target_family = "wasm"))]
            Action::CheckQuit | Action::StopForQuit | Action::PruneForQuit { .. } => {
                self.handle_quit_action(action).await;
            }
            Action::CloseSession(id) => self.handle_close_session(id).await,
            Action::DeleteSession(id) => self.handle_delete_session(id).await,
            Action::SetSessionTitle { id, title } => self.handle_set_session_title(id, title).await,
            Action::ForkSession { cursor_id } => self.handle_fork_session(cursor_id).await,
            Action::AskBtw {
                request_id,
                question,
            } => self.handle_ask_btw(request_id, question),
            Action::CancelBtw => {
                self.btw_active_request = None;
                let connection = self.session.connection().clone();
                cancel_active_btw(
                    &mut self.btw,
                    &mut self.btw_start_cancel,
                    &connection,
                    &self.features,
                    &self.non_child_sessions,
                    &mut self.btw_cleanups,
                );
            }
            Action::ListProviderRoutes
            | Action::SetProviderRoute(_)
            | Action::DisableProviderRoute(_)
                if self.features.provider_routing =>
            {
                self.handle_provider_route_action(action).await;
            }
            Action::ListProviders | Action::SaveProvider(_) | Action::RemoveProvider(_)
                if self.features.provider_editor =>
            {
                self.handle_provider_editor_action(action).await;
            }
            Action::Authenticate { method_id } => {
                if let Some(previous) = self.auth_cancel.take() {
                    let _ = previous.cancel();
                }
                let sent = self
                    .session
                    .connection()
                    .send_request(AuthenticateRequest::new(AuthMethodId::new(
                        method_id.clone(),
                    )));
                self.auth_cancel = Some(sent.cancellation_handle());
                self.auth_jobs.push(
                    async move {
                        let result = sent
                            .block_task()
                            .await
                            .map(|_| ())
                            .map_err(|error| request_error(&error));
                        Event::Authenticated { method_id, result }
                    }
                    .boxed_local(),
                );
            }
            Action::SubmitApiKey(submission) => {
                let services = self.services.clone();
                self.auth_jobs.push(
                    async move { super::submit_remote_key(&services, submission).await }
                        .boxed_local(),
                );
            }
            Action::CancelAuthenticate => {
                if let Some(handle) = self.auth_cancel.take() {
                    let _ = handle.cancel();
                }
            }
            _ => {}
        }
        Ok(())
    }

    async fn handle_set_option(
        &self,
        id: SessionConfigId,
        value: SessionConfigOptionValue,
        category: SessionConfigOptionCategory,
        model_change: Option<ModelChange>,
    ) {
        let option_id = id.clone();
        let mut request =
            SetSessionConfigOptionRequest::new(self.session.session_id().clone(), id, value);
        if matches!(model_change, Some(ModelChange::Provider)) {
            request.meta = Some(Map::from_iter([(
                "hrns/model/automatic".into(),
                Value::Bool(true),
            )]));
        }
        let reply = self
            .session
            .connection()
            .send_request(request)
            .block_task()
            .await;
        let result = match reply {
            Ok(reply) => {
                let options = reply.config_options;
                #[cfg(not(target_family = "wasm"))]
                let options = if let Some(profile) = &self.services.model_options_profile {
                    match category {
                        SessionConfigOptionCategory::Model => {
                            profile
                                .restore(
                                    self.session.connection(),
                                    self.session.session_id(),
                                    options,
                                    &self.events,
                                )
                                .await
                        }
                        SessionConfigOptionCategory::ThoughtLevel
                        | SessionConfigOptionCategory::ModelConfig => {
                            profile.remember(&options, &option_id, &self.events).await;
                            options
                        }
                        _ => options,
                    }
                } else {
                    options
                };
                #[cfg(target_family = "wasm")]
                let _ = category;
                Ok(options)
            }
            Err(error) => Err(request_error(&error)),
        };
        let event = match (model_change, result) {
            (Some(change), result) => Event::ModelSelected { change, result },
            (None, result) => Event::ConfigOptionSet {
                id: option_id,
                result,
            },
        };
        self.send_event(event);
    }

    async fn handle_list_sessions(
        &self,
        request_id: u64,
        cursor: Option<String>,
        cwd: Option<PathBuf>,
    ) {
        let result = if !self.features.list_supported {
            Err("The agent does not advertise session listing".into())
        } else {
            self.session
                .connection()
                .send_request(ListSessionsRequest::new().cursor(cursor).cwd(cwd))
                .block_task()
                .await
                .map(|page| SessionPage {
                    items: page.sessions,
                    cursor: page.next_cursor,
                })
                .map_err(|error| request_error(&error))
        };
        self.send_event(Event::Sessions { request_id, result });
    }

    #[cfg(not(target_family = "wasm"))]
    async fn handle_quit_action(&self, action: Action) {
        match action {
            Action::CheckQuit => {
                let result = tokio::time::timeout(
                    std::time::Duration::from_secs(5),
                    only_active_session(self.session.connection(), self.session.session_id()),
                )
                .await
                .map_err(|_| "Timed out checking running sessions".to_owned())
                .and_then(|result| result.map_err(|error| request_error(&error)));
                self.send_event(Event::QuitChecked(result));
            }
            Action::StopForQuit => {
                let result = self
                    .session
                    .connection()
                    .send_request(CloseSessionRequest::new(self.session.session_id().clone()))
                    .block_task()
                    .await
                    .map(|_| ())
                    .map_err(|error| request_error(&error));
                self.send_event(Event::QuitStopped(result));
            }
            Action::PruneForQuit { discard } => {
                let _ = tokio::time::timeout(
                    std::time::Duration::from_secs(5),
                    prune_for_quit(
                        self.session.connection(),
                        self.session.session_id(),
                        &self.cwd,
                        discard,
                        self.features.delete_supported,
                    ),
                )
                .await;
                self.send_event(Event::QuitDeleted);
            }
            _ => {}
        }
    }

    async fn handle_close_session(&self, id: String) {
        let event = if !self.features.close_supported {
            Event::Error("The agent does not advertise session/close".into())
        } else {
            match self
                .session
                .connection()
                .send_request(CloseSessionRequest::new(id.clone()))
                .block_task()
                .await
            {
                Ok(_) => Event::SessionClosed(id),
                Err(error) => Event::Error(request_error(&error)),
            }
        };
        self.send_event(event);
    }

    async fn handle_delete_session(&self, id: String) {
        let result = if self.features.delete_supported {
            delete_session(self.session.connection(), id.clone()).await
        } else {
            Err("The agent does not advertise session/delete".into())
        };
        self.send_event(Event::SessionDeleteResult { id, result });
    }

    async fn handle_set_session_title(&self, id: String, title: String) {
        let result = if self.features.title_supported {
            self.session
                .connection()
                .send_request(SetSessionTitleRequest::new(id.clone(), title))
                .block_task()
                .await
                .map_err(|error| request_error(&error))
                .and_then(|response| {
                    let title = sanitize_title(response.title);
                    if title.is_empty() {
                        Err("The agent returned a blank title".into())
                    } else {
                        Ok(title)
                    }
                })
        } else {
            Err("The agent does not advertise session/set_title".into())
        };
        self.send_event(Event::SessionTitleResult { id, result });
    }

    async fn handle_fork_session(&mut self, cursor_id: Option<String>) {
        if !self.features.fork_supported {
            self.send_event(Event::SessionForkFailed(
                "The agent does not advertise session/fork".into(),
            ));
            return;
        }
        let mut request = ForkSessionRequest::new(self.session.session_id().clone(), &self.cwd)
            .mcp_servers(self.mcp_servers.clone());
        if let Some(cursor_id) = cursor_id {
            request = request.cursor_id(CursorId::new(cursor_id));
        }
        match send_fork_request(self.session.connection(), request, &self.non_child_sessions).await
        {
            Ok((handle, response)) => {
                let previous_session_id = self.session.session_id().to_string();
                let session_id = response.session_id.to_string();
                let previous_connection = self.session.connection().clone();
                self.btw_active_request = None;
                cancel_active_btw(
                    &mut self.btw,
                    &mut self.btw_start_cancel,
                    &previous_connection,
                    &self.features,
                    &self.non_child_sessions,
                    &mut self.btw_cleanups,
                );
                self.non_child_sessions
                    .replace_parent(&previous_session_id, session_id.clone());
                self.session = handle;
                let (prompt_result_tx, prompt_result_rx) = futures::channel::mpsc::unbounded();
                self.prompt_result_tx = prompt_result_tx;
                self.prompt_result_rx = prompt_result_rx;
                self.tools.clear();
                self.child_tools.clear();
                self.permissions.clear();
                self.elicitations.clear();
                #[cfg(not(target_family = "wasm"))]
                if let Ok(mut io) = self.io.lock() {
                    io.reset_session(session_id.clone());
                }
                let super::rpc::SessionMeta {
                    skills,
                    subagents,
                    execution,
                } = super::rpc::extract_session_meta(response.meta);
                self.send_event(Event::SessionForked {
                    session: session_id,
                    options: response.config_options,
                    skills,
                    subagents,
                    execution,
                });
            }
            Err(error) => {
                self.send_event(Event::SessionForkFailed(request_error(&error)));
            }
        }
    }

    fn handle_ask_btw(&mut self, request_id: u64, question: String) {
        if !self.features.fork_supported {
            self.send_event(Event::BtwError {
                request_id,
                message: "The agent does not advertise session/fork".into(),
            });
            return;
        }
        let connection = self.session.connection().clone();
        self.btw_active_request = Some(request_id);
        cancel_active_btw(
            &mut self.btw,
            &mut self.btw_start_cancel,
            &connection,
            &self.features,
            &self.non_child_sessions,
            &mut self.btw_cleanups,
        );
        let (cancel_tx, cancel_rx) = oneshot::channel();
        self.btw_start_cancel = Some(cancel_tx);
        self.btw_starts.push(spawn_btw_start(
            request_id,
            question,
            self.session.session_id().clone(),
            self.cwd.clone(),
            connection,
            self.features.close_supported,
            self.features.delete_supported,
            self.non_child_sessions.clone(),
            cancel_rx,
        ));
    }

    async fn handle_provider_route_action(&self, action: Action) {
        match action {
            Action::ListProviderRoutes => {
                let result = self
                    .session
                    .connection()
                    .send_request(ListProvidersRequest::new())
                    .block_task()
                    .await
                    .map(|reply| reply.providers)
                    .map_err(|error| request_error(&error));
                self.send_event(Event::ProviderRoutes(result));
            }
            Action::SetProviderRoute(request) => {
                let event = match self
                    .session
                    .connection()
                    .send_request(request)
                    .block_task()
                    .await
                {
                    Ok(_) => Event::CommandStatus("Provider route updated".into()),
                    Err(error) => Event::Error(request_error(&error)),
                };
                self.send_event(event);
            }
            Action::DisableProviderRoute(request) => {
                let event = match self
                    .session
                    .connection()
                    .send_request(request)
                    .block_task()
                    .await
                {
                    Ok(_) => Event::CommandStatus("Provider route disabled".into()),
                    Err(error) => Event::Error(request_error(&error)),
                };
                self.send_event(event);
            }
            _ => {}
        }
    }

    async fn handle_provider_editor_action(&self, action: Action) {
        match action {
            Action::ListProviders => {
                let result =
                    provider_call::<ProviderList>(self.session.connection(), "list", json!({}))
                        .await
                        .map(|list| list.providers);
                self.send_event(Event::Providers(result));
            }
            Action::SaveProvider(edit) => {
                let result = provider_call::<Value>(self.session.connection(), "save", edit)
                    .await
                    .map(|_| ());
                self.send_event(Event::ProviderChanged(result));
            }
            Action::RemoveProvider(id) => {
                let result = provider_call::<Value>(
                    self.session.connection(),
                    "remove",
                    json!({ "id": id }),
                )
                .await
                .map(|_| ());
                self.send_event(Event::ProviderChanged(result));
            }
            _ => {}
        }
    }
}
