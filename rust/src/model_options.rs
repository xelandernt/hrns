use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use agent_client_protocol::Agent;
use agent_client_protocol::v1::ConnectionTo;
use agent_client_protocol::v1::schema::{
    SessionConfigId, SessionConfigKind, SessionConfigOption, SessionConfigOptionCategory,
    SessionConfigOptionValue, SessionId, SetSessionConfigOptionRequest,
};
use serde::Deserialize;
use toml_edit::{Item, Table, TableLike, value};

use crate::acp::{Event, Events};
use crate::options;

pub(crate) type SavedModelOptions = BTreeMap<String, BTreeMap<String, String>>;

#[derive(Clone, Debug, Deserialize)]
pub struct ModelOptionsProfile {
    path: PathBuf,
    profile: Option<String>,
    #[serde(deserialize_with = "read_values")]
    values: Arc<Mutex<SavedModelOptions>>,
}

fn read_values<'de, D: serde::Deserializer<'de>>(
    input: D,
) -> Result<Arc<Mutex<SavedModelOptions>>, D::Error> {
    SavedModelOptions::deserialize(input).map(|values| Arc::new(Mutex::new(values)))
}

impl ModelOptionsProfile {
    /// Options saved under `[profile.<profile>.model_options]`, or `local_model_options` when
    /// `profile` is `None`, in the document at `path`.
    pub fn new(path: PathBuf, profile: Option<String>, values: SavedModelOptions) -> Self {
        Self {
            path,
            profile,
            values: Arc::new(Mutex::new(values)),
        }
    }

    pub async fn restore(
        &self,
        connection: &ConnectionTo<Agent>,
        session: &SessionId,
        mut config: Vec<SessionConfigOption>,
        events: &Events,
    ) -> Vec<SessionConfigOption> {
        let Some(model) = current_model(&config).map(str::to_owned) else {
            return config;
        };
        let Some(saved) = self
            .values
            .lock()
            .ok()
            .and_then(|values| values.get(&model).cloned())
        else {
            return config;
        };

        let option_ids: Vec<SessionConfigId> = config
            .iter()
            .filter(|option| is_persistable_option(option))
            .map(|option| option.id.clone())
            .collect();

        for option_id in option_ids {
            let Some(option) = config.iter().find(|option| option.id == option_id) else {
                continue;
            };
            let Some(saved_value) = saved.get(option_id.0.as_ref()).map(String::as_str) else {
                continue;
            };
            let Some(value) = options::value(option, saved_value) else {
                continue;
            };
            if is_current(option, &value) {
                continue;
            }
            let option_name = option.name.to_lowercase();
            let request = SetSessionConfigOptionRequest::new(session.clone(), option_id, value);
            match connection.send_request(request).block_task().await {
                Ok(reply) => config = reply.config_options,
                Err(error) => {
                    let _ = events.unbounded_send(Event::Warning(format!(
                        "Could not restore saved {option_name}: {}",
                        error.message
                    )));
                }
            }
        }
        config
    }

    pub async fn remember(
        &self,
        config: &[SessionConfigOption],
        option_id: &SessionConfigId,
        events: &Events,
    ) {
        let Some(model) = current_model(config) else {
            return;
        };
        let Some(option) = config
            .iter()
            .find(|option| option.id == *option_id && is_persistable_option(option))
        else {
            return;
        };
        let Some(selected) = current(option) else {
            return;
        };
        let path = self.path.clone();
        let profile = self.profile.clone();
        let model = model.to_owned();
        let key = option.id.0.as_ref().to_owned();
        let selected = selected.to_owned();
        let option_name = option.name.clone();
        let saved = tokio::task::spawn_blocking(move || {
            save_option(&path, profile.as_deref(), &model, &key, &selected)?;
            Ok::<_, io::Error>((model, key, selected))
        })
        .await;
        match saved {
            Ok(Ok((model, key, selected))) => {
                if let Ok(mut values) = self.values.lock() {
                    values.entry(model).or_default().insert(key, selected);
                }
            }
            _ => {
                let _ = events.unbounded_send(Event::Warning(format!(
                    "{option_name} was applied, but it could not be saved to the profile configuration"
                )));
            }
        }
    }
}

fn save_option(
    path: &Path,
    profile: Option<&str>,
    model: &str,
    option_id: &str,
    selected: &str,
) -> io::Result<()> {
    crate::config_file::edit(path, |document| {
        let models = if let Some(profile) = profile {
            let saved = document
                .get_mut("profile")
                .and_then(Item::as_table_like_mut)
                .and_then(|profiles| profiles.get_mut(profile))
                .and_then(Item::as_table_like_mut)
                .ok_or_else(|| io::Error::other("The saved profile no longer exists"))?;
            nested_table(saved, "model_options", true)?
        } else {
            nested_table(document.as_table_mut(), "local_model_options", true)?
        };
        let model_entries = nested_table(models, model, false)?;
        model_entries.insert(option_id, value(selected));
        Ok(())
    })
}

fn nested_table<'a>(
    parent: &'a mut dyn TableLike,
    key: &str,
    implicit: bool,
) -> io::Result<&'a mut dyn TableLike> {
    if !parent.contains_key(key) {
        let mut table = Table::new();
        table.set_implicit(implicit);
        parent.insert(key, Item::Table(table));
    }
    parent
        .get_mut(key)
        .and_then(Item::as_table_like_mut)
        .ok_or_else(|| io::Error::other(format!("Expected a table for {key}")))
}

fn is_persistable_option(option: &SessionConfigOption) -> bool {
    options::matches_category(option, &SessionConfigOptionCategory::ThoughtLevel)
        || options::matches_category(option, &SessionConfigOptionCategory::ModelConfig)
}

fn is_current(option: &SessionConfigOption, desired: &SessionConfigOptionValue) -> bool {
    match (&option.kind, desired) {
        (SessionConfigKind::Select(select), SessionConfigOptionValue::ValueId { value }) => {
            select.current_value == *value
        }
        (SessionConfigKind::Boolean(toggle), SessionConfigOptionValue::Boolean { value }) => {
            toggle.current_value == *value
        }
        _ => false,
    }
}

fn current_model(config: &[SessionConfigOption]) -> Option<&str> {
    config
        .iter()
        .find(|option| options::matches_category(option, &SessionConfigOptionCategory::Model))
        .and_then(current)
}

fn current(option: &SessionConfigOption) -> Option<&str> {
    match &option.kind {
        SessionConfigKind::Select(select) => Some(select.current_value.0.as_ref()),
        SessionConfigKind::Boolean(toggle) => Some(if toggle.current_value { "on" } else { "off" }),
        _ => None,
    }
}
