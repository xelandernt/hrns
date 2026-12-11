use std::borrow::Cow;
use std::collections::HashMap;

use agent_client_protocol::schema::MaybeUndefined;
use agent_client_protocol::v1::schema::{
    AvailableCommandInput, CompactionStatus, ContentBlock, Cost, CursorAnchor,
    CursorAnchorPosition, CursorUpdate, EmbeddedResourceResource, IdleStopReason, Notice,
    NoticeSeverity, PlanUpdateContent, SessionUpdate, StateUpdate, ToolCallContent,
    ToolCallLocation, ToolCallStatus, ToolKind,
};
use percent_encoding::percent_decode_str;

use crate::highlight::diff::{DetailBlock, plain_text_for_blocks, sanitize_blocks};
use crate::tool_input;

use super::{
    AgentCommand, CompactionEvent, CompactionPhase, CursorAnchorKind, CursorEvent, Event,
    NoticeEvent, NoticeLevel, PlanContent, PlanUpdateEvent, SubagentEvent, SubagentPhase,
    SubagentStreamEvent,
};

fn sanitize_single_line(mut text: String) -> String {
    text.retain(|ch| !ch.is_control());
    text
}

/// Clean a session title from the agent before any view shows it: drop control
/// characters plus bidi overrides and zero-width characters, which could reorder
/// or hide text in the status bar or the terminal window title.
pub(super) fn sanitize_title(mut title: String) -> String {
    title.retain(|ch| {
        !ch.is_control()
            && !matches!(
                ch,
                '\u{061C}'
                    | '\u{200B}'..='\u{200F}'
                    | '\u{202A}'..='\u{202E}'
                    | '\u{2060}'..='\u{2064}'
                    | '\u{2066}'..='\u{2069}'
                    | '\u{FEFF}'
            )
    });
    title.trim().to_owned()
}

fn sanitize_multiline(mut text: String) -> String {
    text.retain(|ch| matches!(ch, '\n' | '\t') || !ch.is_control());
    text.replace('\t', "    ")
}

pub(super) fn format_cost(cost: &Cost) -> Option<String> {
    if !cost.amount.is_finite() {
        return None;
    }
    let currency = sanitize_single_line(cost.currency.clone());
    let currency = currency.trim();
    if currency.is_empty() {
        return None;
    }
    Some(format!("{:.4} {currency}", cost.amount))
}

pub(super) fn parse_notice(notice: Notice) -> Option<NoticeEvent> {
    let title = sanitize_single_line(notice.title);
    if title.trim().is_empty() {
        return None;
    }
    let description = notice
        .description
        .map(sanitize_multiline)
        .filter(|text| !text.trim().is_empty());
    let severity = match notice.severity {
        NoticeSeverity::Warning => NoticeLevel::Warning,
        NoticeSeverity::Error => NoticeLevel::Error,
        // Per ACP session-notices RFD, unknown severities render generically as info.
        NoticeSeverity::Info | NoticeSeverity::Other(_) => NoticeLevel::Info,
        _ => NoticeLevel::Info,
    };
    Some(NoticeEvent {
        severity,
        title,
        description,
    })
}

pub(super) fn parse_cursor_update(update: CursorUpdate) -> CursorEvent {
    let anchor = update.anchor.map(|anchor| match anchor {
        CursorAnchor::UserMessage(anchor) if anchor.position == CursorAnchorPosition::Before => {
            CursorAnchorKind::BeforeUserMessage
        }
        CursorAnchor::AgentMessage(anchor) if anchor.position == CursorAnchorPosition::After => {
            CursorAnchorKind::AfterAgentMessage
        }
        CursorAnchor::ToolCall(anchor) if anchor.position == CursorAnchorPosition::After => {
            CursorAnchorKind::AfterToolCall
        }
        _ => CursorAnchorKind::Other,
    });
    let forkable = match update.capabilities {
        MaybeUndefined::Value(caps) => Some(caps.fork.is_some()),
        MaybeUndefined::Null => Some(false),
        MaybeUndefined::Undefined => None,
    };
    CursorEvent {
        cursor_id: update.cursor_id.to_string(),
        anchor,
        forkable,
    }
}

