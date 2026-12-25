use agent_client_protocol::v1::schema::{
    DisableProviderRequest, LlmProtocol, SessionConfigId, SessionConfigOptionCategory,
    SetProviderRequest,
};

use super::{App, LocalEffect, QueuedCommandOutcome, is_local_command, slash_command};
use crate::acp::{Action, ConnectTarget, ModelChange, ProviderEdit};
use crate::options;
use crate::preferences::ApprovalMode;
use crate::theme;
use crate::transcript::Role;

impl App {
    pub(super) fn submit(&mut self) {
        if self.draft.is_shell() {
            self.submit_shell();
            return;
        }
        let draft = self.draft.text().to_owned();
        if self.connection_changing() && slash_command(&draft).is_none() {
            // The prompt waits for the connection the chat is moving to.
            let input = self.draft.expanded_text().trim().to_owned();
            self.enqueue_for_connection_change(input);
            return;
        }
        // "Connecting to …" stays up while a change is being prepared.
        if self.pending_connection.is_none() {
            self.command_status = None;
        }
        if slash_command(&draft).is_none() {
            self.send_message(self.draft.expanded_text().into_owned());
            return;
        }
        if self.has_unknown_command(&draft) {
            return;
        }
        let input = self.draft.expanded_text().into_owned();
        self.execute_submission(input, true);
    }

    pub(super) fn execute_queued_command(&mut self, input: String) -> QueuedCommandOutcome {
        self.execute_submission(input, false)
    }

