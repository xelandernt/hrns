mod busy;
mod overlays;
mod panels;

use std::ops::Range;

use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Margin, Position, Rect};
use ratatui::style::{Style, Stylize};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{Block, BorderType, Borders, Paragraph, Wrap};
use unicode_width::UnicodeWidthStr;

use super::{
    App, MCP_CONSENT_CHOICES, ScrollBar, ScrollDrag, SuggestionKind, command_spans,
    is_local_command, queued_tail_offset, slash_command,
};
use crate::theme::Palette;
use crate::transcript::{wrap, wrap_up_to};
pub(in crate::app) use overlays::approval_preview_lines;
#[cfg(not(target_family = "wasm"))]
pub(crate) use overlays::draw_choice_list;
pub(crate) use overlays::draw_modal_frame;
use overlays::{
    draw_approval, draw_mcp_consent, draw_modal_elicitation, elicitation_body, question_hint,
};

const PROMPT_MARKER_WIDTH: u16 = 2;
const TRANSCRIPT_AND_STATUS_ROWS: u16 = 2;

impl App {
    pub fn draw(&mut self, frame: &mut Frame, animation_tick: u128) -> Option<Position> {
        let palette = self.palette();
        let area = frame.area();
        frame.render_widget(
            Block::default().style(
                Style::default()
                    .fg(palette.foreground)
                    .bg(palette.background),
            ),
            area,
        );
        let credential_input = self.owns_credential_input();
        if let Some(picker) = &self.picker
            && picker.is_agents()
            && !credential_input
        {
            self.viewport.clear_geometry();
            self.plan_panel.clear_geometry();
            #[cfg(not(target_family = "wasm"))]
            {
                self.transcript_pointer = Default::default();
            }
            return self.draw_agents(frame, area, picker, &palette);
        }
        let consent_active = !credential_input && !self.mcp_consent.is_empty();
        let modal_elicitation =
            !credential_input && !consent_active && self.has_modal_elicitation();
        let docked_elicitation =
            !credential_input && !consent_active && self.has_docked_elicitation();
        let approval_active = !credential_input
            && !self.approvals.is_empty()
            && !consent_active
            && self.elicitations.is_empty();
        let script_approval = approval_active
            && self
                .approvals
                .front()
                .is_some_and(|pending| pending.request.script.is_some());
        let gutter = Margin::new(if area.width >= 80 { 2 } else { 1 }, 0);
        let in_subagent_view = self.child_sessions.active_view_id().is_some();

        let [body, status] =
            Layout::vertical([Constraint::Min(1), Constraint::Length(1)]).areas(area);
        let docked_sidebar_width = if !in_subagent_view
            && !script_approval
            && (self.preferences.sidebar || self.plan_panel.open)
            && area.width >= 96
        {
            self.preferences.sidebar_width(area.width)
        } else {
            0
        };
        let [main_area, mut sidebar] =
            Layout::horizontal([Constraint::Min(0), Constraint::Length(docked_sidebar_width)])
                .areas(body);
        let floating_plan =
            !in_subagent_view && !script_approval && self.plan_panel.open && sidebar.width == 0;
        if floating_plan {
            let width = if self.preferences.sidebar_width > 0 {
                self.preferences.sidebar_width(main_area.width)
            } else {
                (main_area.width / 2).max(36).min(main_area.width)
            };
            sidebar = Rect::new(
                main_area.right() - width,
                main_area.y,
                width.saturating_sub(gutter.horizontal),
                main_area.height,
            );
        } else if sidebar.width > 0 {
            // Pull the docked panel's right edge in to match the status bar's gutter.
            sidebar.width = sidebar.width.saturating_sub(gutter.horizontal);
        }

        let prompt_height = if approval_active || consent_active || in_subagent_view {
            0
        } else if area.height >= 12 {
            6
        } else {
            area.height / 2
        };
        let main_inner_width = main_area.inner(gutter).width;
        let mcp_details = self
            .mcp_consent
            .front()
            .map(|pending| format!("{} · {}", pending.transport, pending.target));
        let mcp_height = mcp_details.as_ref().map_or(0, |details| {
            let width = usize::from(main_inner_width.saturating_sub(4).max(1));
            let available = usize::from(area.height.saturating_sub(TRANSCRIPT_AND_STATUS_ROWS));
            (2 + MCP_CONSENT_CHOICES.len() + wrap(details, width).len()).min(available) as u16
        });
        let approval_height = self
            .approvals
            .front_mut()
            .filter(|_| approval_active)
            .map_or(0, |pending| {
                let available = area.height.saturating_sub(TRANSCRIPT_AND_STATUS_ROWS);
                if script_approval {
                    // Give script and tool details most of the terminal during review.
                    return available.saturating_sub(u16::from(available >= 20) * 4);
                }
                let width = usize::from(main_inner_width.saturating_sub(4).max(1));
                let details = pending.preview_lines(width, &palette).len();
                let options = pending.request.options.len().min(9);
                (3 + details.min(8) + options).min(usize::from(available)) as u16
            });
        let follow_height = u16::from(!self.transcript.following());
        let question_limit = area
            .height
            .saturating_sub(prompt_height + TRANSCRIPT_AND_STATUS_ROWS + follow_height)
            .min(18);
        let question = self
            .elicitations
            .front()
            .filter(|_| docked_elicitation)
            .map(|pending| {
                elicitation_body(
                    pending,
                    question_limit.saturating_sub(2),
                    main_inner_width.saturating_sub(4),
                    Wrap { trim: true },
                    &palette,
                )
            });
        let elicitation_height = question.as_ref().map_or(0, |body| {
            body.height().saturating_add(2).min(question_limit)
        });
        let completion_height = self
            .completion
            .as_ref()
            .filter(|_| !approval_active && !consent_active)
            .map_or(0, |completion| {
                let available = area.height.saturating_sub(
                    mcp_height
                        + elicitation_height
                        + follow_height
                        + prompt_height
                        + TRANSCRIPT_AND_STATUS_ROWS,
                );
                let minimum = usize::from(completion.file.is_some());
                (completion.items.len().clamp(minimum, 6) as u16).min(available)
            });
        let reserved_height = [
            mcp_height,
            approval_height,
            elicitation_height,
            completion_height,
            follow_height,
            prompt_height,
            TRANSCRIPT_AND_STATUS_ROWS,
        ]
        .into_iter()
        .fold(0, u16::saturating_add);
        let queue_height = area
            .height
            .saturating_sub(reserved_height)
            .min((area.height / 4).clamp(2, 9));
        let queue_lines = self.pending_and_queued_lines(main_inner_width, queue_height, &palette);
        let [
            transcript,
            mcp,
            approval,
            elicitation,
            queue,
            suggestions,
            follow,
            composer,
        ] = Layout::vertical([
            Constraint::Min(1),
            Constraint::Length(mcp_height),
            Constraint::Length(approval_height),
            Constraint::Length(elicitation_height),
            Constraint::Length(queue_lines.len() as u16),
            Constraint::Length(completion_height),
            Constraint::Length(follow_height),
            Constraint::Length(prompt_height),
        ])
        .areas(main_area);
        if !queue_lines.is_empty() {
            frame.render_widget(Text::from(queue_lines), queue.inner(gutter));
        }

        let composer = composer.inner(gutter);
        let framed_composer =
            composer.width >= 6 && (composer.height >= 3 || (approval_active && area.height >= 6));

        if in_subagent_view {
            self.plan_panel.clear_geometry();
            if matches!(
                self.viewport.scroll_drag,
                Some(ScrollDrag::Plan(_) | ScrollDrag::PlanResize { .. })
            ) {
                self.viewport.scroll_drag = None;
            }
            self.draw_subagent_view(frame, transcript, &palette, animation_tick);
        } else {
            let mut transcript = transcript.inner(gutter);
            if composer.width > PROMPT_MARKER_WIDTH {
                let inset =
                    (PROMPT_MARKER_WIDTH + u16::from(framed_composer)).min(transcript.width);
                transcript.x += inset;
                transcript.width -= inset;
            }
            if transcript.width >= 4 {
                // Reserve the column the composer's right border sits in for the scrollbar.
                transcript.width -= 1;
            }
            self.viewport.area = transcript;
            if floating_plan && sidebar.width > 0 {
                self.viewport.area.width = self
                    .viewport
                    .area
                    .width
                    .min(sidebar.x.saturating_sub(transcript.x));
            }
            let visible = self.transcript.visible(
                transcript.width,
                transcript.height,
                &palette,
                animation_tick,
                is_local_command,
            );
            #[cfg(not(target_family = "wasm"))]
            {
                if credential_input
                    || self.picker.is_some()
                    || self.providers.is_some()
                    || self.btw.is_some()
                    || modal_elicitation
                {
                    self.transcript_pointer = Default::default();
                } else {
                    self.transcript_pointer.set_view(
                        self.viewport.area,
                        self.session.as_deref(),
                        &visible,
                    );
                }
            }
            frame.render_widget(
                Text::from(visible.lines).style(
                    Style::default()
                        .fg(palette.foreground)
                        .bg(palette.background),
                ),
                transcript,
            );
            #[cfg(not(target_family = "wasm"))]
            self.transcript_pointer.paint(frame);
            if transcript.x > area.x {
                for (row, color) in visible.notice_borders {
                    frame.buffer_mut().set_string(
                        transcript.x - 1,
                        transcript.y + row,
                        "│",
                        Style::default().fg(color),
                    );
                }
            }
            self.viewport.scroll_bar = None;
            let total = self.transcript.total();
            let viewport = self.transcript.viewport_height();
            if total > viewport
                && transcript.width > 0
                && transcript.height > 0
                && (!floating_plan || sidebar.width == 0 || transcript.right() < sidebar.x)
            {
                let bar = Rect::new(transcript.right(), transcript.y, 1, transcript.height);
                // The gutter beside the bar joins its hit area, so the thumb is easier to catch.
                let mut hit_width = gutter.horizontal + 1;
                if sidebar.width > 0 {
                    hit_width = hit_width.min(sidebar.x.saturating_sub(bar.x));
                }
                let highlighted = self.viewport.bar_hover
                    || matches!(self.viewport.scroll_drag, Some(ScrollDrag::Transcript(_)));
                self.viewport.scroll_bar = draw_scrollbar(
                    frame,
                    bar,
                    hit_width.max(1),
                    total,
                    viewport,
                    self.transcript.top(),
                    highlighted,
                    &palette,
                );
            }
        }

        if let (Some(pending), Some(details)) = (self.mcp_consent.front(), mcp_details.as_deref()) {
            draw_mcp_consent(frame, mcp.inner(gutter), pending, details, &palette);
        }
        if approval_active && let Some(pending) = self.approvals.front_mut() {
            draw_approval(frame, approval.inner(gutter), pending, &palette);
        }
        if let Some(body) = question {
            let mut block = Block::bordered()
                .border_type(BorderType::Rounded)
                .border_style(Style::default().fg(palette.accent))
                .style(Style::default().bg(palette.surface))
                .padding(ratatui::widgets::Padding::horizontal(1));
            if let Some(pending) = self.elicitations.front() {
                let kind_title = match pending.state {
                    crate::elicitation::ElicitationState::Url(_) => " Open URL ",
                    crate::elicitation::ElicitationState::Form(_) => " Question ",
                };
                let title = match pending.session_label.as_deref() {
                    Some(label) => format!("{}· [{label}] ", kind_title.trim_end()),
                    None => kind_title.to_owned(),
                };
                block = block
                    .title(title)
                    .title_style(Style::default().fg(palette.accent).bold());
            }
            let area = elicitation.inner(gutter);
            let body_height = block.inner(area).height;
            frame.render_widget(body.into_paragraph(body_height, false).block(block), area);
        }

        if let Some(completion) = &self.completion {
            let rows = if let Some(status) = completion.file.as_ref().and_then(|file| file.status) {
                vec![Line::from(format!("  {status}")).fg(palette.muted)]
            } else {
                let visible = usize::from(suggestions.height);
                // Pad labels to the widest one so descriptions share a column.
                let label_width = completion
                    .items
                    .iter()
                    .map(|suggestion| suggestion.insert.trim_end().width())
                    .max()
                    .unwrap_or_default();
                completion
                    .items
                    .iter()
                    .enumerate()
                    .skip(
                        completion
                            .selected
                            .saturating_sub(visible.saturating_sub(1)),
                    )
                    .take(visible)
                    .map(|(index, suggestion)| {
                        let selected = index == completion.selected;
                        if completion.file.is_some() {
                            let marker = if selected { "›" } else { " " };
                            let row = format!(" {marker} {}", suggestion.insert);
                            return if selected {
                                Line::from(row).fg(palette.file_reference).bold()
                            } else {
                                Line::from(row).fg(palette.muted)
                            };
                        }
                        let label = suggestion.insert.trim_end();
                        let padding = label_width.saturating_sub(label.width());
                        let is_agent = suggestion.kind == SuggestionKind::AgentCommand;
                        let selected_color = match suggestion.kind {
                            SuggestionKind::File => palette.file_reference,
                            SuggestionKind::Skill => palette.skill_reference,
                            SuggestionKind::SubAgent => palette.subagent_reference,
                            SuggestionKind::AgentCommand => palette.agent_command,
                            SuggestionKind::LocalCommand => palette.accent,
                        };
                        let label_style = if selected {
                            Style::default().fg(selected_color).bold()
                        } else if is_agent {
                            Style::default().fg(palette.agent_command)
                        } else {
                            Style::default().fg(palette.muted)
                        };
                        let desc_style = if selected {
                            Style::default().fg(selected_color).bold()
                        } else {
                            Style::default().fg(palette.muted)
                        };
                        let mut spans = vec![
                            Span::raw(" "),
                            Span::styled(label, label_style),
                            Span::raw(" ".repeat(padding)),
                        ];
                        if is_agent {
                            spans.push(" [agent]".fg(palette.agent_command));
                        }
                        spans.push("  ".into());
                        spans.push(Span::styled(suggestion.description.as_str(), desc_style));
                        Line::from(spans)
                    })
                    .collect()
            };
            frame.render_widget(Paragraph::new(rows), suggestions.inner(gutter));
        }

        self.viewport.follow_area = None;
        if !self.transcript.following() && follow.height > 0 {
            self.draw_follow_control(frame, follow.inner(gutter), &palette);
        }

        let prompt_active = !in_subagent_view
            && self.mcp_consent.is_empty()
            && self.approvals.is_empty()
            && self.elicitations.is_empty()
            && self.providers.is_none()
            && self.picker.is_none()
            && self.btw.is_none();
        let shell_mode = self.draft.is_shell();
        let border = if prompt_active && shell_mode {
            palette.warning
        } else if prompt_active {
            palette.accent
        } else {
            palette.border
        };
        let mut block = Block::default().style(Style::default().bg(palette.surface));
        if framed_composer {
            block = block
                .borders(Borders::ALL)
                .border_type(BorderType::Rounded)
                .border_style(Style::default().fg(border));
        }
        let input = block.inner(composer);
        frame.render_widget(block, composer);
        let mut cursor = None;
        if input.width > PROMPT_MARKER_WIDTH && input.height > 0 {
            let [prompt, input] =
                Layout::horizontal([Constraint::Length(PROMPT_MARKER_WIDTH), Constraint::Min(1)])
                    .areas(input);
            frame.render_widget(
                Paragraph::new(if shell_mode { "!" } else { "›" })
                    .fg(border)
                    .bold(),
                prompt,
            );
            let (rows, (row, column)) = self.draft.display(input.width);
            let scroll = row.saturating_sub(input.height - 1);
            let text = if self.draft.text().is_empty() {
                Text::from(if shell_mode {
                    "Run a shell command…"
                } else {
                    "Send a message…"
                })
                .fg(palette.muted)
            } else {
                self.composer_text(rows, &palette)
            };
            frame.render_widget(Paragraph::new(text).scroll((scroll, 0)), input);
            if prompt_active {
                cursor = Some(Position::new(input.x + column, input.y + row - scroll));
            }
        }
        let status_hint = if self.mcp_consent.front().is_some() {
            "↑/↓ move · Enter choose · Esc deny"
        } else if docked_elicitation && let Some(pending) = self.elicitations.front() {
            question_hint(&pending.state)
        } else if self.approvals.front().is_some() {
            ""
        } else if prompt_active
            && let Some(completion) = self.completion.as_ref().filter(|item| item.file.is_some())
        {
            if completion.items.is_empty() {
                "Esc close file search"
            } else {
                "↑/↓ select · Tab/Enter insert path · Esc close"
            }
        } else if prompt_active && self.draft.is_shell() {
            if self.completion.is_some() {
                "Shell mode · Tab complete · Enter run"
            } else if self.draft.text().is_empty() {
                "Shell mode · Esc exit"
            } else {
                "Shell mode · Enter run"
            }
        } else if self.shell.stoppable() {
            "Esc stop · Ctrl+B background"
        } else if self.transcript.output_pending() {
            "New output ↓ · Ctrl+End"
        } else if self.status == "Disconnected" {
            "Ctrl-R reconnect · Ctrl-B panel"
        } else if self.has_unknown_command(self.draft.text()) {
            if self.completion.is_some() {
                "Tab complete · /help commands"
            } else {
                "Unknown command · /help commands"
            }
        } else if let Some(message) = self.prompt_setup_message() {
            message
        } else if let Some(hint) =
            slash_command(&self.draft.text()[queued_tail_offset(self.draft.text())..])
                .filter(|command| !is_local_command(command))
                .and_then(|command| self.agent_command(command))
                .and_then(|command| command.input_hint.as_deref())
                .filter(|hint| !hint.is_empty())
        {
            hint
        } else if slash_command(self.draft.text()) == Some("/queue") {
            "Enter queue message or command"
        } else {
            ""
        };
        let hint_color = if prompt_active && self.transcript.output_pending() {
            palette.accent
        } else {
            palette.muted
        };
        let command_status =
            if prompt_active && self.draft.text().is_empty() && self.status != "Disconnected" {
                self.command_status.as_deref()
            } else {
                None
            };
        self.draw_status(
            frame,
            status.inner(gutter),
            status_hint.fg(hint_color),
            command_status,
            &palette,
            animation_tick,
        );
        if !in_subagent_view && sidebar.width > 0 {
            if self.plan_panel.open {
                let plan_area = if floating_plan {
                    Rect::new(sidebar.x, transcript.y, sidebar.width, transcript.height)
                } else {
                    sidebar
                };
                self.plan_panel.frame_width = area.width;
                self.draw_plan(frame, plan_area, &palette);
            } else {
                self.plan_panel.clear_geometry();
                self.draw_sidebar(frame, sidebar, &palette);
            }
        } else {
            self.plan_panel.clear_geometry();
        }
        let awaiting_input = !self.approvals.is_empty()
            || !self.elicitations.is_empty()
            || !self.mcp_consent.is_empty();
        if modal_elicitation && let Some(pending) = self.elicitations.front() {
            draw_modal_elicitation(frame, area, pending, &palette);
        }
        if (credential_input || !awaiting_input)
            && let Some(popup) = &self.providers
        {
            popup.draw(frame, area, self.selected_provider.as_ref(), &palette);
        }
        if !credential_input
            && !awaiting_input
            && let Some(picker) = &self.picker
        {
            self.draw_picker(frame, area, picker, &palette);
        }
        if !awaiting_input
            && self.providers.is_none()
            && self.picker.is_none()
            && self.btw.is_some()
        {
            self.draw_btw(frame, area, &palette, animation_tick);
        }
        cursor
    }

