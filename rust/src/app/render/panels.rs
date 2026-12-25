use agent_client_protocol::v1::schema::{
    PlanEntryPriority, PlanEntryStatus, SessionConfigKind, SessionConfigOptionCategory,
};
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Margin, Rect};
use ratatui::style::{Style, Stylize};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{
    Block, BorderType, Borders, Clear, List, ListItem, ListState, Paragraph, Tabs, Wrap,
};
use unicode_width::UnicodeWidthStr;

use super::super::picker::{Picker, Row, Source};
use super::super::plan::PlanRenderCache;
use super::super::{App, ScrollDrag};
use super::busy;
use super::draw_scrollbar;
use super::overlays::{draw_choice_list, draw_modal_frame};
use crate::acp::PlanContent;
use crate::options;
use crate::theme::Palette;
use crate::transcript::{inline_markdown, markdown_heading, wrap, wrap_up_to};

impl App {
    pub(super) fn draw_picker(
        &self,
        frame: &mut Frame,
        area: Rect,
        picker: &Picker,
        palette: &Palette,
    ) {
        let rows = self.picker_rows(picker);
        let tabs = self.model_provider_tabs(picker);
        let show_tabs = tabs.len() > 1;
        let searchable = picker.searchable();
        let mcp = matches!(picker.source, Source::Mcp(_));
        let skills = matches!(picker.source, Source::Skills);
        let subagents = matches!(picker.source, Source::SubAgents);
        let catalog_view = skills || subagents;
        let has_details = rows.iter().any(|row| !row.detail.trim().is_empty());
        let compact = !searchable && !mcp && !catalog_view && !show_tabs;

        let width = area
            .width
            .saturating_sub(2)
            .min(if compact && !has_details {
                52
            } else if compact {
                68
            } else {
                88
            });
        let height = if compact {
            let row_lines = if has_details {
                rows.len().max(1) * 2
            } else {
                rows.len().max(1)
            };
            // borders (2) + list + footer hint (1)
            u16::try_from(row_lines + 3)
                .unwrap_or(u16::MAX)
                .min(area.height.saturating_sub(2))
                .min(22)
        } else {
            area.height.saturating_sub(2).min(26)
        };
        let title = format!(" {} ", picker.title());
        let inner = draw_modal_frame(frame, area, width, height, &title, palette);
        if inner.is_empty() {
            return;
        }
        if mcp {
            self.draw_mcp_picker(frame, inner, picker, palette);
            return;
        }
        if compact {
            let [list, keys] =
                Layout::vertical([Constraint::Min(1), Constraint::Length(1)]).areas(inner);
            if rows.is_empty() {
                frame.render_widget(Paragraph::new(picker.status(true)).fg(palette.muted), list);
            } else if has_details {
                draw_two_line_rows(frame, list, &rows, picker.selected, palette);
            } else {
                let items = rows.iter().map(|row| {
                    if row.active {
                        Line::from(vec![
                            Span::raw(row.label.as_str()),
                            Span::styled("  ✓ current", Style::default().fg(palette.success)),
                        ])
                    } else {
                        Line::from(row.label.as_str())
                    }
                });
                draw_choice_list(
                    frame,
                    list,
                    items,
                    Some(picker.selected.min(rows.len() - 1)),
                    palette,
                );
            }
            frame.render_widget(Paragraph::new(picker.hint(false)).fg(palette.muted), keys);
            return;
        }
        let detail_height = if catalog_view && !rows.is_empty() {
            (inner.height / 2)
                .clamp(4, 10)
                .min(inner.height.saturating_sub(3))
        } else {
            1
        };
        let [provider_tabs, search, list, status, keys] = Layout::vertical([
            Constraint::Length(u16::from(show_tabs)),
            Constraint::Length(if !searchable {
                0
            } else if catalog_view {
                u16::from(inner.height >= 4)
            } else {
                2
            }),
            Constraint::Min(1),
            Constraint::Length(detail_height),
            Constraint::Length(1),
        ])
        .areas(inner);
        if show_tabs {
            let active = picker.provider_tab.min(tabs.len() - 1);
            let labels: Vec<_> = tabs.iter().map(|(_, name)| Line::from(*name)).collect();
            let mut remaining = usize::from(provider_tabs.width);
            let first = labels[..=active]
                .iter()
                .rev()
                .take_while(|label| {
                    let width = label.width() + 3;
                    if width > remaining {
                        return false;
                    }
                    remaining -= width;
                    true
                })
                .count()
                .max(1);
            let start = active + 1 - first;
            frame.render_widget(
                Tabs::new(labels.into_iter().skip(start))
                    .select(active - start)
                    .style(Style::default().fg(palette.muted))
                    .highlight_style(Style::default().fg(palette.accent).bg(palette.panel).bold()),
                provider_tabs,
            );
        }
        if searchable {
            let search_text = if picker.query.is_empty() {
                Line::from("Search…").fg(palette.muted)
            } else {
                Line::from(format!("Search  {}", picker.query)).fg(palette.accent)
            };
            frame.render_widget(Paragraph::new(search_text), search);
        }
        frame.render_widget(
            Paragraph::new(picker.hint(show_tabs)).fg(palette.muted),
            keys,
        );

        if catalog_view && let Some(row) = rows.get(picker.selected) {
            let highlight = if subagents {
                palette.subagent_reference
            } else {
                palette.skill_reference
            };
            let entries = List::new(rows.iter().map(|row| row.label.as_str()))
                .highlight_symbol("› ")
                .highlight_style(Style::default().fg(highlight).bg(palette.panel).bold());
            let mut state = ListState::default().with_selected(Some(picker.selected));
            frame.render_stateful_widget(entries, list, &mut state);
            if subagents {
                self.draw_subagent_details(frame, status, row, palette);
            } else {
                self.draw_skill_details(frame, status, row, palette);
            }
            return;
        }

        draw_two_line_rows(frame, list, &rows, picker.selected, palette);
        frame.render_widget(
            Paragraph::new(picker.status(rows.is_empty())).fg(palette.muted),
            status,
        );
    }

