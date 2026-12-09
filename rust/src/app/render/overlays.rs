use std::ops::Range;

use agent_client_protocol::v1::schema::ToolKind;
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Style, Stylize};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Clear, List, ListState, Paragraph, Wrap};

use super::super::{
    ApprovalPreviewCache, MCP_CONSENT_CHOICES, PendingApproval, PendingElicitation,
    PendingMcpConsent,
};
use crate::elicitation::{ElicitationState, FieldKind, FormState, UrlState};
use crate::highlight;
use crate::theme::Palette;
use crate::transcript::wrap;

pub(crate) fn draw_modal_frame(
    frame: &mut Frame,
    area: Rect,
    width: u16,
    height: u16,
    title: &str,
    palette: &Palette,
) -> Rect {
    let width = width.min(area.width);
    let height = height.min(area.height);
    let popup = Rect::new(
        area.x + area.width.saturating_sub(width) / 2,
        area.y + area.height.saturating_sub(height) / 2,
        width,
        height,
    );
    let block = Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(palette.accent))
        .style(Style::default().fg(palette.foreground).bg(palette.surface))
        .title(title)
        .title_style(Style::default().fg(palette.accent).bold())
        .padding(ratatui::widgets::Padding::horizontal(1));
    let inner = block.inner(popup);
    frame.render_widget(Clear, popup);
    frame.render_widget(block, popup);
    inner
}

pub(crate) fn draw_choice_list<'a>(
    frame: &mut Frame,
    area: Rect,
    options: impl IntoIterator<Item = Line<'a>>,
    selected: Option<usize>,
    palette: &Palette,
) {
    let list = List::new(options)
        .highlight_symbol("› ")
        .highlight_style(Style::default().fg(palette.accent).bg(palette.panel).bold());
    let mut state = ListState::default().with_selected(selected);
    frame.render_stateful_widget(list, area, &mut state);
}

pub(super) fn draw_mcp_consent(
    frame: &mut Frame,
    area: Rect,
    pending: &PendingMcpConsent,
    details: &str,
    palette: &Palette,
) {
    let block = Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(palette.warning))
        .style(Style::default().bg(palette.surface))
        .title(format!(" MCP server · {} ", pending.name))
        .title_style(Style::default().fg(palette.warning).bold())
        .padding(ratatui::widgets::Padding::horizontal(1));
    let inner = block.inner(area);
    frame.render_widget(block, area);
    let choice_height = inner.height.min(MCP_CONSENT_CHOICES.len() as u16);
    let [preview, choices] =
        Layout::vertical([Constraint::Min(0), Constraint::Length(choice_height)]).areas(inner);
    let lines = wrap(details, usize::from(preview.width.max(1)))
        .into_iter()
        .take(usize::from(preview.height))
        .map(|range| Line::from(&details[range]).fg(palette.muted))
        .collect::<Vec<_>>();
    frame.render_widget(Paragraph::new(lines), preview);

    let options = MCP_CONSENT_CHOICES
        .iter()
        .enumerate()
        .map(|(index, (label, _))| Line::from(format!("{}. {label}", index + 1)));
    draw_choice_list(frame, choices, options, Some(pending.selected), palette);
}

pub(in crate::app) fn approval_preview_lines(
    request: &crate::acp::PermissionRequest,
    width: usize,
    palette: &Palette,
) -> Vec<Line<'static>> {
    let width = width.max(1);
    let mut details: Vec<Line<'static>> = wrap(&request.title, width)
        .into_iter()
        .map(|range| {
            Line::from(request.title[range].to_owned())
                .fg(palette.foreground)
                .bold()
        })
        .collect();
    if request.shell {
        details.extend(
            wrap(&request.detail, width)
                .into_iter()
                .map(|range| Line::from(request.detail[range].to_owned()).fg(palette.muted)),
        );
    } else if !request.detail_blocks.is_empty() {
        details.extend(
            highlight::diff::render_detail_blocks(&request.detail_blocks, width, palette, None)
                .into_iter()
                .map(|(_, line)| line),
        );
    } else if !request.detail.is_empty() {
        details.extend(
            wrap(&request.detail, width)
                .into_iter()
                .map(|range| Line::from(request.detail[range].to_owned()).fg(palette.muted)),
        );
    }
    details
}

