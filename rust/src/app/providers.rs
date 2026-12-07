mod api_key_input;
mod render;

use agent_client_protocol::v1::schema::{
    AuthMethod, AuthMethodAgent, AuthMethodTerminal, ProviderInfo as Route,
    SessionConfigOptionCategory,
};
use futures::channel::oneshot;

use super::{App, Key, LocalEffect};
use crate::acp::{
    Action, ApiKeyEndpoint, ApiKeyLoginSubmission, AuthChoice, ModelChange, ProviderEdit,
    ProviderInfo, TerminalAuthRequest,
};
use crate::composer::Composer;
use crate::options;
use crate::transcript::Role;

use api_key_input::insert_api_key;

const TYPES: [&str; 5] = [
    "openai-compatible",
    "deepseek",
    "github-copilot",
    "openai-codex",
    "bedrock",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ProviderField {
    Id,
    ApiType,
    BaseUrl,
    Models,
    AwsProfile,
    AwsRegion,
}

impl ProviderField {
    const fn index(self) -> usize {
        match self {
            Self::Id => 0,
            Self::ApiType => 1,
            Self::BaseUrl => 2,
            Self::Models => 3,
            Self::AwsProfile => 4,
            Self::AwsRegion => 5,
        }
    }

    const fn label(self) -> &'static str {
        match self {
            Self::Id => "Name",
            Self::ApiType => "Provider type",
            Self::BaseUrl => "Base URL",
            Self::Models => "Custom model IDs",
            Self::AwsProfile => "AWS profile",
            Self::AwsRegion => "AWS region",
        }
    }
}

pub(super) struct Selected {
    pub(super) id: String,
    setup_message: Option<String>,
    refresh_model_after_login: bool,
}

impl From<&ProviderInfo> for Selected {
    fn from(provider: &ProviderInfo) -> Self {
        Self {
            id: provider.id.clone(),
            setup_message: provider.setup_message.clone(),
            refresh_model_after_login: false,
        }
    }
}

pub(super) struct Dialog {
    screen: Screen,
    error: Option<String>,
    saving: bool,
}

#[derive(Default)]
struct ListFilter {
    query: String,
    searching: bool,
}

impl ListFilter {
    fn is_active(&self) -> bool {
        self.searching || !self.query.is_empty()
    }

    fn clear(&mut self, index: &mut usize) {
        self.query.clear();
        self.searching = false;
        *index = 0;
    }

    fn handle_key(&mut self, key: Key, index: &mut usize) -> bool {
        match key {
            Key::Text('/') if !self.searching => {
                self.searching = true;
                true
            }
            Key::Backspace if self.searching => {
                if self.query.pop().is_none() {
                    self.searching = false;
                }
                *index = 0;
                true
            }
            Key::Text(ch) if self.searching && !ch.is_control() => {
                self.query.push(ch);
                *index = 0;
                true
            }
            _ => false,
        }
    }

    fn paste(&mut self, text: &str, index: &mut usize) {
        if self.searching {
            self.query
                .extend(text.chars().filter(|ch| !ch.is_control()));
            *index = 0;
        }
    }
}

enum Screen {
    Loading,
    List {
        items: Vec<ProviderInfo>,
        index: usize,
        filter: ListFilter,
    },
    Routes {
        items: Vec<Route>,
        index: usize,
        filter: ListFilter,
    },
    Edit(Box<ProviderForm>),
    Remove(String),
    AuthMethods {
        methods: Vec<AuthMethod>,
        index: usize,
        query: String,
        required: Option<oneshot::Sender<AuthChoice>>,
    },
    ApiKeyInput {
        method_id: String,
        method_name: String,
        endpoint: ApiKeyEndpoint,
        key: String,
        input_too_long: bool,
        required: Option<oneshot::Sender<AuthChoice>>,
    },
    SubmittingApiKey {
        method_id: String,
        method_name: String,
    },
    ApiKeyInterrupted,
    Authenticating {
        method_name: String,
    },
}

struct ProviderForm {
    create: bool,
    fields: [Composer; 6],
    focused: ProviderField,
}

