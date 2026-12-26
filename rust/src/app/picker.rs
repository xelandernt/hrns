mod sessions;
mod settings;

use agent_client_protocol::v1::schema::{
    SessionConfigId, SessionConfigOptionCategory, SessionInfo,
};

use super::{App, Key, agents_actions::SessionDialog, mcp_view::McpDetails};
use crate::{
    acp::{BrowseInfo, ModelChange, ProfileId, SessionActivity, session_activity},
    options,
    preferences::ApprovalMode,
    transcript::Role,
};

pub(super) enum Source {
    Sessions {
        items: Vec<SessionInfo>,
        cursor: Option<String>,
        /// The profile tab being shown.
        profile: ProfileId,
        /// The browsing connection serving `profile`, or `None` when it is the chat's.
        browse: Option<BrowseState>,
        loading: bool,
        error: Option<String>,
        refresh: Option<Vec<SessionInfo>>,
        dialog: Option<Box<SessionDialog>>,
        notice: Option<String>,
    },
    Setting(SessionConfigOptionCategory),
    ModelConfig {
        id: SessionConfigId,
        title: String,
        remaining: Vec<SessionConfigId>,
        choose_effort: bool,
    },
    Permissions,
    CodeMode,
    Theme,
    Details,
    Settings,
    AgentCommands,
    Detach,
    DeleteCurrentSession {
        id: String,
        title: Option<String>,
    },
    Skills,
    SubAgents,
    SubagentSessions,
    Shells,
    Mcp(Option<McpDetails>),
}

/// A browsing connection opened for another profile's tab.
pub(super) struct BrowseState {
    pub generation: u64,
    /// What the agent reported; `None` until it is connected.
    pub info: Option<BrowseInfo>,
}

pub(super) struct Picker {
    pub source: Source,
    pub query: String,
    pub selected: usize,
    pub provider_tab: usize,
}

pub(super) struct Row {
    pub value: String,
    pub label: String,
    pub detail: String,
    pub active: bool,
    pub session: Option<SessionDetails>,
}

pub(super) struct SessionDetails {
    pub workspace: String,
    pub activity: Option<SessionActivity>,
    pub updated: Option<String>,
}

impl Picker {
    pub fn is_agents(&self) -> bool {
        matches!(self.source, Source::Sessions { .. })
    }

    pub fn searchable(&self) -> bool {
        !matches!(
            self.source,
            Source::Setting(SessionConfigOptionCategory::ThoughtLevel)
                | Source::ModelConfig { .. }
                | Source::Permissions
                | Source::CodeMode
                | Source::Theme
                | Source::Details
                | Source::Settings
                | Source::Detach
                | Source::DeleteCurrentSession { .. }
        )
    }

    pub fn title(&self) -> &str {
        match &self.source {
            Source::Sessions { .. } => "Agents",
            Source::Setting(SessionConfigOptionCategory::Model) => "Select a model",
            Source::Setting(_) => "Select reasoning effort",
            Source::ModelConfig { title, .. } => title.as_str(),
            Source::Permissions => "Permissions",
            Source::CodeMode => "Code Mode",
            Source::Theme => "Theme",
            Source::Details => "Transcript details",
            Source::Settings => "Settings",
            Source::AgentCommands => "Agent commands",
            Source::Detach => "Detach file",
            Source::DeleteCurrentSession { .. } => "Delete current session",
            Source::Skills => "Skills",
            Source::SubAgents => "Subagents",
            Source::SubagentSessions => "Subagent sessions",
            Source::Shells => "Background shell commands",
            Source::Mcp(_) => "MCP servers",
        }
    }