pub(super) fn draw_approval(
    frame: &mut Frame,
    area: Rect,
    pending: &mut PendingApproval,
    palette: &Palette,
) {
    pending.detail_height = 0;
    pending.script_height = 0;
    let base_title = pending.request.kind.map_or_else(
        || "Approval".to_owned(),
        |kind| format!("Approval · {}", kind_label(kind)),
    );
    let title = match pending.session_label.as_deref() {
        Some(label) => format!(" {base_title} · [{label}] "),
        None => format!(" {base_title} "),
    };
    let block = Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(palette.warning))
        .style(Style::default().bg(palette.surface))
        .title(title)
        .title_style(Style::default().fg(palette.warning).bold())
        .padding(ratatui::widgets::Padding::horizontal(1));
    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.is_empty() {
        return;
    }
    let has_script = pending.request.script.is_some();
    let hint_height = u16::from(inner.height >= 3);
    let body_height = inner.height.saturating_sub(hint_height);
    let preview_rows = if has_script { 2 } else { 1 };
    let preview_reserve = body_height.saturating_sub(1).min(preview_rows);
    let list_height = pending
        .request
        .options
        .len()
        .min(usize::from(body_height.saturating_sub(preview_reserve))) as u16;
    let [preview, choices, hint] = Layout::vertical([
        Constraint::Min(0),
        Constraint::Length(list_height),
        Constraint::Length(hint_height),
    ])
    .areas(inner);
    if has_script {
        draw_code_approval_preview(frame, preview, pending, palette);
    } else {
        draw_tool_details(frame, preview, pending, palette);
    }

    let options = pending
        .request
        .options
        .iter()
        .enumerate()
        .map(|(index, option)| {
            let name = option.name.lines().next().unwrap_or_default();
            if index < 9 {
                Line::from(format!("{}. {name}", index + 1))
            } else {
                Line::from(format!("   {name}"))
            }
        });
    let selected = (!pending.request.options.is_empty()).then_some(pending.selected);
    draw_choice_list(frame, choices, options, selected, palette);
    let help = if pending.detail_height == 0 && has_script {
        "Tab tool details · Esc cancel"
    } else if pending.detail_height == 0 {
        "Resize to view tool details · Esc cancel"
    } else if has_script && hint.width < 75 {
        "Tab pane · PgUp/PgDn scroll · ↑/↓ · Enter · Esc"
    } else if has_script {
        "Tab switch pane · PgUp/PgDn scroll · ↑/↓ choose · Enter confirm · Esc cancel"
    } else {
        "PgUp/PgDn scroll · ↑/↓ choose · Enter confirm · Esc cancel"
    };
    frame.render_widget(Paragraph::new(help).fg(palette.muted), hint);
}

fn draw_tool_details(
    frame: &mut Frame,
    area: Rect,
    pending: &mut PendingApproval,
    palette: &Palette,
) {
    if area.is_empty() {
        return;
    }
    let width = usize::from(area.width.max(1));
    pending.detail_height = usize::from(area.height);
    let mut scroll = pending.detail_scroll;
    let lines = pending.preview_lines(width, palette);
    draw_approval_lines(frame, area, lines, &mut scroll);
    pending.detail_scroll = scroll;
}

