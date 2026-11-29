//! Pure-Rust syntax highlighting for Markdown code blocks and file diffs.
//!
//! Uses `syntect` (`regex-fancy`) with `two-face`'s extended grammar set and
//! bundled dark/light themes so both native Ratatui and Ratzilla WASM builds
//! compile without a C toolchain.

use std::path::Path;
use std::sync::OnceLock;

use ratatui::style::{Color, Modifier, Style};
use ratatui::text::Span;
use syntect::easy::HighlightLines;
use syntect::highlighting::{Color as SyntectColor, FontStyle, Style as SyntectStyle, Theme};
use syntect::parsing::{SyntaxReference, SyntaxSet};
use syntect::util::LinesWithEndings;
use two_face::theme::EmbeddedThemeName;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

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
#[expect(dead_code, reason = "used by diff/file highlighting in the next slice")]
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
