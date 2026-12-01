mod sessions;
mod settings;

use agent_client_protocol::v1::schema::{
    SessionConfigId, SessionConfigOptionCategory, SessionInfo,
};

use super::{App, DETAILS_CHOICES, Key, agents_actions::SessionDialog, mcp_view::McpDetails};
use crate::{
    acp::{ModelChange, SessionActivity, session_activity},
    options,
};

pub(super) enum Source {
    Sessions {
        items: Vec<SessionInfo>,
        cursor: Option<String>,
        all_workspaces: bool,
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
    Details,
    Skills,
    SubAgents,
    SubagentSessions,
    Mcp(Option<McpDetails>),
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

    pub fn title(&self) -> &str {
        match &self.source {
            Source::Sessions { .. } => "Agents",
            Source::Setting(SessionConfigOptionCategory::Model) => "Select a model",
            Source::Setting(_) => "Select reasoning effort",
            Source::ModelConfig { title, .. } => title.as_str(),
            Source::Details => "Transcript details",
            Source::Skills => "Skills",
            Source::SubAgents => "Subagents",
            Source::SubagentSessions => "Subagent sessions",
            Source::Mcp(_) => "MCP servers",
        }
    }

    pub fn status(&self, empty: bool) -> &str {
        match &self.source {
            Source::Sessions {
                error: Some(error), ..
            } => error,
            Source::Sessions { loading: true, .. } if empty => "Loading sessions…",
            Source::Sessions { .. } if empty && self.query.is_empty() => "No saved sessions",
            Source::Skills if empty && self.query.is_empty() => "No skills available",
            Source::SubAgents if empty && self.query.is_empty() => "No subagents available",
            Source::SubagentSessions if empty && self.query.is_empty() => {
                "No subagent sessions yet"
            }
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
                "  ↑/↓ select   Tab / Shift+Tab provider   Enter confirm"
            }
            Source::Setting(_) | Source::ModelConfig { .. } | Source::Details => {
                "  ↑/↓ select   Enter confirm   Esc close"
            }
            Source::Skills | Source::SubAgents => "  ↑/↓ move   Enter insert   Esc close",
            Source::SubagentSessions => "  ↑/↓ move   Enter inspect   x cancel   Esc close",
            Source::Mcp(_) => "  ↑/↓ move   Enter details   Esc close",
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
    pub(super) fn show_details_picker(&mut self) {
        self.picker = Some(Picker {
            source: Source::Details,
            query: String::new(),
            selected: usize::from(!self.transcript.details_shown()),
            provider_tab: 0,
        });
    }

    pub(super) fn show_mcp(&mut self) {
        self.picker = Some(Picker {
            source: Source::Mcp(None),
            query: String::new(),
            selected: 0,
            provider_tab: 0,
        });
    }

    pub(super) fn show_skills(&mut self) {
        self.picker = Some(Picker {
            source: Source::Skills,
            query: String::new(),
            selected: 0,
            provider_tab: 0,
        });
    }

    pub(super) fn show_subagents(&mut self) {
        self.picker = Some(Picker {
            source: Source::SubAgents,
            query: String::new(),
            selected: 0,
            provider_tab: 0,
        });
    }

    pub(super) fn picker_rows(&self, picker: &Picker) -> Vec<Row> {
        let tabs = self.model_provider_tabs(picker);
        let active_tab = tabs
            .get(picker.provider_tab.min(tabs.len().saturating_sub(1)))
            .map(|(id, _)| *id);
        let rows: Vec<Row> = match &picker.source {
            Source::Details => DETAILS_CHOICES
                .into_iter()
                .map(|(value, label)| Row {
                    value: value.into(),
                    label: label.into(),
                    detail: String::new(),
                    active: false,
                    session: None,
                })
                .collect(),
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
            Source::Sessions { items, .. } => self.session_picker_rows(items),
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
            if let Source::Sessions { items, .. } = &picker.source {
                if let Some(info) = items
                    .iter()
                    .find(|info| info.session_id.0.as_ref() == row.value)
                {
                    if self.features.managed_sessions
                        && session_activity(info).is_some_and(|state| state.attached_elsewhere)
                    {
                        return;
                    }
                    let cwd = info.cwd.clone();
                    self.picker = None;
                    if !row.active {
                        self.load_session_at(row.value.clone(), Some(cwd));
                    }
                }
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
                Source::Skills => self.draft.insert(&format!("${} ", row.value)),
                Source::SubAgents => self.draft.insert(&format!("#{} ", row.value)),
                Source::SubagentSessions => {
                    self.child_sessions.open(&row.value);
                }
                Source::Details => self.apply_details(&row.value),
                _ => {}
            }
            return;
        }
        if matches!(picker.source, Source::SubagentSessions)
            && matches!(key, Key::Text('x') | Key::Text('X'))
            && picker.query.is_empty()
            && let Some(row) = rows.get(picker.selected)
        {
            self.cancel_subagent_by_id(&row.value);
            return;
        }
        if matches!(key, Key::Escape) {
            self.picker = None;
            return;
        }
        if let Some(Picker {
            source:
                Source::Sessions {
                    items,
                    cursor,
                    all_workspaces,
                    error,
                    notice,
                    refresh,
                    ..
                },
            selected,
            ..
        }) = &mut self.picker
        {
            if matches!(key, Key::Tab) {
                items.clear();
                *notice = None;
                *cursor = None;
                *refresh = None;
                *all_workspaces = !*all_workspaces;
                *selected = 0;
                self.request_sessions(false);
                return;
            }
            if matches!(key, Key::Reconnect) {
                *error = None;
                *notice = None;
                *refresh = Some(Vec::new());
                self.request_sessions(false);
                return;
            }
        }
        let Some(picker) = &mut self.picker else {
            return;
        };
        match key {
            Key::HistoryUp => picker.selected = picker.selected.saturating_sub(1),
            Key::HistoryDown => picker.selected = (picker.selected + 1).min(last),
            Key::ScrollUp => picker.selected = picker.selected.saturating_sub(7),
            Key::ScrollDown => picker.selected = (picker.selected + 7).min(last),
            Key::Home => picker.selected = 0,
            Key::End => picker.selected = last,
            Key::Text(ch) if !matches!(picker.source, Source::Details) && !ch.is_control() => {
                picker.query.push(ch);
                picker.selected = 0;
            }
            Key::Backspace if !matches!(picker.source, Source::Details) => {
                picker.query.pop();
                picker.selected = 0;
            }
            _ => return,
        }
        self.maybe_page_sessions();
    }
}