fn draw_code_approval_preview(
    frame: &mut Frame,
    area: Rect,
    pending: &mut PendingApproval,
    palette: &Palette,
) {
    let [script, tool] = if area.width >= 64 {
        Layout::horizontal([Constraint::Fill(1), Constraint::Fill(1)])
            .spacing(1)
            .areas(area)
    } else if area.height >= 8 {
        Layout::vertical([Constraint::Fill(1), Constraint::Fill(1)]).areas(area)
    } else if pending.script_focused {
        [area, Rect::default()]
    } else {
        [Rect::default(), area]
    };
    if !script.is_empty() {
        let context = pending.request.script.as_ref().expect("script approval");
        let title = match context.call_sites.as_slice() {
            [] => " Run Python · call line unavailable ".into(),
            [site] if context.inferred => format!(" Run Python · likely line {} ", site.line),
            [site] => format!(" Run Python · line {} ", site.line),
            _ => " Run Python ".into(),
        };
        let inner = approval_pane(frame, script, &title, pending.script_focused, palette);
        pending.script_height = usize::from(inner.height);
        let width = usize::from(inner.width.max(1));
        if pending
            .script_cache
            .as_ref()
            .is_none_or(|cache| cache.width != width || cache.is_light != palette.is_light)
        {
            pending.script_cache = Some(script_preview(context, width, palette));
        }
        if let Some(cache) = &pending.script_cache {
            let context_rows = pending.script_height.saturating_sub(1).min(2);
            let scroll = pending
                .script_scroll
                .get_or_insert(cache.call_row.saturating_sub(context_rows));
            draw_approval_lines(frame, inner, &cache.lines, scroll);
        }
    }
    if !tool.is_empty() {
        let inner = approval_pane(
            frame,
            tool,
            " Pending tool ",
            !pending.script_focused,
            palette,
        );
        draw_tool_details(frame, inner, pending, palette);
    }
}

fn approval_pane(
    frame: &mut Frame,
    area: Rect,
    title: &str,
    focused: bool,
    palette: &Palette,
) -> Rect {
    if area.height < 3 || area.width < 6 {
        return area;
    }
    let color = if focused {
        palette.accent
    } else {
        palette.border
    };
    let block = Block::bordered()
        .border_style(Style::default().fg(color))
        .title(title)
        .title_style(
            Style::default()
                .fg(if focused {
                    palette.accent
                } else {
                    palette.foreground
                })
                .bold(),
        )
        .padding(ratatui::widgets::Padding::horizontal(1));
    let inner = block.inner(area);
    frame.render_widget(block, area);
    inner
}

fn script_preview(
    script: &crate::acp::ApprovalScript,
    width: usize,
    palette: &Palette,
) -> ApprovalPreviewCache {
    let mut cache = ApprovalPreviewCache {
        width,
        is_light: palette.is_light,
        lines: Vec::new(),
        call_row: 0,
    };
    let Some(source) = script.source.as_deref() else {
        cache
            .lines
            .push(Line::from("Script source unavailable").fg(palette.muted));
        return cache;
    };
    let truncated = source.starts_with("[… earlier output truncated]");
    let source = if truncated {
        cache.lines.push(
            Line::from("Earlier script lines were truncated by the server").fg(palette.warning),
        );
        source.split_once('\n').map_or("", |(_, tail)| tail)
    } else {
        source
    };
    let digits = source.lines().count().to_string().len();
    let gutter = if truncated { 0 } else { digits + 4 };
    let highlights = highlight::find_syntax_by_lang("python")
        .and_then(|syntax| highlight::highlight_lines(source, syntax, palette.is_light));
    let sites = if truncated {
        &[][..]
    } else {
        script.call_sites.as_slice()
    };
    let first_call_line = sites.iter().map(|site| site.line).min();
    for (index, line) in source.lines().enumerate() {
        let number = index + 1;
        let marked = sites
            .iter()
            .any(|site| (site.line..=site.end_line).contains(&number));
        if first_call_line == Some(number) {
            cache.call_row = cache.lines.len();
        }
        let fallback;
        let spans = if let Some(highlights) = highlights.as_ref().and_then(|rows| rows.get(index)) {
            highlights.as_slice()
        } else {
            fallback = [Span::raw(line.to_owned())];
            fallback.as_slice()
        };
        for (row, mut spans) in highlight::wrap_spans(spans, width.saturating_sub(gutter))
            .into_iter()
            .enumerate()
        {
            if !truncated {
                let prefix = if row == 0 {
                    let marker = if marked { '›' } else { ' ' };
                    format!("{marker} {number:>digits$}  ")
                } else {
                    " ".repeat(gutter)
                };
                spans.insert(
                    0,
                    prefix.fg(if marked {
                        palette.accent
                    } else {
                        palette.muted
                    }),
                );
            }
            let line = Line::from(spans);
            cache
                .lines
                .push(if marked { line.bg(palette.panel) } else { line });
        }
    }
    cache
}