    fn execute_submission(&mut self, input: String, from_draft: bool) -> QueuedCommandOutcome {
        let Some(command) = slash_command(&input).map(str::to_owned) else {
            return self.submit_prompt_input(input, from_draft);
        };
        if !self.is_command(&command) {
            self.transcript.push(
                Role::Warning,
                format!("Unknown command {command} · /help commands"),
            );
            return QueuedCommandOutcome::Executed;
        }
        let arguments = input[command.len()..].trim();
        let invocation = if arguments.is_empty() {
            std::borrow::Cow::Borrowed(command.as_str())
        } else {
            std::borrow::Cow::Owned(format!("{command} {arguments}"))
        };
        let finish_draft = |this: &mut Self| {
            if from_draft {
                this.draft.submit();
            }
        };
        match invocation.as_ref() {
            "/help" => {
                finish_draft(self);
                let mut commands = vec![
                    "Sessions  /agents · /new [path] · /fork · /load <id> · /rename <title> · /close · /delete [id]"
                        .to_owned(),
                    "Connection  /connect · /reconnect · /providers · /login · /mcp".to_owned(),
                    "Model  /models · /effort · /provider".to_owned(),
                    "Transcript  /details · /thoughts · /find <text> · /previous · /next · /copy · /export [path] · /diff · /plan"
                        .to_owned(),
                    "Composer  /attach · /detach · /queue · /edit-queue · /clear-queue".to_owned(),
                    "Settings  /settings · /permissions · /code-mode · /yolo · /theme · /sidebar"
                        .to_owned(),
                    "Shell  !<command> · /shells".to_owned(),
                    "Agent  /skills · /subagents · /subagent [name] · /agent <command>".to_owned(),
                    String::new(),
                    "Tab  Complete a command or argument".to_owned(),
                    "Ctrl+G  Open the Agents view".to_owned(),
                    "Click a header  Toggle actions, reasoning, tool or diff output".to_owned(),
                    "Ctrl+O  Toggle all tool output".to_owned(),
                    "Wheel / Shift+↑ / Shift+↓  Scroll the transcript".to_owned(),
                    "PgUp / PgDn  Scroll the plan (or transcript when closed)".to_owned(),
                    "Ctrl+B  Move a running shell command to the background".to_owned(),
                    "Esc  Close a picker, stop a shell command or cancel the turn".to_owned(),
                ];
                if !self.commands.is_empty() {
                    commands.push(String::new());
                    for command in &self.commands {
                        let slash = format!("/{}", command.name);
                        let hint = command.hint_suffix();
                        let label = if is_local_command(&slash) {
                            format!("/agent {}{hint}", command.name)
                        } else {
                            format!("{slash}{hint}")
                        };
                        commands.push(format!("agent:{label}  {}", command.description));
                    }
                }
                self.transcript
                    .push(Role::Command("/help".into()), commands.join("\n"));
            }
            "/agents" | "/sessions" | "/load" => {
                finish_draft(self);
                self.show_sessions();
            }
            "/new" => {
                finish_draft(self);
                self.new_session();
            }
            text if text.starts_with("/new ") => {
                finish_draft(self);
                self.new_session_at(Some(&text["/new ".len()..]));
            }
            "/fork" => {
                finish_draft(self);
                self.fork_session();
            }
            text if text.starts_with("/fork ") => {
                finish_draft(self);
                self.transcript
                    .push(Role::Warning, "Use /fork with no arguments".into());
            }
            "/sidebar" => {
                finish_draft(self);
                self.toggle_sidebar();
            }
            "/thoughts" => {
                finish_draft(self);
                self.toggle_thoughts();
            }
            "/skills" => {
                finish_draft(self);
                self.show_skills();
            }
            "/subagents" => {
                finish_draft(self);
                if !self.child_sessions.is_empty() {
                    self.show_subagent_sessions();
                } else {
                    self.show_subagents();
                }
            }
            "/subagents roles" => {
                finish_draft(self);
                self.show_subagents();
            }
            "/subagent" => {
                finish_draft(self);
                self.open_latest_or_named_subagent("");
            }
            text if text.starts_with("/subagent ") => {
                finish_draft(self);
                self.open_latest_or_named_subagent(&text["/subagent ".len()..]);
            }
            text if text.starts_with("/load ") => {
                finish_draft(self);
                let id = text["/load ".len()..].trim();
                if id.is_empty() {
                    self.transcript
                        .push(Role::Warning, "Use /load <session id>".into());
                } else {
                    self.load_session(id.to_owned());
                }
            }
            "/rename" => {
                finish_draft(self);
                return self.rename_session("", from_draft);
            }
            text if text.starts_with("/rename ") => {
                finish_draft(self);
                return self.rename_session(&text["/rename ".len()..], from_draft);
            }
            "/close" => {
                finish_draft(self);
                self.close_session(None);
            }
            text if text.starts_with("/close ") => {
                finish_draft(self);
                self.close_session(Some(text["/close ".len()..].trim().to_owned()));
            }
            "/delete" => {
                finish_draft(self);
                self.show_delete_current_session();
            }
            text if text.starts_with("/delete ") => {
                finish_draft(self);
                self.delete_session(text["/delete ".len()..].trim().to_owned());
            }
            "/mcp" => {
                finish_draft(self);
                self.show_mcp();
            }
            "/plan" => {
                finish_draft(self);
                self.toggle_plan();
            }
            "/providers" | "/provider" => {
                finish_draft(self);
                self.show_providers();
            }
            "/login" => {
                finish_draft(self);
                self.show_provider_login();
            }
            "/provider add" => {
                finish_draft(self);
                self.show_provider_form();
            }
            "/provider edit" | "/provider remove" => {
                finish_draft(self);
                self.show_providers();
            }
            text if text.starts_with("/provider add ") || text.starts_with("/provider edit ") => {
                finish_draft(self);
                let mut words = text.split_whitespace().skip(1);
                let (Some(operation), Some(id), Some(api_type)) =
                    (words.next(), words.next(), words.next())
                else {
                    self.provider_usage();
                    return QueuedCommandOutcome::Executed;
                };
                let base_url = words
                    .next()
                    .filter(|value| *value != "-")
                    .unwrap_or_default();
                let models = words.next().map(super::providers::model_ids);
                if words.next().is_some() {
                    self.provider_usage();
                    return QueuedCommandOutcome::Executed;
                }
                self.edit_local_provider(Action::SaveProvider(ProviderEdit {
                    id: id.to_owned(),
                    create: operation == "add",
                    api_type: api_type.to_owned(),
                    base_url: base_url.to_owned(),
                    models,
                    aws_profile: None,
                    aws_region: None,
                }));
            }
            text if text.starts_with("/provider remove ") => {
                finish_draft(self);
                let id = text["/provider remove ".len()..].trim();
                self.confirm_provider_removal(id.to_owned());
            }
            text if self.features.provider_routing && text.starts_with("/provider set ") => {
                finish_draft(self);
                let mut args = text["/provider set ".len()..].split_whitespace();
                if let (Some(id), Some(kind), Some(url), None) =
                    (args.next(), args.next(), args.next(), args.next())
                    && let Ok(protocol) = serde_json::from_value::<LlmProtocol>(kind.into())
                {
                    let request = SetProviderRequest::new(id.to_owned(), protocol, url);
                    let _ = self
                        .actions
                        .unbounded_send(Action::SetProviderRoute(request));
                } else {
                    self.transcript.push(
                        Role::Warning,
                        "Use /provider set <id> <type> <base-url>.".into(),
                    );
                }
            }
            text if self.features.provider_routing && text.starts_with("/provider disable ") => {
                finish_draft(self);
                let id = text["/provider disable ".len()..].trim();
                let request = DisableProviderRequest::new(id.to_owned());
                let _ = self
                    .actions
                    .unbounded_send(Action::DisableProviderRoute(request));
            }
            "/permissions" => {
                finish_draft(self);
                self.show_permissions_picker();
            }
            "/yolo" => {
                finish_draft(self);
                if self.set_approval_mode(ApprovalMode::All) {
                    self.transcript.set_details_mode(super::DetailsMode::Off);
                    if let Some(session) = &self.session {
                        self.session_details
                            .insert(session.clone(), super::DetailsMode::Off);
                    }
                }
            }
            "/details" => {
                finish_draft(self);
                self.show_details_picker();
            }
            text if text.starts_with("/details ") => {
                finish_draft(self);
                self.apply_details(&text["/details ".len()..]);
            }
            text if text.starts_with("/permissions ") => {
                finish_draft(self);
                match ApprovalMode::parse(text["/permissions ".len()..].trim()) {
                    Some(mode) => {
                        self.set_approval_mode(mode);
                    }
                    None => self
                        .transcript
                        .push(Role::Warning, "Use /permissions ask · reads · all".into()),
                }
            }
            "/code-mode" => {
                finish_draft(self);
                self.show_code_mode_picker();
            }
            text if text.starts_with("/code-mode ") => {
                finish_draft(self);
                self.apply_code_mode(text["/code-mode ".len()..].trim());
            }
            "/theme" => {
                finish_draft(self);
                self.show_theme_picker();
            }
            text if text.starts_with("/theme ") => {
                finish_draft(self);
                let name = text["/theme ".len()..].trim();
                if theme::NAMES.contains(&name) {
                    self.set_theme(name.to_owned());
                } else {
                    self.transcript.push(
                        Role::Warning,
                        format!("Unknown theme · {}", theme::NAMES.join(" · ")),
                    );
                }
            }
            "/settings" => {
                finish_draft(self);
                self.show_settings_picker();
            }
            text if text.starts_with("/settings ") => {
                finish_draft(self);
                self.apply_setting(text["/settings ".len()..].trim());
            }
            "/agent" => {
                finish_draft(self);
                self.show_agent_commands_picker();
            }
            command if command.starts_with("/agent ") => {
                finish_draft(self);
                return self.run_agent_command_inner(command["/agent ".len()..].trim(), from_draft);
            }
            "/model" | "/models" => {
                finish_draft(self);
                self.show_setting(SessionConfigOptionCategory::Model);
            }
            "/effort" => {
                finish_draft(self);
                self.show_setting(SessionConfigOptionCategory::ThoughtLevel);
            }
            text if text.starts_with("/model ") || text.starts_with("/models ") => {
                finish_draft(self);
                self.set_config(
                    SessionConfigOptionCategory::Model,
                    text.split_once(' ').map_or("", |(_, value)| value.trim()),
                    Some(ModelChange::Explicit {
                        choose_effort: false,
                    }),
                );
            }
            text if text.starts_with("/effort ") => {
                finish_draft(self);
                self.set_config(
                    SessionConfigOptionCategory::ThoughtLevel,
                    text["/effort ".len()..].trim(),
                    None,
                );
            }
            "/connect" => {
                finish_draft(self);
                self.transcript.push(
                    Role::Command("/connect".into()),
                    "Remote   /connect wss://host/acp/agent [workspace]\nNative   /connect local [workspace]".into(),
                );
            }
            text if text.starts_with("/connect ") => {
                finish_draft(self);
                if self.turns > 0
                    || self.remote_busy()
                    || self.shell.in_foreground()
                    || self.preparing_switch
                    || self.forking
                {
                    let message = if self.shell.in_foreground() {
                        super::shell::SWITCH_BLOCKED
                    } else if self.forking {
                        "Wait for the session fork to finish before changing the connection"
                    } else {
                        "Stop the running turn before changing the connection"
                    };
                    self.transcript.push(Role::Error, message.into());
                    return QueuedCommandOutcome::Executed;
                }
                let (endpoint, workspace) = text["/connect ".len()..]
                    .trim()
                    .split_once(char::is_whitespace)
                    .unwrap_or((text["/connect ".len()..].trim(), ""));
                let cwd = (!workspace.trim().is_empty()).then(|| workspace.trim().into());
                let request = self.begin_connection_change(endpoint);
                self.push_local_effect(LocalEffect::Connect {
                    request,
                    target: ConnectTarget {
                        endpoint: endpoint.into(),
                        cwd,
                    },
                });
            }
            "/reconnect" => {
                finish_draft(self);
                self.reconnect();
            }
            "/copy" => {
                finish_draft(self);
                if self.turns > 0 || self.remote_busy() {
                    self.transcript.push(
                        Role::Warning,
                        "Wait for the turn to finish before copying".into(),
                    );
                } else if let Some(text) = self.transcript.latest_agent() {
                    self.push_local_effect(LocalEffect::Copy {
                        text: text.to_owned(),
                        target: super::CopyTarget::Command,
                    });
                } else {
                    self.command_status = Some("No completed response to copy".into());
                }
            }
            command if command == "/export" || command.starts_with("/export ") => {
                finish_draft(self);
                let path = command["/export".len()..].trim();
                let path = (!path.is_empty()).then(|| path.to_owned());
                if let Some(content) = self
                    .transcript
                    .export_markdown(self.session_title.as_deref())
                {
                    let default_name = default_export_filename(
                        self.session_title.as_deref(),
                        self.session.as_deref(),
                    );
                    self.push_local_effect(LocalEffect::Export {
                        path,
                        default_name,
                        content,
                    });
                } else {
                    self.command_status = Some("No conversation to export".into());
                }
            }
            "/previous" => {
                finish_draft(self);
                self.transcript.jump_prompt(false);
            }
            "/next" => {
                finish_draft(self);
                self.transcript.jump_prompt(true);
            }
            "/diff" => {
                finish_draft(self);
                self.show_workspace_diff();
            }
            text if text.starts_with("/diff ") => {
                finish_draft(self);
                self.transcript
                    .push(Role::Warning, "Use /diff with no arguments".into());
            }
            "/shells" => {
                finish_draft(self);
                self.show_shells();
            }
            text if text.starts_with("/find ") => {
                finish_draft(self);
                if !self.transcript.find(text["/find ".len()..].trim()) {
                    self.command_status = Some("No matching transcript text".into());
                }
            }
            command if command == "/attach" || command.starts_with("/attach ") => {
                finish_draft(self);
                if self.features.attachments {
                    self.push_local_effect(LocalEffect::Attach(
                        command["/attach".len()..].trim().to_owned(),
                    ));
                } else {
                    self.transcript.push(
                        Role::Error,
                        "The agent does not accept embedded attachments".into(),
                    );
                }
            }
            "/detach" => {
                finish_draft(self);
                self.show_detach_picker();
            }
            command if command.starts_with("/detach ") => {
                finish_draft(self);
                let name = command["/detach ".len()..].trim();
                self.attachments
                    .retain(|attachment| attachment.name != name);
            }
            "/edit-queue" => {
                finish_draft(self);
                self.edit_queued_prompt(from_draft);
            }
            "/clear-queue" => {
                finish_draft(self);
                self.queue.clear();
                self.cancel_pending_connection();
            }
            text if text.starts_with("/queue ") => {
                let text = text["/queue ".len()..].trim();
                if from_draft {
                    self.enqueue_from_draft(text);
                } else {
                    self.enqueue_nested(text);
                }
            }
            _ if command == "/btw"
                && self.features.fork
                && self.agent_command("/btw").is_some() =>
            {
                if !from_draft && self.prompt_setup_message().is_some() {
                    return QueuedCommandOutcome::Deferred;
                }
                finish_draft(self);
                self.start_btw(arguments);
            }
            _ if !is_local_command(&command) => {
                return self.submit_prompt_input(input, from_draft);
            }
            _ => self.transcript.push(
                Role::Warning,
                format!("Check the arguments for {command} · /help commands"),
            ),
        }
        QueuedCommandOutcome::Executed
    }