impl ProviderForm {
    fn new(provider: Option<&ProviderInfo>) -> Self {
        let mut form = Self {
            create: provider.is_none(),
            fields: Default::default(),
            focused: if provider.is_some() {
                ProviderField::ApiType
            } else {
                ProviderField::Id
            },
        };
        form.field_mut(ProviderField::ApiType).set_text(TYPES[0]);
        if let Some(provider) = provider {
            let models = provider.models.join(", ");
            for (field, value) in [
                (ProviderField::Id, provider.id.as_str()),
                (ProviderField::ApiType, provider.api_type.as_str()),
                (ProviderField::BaseUrl, provider.base_url.as_str()),
                (ProviderField::Models, models.as_str()),
                (
                    ProviderField::AwsProfile,
                    provider.aws_profile.as_deref().unwrap_or_default(),
                ),
                (
                    ProviderField::AwsRegion,
                    provider.aws_region.as_deref().unwrap_or_default(),
                ),
            ] {
                form.field_mut(field).set_text(value);
            }
        }
        form
    }

    fn field(&self, field: ProviderField) -> &Composer {
        &self.fields[field.index()]
    }

    fn field_mut(&mut self, field: ProviderField) -> &mut Composer {
        &mut self.fields[field.index()]
    }

    fn visible(&self) -> &'static [ProviderField] {
        use ProviderField::{ApiType, AwsProfile, AwsRegion, BaseUrl, Id, Models};
        match self.field(ApiType).text() {
            "bedrock" => &[Id, ApiType, BaseUrl, Models, AwsProfile, AwsRegion],
            "github-copilot" | "openai-codex" | "deepseek" => &[Id, ApiType, Models],
            _ => &[Id, ApiType, BaseUrl, Models],
        }
    }

    fn key(&mut self, key: Key) {
        match key {
            Key::Tab | Key::BackTab => {
                let visible = self.visible();
                let start = usize::from(!self.create);
                let position = visible
                    .iter()
                    .position(|&field| field == self.focused)
                    .unwrap_or(start);
                let next = if matches!(key, Key::Tab) {
                    if position + 1 == visible.len() {
                        start
                    } else {
                        position + 1
                    }
                } else if position == start {
                    visible.len() - 1
                } else {
                    position - 1
                };
                self.focused = visible[next];
            }
            Key::Left | Key::Right if self.focused == ProviderField::ApiType => {
                let field = self.field_mut(ProviderField::ApiType);
                let current = TYPES.iter().position(|&kind| kind == field.text());
                let next = if matches!(key, Key::Left) {
                    current.map_or(TYPES.len() - 1, |i| (i + TYPES.len() - 1) % TYPES.len())
                } else {
                    current.map_or(0, |i| (i + 1) % TYPES.len())
                };
                field.set_text(TYPES[next]);
            }
            _ => {
                if let Some(input) = self.focused_input() {
                    input_key(input, key);
                }
            }
        }
    }

    fn focused_input(&mut self) -> Option<&mut Composer> {
        (self.focused != ProviderField::ApiType).then(|| self.field_mut(self.focused))
    }

    fn edit(&self) -> ProviderEdit {
        let id = self.field(ProviderField::Id).text().trim();
        let api_type = self.field(ProviderField::ApiType).text().trim();
        let base_url = self.field(ProviderField::BaseUrl).text().trim();
        let models = self.field(ProviderField::Models).text().trim();
        let profile = self.field(ProviderField::AwsProfile).text().trim();
        let region = self.field(ProviderField::AwsRegion).text().trim();
        ProviderEdit {
            id: id.into(),
            create: self.create,
            api_type: api_type.into(),
            base_url: if self.visible().contains(&ProviderField::BaseUrl) {
                base_url.into()
            } else {
                String::new()
            },
            models: Some(model_ids(models)),
            aws_profile: (api_type == "bedrock").then(|| profile.into()),
            aws_region: (api_type == "bedrock").then(|| region.into()),
        }
    }
}

pub(super) fn model_ids(value: &str) -> Vec<String> {
    value
        .split(',')
        .map(str::trim)
        .filter(|model| !model.is_empty() && *model != "-")
        .map(str::to_owned)
        .collect()
}

impl Dialog {
    fn new(screen: Screen) -> Self {
        Self {
            screen,
            error: None,
            saving: false,
        }
    }

    pub(super) fn owns_credential_input(&self) -> bool {
        matches!(
            self.screen,
            Screen::ApiKeyInput { .. }
                | Screen::SubmittingApiKey { .. }
                | Screen::ApiKeyInterrupted
        )
    }