fn draw_approval_lines(frame: &mut Frame, area: Rect, lines: &[Line<'static>], scroll: &mut usize) {
    let height = usize::from(area.height);
    *scroll = (*scroll).min(lines.len().saturating_sub(height));
    let visible = lines
        .iter()
        .skip(*scroll)
        .take(height)
        .cloned()
        .collect::<Vec<_>>();
    frame.render_widget(Paragraph::new(visible), area);
}

fn kind_label(kind: ToolKind) -> &'static str {
    match kind {
        ToolKind::Read => "read",
        ToolKind::Edit => "edit",
        ToolKind::Delete => "delete",
        ToolKind::Move => "move",
        ToolKind::Search => "search",
        ToolKind::Execute => "execute",
        ToolKind::Think => "think",
        ToolKind::Fetch => "fetch",
        _ => "other",
    }
}

pub(super) fn question_hint(state: &ElicitationState) -> &'static str {
    match state {
        ElicitationState::Form(state) => form_hint(state),
        ElicitationState::Url(state) => {
            if state.opened {
                "Waiting for completion… · Enter/o reopen · c copy URL · Esc dismiss"
            } else {
                "Enter/o open in browser · c copy URL · d decline · Esc cancel"
            }
        }
    }
}

fn form_hint(state: &FormState) -> &'static str {
    if state.current().is_none() {
        "Enter submit · Shift+Tab/← back · d decline · Esc cancel"
    } else if state.editing_custom {
        "Type your answer · Enter save · Esc cancel"
    } else if state
        .current()
        .is_some_and(|field| matches!(field.kind, FieldKind::Text(_)))
    {
        "Type your answer · Enter send · Esc cancel"
    } else if state
        .current()
        .is_some_and(|field| matches!(field.kind, FieldKind::Choice { multiple: true, .. }))
    {
        "↑/↓ choose · Space toggle · Enter continue · d decline · Esc cancel"
    } else if state.has_review() {
        "↑/↓ choose · Tab/Shift+Tab switch · Enter next · d decline · Esc cancel"
    } else {
        "↑/↓ choose · Enter send · d decline · Esc cancel"
    }
}

pub(super) fn draw_modal_elicitation(
    frame: &mut Frame,
    area: Rect,
    pending: &PendingElicitation,
    palette: &Palette,
) {
    let width = area.width.saturating_sub(2).min(84);
    let inner_width = width.saturating_sub(4);
    let footer_height = u16::from(area.height >= 6) * 2;
    let max_body_lines = area.height.saturating_sub(2 + footer_height).clamp(1, 18);
    let content = elicitation_body(
        pending,
        max_body_lines,
        inner_width,
        Wrap { trim: false },
        palette,
    );
    let body_height = content.height().clamp(1, max_body_lines);
    let height = (body_height + 2 + footer_height).min(area.height);
    let title = match &pending.state {
        ElicitationState::Url(_) => " Authenticate · Open URL ",
        ElicitationState::Form(_) => " Authenticate ",
    };
    let inner = draw_modal_frame(frame, area, width, height, title, palette);
    if inner.is_empty() {
        return;
    }
    let hint_height = if inner.height >= 3 {
        2
    } else {
        u16::from(inner.height >= 2)
    };
    let [body, footer] =
        Layout::vertical([Constraint::Min(1), Constraint::Length(hint_height)]).areas(inner);
    frame.render_widget(content.into_paragraph(body.height, true), body);
    if hint_height > 0 {
        frame.render_widget(
            Paragraph::new(question_hint(&pending.state))
                .wrap(Wrap { trim: true })
                .fg(palette.muted),
            footer,
        );
    }
}

pub(super) struct ElicitationBody {
    paragraph: Paragraph<'static>,
    rows: usize,
    focus: Option<Range<usize>>,
}

impl ElicitationBody {
    pub(super) fn height(&self) -> u16 {
        u16::try_from(self.rows).unwrap_or(u16::MAX)
    }

    pub(super) fn into_paragraph(self, height: u16, show_tail: bool) -> Paragraph<'static> {
        let height = usize::from(height);
        let scroll = match self.focus {
            // For an oversized choice, keep the prompt above it when its first row fits.
            Some(focus) if focus.len() > height && focus.start < height => 0,
            Some(focus) => focus.end.saturating_sub(height).min(focus.start),
            None if show_tail => self.rows.saturating_sub(height),
            None => 0,
        };
        self.paragraph
            .scroll((u16::try_from(scroll).unwrap_or(u16::MAX), 0))
    }
}