pub(super) fn text_update(
    update: SessionUpdate,
    tools: &mut HashMap<String, ToolState>,
) -> Option<Event> {
    match update {
        SessionUpdate::UserMessageChunk(chunk) => {
            let message_id = chunk.message_id.map(|id| id.0.to_string());
            let separate_block = !matches!(chunk.content, ContentBlock::Text(_));
            content_text(&chunk.content).map(|text| Event::UserChunk {
                text: text.into_owned(),
                message_id,
                separate_block,
            })
        }
        SessionUpdate::AgentMessageChunk(chunk) => {
            content_text(&chunk.content).map(|text| Event::Chunk(text.into_owned()))
        }
        SessionUpdate::AgentThoughtChunk(chunk) => {
            content_text(&chunk.content).map(|text| Event::Thought(text.into_owned()))
        }
        SessionUpdate::ConfigOptionUpdate(update) => Some(Event::Options(update.config_options)),
        SessionUpdate::AvailableCommandsUpdate(update) => Some(Event::AgentCommands(
            update
                .available_commands
                .into_iter()
                .map(|command| {
                    let input_hint = command.input.and_then(|input| match input {
                        AvailableCommandInput::Unstructured(unstructured) => {
                            Some(unstructured.hint)
                        }
                        _ => None,
                    });
                    AgentCommand {
                        name: command.name,
                        description: command.description,
                        input_hint,
                    }
                })
                .collect(),
        )),
        // Metadata never changes what this update means: a title arriving with
        // `_meta` still updates the title. An update that omits the title field
        // leaves the current title alone instead of clearing it.
        SessionUpdate::SessionInfoUpdate(update) => match update.title {
            MaybeUndefined::Value(title) => {
                let title = sanitize_title(title);
                Some(Event::SessionTitle((!title.is_empty()).then_some(title)))
            }
            MaybeUndefined::Null => Some(Event::SessionTitle(None)),
            MaybeUndefined::Undefined => None,
        },
        SessionUpdate::CurrentModeUpdate(update) => {
            Some(Event::Mode(update.current_mode_id.to_string()))
        }
        SessionUpdate::PlanUpdate(update) => match update.plan {
            PlanUpdateContent::Items(mut items) => {
                for entry in &mut items.entries {
                    entry.content = sanitize_single_line(std::mem::take(&mut entry.content));
                }
                Some(Event::Plan(PlanUpdateEvent::Upsert {
                    id: items.plan_id.to_string(),
                    content: PlanContent::Items(items.entries),
                }))
            }
            PlanUpdateContent::Markdown(markdown) => Some(Event::Plan(PlanUpdateEvent::Upsert {
                id: markdown.plan_id.to_string(),
                content: PlanContent::Markdown {
                    content: sanitize_multiline(markdown.content),
                    path: markdown
                        .path
                        .map(|path| sanitize_single_line(path.to_string_lossy().into_owned())),
                },
            })),
            _ => None,
        },
        SessionUpdate::PlanRemoved(removed) => Some(Event::Plan(PlanUpdateEvent::Removed(
            removed.plan_id.to_string(),
        ))),
        SessionUpdate::UsageUpdate(usage) => Some(Event::Usage {
            context: (usage.size > 0).then_some((usage.used, usage.size)),
            cost: usage.cost.as_ref().and_then(format_cost),
        }),
        SessionUpdate::ToolCall(call) => {
            let id = call.tool_call_id.to_string();
            let exit_code = shell_exit_code(call.meta.as_ref());
            let has_content = !call.content.is_empty();
            let state = ToolState {
                title: call.title,
                name: call.name,
                status: call.status,
                kind: Some(call.kind),
                content: call.content,
                has_content,
                locations: call.locations,
                raw_input: call.raw_input,
                raw_output: call.raw_output,
                exit_code,
            };
            let event = state.event(&id);
            tools.insert(id, state);
            Some(event)
        }
        SessionUpdate::ToolCallUpdate(update) => {
            let id = update.tool_call_id.to_string();
            let state = tools.entry(id.clone()).or_default();
            state.apply(&update);
            Some(state.event(&id))
        }
        SessionUpdate::CompactionUpdate(update) => {
            let status = match update.status {
                CompactionStatus::InProgress => CompactionPhase::InProgress,
                CompactionStatus::Completed => CompactionPhase::Completed,
                CompactionStatus::Failed => CompactionPhase::Failed,
                CompactionStatus::Cancelled => CompactionPhase::Cancelled,
                _ => CompactionPhase::InProgress,
            };
            let (summary, clear_summary) = match update.summary {
                MaybeUndefined::Undefined => (None, false),
                MaybeUndefined::Null => (None, true),
                MaybeUndefined::Value(blocks) if blocks.is_empty() => (None, true),
                MaybeUndefined::Value(blocks) => {
                    let text: String = blocks
                        .iter()
                        .filter_map(content_text)
                        .collect::<Vec<_>>()
                        .join("\n");
                    if text.is_empty() {
                        (None, true)
                    } else {
                        (Some(text), false)
                    }
                }
            };
            let error = match update.error {
                MaybeUndefined::Value(error) if !error.is_empty() => Some(error),
                _ => None,
            };
            let compaction_meta = match update.meta {
                MaybeUndefined::Value(meta) => meta.get("hrns/compaction").cloned(),
                _ => None,
            };
            let meta_str = |key: &str| {
                compaction_meta
                    .as_ref()
                    .and_then(|value| value.get(key))
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_owned)
            };
            let meta_u64 = |key: &str| {
                compaction_meta
                    .as_ref()
                    .and_then(|value| value.get(key))
                    .and_then(serde_json::Value::as_u64)
            };
            Some(Event::Compaction(CompactionEvent {
                id: update.compaction_id.to_string(),
                status,
                summary,
                clear_summary,
                error,
                mode: meta_str("mode"),
                tokens_before: meta_u64("tokens_before"),
                tokens_after: meta_u64("tokens_after"),
                messages_before: meta_u64("messages_before"),
                messages_after: meta_u64("messages_after"),
                focus: meta_str("focus"),
            }))
        }
        SessionUpdate::CompactionSummaryChunk(chunk) => {
            content_text(&chunk.content).map(|text| Event::CompactionSummaryChunk {
                id: chunk.compaction_id.to_string(),
                text: text.into_owned(),
            })
        }
        SessionUpdate::Notice(notice) => parse_notice(notice).map(Event::Notice),
        SessionUpdate::CursorUpdate(update) => Some(Event::Cursor(parse_cursor_update(update))),
        SessionUpdate::SubagentUpdate(update) => {
            let title = match update.title {
                MaybeUndefined::Value(value) if !value.trim().is_empty() => {
                    Some(sanitize_single_line(value))
                }
                _ => None,
            };
            let description = match update.description {
                MaybeUndefined::Value(value) if !value.trim().is_empty() => {
                    Some(sanitize_single_line(value))
                }
                _ => None,
            };
            let can_cancel = match update.capabilities {
                MaybeUndefined::Value(caps) => Some(caps.cancel.is_some()),
                MaybeUndefined::Null => Some(false),
                MaybeUndefined::Undefined => None,
            };
            let state = match update.state {
                MaybeUndefined::Value(state) => Some(map_subagent_state(state)),
                _ => None,
            };
            let hrns_meta = match update.meta {
                MaybeUndefined::Value(meta) => meta.get("hrns/subagent").cloned(),
                _ => None,
            };
            let meta_str = |key: &str| {
                hrns_meta
                    .as_ref()
                    .and_then(|value| value.get(key))
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_owned)
            };
            Some(Event::SubagentUpdated(SubagentEvent {
                session_id: update.session_id.to_string(),
                title,
                description,
                can_cancel,
                state,
                model: meta_str("model"),
                effort: meta_str("effort"),
            }))
        }
        _ => None,
    }
}

