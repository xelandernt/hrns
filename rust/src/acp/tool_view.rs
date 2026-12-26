//! Lays a tool call out as a `Name(arguments)` header, a short collapsed result and the
//! blocks an expanded row or the approval prompt shows.

use agent_client_protocol::v1::schema::{ToolCallStatus, ToolKind};

use crate::highlight::MAX_HIGHLIGHT_BYTES;
use crate::highlight::diff::{DetailBlock, DiffEntry, sanitize_blocks, unified_diff_rows};
use crate::tool_input::{self, count_label};

/// A tool call as the agent reported it, before it is laid out for a view.
pub struct ToolDisplay {
    /// Tool name written before the parentheses, such as `Read` or `Bash`.
    pub name: String,
    /// Everything inside the parentheses, in full.
    pub arguments: String,
    pub status: ToolCallStatus,
    pub kind: Option<ToolKind>,
    pub shell: bool,
    /// Whether the command outlived its call and runs, or ran, in the background.
    pub background: bool,
    /// Whether the call's result is its file changes, so that once it has finished the
    /// text it printed is left out.
    pub edit: bool,
    /// Argument content that is too large for the header, such as a script.
    pub input: Vec<DetailBlock>,
    /// File diffs the call makes.
    pub changes: Vec<DetailBlock>,
    pub output: String,
    /// Result line that the output does not carry itself, such as an exit code.
    pub summary: Option<String>,
    /// Output lines a collapsed row shows before its line counter.
    pub preview_lines: usize,
    pub subagent_session_id: Option<String>,
}

/// A tool call laid out for the transcript and the approval prompt.
pub struct ToolView {
    /// The whole call as `Name(arguments)`.
    pub header: String,
    pub status: ToolCallStatus,
    pub kind: Option<ToolKind>,
    pub shell: bool,
    /// Whether the command outlived its call and runs, or ran, in the background.
    pub background: bool,
    /// Whether the call runs a subagent, which may outlive the turn.
    pub subagent: bool,
    /// Everything an expanded row and the approval prompt show.
    pub blocks: Vec<DetailBlock>,
    /// The few result lines a collapsed row shows.
    pub preview: Vec<DetailBlock>,
    pub summary: Option<String>,
    /// Lines the result holds.
    pub total_lines: usize,
    /// Lines of the result that `preview` shows.
    pub preview_lines: usize,
}

/// Changed diff rows a collapsed edit shows before its line counter.
const DIFF_PREVIEW_ROWS: usize = 4;
/// Output lines a collapsed failed call shows, whatever the tool.
const FAILURE_PREVIEW_LINES: usize = 2;
/// Longest JSON output that stays on one line instead of being pretty-printed.
const JSON_INLINE_CHARS: usize = 72;
/// Characters of a long JSON output that a collapsed row may show.
const JSON_PREVIEW_CHARS: usize = 400;

fn sanitize_text(text: &mut String) {
    text.retain(|ch| matches!(ch, '\n' | '\t') || !ch.is_control());
    *text = text.trim_end().replace('\t', "    ");
}

/// Output that is a JSON object or array, laid out for highlighting.
struct JsonOutput {
    text: String,
    /// The start of the value on one line, for the collapsed row of a long value.
    preview: Option<String>,
}

/// Recognise JSON output. It is put on one line when short and pretty-printed when long,
/// but only if that changes nothing except whitespace: a value that would come back
/// different, such as an integer too large to keep exactly, is shown as the tool wrote it.
fn json_output(output: &str) -> Option<JsonOutput> {
    if !output.starts_with(['{', '[']) || output.len() > MAX_HIGHLIGHT_BYTES {
        return None;
    }
    let value: serde_json::Value = serde_json::from_str(output).ok()?;
    let compact = serde_json::to_string(&value).ok()?;
    if compact != without_json_whitespace(output) {
        return Some(JsonOutput {
            text: output.to_owned(),
            preview: None,
        });
    }
    if compact.chars().count() <= JSON_INLINE_CHARS {
        return Some(JsonOutput {
            text: compact,
            preview: None,
        });
    }
    Some(JsonOutput {
        text: serde_json::to_string_pretty(&value).ok()?,
        preview: Some(compact.chars().take(JSON_PREVIEW_CHARS).collect()),
    })
}

/// `json` without the whitespace between its tokens.
fn without_json_whitespace(json: &str) -> String {
    let mut out = String::with_capacity(json.len());
    let mut in_string = false;
    let mut escaped = false;
    for ch in json.chars() {
        if in_string {
            out.push(ch);
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_string = false;
            }
        } else if !ch.is_ascii_whitespace() {
            in_string = ch == '"';
            out.push(ch);
        }
    }
    out
}

struct DiffPreview {
    blocks: Vec<DetailBlock>,
    additions: usize,
    removals: usize,
    /// Whether every diff adds a whole file and removes nothing.
    new_content: bool,
}

