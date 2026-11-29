//! Pure-Rust syntax highlighting for Markdown code blocks and file diffs.
//!
//! Uses `syntect` (`regex-fancy`) with `two-face`'s extended grammar set and
//! bundled dark/light themes so both native Ratatui and Ratzilla WASM builds
//! compile without a C toolchain.

use std::path::Path;
use std::sync::OnceLock;

use diffy::{DiffOptions, Line as DiffLine};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use syntect::easy::HighlightLines;
use syntect::highlighting::{Color as SyntectColor, FontStyle, Style as SyntectStyle, Theme};
use syntect::parsing::{SyntaxReference, SyntaxSet};
use syntect::util::LinesWithEndings;
use two_face::theme::EmbeddedThemeName;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use crate::theme::Palette;

/// Skip highlighting inputs exceeding 512 KiB.
const MAX_HIGHLIGHT_BYTES: usize = 512 * 1024;
/// Skip highlighting inputs exceeding 10,000 lines.
const MAX_HIGHLIGHT_LINES: usize = 10_000;
/// Skip highlighting individual lines exceeding 4 KiB.
const MAX_HIGHLIGHT_LINE_BYTES: usize = 4 * 1024;

// Syntect/bat alpha-channel encoding for ANSI themes.
const ANSI_ALPHA_INDEX: u8 = 0x00;
const ANSI_ALPHA_DEFAULT: u8 = 0x01;

static SYNTAX_SET: OnceLock<SyntaxSet> = OnceLock::new();
static DARK_THEME: OnceLock<Theme> = OnceLock::new();
static LIGHT_THEME: OnceLock<Theme> = OnceLock::new();

fn syntax_set() -> &'static SyntaxSet {
    SYNTAX_SET.get_or_init(two_face::syntax::extra_newlines)
}

fn syntax_theme(is_light: bool) -> &'static Theme {
    if is_light {
        LIGHT_THEME.get_or_init(|| {
            two_face::theme::extra()
                .get(EmbeddedThemeName::OneHalfLight)
                .clone()
        })
    } else {
        DARK_THEME.get_or_init(|| {
            two_face::theme::extra()
                .get(EmbeddedThemeName::OneHalfDark)
                .clone()
        })
    }
}

/// Resolve a language identifier (Markdown fence info string or language name)
/// to a `syntect` syntax definition.
pub(crate) fn find_syntax_by_lang(lang: &str) -> Option<&'static SyntaxReference> {
    let token = lang
        .split(|ch: char| ch.is_whitespace() || ch == ',')
        .next()?;
    let token = token.trim().trim_start_matches('.');
    if token.is_empty() {
        return None;
    }
    let ss = syntax_set();
    let lower = token.to_ascii_lowercase();
    let patched = match lower.as_str() {
        "csharp" | "c-sharp" => "c#",
        "cu" | "cuh" | "cppm" | "cxxm" | "ixx" => "cpp",
        "golang" => "go",
        "python3" | "py3" => "python",
        "shell" | "sh" | "zsh" => "bash",
        "ts" => "typescript",
        "tsx" => "tsx",
        "js" | "mjs" | "cjs" => "javascript",
        "jsx" => "jsx",
        "yml" => "yaml",
        "md" | "markdown" => "markdown",
        "rs" => "rust",
        "dockerfile" => "Dockerfile",
        _ => token,
    };

    if let Some(syntax) = ss.find_syntax_by_token(patched) {
        return Some(syntax);
    }
    if let Some(syntax) = ss.find_syntax_by_name(patched) {
        return Some(syntax);
    }
    let patched_lower = patched.to_ascii_lowercase();
    if let Some(syntax) = ss
        .syntaxes()
        .iter()
        .find(|syntax| syntax.name.to_ascii_lowercase() == patched_lower)
    {
        return Some(syntax);
    }
    ss.find_syntax_by_extension(token)
}