fn map_subagent_state(state: StateUpdate) -> SubagentPhase {
    match state {
        StateUpdate::Running(_) => SubagentPhase::Running,
        StateUpdate::RequiresAction(_) => SubagentPhase::RequiresAction,
        StateUpdate::Idle(idle) => match idle.stop_reason {
            Some(IdleStopReason::Cancelled) => SubagentPhase::Cancelled,
            Some(IdleStopReason::Error(err)) => {
                SubagentPhase::Failed(err.error.map(|error| sanitize_single_line(error.message)))
            }
            _ => SubagentPhase::Idle,
        },
        StateUpdate::Unknown(_) | StateUpdate::Other(_) => SubagentPhase::Unknown,
        _ => SubagentPhase::Unknown,
    }
}

pub(super) fn subagent_stream_update(
    child_session_id: &str,
    update: SessionUpdate,
    tools: &mut HashMap<String, ToolState>,
) -> Option<Event> {
    let event = match update {
        SessionUpdate::UserMessageChunk(chunk) => {
            SubagentStreamEvent::UserChunk(content_text(&chunk.content)?.into_owned())
        }
        SessionUpdate::AgentMessageChunk(chunk) => {
            SubagentStreamEvent::Chunk(content_text(&chunk.content)?.into_owned())
        }
        SessionUpdate::AgentThoughtChunk(chunk) => {
            SubagentStreamEvent::Thought(content_text(&chunk.content)?.into_owned())
        }
        SessionUpdate::SessionMessage(message) => {
            let MaybeUndefined::Value(blocks) = message.content else {
                return None;
            };
            let text = blocks
                .iter()
                .filter_map(content_text)
                .collect::<Vec<_>>()
                .join("\n");
            if text.trim().is_empty() {
                return None;
            }
            let incoming = match message.recipient_session_id {
                MaybeUndefined::Value(recipient) => recipient.0.as_ref() == child_session_id,
                _ => match message.sender_session_id {
                    MaybeUndefined::Value(sender) => sender.0.as_ref() != child_session_id,
                    _ => true,
                },
            };
            SubagentStreamEvent::SessionMessage { incoming, text }
        }
        SessionUpdate::SessionMessageChunk(chunk) => {
            SubagentStreamEvent::Chunk(content_text(&chunk.content)?.into_owned())
        }
        SessionUpdate::ToolCall(call) => {
            let id = call.tool_call_id.to_string();
            let exit_code = shell_exit_code(call.meta.as_ref());
            let has_content = !call.content.is_empty();
            let state = ToolState {
                title: call.title,
                name: call.name,
                status: call.status,
                kind: Some(call.kind),
                content: call.content,
                has_content,
                locations: call.locations,
                raw_input: call.raw_input,
                raw_output: call.raw_output,
                exit_code,
            };
            let display = state.display();
            tools.insert(id.clone(), state);
            SubagentStreamEvent::Tool { id, display }
        }
        SessionUpdate::ToolCallUpdate(update) => {
            let id = update.tool_call_id.to_string();
            let state = tools.entry(id.clone()).or_default();
            state.apply(&update);
            SubagentStreamEvent::Tool {
                id,
                display: state.display(),
            }
        }
        SessionUpdate::Notice(notice) => SubagentStreamEvent::Notice(parse_notice(notice)?),
        _ => return None,
    };
    Some(Event::SubagentStream {
        session_id: child_session_id.to_owned(),
        event,
    })
}