    fn draw_skill_details(&self, frame: &mut Frame, area: Rect, row: &Row, palette: &Palette) {
        let source = if self.remote {
            "Remote"
        } else {
            self.skills
                .iter()
                .find(|skill| skill.id == row.value)
                .and_then(crate::skills::Skill::directory)
                .unwrap_or("Unavailable")
        };
        let header = format!("Source  {source}");
        self.draw_catalog_details(frame, area, &header, row.detail.trim(), palette);
    }

    fn draw_subagent_details(&self, frame: &mut Frame, area: Rect, row: &Row, palette: &Palette) {
        let subagent = self.subagents.iter().find(|agent| agent.id == row.value);
        let source = if self.remote {
            "Remote"
        } else {
            subagent
                .and_then(crate::subagents::SubAgent::directory)
                .unwrap_or("Built-in")
        };
        let mut header = format!("Source  {source}");
        if let Some(agent) = subagent {
            if let Some(model) = agent.model.as_deref().filter(|value| !value.is_empty()) {
                header.push_str("\nModel   ");
                header.push_str(model);
                if let Some(effort) = agent.effort.as_deref().filter(|value| !value.is_empty()) {
                    header.push_str(" (");
                    header.push_str(effort);
                    header.push(')');
                }
            } else if let Some(effort) = agent.effort.as_deref().filter(|value| !value.is_empty()) {
                header.push_str("\nEffort  ");
                header.push_str(effort);
            }
            if !agent.tools.is_empty() {
                header.push_str("\nTools   ");
                header.push_str(&agent.tools.join(", "));
            }
        }
        self.draw_catalog_details(frame, area, &header, row.detail.trim(), palette);
    }

