use std::collections::BTreeMap;

use agent_client_protocol::v1::schema::ElicitationContentValue;
use ratatui::layout::Position;

use crate::acp::Action;
use crate::elicitation::{ElicitationReply, ElicitationState};
use crate::mcp_types::ConsentDecision;
use crate::transcript::{ManualApproval, Role};

use super::picker;
use super::{App, Key, LocalEffect, MCP_CONSENT_CHOICES, ScrollBar, ScrollDrag};

impl App {
    pub fn paste(&mut self, text: &str) {
        if let Some(dialog) = &mut self.providers
            && dialog.owns_credential_input()
        {
            dialog.paste(text);
            return;
        }
        if self.picker.as_ref().is_some_and(picker::Picker::is_agents) {
            self.agents_paste(text);
            return;
        }
        if self.elicitations.front().is_some() {
            if let Some(pending) = self.elicitations.front_mut()
                && let ElicitationState::Form(form) = &mut pending.state
            {
                form.insert(text);
            }
            return;
        }
        if !self.approvals.is_empty() || !self.mcp_consent.is_empty() {
            return;
        }
        if let Some(dialog) = &mut self.providers {
            dialog.paste(text);
            return;
        }
        if self.picker.is_some() {
            self.paste_into_picker(text);
            return;
        }
        if self.btw.is_some() {
            return;
        }
        if self.child_sessions.active_view_id().is_some() {
            if self.can_message_subagents()
                && let Some(child) = self.child_sessions.active_view_mut()
            {
                child.draft.paste(text);
            }
            return;
        }
        let text = match text.strip_prefix('!') {
            Some(command) if self.accepts_shell_marker() && !self.remote => {
                self.draft.set_shell(true);
                command
            }
            _ => text,
        };
        self.draft.paste(text);
        self.refresh_completion();
    }

    pub(super) fn paste_into_picker(&mut self, text: &str) {
        if let Some(picker) = &mut self.picker
            && picker.searchable()
        {
            picker
                .query
                .extend(text.chars().filter(|ch| !ch.is_control()));
            picker.selected = 0;
            self.maybe_page_sessions();
        }
    }

    #[cfg(target_family = "wasm")]
    pub fn transcript_page_height(&self) -> f64 {
        f64::from(self.viewport.area.height.saturating_sub(2).max(1))
    }

    pub fn pointer_scroll(&mut self, position: Position, rows: i32) -> bool {
        if self.owns_credential_input() {
            return false;
        }
        if let Some(modal) = &mut self.btw {
            if modal.area.contains(position) {
                modal.transcript.scroll(rows);
                return true;
            }
            return false;
        }
        if let Some(child) = self.child_sessions.active_view_mut() {
            if self.viewport.area.contains(position) {
                child.transcript.scroll(rows);
                return true;
            }
            return false;
        }
        if self.picker.is_some() || self.providers.is_some() || self.has_modal_elicitation() {
            return false;
        }
        if self.plan_panel.open && self.plan_panel.area.contains(position) {
            return self.plan_panel.scroll_by(rows);
        }
        if !(self.viewport.area.contains(position)
            || self
                .viewport
                .scroll_bar
                .is_some_and(|bar| bar.area.contains(position)))
        {
            return false;
        }
        self.transcript.scroll(rows);
        true
    }