    pub fn status(&self, empty: bool) -> &str {
        match &self.source {
            Source::Sessions {
                error: Some(error), ..
            } => error,
            Source::Sessions {
                browse: Some(BrowseState { info: None, .. }),
                ..
            } if empty => "Connecting…",
            Source::Sessions { loading: true, .. } if empty => "Loading sessions…",
            Source::Sessions { .. } if empty && self.query.is_empty() => "No saved sessions",
            Source::Skills if empty && self.query.is_empty() => "No skills available",
            Source::SubAgents if empty && self.query.is_empty() => "No subagents available",
            Source::SubagentSessions if empty && self.query.is_empty() => {
                "No subagent sessions yet"
            }
            Source::Shells if empty && self.query.is_empty() => "No background shell commands",
            Source::AgentCommands if empty && self.query.is_empty() => {
                "No advertised agent commands"
            }
            Source::Detach if empty && self.query.is_empty() => "No staged files",
            Source::Mcp(_) if empty && self.query.is_empty() => {
                "No configured MCP servers for this connection"
            }
            Source::Setting(SessionConfigOptionCategory::Model)
                if empty && self.query.is_empty() =>
            {
                "No models available for this provider"
            }
            _ if empty => "No matches",
            _ => "",
        }
    }

    pub fn hint(&self, provider_tabs: bool) -> &'static str {
        match self.source {
            Source::Sessions { .. } => "",
            Source::Setting(_) if provider_tabs => {
                "↑/↓ select · Tab / Shift+Tab provider · Enter confirm · Esc close"
            }
            Source::Setting(_)
            | Source::ModelConfig { .. }
            | Source::Permissions
            | Source::CodeMode
            | Source::Theme
            | Source::Details => "↑/↓ select · Enter confirm · Esc close",
            Source::Settings => "↑/↓ move · Enter change · Esc close",
            Source::AgentCommands => "↑/↓ select · Enter run · Esc close",
            Source::Detach => "↑/↓ select · Enter detach · Esc close",
            Source::DeleteCurrentSession { .. } => "↑/↓ select · Enter confirm · Esc cancel",
            Source::Skills | Source::SubAgents => "↑/↓ move · Enter insert · Esc close",
            Source::SubagentSessions => "↑/↓ move · Enter inspect · x cancel · Esc close",
            Source::Shells => "↑/↓ move · Enter view output · x stop · Esc close",
            Source::Mcp(_) => "↑/↓ move · Enter details · Esc close",
        }
    }

    fn matches(&self, row: &Row) -> bool {
        let query = self.query.to_lowercase();
        [&row.label, &row.value, &row.detail]
            .iter()
            .any(|text| text.to_lowercase().contains(&query))
    }
}

impl App {
    fn open_picker(&mut self, source: Source, select_active: bool) {
        let mut picker = Picker {
            source,
            query: String::new(),
            selected: 0,
            provider_tab: 0,
        };
        if select_active {
            let rows = self.picker_rows(&picker);
            picker.selected = rows.iter().position(|row| row.active).unwrap_or(0);
        }
        self.picker = Some(picker);
    }

    pub(super) fn show_permissions_picker(&mut self) {
        self.open_picker(Source::Permissions, true);
    }

    pub(super) fn show_code_mode_picker(&mut self) {
        if options::code_mode(&self.options).is_none() {
            self.transcript.push(
                Role::Warning,
                "The agent did not advertise Code Mode".into(),
            );
            return;
        }
        self.open_picker(Source::CodeMode, true);
    }

    pub(super) fn show_theme_picker(&mut self) {
        self.open_picker(Source::Theme, true);
    }

    pub(super) fn show_settings_picker(&mut self) {
        self.open_picker(Source::Settings, false);
    }

    pub(super) fn show_agent_commands_picker(&mut self) {
        if self.commands.is_empty() {
            self.transcript.push(
                Role::Command("/agent".into()),
                "The agent has not advertised any commands".into(),
            );
            return;
        }
        self.open_picker(Source::AgentCommands, false);
    }

    pub(super) fn show_detach_picker(&mut self) {
        if self.attachments.is_empty() {
            self.command_status = Some("No staged files to detach".into());
            return;
        }
        self.open_picker(Source::Detach, false);
    }

    pub(super) fn show_delete_current_session(&mut self) {
        let Some(id) = self.session.clone() else {
            self.command_status = Some("There is no current session to delete".into());
            return;
        };
        if let Some(message) = self.session_delete_blocker(&id) {
            self.transcript.push(Role::Warning, message.into());
            return;
        }
        self.open_picker(
            Source::DeleteCurrentSession {
                id,
                title: self.session_title.clone(),
            },
            false,
        );
    }

