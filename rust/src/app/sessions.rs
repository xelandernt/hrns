#[cfg(not(target_family = "wasm"))]
use std::path::Path;
use std::path::PathBuf;

use agent_client_protocol::v1::schema::{SessionConfigOption, SessionConfigOptionCategory};

#[cfg(not(target_family = "wasm"))]
use crate::acp::ProfileId;
use crate::acp::{Action, ExecutionStatus, ModelChange, PlanUpdateEvent, SessionTarget};
use crate::attachments::{MAX_PROMPT_BYTES, Prompt};
use crate::options;
use crate::preferences::ApprovalMode;
use crate::skills;
use crate::subagents;
use crate::transcript::Role;

use super::{App, LocalEffect, QueuedCommandOutcome, SessionInput, session_workspace_path};

impl App {
    pub fn take_local_effect(&mut self) -> Option<LocalEffect> {
        self.sync_browse();
        #[cfg(not(target_family = "wasm"))]
        self.sync_last_session();
        self.local_effects.pop_front()
    }

    /// Record the open session for the next launch once it holds something: an empty one is
    /// discarded on quit, and one the agent cannot load again could not be resumed.
    #[cfg(not(target_family = "wasm"))]
    fn sync_last_session(&mut self) {
        if !self.session_reopenable() {
            return;
        }
        let (Some(session), Some(cwd)) = (&self.session, &self.workspace) else {
            return;
        };
        if self.remembered_session.as_ref() == Some(session) {
            return;
        }
        self.remembered_session = Some(session.clone());
        self.local_effects.push_back(LocalEffect::RememberSession {
            profile: self.profile.clone(),
            session: session.clone(),
            cwd: cwd.clone(),
        });
    }

    /// Whether a later launch could reopen the open session: it holds a turn and the agent can
    /// load it again.
    #[cfg(not(target_family = "wasm"))]
    fn session_reopenable(&self) -> bool {
        self.ready && self.prompted && self.features.load && !self.connection_changing()
    }

    /// The open session and its workspace when a later launch could reopen it. A session
    /// recorded as reopenable stays so once its connection has dropped, whatever a failed
    /// reconnect did to the transcript since.
    #[cfg(not(target_family = "wasm"))]
    pub fn resumable_session(&self) -> Option<(&ProfileId, &str, &Path)> {
        let (session, workspace) = (self.session.as_deref()?, self.workspace.as_deref()?);
        let recorded = !self.ready
            && !self.connection_changing()
            && self.remembered_session.as_deref() == Some(session);
        (self.session_reopenable() || recorded).then_some((&self.profile, session, workspace))
    }

    pub(super) fn push_local_effect(&mut self, effect: LocalEffect) {
        self.local_effects.push_back(effect);
    }

    pub fn reconnect(&mut self) {
        if self.ready || matches!(self.status, "Reconnecting" | "Connecting") {
            self.command_status = Some("The connection is already open".into());
            return;
        }
        if self.loaded || (self.features.load && self.session.is_some()) {
            self.transcript.begin_replay();
        }
        self.status = "Reconnecting";
        self.push_local_effect(LocalEffect::Reconnect);
    }

    pub fn new_session(&mut self) {
        self.new_session_at(None);
    }

    pub(super) fn new_session_at(&mut self, path: Option<&str>) {
        if !self.prepare_session_switch() {
            return;
        }
        let Some(mut workspace) = self.workspace.clone() else {
            self.transcript.push(
                Role::Warning,
                "Connect once so the new session has a workspace".into(),
            );
            return;
        };
        if let Some(path) = path {
            if !self.features.managed_sessions {
                self.transcript.push(
                    Role::Warning,
                    "Selecting a workspace requires a Harness server".into(),
                );
                return;
            }
            workspace = session_workspace_path(&workspace, path, self.remote);
        }
        self.switch_session(SessionTarget {
            cwd: Some(workspace),
            session: None,
        });
    }