    fn show_workspace_diff(&mut self) {
        if self.remote {
            self.transcript.push(
                Role::Warning,
                "Workspace diff is unavailable on remote connections".into(),
            );
            return;
        }
        if !self.ready {
            self.transcript
                .push(Role::Warning, "Connect before viewing changes".into());
            return;
        }
        let (Some(session), Some(workspace)) = (self.session.clone(), self.workspace.clone())
        else {
            self.transcript
                .push(Role::Warning, "Connect before viewing changes".into());
            return;
        };
        self.next_diff_request += 1;
        self.pending_diff_request = Some(self.next_diff_request);
        self.command_status = Some(super::DIFF_READING_STATUS.into());
        self.push_local_effect(LocalEffect::Diff {
            request: self.next_diff_request,
            session: Some(session),
            workspace,
        });
    }

    pub(super) fn run_agent_command(&mut self, command: &str) {
        let _ = self.run_agent_command_inner(command, true);
    }

    fn run_agent_command_inner(&mut self, command: &str, from_draft: bool) -> QueuedCommandOutcome {
        let name = command.split_whitespace().next();
        if self
            .commands
            .iter()
            .any(|advertised| name == Some(advertised.name.as_str()))
        {
            if !from_draft && self.prompt_setup_message().is_some() {
                return QueuedCommandOutcome::Deferred;
            }
            if name.is_some_and(|name| is_local_command(&format!("/{name}"))) {
                self.transcript.push(
                    Role::Note,
                    format!(
                        "{} also names a local command; this is the agent's",
                        name.unwrap_or_default()
                    ),
                );
            }
            self.submit_prompt_input(format!("/{command}"), from_draft)
        } else {
            self.transcript.push(
                Role::Error,
                "The agent did not advertise that command".into(),
            );
            QueuedCommandOutcome::Executed
        }
    }

