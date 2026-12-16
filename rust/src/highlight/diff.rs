//! Structured tool detail blocks and syntax-highlighted unified diff rendering.

use std::ops::Range;

use diffy::{DiffOptions, Line as DiffLine};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};

use super::{
    MAX_HIGHLIGHT_BYTES, MAX_HIGHLIGHT_LINES, find_syntax_by_path, highlight_lines,
    strip_line_ending, wrap_spans,
};
use crate::theme::Palette;

/// Skip Myers diffing above this byte count to avoid stalling the UI thread.
const MAX_DIFF_BYTES: usize = 256 * 1024;
/// Skip Myers diffing above this line count per side.
const MAX_DIFF_LINES: usize = 4_000;

/// Typed representation of a tool's detail sections so rendering never has to
/// guess file paths or diff boundaries from flattened plain text.
#[derive(Clone, Debug)]
pub(crate) enum DetailBlock {
    /// Section heading inside a subagent card, such as `"Steps"`.
    Heading(String),
    /// Emphasized sub-header such as a file path (`"src/main.rs"`).
    Subheading(String),
    /// Plain muted text (tool output, question lists, etc.).
    Text(String),
    /// Syntax-highlighted JSON output.
    Json(String),
    /// Syntax-highlighted file contents (e.g. a `run_code` script).
    FileContent { path: String, content: String },
    /// Syntax-highlighted unified diff between `old` and `new`.
    FileDiff {
        path: String,
        old: Option<String>,
        new: String,
    },
    /// Diff rows that were already computed, such as a collapsed preview.
    DiffRows { path: String, rows: Vec<DiffEntry> },
    /// Blank row separating a tool's input from its result.
    Gap,
}

impl DetailBlock {
    /// Append a searchable plain-text representation of this block to `out`.
    pub(crate) fn push_plain_text(&self, out: &mut String) {
        let mut append = |text: &str| {
            if text.is_empty() {
                return;
            }
            if !out.is_empty() {
                out.push('\n');
            }
            out.push_str(text);
        };
        match self {
            Self::Heading(text) | Self::Subheading(text) | Self::Text(text) | Self::Json(text) => {
                append(text);
            }
            Self::FileContent { content, .. } => append(content),
            Self::FileDiff { old, new, .. } => {
                for row in unified_diff_rows(old.as_deref(), new) {
                    append(&row.plain_text());
                }
            }
            Self::DiffRows { rows, .. } => {
                for row in rows {
                    append(&row.plain_text());
                }
            }
            Self::Gap => {}
        }
    }
}

/// Flatten a slice of detail blocks into a single searchable string whose line
/// offsets align with `render_detail_blocks`.
pub(crate) fn plain_text_for_blocks(blocks: &[DetailBlock]) -> String {
    let mut out = String::new();
    for block in blocks {
        block.push_plain_text(&mut out);
    }
    out
}

/// Sanitize control characters and expand tabs across a list of detail blocks.
pub(crate) fn sanitize_blocks(blocks: &mut [DetailBlock]) {
    let clean = |text: &mut String| {
        text.retain(|ch| matches!(ch, '\n' | '\t') || !ch.is_control());
        *text = text.trim_end().replace('\t', "    ");
    };
    for block in blocks {
        match block {
            DetailBlock::Heading(text)
            | DetailBlock::Subheading(text)
            | DetailBlock::Text(text)
            | DetailBlock::Json(text) => clean(text),
            DetailBlock::FileContent { path, content } => {
                clean(path);
                clean(content);
            }
            DetailBlock::FileDiff { path, old, new } => {
                clean(path);
                if let Some(old) = old {
                    clean(old);
                }
                clean(new);
            }
            DetailBlock::DiffRows { path, rows } => {
                clean(path);
                for row in rows {
                    match row {
                        DiffEntry::Context(text)
                        | DiffEntry::Delete(text)
                        | DiffEntry::Insert(text) => clean(text),
                        DiffEntry::Separator => {}
                    }
                }
            }
            DetailBlock::Gap => {}
        }
    }
}

/// One rendered terminal row of a tool's detail blocks.
pub(crate) struct DetailRow {
    /// Byte range of this row in `plain_text_for_blocks`.
    pub(crate) source: Range<usize>,
    pub(crate) line: Line<'static>,
    /// Whether this row continues a source line that was too wide for one row.
    pub(crate) continuation: bool,
}

