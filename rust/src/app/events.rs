use agent_client_protocol::v1::schema::ToolKind;

use crate::acp::{
    CursorAnchorKind, CursorEvent, Event, PermissionRequest, PlanUpdateEvent, SubagentStreamEvent,
};
use crate::attachments::MAX_PROMPT_BYTES;
use crate::elicitation::ElicitationState;
use crate::mcp_types::ConsentDecision;
use crate::preferences::{ApprovalKey, ApprovalMode};
use crate::transcript::Role;

use super::picker;
use super::{App, PendingApproval, PendingElicitation, PendingMcpConsent};

impl App {
    pub fn event(&mut self, event: Event) {
        if matches!(
            &event,
            Event::UserChunk { .. }
                | Event::Chunk { .. }
                | Event::Thought(_)
                | Event::Tool { .. }
                | Event::Plan(PlanUpdateEvent::Upsert { .. })
        ) {
            self.prompted = true;
        }
        match event {
            Event::Ready {
                session,
                approval_scope,
                workspace,
                remote,
                client_io,
                attachments_supported,
                loaded,
                load_supported,
                fork_supported,
                close_supported,
                delete_supported,
                title_supported,
                prompt_echo_supported,
                managed_sessions,
                provider_editor,
                provider_routing,
                terminal_auth,
                auth_methods,
                execution,
            } => {
                let key = ApprovalKey::new(&approval_scope, &session);
                self.approval_scope = Some(approval_scope);
                self.approval_mode = if let Some(mode) =
                    crate::options::permissions_value(&self.options).and_then(ApprovalMode::parse)
                {
                    mode
                } else if loaded {
                    key.load()
                } else {
                    ApprovalMode::Ask
                };
                self.approval_preference = Some(key);
                self.transcript.commit_replay();
                self.features = super::AgentFeatures {
                    attachments: attachments_supported,
                    load: load_supported,
                    fork: fork_supported,
                    close: close_supported,
                    delete: delete_supported,
                    title: title_supported,
                    prompt_echo: prompt_echo_supported,
                    managed_sessions,
                    provider_editor,
                    provider_routing,
                    terminal_auth,
                };
                self.forking = false;
                self.fork_trim_entries = None;
                self.auth_methods = auth_methods;
                self.loaded = loaded;
                if !loaded {
                    self.session_title = None;
                }
                self.workspace = Some(workspace);
                self.remote = remote;
                self.client_io = client_io;
                let session_changed = self.session.as_deref() != Some(&session);
                if !loaded || session_changed {
                    let details = self
                        .session_details
                        .get(&session)
                        .copied()
                        .unwrap_or(self.preferences.details);
                    self.transcript.set_details_mode(details);
                }
                if session_changed {
                    self.pending_prompts.clear();
                    self.close_btw();
                    self.child_sessions.clear();
                    self.selected_provider = None;
                    if self.features.managed_sessions {
                        self.restore_session_input(&session);
                    } else if self.session.is_some() {
                        self.clear_queue_for_switch();
                    }
                    self.reset_plans();
                } else if loaded {
                    self.plans.clear();
                }
                let replay_plans = std::mem::take(&mut self.replay_plans);
                for update in replay_plans {
                    self.update_plan(update);
                }
                if loaded && self.plans.is_empty() && !self.plan_panel.manual_open {
                    self.close_plan();
                    self.plan_panel.auto_opened = false;
                }
                self.session = Some(session);
                if let Some(state) = execution {
                    self.event(Event::Execution(state));
                }
                self.committed_entries = if self.remote_busy() {
                    self.transcript.last_user_entry_index().unwrap_or(0)
                } else {
                    self.transcript.entry_count()
                };
                self.ready = true;
                self.status = "Connected";
                self.load_waiting_sessions();
                self.refresh_completion();
                self.activity.push_back("connected".into());
                self.trim_activity();
                if self.provider_model_missing() {
                    self.activate_provider_model();
                }
                self.update_execution();
                self.connection_change_ready();
                self.flush_queue();
            }
            Event::Execution(state) => {
                let matches = self
                    .session
                    .as_ref()
                    .is_none_or(|id| *id == state.session_id);
                let newer = self.execution.as_ref().is_none_or(|old| {
                    old.session_id != state.session_id || old.revision < state.revision
                });
                if matches && newer {
                    self.execution = Some(state);
                    self.update_execution();
                }
            }
            Event::ModelSelected { change, result } => self.model_selected(change, result),
            Event::ConfigOptionSet { id, result } => {
                let is_code_mode = id.0.as_ref() == crate::options::CODE_MODE_CONFIG_ID;
                let requested = if is_code_mode {
                    self.pending_code_modes.pop_front()
                } else {
                    None
                };
                match result {
                    Ok(options) => {
                        let confirmed = requested
                            .filter(|req| crate::options::code_mode(&options) == Some(req.enabled));
                        let saving_default = confirmed.is_some_and(|req| req.save);
                        if let Some(req) = confirmed {
                            if req.save {
                                #[cfg(not(target_family = "wasm"))]
                                self.save_code_mode_default(req.enabled, true);
                            } else if let Some(session) = &self.session {
                                self.session_code_mode_override.insert(session.clone());
                            }
                        }
                        self.event(Event::Options(options));
                        if is_code_mode && self.pending_code_modes.is_empty() {
                            if saving_default {
                                self.command_status = Some("Saving Code Mode default…".into());
                            } else {
                                self.command_status =
                                    crate::options::code_mode(&self.options).map(|enabled| {
                                        let mode = if enabled { "on" } else { "off" };
                                        format!(
                                            "Code Mode {mode} · this session · applies next turn"
                                        )
                                    });
                            }
                        }
                    }
                    Err(error) => {
                        if is_code_mode {
                            self.command_status = None;
                        }
                        self.event(Event::Error(error));
                    }
                }
                if is_code_mode && !self.pending_code_modes.is_empty() {
                    self.command_status = Some("Changing Code Mode…".into());
                }
            }
            Event::Options(options) => {
                self.update_options(options);
                if self.ready
                    && (self.take_provider_login_refresh() || self.provider_model_missing())
                {
                    self.activate_provider_model();
                }
                self.flush_queue();
            }
            Event::Sessions { request_id, result } => self.sessions_received(request_id, result),
            Event::SwitchPrepared(result) => {
                self.preparing_switch = false;
                match result {
                    Ok(target) => self.connect_session(target),
                    Err(error) => {
                        self.transcript.push(Role::Error, error);
                        self.flush_queue();
                    }
                }
            }
            #[cfg(not(target_family = "wasm"))]
            Event::QuitChecked(_) | Event::QuitStopped(_) | Event::QuitDeleted => {}
            Event::AgentCommands(commands) => {
                self.commands = commands;
                self.refresh_completion();
            }
            Event::Compaction(event) => {
                let activity = match event.status {
                    crate::acp::CompactionPhase::InProgress => "compacting context",
                    crate::acp::CompactionPhase::Completed => "context compacted",
                    crate::acp::CompactionPhase::Failed => "compaction failed",
                    crate::acp::CompactionPhase::Cancelled => "compaction cancelled",
                };
                self.activity.push_back(activity.into());
                self.trim_activity();
                let context_tokens = self.usage.context.map(|(used, _)| used);
                self.transcript.compaction(event, context_tokens);
            }
            Event::CompactionSummaryChunk { id, text } => {
                self.transcript.compaction_summary_chunk(&id, text);
            }
            Event::Skills(skills) => {
                self.skills = skills;
                if let Some(picker) = &mut self.picker
                    && matches!(picker.source, picker::Source::Skills)
                {
                    picker.selected = 0;
                }
                self.refresh_completion();
            }
            Event::SubAgents(subagents) => {
                self.subagents = subagents;
                if let Some(picker) = &mut self.picker
                    && matches!(picker.source, picker::Source::SubAgents)
                {
                    picker.selected = 0;
                }
                self.refresh_completion();
            }
            Event::SessionTitle(title) => {
                if let (Some(id), Some(title)) = (self.session.clone(), title.clone()) {
                    self.update_agent_session_title(&id, title);
                }
                self.session_title = title;
            }
            Event::Mode(mode) => self.mode = Some(mode),
            Event::AuthRequired { methods, respond } => {
                self.auth_methods = methods.clone();
                self.show_auth_required(methods, respond);
            }
            Event::Authenticated { method_id, result } => {
                self.auth_completed(method_id, result);
                self.flush_queue();
            }
            Event::Providers(result) => self.provider_list(result),
            Event::ProviderRoutes(result) => self.provider_routes(result),
            Event::ProviderChanged(result) => self.provider_changed(result),
            Event::LoadingAttachment => self.attachment_reads += 1,
            Event::Attachment(attachment) => {
                self.attachment_reads = self.attachment_reads.saturating_sub(1);
                match attachment {
                    Ok(attachment) => {
                        let staged: usize = self.attachments.iter().map(|item| item.size).sum();
                        if staged.saturating_add(attachment.size) > MAX_PROMPT_BYTES {
                            self.transcript.push(
                                Role::Error,
                                "Attachments exceed the ACP prompt limit".into(),
                            );
                        } else if !self
                            .attachments
                            .iter()
                            .any(|item| item.name == attachment.name)
                        {
                            self.command_status = Some(format!("Attached {}", attachment.name));
                            self.attachments.push(*attachment);
                        } else {
                            self.command_status =
                                Some(format!("{} is already attached", attachment.name));
                        }
                    }
                    Err(error) => {
                        self.transcript.push(Role::Error, error);
                    }
                }
                self.flush_queue();
            }
            Event::Plan(update) => {
                if self.ready {
                    self.update_plan(update);
                } else {
                    self.replay_plans.push(update);
                }
            }
            Event::Usage { context, cost } => {
                if let Some((used, _)) = context {
                    self.transcript.compaction_context_after(used);
                }
                self.usage.context = context;
                // Preserve the last reported cost when a context-only UsageUpdate omits it;
                // session and model switches clear `self.usage` explicitly.
                if cost.is_some() {
                    self.usage.cost = cost;
                }
            }
            Event::Diff {
                request,
                session,
                result,
            } => {
                if self.pending_diff_request == Some(request) {
                    self.pending_diff_request = None;
                    if self.command_status.as_deref() == Some(super::DIFF_READING_STATUS) {
                        self.command_status = None;
                    }
                    if self.ready && self.session.as_deref() == session.as_deref() {
                        match result {
                            Ok(output) => self.transcript.push_diff(output),
                            Err(error) => self.transcript.push(
                                Role::Error,
                                format!("Could not read working tree changes: {error}"),
                            ),
                        }
                    }
                }
            }
            Event::Shell { id, update } => self.shell_update(id, update),
            Event::SessionClosed(id) => {
                self.command_status =
                    Some(format!("Closed session {id}; the agent keeps its history"));
                if self.session.as_deref() == Some(&id) {
                    self.ending_current_session = false;
                    self.new_session();
                }
                self.flush_queue();
            }
            Event::SessionDeleteResult { id, result } => self.session_delete_result(id, result),
            Event::SessionTitleResult { id, result } => self.session_title_result(id, result),
            Event::SessionForked {
                session,
                options,
                skills,
                subagents,
                execution,
            } => {
                self.forking = false;
                if let Some(trim_to) = self.fork_trim_entries.take() {
                    self.transcript.truncate_entries(trim_to);
                    if trim_to == 0 {
                        self.prompted = false;
                    }
                }
                self.committed_entries = self.transcript.entry_count();
                self.turns = 0;
                self.pending_prompts.clear();
                self.clear_approvals();
                self.elicitations.retain(|pending| !pending.session_scoped);
                self.clear_cursors();
                if let Some(options) = options {
                    self.update_options(options);
                }
                if let Some(scope) = &self.approval_scope {
                    let key = ApprovalKey::new(scope, &session);
                    if let Some(mode) = crate::options::permissions_value(&self.options)
                        .and_then(ApprovalMode::parse)
                    {
                        self.approval_mode = mode;
                    }
                    self.approval_preference = Some(key);
                }
                if !skills.is_empty() {
                    self.skills = skills;
                }
                if !subagents.is_empty() {
                    self.subagents = subagents;
                }
                if self.features.managed_sessions {
                    self.restore_session_input(&session);
                } else {
                    self.clear_queue_for_switch();
                }
                self.close_btw();
                self.child_sessions.clear();
                self.selected_provider = None;
                self.loaded = true;
                if let Some(mode) = self
                    .session
                    .as_deref()
                    .and_then(|previous| self.session_details.get(previous).copied())
                {
                    self.session_details.insert(session.clone(), mode);
                }
                if self
                    .session
                    .as_deref()
                    .is_some_and(|previous| self.session_code_mode_override.contains(previous))
                {
                    self.session_code_mode_override.insert(session.clone());
                }
                self.session = Some(session.clone());
                self.execution = None;
                self.status = "Connected";
                if let Some(state) = execution {
                    self.event(Event::Execution(state));
                }
                self.transcript.push(
                    Role::Note,
                    format!("Forked session ({session}). You can continue here."),
                );
                self.activity.push_back("forked session".into());
                self.trim_activity();
                self.refresh_completion();
                self.update_execution();
                self.flush_queue();
            }
            Event::SessionForkFailed(error) => {
                self.forking = false;
                self.fork_trim_entries = None;
                if self.ready {
                    self.status = if self.turns > 0 {
                        "Streaming"
                    } else {
                        "Connected"
                    };
                    self.update_execution();
                }
                self.transcript
                    .push(Role::Error, format!("Could not fork session: {error}"));
                self.flush_queue();
            }
            Event::Cursor(cursor) => self.handle_cursor(cursor),
            Event::BtwChunk { request_id, text } => self.btw_chunk(request_id, text),
            Event::BtwNotice { request_id, notice } => self.btw_notice(request_id, notice),
            Event::BtwCost { request_id, cost } => self.btw_cost(request_id, cost),
            Event::BtwFinished {
                request_id,
                cancelled,
            } => self.btw_finished(request_id, cancelled),
            Event::BtwError {
                request_id,
                message,
            } => self.btw_error(request_id, message),
            Event::Tool { id, display } => {
                self.activity.push_back(format!(
                    "{} · {}",
                    crate::acp::status_label(display.status),
                    display.name
                ));
                self.trim_activity();
                if let Some(child_id) = display.subagent_session_id.clone() {
                    self.child_sessions.link_tool_call(&id, &child_id);
                    self.transcript.tool(id.clone(), display, self.turns > 0);
                    self.refresh_inline_subagent_card(&id, &child_id);
                } else {
                    self.transcript.tool(id, display, self.turns > 0);
                }
            }
            Event::SubagentUpdated(event) => self.handle_subagent_updated(event),
            Event::SubagentTold {
                session_id,
                text,
                result,
            } => self.handle_subagent_told(&session_id, text, result),
            Event::SubagentStream { session_id, event } => {
                if !self.transcript.replaying() || !matches!(event, SubagentStreamEvent::Notice(_))
                {
                    self.handle_subagent_stream(session_id, event);
                }
            }
            Event::UserChunk {
                text,
                message_id,
                separate_block,
            } => {
                let replaying = self.transcript.replaying();
                if !replaying && self.turns == 0 && !self.remote_busy() {
                    self.committed_entries = self.transcript.entry_count();
                }
                if self.show_shell_chunk(&text, message_id.as_deref()) {
                    return;
                }
                let started =
                    self.transcript
                        .append_user_chunk(text, message_id.clone(), separate_block);
                if !replaying && started {
                    self.consume_pending_echo(message_id.as_deref());
                }
            }
            Event::Chunk { text, message_id } => {
                self.transcript.append_agent_chunk(text, message_id);
            }
            Event::Thought(text) => self.transcript.append_thought(text, self.turns > 0),
            Event::CommandStatus(text) => self.command_status = Some(text),
            Event::Notice(notice) => {
                if !self.transcript.replaying() {
                    self.child_sessions.show_notice_to_senders(&notice);
                    self.transcript.push_notice(notice);
                }
            }
            Event::Warning(text) => self.transcript.push(Role::Warning, text),
            Event::Error(text) => {
                if !self.ready {
                    self.transcript.cancel_replay();
                }
                self.transcript.push(Role::Error, text);
                if self.ending_current_session {
                    self.ending_current_session = false;
                    self.flush_queue();
                }
            }
            Event::End {
                prompt_id,
                interrupted,
                total_tokens,
                message_id,
            } => {
                self.transcript.finish_actions();
                if let Some(tokens) = total_tokens {
                    self.usage.last_tokens = Some(tokens);
                }
                self.turns = self.turns.saturating_sub(1);
                if self.features.prompt_echo {
                    let restore = interrupted && self.status == "Cancelling";
                    self.finish_pending_prompt(prompt_id, message_id.as_deref(), restore);
                }
                if self.turns == 0 {
                    self.pending_prompts.clear();
                    self.committed_entries = self.transcript.entry_count();
                    self.clear_approvals();
                    self.elicitations.retain(|pending| !pending.session_scoped);
                    self.status = "Connected";
                    self.update_execution();
                    self.flush_queue();
                }
                self.activity.push_back(if interrupted {
                    "turn cancelled".into()
                } else {
                    "turn complete".into()
                });
                self.trim_activity();
            }
            Event::Disconnected => {
                self.connection_change_lost();
                self.transcript.finish_actions();
                self.approval_mode = ApprovalMode::Ask;
                self.approval_preference = None;
                self.preparing_switch = false;
                self.forking = false;
                self.fork_trim_entries = None;
                self.committed_entries = self.transcript.entry_count();
                self.clear_cursors();
                self.ending_current_session = false;
                self.model_change_pending = false;
                self.pending_code_modes.clear();
                self.open_agents_after_delete = None;
                self.agents_delete_interrupted();
                self.agents_rename_interrupted();
                // A browsed tab lists through its own connection, which is still open.
                if self.agents_on_chat_tab() {
                    self.sessions_received(
                        self.session_request,
                        Err("Disconnected from the agent".into()),
                    );
                }
                self.replay_plans.clear();
                if !self
                    .interrupt_api_key_login("API-key sign-in ended when the connection closed.")
                {
                    self.providers = None;
                }
                if let Some(modal) = &mut self.btw
                    && modal.streaming
                {
                    modal.fail("Disconnected from the agent".into());
                }
                if self.transcript.cancel_replay() {
                    self.transcript
                        .push(Role::Warning, "The session did not finish loading".into());
                }
                self.ready = false;
                self.turns = 0;
                self.pending_prompts.clear();
                self.cancel_pending_diff();
                self.execution = None;
                self.clear_approvals();
                self.elicitations.clear();
                self.mcp_consent.clear();
                self.status = "Disconnected";
                self.refresh_completion();
                self.activity.push_back("disconnected".into());
                self.trim_activity();
            }
            Event::StartFailed(reason) => {
                self.transcript.cancel_replay();
                self.event(Event::Disconnected);
                self.start_failed(reason);
            }
            Event::BrowseReady { generation, info } => self.browse_ready(generation, info),
            Event::BrowseFailed { generation, error } => self.browse_failed(generation, error),
            Event::ConnectionChanged {
                label: destination,
                profile,
            } => {
                let previous = std::mem::replace(&mut self.profile, profile);
                self.approval_mode = ApprovalMode::Ask;
                self.approval_preference = None;
                self.mcp_grants.clear();
                self.cancel_pending_diff();
                self.destination = destination;
                self.workspace = None;
                self.session = None;
                self.session_title = None;
                self.mode = None;
                self.loaded = false;
                self.prompted = false;
                self.ready = false;
                self.transcript.begin_replay();
                self.replay_plans.clear();
                self.reset_plans();
                self.usage.clear();
                self.options.clear();
                self.commands.clear();
                self.skills.clear();
                self.subagents.clear();
                self.child_sessions.clear();
                self.mcp_health.clear();
                #[cfg(not(target_family = "wasm"))]
                {
                    self.mcp_authentication = None;
                }
                self.features = super::AgentFeatures::default();
                self.forking = false;
                self.fork_trim_entries = None;
                self.committed_entries = 0;
                self.clear_cursors();
                self.ending_current_session = false;
                self.approval_scope = None;
                self.session_inputs.clear();
                self.clear_shell_for_connection();
                self.session_details.clear();
                self.session_code_mode_override.clear();
                self.auth_methods.clear();
                if !self
                    .interrupt_api_key_login("API-key sign-in ended when the connection closed.")
                {
                    self.providers = None;
                }
                self.btw = None;
                self.selected_provider = None;
                self.pending_prompts.clear();
                // The queue is kept: what was queued while the change was pending goes to the
                // new connection once its session is ready.
                self.connection_switched();
                self.refresh_completion();
                // The chat now belongs to another tab: an open view showing the old or the new
                // chat tab re-reads it, waiting for the new connection where it is the chat's.
                self.status = "Connecting";
                if let Some(shown) = self.shown_profile()
                    && (shown == previous || shown == self.profile)
                {
                    self.show_profile(shown);
                }
            }
            Event::Connecting => {
                self.interrupt_api_key_login("API-key sign-in ended when the connection changed.");
                #[cfg(not(target_family = "wasm"))]
                {
                    self.mcp_authentication = None;
                }
                self.approval_mode = ApprovalMode::Ask;
                self.approval_preference = None;
                self.forking = false;
                self.fork_trim_entries = None;
                self.committed_entries = 0;
                self.clear_cursors();
                self.ending_current_session = false;
                self.model_change_pending = false;
                self.pending_code_modes.clear();
                self.open_agents_after_delete = None;
                self.ready = false;
                self.prompted = false;
                self.turns = 0;
                self.pending_prompts.clear();
                self.cancel_pending_diff();
                self.execution = None;
                self.clear_approvals();
                self.elicitations.clear();
                self.mcp_consent.clear();
                if let Some(modal) = &mut self.btw
                    && modal.streaming
                {
                    modal.fail("Reconnecting to the agent".into());
                }
                if self.transcript.replaying() {
                    self.transcript.begin_replay();
                    self.child_sessions.clear();
                    self.session_title = None;
                    self.usage.clear();
                }
                self.status = "Reconnecting";
                self.refresh_completion();
            }
            Event::SwitchReplayReset => {
                self.transcript.retry_replay();
                self.child_sessions.clear();
                self.replay_plans.clear();
                self.clear_cursors();
                self.event(Event::Connecting);
            }
            Event::McpConsent {
                name,
                transport,
                target,
                respond,
            } => {
                if self.mcp_grants.contains(&name) {
                    self.transcript
                        .push(Role::Note, format!("MCP {name} reused until exit"));
                    let _ = respond.send(ConsentDecision::Session);
                } else {
                    self.transcript
                        .push(Role::Warning, format!("MCP consent · {name} ({transport})"));
                    self.mcp_consent.push_back(PendingMcpConsent {
                        name,
                        transport,
                        target,
                        respond,
                        selected: 0,
                    });
                }
            }
            Event::McpHealth(health) => {
                for item in &health {
                    if let Some(reason) = &item.startup_failure
                        && !self.mcp_health.iter().any(|previous| {
                            previous.name == item.name
                                && previous.startup_failure.as_ref() == Some(reason)
                        })
                    {
                        self.transcript.push(
                            Role::Error,
                            format!("MCP {} unavailable · {reason}", item.name),
                        );
                    }
                }
                self.mcp_health = health;
            }
            #[cfg(not(target_family = "wasm"))]
            Event::McpAuthenticated {
                name,
                action,
                result,
            } => {
                self.mcp_authentication_result(name, action, result);
            }
            #[cfg(not(target_family = "wasm"))]
            Event::McpTools { name, result } => self.mcp_tools_result(&name, result),
            #[cfg(not(target_family = "wasm"))]
            Event::CodeModeDefaultLoaded(default) => {
                self.code_mode_default = default;
            }
            #[cfg(not(target_family = "wasm"))]
            Event::CodeModeDefaultSaved {
                enabled,
                applies_next_turn,
                result,
            } => {
                self.saving_code_mode_defaults = self.saving_code_mode_defaults.saturating_sub(1);
                let mode = if enabled { "on" } else { "off" };
                match result {
                    Ok(()) => {
                        self.code_mode_default = Some(enabled);
                        if let Some(session) = &self.session {
                            self.session_code_mode_override.remove(session);
                        }
                        if self.saving_code_mode_defaults == 0 && self.pending_code_modes.is_empty()
                        {
                            self.command_status = Some(if applies_next_turn {
                                format!("Code Mode {mode} · saved default · applies next turn")
                            } else {
                                format!("Code Mode {mode} · saved default")
                            });
                        }
                    }
                    Err(error) => {
                        if self.saving_code_mode_defaults == 0 && self.pending_code_modes.is_empty()
                        {
                            self.command_status = if applies_next_turn {
                                Some(format!(
                                    "Code Mode {mode} · this session · applies next turn"
                                ))
                            } else {
                                None
                            };
                        }
                        self.transcript.push(
                            Role::Warning,
                            format!("Could not save the Code Mode default ({error})"),
                        );
                    }
                }
            }
            Event::Permission(request) => self.request_permission(request),
            Event::Elicitation {
                session_id,
                prompt,
                respond,
            } => {
                let session_scoped = session_id.is_some();
                let session_label = session_id
                    .as_deref()
                    .filter(|id| self.session.as_deref() != Some(*id))
                    .map(|id| self.child_sessions.title_for(id).unwrap_or(id).to_owned());
                self.elicitations.push_back(PendingElicitation {
                    session_scoped,
                    session_label,
                    state: ElicitationState::from_prompt(prompt),
                    respond: Some(respond),
                });
            }
            Event::ElicitationCompleted { elicitation_id } => {
                if let Some(index) = self.elicitations.iter().position(|pending| {
                    pending.state.url_elicitation_id() == Some(elicitation_id.as_str())
                }) && let Some(pending) = self.elicitations.remove(index)
                    && let Some(respond) = pending.respond
                {
                    let _ = respond.send(crate::elicitation::ElicitationReply::AcceptUrl);
                }
                self.flush_queue();
            }
        }
    }