    pub(super) fn submit_prompt_input(
        &mut self,
        input: String,
        from_draft: bool,
    ) -> QueuedCommandOutcome {
        if from_draft {
            self.send_message(input);
            return QueuedCommandOutcome::Executed;
        }
        if !self.ready {
            self.transcript.push(
                Role::Warning,
                "Not connected · use /reconnect, /new or /load <id>".into(),
            );
            return QueuedCommandOutcome::Executed;
        }
        if self.status == "Cancelling" || self.prompt_setup_message().is_some() {
            return QueuedCommandOutcome::Deferred;
        }
        let prompt = self.build_text_prompt(input);
        match self.send_prompt(prompt) {
            Ok(()) => QueuedCommandOutcome::Executed,
            Err(_) => QueuedCommandOutcome::Deferred,
        }
    }

    pub(super) fn send_message(&mut self, input: String) {
        if !self.ready {
            self.transcript.push(
                Role::Warning,
                "Not connected · use /reconnect, /new or /load <id>".into(),
            );
        } else if self.shell.in_foreground() {
            // The agent sees the command's result first.
            if let Some(prompt) = self.prepare_prompt(input) {
                self.draft.submit();
                self.queue.push_back(super::QueuedEntry::Prompt(prompt));
            }
        } else if self.status != "Cancelling" {
            self.send_draft(input);
        }
    }