/// Render a sequence of structured `DetailBlock`s into styled rows for expanded
/// transcript tool details, collapsed previews and the approval overlay.
pub(crate) fn render_detail_blocks(
    blocks: &[DetailBlock],
    width: usize,
    palette: &Palette,
) -> Vec<DetailRow> {
    let width = width.max(1);
    let mut out = Vec::new();
    let mut byte_cursor = 0usize;
    let muted = Style::default().fg(palette.muted);

    for block in blocks {
        match block {
            DetailBlock::Heading(text) => {
                let style = Style::default()
                    .fg(palette.accent)
                    .add_modifier(Modifier::BOLD);
                push_plain_wrapped(&mut out, text, &mut byte_cursor, width, style);
            }
            DetailBlock::Subheading(text) => {
                let style = Style::default()
                    .fg(palette.foreground)
                    .add_modifier(Modifier::BOLD);
                push_plain_wrapped(&mut out, text, &mut byte_cursor, width, style);
            }
            DetailBlock::Text(text) => {
                push_plain_wrapped(&mut out, text, &mut byte_cursor, width, muted);
            }
            DetailBlock::Json(text) => {
                let code = CodeStyle {
                    path: "output.json",
                    fallback: muted,
                    background: None,
                };
                render_code(&mut out, text, &mut byte_cursor, width, &code, palette);
            }
            DetailBlock::FileContent { path, content } => {
                let code = CodeStyle {
                    path,
                    fallback: Style::default().fg(palette.foreground),
                    background: Some(palette.surface),
                };
                render_code(&mut out, content, &mut byte_cursor, width, &code, palette);
            }
            DetailBlock::FileDiff { path, old, new } => {
                let rows = unified_diff_rows(old.as_deref(), new);
                render_diff_rows(&mut out, path, &rows, &mut byte_cursor, width, palette);
            }
            DetailBlock::DiffRows { path, rows } => {
                render_diff_rows(&mut out, path, rows, &mut byte_cursor, width, palette);
            }
            DetailBlock::Gap => {
                if !out.is_empty() {
                    out.push(DetailRow {
                        source: byte_cursor..byte_cursor,
                        line: Line::default(),
                        continuation: false,
                    });
                }
            }
        }
    }

    out
}

#[derive(Clone, Debug)]
pub(crate) enum DiffEntry {
    Context(String),
    Delete(String),
    Insert(String),
    Separator,
}

impl DiffEntry {
    fn plain_text(&self) -> String {
        match self {
            Self::Context(text) => format!("  {text}"),
            Self::Delete(text) => format!("- {text}"),
            Self::Insert(text) => format!("+ {text}"),
            Self::Separator => "···".to_owned(),
        }
    }
}

pub(crate) fn unified_diff_rows(old: Option<&str>, new: &str) -> Vec<DiffEntry> {
    let Some(old) = old.filter(|text| !text.is_empty()) else {
        return new
            .split_inclusive('\n')
            .map(|line| DiffEntry::Insert(strip_line_ending(line).to_owned()))
            .collect();
    };
    if new.is_empty() {
        return old
            .split_inclusive('\n')
            .map(|line| DiffEntry::Delete(strip_line_ending(line).to_owned()))
            .collect();
    }

    // Guard Myers diff against huge files so the UI thread stays responsive.
    if old.len().saturating_add(new.len()) > MAX_DIFF_BYTES
        || old.lines().count() > MAX_DIFF_LINES
        || new.lines().count() > MAX_DIFF_LINES
    {
        let mut rows = Vec::new();
        for line in old.split_inclusive('\n') {
            rows.push(DiffEntry::Delete(strip_line_ending(line).to_owned()));
        }
        for line in new.split_inclusive('\n') {
            rows.push(DiffEntry::Insert(strip_line_ending(line).to_owned()));
        }
        return rows;
    }

    let patch = DiffOptions::new().set_context_len(3).create_patch(old, new);
    let hunks = patch.hunks();
    if hunks.is_empty() {
        return new
            .split_inclusive('\n')
            .map(|line| DiffEntry::Context(strip_line_ending(line).to_owned()))
            .collect();
    }

    let mut rows = Vec::new();
    for (index, hunk) in hunks.iter().enumerate() {
        if index > 0 {
            rows.push(DiffEntry::Separator);
        }
        for line in hunk.lines() {
            match line {
                DiffLine::Context(text) => {
                    rows.push(DiffEntry::Context(strip_line_ending(text).to_owned()));
                }
                DiffLine::Delete(text) => {
                    rows.push(DiffEntry::Delete(strip_line_ending(text).to_owned()));
                }
                DiffLine::Insert(text) => {
                    rows.push(DiffEntry::Insert(strip_line_ending(text).to_owned()));
                }
            }
        }
    }
    rows
}