    pub(super) fn show_details_picker(&mut self) {
        self.open_picker(Source::Details, true);
    }

    pub(super) fn show_shells(&mut self) {
        self.open_picker(Source::Shells, false);
    }

    pub(super) fn show_mcp(&mut self) {
        self.open_picker(Source::Mcp(None), false);
    }

    pub(super) fn show_skills(&mut self) {
        self.open_picker(Source::Skills, false);
    }

    pub(super) fn show_subagents(&mut self) {
        self.open_picker(Source::SubAgents, false);
    }

    pub(super) fn picker_rows(&self, picker: &Picker) -> Vec<Row> {
        let tabs = self.model_provider_tabs(picker);
        let active_tab = tabs
            .get(picker.provider_tab.min(tabs.len().saturating_sub(1)))
            .map(|(id, _)| *id);
        let rows: Vec<Row> = match &picker.source {
            Source::Permissions => self.permissions_picker_rows(),
            Source::CodeMode => self.code_mode_picker_rows(),
            Source::Theme => self.theme_picker_rows(),
            Source::Details => self.details_picker_rows(),
            Source::Settings => self.settings_picker_rows(),
            Source::AgentCommands => self
                .commands
                .iter()
                .map(|command| {
                    let slash = format!("/{}", command.name);
                    let hint = command.hint_suffix();
                    let detail = if super::is_local_command(&slash) {
                        format!("{} (overlaps local command)", command.description)
                    } else {
                        command.description.clone()
                    };
                    Row {
                        value: command.name.clone(),
                        label: format!("/{}{hint}", command.name),
                        detail,
                        active: false,
                        session: None,
                    }
                })
                .collect(),
            Source::Detach => self
                .attachments
                .iter()
                .map(|attachment| Row {
                    value: attachment.name.clone(),
                    label: attachment.name.clone(),
                    detail: format!("{} bytes", attachment.size),
                    active: false,
                    session: None,
                })
                .collect(),
            Source::DeleteCurrentSession { id, title } => {
                let target = title
                    .as_deref()
                    .filter(|text| !text.is_empty())
                    .unwrap_or(id.as_str());
                vec![
                    Row {
                        value: "cancel".into(),
                        label: "Cancel".into(),
                        detail: "Keep this session open".into(),
                        active: false,
                        session: None,
                    },
                    Row {
                        value: "delete".into(),
                        label: "Delete session".into(),
                        detail: format!("Permanently delete \"{target}\" and return to Agents"),
                        active: false,
                        session: None,
                    },
                ]
            }
            Source::Mcp(_) => self
                .mcp_health
                .iter()
                .map(|item| Row {
                    value: item.name.clone(),
                    label: item.name.clone(),
                    detail: self.mcp_status(item).to_owned(),
                    active: false,
                    session: None,
                })
                .collect(),
            Source::Skills => self
                .skills
                .iter()
                .filter(|skill| skill.user_invocable)
                .map(|skill| Row {
                    value: skill.id.clone(),
                    label: skill.label().to_owned(),
                    detail: skill.description.clone(),
                    active: false,
                    session: None,
                })
                .collect(),
            Source::SubAgents => self
                .subagents
                .iter()
                .map(|agent| Row {
                    value: agent.id.clone(),
                    label: agent.label().to_owned(),
                    detail: agent.description.clone(),
                    active: false,
                    session: None,
                })
                .collect(),
            Source::SubagentSessions => self
                .child_sessions
                .iter()
                .rev()
                .map(|child| {
                    let mut parts = vec![child.state_label().to_owned()];
                    let count = child.steps.len();
                    if count > 0 {
                        parts.push(format!(
                            "{count} {}",
                            if count == 1 { "step" } else { "steps" }
                        ));
                    }
                    if let Some(model) = child.model.as_deref().filter(|m| !m.is_empty()) {
                        parts.push(model.to_owned());
                    }
                    if let Some(desc) = child.description.as_deref().filter(|d| !d.is_empty()) {
                        parts.push(desc.to_owned());
                    }
                    Row {
                        value: child.session_id.clone(),
                        label: child.title.clone(),
                        detail: parts.join(" · "),
                        active: self.child_sessions.active_view_id()
                            == Some(child.session_id.as_str()),
                        session: None,
                    }
                })
                .collect(),
            Source::Shells => self.shell_picker_rows(),
            Source::Sessions { items, browse, .. } => {
                self.session_picker_rows(items, browse.as_ref())
            }
            Source::Setting(category) => self
                .options
                .iter()
                .find(|option| options::matches_category(option, category))
                .map(|option| {
                    let grouped = active_tab.and_then(|tab| {
                        options::groups(option)
                            .iter()
                            .find(|group| group.group.0.as_ref() == tab)
                            .map(|group| (Some(group.group.0.as_ref()), group.options.as_slice()))
                    });
                    settings::config_option_rows(option, grouped)
                })
                .unwrap_or_default(),
            Source::ModelConfig { id, .. } => self
                .options
                .iter()
                .find(|option| option.id == *id)
                .map(|option| settings::config_option_rows(option, None))
                .unwrap_or_default(),
        };
        if picker.query.is_empty() {
            return rows;
        }
        rows.into_iter().filter(|row| picker.matches(row)).collect()
    }