    fn draw_catalog_details(
        &self,
        frame: &mut Frame,
        area: Rect,
        header: &str,
        description: &str,
        palette: &Palette,
    ) {
        let divider = Block::new()
            .borders(if area.height >= 3 {
                Borders::TOP
            } else {
                Borders::NONE
            })
            .border_style(Style::default().fg(palette.border));
        let detail = divider.inner(area).inner(Margin::new(2, 0));
        frame.render_widget(divider, area);
        if detail.is_empty() {
            return;
        }

        let limit = usize::from(detail.height).saturating_sub(1).max(1);
        let lines = wrap_up_to(header, usize::from(detail.width), limit);
        let header_height = u16::try_from(lines.len()).unwrap_or(detail.height);
        let [origin, body] =
            Layout::vertical([Constraint::Length(header_height), Constraint::Min(0)]).areas(detail);
        let lines: Vec<_> = lines
            .into_iter()
            .map(|range| Line::from(&header[range]).fg(palette.muted))
            .collect();
        frame.render_widget(Paragraph::new(lines), origin);
        frame.render_widget(Paragraph::new(description).wrap(Wrap { trim: true }), body);
    }

    pub(super) fn draw_status(
        &self,
        frame: &mut Frame,
        area: Rect,
        hint: Span<'_>,
        command_status: Option<&str>,
        palette: &Palette,
        animation_tick: u128,
    ) {
        let width = usize::from(area.width);
        let model_ready = !self.model_change_pending && !self.provider_model_missing();
        let model = if model_ready {
            self.options.iter().find_map(|option| match &option.kind {
                SessionConfigKind::Select(select)
                    if options::matches_category(option, &SessionConfigOptionCategory::Model) =>
                {
                    let current = select.current_value.0.as_ref();
                    let config_suffix: Vec<String> = options::model_config_options(&self.options)
                        .into_iter()
                        .filter_map(options::model_config_status_label)
                        .collect();
                    if config_suffix.is_empty() {
                        Some(current.to_owned())
                    } else {
                        Some(format!("{current} ({})", config_suffix.join(", ")))
                    }
                }
                _ => None,
            })
        } else {
            self.selected_provider
                .as_ref()
                .map(|provider| provider.id.clone())
        };
        let model = model.map_or_else(Line::default, |model| {
            Line::from(model.fg(palette.accent).bold())
        });
        let status_color = match self.status {
            "Connected" => palette.success,
            "Disconnected" => palette.error,
            "Waiting" | "Cancelling" => palette.warning,
            _ => palette.accent,
        };
        let label = self.status_label();
        let mut left = if self.status_busy() {
            let mut spans = vec![busy::icon(animation_tick).fg(status_color), " ".into()];
            spans.extend(busy::wave(label, status_color, palette, animation_tick));
            Line::from(spans)
        } else {
            Line::from(vec!["● ".fg(status_color), label.fg(status_color)])
        };
        let left_reserve = left
            .width()
            .max(command_status.map_or(0, UnicodeWidthStr::width));
        let primary_budget = width.saturating_sub(left_reserve + 2);
        let mut right = Line::default();
        if let Some(enabled) = options::code_mode(&self.options) {
            let mode = if enabled { "on" } else { "off" };
            append_status_field(
                &mut right,
                Line::from(vec!["Code Mode ".into(), mode.fg(palette.accent)]),
                primary_budget,
            );
        }
        append_status_field(&mut right, model, primary_budget);
        let primary_width = right.width();
        let left_budget = if primary_width > 0 {
            width.saturating_sub(primary_width + 2)
        } else {
            width
        };
        if let Some(text) = command_status
            && !append_status_field(&mut left, Line::from(text.fg(palette.accent)), left_budget)
        {
            left = Line::from(text.fg(palette.accent));
        }
        if hint.width() > 0 {
            if left.width() + 3 + hint.width() <= left_budget {
                left.push_span(" · ");
                left.push_span(hint);
            } else if left_budget == width && command_status.is_none() {
                left = Line::from(hint);
            }
        }
        if self.attachment_reads > 0 {
            append_status_field(&mut left, Line::from("Loading attachment"), left_budget);
        } else if !self.attachments.is_empty() {
            append_status_field(
                &mut left,
                Line::from(format!("{} attached", self.attachments.len())),
                left_budget,
            );
        }
        let pending_count = self.unconsumed_pending_count();
        if pending_count > 0 {
            append_status_field(
                &mut left,
                Line::from(format!("{pending_count} pending")),
                left_budget,
            );
        }
        if !self.queue.is_empty() {
            append_status_field(
                &mut left,
                Line::from(format!("{} queued", self.queue.len())),
                left_budget,
            );
        }
        let background = self.shell.running_in_background();
        if background > 0 {
            append_status_field(
                &mut left,
                Line::from(format!("{background} in background · /shells")),
                left_budget,
            );
        }
        let subagents = self.child_sessions.running();
        if subagents > 0 {
            let noun = if subagents == 1 {
                "subagent"
            } else {
                "subagents"
            };
            append_status_field(
                &mut left,
                Line::from(format!("{subagents} {noun} running · /subagents")),
                left_budget,
            );
        }

        let effort = self
            .options
            .iter()
            .find(|option| {
                options::matches_category(option, &SessionConfigOptionCategory::ThoughtLevel)
            })
            .and_then(|option| match &option.kind {
                SessionConfigKind::Select(select) => Some(select.current_value.0.as_ref()),
                SessionConfigKind::Boolean(toggle) => {
                    Some(if toggle.current_value { "on" } else { "off" })
                }
                _ => None,
            })
            .unwrap_or("—");
        let budget = width.saturating_sub(left.width() + 2).max(primary_width);
        if model_ready {
            for field in [
                self.token_usage(),
                Line::from(self.usage.cost.as_deref().unwrap_or_default()),
                Line::from(vec!["Effort ".into(), effort.fg(palette.accent)]),
            ] {
                append_status_field(&mut right, field, budget);
            }
        }
        append_status_field(
            &mut right,
            Line::from(vec![
                "Approvals ".into(),
                self.approval_mode.label().fg(palette.accent),
            ]),
            budget,
        );

        let right_width = right.width();
        let left_width = width.saturating_sub(right_width);
        let gap = if right_width == 0 {
            0
        } else {
            left_width.saturating_sub(left.width()).clamp(1, 2)
        };
        let left_width = left_width.saturating_sub(gap);
        if let Some(title) = self.session_title.as_deref() {
            append_status_field(&mut left, Line::from(title), left_width);
        } else if let Some(workspace) = &self.workspace {
            let fits = append_status_field(
                &mut left,
                Line::from(workspace.to_string_lossy()),
                left_width,
            );
            if !fits && let Some(name) = workspace.file_name() {
                append_status_field(&mut left, Line::from(name.to_string_lossy()), left_width);
            }
        }
        append_status_field(&mut left, Line::from(self.destination.as_str()), left_width);

        let context = Rect::new(area.x, area.y, left_width as u16, area.height);
        let values = Rect::new(
            area.right() - right_width as u16,
            area.y,
            right_width as u16,
            area.height,
        );
        let style = Style::default().fg(palette.muted);
        frame.render_widget(Paragraph::new(left).style(style), context);
        frame.render_widget(Paragraph::new(right).style(style), values);
    }