pub(super) fn content_text(block: &ContentBlock) -> Option<Cow<'_, str>> {
    match block {
        ContentBlock::Text(text) => Some(text.text.as_str().into()),
        ContentBlock::Image(_) => Some("[image]".into()),
        ContentBlock::Audio(_) => Some("[audio]".into()),
        ContentBlock::ResourceLink(link) => Some(format!("[resource] {}", link.name).into()),
        ContentBlock::Resource(embedded) => {
            let uri = match &embedded.resource {
                EmbeddedResourceResource::TextResourceContents(contents) => contents.uri.as_str(),
                EmbeddedResourceResource::BlobResourceContents(contents) => contents.uri.as_str(),
                _ => "",
            };
            let label = uri
                .rsplit('/')
                .next()
                .filter(|segment| !segment.is_empty())
                .map(|segment| percent_decode_str(segment).decode_utf8_lossy().into_owned())
                .filter(|name| !name.trim().is_empty())
                .map(|name| format!("[Attachment: {}]", sanitize_single_line(name)))
                .unwrap_or_else(|| "[embedded resource]".into());
            Some(label.into())
        }
        _ => None,
    }
}

pub struct ToolDisplay {
    pub title: String,
    pub subject: String,
    pub status: ToolCallStatus,
    pub detail: String,
    pub detail_blocks: Vec<DetailBlock>,
    pub output: String,
    pub preview_output: bool,
    pub shell: bool,
    pub subagent_session_id: Option<String>,
}