/// How a block of code is highlighted and what it falls back to.
struct CodeStyle<'a> {
    /// Path whose extension selects the syntax.
    path: &'a str,
    /// Style for code that has no syntax or exceeds the highlighting limits.
    fallback: Style,
    background: Option<Color>,
}

fn render_code(
    out: &mut Vec<DetailRow>,
    content: &str,
    byte_cursor: &mut usize,
    width: usize,
    code: &CodeStyle<'_>,
    palette: &Palette,
) {
    if content.is_empty() {
        return;
    }
    let raw_lines: Vec<&str> = content
        .split('\n')
        .map(|line| line.strip_suffix('\r').unwrap_or(line))
        .collect();

    let highlighted = find_syntax_by_path(code.path)
        .and_then(|syntax| highlight_lines(content, syntax, palette.is_light))
        .filter(|lines| lines.len() == raw_lines.len());

    for (index, raw_line) in raw_lines.iter().enumerate() {
        let start = *byte_cursor;
        let end = start + raw_line.len();
        *byte_cursor = end + 1;

        let mut base_spans = highlighted.as_ref().map_or_else(
            || vec![Span::styled((*raw_line).to_owned(), code.fallback)],
            |lines| lines[index].clone(),
        );
        if let Some(bg) = code.background {
            for span in &mut base_spans {
                span.style = span.style.bg(bg);
            }
        }

        for (wrap_idx, row_spans) in wrap_spans(&base_spans, width).into_iter().enumerate() {
            let mut line = Line::from(row_spans);
            if let Some(bg) = code.background {
                line = line.style(Style::default().bg(bg));
            }
            out.push(DetailRow {
                source: start..end,
                line,
                continuation: wrap_idx > 0,
            });
        }
    }
}

fn render_diff_rows(
    out: &mut Vec<DetailRow>,
    path: &str,
    entries: &[DiffEntry],
    byte_cursor: &mut usize,
    width: usize,
    palette: &Palette,
) {
    if entries.is_empty() {
        return;
    }

    let syntax = find_syntax_by_path(path);
    let code_width = width.saturating_sub(2).max(1);

    // Split into hunks separated by `DiffEntry::Separator` and highlight each
    // hunk with separate old-side (Context + Delete) and new-side (Context + Insert)
    // passes so deleted multi-line tokens never corrupt inserted lines' state.
    let mut start_idx = 0usize;
    while start_idx < entries.len() {
        if matches!(entries[start_idx], DiffEntry::Separator) {
            let start = *byte_cursor;
            let sep = "···";
            *byte_cursor = start + sep.len() + 1;
            out.push(DetailRow {
                source: start..start + sep.len(),
                line: Line::styled(sep, Style::default().fg(palette.muted)),
                continuation: false,
            });
            start_idx += 1;
            continue;
        }

        let mut end_idx = start_idx;
        while end_idx < entries.len() && !matches!(entries[end_idx], DiffEntry::Separator) {
            end_idx += 1;
        }
        let hunk = &entries[start_idx..end_idx];

        let (old_spans, new_spans) = if let Some(syntax) = syntax {
            highlight_hunk_sides(hunk, syntax, palette.is_light)
        } else {
            (None, None)
        };

        let mut old_pos = 0usize;
        let mut new_pos = 0usize;

        for entry in hunk {
            let (kind_sign, sign_fg, bg, raw_text, syntax_spans, is_delete) = match entry {
                DiffEntry::Context(text) => {
                    let spans = new_spans
                        .as_ref()
                        .and_then(|lines| lines.get(new_pos))
                        .cloned();
                    old_pos += 1;
                    new_pos += 1;
                    ("  ", palette.muted, None, text.as_str(), spans, false)
                }
                DiffEntry::Delete(text) => {
                    let spans = old_spans
                        .as_ref()
                        .and_then(|lines| lines.get(old_pos))
                        .cloned();
                    old_pos += 1;
                    (
                        "- ",
                        palette.error,
                        Some(palette.diff_del_bg),
                        text.as_str(),
                        spans,
                        true,
                    )
                }
                DiffEntry::Insert(text) => {
                    let spans = new_spans
                        .as_ref()
                        .and_then(|lines| lines.get(new_pos))
                        .cloned();
                    new_pos += 1;
                    (
                        "+ ",
                        palette.success,
                        Some(palette.diff_add_bg),
                        text.as_str(),
                        spans,
                        false,
                    )
                }
                DiffEntry::Separator => continue,
            };

            let range_start = *byte_cursor;
            let range_end = range_start + 2 + raw_text.len();
            *byte_cursor = range_end + 1;

            let base_spans = if let Some(mut spans) = syntax_spans {
                if is_delete {
                    for span in &mut spans {
                        span.style = span.style.add_modifier(Modifier::DIM);
                    }
                }
                if let Some(bg) = bg {
                    for span in &mut spans {
                        span.style = span.style.bg(bg);
                    }
                }
                spans
            } else {
                let mut style = Style::default().fg(sign_fg);
                if let Some(bg) = bg {
                    style = style.bg(bg);
                }
                vec![Span::styled(raw_text.to_owned(), style)]
            };

            for (wrap_idx, row_spans) in wrap_spans(&base_spans, code_width).into_iter().enumerate()
            {
                let mut line_spans = Vec::with_capacity(row_spans.len() + 1);
                let sign = if wrap_idx == 0 { kind_sign } else { "  " };
                let mut sign_style = Style::default().fg(sign_fg);
                if let Some(bg) = bg {
                    sign_style = sign_style.bg(bg);
                }
                line_spans.push(Span::styled(sign, sign_style));
                line_spans.extend(row_spans);

                let mut line = Line::from(line_spans);
                if let Some(bg) = bg {
                    line = line.style(Style::default().bg(bg));
                }
                out.push(DetailRow {
                    source: range_start..range_end,
                    line,
                    continuation: wrap_idx > 0,
                });
            }
        }

        start_idx = end_idx;
    }
}