    pub(super) fn paste(&mut self, text: &str) {
        if self.saving {
            return;
        }
        match &mut self.screen {
            Screen::Edit(form) => {
                if let Some(input) = form.focused_input() {
                    insert(input, text);
                }
            }
            Screen::ApiKeyInput {
                key,
                input_too_long,
                ..
            } => {
                insert_api_key(key, input_too_long, &mut self.error, text);
            }
            Screen::AuthMethods { query, index, .. } => {
                query.extend(text.chars().filter(|ch| !ch.is_control()));
                *index = 0;
            }
            Screen::List { filter, index, .. } | Screen::Routes { filter, index, .. } => {
                filter.paste(text, index);
            }
            _ => {}
        }
    }
}

fn insert(input: &mut Composer, text: &str) {
    let clean: String = text.chars().filter(|ch| !ch.is_control()).collect();
    input.insert(&clean);
}

fn input_key(input: &mut Composer, key: Key) {
    match key {
        Key::Text(ch) => input.insert(ch.encode_utf8(&mut [0; 4])),
        Key::Backspace => input.backspace(),
        Key::Delete => input.delete(),
        Key::Left => input.left(),
        Key::Right => input.right(),
        Key::Home => input.home(),
        Key::End => input.end(),
        _ => {}
    }
}

impl App {
    pub(super) fn provider_setup_message(&self) -> Option<&str> {
        self.selected_provider.as_ref()?.setup_message.as_deref()
    }

    pub(super) fn take_provider_login_refresh(&mut self) -> bool {
        self.selected_provider
            .as_mut()
            .is_some_and(|selected| std::mem::take(&mut selected.refresh_model_after_login))
    }

    pub(super) fn activate_provider_model(&mut self) {
        let Some(selected) = &self.selected_provider else {
            return;
        };
        if self.model_change_pending {
            return;
        }
        let category = SessionConfigOptionCategory::Model;
        let Some(option) = options::model_option(&self.options) else {
            return;
        };
        let Some(group) = options::groups(option)
            .iter()
            .find(|group| group.group.0.as_ref() == selected.id.as_str())
        else {
            return;
        };
        let Some(preferred) = group.options.iter().find(|choice| {
            choice
                .meta
                .as_ref()
                .and_then(|meta| meta.get("hrns/model/preferred"))
                .and_then(serde_json::Value::as_bool)
                == Some(true)
        }) else {
            return;
        };
        if options::selected_model(&self.options)
            .is_some_and(|active| active.value == preferred.value)
        {
            return;
        }
        self.set_config(
            category,
            &preferred.value.to_string(),
            Some(ModelChange::Provider),
        );
    }

    fn local_providers_available(&mut self) -> bool {
        if self.ready && self.features.provider_editor {
            return true;
        }
        self.transcript.push(
            Role::Warning,
            "Provider management is available in Local mode.".into(),
        );
        false
    }

    pub(super) fn show_providers(&mut self) {
        let action = if self.ready && self.features.provider_routing {
            Action::ListProviderRoutes
        } else if self.local_providers_available() {
            Action::ListProviders
        } else {
            return;
        };
        if self.actions.unbounded_send(action).is_ok() {
            self.providers = Some(Dialog::new(Screen::Loading));
        }
    }

    pub(super) fn show_provider_form(&mut self) {
        if self.local_providers_available() {
            self.providers = Some(Dialog::new(Screen::Edit(Box::new(ProviderForm::new(None)))));
        }
    }

    pub(super) fn confirm_provider_removal(&mut self, id: String) {
        if self.local_providers_available() {
            self.providers = Some(Dialog::new(Screen::Remove(id)));
        }
    }

    pub(super) fn edit_local_provider(&mut self, action: Action) {
        if !self.local_providers_available() {
            return;
        }
        let error = if !self.can_switch() {
            Some("Stop the current turn before changing providers.")
        } else if self.actions.unbounded_send(action).is_err() {
            Some("The local agent disconnected.")
        } else {
            None
        };
        if let Some(dialog) = &mut self.providers {
            dialog.saving = error.is_none();
            dialog.error = error.map(str::to_owned);
        } else if let Some(error) = error {
            self.transcript.push(Role::Error, error.into());
        }
    }