impl ToolDisplay {
    pub fn prepare_detail(&mut self) -> Option<usize> {
        for text in [&mut self.detail, &mut self.output] {
            text.retain(|ch| matches!(ch, '\n' | '\t') || !ch.is_control());
            *text = text.trim_end().replace('\t', "    ");
        }
        if !self.shell {
            sanitize_blocks(&mut self.detail_blocks);
            if !self.output.is_empty() {
                self.detail_blocks
                    .push(DetailBlock::Heading("Output".into()));
                self.detail_blocks
                    .push(DetailBlock::Text(self.output.clone()));
            }
            self.detail = plain_text_for_blocks(&self.detail_blocks);
            if self.output.is_empty() {
                return None;
            }
            return Some(self.detail.len().saturating_sub(self.output.len()));
        }
        if self.output.is_empty() {
            return None;
        }
        if self.detail.is_empty() {
            self.detail = std::mem::take(&mut self.output);
            return Some(0);
        }
        self.detail.push('\n');
        self.detail.push_str("Output\n");
        let start = self.detail.len();
        self.detail.push_str(&self.output);
        Some(start)
    }
}

#[derive(Clone, Default)]
pub(super) struct ToolState {
    title: String,
    name: Option<String>,
    status: ToolCallStatus,
    kind: Option<ToolKind>,
    content: Vec<ToolCallContent>,
    has_content: bool,
    locations: Vec<ToolCallLocation>,
    raw_input: Option<serde_json::Value>,
    raw_output: Option<serde_json::Value>,
    exit_code: Option<i64>,
}

impl ToolState {
    pub(super) fn script_source(&self) -> Option<String> {
        if self.tool_name() != "run_code" {
            return None;
        }
        let input = tool_input::decode(self.raw_input.as_ref()?);
        let code = input.get("code")?.as_str()?;
        Some(sanitize_multiline(code.to_owned()))
    }

    pub(super) fn remove_code_excerpt(&mut self) {
        self.content.retain(|part| {
            !matches!(part, ToolCallContent::Content(content)
                if matches!(&content.content, ContentBlock::Text(text)
                    if text.text.starts_with("Possible Python call site\n")))
        });
    }

    pub(super) fn apply(&mut self, update: &agent_client_protocol::v1::schema::ToolCallUpdate) {
        if let Some(title) = &update.fields.title {
            self.title.clone_from(title);
        }
        if let Some(name) = &update.fields.name {
            match &mut self.name {
                Some(existing) => existing.clone_from(name),
                None => self.name = Some(name.clone()),
            }
        }
        if let Some(status) = update.fields.status {
            self.status = status;
        }
        if let Some(kind) = update.fields.kind {
            self.kind = Some(kind);
        }
        if let Some(locations) = &update.fields.locations {
            self.locations.clone_from(locations);
        }
        if let Some(content) = &update.fields.content {
            self.content.clone_from(content);
            self.has_content = true;
        }
        if let Some(raw_input) = &update.fields.raw_input {
            self.raw_input = Some(raw_input.clone());
        }
        if let Some(raw_output) = &update.fields.raw_output {
            self.raw_output = Some(raw_output.clone());
        }
        if let Some(exit_code) = shell_exit_code(update.meta.as_ref()) {
            self.exit_code = Some(exit_code);
        }
    }

    fn tool_name(&self) -> &str {
        self.name
            .as_deref()
            .filter(|name| !name.is_empty())
            .unwrap_or(&self.title)
    }

    fn event(&self, id: &str) -> Event {
        Event::Tool {
            id: id.to_owned(),
            display: self.display(),
        }
    }

