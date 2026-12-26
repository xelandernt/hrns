mod actions;
mod entry;
mod export;
mod layout;
mod links;
mod table;

use std::collections::BTreeMap;

use agent_client_protocol::v1::schema::ToolCallStatus;

pub(crate) use self::actions::ACTION_FRAME_MILLIS;
use self::actions::ActionBlocks;
use crate::acp::{
    CompactionEvent, CompactionPhase, DiffOutput, NoticeEvent, NoticeLevel, PermissionRequest,
    ToolDisplay, ToolView,
};
use crate::highlight::diff::{DetailBlock, plain_text_for_blocks, sanitize_blocks};
use crate::preferences::DetailsMode;
use entry::{CompactionMeta, Entry, ToolMeta};
pub use entry::{ManualApproval, Role};
pub(crate) use entry::{inline as inline_markdown, markdown_heading};
#[cfg(not(target_family = "wasm"))]
pub(crate) use layout::{CopyRow, VisibleTranscript};
pub(crate) use layout::{wrap, wrap_up_to, wrap_words};

/// A shell command of the agent that outlived the tool call that started it.
pub(crate) struct BackgroundCommand<'a> {
    pub(crate) id: &'a str,
    pub(crate) header: &'a str,
    pub(crate) status: ToolCallStatus,
}

impl BackgroundCommand<'_> {
    pub(crate) fn running(&self) -> bool {
        self.status == ToolCallStatus::InProgress
    }
}

#[derive(Default)]
pub struct Transcript {
    entries: Vec<Entry>,
    actions: ActionBlocks,
    replay_from: Option<usize>,
    measured: usize,
    laid_out: usize,
    viewport_height: usize,
    width: u16,
    is_light: bool,
    total: usize,
    top: usize,
    following: bool,
    output_pending: bool,
    selected_prompt: Option<usize>,
    show_thoughts: bool,
    headless: bool,
}

impl Transcript {
    pub fn new() -> Self {
        Self {
            following: true,
            ..Self::default()
        }
    }

    /// A transcript without role headings or trailing entry spacers, for single-reply surfaces.
    pub fn headless() -> Self {
        Self {
            following: true,
            headless: true,
            ..Self::default()
        }
    }

    pub fn push(&mut self, role: Role, text: String) {
        self.push_entry(role, text, None, false, false, false);
    }

    pub fn push_notice(&mut self, notice: NoticeEvent) {
        let role = match notice.severity {
            NoticeLevel::Info => Role::Note,
            NoticeLevel::Warning => Role::Warning,
            NoticeLevel::Error => Role::Error,
        };
        let (text, has_title) = match notice.description {
            Some(description) => (format!("{}\n{description}", notice.title), true),
            None => (notice.title, false),
        };
        self.push_entry(role, text, None, false, false, has_title);
    }

    fn push_entry(
        &mut self,
        role: Role,
        mut text: String,
        id: Option<String>,
        expanded: bool,
        live: bool,
        notice_title: bool,
    ) {
        self.output_pending |= !self.following;
        text.retain(|ch| ch == '\n' || !ch.is_control());
        if matches!(role, Role::User | Role::Agent) {
            self.finish_actions();
        } else if role == Role::Thought && !text.trim().is_empty() {
            self.register_action(self.entries.len(), live);
        }
        self.entries.push(Entry {
            role,
            text,
            rows: Vec::new(),
            code_rows: Vec::new(),
            highlighted_rows: BTreeMap::new(),
            #[cfg(not(target_family = "wasm"))]
            link_rows: BTreeMap::new(),
            code_cache: BTreeMap::new(),
            table_rows: BTreeMap::new(),
            detail: None,
            detail_blocks: Vec::new(),
            detail_rows: Vec::new(),
            detail_lines: Vec::new(),
            tool: None,
            shell: false,
            id,
            expanded,
            tool_status: None,
            compaction: None,
            approval: None,
            notice_title,
            action_heading: false,
            action_visible: true,
            action_preview: false,
            end: 0,
        });
    }

