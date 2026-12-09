use agent_client_protocol::v1::schema::AuthMethod;
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Style, Stylize};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Paragraph, Wrap};

use super::{
    Dialog, ProviderField, Screen, Selected, auth_method_description, auth_method_name,
    filtered_auth_indices, filtered_providers, filtered_routes,
};
use crate::app::render::draw_modal_frame;
use crate::composer::Composer;
use crate::theme::Palette;

impl Dialog {
    pub(in crate::app) fn draw(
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
            Screen::AuthMethods { .. }
            | Screen::Authenticating { .. }
            | Screen::SubmittingApiKey { .. } => " Authenticate ",
            Screen::ApiKeyInput { .. } | Screen::ApiKeyInterrupted => " API key ",
            _ => " Providers ",
        };
        let width = area.width.saturating_sub(2).min(88);
        let height = match &self.screen {
            Screen::List { items, .. } => (items.len().clamp(1, 10) as u16) + 7,
            Screen::Routes { items, .. } => (items.len().clamp(1, 10) as u16) + 7,
            Screen::AuthMethods { methods, .. } => (methods.len().clamp(1, 10) as u16) + 8,
            Screen::Edit(form) => form.visible().len() as u16 + 9,
            _ => 8,
        }
        .min(area.height);
        let inner = draw_modal_frame(frame, area, width, height, title, palette);
        if inner.is_empty() {
            return;
        }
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
            Screen::List {
                items,
                index,
                filter,
            } => {
                if items.is_empty() {
                    return (
                        vec![Line::from("No providers configured").fg(palette.muted)],
                        "a add · Esc close",
                    );
                }
                let mut lines = vec![search_line(
                    &filter.query,
                    filter.searching,
                    "/ search…",
                    palette,
                )];
                let filtered = filtered_providers(items, &filter.query);
                if filtered.is_empty() {
                    lines.push(Line::from("No matches").fg(palette.muted));
                } else {
                    let rows = usize::from(area.height.saturating_sub(2)).clamp(1, 10);
                    let active_index = (*index).min(filtered.len() - 1);
                    lines.extend(
                        filtered
                            .into_iter()
                            .enumerate()
                            .skip(active_index.saturating_sub(rows - 1))
                            .take(rows)
                            .map(|(row, item)| {
                                let active = selected.is_some_and(|sel| sel.id == item.id);
                                option_line_with_active(
                                    format!("{}  ·  {}", item.id, item.api_type),
                                    row == active_index,
                                    active,
                                    palette,
                                )
                            }),
                    );
                }
                let hint = if filter.searching {
                    "Type to filter · ↑/↓ browse · Enter select · Esc clear"
                } else {
                    "↑/↓ browse · / search · Enter select · a add · e edit · d delete · Esc close"
                };
                (lines, hint)
            }
            Screen::Routes {
                items,
                index,
                filter,
            } => {
                if items.is_empty() {
                    return (
                        vec![Line::from("No provider routes advertised").fg(palette.muted)],
                        "Esc close",
                    );
                }
                let mut lines = vec![search_line(
                    &filter.query,
                    filter.searching,
                    "/ search…",
                    palette,
                )];
                let filtered = filtered_routes(items, &filter.query);
                let active_route = if filtered.is_empty() {
                    lines.push(Line::from("No matches").fg(palette.muted));
                    None
                } else {
                    let rows = usize::from(area.height.saturating_sub(2)).clamp(1, 10);
                    let active_index = (*index).min(filtered.len() - 1);
                    let current = filtered.get(active_index).copied();
                    lines.extend(
                        filtered
                            .into_iter()
                            .enumerate()
                            .skip(active_index.saturating_sub(rows - 1))
                            .take(rows)
                            .map(|(row, route)| {
                                let url = route
                                    .current
                                    .as_ref()
                                    .map_or("disabled", |config| config.base_url.as_str());
                                option_line(
                                    format!("{}  ·  {url}", route.provider_id),
                                    row == active_index,
                                    palette,
                                )
                            }),
                    );
                    current
                };
                let hint = if filter.searching {
                    "Type to filter · ↑/↓ browse · Enter edit route · Esc clear"
                } else {
                    match active_route {
                        Some(route) if !route.required => {
                            "↑/↓ browse · / search · Enter edit route · d disable · Esc close"
                        }
                        Some(_) => "↑/↓ browse · / search · Enter edit route · Esc close",
                        None => "Esc close",
                    }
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
            Screen::AuthMethods {
                methods,
                index,
                query,
                ..
            } => {
                let mut lines = vec![search_line(query, false, "Search…", palette)];
                let filtered = filtered_auth_indices(methods, query);
                if filtered.is_empty() {
                    lines.push(Line::from("No matches").fg(palette.muted));
                } else {
                    let rows = usize::from(area.height.saturating_sub(3)).clamp(1, 10);
                    let active_index = (*index).min(filtered.len() - 1);
                    lines.extend(
                        filtered
                            .iter()
                            .enumerate()
                            .skip(active_index.saturating_sub(rows - 1))
                            .take(rows)
                            .map(|(row, &method_idx)| {
                                let method = &methods[method_idx];
                                let suffix = match method {
                                    AuthMethod::Terminal(_) => "  [terminal]",
                                    _ => "",
                                };
                                option_line(
                                    format!("{}{suffix}", auth_method_name(method)),
                                    row == active_index,
                                    palette,
                                )
                            }),
                    );
                    if let Some(&method_idx) = filtered.get(active_index)
                        && let Some(description) = auth_method_description(&methods[method_idx])
                    {
                        lines.push(Line::from(description).fg(palette.muted));
                    }
                }
                let hint = if query.is_empty() {
                    "↑/↓ choose · Enter continue · Esc cancel"
                } else {
                    "↑/↓ choose · Enter continue · Esc clear"
                };
                (lines, hint)
            }
            Screen::ApiKeyInput {
                method_name, key, ..
            } => (
                vec![
                    Line::from(method_name.as_str()),
                    Line::from(format!(
                        "API key  {}▏",
                        "•".repeat(key.chars().count().min(32))
                    ))
                    .fg(palette.accent),
                ],
                "Enter submit · Esc cancel",
            ),
            Screen::ApiKeyInterrupted => (Vec::new(), "Esc close"),
            Screen::SubmittingApiKey { method_name, .. } => (
                vec![Line::from(format!("Saving API key ({method_name})…"))],
                "",
            ),
            Screen::Authenticating { method_name } => (
                vec![Line::from(format!("Authenticating ({method_name})…"))],
                "Esc cancel",
            ),
        }
    }
}