    /// Tracks what the pointer is over so the scrollbar thumb and follow control highlight.
    pub fn pointer_move(&mut self, position: Position) -> bool {
        let modal_active = self.picker.is_some()
            || self.providers.is_some()
            || self.btw.is_some()
            || self.has_modal_elicitation();
        let in_subagent = self.child_sessions.active_view_id().is_some();
        let over_bar = !modal_active
            && self
                .viewport
                .scroll_bar
                .is_some_and(|bar| bar.area.contains(position));
        let over_plan_bar = !modal_active
            && !in_subagent
            && self
                .plan_panel
                .scroll_bar
                .is_some_and(|bar| bar.area.contains(position));
        let over_plan_resize = !modal_active
            && !in_subagent
            && !over_plan_bar
            && self
                .plan_panel
                .resize_area
                .is_some_and(|area| area.contains(position));
        let over_follow = !modal_active
            && !in_subagent
            && self
                .viewport
                .follow_area
                .is_some_and(|area| area.contains(position));
        if (over_bar, over_plan_bar, over_plan_resize, over_follow)
            == (
                self.viewport.bar_hover,
                self.plan_panel.bar_hover,
                self.plan_panel.resize_hover,
                self.viewport.follow_hover,
            )
        {
            return false;
        }
        self.viewport.bar_hover = over_bar;
        self.plan_panel.bar_hover = over_plan_bar;
        self.plan_panel.resize_hover = over_plan_resize;
        self.viewport.follow_hover = over_follow;
        true
    }

    pub fn pointer_down(&mut self, position: Position) -> bool {
        if self.owns_credential_input() {
            return false;
        }
        if self.child_sessions.active_view_id().is_some() {
            if let Some(bar) = self
                .viewport
                .scroll_bar
                .filter(|bar| bar.area.contains(position))
            {
                let (new_top, grab) =
                    Self::begin_bar_drag(bar, position.y, self.transcript_scroll_top());
                if let Some(top) = new_top
                    && let Some(child) = self.child_sessions.active_view_mut()
                {
                    child.transcript.scroll_to(top);
                }
                self.viewport.scroll_drag = Some(ScrollDrag::Transcript(grab));
                return true;
            }
            if let Some(child) = self.child_sessions.active_view_mut() {
                return self.viewport.area.contains(position)
                    && child
                        .transcript
                        .toggle_disclosure_at(position.y - self.viewport.area.y);
            }
            return false;
        }
        if self.picker.is_some()
            || self.providers.is_some()
            || self.btw.is_some()
            || self.has_modal_elicitation()
        {
            return false;
        }
        if let Some(bar) = self
            .plan_panel
            .scroll_bar
            .filter(|bar| bar.area.contains(position))
        {
            let (new_top, grab) = Self::begin_bar_drag(bar, position.y, self.plan_panel.scroll);
            if let Some(top) = new_top {
                self.plan_panel.scroll_to(top);
            }
            self.viewport.scroll_drag = Some(ScrollDrag::Plan(grab));
            return true;
        }
        if self
            .plan_panel
            .resize_area
            .is_some_and(|area| area.contains(position))
            && self.plan_panel.frame_width > 0
        {
            self.viewport.scroll_drag = Some(ScrollDrag::PlanResize {
                frame_width: self.plan_panel.frame_width,
                initial_width: self.preferences.sidebar_width,
            });
            return true;
        }
        if self
            .viewport
            .follow_area
            .is_some_and(|area| area.contains(position))
        {
            self.viewport.follow_pressed = true;
            return true;
        }
        let Some(bar) = self
            .viewport
            .scroll_bar
            .filter(|bar| bar.area.contains(position))
        else {
            if !self.viewport.area.contains(position) {
                return false;
            }
            let relative_row = position.y - self.viewport.area.y;
            if let Some((tool_id, in_header)) = self.transcript.tool_hit_at(relative_row)
                && !in_header
                && let Some(child_id) = self
                    .child_sessions
                    .child_for_tool_call(tool_id)
                    .map(str::to_owned)
            {
                self.child_sessions.open(&child_id);
                return true;
            }
            return self.transcript.toggle_disclosure_at(relative_row);
        };
        let (new_top, grab) = Self::begin_bar_drag(bar, position.y, self.transcript_scroll_top());
        if let Some(top) = new_top {
            self.transcript.scroll_to(top);
        }
        self.viewport.scroll_drag = Some(ScrollDrag::Transcript(grab));
        true
    }

