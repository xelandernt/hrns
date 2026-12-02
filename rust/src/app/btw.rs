use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Style, Stylize};
use ratatui::text::{Line, Text};
use ratatui::widgets::{Block, BorderType, Clear, Paragraph};

use crate::acp::{Action, NoticeEvent};
use crate::theme::Palette;
use crate::transcript::{Role, Transcript, wrap};

use super::{App, CopyOutcome, CopyTarget, Key, LocalEffect};

const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

pub(super) struct BtwModal {
    pub(super) request_id: u64,
    pub(super) question: String,
    pub(super) answer: String,
    pub(super) has_output: bool,
    pub(super) transcript: Transcript,
    pub(super) streaming: bool,
    pub(super) error: Option<String>,
    pub(super) cost: Option<String>,
    pub(super) copy_result: Option<Result<CopyOutcome, String>>,
    pub(super) area: Rect,
}

impl BtwModal {
    fn new(request_id: u64, question: String) -> Self {
        Self {
            request_id,
            question,
            answer: String::new(),
            has_output: false,
            transcript: Transcript::headless(),
            streaming: true,
            error: None,
            cost: None,
            copy_result: None,
            area: Rect::default(),
        }
    }

    fn append_chunk(&mut self, text: String) {
        self.answer.push_str(&text);
        self.has_output = true;
        self.transcript.append(Role::Agent, text);
    }

    fn push_notice(&mut self, notice: NoticeEvent) {
        self.has_output = true;
        self.transcript.push_notice(notice);
    }

    fn finish(&mut self, cancelled: bool) {
        self.streaming = false;
        if cancelled && !self.has_output && self.error.is_none() {
            self.error = Some("Cancelled".into());
        }
    }

    pub(super) fn fail(&mut self, message: String) {
        self.streaming = false;
        self.error = Some(message);
    }

    fn draw(&mut self, frame: &mut Frame, area: Rect, palette: &Palette, animation_tick: u128) {
        let width = area.width.saturating_sub(4).min(96);
        let height = area
            .height
            .saturating_sub(4)
            .min((area.height * 3) / 4)
            .max(8)
            .min(area.height);
        let popup = Rect::new(
            area.x + area.width.saturating_sub(width) / 2,
            area.y + area.height.saturating_sub(height) / 2,
            width,
            height,
        );
        self.area = popup;

        let border_color = if self.error.is_some() {
            palette.error
        } else {
            palette.accent
        };
        let title = if self.streaming {
            let spinner = SPINNER[(animation_tick % SPINNER.len() as u128) as usize];
            format!(" /btw {spinner} ")
        } else {
            " /btw ".into()
        };
        let mut block = Block::bordered()
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(border_color))
            .style(Style::default().fg(palette.foreground).bg(palette.surface))
            .title(title)
            .title_style(Style::default().fg(border_color).bold())
            .padding(ratatui::widgets::Padding::horizontal(1));
        if !self.streaming
            && let Some(cost) = &self.cost
        {
            block = block.title_top(
                Line::from(format!(" {cost} "))
                    .fg(palette.muted)
                    .right_aligned(),
            );
        }
        let inner = block.inner(popup);
        frame.render_widget(Clear, popup);
        frame.render_widget(block, popup);
        if inner.width == 0 || inner.height == 0 {
            return;
        }

        let question_width = usize::from(inner.width.saturating_sub(2).max(1));
        let question_rows = wrap(&self.question, question_width);
        let max_question_rows = usize::from(inner.height.saturating_sub(4)).clamp(1, 3);
        let visible_question_rows = question_rows.len().min(max_question_rows);
        let question_height = u16::try_from(visible_question_rows).unwrap_or(1);
        let spacer_height = u16::from(inner.height > question_height + 2);
        let footer_height = u16::from(inner.height >= 2);
        let [question_area, _spacer, body_area, footer_area] = Layout::vertical([
            Constraint::Length(question_height),
            Constraint::Length(spacer_height),
            Constraint::Min(1),
            Constraint::Length(footer_height),
        ])
        .areas(inner);

        let question_lines: Vec<Line<'_>> = question_rows
            .into_iter()
            .take(visible_question_rows)
            .enumerate()
            .map(|(index, range)| {
                let prefix = if index == 0 { "› " } else { "  " };
                Line::from(vec![
                    prefix.fg(palette.accent).bold(),
                    self.question[range].fg(palette.muted),
                ])
            })
            .collect();
        frame.render_widget(Paragraph::new(question_lines), question_area);

        if !self.has_output && self.streaming {
            let spinner = SPINNER[(animation_tick % SPINNER.len() as u128) as usize];
            frame.render_widget(
                Paragraph::new(Line::from(format!("{spinner} Thinking…")).fg(palette.muted)),
                body_area,
            );
        } else if !self.has_output
            && let Some(error) = &self.error
        {
            let error_lines: Vec<Line<'_>> = wrap(error, usize::from(body_area.width.max(1)))
                .into_iter()
                .take(usize::from(body_area.height))
                .map(|range| Line::from(&error[range]).fg(palette.error))
                .collect();
            frame.render_widget(Paragraph::new(error_lines), body_area);
        } else {
            let error_lines = self.error.as_deref().map_or_else(Vec::new, |error| {
                wrap(error, usize::from(body_area.width.max(1)))
                    .into_iter()
                    .take(2)
                    .map(|range| Line::from(&error[range]).fg(palette.error))
                    .collect()
            });
            let error_height = u16::try_from(error_lines.len())
                .unwrap_or(0)
                .min(body_area.height.saturating_sub(1));
            let [answer_area, error_area] =
                Layout::vertical([Constraint::Min(1), Constraint::Length(error_height)])
                    .areas(body_area);
            let visible = self.transcript.visible(
                answer_area.width,
                answer_area.height,
                palette,
                animation_tick,
                |_| false,
            );
            frame.render_widget(
                Text::from(visible.lines)
                    .style(Style::default().fg(palette.foreground).bg(palette.surface)),
                answer_area,
            );
            if answer_area.x > popup.x + 1 {
                for (row, color) in visible.notice_borders {
                    frame.buffer_mut().set_string(
                        answer_area.x - 1,
                        answer_area.y + row,
                        "│",
                        Style::default().fg(color).bg(palette.surface),
                    );
                }
            }
            if error_height > 0 {
                frame.render_widget(Paragraph::new(error_lines), error_area);
            }
        }

