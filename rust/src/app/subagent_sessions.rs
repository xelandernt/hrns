use std::collections::HashMap;

use agent_client_protocol::v1::schema::ToolCallStatus;
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Margin, Position, Rect};
use ratatui::style::{Style, Stylize};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{Block, BorderType, Borders, Paragraph};

use crate::acp::{Action, NoticeEvent, SubagentEvent, SubagentPhase, SubagentStreamEvent};
use crate::composer::Composer;
use crate::highlight::diff::DetailBlock;
use crate::theme::Palette;
use crate::transcript::{ManualApproval, Role, Transcript};

use super::completion::is_local_command;
use super::render::{PromptBox, draw_scrollbar};
use super::{App, Key, ScrollDrag, picker};

const MAX_INLINE_STEPS: usize = 12;
/// The most rows a message to a subagent takes before its input scrolls.
const MAX_MESSAGE_ROWS: u16 = 4;

pub(super) struct SubagentStep {
    pub(super) id: String,
    pub(super) label: String,
    pub(super) status: ToolCallStatus,
}

pub(super) struct ChildSession {
    pub(super) session_id: String,
    pub(super) parent_tool_call_id: Option<String>,
    pub(super) title: String,
    pub(super) description: Option<String>,
    pub(super) model: Option<String>,
    pub(super) effort: Option<String>,
    pub(super) can_cancel: bool,
    pub(super) cancelling: bool,
    pub(super) state: SubagentPhase,
    pub(super) transcript: Transcript,
    pub(super) steps: Vec<SubagentStep>,
    pub(super) latest_text: String,
    pub(super) latest_diff: Option<DetailBlock>,
    /// Agent text streamed since the last tool call or incoming message.
    streamed: String,
    /// A completion message that so far repeats `streamed`, kept out of the transcript.
    held_reply: Option<String>,
    /// The last message was sent to the subagent, so its next chunk is not the subagent's.
    incoming: bool,
    /// The message the user is writing to the subagent.
    pub(super) draft: Composer,
    /// Messages sent to the subagent that its transcript does not show yet.
    unconfirmed: Vec<String>,
}

impl ChildSession {
    fn new(session_id: String) -> Self {
        let mut transcript = Transcript::new();
        transcript.set_details_mode(super::DetailsMode::On);
        Self {
            title: session_id.clone(),
            session_id,
            parent_tool_call_id: None,
            description: None,
            model: None,
            effort: None,
            can_cancel: false,
            cancelling: false,
            state: SubagentPhase::Running,
            transcript,
            steps: Vec::new(),
            latest_text: String::new(),
            latest_diff: None,
            streamed: String::new(),
            held_reply: None,
            incoming: false,
            draft: Composer::default(),
            unconfirmed: Vec::new(),
        }
    }

    /// The transcript shows `text` as received, possibly only the start of a long message.
    fn confirm_message(&mut self, text: &str) {
        if let Some(index) = self
            .unconfirmed
            .iter()
            .position(|sent| sent.starts_with(text))
        {
            self.unconfirmed.remove(index);
        }
    }

    /// Shows the child's completion message unless it repeats the answer it just streamed.
    ///
    /// The server sends a finished child's answer twice: as streamed agent text and as the
    /// message delivered to the parent. A reply that was never streamed, such as structured
    /// output, is the only copy and is shown.
    fn show_reply(&mut self, reply: String) {
        if self.streamed.trim_start().starts_with(reply.trim_start()) {
            self.held_reply = Some(reply);
        } else {
            self.transcript.push(Role::Agent, reply);
        }
    }

