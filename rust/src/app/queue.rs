use crate::attachments::{Attachment, Prompt, ShellResult};
use crate::transcript::Role;

use super::{App, LocalEffect, is_local_command, slash_command};

pub(super) struct PendingPrompt {
    pub(super) id: u64,
    pub(super) text: String,
    pub(super) attachments: Vec<Attachment>,
    pub(super) context: Vec<ShellResult>,
    pub(super) echoed_message_id: Option<String>,
}

impl PendingPrompt {
    pub(super) fn text(&self) -> &str {
        if self.text.is_empty() && !self.context.is_empty() {
            "Shell command output"
        } else {
            &self.text
        }
    }
}

pub(super) enum QueuedEntry {
    Prompt(Prompt),
    Command(String),
    /// A shell command, with the `!` that marks it.
    Shell(String),
}

impl QueuedEntry {
    pub(super) fn text(&self) -> &str {
        match self {
            Self::Prompt(prompt) => &prompt.text,
            Self::Command(command) | Self::Shell(command) => command,
        }
    }
}

pub(super) enum QueuedCommandOutcome {
    Executed,
    Deferred,
}

impl App {
    pub(super) fn enqueue_from_draft(&mut self, text: &str) -> bool {
        let Some(entry) = self.prepare_queued_entry(text) else {
            return false;
        };
        self.draft.submit();
        self.queue.push_back(entry);
        self.flush_queue();
        true
    }

    /// Queue the composer's prompt for the connection the chat is moving to. The prompt is
    /// checked against that connection's setup when it is sent, not against this one's.
    pub(super) fn enqueue_for_connection_change(&mut self, text: String) {
        if text.is_empty() && self.attachments.is_empty() {
            return;
        }
        if let Some(prompt) = self.take_prompt(text) {
            self.draft.submit();
            self.queue.push_back(QueuedEntry::Prompt(prompt));
        }
    }

    pub(super) fn enqueue_nested(&mut self, text: &str) {
        if let Some(entry) = self.prepare_nested_queued_entry(text) {
            self.queue.push_back(entry);
        }
    }

    fn prepare_queued_entry(&mut self, text: &str) -> Option<QueuedEntry> {
        if text.is_empty() {
            return None;
        }
        if self.is_queued_command(text) {
            return Some(QueuedEntry::Command(text.to_owned()));
        }
        self.prepare_prompt(text.to_owned())
            .map(QueuedEntry::Prompt)
    }

    fn prepare_nested_queued_entry(&self, text: &str) -> Option<QueuedEntry> {
        if text.is_empty() {
            return None;
        }
        if self.is_queued_command(text) {
            return Some(QueuedEntry::Command(text.to_owned()));
        }
        Some(QueuedEntry::Prompt(self.build_text_prompt(text.to_owned())))
    }

    fn is_queued_command(&self, text: &str) -> bool {
        slash_command(text).is_some_and(|command| {
            is_local_command(command)
                || (command == "/btw" && self.features.fork && self.agent_command("/btw").is_some())
        })
    }

    pub(super) fn edit_queued_prompt(&mut self, from_draft: bool) {
        let Some(entry) = self.queue.back() else {
            self.command_status = Some("No queued messages to edit".into());
            return;
        };
        if !from_draft && !self.draft.text().is_empty() {
            self.transcript.push(
                Role::Warning,
                "Clear the current draft before running a queued /edit-queue".into(),
            );
            return;
        }
        let has_attachments =
            matches!(entry, QueuedEntry::Prompt(prompt) if !prompt.attachments.is_empty());
        if has_attachments && (self.attachment_reads > 0 || !self.attachments.is_empty()) {
            self.transcript.push(
                Role::Warning,
                "Send or detach staged files before editing a queued message".into(),
            );
            return;
        }
        if let Some(entry) = self.queue.pop_back() {
            match entry {
                QueuedEntry::Prompt(prompt) => {
                    self.draft.set_text(&format!("/queue {}", prompt.text));
                    if !prompt.attachments.is_empty() {
                        self.attachments = prompt.attachments;
                    }
                }
                QueuedEntry::Command(command) => {
                    self.draft.set_text(&format!("/queue {command}"));
                }
                QueuedEntry::Shell(command) => {
                    self.draft
                        .set_text(command.strip_prefix('!').unwrap_or(&command));
                    self.draft.set_shell(true);
                }
            }
        }
    }