    fn composer_text(&self, rows: Vec<Range<usize>>, palette: &Palette) -> Text<'_> {
        let draft = self.draft.text();
        if self.draft.is_shell() {
            return rows.into_iter().map(|row| Line::raw(&draft[row])).collect();
        }
        let mut highlights = Vec::new();
        for span in command_spans(draft) {
            let command = &draft[span.clone()];
            if !self.is_command(command) {
                break;
            }
            let color = if is_local_command(command) {
                palette.accent
            } else {
                palette.agent_command
            };
            highlights.push((span, color));
        }
        #[cfg(not(target_family = "wasm"))]
        highlights.extend(
            self.file_search
                .highlights
                .iter()
                .cloned()
                .map(|range| (range, palette.file_reference)),
        );
        highlights.extend(
            crate::skills::mention_ranges(draft, &self.skills)
                .map(|range| (range, palette.skill_reference)),
        );
        highlights.extend(
            crate::subagents::mention_ranges(draft, &self.subagents)
                .map(|range| (range, palette.subagent_reference)),
        );
        highlights.sort_unstable_by_key(|(range, _)| range.start);

        let lines: Vec<_> = rows
            .into_iter()
            .map(|row| {
                let mut line = Line::default();
                let mut offset = row.start;
                let first = highlights.partition_point(|(range, _)| range.end <= offset);
                for (range, color) in highlights[first..]
                    .iter()
                    .take_while(|(range, _)| range.start < row.end)
                {
                    let start = range.start.max(row.start);
                    let end = range.end.min(row.end);
                    if start > offset {
                        line.push_span(Span::raw(&draft[offset..start]));
                    }
                    line.push_span(Span::raw(&draft[start..end]).fg(*color));
                    offset = end;
                }
                if offset < row.end {
                    line.push_span(Span::raw(&draft[offset..row.end]));
                }
                line
            })
            .collect();
        Text::from(lines)
    }

    fn pending_and_queued_lines(
        &self,
        width: u16,
        height: u16,
        palette: &Palette,
    ) -> Vec<Line<'_>> {
        if width < 8
            || height < 2
            || (self.queue.is_empty() && self.unconsumed_pending_count() == 0)
        {
            return Vec::new();
        }
        let pending_texts: Vec<&str> = self
            .pending_prompts
            .iter()
            .filter(|item| item.echoed_message_id.is_none())
            .map(super::PendingPrompt::text)
            .collect();
        let queued_texts: Vec<&str> = self.queue.iter().map(super::QueuedEntry::text).collect();
        let has_pending = !pending_texts.is_empty();
        let has_queued = !queued_texts.is_empty();
        let total_height = usize::from(height);
        let mut lines = Vec::new();
        if has_pending {
            // Reserve at least 2 rows for Queued if both sections are visible and room permits.
            let reserve_for_queued = if has_queued && total_height >= 4 {
                2
            } else {
                0
            };
            let pending_budget = total_height.saturating_sub(reserve_for_queued);
            let mut heading = Line::from("Pending".fg(palette.warning).bold());
            heading.spans.push(" · Esc cancel".fg(palette.muted));
            render_prompt_strip_section(
                &mut lines,
                heading,
                &pending_texts,
                width,
                pending_budget,
                palette.warning,
                palette,
            );
        }
        if has_queued {
            let remaining = total_height.saturating_sub(lines.len());
            if remaining >= 2 {
                let mut heading = Line::from("Queued".fg(palette.accent).bold());
                if self.draft.text().is_empty() {
                    heading.spans.push(" · Shift+← edit".fg(palette.muted));
                }
                render_prompt_strip_section(
                    &mut lines,
                    heading,
                    &queued_texts,
                    width,
                    remaining,
                    palette.accent,
                    palette,
                );
            }
        }
        lines
    }

    /// A centred, clickable label that returns the transcript to the tail, hidden while it follows.
    fn draw_follow_control(&mut self, frame: &mut Frame, area: Rect, palette: &Palette) {
        let busy = self.turns > 0 || self.remote_busy() || self.shell.stoppable();
        let pending = self.transcript.output_pending();
        let labels: &[&str] = match (pending, busy) {
            (true, false) => &[
                "New activity · ↓ Back to bottom · esc",
                "New activity · ↓ Back to bottom",
                "↓ Back to bottom · esc",
                "↓ Back to bottom",
                "↓ Bottom",
                "↓",
            ],
            (true, true) => &[
                "New activity · ↓ Back to bottom",
                "New activity · ↓ Bottom",
                "↓ Back to bottom",
                "↓ Bottom",
                "↓",
            ],
            (false, false) => &[
                "↓ Back to bottom · esc",
                "↓ Back to bottom",
                "↓ Bottom",
                "↓",
            ],
            (false, true) => &["↓ Back to bottom", "↓ Bottom", "↓"],
        };
        let Some(label) = labels
            .iter()
            .copied()
            .find(|label| label.chars().count() <= usize::from(area.width))
        else {
            return;
        };
        let width = u16::try_from(label.chars().count()).unwrap_or(area.width);
        let target = Rect::new(area.x + (area.width - width) / 2, area.y, width, 1);
        let style = if self.viewport.follow_hover || self.viewport.follow_pressed {
            Style::default().fg(palette.accent).bold().reversed()
        } else {
            Style::default().fg(palette.muted)
        };
        frame.render_widget(Paragraph::new(label).style(style), target);
        let left = target.x.saturating_sub(1).max(area.x);
        let right = target.right().saturating_add(1).min(area.right());
        self.viewport.follow_area = Some(Rect::new(left, target.y, right.saturating_sub(left), 1));
    }
}