    pub(super) fn state_label(&self) -> &'static str {
        if self.cancelling && self.is_active() {
            return "cancelling";
        }
        match &self.state {
            SubagentPhase::Running => "running",
            SubagentPhase::RequiresAction => "needs approval",
            SubagentPhase::Idle => "done",
            SubagentPhase::Cancelled => "cancelled",
            SubagentPhase::Failed(_) => "failed",
            SubagentPhase::Unknown => "active",
        }
    }

    pub(super) fn is_active(&self) -> bool {
        matches!(
            self.state,
            SubagentPhase::Running | SubagentPhase::RequiresAction | SubagentPhase::Unknown
        )
    }

    pub(super) fn summary_detail(&self) -> (Vec<DetailBlock>, String) {
        let mut blocks = Vec::new();
        let mut meta_lines = Vec::new();
        if let Some(description) = self
            .description
            .as_deref()
            .filter(|text| !text.trim().is_empty())
        {
            meta_lines.push(description.to_owned());
        }
        if let Some(model) = self.model.as_deref().filter(|text| !text.is_empty()) {
            let line = match self.effort.as_deref().filter(|text| !text.is_empty()) {
                Some(effort) => format!("Model: {model} ({effort})"),
                None => format!("Model: {model}"),
            };
            meta_lines.push(line);
        }
        if !meta_lines.is_empty() {
            blocks.push(DetailBlock::Text(meta_lines.join("\n")));
        }

        if !self.steps.is_empty() {
            let start = self.steps.len().saturating_sub(MAX_INLINE_STEPS);
            let mut lines = Vec::with_capacity(self.steps.len() - start + 1);
            if start > 0 {
                lines.push(format!("… {start} earlier step(s)"));
            }
            for step in &self.steps[start..] {
                let mark = match step.status {
                    ToolCallStatus::Pending | ToolCallStatus::InProgress => "◐",
                    ToolCallStatus::Completed => "✓",
                    ToolCallStatus::Failed => "✕",
                    _ => "·",
                };
                lines.push(format!("{mark} {}", step.label));
            }
            blocks.push(DetailBlock::Heading("Steps".into()));
            blocks.push(DetailBlock::Text(lines.join("\n")));
        }

        if let Some(diff) = &self.latest_diff {
            blocks.push(DetailBlock::Heading("Latest change".into()));
            blocks.push(diff.clone());
        }

        let mut output_parts = Vec::new();
        if let SubagentPhase::Failed(Some(error)) = &self.state {
            output_parts.push(format!("Error: {error}"));
        }
        let trimmed = self.latest_text.trim();
        if !trimmed.is_empty() {
            let preview = if trimmed.len() > 2400 {
                let mut idx = trimmed.len() - 2400;
                while !trimmed.is_char_boundary(idx) && idx < trimmed.len() {
                    idx += 1;
                }
                format!("…{}", &trimmed[idx..])
            } else {
                trimmed.to_owned()
            };
            output_parts.push(preview);
        }
        output_parts.push(format!(
            "[Subagent · {} · click body or /subagent to open full view]",
            self.state_label()
        ));
        (blocks, output_parts.join("\n"))
    }
}

#[derive(Default)]
pub(super) struct SubagentSessions {
    order: Vec<String>,
    by_id: HashMap<String, ChildSession>,
    tool_to_child: HashMap<String, String>,
    active_view: Option<String>,
}

impl SubagentSessions {
    pub(super) fn clear(&mut self) {
        self.order.clear();
        self.by_id.clear();
        self.tool_to_child.clear();
        self.active_view = None;
    }

    pub(super) fn is_empty(&self) -> bool {
        self.order.is_empty()
    }

    pub(super) fn active_view_id(&self) -> Option<&str> {
        self.active_view.as_deref()
    }

    pub(super) fn active_view(&self) -> Option<&ChildSession> {
        self.active_view
            .as_deref()
            .and_then(|id| self.by_id.get(id))
    }

    pub(super) fn active_view_mut(&mut self) -> Option<&mut ChildSession> {
        let id = self.active_view.clone()?;
        self.by_id.get_mut(&id)
    }

    pub(super) fn open(&mut self, session_id: &str) -> bool {
        if self.by_id.contains_key(session_id) {
            self.active_view = Some(session_id.to_owned());
            true
        } else {
            false
        }
    }

    pub(super) fn close_view(&mut self) -> bool {
        self.active_view.take().is_some()
    }

    pub(super) fn cycle_view(&mut self, forward: bool) -> bool {
        if self.order.len() < 2 {
            return false;
        }
        let Some(current) = self.active_view.as_deref() else {
            return false;
        };
        let Some(index) = self.order.iter().position(|id| id == current) else {
            return false;
        };
        let next = if forward {
            (index + 1) % self.order.len()
        } else {
            (index + self.order.len() - 1) % self.order.len()
        };
        self.active_view = Some(self.order[next].clone());
        true
    }