    pub(super) fn provider_list(&mut self, result: Result<Vec<ProviderInfo>, String>) {
        let active = self.active_model_provider().map(str::to_owned);
        if !self
            .providers
            .as_ref()
            .is_some_and(|dialog| matches!(dialog.screen, Screen::Loading))
        {
            return;
        }
        match result {
            Ok(items) => {
                self.sync_local_auth_methods(&items);
                if let Some(selected) = &mut self.selected_provider {
                    let item = items.iter().find(|item| item.id == selected.id);
                    selected.setup_message = item.and_then(|item| item.setup_message.clone());
                }
                let provider = self
                    .selected_provider
                    .as_ref()
                    .map(|selected| selected.id.as_str())
                    .or(active.as_deref());
                let index = items
                    .iter()
                    .position(|item| Some(item.id.as_str()) == provider);
                if let Some(dialog) = &mut self.providers {
                    dialog.screen = Screen::List {
                        items,
                        index: index.unwrap_or_default(),
                        filter: ListFilter::default(),
                    };
                }
            }
            Err(error) => {
                if let Some(dialog) = &mut self.providers {
                    dialog.error = Some(error);
                }
            }
        }
    }

    fn sync_local_auth_methods(&mut self, items: &[ProviderInfo]) {
        if !self.features.provider_editor {
            return;
        }
        let mut synced = Vec::new();
        for item in items {
            for method_kind in &item.login_methods {
                if method_kind == "api-key" && !self.features.terminal_auth {
                    continue;
                }
                let id = format!("{}:{method_kind}", item.id);
                if let Some(existing) = self
                    .auth_methods
                    .iter()
                    .find(|existing| existing.id().0.as_ref() == id)
                {
                    synced.push(existing.clone());
                } else {
                    let name = format!("{} · {}", item.id, method_kind_label(method_kind));
                    let terminal = self.features.terminal_auth
                        && matches!(method_kind.as_str(), "api-key" | "aws-sso");
                    let method = if terminal {
                        AuthMethod::Terminal(
                            AuthMethodTerminal::new(id.clone(), name)
                                .args(vec!["--terminal-login".into(), id]),
                        )
                    } else {
                        AuthMethod::Agent(AuthMethodAgent::new(id, name))
                    };
                    synced.push(method);
                }
            }
        }
        self.auth_methods = synced;
    }

    pub(super) fn provider_routes(&mut self, result: Result<Vec<Route>, String>) {
        let Some(dialog) = &mut self.providers else {
            return;
        };
        if matches!(dialog.screen, Screen::Loading) {
            match result {
                Ok(items) => {
                    dialog.screen = Screen::Routes {
                        items,
                        index: 0,
                        filter: ListFilter::default(),
                    }
                }
                Err(error) => dialog.error = Some(error),
            }
        }
    }

    pub(super) fn provider_changed(&mut self, result: Result<(), String>) {
        match result {
            Ok(()) => self.show_providers(),
            Err(error) => {
                if let Some(dialog) = &mut self.providers {
                    dialog.saving = false;
                    dialog.error = Some(error);
                } else {
                    self.transcript.push(Role::Error, error);
                }
            }
        }
    }

    pub(super) fn show_auth_required(
        &mut self,
        methods: Vec<AuthMethod>,
        respond: oneshot::Sender<AuthChoice>,
    ) {
        if self.owns_credential_input() {
            let _ = respond.send(AuthChoice::Cancelled);
            return;
        }
        self.providers = Some(Dialog::new(Screen::AuthMethods {
            methods,
            index: 0,
            query: String::new(),
            required: Some(respond),
        }));
    }

    pub(super) fn show_provider_login(&mut self) {
        if !self.ready {
            self.transcript
                .push(Role::Warning, "Wait until the agent connects.".into());
            return;
        }
        let methods = self.auth_methods.clone();
        if methods.is_empty() {
            self.transcript.push(
                Role::Warning,
                "The connected agent does not advertise any authentication methods.".into(),
            );
            return;
        }
        let default_index = self
            .selected_provider
            .as_ref()
            .map(|selected| selected.id.as_str())
            .or_else(|| self.active_model_provider())
            .and_then(|provider| {
                let prefix = format!("{provider}:");
                methods
                    .iter()
                    .position(|method| method.id().0.starts_with(&prefix))
            })
            .unwrap_or(0);
        self.providers = Some(Dialog::new(Screen::AuthMethods {
            methods,
            index: default_index,
            query: String::new(),
            required: None,
        }));
    }