    pub fn fork_session(&mut self) {
        if !self.ready || self.preparing_switch || self.forking {
            self.transcript.push(
                Role::Warning,
                "Wait for the current session to connect".into(),
            );
            return;
        }
        if self.attachment_reads > 0 {
            self.transcript.push(
                Role::Warning,
                "Wait for the attachment to finish loading".into(),
            );
            return;
        }
        if !self.features.fork {
            self.transcript.push(
                Role::Warning,
                "The agent does not advertise session/fork".into(),
            );
            return;
        }
        if self.session.is_none() {
            self.command_status = Some("There is no current session to fork".into());
            return;
        }
        if self.shell.in_foreground() {
            self.transcript
                .push(Role::Warning, super::shell::SWITCH_BLOCKED.into());
            return;
        }
        let mid_turn = self.turns > 0 || self.remote_busy();
        let cursor_id = if mid_turn {
            let Some(cursor) = self
                .last_turn_cursor
                .as_deref()
                .filter(|id| self.is_cursor_forkable(id))
            else {
                self.transcript.push(
                    Role::Warning,
                    "Stop the running turn before forking the session".into(),
                );
                return;
            };
            Some(cursor.to_owned())
        } else {
            None
        };
        if self
            .actions
            .unbounded_send(Action::ForkSession { cursor_id })
            .is_ok()
        {
            self.forking = true;
            self.fork_trim_entries = mid_turn.then_some(self.committed_entries);
            self.status = "Forking";
        } else {
            self.transcript
                .push(Role::Warning, "The agent disconnected.".into());
        }
    }

    pub(super) fn is_cursor_forkable(&self, cursor_id: &str) -> bool {
        self.cursors
            .get(cursor_id)
            .is_some_and(|state| state.forkable)
    }

    pub(super) fn clear_cursors(&mut self) {
        self.cursors.clear();
        self.last_turn_cursor = None;
    }

    pub fn load_session(&mut self, id: String) {
        self.load_session_at(id, None);
    }

    pub(super) fn load_session_at(&mut self, id: String, cwd: Option<PathBuf>) {
        if self.session.as_deref() == Some(&id) && self.ready {
            return;
        }
        if !self.prepare_session_switch() {
            return;
        }
        if !self.features.load {
            self.transcript.push(
                Role::Warning,
                "The agent does not advertise session/load".into(),
            );
            return;
        }
        self.switch_session(SessionTarget {
            cwd,
            session: Some(id),
        });
    }

    pub(super) fn switch_session(&mut self, target: SessionTarget) {
        if self.features.managed_sessions && self.ready {
            self.preparing_switch = self
                .actions
                .unbounded_send(Action::PrepareSwitch(target))
                .is_ok();
        } else {
            self.connect_session(target);
        }
    }

    pub(super) fn connect_session(&mut self, target: SessionTarget) {
        self.ready = false;
        self.status = "Connecting";
        self.transcript.begin_replay();
        self.push_local_effect(LocalEffect::Switch(target));
    }

    pub(super) fn can_switch(&self) -> bool {
        self.features.managed_sessions || (self.turns == 0 && !self.remote_busy())
    }

    pub(super) fn prepare_session_switch(&mut self) -> bool {
        if let Some(message) = self.session_switch_blocker() {
            self.transcript.push(Role::Warning, message.into());
            false
        } else {
            true
        }
    }