    pub(super) fn picker_key(&mut self, key: Key) {
        if self.mcp_picker_key(key) {
            return;
        }
        let Some(picker) = &self.picker else { return };
        if matches!(key, Key::Tab | Key::BackTab) {
            let count = self.model_provider_tabs(picker).len();
            if count > 1 {
                let current = picker.provider_tab.min(count - 1);
                let offset = if matches!(key, Key::Tab) {
                    1
                } else {
                    count - 1
                };
                if let Some(picker) = &mut self.picker {
                    picker.provider_tab = (current + offset) % count;
                    picker.selected = 0;
                }
                return;
            }
        }
        let rows = self.picker_rows(picker);
        let last = rows.len().saturating_sub(1);
        if matches!(key, Key::Enter) {
            let Some(row) = rows.get(picker.selected) else {
                return;
            };
            if let Source::Sessions {
                items,
                browse,
                profile,
                ..
            } = &picker.source
            {
                if let Some(info) = items
                    .iter()
                    .find(|info| info.session_id.0.as_ref() == row.value)
                {
                    let managed = browse
                        .as_ref()
                        .map_or(self.features.managed_sessions, |state| {
                            state
                                .info
                                .as_ref()
                                .is_some_and(|info| info.managed_sessions)
                        });
                    if managed
                        && session_activity(info).is_some_and(|state| state.attached_elsewhere)
                    {
                        return;
                    }
                    let cwd = info.cwd.clone();
                    if browse.is_some() {
                        let profile = profile.clone();
                        self.open_profile(
                            profile,
                            crate::acp::SessionTarget {
                                cwd: Some(cwd),
                                session: Some(row.value.clone()),
                            },
                        );
                        return;
                    }
                    self.picker = None;
                    if !row.active {
                        self.load_session_at(row.value.clone(), Some(cwd));
                    }
                }
                return;
            }
            if matches!(picker.source, Source::Settings) {
                let setting = row.value.clone();
                self.cycle_setting(&setting);
                return;
            }
            let Some(picker) = self.picker.take() else {
                return;
            };
            match picker.source {
                Source::Setting(SessionConfigOptionCategory::Model)
                    if row.active && !self.features.provider_editor =>
                {
                    self.choose_model_followups();
                }
                Source::Setting(category)
                    if !row.active || category == SessionConfigOptionCategory::Model =>
                {
                    let model_change = (category == SessionConfigOptionCategory::Model).then_some(
                        ModelChange::Explicit {
                            choose_effort: true,
                        },
                    );
                    self.set_config(category, &row.value, model_change);
                }
                Source::ModelConfig {
                    id,
                    remaining,
                    choose_effort,
                    ..
                } => {
                    if !row.active {
                        self.set_config_by_id(&id, &row.value);
                    }
                    self.advance_model_followups(remaining, choose_effort);
                }
                Source::Permissions => {
                    if let Some(mode) = ApprovalMode::parse(&row.value) {
                        self.set_approval_mode(mode);
                    }
                }
                Source::Theme => self.set_theme(row.value.clone()),
                Source::AgentCommands => {
                    let name = row.value.clone();
                    let command = self
                        .commands
                        .iter()
                        .find(|advertised| advertised.name == name);
                    let needs_input = command.is_some_and(|advertised| {
                        advertised
                            .input_hint
                            .as_deref()
                            .is_some_and(|hint| !hint.is_empty())
                    });
                    if needs_input {
                        let slash = format!("/{name}");
                        let text = if super::is_local_command(&slash) {
                            format!("/agent {name} ")
                        } else {
                            format!("{slash} ")
                        };
                        self.draft.set_text(&text);
                        self.refresh_completion();
                    } else {
                        self.run_agent_command(&name);
                    }
                }
                Source::Detach => {
                    let name = row.value.clone();
                    self.attachments
                        .retain(|attachment| attachment.name != name);
                    self.command_status = Some(format!("Detached {name}"));
                }
                Source::DeleteCurrentSession { id, .. } if row.value == "delete" => {
                    if let Err(message) = self.request_session_delete(&id) {
                        self.transcript.push(Role::Warning, message.into());
                    } else {
                        self.open_agents_after_delete = Some(id);
                        self.command_status = Some("Deleting session…".into());
                    }
                }
                Source::Skills => self.draft.insert(&format!("${} ", row.value)),
                Source::SubAgents => self.draft.insert(&format!("#{} ", row.value)),
                Source::SubagentSessions => {
                    self.child_sessions.open(&row.value);
                }
                Source::Shells => self.view_shell(&row.value),
                Source::CodeMode => self.apply_code_mode(&row.value),
                Source::Details => self.apply_details(&row.value),
                _ => {}
            }
            return;
        }
        if matches!(picker.source, Source::SubagentSessions | Source::Shells)
            && matches!(key, Key::Text('x') | Key::Text('X'))
            && picker.query.is_empty()
            && let Some(row) = rows.get(picker.selected)
        {
            if matches!(picker.source, Source::Shells) {
                self.stop_background_shell(&row.value);
            } else {
                self.cancel_subagent_by_id(&row.value);
            }
            return;
        }
        if matches!(key, Key::Escape) {
            self.picker = None;
            return;
        }
        if matches!(key, Key::Tab | Key::BackTab) && picker.is_agents() {
            self.cycle_profile(matches!(key, Key::Tab));
            return;
        }
        if matches!(key, Key::Reconnect)
            && let Some(shown) = self.shown_profile()
            && let through_chat = self.lists_through_chat(&shown)
            && let Some(Picker {
                source:
                    Source::Sessions {
                        browse,
                        error,
                        notice,
                        refresh,
                        ..
                    },
                ..
            }) = &mut self.picker
        {
            if browse.is_some() || !through_chat {
                // A browsing connection is reopened, which also retries a failed one. The
                // chat's tab moves to one once the chat connection has closed, and back.
                self.show_profile(shown);
            } else {
                *error = None;
                *notice = None;
                *refresh = Some(Vec::new());
                self.request_sessions(false);
            }
            return;
        }
        let Some(picker) = &mut self.picker else {
            return;
        };
        let searchable = picker.searchable();
        match key {
            Key::HistoryUp => picker.selected = picker.selected.saturating_sub(1),
            Key::HistoryDown => picker.selected = (picker.selected + 1).min(last),
            Key::ScrollUp => picker.selected = picker.selected.saturating_sub(7),
            Key::ScrollDown => picker.selected = (picker.selected + 7).min(last),
            Key::Home => picker.selected = 0,
            Key::End => picker.selected = last,
            Key::Text(ch) if searchable && !ch.is_control() => {
                picker.query.push(ch);
                picker.selected = 0;
            }
            Key::Backspace if searchable => {
                picker.query.pop();
                picker.selected = 0;
            }
            _ => return,
        }
        self.maybe_page_sessions();
    }
}