    fn start_auth_method(
        &mut self,
        method: AuthMethod,
        required: Option<oneshot::Sender<AuthChoice>>,
    ) {
        let method_name = auth_method_name(&method).to_owned();
        match method {
            AuthMethod::Terminal(terminal) => {
                let request = TerminalAuthRequest {
                    method_id: terminal.id.0.to_string(),
                    args: terminal.args.clone(),
                    env: terminal.env.clone(),
                };
                self.providers = None;
                self.push_local_effect(LocalEffect::TerminalAuth {
                    request,
                    respond: required,
                });
            }
            AuthMethod::Agent(agent) => {
                if let Some(endpoint) = ApiKeyEndpoint::from_method(&agent) {
                    self.providers = Some(Dialog::new(Screen::ApiKeyInput {
                        method_id: agent.id.0.to_string(),
                        method_name,
                        endpoint,
                        key: String::new(),
                        input_too_long: false,
                        required,
                    }));
                    return;
                }
                let method_id = agent.id.0.to_string();
                if let Some(respond) = required {
                    let _ = respond.send(AuthChoice::Agent(agent));
                    self.providers = Some(Dialog::new(Screen::Authenticating { method_name }));
                } else if self
                    .actions
                    .unbounded_send(Action::Authenticate { method_id })
                    .is_ok()
                {
                    self.providers = Some(Dialog::new(Screen::Authenticating { method_name }));
                }
            }
            _ => {
                if let Some(respond) = required {
                    let _ = respond.send(AuthChoice::Cancelled);
                }
                self.transcript.push(
                    Role::Error,
                    "Unsupported authentication method type.".into(),
                );
                self.providers = None;
            }
        }
    }

    pub(super) fn auth_completed(&mut self, method_id: String, result: Result<(), String>) {
        let remote_api_key = self
            .providers
            .as_ref()
            .is_some_and(|dialog| {
                matches!(&dialog.screen, Screen::SubmittingApiKey { method_id: pending, .. } if pending == &method_id)
            });
        let dialog_active = remote_api_key
            || self
                .providers
                .as_ref()
                .is_some_and(|dialog| matches!(dialog.screen, Screen::Authenticating { .. }));
        match result {
            Ok(()) => {
                let provider_prefix = method_id.split_once(':').map(|(provider, _)| provider);
                if let Some(selected) = &mut self.selected_provider
                    && (provider_prefix.is_none() || provider_prefix == Some(selected.id.as_str()))
                {
                    selected.setup_message = None;
                    selected.refresh_model_after_login = true;
                }
                let label = provider_prefix.unwrap_or(&method_id);
                self.command_status = Some(format!("Signed in ({label})."));
                if dialog_active {
                    self.providers = None;
                }
                if remote_api_key && self.ready {
                    self.event(crate::acp::Event::Connecting);
                    self.push_local_effect(LocalEffect::Reconnect);
                }
            }
            Err(error) => {
                if dialog_active {
                    self.providers = None;
                }
                self.transcript
                    .push(Role::Error, format!("Authentication failed: {error}"));
            }
        }
    }