    pub(super) fn iter(&self) -> impl DoubleEndedIterator<Item = &ChildSession> {
        self.order.iter().filter_map(|id| self.by_id.get(id))
    }

    /// The subagents still running, which may outlive the turn that started them.
    pub(super) fn running(&self) -> usize {
        self.iter().filter(|child| child.is_active()).count()
    }

    pub(super) fn get(&self, session_id: &str) -> Option<&ChildSession> {
        self.by_id.get(session_id)
    }

    pub(super) fn get_mut(&mut self, session_id: &str) -> Option<&mut ChildSession> {
        self.by_id.get_mut(session_id)
    }

    pub(super) fn title_for(&self, session_id: &str) -> Option<&str> {
        self.by_id.get(session_id).map(|child| child.title.as_str())
    }

    pub(super) fn link_tool_call(&mut self, tool_call_id: &str, child_session_id: &str) {
        self.tool_to_child
            .insert(tool_call_id.to_owned(), child_session_id.to_owned());
        let child = self.ensure(child_session_id);
        child.parent_tool_call_id = Some(tool_call_id.to_owned());
    }

    pub(super) fn child_for_tool_call(&self, tool_call_id: &str) -> Option<&str> {
        self.tool_to_child.get(tool_call_id).map(String::as_str)
    }

    /// Repeat a notice of the main session in the view of a subagent that has not confirmed a
    /// message, because the notice most likely says why.
    pub(super) fn show_notice_to_senders(&mut self, notice: &NoticeEvent) {
        for child in self.by_id.values_mut() {
            if !child.unconfirmed.is_empty() {
                child.transcript.push_notice(notice.clone());
            }
        }
    }

    fn ensure(&mut self, session_id: &str) -> &mut ChildSession {
        if !self.by_id.contains_key(session_id) {
            self.order.push(session_id.to_owned());
            self.by_id.insert(
                session_id.to_owned(),
                ChildSession::new(session_id.to_owned()),
            );
        }
        self.by_id.get_mut(session_id).expect("inserted above")
    }

    pub(super) fn apply_update(&mut self, event: SubagentEvent) -> Option<String> {
        let child = self.ensure(&event.session_id);
        if let Some(title) = event.title {
            child.title = title;
        }
        if let Some(description) = event.description {
            child.description = Some(description);
        }
        if let Some(can_cancel) = event.can_cancel {
            child.can_cancel = can_cancel;
        }
        if let Some(state) = event.state {
            let finished = matches!(
                state,
                SubagentPhase::Idle | SubagentPhase::Cancelled | SubagentPhase::Failed(_)
            );
            if !finished && !child.is_active() {
                // A message continues a finished subagent, whose card shows its latest answer.
                child.latest_text.clear();
            }
            child.state = state;
            if finished {
                child.cancelling = false;
                child.transcript.finish_actions();
            }
        }
        if let Some(model) = event.model {
            child.model = Some(model);
        }
        if let Some(effort) = event.effort {
            child.effort = Some(effort);
        }
        child.parent_tool_call_id.clone()
    }

