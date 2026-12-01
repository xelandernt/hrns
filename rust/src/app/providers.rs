use agent_client_protocol::v1::schema::{
    AuthMethod, AuthMethodAgent, AuthMethodTerminal, ProviderInfo as Route,
    SessionConfigOptionCategory,
};
use futures::channel::oneshot;
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Style, Stylize};
use ratatui::text::Line;
use ratatui::widgets::{Block, BorderType, Clear, Paragraph, Wrap};

use super::{App, Key, LocalEffect};
use crate::acp::{
    Action, AuthChoice, ModelChange, ProviderEdit, ProviderInfo, TerminalAuthRequest,
};
use crate::composer::Composer;
use crate::options;
use crate::theme::Palette;
use crate::transcript::Role;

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

enum Screen {
    Loading,
    List {
        items: Vec<ProviderInfo>,
        index: usize,
    },
    Routes {
        items: Vec<Route>,
        index: usize,
    },
    Edit(Box<ProviderForm>),
    Remove(String),
    AuthMethods {
        methods: Vec<AuthMethod>,
        index: usize,
        required: Option<oneshot::Sender<AuthChoice>>,
    },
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

    pub(super) fn paste(&mut self, text: &str) {
        if !self.saving
            && let Screen::Edit(form) = &mut self.screen
            && let Some(input) = form.focused_input()
        {
            insert(input, text);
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
                let id = format!("{}:{method_kind}", item.id);
                if let Some(existing) = self
                    .auth_methods
                    .iter()
                    .find(|existing| existing.id().0.as_ref() == id)
                {
                    synced.push(existing.clone());
                } else {
                    let name = format!("{} · {}", item.id, method_kind_label(method_kind));
                    let method = if method_kind == "aws-sso" && self.features.terminal_auth {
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
                Ok(items) => dialog.screen = Screen::Routes { items, index: 0 },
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
        self.providers = Some(Dialog::new(Screen::AuthMethods {
            methods,
            index: 0,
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
                self.local_effect = Some(LocalEffect::TerminalAuth {
                    request,
                    respond: required,
                });
            }
            AuthMethod::Agent(agent) => {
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
        let dialog_active = self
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
        if dialog.saving {
            return;
        }
        if matches!(key, Key::Escape) {
            let taken = self.providers.take();
            if let Some(dialog) = taken {
                match dialog.screen {
                    Screen::Edit(_) | Screen::Remove(_) => self.show_providers(),
                    Screen::AuthMethods {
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
            Screen::Loading | Screen::Authenticating { .. } => {}
            Screen::List { items, index } => match key {
                Key::Text('a') => self.show_provider_form(),
                Key::HistoryUp | Key::HistoryDown | Key::Home | Key::End => {
                    move_index(key, index, items.len());
                }
                _ => {
                    let Some(item) = items.get(*index) else {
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
                        Key::Text('e') => {
                            dialog.screen = Screen::Edit(Box::new(ProviderForm::new(Some(item))));
                        }
                        Key::Text('d') => dialog.screen = Screen::Remove(item.id.clone()),
                        _ => {}
                    }
                }
            },
            Screen::Routes { items, index } => {
                move_index(key, index, items.len());
                let Some(route) = items.get(*index) else {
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
                    Key::Text('d') if !route.required => {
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
            Screen::AuthMethods { methods, index, .. } => {
                if matches!(key, Key::Enter) {
                    let chosen_index = *index;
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
                } else {
                    move_index(key, index, methods.len());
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

impl Dialog {
    pub(super) fn draw(
        &self,
        frame: &mut Frame,
        area: Rect,
        selected: Option<&Selected>,
        palette: &Palette,
    ) {
        let title = match &self.screen {
            Screen::Edit(form) if form.create => " Add provider ",
            Screen::Edit(_) => " Edit provider ",
            Screen::Remove(_) => " Delete provider ",
            Screen::AuthMethods {
                required: Some(_), ..
            } => " Authentication required ",
            Screen::AuthMethods { .. } | Screen::Authenticating { .. } => " Authenticate ",
            _ => " Providers ",
        };
        let width = area.width.saturating_sub(2).min(84);
        let height = match &self.screen {
            Screen::List { items, .. } => (items.len().clamp(1, 10) as u16) + 6,
            Screen::Routes { items, .. } => (items.len().clamp(1, 10) as u16) + 6,
            Screen::AuthMethods { methods, .. } => (methods.len().clamp(1, 10) as u16) + 7,
            Screen::Edit(form) => form.visible().len() as u16 + 9,
            _ => 8,
        }
        .min(area.height);
        let popup = Rect::new(
            area.x + (area.width - width) / 2,
            area.y + (area.height - height) / 2,
            width,
            height,
        );
        let block = Block::bordered()
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(palette.accent))
            .style(Style::default().fg(palette.foreground).bg(palette.surface))
            .title(title)
            .title_style(Style::default().fg(palette.accent).bold());
        let inner = block.inner(popup);
        frame.render_widget(Clear, popup);
        frame.render_widget(block, popup);
        let [body, footer] =
            Layout::vertical([Constraint::Min(1), Constraint::Length(2)]).areas(inner);
        let (mut lines, hint) = self.contents(body, selected, palette);
        if let Some(error) = &self.error {
            lines.push(Line::from(error.as_str()).fg(palette.error));
        }
        let hint = if self.saving {
            "Saving provider configuration…"
        } else {
            hint
        };
        let paragraph = Paragraph::new(lines);
        let paragraph = if matches!(
            &self.screen,
            Screen::List { .. } | Screen::Routes { .. } | Screen::AuthMethods { .. }
        ) {
            paragraph
        } else {
            paragraph.wrap(Wrap { trim: false })
        };
        frame.render_widget(paragraph, body);
        frame.render_widget(
            Paragraph::new(hint)
                .wrap(Wrap { trim: true })
                .fg(palette.muted),
            footer,
        );
    }

    fn contents<'a>(
        &'a self,
        area: Rect,
        selected: Option<&'a Selected>,
        palette: &Palette,
    ) -> (Vec<Line<'a>>, &'static str) {
        match &self.screen {
            Screen::Loading => {
                let lines = self
                    .error
                    .is_none()
                    .then(|| Line::from("Loading providers…"))
                    .into_iter()
                    .collect();
                (lines, "Esc close")
            }
            Screen::List { items, index } => {
                if items.is_empty() {
                    return (
                        vec![Line::from("No providers configured")],
                        "a add · Esc close",
                    );
                }
                let rows = usize::from(area.height.saturating_sub(1)).clamp(1, 10);
                let lines = items
                    .iter()
                    .enumerate()
                    .skip(index.saturating_sub(rows - 1))
                    .take(rows)
                    .map(|(row, item)| {
                        let active = selected.is_some_and(|selected| selected.id == item.id);
                        option_line(
                            format!(
                                "{}  ·  {}{}",
                                item.id,
                                item.api_type,
                                if active { "  ·  selected" } else { "" }
                            ),
                            row == *index,
                            palette,
                        )
                    })
                    .collect();
                (
                    lines,
                    "↑/↓ browse · Enter select · a add · e edit · d delete · Esc close",
                )
            }
            Screen::Routes { items, index } => {
                let rows = usize::from(area.height.saturating_sub(1)).clamp(1, 10);
                let mut lines: Vec<_> = items
                    .iter()
                    .enumerate()
                    .skip(index.saturating_sub(rows - 1))
                    .take(rows)
                    .map(|(row, route)| {
                        let url = route
                            .current
                            .as_ref()
                            .map_or("disabled", |config| config.base_url.as_str());
                        option_line(
                            format!("{}  ·  {url}", route.provider_id),
                            row == *index,
                            palette,
                        )
                    })
                    .collect();
                if lines.is_empty() {
                    lines.push(Line::from("No provider routes advertised"));
                }
                let hint = match items.get(*index) {
                    Some(route) if !route.required => {
                        "↑/↓ browse · Enter edit route · d disable · Esc close"
                    }
                    Some(_) => "↑/↓ browse · Enter edit route · Esc close",
                    None => "Esc close",
                };
                (lines, hint)
            }
            Screen::Edit(form) => {
                let mut lines: Vec<_> = form
                    .visible()
                    .iter()
                    .map(|&kind| {
                        let focused = kind == form.focused;
                        let field = form.field(kind);
                        let value = if kind == ProviderField::ApiType && focused {
                            format!("◀ {} ▶", field.text())
                        } else {
                            field_value(field, focused)
                        };
                        option_line(format!("{}  {value}", kind.label()), focused, palette)
                    })
                    .collect();
                if form.focused == ProviderField::ApiType {
                    lines.push(Line::from("←/→ change provider type").fg(palette.muted));
                }
                (lines, "Tab / Shift+Tab field · Enter save · Esc back")
            }
            Screen::Remove(id) => (
                vec![Line::from(format!("Delete provider {id}?"))],
                "Enter delete · Esc back",
            ),
            Screen::AuthMethods { methods, index, .. } => {
                let rows = usize::from(area.height.saturating_sub(2)).clamp(1, 10);
                let mut lines: Vec<_> = methods
                    .iter()
                    .enumerate()
                    .skip(index.saturating_sub(rows - 1))
                    .take(rows)
                    .map(|(row, method)| {
                        let suffix = match method {
                            AuthMethod::Terminal(_) => "  [terminal]",
                            _ => "",
                        };
                        option_line(
                            format!("{}{suffix}", auth_method_name(method)),
                            row == *index,
                            palette,
                        )
                    })
                    .collect();
                if let Some(description) = methods.get(*index).and_then(auth_method_description) {
                    lines.push(Line::from(description).fg(palette.muted));
                }
                (
                    lines,
                    "↑/↓ choose an authentication method · Enter continue · Esc cancel",
                )
            }
            Screen::Authenticating { method_name } => (
                vec![Line::from(format!("Authenticating ({method_name})…"))],
                "Esc cancel",
            ),
        }
    }
}

fn option_line(text: String, focused: bool, palette: &Palette) -> Line<'static> {
    if focused {
        Line::from(format!("› {text}")).fg(palette.accent).bold()
    } else {
        Line::from(format!("  {text}"))
    }
}

fn field_value(field: &Composer, focused: bool) -> String {
    let mut value = field.text().to_owned();
    if focused {
        value.insert(field.cursor(), '▏');
    }
    value
}