    fn provider_usage(&mut self) {
        self.transcript.push(
            Role::Command("/provider".into()),
            "/provider add <name> <type> [url|-] [model,model]".into(),
        );
    }

    pub(super) fn apply_code_mode(&mut self, choice: &str) {
        let (enabled, save) = match choice {
            "on" => (true, false),
            "off" => (false, false),
            #[cfg(not(target_family = "wasm"))]
            "always-on" => (true, true),
            #[cfg(not(target_family = "wasm"))]
            "always-off" => (false, true),
            _ => {
                #[cfg(not(target_family = "wasm"))]
                let usage = "Use /code-mode on · off · always-on · always-off";
                #[cfg(target_family = "wasm")]
                let usage = "Use /code-mode on · off";
                self.transcript.push(Role::Warning, usage.into());
                return;
            }
        };
        let Some(current) = options::code_mode(&self.options) else {
            self.transcript.push(
                Role::Warning,
                "The agent did not advertise Code Mode".into(),
            );
            return;
        };
        let pending = self.pending_code_modes.back().copied();
        let effective = pending.map_or(current, |req| req.enabled);
        if effective == enabled {
            if pending.is_none() {
                if save {
                    #[cfg(not(target_family = "wasm"))]
                    {
                        self.save_code_mode_default(enabled, false);
                        self.command_status = Some("Saving Code Mode default…".into());
                    }
                } else {
                    if let Some(session) = &self.session {
                        self.session_code_mode_override.insert(session.clone());
                    }
                    self.command_status =
                        Some(format!("Code Mode {} · this session", on_off(current)));
                }
            } else {
                if let Some(last) = self.pending_code_modes.back_mut() {
                    last.save = save;
                }
                self.command_status = Some("Changing Code Mode…".into());
            }
        } else if self.set_config_by_id(
            &SessionConfigId::new(options::CODE_MODE_CONFIG_ID),
            on_off(enabled),
        ) {
            self.pending_code_modes
                .push_back(super::PendingCodeMode { enabled, save });
            self.command_status = Some("Changing Code Mode…".into());
        }
    }