    pub fn pointer_drag(&mut self, position: Position) -> bool {
        if self.owns_credential_input() {
            return false;
        }
        let Some(drag) = self.viewport.scroll_drag else {
            return false;
        };
        match drag {
            ScrollDrag::Transcript(grab) => {
                let Some(bar) = self.viewport.scroll_bar else {
                    return false;
                };
                let row = position.y.saturating_sub(bar.area.y);
                let top = Self::scroll_top_at(bar, row, grab);
                if let Some(child) = self.child_sessions.active_view_mut() {
                    child.transcript.scroll_to(top);
                } else {
                    self.transcript.scroll_to(top);
                }
                true
            }
            ScrollDrag::Plan(grab) => {
                let Some(bar) = self.plan_panel.scroll_bar else {
                    return false;
                };
                let row = position.y.saturating_sub(bar.area.y);
                let top = Self::scroll_top_at(bar, row, grab);
                self.plan_panel.scroll_to(top);
                true
            }
            ScrollDrag::PlanResize { frame_width, .. } => {
                let desired = frame_width.saturating_sub(position.x).max(1);
                let clamped =
                    crate::preferences::Preferences::clamp_sidebar_width(desired, frame_width);
                if self.preferences.sidebar_width == clamped {
                    return false;
                }
                self.preferences.sidebar_width = clamped;
                true
            }
        }
    }

    pub fn pointer_up(&mut self, position: Position) -> bool {
        if self.owns_credential_input() {
            return false;
        }
        let drag = self.viewport.scroll_drag.take();
        if let Some(ScrollDrag::PlanResize { initial_width, .. }) = drag
            && self.preferences.sidebar_width != initial_width
        {
            self.save_preferences();
        }
        let mut changed = drag.is_some();
        if std::mem::take(&mut self.viewport.follow_pressed)
            && self
                .viewport
                .follow_area
                .is_some_and(|area| area.contains(position))
        {
            if let Some(child) = self.child_sessions.active_view_mut() {
                child.transcript.follow();
            } else {
                self.transcript.follow();
            }
            changed = true;
        }
        changed
    }

    fn transcript_scroll_top(&self) -> usize {
        self.child_sessions
            .active_view()
            .map_or_else(|| self.transcript.top(), |child| child.transcript.top())
    }

    /// Starts a scrollbar drag, returning `(new_top, grab_offset)` when clicking the track jumps.
    fn begin_bar_drag(bar: ScrollBar, y: u16, current_top: usize) -> (Option<usize>, u16) {
        let row = y.saturating_sub(bar.area.y);
        let start = Self::thumb_start(bar, current_top);
        if row >= start && row < start.saturating_add(bar.thumb) {
            return (None, row - start);
        }
        // A press on the track centres the thumb on the pointer, then drags from there.
        let top = Self::scroll_top_at(bar, row, bar.thumb / 2);
        let start = Self::thumb_start(bar, top);
        let grab = row.saturating_sub(start).min(bar.thumb.saturating_sub(1));
        (Some(top), grab)
    }

    fn thumb_start(bar: ScrollBar, top: usize) -> u16 {
        let travel = bar.area.height.saturating_sub(bar.thumb);
        if travel == 0 || bar.max_top == 0 {
            return 0;
        }
        let offset = top
            .saturating_mul(usize::from(travel))
            .saturating_add(bar.max_top / 2)
            / bar.max_top;
        u16::try_from(offset).unwrap_or(travel).min(travel)
    }

    fn scroll_top_at(bar: ScrollBar, row: u16, grab: u16) -> usize {
        let travel = bar.area.height.saturating_sub(bar.thumb);
        if travel == 0 {
            return 0;
        }
        let start = row.saturating_sub(grab).min(travel);
        (usize::from(start) * bar.max_top + usize::from(travel) / 2) / usize::from(travel)
    }