    pub(super) fn apply_stream(
        &mut self,
        session_id: &str,
        event: SubagentStreamEvent,
        show_thoughts: bool,
    ) -> Option<String> {
        let child = self.ensure(session_id);
        child.transcript.show_thoughts(show_thoughts);
        let live = child.is_active();
        match event {
            SubagentStreamEvent::UserChunk(text) => {
                child.streamed.clear();
                child.transcript.append(Role::User, text);
            }
            SubagentStreamEvent::Chunk(text) => {
                child.latest_text.push_str(&text);
                child.streamed.push_str(&text);
                child.transcript.append(Role::Agent, text);
            }
            SubagentStreamEvent::Thought(text) => {
                child.transcript.append_thought(text, live);
            }
            SubagentStreamEvent::SessionMessage {
                incoming: true,
                text,
            } => {
                child.incoming = true;
                child.streamed.clear();
                child.confirm_message(&text);
                child.transcript.push(Role::User, text);
            }
            SubagentStreamEvent::SessionMessage {
                incoming: false,
                text,
            } => {
                child.incoming = false;
                child.latest_text.clone_from(&text);
                child.show_reply(text);
            }
            SubagentStreamEvent::SessionMessageChunk(text) if child.incoming => {
                child.transcript.append(Role::User, text);
            }
            SubagentStreamEvent::SessionMessageChunk(text) => {
                child.latest_text.push_str(&text);
                match child.held_reply.take() {
                    Some(mut reply) => {
                        reply.push_str(&text);
                        child.show_reply(reply);
                    }
                    None => child.transcript.append(Role::Agent, text),
                }
            }
            SubagentStreamEvent::Tool { id, display } => {
                child.streamed.clear();
                let label = display.label();
                if let Some(diff) = display
                    .changes
                    .iter()
                    .rev()
                    .find(|block| matches!(block, DetailBlock::FileDiff { .. }))
                {
                    child.latest_diff = Some(diff.clone());
                }
                if let Some(step) = child.steps.iter_mut().find(|step| step.id == id) {
                    step.label = label;
                    step.status = display.status;
                } else {
                    child.steps.push(SubagentStep {
                        id: id.clone(),
                        label,
                        status: display.status,
                    });
                }
                child.transcript.tool(id, display, live);
            }
            SubagentStreamEvent::Notice(notice) => {
                child.transcript.push_notice(notice);
            }
        }
        child.parent_tool_call_id.clone()
    }
}

fn cancelling_status(title: &str) -> String {
    format!("Cancelling subagent {title}…")
}

impl App {
    pub(super) fn handle_subagent_updated(&mut self, event: SubagentEvent) {
        let session_id = event.session_id.clone();
        let was_cancelling = self
            .child_sessions
            .get(&session_id)
            .is_some_and(|child| child.cancelling);
        let parent_tool_id = self.child_sessions.apply_update(event);
        if was_cancelling
            && let Some(child) = self.child_sessions.get(&session_id)
            && !child.cancelling
            && self.command_status.as_deref() == Some(&cancelling_status(&child.title))
        {
            self.command_status = None;
        }
        if let Some(tool_id) = parent_tool_id {
            self.refresh_inline_subagent_card(&tool_id, &session_id);
        }
    }

    pub(super) fn handle_subagent_stream(
        &mut self,
        session_id: String,
        event: SubagentStreamEvent,
    ) {
        let parent_tool_id =
            self.child_sessions
                .apply_stream(&session_id, event, self.preferences.show_thoughts);
        if let Some(tool_id) = parent_tool_id {
            self.refresh_inline_subagent_card(&tool_id, &session_id);
        }
    }

    pub(super) fn refresh_inline_subagent_card(&mut self, tool_call_id: &str, child_id: &str) {
        let Some(child) = self.child_sessions.get(child_id) else {
            return;
        };
        let status = match child.state {
            SubagentPhase::Running | SubagentPhase::RequiresAction | SubagentPhase::Unknown => {
                ToolCallStatus::InProgress
            }
            SubagentPhase::Idle => ToolCallStatus::Completed,
            SubagentPhase::Cancelled | SubagentPhase::Failed(_) => ToolCallStatus::Failed,
        };
        let (input, output) = child.summary_detail();
        let mut arguments = child.title.clone();
        if let Some(model) = child.model.as_deref().filter(|value| !value.is_empty()) {
            arguments.push_str(&format!(" · {model}"));
        }
        let step_count = child.steps.len();
        if step_count > 0 {
            let noun = if step_count == 1 { "step" } else { "steps" };
            arguments.push_str(&format!(" · {step_count} {noun}"));
        }
        let display = crate::acp::ToolDisplay {
            name: "Agent".into(),
            arguments,
            status,
            kind: None,
            shell: false,
            background: false,
            edit: false,
            input,
            changes: Vec::new(),
            output,
            summary: None,
            preview_lines: crate::tool_input::PREVIEW_LINES,
            subagent_session_id: Some(child_id.to_owned()),
        };
        self.transcript
            .tool(tool_call_id.to_owned(), display, child.is_active());
    }

    pub(super) fn show_subagent_sessions(&mut self) {
        if self.child_sessions.is_empty() {
            self.transcript.push(
                Role::Note,
                "No subagent sessions have run in this session yet.".into(),
            );
            return;
        }
        self.picker = Some(picker::Picker {
            source: picker::Source::SubagentSessions,
            query: String::new(),
            selected: 0,
            provider_tab: 0,
        });
    }