    pub fn tool(&mut self, id: String, display: ToolDisplay, live: bool) {
        self.tool_view(id, display.into_view(), live);
    }

    fn tool_view(&mut self, id: String, view: ToolView, live: bool) {
        if let Some(index) = self.upsert_tool(id, view) {
            self.register_action(index, live);
        }
    }

    pub(crate) fn has_tool(&self, id: &str) -> bool {
        self.tool_index(id).is_some()
    }

    /// The shell commands of the agent that outlived their tool calls, oldest first.
    pub(crate) fn background_commands(
        &self,
    ) -> impl DoubleEndedIterator<Item = BackgroundCommand<'_>> {
        self.entries[self.replay_from.unwrap_or(0)..]
            .iter()
            .filter_map(|entry| {
                let tool = entry.tool.as_ref().filter(|tool| tool.background)?;
                Some(BackgroundCommand {
                    id: entry.id.as_deref()?,
                    header: tool.short.as_deref().unwrap_or(&entry.text),
                    status: entry.tool_status?,
                })
            })
    }

    /// Show a shell command the user ran. It is laid out like a tool call but stays outside the
    /// agent's action blocks, so no details mode hides it.
    pub(crate) fn user_shell(&mut self, id: String, view: ToolView) {
        if !self.has_tool(&id) {
            self.finish_actions();
        }
        self.upsert_tool(id, view);
    }

    /// Update a tool entry, or add one and return its index.
    fn upsert_tool(&mut self, id: String, view: ToolView) -> Option<usize> {
        let ToolView {
            header,
            status,
            kind,
            shell,
            background,
            subagent,
            blocks,
            preview,
            summary,
            total_lines,
            preview_lines,
        } = view;
        self.output_pending |= !self.following;
        let text = sanitize_summary(header);
        let detail = plain_text_for_blocks(&blocks);
        let mut tool = ToolMeta {
            kind,
            background,
            subagent,
            short: crate::acp::short_header(&text),
            preview,
            summary,
            total_lines,
            preview_lines,
        };
        if let Some(index) = self.tool_index(&id) {
            let entry = &mut self.entries[index];
            if entry.approval == Some(ManualApproval::Rejected) {
                // A rejected call keeps the header it was rejected under.
                tool.short = entry.tool.take().and_then(|tool| tool.short);
            } else {
                entry.text = text;
            }
            entry.tool = Some(tool);
            entry.tool_status = Some(status);
            entry.shell = shell;
            entry.detail = Some(detail);
            entry.detail_blocks = blocks;
            self.measured = self.measured.min(index);
            return None;
        }
        self.entries.push(Entry {
            role: Role::Tool,
            text,
            rows: Vec::new(),
            code_rows: Vec::new(),
            highlighted_rows: BTreeMap::new(),
            #[cfg(not(target_family = "wasm"))]
            link_rows: BTreeMap::new(),
            code_cache: BTreeMap::new(),
            table_rows: BTreeMap::new(),
            detail: Some(detail),
            detail_blocks: blocks,
            detail_rows: Vec::new(),
            detail_lines: Vec::new(),
            tool: Some(tool),
            shell,
            id: Some(id),
            expanded: false,
            tool_status: Some(status),
            compaction: None,
            approval: None,
            notice_title: false,
            action_heading: false,
            action_visible: true,
            action_preview: false,
            end: 0,
        });
        Some(self.entries.len() - 1)
    }

    fn entry_index(&self, role: Role, id: &str) -> Option<usize> {
        let start = self.replay_from.unwrap_or(0);
        self.entries[start..]
            .iter()
            .rposition(|entry| entry.role == role && entry.id.as_deref() == Some(id))
            .map(|index| start + index)
    }

    fn tool_index(&self, id: &str) -> Option<usize> {
        self.entry_index(Role::Tool, id)
    }

    fn compaction_index(&self, id: &str) -> Option<usize> {
        self.entry_index(Role::Compaction, id)
    }

    /// Apply a compaction update. `context_tokens` is the context size last reported by a
    /// `usage_update`; a compaction first seen live keeps it as its size before compacting.
    pub fn compaction(&mut self, event: CompactionEvent, context_tokens: Option<u64>) {
        self.output_pending |= !self.following;
        self.finish_actions();
        let CompactionEvent {
            id,
            status,
            summary,
            clear_summary,
            error,
        } = event;
        if let Some(index) = self.compaction_index(&id) {
            let entry = &mut self.entries[index];
            let meta = entry.compaction.get_or_insert(CompactionMeta {
                status,
                tokens_before: None,
                tokens_after: None,
                error: None,
            });
            meta.status = status;
            if error.is_some() {
                meta.error = error;
            } else if status != CompactionPhase::Failed {
                meta.error = None;
            }
            entry.text = meta.title();
            if clear_summary {
                entry.detail = None;
            } else if let Some(summary) = summary {
                entry.detail = Some(sanitize_summary(summary));
            }
            self.measured = self.measured.min(index);
            return;
        }
        let meta = CompactionMeta {
            status,
            // A replayed transcript carries no usage history, so there is nothing to pair.
            tokens_before: context_tokens.filter(|_| !self.replaying()),
            tokens_after: None,
            error,
        };
        let text = meta.title();
        let detail = if clear_summary {
            None
        } else {
            summary.map(sanitize_summary)
        };
        self.entries.push(Entry {
            role: Role::Compaction,
            text,
            rows: Vec::new(),
            code_rows: Vec::new(),
            highlighted_rows: BTreeMap::new(),
            #[cfg(not(target_family = "wasm"))]
            link_rows: BTreeMap::new(),
            code_cache: BTreeMap::new(),
            table_rows: BTreeMap::new(),
            detail,
            detail_blocks: Vec::new(),
            detail_rows: Vec::new(),
            detail_lines: Vec::new(),
            tool: None,
            shell: false,
            id: Some(id),
            expanded: false,
            tool_status: None,
            compaction: Some(meta),
            approval: None,
            notice_title: false,
            action_heading: false,
            action_visible: true,
            action_preview: false,
            end: 0,
        });
    }

    /// Record the context size reported directly after a compaction completed.
    ///
    /// The agent reports usage separately from compaction, so the two are paired by
    /// position: the update only counts while the completed compaction is still the last
    /// entry, before any later output could have changed the context again.
    pub fn compaction_context_after(&mut self, context_tokens: u64) {
        let Some(index) = self.entries.len().checked_sub(1) else {
            return;
        };
        let entry = &mut self.entries[index];
        let Some(meta) = entry.compaction.as_mut() else {
            return;
        };
        if meta.status != CompactionPhase::Completed
            || meta.tokens_before.is_none()
            || meta.tokens_after.is_some()
        {
            return;
        }
        meta.tokens_after = Some(context_tokens);
        entry.text = meta.title();
        self.measured = self.measured.min(index);
    }

    pub fn compaction_summary_chunk(&mut self, id: &str, chunk: String) {
        self.output_pending |= !self.following;
        let sanitized = sanitize_summary(chunk);
        if sanitized.is_empty() {
            return;
        }
        if let Some(index) = self.compaction_index(id) {
            let entry = &mut self.entries[index];
            match &mut entry.detail {
                Some(detail) => detail.push_str(&sanitized),
                None => entry.detail = Some(sanitized),
            }
            self.measured = self.measured.min(index);
        }
    }

    pub fn show_pending_approval(&mut self, request: &PermissionRequest) {
        let index = self.tool_index(&request.tool_call_id).unwrap_or_else(|| {
            self.tool_view(
                request.tool_call_id.clone(),
                ToolView {
                    header: request.title.clone(),
                    status: ToolCallStatus::Pending,
                    kind: request.kind,
                    shell: request.shell,
                    background: false,
                    subagent: false,
                    blocks: request.detail_blocks.clone(),
                    preview: Vec::new(),
                    summary: None,
                    total_lines: 0,
                    preview_lines: 0,
                },
                true,
            );
            self.entries.len() - 1
        });
        self.entries[index].approval = Some(ManualApproval::Pending);
        self.output_pending |= !self.following;
        self.measured = self.measured.min(index);
    }

    pub fn resolve_approval(&mut self, id: &str, title: &str, decision: Option<ManualApproval>) {
        let Some(index) = self.tool_index(id) else {
            return;
        };
        let entry = &mut self.entries[index];
        if entry.approval != Some(ManualApproval::Pending) {
            return;
        }
        entry.approval = decision;
        if decision == Some(ManualApproval::Rejected) {
            entry.text = sanitize_summary(title.to_owned());
            let short = crate::acp::short_header(&entry.text);
            if let Some(tool) = &mut entry.tool {
                tool.short = short;
            }
        }
        self.output_pending |= !self.following;
        self.measured = self.measured.min(index);
    }

    pub fn toggle_tools(&mut self) {
        self.set_tools_expanded(!self.tools_expanded());
    }

    pub fn tools_expanded(&self) -> bool {
        let mut any = false;
        for entry in &self.entries {
            if entry.role == Role::Tool && entry.has_detail() {
                any = true;
                if !entry.expanded {
                    return false;
                }
            }
        }
        any
    }

    pub fn set_tools_expanded(&mut self, expanded: bool) {
        for entry in &mut self.entries {
            if entry.role == Role::Tool {
                entry.expanded = expanded;
            }
        }
        self.measured = 0;
    }

    pub fn tool_hit_at(&self, row: u16) -> Option<(&str, bool)> {
        let row = self.top.saturating_add(usize::from(row));
        let index = self.entries[..self.laid_out].partition_point(|entry| entry.end <= row);
        let entry = self.entries.get(index)?;
        if entry.role != Role::Tool || !entry.action_visible {
            return None;
        }
        let id = entry.id.as_deref()?;
        let start = self.entry_start(index) + usize::from(entry.action_heading);
        let in_header = row < start + entry.rows.len();
        Some((id, in_header))
    }

    pub fn toggle_disclosure_at(&mut self, row: u16) -> bool {
        let row = self.top.saturating_add(usize::from(row));
        let index = self.entries[..self.laid_out].partition_point(|entry| entry.end <= row);
        if index == self.laid_out {
            return false;
        }
        let start = self.entry_start(index);
        let entry = &mut self.entries[index];
        if entry.action_heading && row == start {
            self.actions.toggle(index);
            self.measured = self.measured.min(index);
            self.following = false;
            self.selected_prompt = None;
            return true;
        }
        if !entry.action_visible {
            return false;
        }
        let start = start + usize::from(entry.action_heading);
        let header_hit = match entry.role {
            Role::Tool => {
                entry.has_detail()
                    && row
                        < start
                            + entry.rows.len()
                            + if entry.expanded {
                                0
                            } else {
                                entry.detail_rows.len()
                            }
            }
            Role::Thought => row == start,
            Role::Compaction => entry.has_detail() && row < start + entry.rows.len(),
            Role::Diff => entry.has_detail() && row < start + 1 + entry.rows.len(),
            _ => false,
        };
        if !header_hit {
            return false;
        }
        entry.expanded = !entry.expanded;
        self.measured = self.measured.min(index);
        self.following = false;
        self.selected_prompt = None;
        true
    }

    /// Show or collapse the text of reasoning blocks; their headers stay visible.
    pub fn show_thoughts(&mut self, show: bool) {
        if self.show_thoughts != show {
            self.show_thoughts = show;
            for entry in &mut self.entries {
                if entry.role == Role::Thought {
                    entry.expanded = false;
                }
            }
            self.measured = 0;
        }
    }

    pub fn append(&mut self, role: Role, text: String) {
        self.append_chunk(role, text, None, false, false, false);
    }

    /// Append a collected working-tree diff as a dedicated, always-expanded transcript entry.
    pub fn push_diff(&mut self, output: DiffOutput) {
        self.finish_actions();
        self.output_pending |= !self.following;
        let mut blocks: Vec<DetailBlock> = output.blocks;
        sanitize_blocks(&mut blocks);
        let detail = plain_text_for_blocks(&blocks);
        let text = sanitize_summary(output.summary);
        self.entries.push(Entry {
            role: Role::Diff,
            text,
            rows: Vec::new(),
            code_rows: Vec::new(),
            highlighted_rows: BTreeMap::new(),
            #[cfg(not(target_family = "wasm"))]
            link_rows: BTreeMap::new(),
            code_cache: BTreeMap::new(),
            table_rows: BTreeMap::new(),
            detail: Some(detail),
            detail_blocks: blocks,
            detail_rows: Vec::new(),
            detail_lines: Vec::new(),
            tool: None,
            shell: false,
            id: None,
            expanded: true,
            tool_status: None,
            compaction: None,
            approval: None,
            notice_title: false,
            action_heading: false,
            action_visible: true,
            action_preview: false,
            end: 0,
        });
    }

    /// Appends a user-message chunk, starting a new entry whenever `message_id` changes.
    /// Returns `true` when this chunk starts a new user entry (the first block of a message).
    pub fn append_user_chunk(
        &mut self,
        text: String,
        message_id: Option<String>,
        separate_block: bool,
    ) -> bool {
        self.append_chunk(Role::User, text, message_id, separate_block, false, false)
    }

    /// Appends an agent-message chunk, starting a new entry whenever `message_id` changes.
    pub fn append_agent_chunk(&mut self, text: String, message_id: Option<String>) {
        self.append_chunk(Role::Agent, text, message_id, false, false, false);
    }

    pub fn append_thought(&mut self, text: String, live: bool) {
        self.append_chunk(
            Role::Thought,
            text,
            None,
            false,
            live && self.show_thoughts,
            live,
        );
    }

    pub fn set_details_mode(&mut self, mode: DetailsMode) {
        if self.actions.set_mode(mode) {
            self.measured = 0;
        }
    }

    pub fn details_mode(&self) -> DetailsMode {
        self.actions.mode()
    }

    pub fn animating_actions(&self) -> bool {
        !self.replaying()
            && (self.actions.animating()
                || self.entries.iter().any(|entry| {
                    entry
                        .compaction
                        .as_ref()
                        .is_some_and(|meta| meta.status == CompactionPhase::InProgress)
                }))
    }

    pub fn finish_actions(&mut self) {
        if let Some(index) = self.actions.finish() {
            self.measured = self.measured.min(index);
        }
    }

    fn register_action(&mut self, index: usize, live: bool) {
        self.measured = self.measured.min(self.actions.push(index, live));
    }

    fn append_chunk(
        &mut self,
        role: Role,
        mut text: String,
        message_id: Option<String>,
        separate_block: bool,
        expand_new: bool,
        live: bool,
    ) -> bool {
        self.output_pending |= !self.following;
        let start = self.replay_from.unwrap_or(0);
        let same_message = |entry: &Entry| match (entry.id.as_deref(), message_id.as_deref()) {
            (Some(existing), Some(incoming)) => existing == incoming,
            (None, None) => true,
            _ => false,
        };
        if let Some(index) = self.entries.len().checked_sub(1)
            && index >= start
            && self.entries[index].role == role
            && same_message(&self.entries[index])
            && (role != Role::Thought || self.actions.can_extend(index))
        {
            let entry = &mut self.entries[index];
            text.retain(|ch| ch == '\n' || !ch.is_control());
            let new_thought =
                role == Role::Thought && entry.text.trim().is_empty() && !text.trim().is_empty();
            if separate_block && !entry.text.is_empty() && !text.is_empty() {
                entry.text.push('\n');
            }
            entry.text.push_str(&text);
            self.measured = self.measured.min(index);
            if new_thought {
                self.register_action(index, live);
            }
            false
        } else {
            self.push_entry(role, text, message_id, expand_new, live, false);
            true
        }
    }
}

fn sanitize_summary(mut text: String) -> String {
    text.retain(|ch| matches!(ch, '\n' | '\t') || !ch.is_control());
    text.replace('\t', "    ")
}