    fn token_usage(&self) -> Line<'_> {
        self.usage
            .context
            .map(|(used, size)| format!("ctx {used}/{size}"))
            .or_else(|| {
                self.usage
                    .last_tokens
                    .map(|tokens| format!("{tokens} tokens"))
            })
            .map_or_else(Line::default, Line::from)
    }

    pub(super) fn draw_plan(&mut self, frame: &mut Frame, area: Rect, palette: &Palette) {
        self.plan_panel.area = area;
        self.plan_panel.resize_area = (area.width >= 2 && area.height > 0).then(|| {
            let hit_x = area.x.saturating_sub(1);
            let hit_width = area.x.saturating_sub(hit_x) + 1;
            Rect::new(hit_x, area.y, hit_width, area.height)
        });
        self.plan_panel.scroll_bar = None;
        let resizing = self.plan_panel.resize_hover
            || matches!(
                self.viewport.scroll_drag,
                Some(ScrollDrag::PlanResize { .. })
            );
        let active_count = self.plans.non_empty_count();
        let title = if active_count > 1 {
            format!(" Plan ({active_count}) ")
        } else {
            " Plan ".into()
        };
        let border_style = if resizing {
            Style::default().fg(palette.foreground).bold()
        } else {
            Style::default().fg(palette.accent)
        };
        let block = Block::bordered()
            .border_type(BorderType::Rounded)
            .border_style(border_style)
            .style(Style::default().bg(palette.panel))
            .title(title)
            .title_style(Style::default().fg(palette.accent).bold());
        let inner = block.inner(area);
        frame.render_widget(Clear, area);
        frame.render_widget(block, area);
        if inner.is_empty() {
            self.plan_panel.max_scroll = 0;
            return;
        }
        let show_hint = inner.height >= 3;
        let [summary, entries, hint] = Layout::vertical([
            Constraint::Length(1),
            Constraint::Min(0),
            Constraint::Length(u16::from(show_hint)),
        ])
        .areas(inner);

        let viewport = usize::from(entries.height);
        self.refresh_plan_cache(entries.width, entries.height, palette);
        self.plan_panel.sync_scroll(viewport);

        let Some(cache) = self.plan_panel.cache.as_ref() else {
            return;
        };
        frame.render_widget(
            Paragraph::new(cache.summary.as_str()).fg(palette.muted),
            summary,
        );

        let total = cache.rows.len();
        let needs_bar = cache.needs_bar;
        let text_area = if needs_bar {
            Rect::new(entries.x, entries.y, entries.width - 1, entries.height)
        } else {
            entries
        };
        let end = self.plan_panel.scroll.saturating_add(viewport).min(total);
        let visible: Vec<Line<'_>> = cache.rows[self.plan_panel.scroll..end]
            .iter()
            .map(borrow_line)
            .collect();
        frame.render_widget(Paragraph::new(visible), text_area);

        if needs_bar && total > viewport {
            let bar = Rect::new(text_area.right(), entries.y, 1, entries.height);
            // Include the right border column in the hit target so the thumb is easy to grab.
            let hit_width = area.right().saturating_sub(bar.x).clamp(1, 2);
            let highlighted = self.plan_panel.bar_hover
                || matches!(self.viewport.scroll_drag, Some(ScrollDrag::Plan(_)));
            self.plan_panel.scroll_bar = draw_scrollbar(
                frame,
                bar,
                hit_width,
                total,
                viewport,
                self.plan_panel.scroll,
                highlighted,
                palette,
            );
        }

        if show_hint {
            frame.render_widget(
                Paragraph::new("PgUp/PgDn scroll · /plan toggle").fg(palette.muted),
                hint,
            );
        }
    }

    fn refresh_plan_cache(&mut self, width: u16, height: u16, palette: &Palette) {
        let revision = self.plans.revision();
        let fresh = self.plan_panel.cache.as_ref().is_some_and(|cache| {
            cache.revision == revision
                && cache.width == width
                && cache.height == height
                && cache.is_light == palette.is_light
        });
        if fresh {
            return;
        }
        let viewport = usize::from(height);
        let (summary, mut rows, mut active_span) = if width > 0 {
            plan_rows(self.plans.active(), usize::from(width), palette)
        } else {
            (plan_summary(self.plans.active()), Vec::new(), None)
        };
        let needs_bar = rows.len() > viewport && width >= 3 && height > 0;
        if needs_bar {
            let (_, narrowed_rows, narrowed_active) =
                plan_rows(self.plans.active(), usize::from(width - 1), palette);
            rows = narrowed_rows;
            active_span = narrowed_active;
        }
        self.plan_panel.cache = Some(PlanRenderCache {
            revision,
            width,
            height,
            is_light: palette.is_light,
            needs_bar,
            summary,
            rows,
            active_span,
        });
    }

    pub(super) fn draw_sidebar(
        &self,
        frame: &mut Frame,
        area: ratatui::layout::Rect,
        palette: &Palette,
    ) {
        let heading = |text: &'static str| Line::from(text).fg(palette.accent).bold();
        let mut lines = vec![
            heading("Connection"),
            Line::from(self.destination.clone()).fg(palette.muted),
            Line::from(format!(
                "{} · io {}",
                self.status_label(),
                self.client_io.label()
            ))
            .fg(palette.muted),
        ];
        if let Some(provider) = &self.selected_provider {
            lines.push(
                Line::from(vec![
                    "Provider ".into(),
                    provider.id.as_str().fg(palette.accent),
                ])
                .fg(palette.muted),
            );
        }
        if let Some(workspace) = &self.workspace {
            lines.push(Line::from(workspace.to_string_lossy()).fg(palette.muted));
        }
        if let Some(session) = &self.session {
            lines.push(Line::from(session.clone()).fg(palette.muted));
        }
        if let Some(title) = &self.session_title {
            lines.push(Line::from(title.clone()).fg(palette.foreground));
        }
        if !self.model_change_pending
            && !self.provider_model_missing()
            && let Some(model) = self.options.iter().find_map(|option| match &option.kind {
                SessionConfigKind::Select(select)
                    if options::matches_category(option, &SessionConfigOptionCategory::Model) =>
                {
                    Some(select.current_value.clone())
                }
                _ => None,
            })
        {
            lines.push(Line::from(format!("model {model}")).fg(palette.muted));
        }
        if let Some(mode) = &self.mode {
            lines.push(Line::from(format!("mode {mode}")).fg(palette.muted));
        }
        lines.push(
            Line::from(format!("permissions {}", self.approval_mode.label())).fg(palette.muted),
        );
        if let Some((used, size)) = self.usage.context {
            lines.push(Line::from(format!("usage {used}/{size}")).fg(palette.muted));
        }
        if let Some(cost) = &self.usage.cost {
            lines.push(Line::from(format!("cost {cost}")).fg(palette.muted));
        }
        let pending_count = self.unconsumed_pending_count();
        if pending_count > 0 {
            lines.push(Line::from(""));
            lines.push(heading("Pending"));
            lines.push(Line::from(format!("{pending_count} waiting")).fg(palette.muted));
        }
        if !self.queue.is_empty() {
            lines.push(Line::from(""));
            lines.push(heading("Queue"));
            lines.push(Line::from(format!("{} waiting", self.queue.len())).fg(palette.muted));
        }
        if !self.skills.is_empty() {
            lines.push(Line::from(""));
            lines.push(heading("Skills"));
            lines.extend(
                self.skills
                    .iter()
                    .filter(|skill| skill.user_invocable)
                    .map(|skill| Line::from(format!("${}", skill.id)).fg(palette.muted)),
            );
        }
        if !self.child_sessions.is_empty() {
            lines.push(Line::from(""));
            lines.push(heading("Active Subagents"));
            for child in self.child_sessions.iter() {
                let state_color = match child.state_label() {
                    "running" => palette.accent,
                    "needs approval" => palette.warning,
                    "done" => palette.success,
                    "cancelled" | "failed" => palette.error,
                    _ => palette.muted,
                };
                lines.push(Line::from(vec![
                    child.title.as_str().fg(palette.foreground),
                    " · ".fg(palette.muted),
                    child.state_label().fg(state_color),
                ]));
            }
        }
        if !self.subagents.is_empty() {
            lines.push(Line::from(""));
            lines.push(heading("Subagents"));
            lines.extend(
                self.subagents
                    .iter()
                    .map(|agent| Line::from(format!("#{}", agent.id)).fg(palette.muted)),
            );
        }
        if !self.mcp_health.is_empty() {
            lines.push(Line::from(""));
            lines.push(heading("MCP"));
            for item in &self.mcp_health {
                lines.push(
                    Line::from(format!(
                        "{} · {} · {}",
                        item.name, item.transport, item.state
                    ))
                    .fg(palette.muted),
                );
                let detail = item.startup_failure.as_deref().unwrap_or(&item.detail);
                if !detail.is_empty() {
                    lines.push(Line::from(format!("  {detail}")).fg(palette.muted));
                }
            }
        }
        if !self.activity.is_empty() {
            lines.push(Line::from(""));
            lines.push(heading("Activity"));
            lines.extend(self.activity.iter().cloned().map(Line::from));
        }
        let block = Block::default()
            .borders(Borders::LEFT)
            .border_style(Style::default().fg(palette.border))
            .style(Style::default().bg(palette.panel))
            .title(" Panel ")
            .title_style(Style::default().fg(palette.accent));
        frame.render_widget(
            Paragraph::new(lines)
                .block(block)
                .wrap(Wrap { trim: false }),
            area,
        );
    }
}