pub(super) fn elicitation_body(
    pending: &PendingElicitation,
    limit: u16,
    width: u16,
    wrap: Wrap,
    palette: &Palette,
) -> ElicitationBody {
    let (lines, focus) = match &pending.state {
        ElicitationState::Form(state) => form_lines(state, usize::from(limit), width, palette),
        ElicitationState::Url(state) => (url_lines(state, palette), None),
    };
    // Use the same word wrapping and content width as the rendered paragraph.
    let wrapped_rows =
        |line: &Line<'static>| Paragraph::new(line.clone()).wrap(wrap).line_count(width);
    let focus = focus.and_then(|index| {
        let (before, rest) = lines.split_at_checked(index)?;
        let start = before.iter().map(wrapped_rows).sum::<usize>();
        Some(start..start + wrapped_rows(rest.first()?))
    });
    let paragraph = Paragraph::new(lines).wrap(wrap);
    let rows = paragraph.line_count(width);
    ElicitationBody {
        paragraph,
        rows,
        focus,
    }
}

fn url_lines(state: &UrlState, palette: &Palette) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    for part in state.message.lines() {
        if !part.is_empty() {
            lines.push(Line::from(part.to_owned()).bold());
        }
    }
    if lines.is_empty() {
        lines.push(Line::from("Open the URL below to continue:").bold());
    }
    lines.push(Line::from(state.url.clone()).fg(palette.accent));
    if state.opened {
        lines.push(
            Line::from("Browser opened — waiting for the agent to confirm completion…")
                .fg(palette.muted),
        );
    }
    lines
}

