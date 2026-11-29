//! Structured tool detail blocks and syntax-highlighted unified diff rendering.

use std::ops::Range;

use diffy::{DiffOptions, Line as DiffLine};
use ratatui::style::{Modifier, Style};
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
    /// Section heading such as `"Arguments"`, `"Changes"`, `"Contents"`, `"Output"`.
    Heading(String),
    /// Emphasized sub-header such as a file path (`"src/main.rs"` or `"Edit src/main.rs"`).
    Subheading(String),
    /// Plain muted text (arguments metadata, tool output, etc.).
    Text(String),
    /// Syntax-highlighted file contents (e.g. `write_file`).
    FileContent { path: String, content: String },
    /// Syntax-highlighted unified diff between `old` and `new`.
    FileDiff {
        path: String,
        old: Option<String>,
        new: String,
    },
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
            Self::Heading(text) | Self::Subheading(text) | Self::Text(text) => append(text),
            Self::FileContent { content, .. } => append(content),
            Self::FileDiff { old, new, .. } => {
                for line in unified_diff_rows(old.as_deref(), new) {
                    match line {
                        DiffEntry::Context(text) => append(&format!("  {text}")),
                        DiffEntry::Delete(text) => append(&format!("- {text}")),
                        DiffEntry::Insert(text) => append(&format!("+ {text}")),
                        DiffEntry::Separator => append("···"),
                    }
                }
            }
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
            | DetailBlock::Text(text) => clean(text),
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
        }
    }
}

/// Render a sequence of structured `DetailBlock`s into styled lines for either
/// expanded transcript tool details (`gutter = Some("│ ")`) or the approval
/// overlay (`gutter = None`).
pub(crate) fn render_detail_blocks(
    blocks: &[DetailBlock],
    width: usize,
    palette: &Palette,
    gutter: Option<&str>,
) -> Vec<(Range<usize>, Line<'static>)> {
    let width = width.max(1);
    let mut out = Vec::new();
    let mut byte_cursor = 0usize;

    for block in blocks {
        let is_empty = match block {
            DetailBlock::Heading(text)
            | DetailBlock::Subheading(text)
            | DetailBlock::Text(text) => text.is_empty(),
            DetailBlock::FileContent { content, .. } => content.is_empty(),
            DetailBlock::FileDiff { old, new, .. } => {
                old.as_deref().unwrap_or("").is_empty() && new.is_empty()
            }
        };
        if is_empty {
            continue;
        }
        match block {
            DetailBlock::Heading(text) => {
                push_plain_wrapped(
                    &mut out,
                    text,
                    &mut byte_cursor,
                    width,
                    Style::default()
                        .fg(palette.accent)
                        .add_modifier(Modifier::BOLD),
                    palette,
                    gutter,
                );
            }
            DetailBlock::Subheading(text) => {
                push_plain_wrapped(
                    &mut out,
                    text,
                    &mut byte_cursor,
                    width,
                    Style::default()
                        .fg(palette.foreground)
                        .add_modifier(Modifier::BOLD),
                    palette,
                    gutter,
                );
            }
            DetailBlock::Text(text) => {
                push_plain_wrapped(
                    &mut out,
                    text,
                    &mut byte_cursor,
                    width,
                    Style::default().fg(palette.muted),
                    palette,
                    gutter,
                );
            }
            DetailBlock::FileContent { path, content } => {
                render_file_content(
                    &mut out,
                    path,
                    content,
                    &mut byte_cursor,
                    width,
                    palette,
                    gutter,
                );
            }
            DetailBlock::FileDiff { path, old, new } => {
                render_file_diff(
                    &mut out,
                    path,
                    old.as_deref(),
                    new,
                    &mut byte_cursor,
                    width,
                    palette,
                    gutter,
                );
            }
        }
    }

    out
}