fn render_prompt_strip_section<'a>(
    out: &mut Vec<Line<'a>>,
    heading: Line<'a>,
    items: &[&'a str],
    width: u16,
    budget: usize,
    marker_color: ratatui::style::Color,
    palette: &Palette,
) {
    if items.is_empty() || budget < 2 {
        return;
    }
    let start = out.len();
    out.push(heading);
    for (index, text) in items.iter().enumerate() {
        let used = out.len() - start;
        let remaining = budget.saturating_sub(used);
        if remaining == 0 {
            break;
        }
        let more = items.len() - index - 1;
        if remaining == 1 && more > 0 {
            out.push(Line::from(format!("+{} more", more + 1)).fg(palette.muted));
            break;
        }
        let limit = (remaining - usize::from(more > 0)).min(3);
        // Leave room for the bullet and for an ellipsis on a truncated last row.
        let rows = wrap_up_to(text, usize::from(width) - 3, limit + 1);
        let truncated = rows.len() > limit;
        for (row, range) in rows.into_iter().take(limit).enumerate() {
            let marker = if row == 0 { "• " } else { "  " };
            let mut line = Line::from(vec![marker.fg(marker_color), Span::raw(&text[range])])
                .fg(palette.muted);
            if truncated && row + 1 == limit {
                line.spans.push(Span::raw("…"));
            }
            out.push(line);
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn draw_scrollbar(
    frame: &mut Frame,
    bar: Rect,
    hit_width: u16,
    total: usize,
    viewport: usize,
    top: usize,
    highlighted: bool,
    palette: &Palette,
) -> Option<ScrollBar> {
    if total <= viewport || bar.width == 0 || bar.height == 0 {
        return None;
    }
    let track = bar.height;
    let thumb = (viewport * usize::from(track))
        .div_ceil(total)
        .clamp(1, usize::from(track)) as u16;
    let max_top = total - viewport;
    let travel = track.saturating_sub(thumb);
    let start = if travel == 0 {
        0
    } else {
        u16::try_from((top * usize::from(travel) + max_top / 2) / max_top)
            .unwrap_or(travel)
            .min(travel)
    };
    let thumb_color = if highlighted {
        palette.foreground
    } else {
        palette.muted
    };
    let lines = (0..track)
        .map(|row| {
            let on_thumb = row >= start && row < start + thumb;
            let (symbol, color) = if on_thumb {
                ("█", thumb_color)
            } else {
                ("│", palette.border)
            };
            Line::from(symbol).fg(color)
        })
        .collect::<Vec<_>>();
    frame.render_widget(Paragraph::new(lines), bar);
    Some(ScrollBar {
        area: Rect::new(bar.x, bar.y, hit_width.max(1), track),
        thumb,
        max_top,
    })
}