    pub(super) fn display(&self) -> ToolDisplay {
        let decoded = self.raw_input.as_ref().map(tool_input::decode);
        let input = decoded.as_deref().unwrap_or(&serde_json::Value::Null);
        let has_diff = self
            .content
            .iter()
            .any(|part| matches!(part, ToolCallContent::Diff(_)));
        let tool_name = self.tool_name();
        let presentation = tool_input::present(tool_name, input, has_diff);
        if presentation.is_none() && self.is_shell(input) {
            return self.shell_display(input);
        }
        let (title, subject, arguments) = if let Some(presentation) = presentation {
            (
                presentation.title.to_owned(),
                presentation.summary,
                presentation.detail,
            )
        } else {
            let (title, subject) = self.summary(input);
            let arguments = match input {
                serde_json::Value::Null => Vec::new(),
                serde_json::Value::Object(values) if values.is_empty() => Vec::new(),
                _ if input.get("truncated").and_then(serde_json::Value::as_bool) == Some(true) => {
                    let text = tool_input::text(input, "preview").map_or_else(
                        || tool_input::pretty_value(input),
                        |preview| format!("… Input truncated\n{preview}"),
                    );
                    vec![DetailBlock::Text(text)]
                }
                _ => vec![DetailBlock::Text(tool_input::pretty_value(input))],
            };
            (title, subject, arguments)
        };
        let subagent_session_id = self.content.iter().find_map(|part| match part {
            ToolCallContent::Session(session) => Some(session.session_id.to_string()),
            _ => None,
        });
        let (detail_blocks, output) = self.detail(arguments);
        ToolDisplay {
            title,
            subject,
            status: self.status,
            detail: String::new(),
            detail_blocks,
            output,
            preview_output: self.status == ToolCallStatus::Failed
                || matches!(self.kind, Some(ToolKind::Read | ToolKind::Search))
                || matches!(
                    tool_name,
                    "read_file"
                        | "read_text_file"
                        | "list_files"
                        | "list_directory"
                        | "glob"
                        | "grep"
                        | "search_files"
                        | "find_files"
                        | "delegate_task"
                        | "Task"
                        | "task"
                        | "spawn_agent"
                ),
            shell: false,
            subagent_session_id,
        }
    }

    fn is_shell(&self, input: &serde_json::Value) -> bool {
        matches!(
            self.tool_name(),
            "shell" | "bash" | "terminal" | "execute" | "run_command"
        ) || (self.kind == Some(ToolKind::Execute)
            && (tool_input::text(input, "command").is_some()
                || (self.name.is_none() && self.title.starts_with("Run "))))
    }

    fn shell_display(&self, input: &serde_json::Value) -> ToolDisplay {
        let (_, fallback) = self.summary(input);
        let command = tool_input::text(input, "command").unwrap_or(&fallback);
        let mut arguments =
            tool_input::fields(input, &[("mode", "Mode"), ("timeout", "Timeout (seconds)")]);
        let summary = tool_input::preview(command);
        if summary != command {
            arguments = if arguments.is_empty() {
                format!("Command\n{command}")
            } else {
                format!("Command\n{command}\n{arguments}")
            };
        }
        let content: Vec<_> = self
            .content
            .iter()
            .filter_map(|part| match part {
                ToolCallContent::Content(content) => content_text(&content.content),
                ToolCallContent::Terminal(terminal) => {
                    Some(format!("Terminal {}", terminal.terminal_id).into())
                }
                _ => None,
            })
            .collect();
        let output = if self.has_content {
            content.join("\n")
        } else {
            self.raw_output
                .as_ref()
                .map_or_else(String::new, tool_input::pretty_value)
        };
        let status = self.status;
        let title = match status {
            ToolCallStatus::Pending => "Queued",
            ToolCallStatus::InProgress => "Running",
            ToolCallStatus::Failed if self.exit_code.is_none() => "Failed",
            _ => "Ran",
        };
        let subject = match self.exit_code {
            Some(code) if code != 0 => format!("{summary}  (exit {code})"),
            _ => summary,
        };
        ToolDisplay {
            title: title.into(),
            subject,
            status,
            detail: arguments,
            detail_blocks: Vec::new(),
            output,
            preview_output: true,
            shell: true,
            subagent_session_id: None,
        }
    }