    pub fn key(&mut self, key: Key) {
        if self.overlay_key(key) {
            self.flush_queue();
            return;
        }

        if let Some(completion) = &self.completion {
            match key {
                Key::Escape => {
                    #[cfg(not(target_family = "wasm"))]
                    if let Some(file) = &completion.file {
                        self.file_search
                            .dismiss(file.range.clone(), self.draft.text());
                    }
                    self.completion = None;
                    return;
                }
                Key::Tab | Key::Enter
                    if matches!(key, Key::Tab)
                        || (completion.file.is_some() && !completion.items.is_empty()) =>
                {
                    self.accept_completion();
                    self.refresh_completion();
                    return;
                }
                Key::HistoryUp => {
                    self.select_completion(false);
                    return;
                }
                Key::HistoryDown => {
                    self.select_completion(true);
                    return;
                }
                _ => {}
            }
        }

        match key {
            Key::Text('!') if self.accepts_shell_marker() => self.enter_shell_mode(),
            Key::Escape | Key::Backspace | Key::ClearLine
                if self.draft.is_shell() && self.draft.text().is_empty() =>
            {
                self.draft.set_shell(false);
            }
            Key::ClearLine => {}
            Key::Escape if self.shell.stoppable() => self.stop_foreground_shell(),
            Key::Text(ch) => self.draft.insert(ch.encode_utf8(&mut [0; 4])),
            Key::Newline => self.draft.insert("\n"),
            Key::Backspace => self.draft.backspace(),
            Key::Delete => self.draft.delete(),
            Key::Left => self.draft.left(),
            Key::EditQueuedPrompt if self.draft.text().is_empty() && !self.queue.is_empty() => {
                self.edit_queued_prompt(true);
            }
            Key::EditQueuedPrompt => self.draft.left(),
            Key::Right => self.draft.right(),
            Key::Home => self.draft.home(),
            Key::End => self.draft.end(),
            Key::HistoryUp | Key::HistoryDown => {
                self.draft.recall(matches!(key, Key::HistoryUp));
                if self.draft.is_shell() {
                    // Suggestions would take over the arrow keys in the middle of recalling.
                    self.completion = None;
                    return;
                }
            }
            Key::ScrollUp if self.plan_panel.open => {
                self.plan_panel.scroll_by(-3);
            }
            Key::ScrollDown if self.plan_panel.open => {
                self.plan_panel.scroll_by(3);
            }
            Key::ScrollUp => self.transcript.scroll_page(false),
            Key::ScrollDown => self.transcript.scroll_page(true),
            Key::TranscriptScrollUp => self.transcript.scroll(-3),
            Key::TranscriptScrollDown => self.transcript.scroll(3),
            Key::Escape
                if !self.transcript.following() && self.turns == 0 && !self.remote_busy() =>
            {
                self.transcript.follow()
            }
            Key::LatestOutput => self.transcript.follow(),
            Key::ToggleTools => self.transcript.toggle_tools(),
            Key::ToggleSidebar if self.shell.stoppable() => self.background_shell(),
            Key::ToggleSidebar => self.toggle_sidebar(),
            Key::Agents | Key::NewSession | Key::RenameSession | Key::CancelSubagent => {}
            Key::Reconnect => self.reconnect(),
            Key::Escape
                if self.status != "Cancelling" && (self.turns > 0 || self.remote_busy()) =>
            {
                if self.actions.unbounded_send(Action::Cancel).is_ok() {
                    self.status = "Cancelling";
                }
            }
            Key::Enter if !self.draft.text().trim().is_empty() => self.submit(),
            Key::Tab => self.draft.insert("\t"),
            Key::Escape | Key::Enter | Key::BackTab => {}
        }
        self.refresh_completion();
    }

