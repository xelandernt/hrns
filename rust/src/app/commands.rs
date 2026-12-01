use agent_client_protocol::v1::schema::{
    DisableProviderRequest, LlmProtocol, SessionConfigId, SessionConfigOptionCategory,
    SetProviderRequest,
};

use super::{App, LocalEffect, is_local_command, slash_command};
use crate::acp::{Action, ConnectTarget, ModelChange, ProviderEdit};
use crate::options;
use crate::preferences::ApprovalMode;
use crate::theme;
use crate::transcript::Role;

impl App {
    pub(super) fn submit(&mut self) {
        self.command_status = None;
        let draft = self.draft.text().to_owned();
        let Some(command) = slash_command(&draft) else {
            self.send_message(self.draft.expanded_text().into_owned());
            return;
        };
        if self.has_unknown_command(&draft) {
            return;
        }
        let input = self.draft.expanded_text().into_owned();
        let arguments = input[command.len()..].trim();
        let invocation = if arguments.is_empty() {
            std::borrow::Cow::Borrowed(command)
        } else {
            std::borrow::Cow::Owned(format!("{command} {arguments}"))
        };
        match invocation.as_ref() {
            "/help" => {
                self.draft.submit();
                let mut commands = vec![
                    "Sessions  /agents · /new [path] · /fork · /load <id> · /rename <title> · /close · /delete <id>"
                        .to_owned(),
                    "Connection  /connect · /reconnect · /providers · /login · /mcp".to_owned(),
                    "Model  /models · /effort · /provider".to_owned(),
                    "Transcript  /details · /thoughts · /find <text> · /copy · /export [path] · /plan"
                        .to_owned(),
                    "Composer  /attach · /detach · /queue · /edit-queue · /clear-queue".to_owned(),
                    "Settings  /settings · /permissions · /yolo · /theme · /sidebar".to_owned(),
                    "Agent  /skills · /subagents · /subagent [name] · /agent <command>".to_owned(),
                    String::new(),
                    "Tab  Complete a command or argument".to_owned(),
                    "Ctrl+G  Open the Agents view".to_owned(),
                    "Click a header  Toggle actions, reasoning or tool output".to_owned(),
                    "Ctrl+O  Toggle all tool output".to_owned(),
                    "Wheel / PgUp / PgDn  Scroll the transcript".to_owned(),
                    "Esc  Close a picker or cancel the turn".to_owned(),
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
                self.draft.submit();
                self.show_sessions();
            }
            "/new" => {
                self.draft.submit();
                self.new_session();
            }
            text if text.starts_with("/new ") => {
                self.draft.submit();
                self.new_session_at(Some(&text["/new ".len()..]));
            }
            "/fork" => {
                self.draft.submit();
                self.fork_session();
            }
            text if text.starts_with("/fork ") => {
                self.draft.submit();
                self.transcript
                    .push(Role::Warning, "Use /fork with no arguments".into());
            }
            "/sidebar" => {
                self.draft.submit();
                self.toggle_sidebar();
            }
            "/thoughts" => {
                self.draft.submit();
                self.toggle_thoughts();
            }
            "/skills" => {
                self.draft.submit();
                self.show_skills();
            }
            "/subagents" => {
                self.draft.submit();
                if !self.child_sessions.is_empty() {
                    self.show_subagent_sessions();
                } else {
                    self.show_subagents();
                }
            }
            "/subagents roles" => {
                self.draft.submit();
                self.show_subagents();
            }
            "/subagent" => {
                self.draft.submit();
                self.open_latest_or_named_subagent("");
            }
            text if text.starts_with("/subagent ") => {
                self.draft.submit();
                self.open_latest_or_named_subagent(&text["/subagent ".len()..]);
            }
            text if text.starts_with("/load ") => {
                self.draft.submit();
                let id = text["/load ".len()..].trim();
                if id.is_empty() {
                    self.transcript
                        .push(Role::Warning, "Use /load <session id>".into());
                } else {
                    self.load_session(id.to_owned());
                }
            }
            "/rename" => {
                self.draft.submit();
                self.rename_session("");
            }
            text if text.starts_with("/rename ") => {
                self.draft.submit();
                self.rename_session(&text["/rename ".len()..]);
            }
            "/close" => {
                self.draft.submit();
                self.close_session(None);
            }
            text if text.starts_with("/close ") => {
                self.draft.submit();
                self.close_session(Some(text["/close ".len()..].trim().to_owned()));
            }
            "/delete" => {
                self.draft.submit();
                self.transcript
                    .push(Role::Warning, "Use /delete <session id>".into());
            }
            text if text.starts_with("/delete ") => {
                self.draft.submit();
                self.delete_session(text["/delete ".len()..].trim().to_owned());
            }
            "/mcp" => {
                self.draft.submit();
                self.show_mcp();
            }
            "/plan" => {
                self.draft.submit();
                self.toggle_plan();
            }
            "/providers" | "/provider" => {
                self.draft.submit();
                self.show_providers();
            }
            "/login" => {
                self.draft.submit();
                self.show_provider_login();
            }
            "/provider add" => {
                self.draft.submit();
                self.show_provider_form();
            }
            "/provider edit" | "/provider remove" => {
                self.draft.submit();
                self.show_providers();
            }
            text if text.starts_with("/provider add ") || text.starts_with("/provider edit ") => {
                self.draft.submit();
                let mut words = text.split_whitespace().skip(1);
                let (Some(operation), Some(id), Some(api_type)) =
                    (words.next(), words.next(), words.next())
                else {
                    self.provider_usage();
                    return;
                };
                let base_url = words
                    .next()
                    .filter(|value| *value != "-")
                    .unwrap_or_default();
                let models = words.next().map(super::providers::model_ids);
                if words.next().is_some() {
                    self.provider_usage();
                    return;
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
                self.draft.submit();
                let id = text["/provider remove ".len()..].trim();
                self.confirm_provider_removal(id.to_owned());
            }
            text if self.features.provider_routing && text.starts_with("/provider set ") => {
                self.draft.submit();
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
                self.draft.submit();
                let id = text["/provider disable ".len()..].trim();
                let request = DisableProviderRequest::new(id.to_owned());
                let _ = self
                    .actions
                    .unbounded_send(Action::DisableProviderRoute(request));
            }
            "/permissions" => {
                self.draft.submit();
                let choices = options::permissions_option(&self.options)
                    .map(|option| {
                        options::choices(option)
                            .into_iter()
                            .map(|choice| choice.value.0.as_ref())
                            .collect::<Vec<_>>()
                            .join(" · ")
                    })
                    .unwrap_or_else(|| "ask · reads · all".into());
                self.transcript.push(
                    Role::Note,
                    format!(
                        "Session approval mode · {}\n/permissions {choices}",
                        self.approval_mode.label()
                    ),
                );
            }
            "/yolo" => {
                self.draft.submit();
                if self.set_approval_mode(ApprovalMode::All) {
                    self.transcript.show_details(false);
                    if let Some(session) = &self.session {
                        self.session_details.insert(session.clone(), false);
                    }
                }
            }
            "/details" => {
                self.draft.submit();
                self.show_details_picker();
            }
            text if text.starts_with("/details ") => {
                self.draft.submit();
                self.apply_details(&text["/details ".len()..]);
            }
            text if text.starts_with("/permissions ") => {
                self.draft.submit();
                match ApprovalMode::parse(text["/permissions ".len()..].trim()) {
                    Some(mode) => {
                        self.set_approval_mode(mode);
                    }
                    None => self
                        .transcript
                        .push(Role::Warning, "Use /permissions ask · reads · all".into()),
                }
            }
            "/theme" => {
                self.draft.submit();
                self.transcript.push(
                    Role::Note,
                    format!("Theme · {}\n{}", self.theme, theme::NAMES.join(" · ")),
                );
            }
            text if text.starts_with("/theme ") => {
                self.draft.submit();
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
                self.draft.submit();
                self.print_settings();
            }
            text if text.starts_with("/settings ") => {
                self.draft.submit();
                self.apply_setting(text["/settings ".len()..].trim());
            }
            "/agent" => {
                self.draft.submit();
                if self.commands.is_empty() {
                    self.transcript.push(
                        Role::Command("/agent".into()),
                        "The agent has not advertised any commands".into(),
                    );
                } else {
                    let lines: Vec<String> = self
                        .commands
                        .iter()
                        .map(|command| {
                            let slash = format!("/{}", command.name);
                            let hint = command.hint_suffix();
                            let overlap = if is_local_command(&slash) {
                                " (overlaps local command)"
                            } else {
                                ""
                            };
                            format!(
                                "agent:/agent {}{hint}  {}{overlap}",
                                command.name, command.description
                            )
                        })
                        .collect();
                    self.transcript
                        .push(Role::Command("/agent".into()), lines.join("\n"));
                }
            }
            command if command.starts_with("/agent ") => {
                let command = command["/agent ".len()..].trim();
                let name = command.split_whitespace().next();
                if self
                    .commands
                    .iter()
                    .any(|advertised| name == Some(advertised.name.as_str()))
                {
                    if name.is_some_and(|name| is_local_command(&format!("/{name}"))) {
                        self.transcript.push(
                            Role::Note,
                            format!(
                                "{} also names a local command; this is the agent's",
                                name.unwrap_or_default()
                            ),
                        );
                    }
                    self.send_message(format!("/{command}"));
                } else {
                    self.transcript.push(
                        Role::Error,
                        "The agent did not advertise that command".into(),
                    );
                }
            }
            "/model" | "/models" => {
                self.draft.submit();
                self.show_setting(SessionConfigOptionCategory::Model);
            }
            "/effort" => {
                self.draft.submit();
                self.show_setting(SessionConfigOptionCategory::ThoughtLevel);
            }
            text if text.starts_with("/model ") || text.starts_with("/models ") => {
                self.draft.submit();
                self.set_config(
                    SessionConfigOptionCategory::Model,
                    text.split_once(' ').map_or("", |(_, value)| value.trim()),
                    Some(ModelChange::Explicit {
                        choose_effort: false,
                    }),
                );
            }
            text if text.starts_with("/effort ") => {
                self.draft.submit();
                self.set_config(
                    SessionConfigOptionCategory::ThoughtLevel,
                    text["/effort ".len()..].trim(),
                    None,
                );
            }
            "/connect" => {
                self.draft.submit();
                self.transcript.push(
                    Role::Command("/connect".into()),
                    "Remote   /connect wss://host/acp/agent [workspace]\nNative   /connect local [workspace]".into(),
                );
            }
            text if text.starts_with("/connect ") => {
                self.draft.submit();
                if self.turns > 0 || self.remote_busy() || self.preparing_switch || self.forking {
                    let message = if self.forking {
                        "Wait for the session fork to finish before changing the connection"
                    } else {
                        "Stop the running turn before changing the connection"
                    };
                    self.transcript.push(Role::Error, message.into());
                    return;
                }
                let (endpoint, workspace) = text["/connect ".len()..]
                    .trim()
                    .split_once(char::is_whitespace)
                    .unwrap_or((text["/connect ".len()..].trim(), ""));
                let cwd = (!workspace.trim().is_empty()).then(|| workspace.trim().into());
                self.local_effect = Some(LocalEffect::Connect(ConnectTarget {
                    endpoint: endpoint.into(),
                    cwd,
                }));
            }
            "/reconnect" => {
                self.draft.submit();
                self.reconnect();
            }
            "/copy" => {
                self.draft.submit();
                if self.turns > 0 || self.remote_busy() {
                    self.transcript.push(
                        Role::Warning,
                        "Wait for the turn to finish before copying".into(),
                    );
                } else if let Some(text) = self.transcript.latest_agent() {
                    self.local_effect = Some(LocalEffect::Copy(text.to_owned()));
                } else {
                    self.command_status = Some("No completed response to copy".into());
                }
            }
            command if command == "/export" || command.starts_with("/export ") => {
                self.draft.submit();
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
                    self.local_effect = Some(LocalEffect::Export {
                        path,
                        default_name,
                        content,
                    });
                } else {
                    self.command_status = Some("No conversation to export".into());
                }
            }
            text if text.starts_with("/find ") => {
                self.draft.submit();
                if !self.transcript.find(text["/find ".len()..].trim()) {
                    self.command_status = Some("No matching transcript text".into());
                }
            }
            command if command == "/attach" || command.starts_with("/attach ") => {
                self.draft.submit();
                if self.features.attachments {
                    self.local_effect = Some(LocalEffect::Attach(
                        command["/attach".len()..].trim().to_owned(),
                    ));
                } else {
                    self.transcript.push(
                        Role::Error,
                        "The agent does not accept embedded attachments".into(),
                    );
                }
            }
            command if command.starts_with("/detach ") => {
                self.draft.submit();
                let name = command["/detach ".len()..].trim();
                self.attachments
                    .retain(|attachment| attachment.name != name);
            }
            "/edit-queue" => {
                self.draft.submit();
                self.edit_queued_prompt();
            }
            "/clear-queue" => {
                self.draft.submit();
                self.queue.clear();
            }
            text if text.starts_with("/queue ") => {
                let text = text["/queue ".len()..].trim();
                if !text.is_empty()
                    && let Some(prompt) = self.prepare_prompt(text.to_owned())
                {
                    self.draft.submit();
                    self.queue.push_back(prompt);
                    self.flush_queue();
                }
            }
            _ if command == "/btw"
                && self.features.fork
                && self.agent_command("/btw").is_some() =>
            {
                self.draft.submit();
                self.start_btw(arguments);
            }
            _ if !is_local_command(command) => self.send_message(input),
            _ => self.transcript.push(
                Role::Warning,
                format!("Check the arguments for {command} · /help commands"),
            ),
        }
    }

    pub(super) fn edit_queued_prompt(&mut self) {
        if self.queue.is_empty() {
            self.command_status = Some("No queued messages to edit".into());
        } else if self.attachment_reads > 0 || !self.attachments.is_empty() {
            self.transcript.push(
                Role::Warning,
                "Send or detach staged files before editing a queued message".into(),
            );
        } else if let Some(prompt) = self.queue.pop_back() {
            self.draft.set_text(&format!("/queue {}", prompt.text));
            self.attachments = prompt.attachments;
        }
    }

    pub(super) fn send_message(&mut self, input: String) {
        if !self.ready {
            self.transcript.push(
                Role::Warning,
                "Not connected · use /reconnect, /new or /load <id>".into(),
            );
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

    pub(super) fn apply_details(&mut self, choice: &str) {
        let (show, save) = match choice {
            "on" => (true, false),
            "off" => (false, false),
            "always-on" => (true, true),
            "always-off" => (false, true),
            _ => {
                self.transcript.push(
                    Role::Warning,
                    "Use /details on · off · always-on · always-off".into(),
                );
                return;
            }
        };
        self.transcript.show_details(show);
        if save {
            self.preferences.show_details = show;
            self.save_preferences();
            if let Some(session) = &self.session {
                self.session_details.remove(session);
            }
        } else if let Some(session) = &self.session {
            self.session_details.insert(session.clone(), show);
        }
        let scope = if save {
            "saved default"
        } else {
            "this session"
        };
        self.command_status = Some(format!("Details {} · {scope}", on_off(show)));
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

    pub(super) fn set_config_by_id(&mut self, id: &SessionConfigId, input: &str) {
        let Some(index) = self.options.iter().position(|option| option.id == *id) else {
            self.transcript.push(
                Role::Warning,
                "The agent did not advertise this session setting".into(),
            );
            return;
        };
        let category = self.options[index]
            .category
            .clone()
            .unwrap_or(SessionConfigOptionCategory::ModelConfig);
        self.apply_config_option(index, category, input, None);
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
    ) {
        let option = &self.options[option_index];
        let Some(value) = options::value(option, input) else {
            self.transcript
                .push(Role::Warning, "Invalid configuration value".into());
            return;
        };
        let action = Action::SetOption {
            id: option.id.clone(),
            value,
            category,
            model_change,
        };
        if self.actions.unbounded_send(action).is_ok() {
            self.model_change_pending |= model_change.is_some();
        } else {
            self.transcript
                .push(Role::Warning, "The agent disconnected.".into());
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