    fn queue_paused(&self) -> bool {
        !self.ready
            // The prompt belongs to the connection the chat is about to move to.
            || self.connection_changing()
            || self.turns > 0
            || self.remote_busy()
            || self.shell.in_foreground()
            || self.preparing_switch
            || self.forking
            || self.ending_current_session
            || self.model_change_pending
            || self.attachment_reads > 0
            || self.picker.is_some()
            || self.providers.is_some()
            || self.btw.is_some()
            || !self.approvals.is_empty()
            || !self.elicitations.is_empty()
            || !self.mcp_consent.is_empty()
            || self.child_sessions.active_view_id().is_some()
            || self.status == "Cancelling"
    }

    pub(super) fn flush_queue(&mut self) {
        while !self.queue_paused() {
            let Some(entry) = self.queue.pop_front() else {
                break;
            };
            match entry {
                QueuedEntry::Prompt(prompt) => {
                    if self.prompt_setup_message().is_some() {
                        self.queue.push_front(QueuedEntry::Prompt(prompt));
                        break;
                    }
                    if let Err(prompt) = self.send_prompt(prompt) {
                        self.queue.push_front(QueuedEntry::Prompt(prompt));
                        break;
                    }
                }
                QueuedEntry::Shell(command) => {
                    self.start_shell(command.strip_prefix('!').unwrap_or(&command));
                }
                QueuedEntry::Command(command) => {
                    match self.execute_queued_command(command.clone()) {
                        QueuedCommandOutcome::Executed => {}
                        QueuedCommandOutcome::Deferred => {
                            self.queue.push_front(QueuedEntry::Command(command));
                            break;
                        }
                    }
                    if self.local_effects.iter().any(|effect| {
                        matches!(
                            effect,
                            LocalEffect::Connect { .. }
                                | LocalEffect::OpenProfile { .. }
                                | LocalEffect::Reconnect
                                | LocalEffect::Switch(_)
                                | LocalEffect::TerminalAuth { .. }
                        ) || matches!(effect, LocalEffect::Attach(path) if !path.is_empty() && cfg!(not(target_family = "wasm")))
                    }) {
                        break;
                    }
                }
            }
        }
    }

    pub(super) fn clear_queue_for_switch(&mut self) {
        self.clear_shell_context();
        if !self.queue.is_empty() {
            self.queue.clear();
            self.transcript.push(
                Role::Note,
                "Cleared queued items for the previous session".into(),
            );
        }
    }

    fn restore_prompt_to_draft(&mut self, text: String, attachments: Vec<Attachment>) {
        if !text.is_empty() {
            if self.draft.is_shell() {
                // A message must not end up in a shell command; the command stays in history.
                self.draft.submit();
            }
            let current = self.draft.expanded_text().into_owned();
            if current.is_empty() {
                self.draft.set_text(&text);
            } else {
                self.draft.set_text(&format!("{current}\n{text}"));
            }
            self.refresh_completion();
        }
        for attachment in attachments {
            if !self
                .attachments
                .iter()
                .any(|existing| existing.name == attachment.name)
            {
                self.attachments.push(attachment);
            }
        }
    }

    pub(super) fn consume_pending_echo(&mut self, message_id: Option<&str>) {
        if let Some(id) = message_id {
            if self
                .pending_prompts
                .iter()
                .any(|item| item.echoed_message_id.as_deref() == Some(id))
            {
                return;
            }
            if let Some(item) = self
                .pending_prompts
                .iter_mut()
                .find(|item| item.echoed_message_id.is_none())
            {
                item.echoed_message_id = Some(id.to_owned());
            }
        } else if let Some(index) = self
            .pending_prompts
            .iter()
            .position(|item| item.echoed_message_id.is_none())
        {
            self.pending_prompts.remove(index);
        }
    }

    pub(super) fn finish_pending_prompt(
        &mut self,
        prompt_id: Option<u64>,
        message_id: Option<&str>,
        restore_if_unconsumed: bool,
    ) {
        let index = prompt_id
            .and_then(|id| self.pending_prompts.iter().position(|item| item.id == id))
            .or_else(|| {
                message_id.and_then(|id| {
                    self.pending_prompts
                        .iter()
                        .position(|item| item.echoed_message_id.as_deref() == Some(id))
                })
            })
            .or_else(|| {
                self.pending_prompts
                    .iter()
                    .position(|item| item.echoed_message_id.is_none())
            });
        let Some(index) = index else {
            return;
        };
        if let Some(item) = self.pending_prompts.remove(index)
            && restore_if_unconsumed
            && item.echoed_message_id.is_none()
        {
            self.shell_context.splice(..0, item.context);
            self.restore_prompt_to_draft(item.text, item.attachments);
        }
    }

    pub(super) fn unconsumed_pending_count(&self) -> usize {
        self.pending_prompts
            .iter()
            .filter(|item| item.echoed_message_id.is_none())
            .count()
    }
}