    fn cancel_pending_diff(&mut self) {
        if self.pending_diff_request.take().is_some()
            && self.command_status.as_deref() == Some(super::DIFF_READING_STATUS)
        {
            self.command_status = None;
        }
    }

    fn handle_cursor(&mut self, cursor: CursorEvent) {
        let entry = self
            .cursors
            .entry(cursor.cursor_id.clone())
            .or_insert_with(|| super::CursorState {
                anchor: cursor.anchor.unwrap_or(CursorAnchorKind::Other),
                forkable: false,
            });
        if let Some(anchor) = cursor.anchor {
            entry.anchor = anchor;
        }
        if let Some(forkable) = cursor.forkable {
            entry.forkable = forkable;
        }
        let state = *entry;
        if matches!(
            state.anchor,
            CursorAnchorKind::BeforeUserMessage | CursorAnchorKind::AfterAgentMessage
        ) {
            if state.forkable {
                self.last_turn_cursor = Some(cursor.cursor_id);
            } else if self.last_turn_cursor.as_deref() == Some(cursor.cursor_id.as_str()) {
                self.last_turn_cursor = None;
            }
        }
    }

    fn request_permission(&mut self, request: PermissionRequest) {
        if self.ready
            && crate::options::permissions_option(&self.options).is_none()
            && let Some(answer) = self.auto_permission(&request)
        {
            let _ = request.respond.send(answer);
            return;
        }
        let session_label =
            (self.session.as_deref() != Some(request.session_id.as_str())).then(|| {
                self.child_sessions
                    .title_for(&request.session_id)
                    .unwrap_or(&request.session_id)
                    .to_owned()
            });
        self.show_pending_approval_in_target(&request);
        self.approvals.push_back(PendingApproval {
            request,
            session_label,
            selected: 0,
            detail_scroll: 0,
            script_scroll: None,
            script_focused: false,
            detail_height: 0,
            script_height: 0,
            preview_cache: None,
            script_cache: None,
        });
    }

    pub(super) fn clear_approvals(&mut self) {
        let pending: Vec<_> = self.approvals.drain(..).collect();
        for item in pending {
            let request = item.request;
            self.resolve_approval_in_target(
                &request.session_id,
                &request.tool_call_id,
                &request.title,
                None,
            );
        }
    }

    pub(super) fn auto_permission(&self, request: &PermissionRequest) -> Option<Option<usize>> {
        let allowed = |kind: agent_client_protocol::v1::schema::PermissionOptionKind| {
            matches!(
                kind,
                agent_client_protocol::v1::schema::PermissionOptionKind::AllowOnce
                    | agent_client_protocol::v1::schema::PermissionOptionKind::AllowAlways
            )
        };
        let allow = request
            .options
            .iter()
            .position(|option| allowed(option.kind))?;
        match self.approval_mode {
            ApprovalMode::Ask => None,
            ApprovalMode::Reads => matches!(
                request.kind,
                Some(ToolKind::Read | ToolKind::Search | ToolKind::Think)
            )
            .then_some(Some(allow)),
            ApprovalMode::All => Some(Some(allow)),
        }
    }
}