    pub(super) fn provider_key(&mut self, key: Key) {
        let Some(dialog) = &mut self.providers else {
            return;
        };
        if dialog.saving || matches!(dialog.screen, Screen::SubmittingApiKey { .. }) {
            return;
        }
        if matches!(key, Key::Escape) {
            match &mut dialog.screen {
                Screen::List { filter, index, .. } | Screen::Routes { filter, index, .. }
                    if filter.is_active() =>
                {
                    filter.clear(index);
                    return;
                }
                Screen::AuthMethods { query, index, .. } if !query.is_empty() => {
                    query.clear();
                    *index = 0;
                    return;
                }
                _ => {}
            }
            let taken = self.providers.take();
            if let Some(dialog) = taken {
                match dialog.screen {
                    Screen::Edit(_) | Screen::Remove(_) => self.show_providers(),
                    Screen::AuthMethods {
                        required: Some(respond),
                        ..
                    }
                    | Screen::ApiKeyInput {
                        required: Some(respond),
                        ..
                    } => {
                        let _ = respond.send(AuthChoice::Cancelled);
                    }
                    Screen::Authenticating { .. } => {
                        let _ = self.actions.unbounded_send(Action::CancelAuthenticate);
                    }
                    _ => {}
                }
            }
            return;
        }
        match &mut dialog.screen {
            Screen::Loading
            | Screen::Authenticating { .. }
            | Screen::SubmittingApiKey { .. }
            | Screen::ApiKeyInterrupted => {}
            Screen::ApiKeyInput {
                key: secret,
                input_too_long,
                ..
            } => match key {
                Key::Enter if secret.trim().is_empty() => {
                    if dialog.error.is_none() {
                        dialog.error = Some("Enter an API key.".into());
                    }
                }
                Key::Enter => {
                    if let Some(Dialog {
                        screen:
                            Screen::ApiKeyInput {
                                method_id,
                                method_name,
                                endpoint,
                                key,
                                required,
                                ..
                            },
                        ..
                    }) = self.providers.take()
                    {
                        let submission = ApiKeyLoginSubmission {
                            method_id: method_id.clone(),
                            endpoint,
                            key,
                        };
                        let sent = if let Some(respond) = required {
                            respond.send(AuthChoice::ApiKey(submission)).is_ok()
                        } else {
                            self.actions
                                .unbounded_send(Action::SubmitApiKey(submission))
                                .is_ok()
                        };
                        if sent {
                            self.providers = Some(Dialog::new(Screen::SubmittingApiKey {
                                method_id,
                                method_name,
                            }));
                        }
                    }
                }
                Key::Text(ch) if !ch.is_control() => {
                    insert_api_key(
                        secret,
                        input_too_long,
                        &mut dialog.error,
                        ch.encode_utf8(&mut [0; 4]),
                    );
                }
                Key::Backspace => {
                    secret.pop();
                    *input_too_long = false;
                    dialog.error = None;
                }
                _ => {}
            },
            Screen::List {
                items,
                index,
                filter,
            } => {
                if filter.handle_key(key, index) {
                    return;
                }
                let filtered = filtered_providers(items, &filter.query);
                match key {
                    Key::Text('a') if !filter.searching => {
                        self.show_provider_form();
                        return;
                    }
                    Key::HistoryUp | Key::HistoryDown | Key::Home | Key::End => {
                        move_index(key, index, filtered.len());
                        return;
                    }
                    _ => {}
                }
                let Some(item) = filtered.get(*index).copied() else {
                    return;
                };
                match key {
                    Key::Enter => {
                        if self.model_change_pending {
                            dialog.error = Some("Wait for the model switch to finish.".into());
                            return;
                        }
                        self.selected_provider = Some(Selected::from(item));
                        self.providers = None;
                        self.activate_provider_model();
                        if let Some(message) = self.provider_setup_message().or_else(|| {
                            self.prompt_setup_message()
                                .filter(|_| !self.model_change_pending)
                        }) {
                            self.transcript.push(Role::Warning, message.to_owned());
                        }
                    }
                    Key::Text('e') if !filter.searching => {
                        dialog.screen = Screen::Edit(Box::new(ProviderForm::new(Some(item))));
                    }
                    Key::Text('d') if !filter.searching => {
                        dialog.screen = Screen::Remove(item.id.clone());
                    }
                    _ => {}
                }
            }
            Screen::Routes {
                items,
                index,
                filter,
            } => {
                if filter.handle_key(key, index) {
                    return;
                }
                let filtered = filtered_routes(items, &filter.query);
                if matches!(
                    key,
                    Key::HistoryUp | Key::HistoryDown | Key::Home | Key::End
                ) {
                    move_index(key, index, filtered.len());
                    return;
                }
                let Some(route) = filtered.get(*index).copied() else {
                    return;
                };
                let command = match key {
                    Key::Enter => {
                        let protocol = route
                            .current
                            .as_ref()
                            .map(|active| &active.api_type)
                            .or_else(|| route.supported.first())
                            .and_then(|kind| serde_json::to_value(kind).ok())
                            .and_then(|value| value.as_str().map(str::to_owned))
                            .unwrap_or_default();
                        let url = route
                            .current
                            .as_ref()
                            .map_or("", |active| active.base_url.as_str());
                        format!("/provider set {} {protocol} {url}", route.provider_id)
                    }
                    Key::Text('d') if !filter.searching && !route.required => {
                        format!("/provider disable {}", route.provider_id)
                    }
                    _ => return,
                };
                self.providers = None;
                self.draft.set_text(&command);
                self.refresh_completion();
            }
            Screen::Edit(form) if matches!(key, Key::Enter) => {
                let edit = form.edit();
                self.edit_local_provider(Action::SaveProvider(edit));
            }
            Screen::Edit(form) => {
                dialog.error = None;
                form.key(key);
            }
            Screen::Remove(id) if matches!(key, Key::Enter) => {
                let id = id.clone();
                self.edit_local_provider(Action::RemoveProvider(id));
            }
            Screen::Remove(_) => {}
            Screen::AuthMethods {
                methods,
                index,
                query,
                ..
            } => {
                let filtered = filtered_auth_indices(methods, query);
                match key {
                    Key::Enter => {
                        let Some(&chosen_index) = filtered.get(*index) else {
                            return;
                        };
                        if let Some(Dialog {
                            screen:
                                Screen::AuthMethods {
                                    mut methods,
                                    required,
                                    ..
                                },
                            ..
                        }) = self.providers.take()
                            && chosen_index < methods.len()
                        {
                            let method = methods.remove(chosen_index);
                            self.start_auth_method(method, required);
                        }
                    }
                    Key::HistoryUp | Key::HistoryDown | Key::Home | Key::End => {
                        move_index(key, index, filtered.len());
                    }
                    Key::Text(ch) if !ch.is_control() => {
                        query.push(ch);
                        *index = 0;
                    }
                    Key::Backspace => {
                        query.pop();
                        *index = 0;
                    }
                    _ => {}
                }
            }
        }
    }
}