    pub(super) fn apply_details(&mut self, choice: &str) {
        let saved_choice = choice.strip_prefix("always-");
        let Some(mode) = super::DetailsMode::parse(saved_choice.unwrap_or(choice)) else {
            self.transcript.push(
                Role::Warning,
                "Use /details on · less · off · always-on · always-less · always-off".into(),
            );
            return;
        };
        self.transcript.set_details_mode(mode);
        let scope = if saved_choice.is_some() {
            self.preferences.details = mode;
            self.save_preferences();
            if let Some(session) = &self.session {
                self.session_details.remove(session);
            }
            "saved default"
        } else {
            if let Some(session) = &self.session {
                self.session_details.insert(session.clone(), mode);
            }
            "this session"
        };
        self.command_status = Some(format!("Details {} · {scope}", mode.label()));
    }

    fn print_settings(&mut self) {
        let workspace = self
            .workspace
            .as_deref()
            .map(std::path::Path::to_string_lossy);
        let model = self
            .options
            .iter()
            .find(|option| options::matches_category(option, &SessionConfigOptionCategory::Model))
            .map(options::summary)
            .unwrap_or_else(|| "none advertised".into());
        let text = format!(
            "theme {} · /theme <name>\npermissions {} · /permissions <mode>\nclient I/O {} (applies to the next connection)\nsidebar {} · thoughts {}\nworkspace {}\nsession {}\nmodel {model}\n/settings theme <name> · permissions <ask|reads|all> · sidebar on|off · tools on|off · thoughts on|off",
            self.theme,
            self.approval_mode.label(),
            self.client_io.label(),
            on_off(self.preferences.sidebar),
            on_off(self.preferences.show_thoughts),
            workspace.as_deref().unwrap_or("none"),
            self.session
                .as_ref()
                .map_or("none", |session| session.as_str()),
        );
        self.transcript
            .push(Role::Command("/settings".into()), text);
    }