type SideHighlight = Option<Vec<Vec<Span<'static>>>>;

fn highlight_hunk_sides(
    hunk: &[DiffEntry],
    syntax: &syntect::parsing::SyntaxReference,
    is_light: bool,
) -> (SideHighlight, SideHighlight) {
    let mut old_buf = String::new();
    let mut new_buf = String::new();
    let mut old_count = 0usize;
    let mut new_count = 0usize;

    for entry in hunk {
        match entry {
            DiffEntry::Context(text) => {
                old_buf.push_str(text);
                old_buf.push('\n');
                old_count += 1;
                new_buf.push_str(text);
                new_buf.push('\n');
                new_count += 1;
            }
            DiffEntry::Delete(text) => {
                old_buf.push_str(text);
                old_buf.push('\n');
                old_count += 1;
            }
            DiffEntry::Insert(text) => {
                new_buf.push_str(text);
                new_buf.push('\n');
                new_count += 1;
            }
            DiffEntry::Separator => {}
        }
    }

    if old_buf.len() + new_buf.len() > MAX_HIGHLIGHT_BYTES
        || old_count + new_count > MAX_HIGHLIGHT_LINES
    {
        return (None, None);
    }

    let old_spans = (old_count > 0)
        .then(|| highlight_lines(&old_buf, syntax, is_light))
        .flatten()
        .filter(|lines| lines.len() == old_count);
    let new_spans = (new_count > 0)
        .then(|| highlight_lines(&new_buf, syntax, is_light))
        .flatten()
        .filter(|lines| lines.len() == new_count);
    (old_spans, new_spans)
}

fn push_plain_wrapped(
    out: &mut Vec<DetailRow>,
    text: &str,
    byte_cursor: &mut usize,
    width: usize,
    style: Style,
) {
    if text.is_empty() {
        return;
    }
    for raw_line in text.split('\n') {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        let line_start = *byte_cursor;
        *byte_cursor = line_start + line.len() + 1;

        let wrapped = crate::transcript::wrap(line, width);
        if wrapped.is_empty() {
            out.push(DetailRow {
                source: line_start..line_start,
                line: Line::default(),
                continuation: false,
            });
            continue;
        }
        for (index, range) in wrapped.into_iter().enumerate() {
            out.push(DetailRow {
                source: line_start + range.start..line_start + range.end,
                line: Line::styled(line[range].to_owned(), style),
                continuation: index > 0,
            });
        }
    }
}