fn form_lines(
    state: &FormState,
    limit: usize,
    width: u16,
    palette: &Palette,
) -> (Vec<Line<'static>>, Option<usize>) {
    let mut lines = Vec::new();
    let mut focus = None;
    let tabs = state.has_review();
    let current = state.current();
    if !state.form.message.is_empty()
        && (tabs
            || current
                .is_none_or(|field| field.description.as_deref() != Some(&state.form.message)))
    {
        lines.push(Line::from(state.form.message.clone()).bold());
    }
    if tabs {
        let mut labels = state
            .form
            .fields
            .iter()
            .enumerate()
            .map(|(index, field)| format!("{}. {}", index + 1, field.title))
            .chain(std::iter::once("Confirm".into()))
            .collect::<Vec<_>>();
        let mut start = 0;
        let budget = usize::from(width.saturating_sub(8));
        while start < state.index
            && labels[start..=state.index]
                .iter()
                .map(|label| unicode_width::UnicodeWidthStr::width(label.as_str()) + 3)
                .sum::<usize>()
                > budget
        {
            start += 1;
        }
        let mut line = Line::default();
        for (index, label) in labels.drain(..).enumerate().skip(start) {
            if index != start {
                line.push_span(" · ".fg(palette.muted));
            }
            line.push_span(if index == state.index {
                label.fg(palette.accent).bold()
            } else {
                label.fg(palette.muted)
            });
        }
        lines.push(line);
    }
    let available = limit.saturating_sub(lines.len() + usize::from(state.error.is_some()));
    if let Some(field) = current {
        lines.push(Line::from(field.title.clone()).bold());
        if let Some(description) = &field.description {
            lines.push(Line::from(description.clone()));
        }
        match &field.kind {
            FieldKind::Choice { options, multiple } => {
                let answer = state.answer(field);
                let options = options.iter().map(|option| {
                    let selected = match answer {
                        Some(
                            agent_client_protocol::v1::schema::ElicitationContentValue::StringArray(
                                values,
                            ),
                        ) => values.contains(&option.value),
                        Some(
                            agent_client_protocol::v1::schema::ElicitationContentValue::String(
                                value,
                            ),
                        ) if field
                            .custom_key
                            .as_ref()
                            .is_none_or(|key| !state.answers.contains_key(key)) =>
                        {
                            *value == option.value
                        }
                        _ => false,
                    };
                    let label = match &option.detail {
                        Some(detail) => format!("{} · {detail}", option.label),
                        None => option.label.clone(),
                    };
                    (label, selected)
                });
                let custom = field.custom_key.as_ref().map(|key| {
                    let answer = state.answers.get(key);
                    let label = if state.editing_custom {
                        format!("Type your own answer › {}", state.draft)
                    } else if let Some(value) = answer {
                        format!("Type your own answer · {}", answer_text(value))
                    } else {
                        "Type your own answer".into()
                    };
                    (label, answer.is_some())
                });
                let slots = available
                    .saturating_sub(1 + usize::from(field.description.is_some()))
                    .max(1);
                let first = state.choice.saturating_sub(slots - 1);
                let choices_start = lines.len();
                lines.extend(
                    options
                        .chain(custom)
                        .enumerate()
                        .skip(first)
                        .take(slots)
                        .map(|(index, (label, selected))| {
                            let focused = state.choice == index;
                            let pointer = if focused { "› " } else { "  " };
                            let pointer_style = if focused {
                                Style::default().fg(palette.accent).bold()
                            } else {
                                Style::default()
                            };
                            let (icon, icon_style) = match (*multiple, selected) {
                                (true, true) => ("◉", Style::default().fg(palette.success).bold()),
                                (true, false) => ("○", Style::default().fg(palette.muted)),
                                (false, true) => ("●", Style::default().fg(palette.accent).bold()),
                                (false, false) => ("○", Style::default().fg(palette.muted)),
                            };
                            let text_style = if focused {
                                Style::default().fg(palette.accent).bold()
                            } else if *multiple && selected {
                                Style::default().fg(palette.foreground).bold()
                            } else if *multiple {
                                Style::default().fg(palette.muted)
                            } else {
                                Style::default().fg(palette.foreground)
                            };
                            let line = Line::from(vec![
                                Span::styled(pointer, pointer_style),
                                Span::styled(icon, icon_style),
                                Span::styled(format!(" {}. {label}", index + 1), text_style),
                            ]);
                            if focused {
                                line.bg(palette.panel)
                            } else {
                                line
                            }
                        }),
                );
                let focused = choices_start + (state.choice - first);
                focus = (focused < lines.len()).then_some(focused);
            }
            FieldKind::Boolean => {
                focus = Some(lines.len() + state.choice);
                lines.extend(["Yes", "No"].into_iter().enumerate().map(|(index, label)| {
                    if state.choice == index {
                        Line::from(format!("› {label}"))
                            .fg(palette.accent)
                            .bg(palette.panel)
                            .bold()
                    } else {
                        Line::from(format!("  {label}"))
                    }
                }));
            }
            FieldKind::Text(_) => {
                let display = if field.secret {
                    "•".repeat(state.draft.chars().count().min(72))
                } else {
                    state.draft.clone()
                };
                lines.push(Line::from(format!("› {display}")).fg(palette.accent));
            }
        }
    } else if tabs {
        lines.push(Line::from("Review your answers").bold());
        lines.extend(
            state
                .form
                .fields
                .iter()
                .take(available.saturating_sub(1))
                .enumerate()
                .map(|(index, field)| {
                    let answer = state
                        .answer(field)
                        .map(|value| {
                            if field.secret {
                                "••••••".into()
                            } else {
                                answer_text(value)
                            }
                        })
                        .unwrap_or_else(|| "(unanswered)".into());
                    Line::from(format!("{}. {} · {answer}", index + 1, field.title))
                }),
        );
    }
    if let Some(error) = &state.error {
        lines.push(Line::from(error.clone()).fg(palette.error));
    }
    (lines, focus)
}

fn answer_text(value: &agent_client_protocol::v1::schema::ElicitationContentValue) -> String {
    use agent_client_protocol::v1::schema::ElicitationContentValue;
    match value {
        ElicitationContentValue::String(value) => value.clone(),
        ElicitationContentValue::Integer(value) => value.to_string(),
        ElicitationContentValue::Number(value) => value.to_string(),
        ElicitationContentValue::Boolean(value) => value.to_string(),
        ElicitationContentValue::StringArray(values) => values.join(", "),
        _ => String::new(),
    }
}