fn search_line(
    query: &str,
    searching: bool,
    placeholder: &'static str,
    palette: &Palette,
) -> Line<'static> {
    if query.is_empty() {
        if searching {
            Line::from("Search  ▏").fg(palette.accent)
        } else {
            Line::from(placeholder).fg(palette.muted)
        }
    } else if searching {
        Line::from(format!("Search  {query}▏")).fg(palette.accent)
    } else {
        Line::from(format!("Search  {query}")).fg(palette.accent)
    }
}

fn option_line(text: String, focused: bool, palette: &Palette) -> Line<'static> {
    option_line_with_active(text, focused, false, palette)
}

fn option_line_with_active(
    text: String,
    focused: bool,
    active: bool,
    palette: &Palette,
) -> Line<'static> {
    let prefix = if focused { "› " } else { "  " };
    let text_style = if focused {
        Style::default().fg(palette.accent).bold()
    } else {
        Style::default().fg(palette.foreground)
    };
    let mut spans = vec![
        Span::styled(prefix, text_style),
        Span::styled(text, text_style),
    ];
    if active {
        spans.push(Span::styled(
            "  ✓ current",
            Style::default().fg(palette.success),
        ));
    }
    let line = Line::from(spans);
    if focused {
        line.bg(palette.panel)
    } else {
        line
    }
}

fn field_value(field: &Composer, focused: bool) -> String {
    let mut value = field.text().to_owned();
    if focused {
        value.insert(field.cursor(), '▏');
    }
    value
}