    fn summary(&self, arguments: &serde_json::Value) -> (String, String) {
        let verb = match self.kind {
            Some(ToolKind::Read) => "Read",
            Some(ToolKind::Edit) => "Edit",
            Some(ToolKind::Delete) => "Delete",
            Some(ToolKind::Move) => "Move",
            Some(ToolKind::Search) => "Search",
            Some(ToolKind::Execute) => "Run",
            Some(ToolKind::Think) => "Think",
            Some(ToolKind::Fetch) => "Fetch",
            Some(ToolKind::SwitchMode) => "Switch mode",
            _ => "",
        };
        let location = self.locations.first().map(|location| {
            let mut path = location.path.display().to_string();
            if let Some(line) = location.line {
                path.push_str(&format!(":{line}"));
            }
            if self.locations.len() > 1 {
                path.push_str(&format!(" (+{})", self.locations.len() - 1));
            }
            path
        });
        let input = [
            "command",
            "path",
            "file_path",
            "query",
            "pattern",
            "url",
            "target",
            "command_id",
        ]
        .into_iter()
        .find_map(|key| tool_input::text(arguments, key));
        let inferred = match self.tool_name() {
            "read_file" | "read_text_file" => "Read",
            "write_file" | "write_text_file" | "edit_file" | "apply_patch" | "apply_changes" => {
                "Edit"
            }
            "list_files" | "list_directory" => "List",
            "grep" | "glob" | "search_files" | "find_files" => "Search",
            "shell" | "bash" | "terminal" | "execute" | "run_command" => "Run",
            _ => "",
        };
        let verb = if verb.is_empty() { inferred } else { verb };
        if verb.is_empty() {
            (
                if self.title.is_empty() {
                    "Tool call".into()
                } else {
                    self.title.clone()
                },
                location
                    .or_else(|| input.map(str::to_owned))
                    .unwrap_or_default(),
            )
        } else {
            let subject = if !self.title.is_empty() && self.title.contains(' ') {
                let (leading, remainder) = self.title.split_once(' ').unwrap_or((&self.title, ""));
                if leading.eq_ignore_ascii_case(verb) {
                    remainder.to_owned()
                } else {
                    self.title.clone()
                }
            } else {
                location
                    .or_else(|| input.map(str::to_owned))
                    .or_else(|| {
                        (inferred.is_empty()
                            && !self.title.is_empty()
                            && !self.title.eq_ignore_ascii_case(verb))
                        .then(|| self.title.clone())
                    })
                    .unwrap_or_default()
            };
            (verb.into(), subject)
        }
    }

    fn detail(&self, arguments: Vec<DetailBlock>) -> (Vec<DetailBlock>, String) {
        let mut changes = Vec::new();
        let mut output = Vec::new();
        for content in &self.content {
            match content {
                ToolCallContent::Content(content) => {
                    if let Some(text) = content_text(&content.content) {
                        output.push(text);
                    }
                }
                ToolCallContent::Diff(diff) => {
                    let path = diff.path.display().to_string();
                    changes.push(DetailBlock::Subheading(path.clone()));
                    changes.push(DetailBlock::FileDiff {
                        path,
                        old: diff.old_text.clone(),
                        new: diff.new_text.clone(),
                    });
                }
                ToolCallContent::Terminal(terminal) => {
                    output.push(format!("Terminal {}", terminal.terminal_id).into());
                }
                _ => {}
            }
        }
        if output.is_empty()
            && let Some(raw) = self.raw_output.as_ref().filter(|v| !v.is_null())
        {
            output.push(tool_input::pretty_value(raw).into());
        }
        let mut blocks = Vec::new();
        if !arguments.is_empty() {
            blocks.push(DetailBlock::Heading("Arguments".into()));
            blocks.extend(arguments);
        }
        if !changes.is_empty() {
            blocks.push(DetailBlock::Heading("Changes".into()));
            blocks.extend(changes);
        }
        (blocks, output.join("\n"))
    }
}

fn shell_exit_code(meta: Option<&agent_client_protocol::v1::schema::Meta>) -> Option<i64> {
    meta?.get("hrns/shell/exit_code")?.as_i64()
}

pub fn status_label(status: ToolCallStatus) -> &'static str {
    match status {
        ToolCallStatus::Pending => "pending",
        ToolCallStatus::InProgress => "running",
        ToolCallStatus::Completed => "done",
        ToolCallStatus::Failed => "failed",
        _ => "unknown",
    }
}
