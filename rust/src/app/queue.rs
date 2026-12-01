use crate::attachments::Prompt;
use crate::transcript::Role;

use super::{App, LocalEffect, is_local_command, slash_command};

pub(super) enum QueuedEntry {
    Prompt(Prompt),
    Command(String),
}

impl QueuedEntry {
    pub(super) fn text(&self) -> &str {
        match self {
            Self::Prompt(prompt) => &prompt.text,
            Self::Command(command) => command,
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
            }
        }
    }

    fn queue_paused(&self) -> bool {
        !self.ready
            || self.turns > 0
            || self.remote_busy()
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
                            LocalEffect::Connect(_)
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
        if !self.queue.is_empty() {
            self.queue.clear();
            self.transcript.push(
                Role::Note,
                "Cleared queued items for the previous session".into(),
            );
        }
    }
}