fn diff_preview(changes: &[DetailBlock]) -> DiffPreview {
    let mut preview = DiffPreview {
        blocks: Vec::new(),
        additions: 0,
        removals: 0,
        new_content: true,
    };
    let mut shown = 0;
    for block in changes {
        let DetailBlock::FileDiff { path, old, new } = block else {
            continue;
        };
        preview.new_content &= old.as_deref().is_none_or(str::is_empty);
        let mut rows = Vec::new();
        for row in unified_diff_rows(old.as_deref(), new) {
            match row {
                DiffEntry::Insert(_) => preview.additions += 1,
                DiffEntry::Delete(_) => preview.removals += 1,
                DiffEntry::Context(_) | DiffEntry::Separator => continue,
            }
            if shown < DIFF_PREVIEW_ROWS {
                shown += 1;
                rows.push(row);
            }
        }
        if !rows.is_empty() {
            preview.blocks.push(DetailBlock::DiffRows {
                path: path.clone(),
                rows,
            });
        }
    }
    preview
}

/// Label each file of a multi-file change and separate several diffs of one file.
fn arrange_changes(changes: Vec<DetailBlock>) -> Vec<DetailBlock> {
    let path_of = |block: &DetailBlock| match block {
        DetailBlock::FileDiff { path, .. } => Some(path.clone()),
        _ => None,
    };
    let first = changes.iter().find_map(path_of);
    let several_files = changes
        .iter()
        .filter_map(path_of)
        .any(|path| Some(&path) != first.as_ref());
    let mut arranged = Vec::with_capacity(changes.len() * 2);
    let mut previous: Option<String> = None;
    for block in changes {
        if let Some(path) = path_of(&block) {
            if previous.as_ref() == Some(&path) {
                arranged.push(DetailBlock::Text("···".into()));
            } else if several_files {
                arranged.push(DetailBlock::Subheading(path.clone()));
            }
            previous = Some(path);
        }
        arranged.push(block);
    }
    arranged
}

impl ToolDisplay {
    /// The whole call as `Name(arguments)`.
    pub fn header(&self) -> String {
        if self.arguments.is_empty() {
            self.name.clone()
        } else {
            format!("{}({})", self.name, self.arguments)
        }
    }

    /// The call on one line, cut short when it is long.
    pub fn label(&self) -> String {
        let header = self.header();
        short_header(&header).unwrap_or(header)
    }

    pub fn into_view(mut self) -> ToolView {
        let header = self.header();
        sanitize_text(&mut self.output);
        sanitize_blocks(&mut self.input);
        sanitize_blocks(&mut self.changes);
        let failed = self.status == ToolCallStatus::Failed;
        let diffs = diff_preview(&self.changes);
        let has_changes = diffs.additions + diffs.removals > 0;
        // A finished edit is its diff; what the tool printed only matters when it failed.
        if self.edit && has_changes && self.status == ToolCallStatus::Completed {
            self.output.clear();
        }
        let json = json_output(&self.output);
        let output = json.as_ref().map_or(&self.output, |json| &json.text);
        let output_block = |text: String| {
            if json.is_some() {
                DetailBlock::Json(text)
            } else {
                DetailBlock::Text(text)
            }
        };

        let (preview, total_lines, preview_lines) = if has_changes && (!failed || output.is_empty())
        {
            let total = diffs.additions + diffs.removals;
            if diffs.new_content {
                (Vec::new(), total, 0)
            } else {
                self.summary = Some(format!(
                    "{}, {}",
                    count_label(diffs.additions, "addition", "additions"),
                    count_label(diffs.removals, "removal", "removals"),
                ));
                (diffs.blocks, total, total.min(DIFF_PREVIEW_ROWS))
            }
        } else {
            let total = output.lines().count();
            let wanted = if failed {
                self.preview_lines.max(FAILURE_PREVIEW_LINES)
            } else if total == 1 {
                // A one-line result says more than a count of it.
                1
            } else {
                self.preview_lines
            };
            let shown = wanted.min(total);
            match json.as_ref().and_then(|json| json.preview.as_ref()) {
                _ if shown == 0 => (Vec::new(), total, 0),
                // The opening brackets of pretty-printed JSON say nothing, so a long
                // value previews as the start of its one-line form.
                Some(compact) => (vec![DetailBlock::Json(compact.clone())], total, 1),
                None if self.background && total > shown => {
                    // A command that keeps writing is best judged by its latest output.
                    let hidden = total - shown;
                    let mut lines = vec![format!(
                        "… +{}",
                        count_label(hidden, "earlier line", "earlier lines")
                    )];
                    lines.extend(output.lines().skip(hidden).map(str::to_owned));
                    (vec![output_block(lines.join("\n"))], total, total)
                }
                None => {
                    let lines: Vec<&str> = output.lines().take(shown).collect();
                    (vec![output_block(lines.join("\n"))], total, shown)
                }
            }
        };

        let mut blocks = self.input;
        for section in [
            arrange_changes(self.changes),
            if output.is_empty() {
                Vec::new()
            } else {
                vec![output_block(output.to_owned())]
            },
        ] {
            if section.is_empty() {
                continue;
            }
            if !blocks.is_empty() {
                blocks.push(DetailBlock::Gap);
            }
            blocks.extend(section);
        }

        ToolView {
            header,
            status: self.status,
            kind: self.kind,
            subagent: self.subagent_session_id.is_some(),
            shell: self.shell,
            background: self.background,
            blocks,
            preview,
            summary: self.summary,
            total_lines,
            preview_lines,
        }
    }
}

/// Collapse a long or multi-line header to one cut-off line, or `None` when it already fits.
pub fn short_header(header: &str) -> Option<String> {
    let mut short = tool_input::preview(header);
    if short == header {
        return None;
    }
    if header.ends_with(')') && short.ends_with('…') {
        short.push(')');
    }
    Some(short)
}