/// Resolve a file path (by extension or filename) to a `syntect` syntax definition.
pub(crate) fn find_syntax_by_path(path: &str) -> Option<&'static SyntaxReference> {
    let path = Path::new(path.trim());
    let ss = syntax_set();
    if let Some(ext) = path.extension().and_then(|ext| ext.to_str())
        && let Some(syntax) = find_syntax_by_lang(ext)
    {
        return Some(syntax);
    }
    if let Some(file_name) = path.file_name().and_then(|name| name.to_str()) {
        if let Some(syntax) = ss.find_syntax_by_extension(file_name) {
            return Some(syntax);
        }
        if let Some(syntax) = find_syntax_by_lang(file_name) {
            return Some(syntax);
        }
    }
    None
}

/// Highlight a block of code using a resolved `SyntaxReference`.
///
/// Returns one `Vec<Span<'static>>` per source line (with trailing line endings
/// stripped). Returns `None` if guardrails are exceeded.
pub(crate) fn highlight_lines(
    code: &str,
    syntax: &SyntaxReference,
    is_light: bool,
) -> Option<Vec<Vec<Span<'static>>>> {
    if code.len() > MAX_HIGHLIGHT_BYTES {
        return None;
    }
    let lines: Vec<&str> = LinesWithEndings::from(code).collect();
    if lines.len() > MAX_HIGHLIGHT_LINES {
        return None;
    }

    let ss = syntax_set();
    let theme = syntax_theme(is_light);
    let mut highlighter = HighlightLines::new(syntax, theme);
    let mut highlighted = Vec::with_capacity(lines.len());

    for line in lines {
        let trimmed = strip_line_ending(line);
        if trimmed.len() > MAX_HIGHLIGHT_LINE_BYTES {
            highlighted.push(vec![Span::raw(trimmed.to_owned())]);
            continue;
        }
        match highlighter.highlight_line(line, ss) {
            Ok(ranges) => {
                let mut spans = Vec::with_capacity(ranges.len());
                for (syn_style, slice) in ranges {
                    let clean = strip_line_ending(slice);
                    if !clean.is_empty() {
                        spans.push(Span::styled(clean.to_owned(), convert_style(syn_style)));
                    }
                }
                highlighted.push(spans);
            }
            Err(_) => {
                highlighted.push(vec![Span::raw(trimmed.to_owned())]);
            }
        }
    }

    Some(highlighted)
}