    pub(super) fn open_latest_or_named_subagent(&mut self, query: &str) {
        let trimmed = query.trim();
        if trimmed.is_empty() {
            let target = self
                .child_sessions
                .iter()
                .rev()
                .find(|child| child.is_active())
                .or_else(|| self.child_sessions.iter().last())
                .map(|child| child.session_id.clone());
            if let Some(id) = target {
                self.child_sessions.open(&id);
            } else {
                self.show_subagent_sessions();
            }
            return;
        }
        let lowered = trimmed.to_lowercase();
        let target = self
            .child_sessions
            .iter()
            .rev()
            .find(|child| {
                child.session_id == trimmed
                    || child.title.eq_ignore_ascii_case(trimmed)
                    || child.title.to_lowercase().contains(&lowered)
            })
            .map(|child| child.session_id.clone());
        if let Some(id) = target {
            self.child_sessions.open(&id);
        } else {
            self.transcript.push(
                Role::Warning,
                format!("No subagent session matching `{trimmed}`"),
            );
        }
    }

    pub(super) fn cancel_subagent_by_id(&mut self, child_id: &str) -> bool {
        let Some(child) = self.child_sessions.get_mut(child_id) else {
            return false;
        };
        if !child.is_active() || !child.can_cancel || child.cancelling {
            return false;
        }
        let id = child.session_id.clone();
        let title = child.title.clone();
        let parent_tool_id = child.parent_tool_call_id.clone();
        if self
            .actions
            .unbounded_send(Action::CancelSubagent(id.clone()))
            .is_ok()
        {
            child.cancelling = true;
            self.command_status = Some(cancelling_status(&title));
            if let Some(tool_id) = parent_tool_id {
                self.refresh_inline_subagent_card(&tool_id, &id);
            }
            true
        } else {
            false
        }
    }

    pub(super) fn cancel_active_subagent_view(&mut self) -> bool {
        let Some(child_id) = self.child_sessions.active_view_id().map(str::to_owned) else {
            return false;
        };
        self.cancel_subagent_by_id(&child_id)
    }

    /// Whether the agent takes messages for its subagents.
    pub(super) fn can_message_subagents(&self) -> bool {
        self.ready && self.agent_command("/tell").is_some()
    }

    fn message_active_subagent(&mut self) {
        let Some(child) = self.child_sessions.active_view_mut() else {
            return;
        };
        let text = child.draft.expanded_text().trim().to_owned();
        if text.is_empty() {
            return;
        }
        let action = Action::TellSubagent {
            session_id: child.session_id.clone(),
            text: text.clone(),
        };
        if self.actions.unbounded_send(action).is_ok() {
            child.draft.submit();
            child.transcript.follow();
            child.unconfirmed.push(text);
        }
    }

    /// Give back a message that did not reach its subagent.
    pub(super) fn handle_subagent_told(
        &mut self,
        session_id: &str,
        text: String,
        result: Result<(), String>,
    ) {
        let Some(child) = self.child_sessions.get_mut(session_id) else {
            return;
        };
        if let Err(error) = result {
            child
                .transcript
                .push(Role::Error, format!("The message was not sent: {error}"));
        }
        if let Some(index) = child.unconfirmed.iter().position(|sent| *sent == text) {
            child.unconfirmed.remove(index);
            let started = child.draft.expanded_text();
            let restored = if started.is_empty() {
                text
            } else {
                // The user has begun another message meanwhile.
                format!("{text}\n{started}")
            };
            child.draft.set_text(&restored);
        }
    }