fn borrow_line<'a>(line: &'a Line<'static>) -> Line<'a> {
    let spans: Vec<Span<'a>> = line
        .spans
        .iter()
        .map(|span| Span::styled(span.content.as_ref(), span.style))
        .collect();
    Line::from(spans).style(line.style)
}

fn own_line(line: Line<'_>) -> Line<'static> {
    let spans: Vec<Span<'static>> = line
        .spans
        .into_iter()
        .map(|span| Span::styled(span.content.into_owned(), span.style))
        .collect();
    Line::from(spans).style(line.style)
}

fn plan_summary(plan: Option<(&str, &PlanContent)>) -> String {
    match plan {
        None => "No plan yet.".into(),
        Some((_, PlanContent::Items(items))) => {
            let done = items
                .iter()
                .filter(|item| item.status == PlanEntryStatus::Completed)
                .count();
            format!("{done} of {} done", items.len())
        }
        Some((id, PlanContent::Markdown { path, .. })) => path.as_deref().map_or_else(
            || id.chars().filter(|ch| !ch.is_control()).collect(),
            str::to_owned,
        ),
    }
}

fn push_wrapped<'a>(
    rows: &mut Vec<Line<'static>>,
    text: &'a str,
    width: usize,
    empty: impl FnOnce() -> Line<'static>,
    mut render: impl FnMut(&'a str) -> Line<'a>,
) {
    let wrapped = wrap(text, width);
    if wrapped.is_empty() {
        rows.push(empty());
    } else {
        for range in wrapped {
            rows.push(own_line(render(&text[range])));
        }
    }
}

fn plan_rows(
    plan: Option<(&str, &PlanContent)>,
    width: usize,
    palette: &Palette,
) -> (String, Vec<Line<'static>>, Option<(usize, usize)>) {
    let width = width.max(1);
    let summary = plan_summary(plan);
    match plan {
        None => (summary, Vec::new(), None),
        Some((_, PlanContent::Items(items))) => {
            let prefix_width = 2;
            let text_width = width.saturating_sub(prefix_width).max(1);
            let mut rows = Vec::with_capacity(items.len());
            let mut active_span = None;
            for item in items {
                let start_row = rows.len();
                let (marker, style) = match item.status {
                    PlanEntryStatus::Completed => ("●", Style::default().fg(palette.muted)),
                    PlanEntryStatus::InProgress => ("◐", Style::default().bold()),
                    _ => ("○", Style::default().fg(palette.foreground)),
                };
                let wrapped = wrap(&item.content, text_width);
                if wrapped.is_empty() {
                    let mut line = Line::from(vec![marker.fg(palette.muted), " ".into()]);
                    if item.priority == PlanEntryPriority::High {
                        line.push_span("high".fg(palette.warning).bold());
                    }
                    rows.push(line);
                } else {
                    let last = wrapped.len() - 1;
                    for (idx, range) in wrapped.into_iter().enumerate() {
                        let chunk = &item.content[range];
                        let mut spans = if idx == 0 {
                            vec![
                                marker.fg(palette.muted),
                                " ".into(),
                                Span::styled(chunk.to_owned(), style),
                            ]
                        } else {
                            vec!["  ".into(), Span::styled(chunk.to_owned(), style)]
                        };
                        if idx == last && item.priority == PlanEntryPriority::High {
                            let badge = "  high";
                            let used = prefix_width + chunk.width();
                            if used + badge.width() <= width {
                                spans.push(badge.fg(palette.warning).bold());
                                rows.push(Line::from(spans));
                            } else {
                                rows.push(Line::from(spans));
                                rows.push(Line::from(vec![
                                    "  ".into(),
                                    "high".fg(palette.warning).bold(),
                                ]));
                            }
                        } else {
                            rows.push(Line::from(spans));
                        }
                    }
                }
                if item.status == PlanEntryStatus::InProgress && active_span.is_none() {
                    active_span = Some((start_row, rows.len()));
                }
            }
            (summary, rows, active_span)
        }
        Some((_, PlanContent::Markdown { content, .. })) => {
            let mut in_code_fence = false;
            let mut rows = Vec::new();
            for raw in content.lines() {
                if raw.trim_start().starts_with("```") {
                    in_code_fence = !in_code_fence;
                    push_wrapped(&mut rows, raw, width, Line::default, |chunk| {
                        Line::from(chunk.fg(palette.muted))
                    });
                } else if in_code_fence {
                    push_wrapped(
                        &mut rows,
                        raw,
                        width,
                        || Line::from("").bg(palette.surface),
                        |chunk| Line::from(chunk.fg(palette.foreground)).bg(palette.surface),
                    );
                } else if let Some(heading) = markdown_heading(raw) {
                    push_wrapped(&mut rows, heading, width, Line::default, |chunk| {
                        Line::from(chunk.fg(palette.accent).bold())
                    });
                } else {
                    push_wrapped(&mut rows, raw, width, Line::default, |chunk| {
                        Line::from(inline_markdown(chunk))
                    });
                }
            }
            (summary, rows, None)
        }
    }
}

fn draw_two_line_rows(
    frame: &mut Frame,
    area: Rect,
    rows: &[Row],
    selected: usize,
    palette: &Palette,
) {
    if rows.is_empty() {
        return;
    }
    let selected = selected.min(rows.len() - 1);
    let items = rows.iter().enumerate().map(|(index, row)| {
        let focused = index == selected;
        let marker = if focused { "› " } else { "  " };
        let title_style = if focused {
            Style::default().fg(palette.accent).bold()
        } else {
            Style::default().fg(palette.foreground)
        };
        let mut title_spans = vec![
            Span::styled(marker, title_style),
            Span::styled(row.label.as_str(), title_style),
        ];
        if row.active {
            title_spans.push(Span::styled(
                "  ✓ current",
                Style::default().fg(palette.success),
            ));
        }
        let title = Line::from(title_spans);
        let detail = Line::from(format!("  {}", row.detail.trim())).fg(palette.muted);
        ListItem::new(Text::from(vec![title, detail]))
    });
    let list = List::new(items).highlight_style(Style::default().bg(palette.panel));
    let mut state = ListState::default().with_selected(Some(selected));
    frame.render_stateful_widget(list, area, &mut state);
}

fn append_status_field<'a>(line: &mut Line<'a>, field: Line<'a>, limit: usize) -> bool {
    let width = field.width();
    let separator_width = if line.spans.is_empty() { 0 } else { 3 };
    if width == 0 || line.width() + separator_width + width > limit {
        return false;
    }
    if separator_width > 0 {
        line.push_span(" · ");
    }
    line.spans.extend(field.spans);
    true
}