/// Wrap styled spans into display rows of at most `width` terminal columns,
/// preserving span styles across grapheme boundaries.
pub(crate) fn wrap_spans(spans: &[Span<'static>], width: usize) -> Vec<Vec<Span<'static>>> {
    let width = width.max(1);
    let mut rows = Vec::new();
    let mut current: Vec<Span<'static>> = Vec::new();
    let mut columns = 0usize;

    for span in spans {
        let text = span.content.as_ref();
        let style = span.style;
        let mut piece_start = 0usize;

        for (index, grapheme) in text.grapheme_indices(true) {
            let next = grapheme.width();
            if columns != 0 && columns + next > width {
                if piece_start < index {
                    current.push(Span::styled(text[piece_start..index].to_owned(), style));
                }
                rows.push(std::mem::take(&mut current));
                piece_start = index;
                columns = 0;
            }
            columns += next;
        }

        if piece_start < text.len() {
            current.push(Span::styled(text[piece_start..].to_owned(), style));
        }
    }

    if !current.is_empty() || rows.is_empty() {
        rows.push(current);
    }

    rows
}

fn strip_line_ending(text: &str) -> &str {
    text.strip_suffix("\r\n")
        .or_else(|| text.strip_suffix('\n'))
        .or_else(|| text.strip_suffix('\r'))
        .unwrap_or(text)
}

fn convert_style(syn_style: SyntectStyle) -> Style {
    let mut style = Style::default();
    if let Some(fg) = convert_color(syn_style.foreground) {
        style = style.fg(fg);
    }
    if syn_style.font_style.contains(FontStyle::BOLD) {
        style.add_modifier |= Modifier::BOLD;
    }
    style
}

fn convert_color(color: SyntectColor) -> Option<Color> {
    match color.a {
        ANSI_ALPHA_INDEX => Some(match color.r {
            0 => Color::Black,
            1 => Color::Red,
            2 => Color::Green,
            3 => Color::Yellow,
            4 => Color::Blue,
            5 => Color::Magenta,
            6 => Color::Cyan,
            7 => Color::Gray,
            n => Color::Indexed(n),
        }),
        ANSI_ALPHA_DEFAULT => None,
        _ => Some(Color::Rgb(color.r, color.g, color.b)),
    }
}

/// Format a unified line diff between `old` and `new` using `diffy`.
///
/// Emits `+ `, `- `, and `  ` (context) prefixed lines with `...` separators
/// between disjoint hunks. Falls back to raw `-`/`+` lines when `old` is empty.
pub(crate) fn format_unified_diff(old: &str, new: &str) -> Vec<String> {
    if old.is_empty() {
        return new.lines().map(|line| format!("+ {line}")).collect();
    }
    if new.is_empty() {
        return old.lines().map(|line| format!("- {line}")).collect();
    }
    let patch = DiffOptions::new().set_context_len(3).create_patch(old, new);
    let hunks = patch.hunks();
    if hunks.is_empty() {
        return new.lines().map(|line| format!("  {line}")).collect();
    }
    let mut lines = Vec::new();
    for (index, hunk) in hunks.iter().enumerate() {
        if index > 0 {
            lines.push("···".to_owned());
        }
        for line in hunk.lines() {
            match line {
                DiffLine::Context(text) => {
                    lines.push(format!("  {}", strip_line_ending(text)));
                }
                DiffLine::Delete(text) => {
                    lines.push(format!("- {}", strip_line_ending(text)));
                }
                DiffLine::Insert(text) => {
                    lines.push(format!("+ {}", strip_line_ending(text)));
                }
            }
        }
    }
    lines
}

/// Visual kind of a single line inside a tool detail or approval preview.
#[derive(Clone, Copy, PartialEq, Eq)]
enum DiffRowKind {
    Insert,
    Delete,
    Context,
    Content,
}

/// A rendered line of a tool detail block alongside the source byte range it came from.
pub(crate) struct StyledDetailRow {
    pub(crate) source: std::ops::Range<usize>,
    pub(crate) line: Line<'static>,
}

/// Parse, syntax-highlight, and wrap a tool detail string for display in either
/// expanded transcript tool details or the approval preview overlay.
///
/// Recognizes `Changes`, `Contents`, `Path: ...`, `Write <path>`, `Edit <path>`,
/// and unified diff lines (`+ `, `- `, `  `) and highlights code blocks using
/// the most recently seen file path.
pub(crate) fn render_tool_detail(
    detail: &str,
    width: usize,
    palette: &Palette,
    gutter: Option<&str>,
) -> Vec<StyledDetailRow> {
    let width = width.max(1);
    let mut out = Vec::new();
    let mut section = DetailSection::Other;
    let mut current_path: Option<&str> = None;
    let mut pending_block: Vec<(std::ops::Range<usize>, DiffRowKind, &str)> = Vec::new();

    let flush = |out: &mut Vec<StyledDetailRow>,
                 pending: &mut Vec<(std::ops::Range<usize>, DiffRowKind, &str)>,
                 path: Option<&str>| {
        if pending.is_empty() {
            return;
        }
        flush_code_segment(out, pending, path, width, palette, gutter);
        pending.clear();
    };

    let mut offset = 0usize;
    for raw_line in detail.split_inclusive('\n') {
        let line_start = offset;
        offset += raw_line.len();
        let line = strip_line_ending(raw_line);
        let range = line_start..line_start + line.len();

        if matches!(line, "Arguments" | "Changes" | "Contents" | "Output") {
            flush(&mut out, &mut pending_block, current_path);
            section = match line {
                "Arguments" => DetailSection::Arguments,
                "Changes" => DetailSection::Changes,
                "Contents" => DetailSection::Contents,
                _ => DetailSection::Output,
            };
            push_plain_wrapped(
                &mut out,
                line,
                range.start,
                width,
                Style::default()
                    .fg(palette.accent)
                    .add_modifier(Modifier::BOLD),
                palette,
                gutter,
            );
            continue;
        }

        if section == DetailSection::Output {
            push_plain_wrapped(
                &mut out,
                line,
                range.start,
                width,
                Style::default().fg(palette.muted),
                palette,
                gutter,
            );
            continue;
        }

        if section == DetailSection::Contents {
            if line.starts_with("Write ") || line.starts_with("Edit ") {
                flush(&mut out, &mut pending_block, current_path);
                section = DetailSection::Arguments;
                if let Some(path) = line
                    .strip_prefix("Write ")
                    .or_else(|| line.strip_prefix("Edit "))
                {
                    current_path = Some(path.trim());
                }
                push_plain_wrapped(
                    &mut out,
                    line,
                    range.start,
                    width,
                    Style::default()
                        .fg(palette.foreground)
                        .add_modifier(Modifier::BOLD),
                    palette,
                    gutter,
                );
                continue;
            }
            pending_block.push((range, DiffRowKind::Content, line));
            continue;
        }

        if let Some(path) = line.strip_prefix("Path: ") {
            flush(&mut out, &mut pending_block, current_path);
            current_path = Some(path.trim());
            push_plain_wrapped(
                &mut out,
                line,
                range.start,
                width,
                Style::default().fg(palette.muted),
                palette,
                gutter,
            );
            continue;
        }

        if section == DetailSection::Arguments
            && let Some(path) = line
                .strip_prefix("Write ")
                .or_else(|| line.strip_prefix("Edit "))
        {
            flush(&mut out, &mut pending_block, current_path);
            current_path = Some(path.trim());
            push_plain_wrapped(
                &mut out,
                line,
                range.start,
                width,
                Style::default()
                    .fg(palette.foreground)
                    .add_modifier(Modifier::BOLD),
                palette,
                gutter,
            );
            continue;
        }

        if section == DetailSection::Arguments && line.starts_with("Replacement ") {
            flush(&mut out, &mut pending_block, current_path);
            push_plain_wrapped(
                &mut out,
                line,
                range.start,
                width,
                Style::default().fg(palette.muted),
                palette,
                gutter,
            );
            continue;
        }

        if section == DetailSection::Arguments && line.starts_with("Expected hash: ") {
            flush(&mut out, &mut pending_block, current_path);
            push_plain_wrapped(
                &mut out,
                line,
                range.start,
                width,
                Style::default().fg(palette.muted),
                palette,
                gutter,
            );
            continue;
        }

        if let Some(rest) = line.strip_prefix("+ ") {
            pending_block.push((range, DiffRowKind::Insert, rest));
            continue;
        }
        if let Some(rest) = line.strip_prefix("- ") {
            pending_block.push((range, DiffRowKind::Delete, rest));
            continue;
        }
        if let Some(rest) = line.strip_prefix("  ")
            && (section == DetailSection::Changes
                || !pending_block.is_empty()
                || current_path.is_some())
        {
            pending_block.push((range, DiffRowKind::Context, rest));
            continue;
        }

        if line == "···" && !pending_block.is_empty() {
            flush(&mut out, &mut pending_block, current_path);
            push_plain_wrapped(
                &mut out,
                line,
                range.start,
                width,
                Style::default().fg(palette.muted),
                palette,
                gutter,
            );
            continue;
        }

        if section == DetailSection::Changes {
            flush(&mut out, &mut pending_block, current_path);
            current_path = Some(line.trim());
            push_plain_wrapped(
                &mut out,
                line,
                range.start,
                width,
                Style::default()
                    .fg(palette.foreground)
                    .add_modifier(Modifier::BOLD),
                palette,
                gutter,
            );
            continue;
        }

        flush(&mut out, &mut pending_block, current_path);
        push_plain_wrapped(
            &mut out,
            line,
            range.start,
            width,
            Style::default().fg(palette.muted),
            palette,
            gutter,
        );
    }

    flush(&mut out, &mut pending_block, current_path);
    out
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DetailSection {
    Arguments,
    Changes,
    Contents,
    Output,
    Other,
}

fn flush_code_segment(
    out: &mut Vec<StyledDetailRow>,
    segment: &[(std::ops::Range<usize>, DiffRowKind, &str)],
    path: Option<&str>,
    width: usize,
    palette: &Palette,
    gutter: Option<&str>,
) {
    let syntax = path.and_then(find_syntax_by_path);
    let highlighted = syntax.and_then(|syntax| {
        let mut combined = String::new();
        for (_, _, text) in segment {
            combined.push_str(text);
            combined.push('\n');
        }
        highlight_lines(&combined, syntax, palette.is_light)
    });

    let has_syntax = highlighted
        .as_ref()
        .is_some_and(|lines| lines.len() == segment.len());

    for (index, (range, kind, raw_text)) in segment.iter().enumerate() {
        let is_diff_line = *kind != DiffRowKind::Content;
        let code_width = if is_diff_line {
            width.saturating_sub(2).max(1)
        } else {
            width
        };

        let bg = match kind {
            DiffRowKind::Insert => Some(palette.diff_add_bg),
            DiffRowKind::Delete => Some(palette.diff_del_bg),
            DiffRowKind::Context => None,
            DiffRowKind::Content => Some(palette.surface),
        };

        let base_spans = if has_syntax {
            let mut spans = highlighted
                .as_ref()
                .and_then(|lines| lines.get(index))
                .cloned()
                .unwrap_or_default();
            if *kind == DiffRowKind::Delete {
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
            let fg = match kind {
                DiffRowKind::Insert => palette.success,
                DiffRowKind::Delete => palette.error,
                DiffRowKind::Context => palette.muted,
                DiffRowKind::Content => palette.foreground,
            };
            let mut style = Style::default().fg(fg);
            if let Some(bg) = bg {
                style = style.bg(bg);
            }
            vec![Span::styled((*raw_text).to_owned(), style)]
        };

        let wrapped = wrap_spans(&base_spans, code_width);
        for (wrap_idx, row_spans) in wrapped.into_iter().enumerate() {
            let mut line_spans = Vec::with_capacity(row_spans.len() + 2);
            if let Some(gutter_str) = gutter {
                line_spans.push(Span::styled(
                    gutter_str.to_owned(),
                    Style::default().fg(palette.border).bg(palette.background),
                ));
            }
            if is_diff_line {
                let (sign, sign_fg) = match (kind, wrap_idx == 0) {
                    (DiffRowKind::Insert, true) => ("+ ", palette.success),
                    (DiffRowKind::Delete, true) => ("- ", palette.error),
                    _ => ("  ", palette.muted),
                };
                let mut sign_style = Style::default().fg(sign_fg);
                if let Some(bg) = bg {
                    sign_style = sign_style.bg(bg);
                }
                line_spans.push(Span::styled(sign, sign_style));
            }
            line_spans.extend(row_spans);

            let mut line = Line::from(line_spans);
            if let Some(bg) = bg {
                line = line.style(Style::default().bg(bg));
            }
            out.push(StyledDetailRow {
                source: range.clone(),
                line,
            });
        }
    }
}

fn push_plain_wrapped(
    out: &mut Vec<StyledDetailRow>,
    text: &str,
    line_start: usize,
    width: usize,
    style: Style,
    palette: &Palette,
    gutter: Option<&str>,
) {
    let wrapped = crate::transcript::wrap(text, width);
    if wrapped.is_empty() {
        let mut spans = Vec::new();
        if let Some(gutter_str) = gutter {
            spans.push(Span::styled(
                gutter_str.to_owned(),
                Style::default().fg(palette.border),
            ));
        }
        out.push(StyledDetailRow {
            source: line_start..line_start,
            line: Line::from(spans),
        });
        return;
    }
    for range in wrapped {
        let mut spans = Vec::with_capacity(2);
        if let Some(gutter_str) = gutter {
            spans.push(Span::styled(
                gutter_str.to_owned(),
                Style::default().fg(palette.border),
            ));
        }
        spans.push(Span::styled(text[range.clone()].to_owned(), style));
        out.push(StyledDetailRow {
            source: line_start + range.start..line_start + range.end,
            line: Line::from(spans),
        });
    }
}