pub(crate) enum DiffEntry {
    Context(String),
    Delete(String),
    Insert(String),
    Separator,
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

fn render_file_content(
    out: &mut Vec<(Range<usize>, Line<'static>)>,
    path: &str,
    content: &str,
    byte_cursor: &mut usize,
    width: usize,
    palette: &Palette,
    gutter: Option<&str>,
) {
    let raw_lines: Vec<&str> = content
        .split('\n')
        .map(|line| line.strip_suffix('\r').unwrap_or(line))
        .collect();
    if raw_lines.is_empty() {
        return;
    }

    let highlighted = find_syntax_by_path(path)
        .and_then(|syntax| highlight_lines(content, syntax, palette.is_light))
        .filter(|lines| lines.len() == raw_lines.len());

    let bg = palette.surface;
    for (index, raw_line) in raw_lines.iter().enumerate() {
        let start = *byte_cursor;
        let end = start + raw_line.len();
        *byte_cursor = end + 1;

        let base_spans = if let Some(lines) = highlighted.as_ref() {
            let mut spans = lines[index].clone();
            for span in &mut spans {
                span.style = span.style.bg(bg);
            }
            spans
        } else {
            vec![Span::styled(
                (*raw_line).to_owned(),
                Style::default().fg(palette.foreground).bg(bg),
            )]
        };

        for row_spans in wrap_spans(&base_spans, width) {
            let mut line_spans = Vec::with_capacity(row_spans.len() + 1);
            if let Some(gutter_str) = gutter {
                line_spans.push(Span::styled(
                    gutter_str.to_owned(),
                    Style::default().fg(palette.border).bg(palette.background),
                ));
            }
            line_spans.extend(row_spans);
            out.push((
                start..end,
                Line::from(line_spans).style(Style::default().bg(bg)),
            ));
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn render_file_diff(
    out: &mut Vec<(Range<usize>, Line<'static>)>,
    path: &str,
    old: Option<&str>,
    new: &str,
    byte_cursor: &mut usize,
    width: usize,
    palette: &Palette,
    gutter: Option<&str>,
) {
    let entries = unified_diff_rows(old, new);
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
            let mut spans = Vec::with_capacity(2);
            if let Some(gutter_str) = gutter {
                spans.push(Span::styled(
                    gutter_str.to_owned(),
                    Style::default().fg(palette.border),
                ));
            }
            spans.push(Span::styled(sep, Style::default().fg(palette.muted)));
            out.push((start..start + sep.len(), Line::from(spans)));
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
                let mut line_spans = Vec::with_capacity(row_spans.len() + 2);
                if let Some(gutter_str) = gutter {
                    line_spans.push(Span::styled(
                        gutter_str.to_owned(),
                        Style::default().fg(palette.border).bg(palette.background),
                    ));
                }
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
                out.push((range_start..range_end, line));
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
    out: &mut Vec<(Range<usize>, Line<'static>)>,
    text: &str,
    byte_cursor: &mut usize,
    width: usize,
    style: Style,
    palette: &Palette,
    gutter: Option<&str>,
) {
    for raw_line in text.split('\n') {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        let line_start = *byte_cursor;
        *byte_cursor = line_start + line.len() + 1;

        let wrapped = crate::transcript::wrap(line, width);
        if wrapped.is_empty() {
            let mut spans = Vec::new();
            if let Some(gutter_str) = gutter {
                spans.push(Span::styled(
                    gutter_str.to_owned(),
                    Style::default().fg(palette.border),
                ));
            }
            out.push((line_start..line_start, Line::from(spans)));
            continue;
        }
        for range in wrapped {
            let mut spans = Vec::with_capacity(2);
            if let Some(gutter_str) = gutter {
                spans.push(Span::styled(
                    gutter_str.to_owned(),
                    Style::default().fg(palette.border),
                ));
            }
            spans.push(Span::styled(line[range.clone()].to_owned(), style));
            out.push((
                line_start + range.start..line_start + range.end,
                Line::from(spans),
            ));
        }
    }
}