    fn apply_setting(&mut self, setting: &str) {
        let mut words = setting.split_whitespace();
        let Some(name) = words.next() else {
            self.print_settings();
            return;
        };
        let value = words.next();
        match (name, value) {
            ("theme", Some(name)) if theme::NAMES.contains(&name) => {
                self.set_theme(name.to_owned());
            }
            ("theme", _) => self
                .transcript
                .push(Role::Note, format!("Theme · {}", theme::NAMES.join(" · "))),
            ("permissions", Some(value)) => match ApprovalMode::parse(value) {
                Some(mode) => {
                    self.set_approval_mode(mode);
                }
                None => self
                    .transcript
                    .push(Role::Warning, "Use ask, reads or all".into()),
            },
            ("sidebar", Some(value)) => {
                if let Some(value) = parse_on_off(value) {
                    self.preferences.sidebar = value;
                    self.close_plan();
                    self.save_preferences();
                }
            }
            ("thoughts", Some(value)) => {
                if let Some(value) = parse_on_off(value)
                    && value != self.preferences.show_thoughts
                {
                    self.toggle_thoughts();
                }
            }
            ("tools", Some(value)) => {
                if let Some(value) = parse_on_off(value) {
                    self.transcript.set_tools_expanded(value);
                }
            }
            _ => self.print_settings(),
        }
    }

    pub(super) fn set_config_by_id(&mut self, id: &SessionConfigId, input: &str) -> bool {
        let Some(index) = self.options.iter().position(|option| option.id == *id) else {
            self.transcript.push(
                Role::Warning,
                "The agent did not advertise this session setting".into(),
            );
            return false;
        };
        let category = self.options[index]
            .category
            .clone()
            .unwrap_or(SessionConfigOptionCategory::ModelConfig);
        self.apply_config_option(index, category, input, None)
    }

    pub(super) fn set_config(
        &mut self,
        category: SessionConfigOptionCategory,
        input: &str,
        model_change: Option<ModelChange>,
    ) {
        if model_change.is_some() && self.model_change_pending {
            self.transcript
                .push(Role::Warning, "Wait for the model switch to finish.".into());
            return;
        }
        let Some(index) = self
            .options
            .iter()
            .position(|option| options::matches_category(option, &category))
        else {
            self.transcript.push(
                Role::Warning,
                "The agent did not advertise this session setting".into(),
            );
            return;
        };
        if input.is_empty() {
            self.transcript
                .push(Role::Note, options::summary(&self.options[index]));
            return;
        }
        self.apply_config_option(index, category, input, model_change);
    }

    fn apply_config_option(
        &mut self,
        option_index: usize,
        category: SessionConfigOptionCategory,
        input: &str,
        model_change: Option<ModelChange>,
    ) -> bool {
        let option = &self.options[option_index];
        let Some(value) = options::value(option, input) else {
            self.transcript
                .push(Role::Warning, "Invalid configuration value".into());
            return false;
        };
        let action = Action::SetOption {
            id: option.id.clone(),
            value,
            category,
            model_change,
        };
        if self.actions.unbounded_send(action).is_ok() {
            self.model_change_pending |= model_change.is_some();
            true
        } else {
            self.transcript
                .push(Role::Warning, "The agent disconnected.".into());
            false
        }
    }
}

fn on_off(value: bool) -> &'static str {
    if value { "on" } else { "off" }
}

fn default_export_filename(title: Option<&str>, session: Option<&str>) -> String {
    let slug = title
        .and_then(slugify)
        .or_else(|| session.and_then(slugify));
    match slug {
        Some(slug) => format!("hrns-{slug}.md"),
        None => "hrns-conversation.md".to_owned(),
    }
}

fn slugify(text: &str) -> Option<String> {
    let mut slug = String::new();
    let mut prev_dash = false;
    for ch in text.chars() {
        if slug.len() >= 48 {
            break;
        }
        if ch.is_ascii_alphanumeric() {
            slug.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash && !slug.is_empty() {
            slug.push('-');
            prev_dash = true;
        }
    }
    while slug.ends_with('-') {
        slug.pop();
    }
    (!slug.is_empty()).then_some(slug)
}

fn parse_on_off(value: &str) -> Option<bool> {
    match value {
        "on" | "true" | "yes" => Some(true),
        "off" | "false" | "no" => Some(false),
        _ => None,
    }
}
