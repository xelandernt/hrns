use agent_client_protocol::v1::schema::{
    SessionConfigId, SessionConfigKind, SessionConfigOption, SessionConfigOptionCategory,
    SessionConfigSelectOption,
};

use super::{Picker, Row, Source};
use crate::app::{App, CODE_MODE_CHOICES, DETAILS_CHOICES, DetailsMode};
use crate::preferences::ApprovalMode;
use crate::{options, theme, transcript::Role};

pub(super) fn config_option_rows(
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
    pub(in crate::app) fn model_provider_tabs(&self, picker: &Picker) -> Vec<(&str, &str)> {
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

    pub(in crate::app) fn show_setting(&mut self, category: SessionConfigOptionCategory) {
        if !self.open_setting(category) {
            self.transcript.push(
                Role::Note,
                "The agent advertised no choices for this setting".into(),
            );
        }
    }

    pub(in crate::app) fn choose_model_followups(&mut self) {
        let model_configs: Vec<SessionConfigId> = options::model_config_options(&self.options)
            .into_iter()
            .map(|option| option.id.clone())
            .collect();
        self.advance_model_followups(model_configs, true);
    }

    pub(super) fn advance_model_followups(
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

    pub(super) fn permissions_picker_rows(&self) -> Vec<Row> {
        if let Some(option) = options::permissions_option(&self.options) {
            return config_option_rows(option, None);
        }
        [
            (
                "ask",
                "Ask",
                "Ask before approving tools",
                ApprovalMode::Ask,
            ),
            (
                "reads",
                "Reads",
                "Approve read-only tools",
                ApprovalMode::Reads,
            ),
            ("all", "All", "Approve all tools", ApprovalMode::All),
        ]
        .into_iter()
        .map(|(value, label, detail, mode)| Row {
            value: value.into(),
            label: label.into(),
            detail: detail.into(),
            active: self.approval_mode == mode,
            session: None,
        })
        .collect()
    }

    pub(super) fn theme_picker_rows(&self) -> Vec<Row> {
        theme::NAMES
            .into_iter()
            .map(|name| Row {
                value: name.into(),
                label: name.into(),
                detail: String::new(),
                active: self.theme == name,
                session: None,
            })
            .collect()
    }

    pub(super) fn code_mode_picker_rows(&self) -> Vec<Row> {
        let Some(current) = options::code_mode(&self.options) else {
            return Vec::new();
        };
        let effective = self
            .pending_code_modes
            .back()
            .map_or(current, |req| req.enabled);
        let session_override = self
            .session
            .as_deref()
            .is_some_and(|id| self.session_code_mode_override.contains(id));
        #[cfg(not(target_family = "wasm"))]
        let saved_default = self.code_mode_default;
        #[cfg(target_family = "wasm")]
        let saved_default: Option<bool> = None;
        let matches_saved = !session_override && saved_default == Some(effective);
        CODE_MODE_CHOICES
            .into_iter()
            .filter(|(value, _)| cfg!(not(target_family = "wasm")) || !value.starts_with("always-"))
            .map(|(value, label)| {
                let active = match value {
                    "on" => !matches_saved && effective,
                    "off" => !matches_saved && !effective,
                    "always-on" => matches_saved && effective,
                    "always-off" => matches_saved && !effective,
                    _ => false,
                };
                let detail = match value {
                    "always-on" | "always-off" => "Saved in config.toml for new sessions",
                    _ => "Applies next turn",
                };
                Row {
                    value: value.into(),
                    label: label.into(),
                    detail: detail.into(),
                    active,
                    session: None,
                }
            })
            .collect()
    }

    pub(super) fn details_picker_rows(&self) -> Vec<Row> {
        let mode = self.transcript.details_mode().label();
        let session_override = self
            .session
            .as_deref()
            .and_then(|id| self.session_details.get(id))
            .is_some();
        DETAILS_CHOICES
            .into_iter()
            .map(|(value, label)| {
                let active = if session_override {
                    value == mode
                } else {
                    value.strip_prefix("always-") == Some(mode)
                };
                Row {
                    value: value.into(),
                    label: label.into(),
                    detail: String::new(),
                    active,
                    session: None,
                }
            })
            .collect()
    }

    pub(super) fn settings_picker_rows(&self) -> Vec<Row> {
        let on_off = |value: bool| if value { "on" } else { "off" };
        let details_state = self.transcript.details_mode().label();
        let details_scope = if self
            .session
            .as_deref()
            .and_then(|id| self.session_details.get(id))
            .is_some()
        {
            "this session"
        } else {
            "saved default"
        };
        let mut rows = vec![
            Row {
                value: "theme".into(),
                label: format!("Theme · {}", self.theme),
                detail: "Cycle terminal color theme".into(),
                active: false,
                session: None,
            },
            Row {
                value: "permissions".into(),
                label: format!("Permissions · {}", self.approval_mode.label()),
                detail: "Cycle session tool approval mode".into(),
                active: false,
                session: None,
            },
            Row {
                value: "sidebar".into(),
                label: format!("Sidebar · {}", on_off(self.preferences.sidebar)),
                detail: "Toggle the activity sidebar".into(),
                active: false,
                session: None,
            },
            Row {
                value: "thoughts".into(),
                label: format!("Reasoning · {}", on_off(self.preferences.show_thoughts)),
                detail: "Show or collapse reasoning blocks".into(),
                active: false,
                session: None,
            },
            Row {
                value: "details".into(),
                label: format!("Agent actions · {details_state} ({details_scope})"),
                detail: "Cycle agent action visibility for this session".into(),
                active: false,
                session: None,
            },
            Row {
                value: "tools".into(),
                label: format!("Tool output · {}", on_off(self.transcript.tools_expanded())),
                detail: "Expand or collapse tool output in the transcript".into(),
                active: false,
                session: None,
            },
        ];
        if cfg!(not(target_family = "wasm")) {
            rows.push(Row {
                value: "shell-responses".into(),
                label: format!(
                    "Shell responses · {}",
                    on_off(self.preferences.respond_to_shell_commands)
                ),
                detail: "Let the agent respond when a ! command finishes".into(),
                active: false,
                session: None,
            });
        }
        rows
    }

    pub(super) fn cycle_setting(&mut self, setting: &str) {
        match setting {
            "theme" => {
                let current = theme::NAMES
                    .iter()
                    .position(|name| *name == self.theme)
                    .unwrap_or(0);
                let next = theme::NAMES[(current + 1) % theme::NAMES.len()];
                self.set_theme(next.to_owned());
            }
            "permissions" => {
                let available: Vec<ApprovalMode> = options::permissions_option(&self.options)
                    .map(|option| {
                        options::choices(option)
                            .into_iter()
                            .filter_map(|choice| ApprovalMode::parse(choice.value.0.as_ref()))
                            .collect()
                    })
                    .filter(|modes: &Vec<ApprovalMode>| !modes.is_empty())
                    .unwrap_or_else(|| {
                        vec![ApprovalMode::Ask, ApprovalMode::Reads, ApprovalMode::All]
                    });
                let current = available
                    .iter()
                    .position(|mode| *mode == self.approval_mode)
                    .unwrap_or(0);
                let next = available[(current + 1) % available.len()];
                self.set_approval_mode(next);
            }
            "sidebar" => self.toggle_sidebar(),
            "thoughts" => self.toggle_thoughts(),
            "details" => {
                let next = match self.transcript.details_mode() {
                    DetailsMode::On => "less",
                    DetailsMode::Less => "off",
                    DetailsMode::Off => "on",
                };
                self.apply_details(next);
            }
            "tools" => self.transcript.toggle_tools(),
            "shell-responses" => {
                self.preferences.respond_to_shell_commands ^= true;
                self.save_preferences();
            }
            _ => {}
        }
    }
}