    pub(super) fn subagent_view_key(&mut self, key: Key) -> bool {
        if self.child_sessions.active_view_id().is_none() {
            return false;
        }
        match key {
            Key::Escape => {
                self.child_sessions.close_view();
            }
            Key::Tab => {
                self.child_sessions.cycle_view(true);
            }
            Key::BackTab => {
                self.child_sessions.cycle_view(false);
            }
            Key::ScrollUp => {
                if let Some(child) = self.child_sessions.active_view_mut() {
                    child.transcript.scroll_page(false);
                }
            }
            Key::ScrollDown => {
                if let Some(child) = self.child_sessions.active_view_mut() {
                    child.transcript.scroll_page(true);
                }
            }
            Key::HistoryUp | Key::TranscriptScrollUp => {
                if let Some(child) = self.child_sessions.active_view_mut() {
                    child.transcript.scroll(-3);
                }
            }
            Key::HistoryDown | Key::TranscriptScrollDown => {
                if let Some(child) = self.child_sessions.active_view_mut() {
                    child.transcript.scroll(3);
                }
            }
            Key::LatestOutput => {
                if let Some(child) = self.child_sessions.active_view_mut() {
                    child.transcript.follow();
                }
            }
            Key::ToggleTools => {
                if let Some(child) = self.child_sessions.active_view_mut() {
                    child.transcript.toggle_tools();
                }
            }
            Key::CancelSubagent => {
                self.cancel_active_subagent_view();
            }
            _ if self.can_message_subagents() => self.subagent_draft_key(key),
            _ => {}
        }
        true
    }

    fn subagent_draft_key(&mut self, key: Key) {
        if matches!(key, Key::Enter) {
            self.message_active_subagent();
            return;
        }
        let Some(child) = self.child_sessions.active_view_mut() else {
            return;
        };
        match key {
            Key::Text(ch) => child.draft.insert(ch.encode_utf8(&mut [0; 4])),
            Key::Newline => child.draft.insert("\n"),
            Key::Backspace => child.draft.backspace(),
            Key::Delete => child.draft.delete(),
            Key::Left | Key::EditQueuedPrompt => child.draft.left(),
            Key::Right => child.draft.right(),
            Key::Home => child.draft.home(),
            Key::End => child.draft.end(),
            _ => {}
        }
    }

