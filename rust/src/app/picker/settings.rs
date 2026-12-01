use agent_client_protocol::v1::schema::{
    SessionConfigId, SessionConfigKind, SessionConfigOption, SessionConfigOptionCategory,
    SessionConfigSelectOption,
};

use super::{Picker, Row, Source};
use crate::app::App;
use crate::{options, transcript::Role};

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
}
