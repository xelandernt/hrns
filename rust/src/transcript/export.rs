use std::fmt::Write as _;
use std::path::Path;

use agent_client_protocol::v1::schema::ToolCallStatus;

use crate::highlight::diff::{DetailBlock, DiffEntry, unified_diff_rows};

use super::Transcript;
use super::entry::{Entry, Role};

impl Transcript {
    /// Render the conversation (user prompts, agent replies, thoughts, and full tool calls)
    /// as Markdown, returning `None` if there are no conversation entries yet.
    pub(crate) fn export_markdown(&self, title: Option<&str>) -> Option<String> {
        let mut out = String::new();
        let mut wrote_any = false;

        if let Some(title) = title.map(single_line).filter(|t| !t.is_empty()) {
            let _ = writeln!(out, "# {title}");
        }

        for entry in &self.entries {
            match entry.role {
                Role::User => {
                    if entry.text.trim().is_empty() {
                        continue;
                    }
                    push_section(&mut out, "## User", &entry.text);
                    wrote_any = true;
                }
                Role::Agent => {
                    if entry.text.trim().is_empty() {
                        continue;
                    }
                    push_section(&mut out, "## Agent", &entry.text);
                    wrote_any = true;
                }
                Role::Thought => {
                    let body = entry.text.trim();
                    if body.is_empty() {
                        continue;
                    }
                    push_section(&mut out, "### Reasoning", body);
                    wrote_any = true;
                }
                Role::Tool => {
                    push_tool_section(&mut out, entry);
                    wrote_any = true;
                }
                Role::Diff => {
                    push_diff_section(&mut out, entry);
                    wrote_any = true;
                }
                Role::Compaction | Role::Command(_) | Role::Note | Role::Warning | Role::Error => {}
            }
        }

        if !wrote_any {
            return None;
        }
        if !out.ends_with('\n') {
            out.push('\n');
        }
        Some(out)
    }
}

fn push_section(out: &mut String, heading: &str, body: &str) {
    push_blank_line(out);
    out.push_str(heading);
    out.push('\n');
    let body = body.trim_end();
    if !body.is_empty() {
        out.push('\n');
        out.push_str(body);
        out.push('\n');
    }
}

fn push_tool_section(out: &mut String, entry: &Entry) {
    push_blank_line(out);
    let mut heading = single_line(&entry.text);
    // The transcript shows an unfinished or failed call by its marker; the export says so.
    if let Some(status) = entry
        .tool_status
        .filter(|status| *status != ToolCallStatus::Completed)
    {
        if !heading.is_empty() {
            heading.push_str(" · ");
        }
        heading.push_str(crate::acp::status_label(status));
    }
    if heading.is_empty() {
        out.push_str("### Tool\n");
    } else {
        let _ = writeln!(out, "### Tool: {heading}");
    }
    if let Some(summary) = entry.tool.as_ref().and_then(|tool| tool.summary.as_deref()) {
        let _ = write!(out, "\n{summary}\n");
    }

    if !entry.detail_blocks.is_empty() {
        for block in &entry.detail_blocks {
            push_detail_block(out, block);
        }
    } else if let Some(detail) = entry
        .detail
        .as_deref()
        .map(str::trim_end)
        .filter(|detail| !detail.is_empty())
    {
        out.push('\n');
        push_fenced(out, "", detail);
    }
}

fn push_diff_section(out: &mut String, entry: &Entry) {
    push_blank_line(out);
    let heading = single_line(&entry.text);
    if heading.is_empty() {
        out.push_str("### Diff\n");
    } else {
        let _ = writeln!(out, "### Diff: {heading}");
    }
    for block in &entry.detail_blocks {
        push_detail_block(out, block);
    }
}

fn single_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn push_detail_block(out: &mut String, block: &DetailBlock) {
    match block {
        DetailBlock::Heading(text) => {
            let text = text.trim();
            if !text.is_empty() {
                let _ = write!(out, "\n#### {text}\n");
            }
        }
        DetailBlock::Subheading(text) => {
            let text = text.trim();
            if !text.is_empty() {
                let _ = write!(out, "\n**{text}**\n");
            }
        }
        DetailBlock::Text(text) => {
            let text = text.trim_end();
            if !text.is_empty() {
                out.push('\n');
                push_fenced(out, "", text);
            }
        }
        DetailBlock::Json(text) => {
            let text = text.trim_end();
            if !text.is_empty() {
                out.push('\n');
                push_fenced(out, "json", text);
            }
        }
        DetailBlock::FileContent { path, content } => {
            let content = content.trim_end();
            if !content.is_empty() {
                out.push('\n');
                push_fenced(out, fence_lang(path), content);
            }
        }
        DetailBlock::Gap => {}
        DetailBlock::FileDiff { .. } | DetailBlock::DiffRows { .. } => {
            let computed;
            let rows = match block {
                DetailBlock::FileDiff { old, new, .. } => {
                    computed = unified_diff_rows(old.as_deref(), new);
                    computed.as_slice()
                }
                DetailBlock::DiffRows { rows, .. } => rows.as_slice(),
                _ => return,
            };
            if rows.is_empty() {
                return;
            }
            let mut diff = String::new();
            for row in rows {
                match row {
                    DiffEntry::Context(line) => {
                        let _ = writeln!(diff, " {line}");
                    }
                    DiffEntry::Delete(line) => {
                        let _ = writeln!(diff, "-{line}");
                    }
                    DiffEntry::Insert(line) => {
                        let _ = writeln!(diff, "+{line}");
                    }
                    DiffEntry::Separator => {
                        diff.push_str("...\n");
                    }
                }
            }
            out.push('\n');
            push_fenced(out, "diff", diff.trim_end_matches('\n'));
        }
    }
}

fn push_blank_line(out: &mut String) {
    if !out.is_empty() {
        if !out.ends_with('\n') {
            out.push('\n');
        }
        out.push('\n');
    }
}

fn push_fenced(out: &mut String, lang: &str, content: &str) {
    let fence = fence_for(content);
    let _ = writeln!(out, "{fence}{lang}");
    out.push_str(content);
    if !content.ends_with('\n') {
        out.push('\n');
    }
    let _ = writeln!(out, "{fence}");
}

fn fence_for(content: &str) -> String {
    let mut longest = 0usize;
    let mut current = 0usize;
    for byte in content.bytes() {
        if byte == b'`' {
            current += 1;
            longest = longest.max(current);
        } else {
            current = 0;
        }
    }
    "`".repeat(longest.max(2) + 1)
}

fn fence_lang(path: &str) -> &str {
    Path::new(path)
        .extension()
        .and_then(|ext| ext.to_str())
        .filter(|ext| ext.bytes().all(|b| b.is_ascii_alphanumeric()))
        .unwrap_or("")
}