    fn overlay_key(&mut self, key: Key) -> bool {
        if self.owns_credential_input() {
            self.provider_key(key);
            return true;
        }
        if self.agents_action_key(key) {
            return true;
        }
        if matches!(key, Key::Agents) {
            if self.picker.as_ref().is_some_and(picker::Picker::is_agents) {
                self.picker = None;
            } else {
                self.show_sessions();
            }
            return true;
        }
        if self.picker.as_ref().is_some_and(picker::Picker::is_agents) {
            self.picker_key(key);
            return true;
        }
        if self.mcp_consent.front().is_some() {
            self.mcp_consent_key(key);
            return true;
        }
        if self.elicitations.front().is_some() {
            self.elicitation_key(key);
            return true;
        }
        if !self.approvals.is_empty() {
            self.approval_key(key);
            return true;
        }
        if self.providers.is_some() {
            self.provider_key(key);
            return true;
        }
        if self.picker.is_some() {
            self.picker_key(key);
            return true;
        }
        if self.btw.is_some() {
            self.btw_key(key);
            return true;
        }
        self.subagent_view_key(key)
    }

    fn approval_key(&mut self, key: Key) {
        use agent_client_protocol::v1::schema::PermissionOptionKind;

        let Some(pending) = self.approvals.front_mut() else {
            return;
        };
        let count = pending.request.options.len();
        let answer = match key {
            Key::HistoryUp => {
                pending.selected = pending.selected.saturating_sub(1);
                None
            }
            Key::HistoryDown => {
                pending.selected = (pending.selected + 1).min(count.saturating_sub(1));
                None
            }
            Key::Tab | Key::BackTab if pending.request.script.is_some() => {
                pending.script_focused = !pending.script_focused;
                None
            }
            Key::ScrollUp | Key::ScrollDown => {
                let (scroll, height) = if pending.script_focused {
                    (
                        pending.script_scroll.get_or_insert(0),
                        pending.script_height,
                    )
                } else {
                    (&mut pending.detail_scroll, pending.detail_height)
                };
                let step = height.saturating_sub(1).max(1);
                *scroll = if matches!(key, Key::ScrollUp) {
                    scroll.saturating_sub(step)
                } else {
                    scroll.saturating_add(step)
                };
                None
            }
            Key::Enter if pending.selected < count => Some(Some(pending.selected)),
            Key::Text(digit @ '1'..='9') => {
                let index = usize::from(digit as u8 - b'1');
                (index < count).then_some(Some(index))
            }
            Key::Escape => Some(None),
            _ => None,
        };
        if let Some(Some(index)) = answer
            && pending.detail_height == 0
            && matches!(
                pending.request.options[index].kind,
                PermissionOptionKind::AllowOnce | PermissionOptionKind::AllowAlways
            )
        {
            return;
        }
        if let Some(answer) = answer
            && let Some(pending) = self.approvals.pop_front()
        {
            let request = pending.request;
            let decision = answer.and_then(|index| match request.options[index].kind {
                PermissionOptionKind::AllowOnce | PermissionOptionKind::AllowAlways => {
                    Some(ManualApproval::Granted)
                }
                PermissionOptionKind::RejectOnce | PermissionOptionKind::RejectAlways => {
                    Some(ManualApproval::Rejected)
                }
                _ => None,
            });
            let decision = if request.respond.send(answer).is_ok() {
                decision
            } else {
                None
            };
            self.resolve_approval_in_target(
                &request.session_id,
                &request.tool_call_id,
                &request.title,
                decision,
            );
        }
    }

    fn mcp_consent_key(&mut self, key: Key) {
        let Some(pending) = self.mcp_consent.front_mut() else {
            return;
        };
        let decision = match key {
            Key::HistoryUp => {
                pending.selected = pending.selected.saturating_sub(1);
                None
            }
            Key::HistoryDown => {
                pending.selected = (pending.selected + 1).min(MCP_CONSENT_CHOICES.len() - 1);
                None
            }
            Key::Enter => Some(MCP_CONSENT_CHOICES[pending.selected].1),
            Key::Text(digit @ '1'..='4') => {
                Some(MCP_CONSENT_CHOICES[usize::from(digit as u8 - b'1')].1)
            }
            Key::Text('y' | 'Y') => Some(ConsentDecision::Once),
            Key::Escape | Key::Text('n' | 'N') => Some(ConsentDecision::Deny),
            _ => None,
        };
        if let Some(decision) = decision
            && let Some(pending) = self.mcp_consent.pop_front()
        {
            if matches!(decision, ConsentDecision::Session | ConsentDecision::Always) {
                self.mcp_grants.insert(pending.name.clone());
                self.transcript.push(
                    Role::Note,
                    format!("MCP {} approved until exit", pending.name),
                );
            }
            let _ = pending.respond.send(decision);
        }
    }

