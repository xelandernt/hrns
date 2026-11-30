use std::collections::HashMap;

use agent_client_protocol::v1::schema::{
    SessionConfigId, SessionConfigKind, SessionConfigOption, SessionConfigOptionCategory,
    SessionConfigSelectOption, SessionInfo,
};

use super::{App, DETAILS_CHOICES, Key, agents_actions::SessionDialog, mcp_view::McpDetails};
use crate::{
    acp::{Action, ExecutionStatus, ModelChange, SessionActivity, SessionPage, session_activity},
    options,
    transcript::Role,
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

impl SessionDetails {
    pub fn status(&self) -> &'static str {
        match self.activity.as_ref().map(|activity| activity.status) {
            Some(ExecutionStatus::Running) => "Running",
            Some(ExecutionStatus::Waiting) => "Needs input",
            Some(ExecutionStatus::Idle) => "Idle",
            None => "Saved",
        }
    }

    pub fn attached_elsewhere(&self) -> bool {
        self.activity
            .as_ref()
            .is_some_and(|activity| activity.attached_elsewhere)
    }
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

fn config_option_rows(
    option: &SessionConfigOption,
    group_choices: Option<(Option<&str>, &[SessionConfigSelectOption])>,
) -> Vec<Row> {
    match &option.kind {
        SessionConfigKind::Select(select) => {
            let (group_id, choices): (Option<&str>, Vec<&SessionConfigSelectOption>) =
                match group_choices {
                    Some((group_id, list)) => (group_id, list.iter().collect()),
                    None => (None, options::choices(option)),
                };
            choices
                .into_iter()
                .map(|choice| {
                    let value = choice.value.to_string();
                    let active = choice.value == select.current_value;
                    let detail = choice
                        .description
                        .clone()
                        .or_else(|| {
                            group_id
                                .filter(|provider| {
                                    !choice.name.starts_with(&format!("{provider}:"))
                                })
                                .map(|provider| format!("{provider} · {value}"))
                        })
                        .unwrap_or_else(|| {
                            if choice.name == value {
                                String::new()
                            } else {
                                value.clone()
                            }
                        });
                    Row {
                        value,
                        label: choice.name.clone(),
                        detail,
                        active,
                        session: None,
                    }
                })
                .collect()
        }
        SessionConfigKind::Boolean(toggle) => [("on", "On", true), ("off", "Off", false)]
            .into_iter()
            .map(|(value, label, state)| Row {
                value: value.into(),
                label: label.into(),
                detail: option.description.clone().unwrap_or_default(),
                active: toggle.current_value == state,
                session: None,
            })
            .collect(),
        _ => Vec::new(),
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

    pub(super) fn show_sessions(&mut self) {
        self.picker = Some(Picker {
            source: Source::Sessions {
                items: Vec::new(),
                cursor: None,
                all_workspaces: self.managed_sessions,
                loading: false,
                error: None,
                refresh: None,
                dialog: None,
                notice: None,
            },
            query: String::new(),
            selected: 0,
            provider_tab: 0,
        });
        self.request_sessions(false);
    }

    #[cfg(not(target_family = "wasm"))]
    pub fn refresh_agents(&mut self) {
        if self.managed_sessions
            && self.ready
            && let Some(Picker {
                source:
                    Source::Sessions {
                        loading: false,
                        error: None,
                        refresh,
                        ..
                    },
                ..
            }) = &mut self.picker
        {
            *refresh = Some(Vec::new());
            self.request_sessions(false);
        }
    }

    pub(super) fn load_waiting_sessions(&mut self) {
        if matches!(
            self.picker.as_ref().map(|picker| &picker.source),
            Some(Source::Sessions { loading: true, .. })
        ) {
            self.request_sessions(false);
        }
    }

    fn request_sessions(&mut self, next: bool) {
        let Some(Picker {
            source:
                Source::Sessions {
                    loading,
                    error,
                    cursor,
                    all_workspaces,
                    ..
                },
            ..
        }) = &mut self.picker
        else {
            return;
        };
        self.session_request = self.session_request.wrapping_add(1);
        if !self.ready && matches!(self.status, "Connecting" | "Reconnecting") {
            *loading = true;
            *error = None;
            return;
        }
        *loading = self.ready
            && self
                .actions
                .unbounded_send(Action::ListSessions {
                    request_id: self.session_request,
                    cursor: if next { cursor.clone() } else { None },
                    cwd: if *all_workspaces {
                        None
                    } else {
                        self.workspace.as_ref().map(Into::into)
                    },
                })
                .is_ok();
        *error = (!*loading).then(|| "Connect to an agent to list sessions".into());
    }

    pub(super) fn sessions_received(
        &mut self,
        request_id: u64,
        result: Result<SessionPage, String>,
    ) {
        if request_id != self.session_request {
            return;
        }
        let selection = self.picker.as_ref().and_then(|picker| {
            self.picker_rows(picker)
                .get(picker.selected)
                .map(|row| row.value.clone())
        });
        let Some(Picker {
            source:
                Source::Sessions {
                    items,
                    cursor,
                    loading,
                    error,
                    refresh,
                    ..
                },
            ..
        }) = &mut self.picker
        else {
            return;
        };
        *loading = false;
        match result {
            Ok(page) => {
                *cursor = page.cursor.filter(|next| cursor.as_ref() != Some(next));
                if let Some(snapshot) = refresh {
                    snapshot.extend(page.items);
                    if snapshot.len() < items.len() && cursor.is_some() {
                        self.request_sessions(true);
                        return;
                    }
                    *items = std::mem::take(snapshot);
                    *refresh = None;
                    self.restore_agents_selection(selection.as_deref());
                    self.maybe_page_sessions();
                    return;
                }
                for session in page.items {
                    if !items
                        .iter()
                        .any(|item| item.session_id == session.session_id)
                    {
                        items.push(session);
                    }
                }
                self.restore_agents_selection(selection.as_deref());
            }
            Err(message) => {
                *refresh = None;
                *error = Some(message);
            }
        }
        self.maybe_page_sessions();
    }

    fn restore_agents_selection(&mut self, selection: Option<&str>) {
        let Some(picker) = &self.picker else {
            return;
        };
        let rows = self.picker_rows(picker);
        let selected = rows
            .iter()
            .position(|row| Some(row.value.as_str()) == selection)
            .unwrap_or_else(|| picker.selected.min(rows.len().saturating_sub(1)));
        if let Some(picker) = &mut self.picker {
            picker.selected = selected;
        }
    }

    pub(super) fn remove_agent_session(&mut self, id: &str) {
        let Some(Picker {
            source: Source::Sessions { items, refresh, .. },
            ..
        }) = &mut self.picker
        else {
            return;
        };
        items.retain(|item| item.session_id.0.as_ref() != id);
        *refresh = Some(Vec::new());
        self.restore_agents_selection(None);
        self.request_sessions(false);
    }

    pub(super) fn update_agent_session_title(&mut self, id: &str, title: String) {
        let selection = self.picker.as_ref().and_then(|picker| {
            self.picker_rows(picker)
                .get(picker.selected)
                .map(|row| row.value.clone())
        });
        let Some(Picker {
            source: Source::Sessions { items, refresh, .. },
            ..
        }) = &mut self.picker
        else {
            return;
        };
        for item in items.iter_mut() {
            if item.session_id.0.as_ref() == id {
                item.title = Some(title.clone());
            }
        }
        if let Some(snapshot) = refresh.as_mut() {
            for item in snapshot.iter_mut() {
                if item.session_id.0.as_ref() == id {
                    item.title = Some(title.clone());
                }
            }
        }
        self.restore_agents_selection(selection.as_deref());
    }

    pub(super) fn maybe_page_sessions(&mut self) {
        let Some(picker) = self.picker.as_ref() else {
            return;
        };
        if let Source::Sessions {
            cursor: Some(_),
            loading: false,
            error: None,
            ..
        } = &picker.source
            && (self.picker_rows(picker).len() <= picker.selected + 3)
        {
            self.request_sessions(true);
        }
    }

    pub(super) fn model_provider_tabs(&self, picker: &Picker) -> Vec<(&str, &str)> {
        if !matches!(
            picker.source,
            Source::Setting(SessionConfigOptionCategory::Model)
        ) {
            return Vec::new();
        }
        let Some(option) = options::model_option(&self.options) else {
            return Vec::new();
        };
        options::groups(option)
            .iter()
            .map(|group| (group.group.0.as_ref(), group.name.as_str()))
            .collect()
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
            Source::Sessions { items, .. } => workspace_sessions(items)
                .into_iter()
                .map(|item| {
                    let value = item.session_id.to_string();
                    let active = self.session.as_deref() == Some(&value);
                    let session = SessionDetails {
                        workspace: item.cwd.display().to_string(),
                        activity: self
                            .managed_sessions
                            .then(|| session_activity(item))
                            .flatten(),
                        updated: item
                            .updated_at
                            .as_ref()
                            .map(|timestamp| timestamp.replace('T', " ")),
                    };
                    let owner = if session.attached_elsewhere() {
                        "Open in another TUI"
                    } else {
                        ""
                    };
                    let detail = format!(
                        "{} {} {} {owner}",
                        session.workspace,
                        session.status(),
                        session.updated.as_deref().unwrap_or("")
                    );
                    Row {
                        active,
                        value,
                        label: item
                            .title
                            .clone()
                            .filter(|title| !title.is_empty())
                            .unwrap_or_else(|| {
                                item.cwd.file_name().map_or_else(
                                    || "Untitled session".into(),
                                    |directory| {
                                        format!("Untitled · {}", directory.to_string_lossy())
                                    },
                                )
                            }),
                        detail,
                        session: Some(session),
                    }
                })
                .collect(),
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
                    config_option_rows(option, grouped)
                })
                .unwrap_or_default(),
            Source::ModelConfig { id, .. } => self
                .options
                .iter()
                .find(|option| option.id == *id)
                .map(|option| config_option_rows(option, None))
                .unwrap_or_default(),
        };
        if picker.query.is_empty() {
            return rows;
        }
        rows.into_iter().filter(|row| picker.matches(row)).collect()
    }

    pub(super) fn show_setting(&mut self, category: SessionConfigOptionCategory) {
        if !self.open_setting(category) {
            self.transcript.push(
                Role::Note,
                "The agent advertised no choices for this setting".into(),
            );
        }
    }

    pub(super) fn choose_model_followups(&mut self) {
        let model_configs: Vec<SessionConfigId> = options::model_config_options(&self.options)
            .into_iter()
            .map(|option| option.id.clone())
            .collect();
        self.advance_model_followups(model_configs, true);
    }

    fn advance_model_followups(
        &mut self,
        mut remaining: Vec<SessionConfigId>,
        choose_effort: bool,
    ) {
        while !remaining.is_empty() {
            let id = remaining.remove(0);
            let Some(option) = self.options.iter().find(|option| option.id == id) else {
                continue;
            };
            let title = format!("Select {}", option.name.to_lowercase());
            let mut picker = Picker {
                source: Source::ModelConfig {
                    id,
                    title,
                    remaining: remaining.clone(),
                    choose_effort,
                },
                query: String::new(),
                selected: 0,
                provider_tab: 0,
            };
            let rows = self.picker_rows(&picker);
            if rows.is_empty() {
                continue;
            }
            picker.selected = rows.iter().position(|row| row.active).unwrap_or(0);
            self.picker = Some(picker);
            return;
        }
        if choose_effort {
            self.open_setting(SessionConfigOptionCategory::ThoughtLevel);
        }
    }

    fn open_setting(&mut self, category: SessionConfigOptionCategory) -> bool {
        let mut picker = Picker {
            source: Source::Setting(category),
            query: String::new(),
            selected: 0,
            provider_tab: 0,
        };
        let tabs = self.model_provider_tabs(&picker);
        let preferred = self
            .selected_provider
            .as_ref()
            .and_then(|selected| tabs.iter().position(|(id, _)| *id == selected.id.as_str()));
        let active = options::selected_model_provider(&self.options)
            .and_then(|provider| tabs.iter().position(|(id, _)| *id == provider));
        picker.provider_tab = preferred.or(active).unwrap_or_default();
        let rows = self.picker_rows(&picker);
        if rows.is_empty() && tabs.is_empty() {
            return false;
        }
        picker.selected = rows.iter().position(|row| row.active).unwrap_or(0);
        self.picker = Some(picker);
        true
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
                    if self.managed_sessions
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
            let source = self.picker.take().expect("picker is open").source;
            match source {
                Source::Setting(SessionConfigOptionCategory::Model)
                    if row.active && !self.provider_editor =>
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

fn workspace_sessions(items: &[SessionInfo]) -> Vec<&SessionInfo> {
    // Session pages arrive newest first. A workspace takes the position of its newest session.
    let mut workspace_positions = HashMap::new();
    let mut sessions: Vec<_> = items
        .iter()
        .enumerate()
        .map(|(index, item)| (*workspace_positions.entry(&item.cwd).or_insert(index), item))
        .collect();
    sessions.sort_by_key(|&(position, _)| position);
    sessions.into_iter().map(|(_, item)| item).collect()
}