    pub(super) fn draw_subagent_view(
        &mut self,
        frame: &mut Frame,
        area: Rect,
        palette: &Palette,
        animation_tick: u128,
        focused: bool,
    ) -> Option<Position> {
        let active_id = self.child_sessions.active_view_id()?.to_owned();
        let can_message = self.can_message_subagents();
        let (title, state_label, is_active, can_cancel, cancelling, model_label, count_label) = {
            let child = self.child_sessions.get(&active_id)?;
            let total = self.child_sessions.order.len();
            let pos = self
                .child_sessions
                .order
                .iter()
                .position(|id| id == &active_id)
                .map_or(1, |idx| idx + 1);
            let model = child
                .model
                .as_deref()
                .map(|m| match child.effort.as_deref() {
                    Some(e) if !e.is_empty() => format!("{m} ({e})"),
                    _ => m.to_owned(),
                });
            (
                child.title.clone(),
                child.state_label(),
                child.is_active(),
                child.can_cancel,
                child.cancelling,
                model,
                format!("{pos}/{total}"),
            )
        };

        let gutter = Margin::new(if area.width >= 80 { 2 } else { 1 }, 0);
        let message_height = if can_message {
            let width = area
                .inner(gutter)
                .width
                .saturating_sub(PromptBox::FRAME_WIDTH);
            let rows = self
                .child_sessions
                .get(&active_id)
                .map_or(1, |child| child.draft.display(width.max(1)).0.len());
            let rows = u16::try_from(rows)
                .map_or(MAX_MESSAGE_ROWS, |rows| rows.clamp(1, MAX_MESSAGE_ROWS));
            // Header, footer, and one row of the transcript stay visible.
            (rows + 2).min(area.height.saturating_sub(4))
        } else {
            0
        };
        let [header_area, body_area, message_area, footer_area] = Layout::vertical([
            Constraint::Length(2),
            Constraint::Min(1),
            Constraint::Length(message_height),
            Constraint::Length(1),
        ])
        .areas(area);

        let state_color = match state_label {
            "running" => palette.accent,
            "needs approval" | "cancelling" => palette.warning,
            "done" => palette.success,
            "cancelled" | "failed" => palette.error,
            _ => palette.muted,
        };
        let mut header_spans = vec![
            "Subagent · ".fg(palette.subagent_reference).bold(),
            Span::styled(
                title.as_str(),
                Style::default().fg(palette.foreground).bold(),
            ),
            "  ·  ".fg(palette.muted),
            Span::styled(state_label, Style::default().fg(state_color).bold()),
        ];
        if let Some(model) = model_label {
            header_spans.push("  ·  ".fg(palette.muted));
            header_spans.push(model.fg(palette.muted));
        }
        header_spans.push(format!("  [{count_label}]").fg(palette.muted));
        let header_block = Block::new()
            .borders(Borders::BOTTOM)
            .border_type(BorderType::Plain)
            .border_style(Style::default().fg(palette.border));
        frame.render_widget(
            Paragraph::new(Line::from(header_spans)).block(header_block),
            header_area.inner(gutter),
        );

        let mut body = body_area.inner(gutter);
        if body.width >= 4 {
            body.width -= 1;
        }
        self.viewport.area = body;
        self.viewport.scroll_bar = None;
        self.viewport.follow_area = None;
        let mut child_following = true;
        if let Some(child) = self.child_sessions.get_mut(&active_id) {
            let visible = child.transcript.visible(
                body.width,
                body.height,
                palette,
                animation_tick,
                is_local_command,
            );
            #[cfg(not(target_family = "wasm"))]
            self.transcript_pointer
                .set_view(body, Some(&active_id), &visible);
            frame.render_widget(
                Text::from(visible.lines).style(
                    Style::default()
                        .fg(palette.foreground)
                        .bg(palette.background),
                ),
                body,
            );
            #[cfg(not(target_family = "wasm"))]
            self.transcript_pointer.paint(frame);
            if body.x > area.x {
                for (row, color) in visible.notice_borders {
                    frame.buffer_mut().set_string(
                        body.x - 1,
                        body.y + row,
                        "│",
                        Style::default().fg(color),
                    );
                }
            }
            child_following = child.transcript.following();
            let total = child.transcript.total();
            let viewport = child.transcript.viewport_height();
            if total > viewport && body.width > 0 && body.height > 0 {
                let bar = Rect::new(body.right(), body.y, 1, body.height);
                let highlighted = self.viewport.bar_hover
                    || matches!(self.viewport.scroll_drag, Some(ScrollDrag::Transcript(_)));
                self.viewport.scroll_bar = draw_scrollbar(
                    frame,
                    bar,
                    gutter.horizontal + 1,
                    total,
                    viewport,
                    child.transcript.top(),
                    highlighted,
                    palette,
                );
            }
        }

        let mut footer = String::from("Esc back  ·  Tab switch subagent  ·  Ctrl+O expand tools");
        if can_message {
            footer.insert_str(0, "Enter send  ·  ");
        }
        if !child_following {
            footer.push_str("  ·  Ctrl+End latest");
        }
        if is_active && can_cancel && !cancelling {
            footer.push_str("  ·  Ctrl+X cancel");
        }
        frame.render_widget(
            Paragraph::new(footer).fg(palette.muted),
            footer_area.inner(gutter),
        );
        if !can_message {
            return None;
        }
        let draft = &self.child_sessions.get(&active_id)?.draft;
        PromptBox {
            marker: "›",
            placeholder: &format!("Message {title}…"),
            border: if focused {
                palette.accent
            } else {
                palette.border
            },
            framed: message_height >= 3,
        }
        .draw(
            frame,
            message_area.inner(gutter),
            draft,
            |rows| {
                rows.into_iter()
                    .map(|row| Line::raw(&draft.text()[row]))
                    .collect()
            },
            palette,
        )
        .filter(|_| focused)
    }

    pub(super) fn show_pending_approval_in_target(
        &mut self,
        request: &crate::acp::PermissionRequest,
    ) {
        if let Some(child) = self.child_sessions.get_mut(&request.session_id) {
            child.transcript.show_pending_approval(request);
        } else {
            self.transcript.show_pending_approval(request);
        }
    }

    pub(super) fn resolve_approval_in_target(
        &mut self,
        session_id: &str,
        tool_call_id: &str,
        title: &str,
        decision: Option<ManualApproval>,
    ) {
        if let Some(child) = self.child_sessions.get_mut(session_id) {
            child
                .transcript
                .resolve_approval(tool_call_id, title, decision);
        } else {
            self.transcript
                .resolve_approval(tool_call_id, title, decision);
        }
    }
}