    fn elicitation_key(&mut self, key: Key) {
        enum Outcome {
            None,
            Cancel,
            Decline,
            AcceptForm(BTreeMap<String, ElicitationContentValue>),
            OpenUrl(String),
            CopyUrl(String),
        }
        let mut outcome = Outcome::None;
        if let Some(pending) = self.elicitations.front_mut() {
            match &mut pending.state {
                ElicitationState::Form(state) => match key {
                    Key::Escape => outcome = Outcome::Cancel,
                    Key::Enter => {
                        if let Some(answers) = state.enter() {
                            outcome = Outcome::AcceptForm(answers);
                        }
                    }
                    Key::Backspace => state.backspace(),
                    Key::Tab | Key::Right => state.move_field(true),
                    Key::BackTab | Key::Left => state.move_field(false),
                    Key::HistoryDown | Key::ScrollDown => state.move_choice(true),
                    Key::HistoryUp | Key::ScrollUp => state.move_choice(false),
                    Key::Text('d')
                        if !state.editing_custom
                            && state.current().is_none_or(|field| {
                                !matches!(field.kind, crate::elicitation::FieldKind::Text(_))
                            }) =>
                    {
                        outcome = Outcome::Decline;
                    }
                    Key::Text(character) if !state.choice_key(character) => {
                        state.insert(character.encode_utf8(&mut [0; 4]));
                    }
                    _ => {}
                },
                ElicitationState::Url(state) => match key {
                    Key::Escape => outcome = Outcome::Cancel,
                    Key::Text('d') if !state.opened => outcome = Outcome::Decline,
                    Key::Text('c') => outcome = Outcome::CopyUrl(state.url.clone()),
                    Key::Enter | Key::Text('o') => {
                        state.opened = true;
                        outcome = Outcome::OpenUrl(state.url.clone());
                    }
                    _ => {}
                },
            }
        }
        match outcome {
            Outcome::None => {}
            Outcome::Cancel => {
                if let Some(pending) = self.elicitations.pop_front() {
                    if let Some(respond) = pending.respond {
                        let _ = respond.send(ElicitationReply::Cancel);
                    } else if !pending.session_scoped {
                        // A URL elicitation that was already accepted is waiting on an in-flight
                        // connection-scoped request (such as `authenticate`); cancel it so the
                        // server releases resources immediately.
                        let _ = self.actions.unbounded_send(Action::CancelAuthenticate);
                    }
                }
            }
            Outcome::Decline => {
                if let Some(pending) = self.elicitations.pop_front()
                    && let Some(respond) = pending.respond
                {
                    let _ = respond.send(ElicitationReply::Decline);
                }
            }
            Outcome::AcceptForm(answers) => {
                if let Some(pending) = self.elicitations.pop_front()
                    && let Some(respond) = pending.respond
                {
                    let _ = respond.send(ElicitationReply::Accept(answers));
                }
            }
            Outcome::OpenUrl(url) => {
                if let Some(pending) = self.elicitations.front_mut()
                    && let Some(respond) = pending.respond.take()
                {
                    let _ = respond.send(ElicitationReply::AcceptUrl);
                }
                self.push_local_effect(LocalEffect::OpenUrl(url));
            }
            Outcome::CopyUrl(url) => {
                self.push_local_effect(LocalEffect::Copy {
                    text: url,
                    target: super::CopyTarget::Command,
                });
            }
        }
    }
}