    pub(super) fn session_switch_blocker(&self) -> Option<&'static str> {
        if self.preparing_switch || self.forking || (self.transcript.replaying() && !self.ready) {
            Some("Wait for the current session to connect")
        } else if self.shell.in_foreground() {
            Some(super::shell::SWITCH_BLOCKED)
        } else if self.pending_code_mode_blocks_switch() {
            Some("Wait for the Code Mode change to finish")
        } else if self.attachment_reads > 0 {
            Some("Wait for the attachment to finish loading")
        } else if !self.can_switch() {
            Some("Stop the running turn before switching sessions")
        } else {
            None
        }
    }

    #[cfg(not(target_family = "wasm"))]
    pub fn local_attachment_path(&self, path: PathBuf) -> PathBuf {
        if !self.remote
            && let Some(workspace) = &self.workspace
        {
            return workspace.join(path);
        }
        path
    }

    pub(super) fn restore_session_input(&mut self, session: &str) {
        let Some(previous) = self.session.as_ref() else {
            return;
        };
        let input = self.session_inputs.remove(session).unwrap_or_default();
        self.session_inputs.insert(
            previous.clone(),
            SessionInput {
                draft: std::mem::replace(&mut self.draft, input.draft),
                queue: std::mem::replace(&mut self.queue, input.queue),
                attachments: std::mem::replace(&mut self.attachments, input.attachments),
                shell_context: std::mem::replace(&mut self.shell_context, input.shell_context),
            },
        );
        self.completion = None;
    }

    #[cfg(not(target_family = "wasm"))]
    pub fn check_quit(&self) -> bool {
        self.features.managed_sessions
            && self.ready
            && self.actions.unbounded_send(Action::CheckQuit).is_ok()
    }

    #[cfg(not(target_family = "wasm"))]
    pub fn stop_for_quit(&self) -> bool {
        self.ready && self.actions.unbounded_send(Action::StopForQuit).is_ok()
    }

    /// Ask the worker to discard untitled sessions and the current one when it has no prompt.
    #[cfg(not(target_family = "wasm"))]
    pub fn prune_on_quit(&self) -> bool {
        if !self.ready || !self.features.delete {
            return false;
        }
        let discard = if self.prompted {
            None
        } else {
            self.session.clone()
        };
        self.actions
            .unbounded_send(Action::PruneForQuit { discard })
            .is_ok()
    }

    pub(super) fn rename_session(&mut self, title: &str, from_draft: bool) -> QueuedCommandOutcome {
        let title = title.trim();
        if !self.features.title && self.agent_command("/rename").is_some() {
            let prompt = if title.is_empty() {
                "/rename".to_owned()
            } else {
                format!("/rename {title}")
            };
            return self.submit_prompt_input(prompt, from_draft);
        }
        if let Some(message) = self.session_rename_blocker() {
            self.transcript.push(Role::Warning, message.into());
            return QueuedCommandOutcome::Executed;
        }
        if title.is_empty() {
            let message = match self.session_title.as_deref() {
                Some(current) => {
                    format!("Current session title: \"{current}\". Use /rename <title>")
                }
                None => "Use /rename <title>".into(),
            };
            self.transcript.push(Role::Warning, message);
            return QueuedCommandOutcome::Executed;
        }
        let Some(id) = self.session.clone() else {
            self.command_status = Some("There is no current session to rename".into());
            return QueuedCommandOutcome::Executed;
        };
        if let Err(message) = self.request_session_title(&id, title) {
            self.transcript.push(Role::Warning, message.into());
        }
        QueuedCommandOutcome::Executed
    }

    pub(super) fn session_rename_blocker(&self) -> Option<&'static str> {
        if !self.ready {
            Some("Connect before renaming a session")
        } else if !self.features.title {
            Some("The agent does not advertise session/set_title")
        } else {
            None
        }
    }

    pub(super) fn request_session_title(&self, id: &str, title: &str) -> Result<(), &'static str> {
        if let Some(message) = self.session_rename_blocker() {
            return Err(message);
        }
        self.actions
            .unbounded_send(Action::SetSessionTitle {
                id: id.to_owned(),
                title: title.to_owned(),
            })
            .map_err(|_| "Disconnected from the agent")
    }

    pub(super) fn session_title_result(&mut self, id: String, result: Result<String, String>) {
        match result {
            Ok(title) => {
                if self.session.as_deref() == Some(&id) {
                    self.session_title = Some(title.clone());
                }
                self.agents_rename_completed(&id, title);
            }
            Err(error) => {
                if !self.agents_rename_failed(&id, &error) {
                    self.transcript.push(Role::Error, error);
                }
            }
        }
    }

    pub fn close_session(&mut self, id: Option<String>) {
        if !self.ready {
            self.transcript
                .push(Role::Warning, "Connect before closing a session".into());
            return;
        }
        if !self.features.close {
            self.transcript.push(
                Role::Warning,
                "The agent does not advertise session/close".into(),
            );
            return;
        }
        let Some(id) = id
            .filter(|id| !id.is_empty())
            .or_else(|| self.session.clone())
        else {
            self.command_status = Some("There is no current session to close".into());
            return;
        };
        let closing_current = self.session.as_deref() == Some(&id);
        if closing_current && (self.turns > 0 || self.remote_busy()) {
            self.transcript.push(
                Role::Warning,
                "Stop the running turn before closing its session".into(),
            );
            return;
        }
        if closing_current && self.child_sessions.running() > 0 {
            self.transcript.push(
                Role::Warning,
                "Cancel the running subagents before closing their session · /subagents".into(),
            );
            return;
        }
        if closing_current && self.shell.in_foreground() {
            self.transcript
                .push(Role::Warning, super::shell::SWITCH_BLOCKED.into());
            return;
        }
        if self
            .actions
            .unbounded_send(Action::CloseSession(id))
            .is_ok()
            && closing_current
        {
            self.ending_current_session = true;
        }
    }

    pub fn delete_session(&mut self, id: String) {
        if id.is_empty() {
            self.transcript
                .push(Role::Warning, "Use /delete <session id>".into());
            return;
        }
        if let Err(message) = self.request_session_delete(&id) {
            self.transcript.push(Role::Warning, message.into());
        }
    }

    pub(super) fn session_delete_blocker(&self, id: &str) -> Option<&'static str> {
        if !self.ready {
            Some("Connect before deleting a session")
        } else if !self.features.delete {
            Some("The agent does not advertise session/delete")
        } else if self.session.as_deref() == Some(id) && self.shell.in_foreground() {
            Some(super::shell::SWITCH_BLOCKED)
        } else if self.session.as_deref() == Some(id) && !self.can_switch() {
            Some("Stop the running turn before deleting its session")
        } else {
            None
        }
    }

    pub(super) fn request_session_delete(&mut self, id: &str) -> Result<(), &'static str> {
        if let Some(message) = self.session_delete_blocker(id) {
            return Err(message);
        }
        self.actions
            .unbounded_send(Action::DeleteSession(id.to_owned()))
            .map_err(|_| "Disconnected from the agent")?;
        if self.session.as_deref() == Some(id) {
            self.ending_current_session = true;
        }
        Ok(())
    }

    pub(super) fn session_delete_result(&mut self, id: String, result: Result<(), String>) {
        let active = self.session.as_deref() == Some(&id);
        if active {
            self.ending_current_session = false;
        }
        let open_agents = self.open_agents_after_delete.as_deref() == Some(id.as_str());
        if open_agents {
            self.open_agents_after_delete = None;
        }
        if let Err(error) = result {
            if !self.agents_delete_failed(&id, &error) {
                self.transcript.push(Role::Error, error);
            }
            self.flush_queue();
            return;
        }
        self.session_inputs.remove(&id);
        self.session_details.remove(&id);
        #[cfg(not(target_family = "wasm"))]
        if active {
            // A deleted session is not offered for resuming while its replacement opens.
            self.remembered_session = None;
        }
        self.command_status = Some(format!("Deleted session {id}"));
        self.agents_delete_completed(&id, active);
        if active {
            self.new_session();
            if open_agents {
                self.show_sessions();
            }
        }
        self.flush_queue();
    }

    pub(super) fn close_plan(&mut self) {
        self.plan_panel.close();
        self.clear_plan_drag();
    }

    pub(super) fn reset_plans(&mut self) {
        self.plans.clear();
        self.plan_panel.reset();
        self.clear_plan_drag();
    }

    fn clear_plan_drag(&mut self) {
        if matches!(
            self.viewport.scroll_drag,
            Some(super::ScrollDrag::Plan(_) | super::ScrollDrag::PlanResize { .. })
        ) {
            self.viewport.scroll_drag = None;
        }
    }

    pub(super) fn update_plan(&mut self, update: PlanUpdateEvent) {
        let prev_active = self.plans.active().map(|(id, _)| id.to_owned());
        let non_empty = self.plans.apply(update);
        let new_active = self.plans.active().map(|(id, _)| id);
        if prev_active.as_deref() != new_active {
            self.plan_panel.scroll = 0;
            self.plan_panel.following = true;
        }
        if non_empty && !self.plan_panel.auto_opened {
            self.plan_panel.auto_opened = true;
            self.plan_panel.open = true;
            self.plan_panel.following = true;
        }
        if self.plans.is_empty() {
            self.plan_panel.auto_opened = false;
            if !self.plan_panel.manual_open {
                self.close_plan();
            }
        }
    }

    pub(super) fn toggle_plan(&mut self) {
        if self.plan_panel.open {
            self.close_plan();
        } else {
            self.plan_panel.open = true;
            self.plan_panel.manual_open = true;
            self.plan_panel.following = false;
            self.plan_panel.scroll = 0;
        }
    }

    pub fn toggle_sidebar(&mut self) {
        if self.plan_panel.open {
            self.close_plan();
            self.preferences.sidebar = false;
            self.save_preferences();
            return;
        }
        self.preferences.sidebar = !self.preferences.sidebar;
        self.save_preferences();
    }

    pub fn toggle_thoughts(&mut self) {
        self.preferences.show_thoughts = !self.preferences.show_thoughts;
        self.transcript
            .show_thoughts(self.preferences.show_thoughts);
        let state = if self.preferences.show_thoughts {
            "shown"
        } else {
            "collapsed"
        };
        self.command_status = Some(format!("Reasoning is now {state}"));
        self.save_preferences();
    }

    pub fn set_theme(&mut self, name: String) {
        self.theme.clone_from(&name);
        self.preferences.theme = Some(name);
        self.command_status = Some(format!("Theme · {}", self.theme));
        self.save_preferences();
    }

    pub fn set_approval_mode(&mut self, mode: ApprovalMode) -> bool {
        if !self.ready {
            self.transcript.push(
                Role::Warning,
                "Open a session before changing its approval mode".into(),
            );
            return false;
        }
        if let Some(option) = options::permissions_option(&self.options) {
            let Some(value) = options::value(option, mode.label()) else {
                let choices = options::choices(option)
                    .into_iter()
                    .map(|choice| choice.value.0.as_ref())
                    .collect::<Vec<_>>()
                    .join(" · ");
                self.transcript.push(
                    Role::Warning,
                    format!(
                        "Approval mode {} is not enabled on this server (available: {choices})",
                        mode.label()
                    ),
                );
                return false;
            };
            let action = Action::SetOption {
                id: option.id.clone(),
                value,
                category: option
                    .category
                    .clone()
                    .unwrap_or(SessionConfigOptionCategory::Mode),
                model_change: None,
            };
            if self.actions.unbounded_send(action).is_ok() {
                self.approval_mode = mode;
                self.command_status = Some(format!("Session approval mode · {}", mode.label()));
                return true;
            }
            self.transcript
                .push(Role::Warning, "The agent disconnected.".into());
            return false;
        }
        let Some(key) = self.approval_preference.as_ref() else {
            self.transcript.push(
                Role::Warning,
                "Open a session before changing its approval mode".into(),
            );
            return false;
        };
        self.approval_mode = mode;
        self.command_status = Some(format!("Session approval mode · {}", mode.label()));
        if let Err(error) = key.save(mode) {
            self.transcript.push(
                Role::Warning,
                format!("Could not save this session's approval mode ({error})"),
            );
        }
        true
    }

    pub(super) fn save_preferences(&mut self) {
        self.push_local_effect(LocalEffect::SavePreferences(self.preferences.clone()));
    }

    fn pending_code_mode_blocks_switch(&self) -> bool {
        #[cfg(not(target_family = "wasm"))]
        if self.saving_code_mode_defaults > 0 {
            return true;
        }
        if self.pending_code_modes.iter().any(|req| req.save) {
            return true;
        }
        !self.features.managed_sessions && !self.pending_code_modes.is_empty()
    }

    #[cfg(not(target_family = "wasm"))]
    pub(super) fn save_code_mode_default(&mut self, enabled: bool, applies_next_turn: bool) {
        self.saving_code_mode_defaults += 1;
        self.push_local_effect(LocalEffect::SaveCodeModeDefault {
            enabled,
            applies_next_turn,
        });
    }

    pub(super) fn trim_activity(&mut self) {
        while self.activity.len() > 8 {
            self.activity.pop_front();
        }
    }

    pub(super) fn update_execution(&mut self) {
        if !self.ready
            || self.session.as_ref() != self.execution.as_ref().map(|state| &state.session_id)
        {
            return;
        }
        let Some(state) = &self.execution else { return };
        match state.status {
            ExecutionStatus::Idle if self.turns == 0 => {
                self.committed_entries = self.transcript.entry_count();
                self.status = "Connected";
                self.flush_queue();
            }
            ExecutionStatus::Waiting if self.status != "Cancelling" => {
                self.status = "Waiting";
            }
            ExecutionStatus::Running if self.status != "Cancelling" => {
                self.set_streaming();
            }
            _ => {}
        }
    }

    pub(super) fn remote_busy(&self) -> bool {
        self.execution.as_ref().is_some_and(|state| {
            self.session.as_ref() == Some(&state.session_id)
                && !matches!(state.status, ExecutionStatus::Idle)
        })
    }

    pub(super) fn update_options(&mut self, options: Vec<SessionConfigOption>) {
        if self.ready
            && let (Some(previous), Some(current)) = (
                options::code_mode(&self.options),
                options::code_mode(&options),
            )
            && previous != current
        {
            let mode = if current { "on" } else { "off" };
            self.command_status = Some(format!("Code Mode {mode} · applies next turn"));
        }
        let model_changed = options::selected_model(&options).map(|choice| &choice.value)
            != options::selected_model(&self.options).map(|choice| &choice.value);
        let model_config_changed = options::model_config_snapshot(&options)
            != options::model_config_snapshot(&self.options);
        // Only clear context usage on live option changes; during session load,
        // `Options` arrives right after replayed `UsageUpdate` and before `Ready`.
        if self.ready && (model_changed || model_config_changed) {
            self.usage.context = None;
            if model_changed {
                self.usage.last_tokens = None;
            }
        }
        if let Some(mode) = options::permissions_value(&options).and_then(ApprovalMode::parse) {
            self.approval_mode = mode;
        }
        self.options = options;
        self.refresh_completion();
        if let Some(picker) = &self.picker {
            let empty_config = matches!(
                picker.source,
                super::picker::Source::ModelConfig { .. }
                    | super::picker::Source::Setting(SessionConfigOptionCategory::ThoughtLevel)
                    | super::picker::Source::CodeMode
            ) && self.picker_rows(picker).is_empty();
            if empty_config {
                self.picker = None;
            } else {
                let last = self.picker_rows(picker).len().saturating_sub(1);
                if let Some(picker) = &mut self.picker {
                    picker.selected = picker.selected.min(last);
                }
            }
        }
    }

    pub(super) fn model_selected(
        &mut self,
        change: ModelChange,
        result: Result<Vec<SessionConfigOption>, String>,
    ) {
        self.model_change_pending = false;
        let options = match result {
            Ok(options) => options,
            Err(error) => {
                self.transcript.push(Role::Error, error);
                self.flush_queue();
                return;
            }
        };
        self.update_options(options);
        // The context gauge and the cost estimate describe the model that produced them,
        // and a model without a known context window reports no gauge to replace them.
        self.usage.clear();
        if let ModelChange::Explicit { choose_effort } = change {
            if self.provider_model_missing() {
                self.selected_provider = None;
            }
            if choose_effort
                && self.draft.text().is_empty()
                && self.picker.is_none()
                && self.providers.is_none()
            {
                self.choose_model_followups();
            }
        }
        self.flush_queue();
    }

    pub(super) fn active_model_provider(&self) -> Option<&str> {
        options::selected_model_provider(&self.options)
    }

    pub(super) fn provider_model_missing(&self) -> bool {
        self.selected_provider
            .as_ref()
            .is_some_and(|selected| self.active_model_provider() != Some(selected.id.as_str()))
    }

    pub(super) fn prompt_setup_message(&self) -> Option<&str> {
        if !self.ready {
            return None;
        }
        if self.model_change_pending {
            return Some("Switching models…");
        }
        if !self.features.provider_editor {
            return None;
        }
        if self.provider_model_missing() {
            return Some(self.provider_setup_message().unwrap_or(
                "No model is active. Check /login or configure a model in /providers.",
            ));
        }
        let model = self
            .options
            .iter()
            .find(|option| options::matches_category(option, &SessionConfigOptionCategory::Model));
        match model {
            None => Some("Set up a provider and model to send messages."),
            Some(option) => option.meta.as_ref()?.get("hrns/prompt/setup")?.as_str(),
        }
    }

    pub(super) fn prepare_prompt(&mut self, text: String) -> Option<Prompt> {
        if let Some(message) = self.prompt_setup_message() {
            self.transcript.push(Role::Warning, message.to_owned());
            if !self.model_change_pending {
                if self.provider_setup_message().is_some() {
                    self.show_provider_login();
                } else if self.selected_provider.is_none() {
                    self.show_providers();
                }
            }
            return None;
        }
        self.take_prompt(text)
    }

    /// Build a prompt from `text` and the staged attachments, once they are loaded and fit.
    pub(super) fn take_prompt(&mut self, text: String) -> Option<Prompt> {
        if self.attachment_reads > 0 {
            self.transcript.push(
                Role::Warning,
                "Wait for the attachment to finish loading".into(),
            );
            return None;
        }
        let size = self
            .attachments
            .iter()
            .fold(text.len(), |size, attachment| {
                size.saturating_add(attachment.size)
            });
        if size > MAX_PROMPT_BYTES {
            self.transcript.push(
                Role::Error,
                "Prompt and attachments exceed the ACP prompt limit".into(),
            );
            return None;
        }
        let mut prompt = self.build_text_prompt(text);
        prompt.attachments = std::mem::take(&mut self.attachments);
        Some(prompt)
    }

    pub(super) fn build_text_prompt(&self, text: String) -> Prompt {
        let mut meta = agent_client_protocol::v1::schema::Meta::new();
        if let Some(payload) = skills::prompt_meta(&text, &self.skills) {
            meta.insert(skills::META_KEY.to_owned(), payload);
        }
        if let Some(payload) = subagents::prompt_meta(&text, &self.subagents) {
            meta.insert(subagents::META_KEY.to_owned(), payload);
        }
        Prompt {
            meta: (!meta.is_empty()).then(|| Box::new(meta)),
            text,
            context: Vec::new(),
            attachments: Vec::new(),
        }
    }

    pub(super) fn send_draft(&mut self, text: String) {
        let Some(prompt) = self.prepare_prompt(text) else {
            return;
        };
        match self.send_prompt(prompt) {
            Ok(()) => {
                self.draft.submit();
            }
            Err(prompt) => self.attachments = prompt.attachments,
        }
    }

    pub(super) fn send_prompt(&mut self, mut prompt: Prompt) -> Result<(), Prompt> {
        if self.preparing_switch || self.forking {
            return Err(prompt);
        }
        // Agents recognize a slash command by how the prompt starts, so results wait past it.
        if !prompt.text.starts_with('/') {
            prompt.context = std::mem::take(&mut self.shell_context);
        }
        let prompt_id = self.next_prompt_id;
        self.next_prompt_id = self.next_prompt_id.wrapping_add(1);
        let pending_entry = self.features.prompt_echo.then(|| super::PendingPrompt {
            id: prompt_id,
            text: prompt.text.clone(),
            attachments: prompt.attachments.clone(),
            context: prompt.context.clone(),
            echoed_message_id: None,
        });
        let results = prompt.context.clone();
        let displayed = (!self.features.prompt_echo).then(|| {
            let mut displayed = prompt.text.clone();
            for attachment in &prompt.attachments {
                displayed.push_str(&format!("\n[Attachment: {}]", attachment.name));
            }
            displayed
        });
        if let Err(error) = self.actions.unbounded_send(Action::Prompt {
            id: prompt_id,
            prompt,
        }) {
            let Action::Prompt { mut prompt, .. } = error.into_inner() else {
                unreachable!()
            };
            self.shell_context
                .splice(..0, std::mem::take(&mut prompt.context));
            return Err(prompt);
        }
        if self.turns == 0 {
            self.committed_entries = self.transcript.entry_count();
        }
        self.restore_shell_entries(&results);
        if let Some(pending) = pending_entry {
            self.pending_prompts.push_back(pending);
        } else if let Some(displayed) = displayed {
            // Shell results are already in the transcript.
            if !displayed.is_empty() {
                self.transcript.push(Role::User, displayed);
            }
            self.prompted = true;
        }
        self.turns += 1;
        self.transcript.follow();
        self.set_streaming();
        self.activity.push_back("prompt sent".into());
        self.trim_activity();
        Ok(())
    }
}