fn auth_method_name(method: &AuthMethod) -> &str {
    match method {
        AuthMethod::Agent(agent) => &agent.name,
        AuthMethod::Terminal(terminal) => &terminal.name,
        _ => method.id().0.as_ref(),
    }
}

fn auth_method_description(method: &AuthMethod) -> Option<&str> {
    match method {
        AuthMethod::Agent(agent) => agent.description.as_deref(),
        AuthMethod::Terminal(terminal) => terminal.description.as_deref(),
        _ => None,
    }
}

fn method_kind_label(kind: &str) -> &str {
    match kind {
        "api-key" => "API key",
        "copilot" => "GitHub Copilot",
        "codex" => "ChatGPT (Codex)",
        "aws" => "AWS credentials",
        "aws-sso" => "AWS SSO",
        other => other,
    }
}

fn move_index(key: Key, index: &mut usize, len: usize) {
    let last = len.saturating_sub(1);
    match key {
        Key::HistoryUp => *index = index.saturating_sub(1),
        Key::HistoryDown => *index = (*index + 1).min(last),
        Key::Home => *index = 0,
        Key::End => *index = last,
        _ => {}
    }
}

fn filtered_providers<'a>(items: &'a [ProviderInfo], query: &str) -> Vec<&'a ProviderInfo> {
    if query.is_empty() {
        return items.iter().collect();
    }
    let query = query.to_lowercase();
    items
        .iter()
        .filter(|item| {
            item.id.to_lowercase().contains(&query) || item.api_type.to_lowercase().contains(&query)
        })
        .collect()
}

fn filtered_routes<'a>(items: &'a [Route], query: &str) -> Vec<&'a Route> {
    if query.is_empty() {
        return items.iter().collect();
    }
    let query = query.to_lowercase();
    items
        .iter()
        .filter(|route| {
            route.provider_id.0.to_lowercase().contains(&query)
                || route
                    .current
                    .as_ref()
                    .is_some_and(|config| config.base_url.to_lowercase().contains(&query))
        })
        .collect()
}

fn filtered_auth_indices(methods: &[AuthMethod], query: &str) -> Vec<usize> {
    if query.is_empty() {
        return (0..methods.len()).collect();
    }
    let query = query.to_lowercase();
    methods
        .iter()
        .enumerate()
        .filter_map(|(idx, method)| {
            let matches = auth_method_name(method).to_lowercase().contains(&query)
                || method.id().0.to_lowercase().contains(&query)
                || auth_method_description(method)
                    .is_some_and(|desc| desc.to_lowercase().contains(&query));
            matches.then_some(idx)
        })
        .collect()
}