        if footer_height > 0 {
            let footer = if self.streaming {
                Line::from("↑/↓ scroll · Esc cancel & close").fg(palette.muted)
            } else {
                match &self.copy_result {
                    #[cfg(any(windows, target_os = "macos", target_family = "wasm"))]
                    Some(Ok(CopyOutcome::Copied)) => Line::from(vec![
                        "✓ Copied".fg(palette.success).bold(),
                        " · ↑/↓ scroll · Esc/Enter/q close".fg(palette.muted),
                    ]),
                    #[cfg(not(target_family = "wasm"))]
                    Some(Ok(CopyOutcome::Sent)) => {
                        Line::from("Sent to terminal · try pasting · Esc/Enter/q close")
                            .fg(palette.muted)
                    }
                    Some(Err(error)) => Line::from(vec![
                        "Copy failed · c retry: ".fg(palette.error).bold(),
                        error.as_str().fg(palette.error),
                    ]),
                    None if !self.answer.trim().is_empty() => {
                        Line::from("c copy · ↑/↓ scroll · Esc/Enter/q close").fg(palette.muted)
                    }
                    None => Line::from("Esc/Enter/q close").fg(palette.muted),
                }
            };
            frame.render_widget(Paragraph::new(footer), footer_area);
        }
    }
}

impl App {
    pub(super) fn start_btw(&mut self, question: &str) {
        if !self.ready {
            self.transcript.push(
                Role::Warning,
                "Not connected · use /reconnect, /new or /load <id>".into(),
            );
            return;
        }
        let question = question.trim();
        if question.is_empty() {
            self.transcript
                .push(Role::Warning, "Use /btw <question>".into());
            return;
        }
        self.completion = None;
        self.btw_request = self.btw_request.wrapping_add(1);
        let request_id = self.btw_request;
        self.btw = Some(BtwModal::new(request_id, question.to_owned()));
        if self
            .actions
            .unbounded_send(Action::AskBtw {
                request_id,
                question: question.to_owned(),
            })
            .is_err()
            && let Some(modal) = &mut self.btw
        {
            modal.fail("Disconnected from the agent".into());
        }
    }

    pub(super) fn close_btw(&mut self) {
        if let Some(modal) = self.btw.take()
            && modal.streaming
        {
            let _ = self.actions.unbounded_send(Action::CancelBtw);
        }
    }

    pub(super) fn btw_chunk(&mut self, request_id: u64, text: String) {
        if let Some(modal) = &mut self.btw
            && modal.request_id == request_id
        {
            modal.append_chunk(text);
        }
    }

    pub(super) fn btw_notice(&mut self, request_id: u64, notice: NoticeEvent) {
        if let Some(modal) = &mut self.btw
            && modal.request_id == request_id
        {
            modal.push_notice(notice);
        }
    }

    pub(super) fn btw_cost(&mut self, request_id: u64, cost: String) {
        if let Some(modal) = &mut self.btw
            && modal.request_id == request_id
        {
            modal.cost = Some(cost);
        }
    }

    pub(super) fn btw_finished(&mut self, request_id: u64, cancelled: bool) {
        if let Some(modal) = &mut self.btw
            && modal.request_id == request_id
        {
            modal.finish(cancelled);
        }
    }

    pub(super) fn btw_error(&mut self, request_id: u64, message: String) {
        if let Some(modal) = &mut self.btw
            && modal.request_id == request_id
        {
            modal.fail(message);
        }
    }

    pub(super) fn btw_key(&mut self, key: Key) {
        let Some(modal) = &mut self.btw else {
            return;
        };
        match key {
            Key::Escape => self.close_btw(),
            Key::Enter | Key::Text('q') if !modal.streaming => self.close_btw(),
            Key::Text('c') if !modal.streaming && !modal.answer.trim().is_empty() => {
                modal.copy_result = None;
                let effect = LocalEffect::Copy {
                    text: modal.answer.trim().to_owned(),
                    target: CopyTarget::Btw(modal.request_id),
                };
                self.push_local_effect(effect);
            }
            Key::HistoryUp | Key::Text('k') => modal.transcript.scroll(-1),
            Key::HistoryDown | Key::Text('j') => modal.transcript.scroll(1),
            Key::TranscriptScrollUp => modal.transcript.scroll(-3),
            Key::TranscriptScrollDown => modal.transcript.scroll(3),
            Key::ScrollUp => modal.transcript.scroll_page(false),
            Key::ScrollDown => modal.transcript.scroll_page(true),
            Key::Home | Key::Text('g') => modal.transcript.scroll_to(0),
            Key::End | Key::Text('G') => modal.transcript.follow(),
            _ => {}
        }
    }

    pub(super) fn draw_btw(
        &mut self,
        frame: &mut Frame,
        area: Rect,
        palette: &Palette,
        animation_tick: u128,
    ) {
        if let Some(modal) = &mut self.btw {
            modal.draw(frame, area, palette, animation_tick);
        }
    }
}
