//! Pure-Rust syntax highlighting for Markdown code blocks and file diffs.
//!
//! Uses `syntect` (`regex-fancy`) with `two-face`'s extended grammar set and
//! bundled dark/light themes so both native Ratatui and Ratzilla WASM builds
//! compile without a C toolchain.

pub(crate) mod diff;

use std::path::Path;
use std::sync::OnceLock;

use ratatui::style::{Color, Modifier, Style};
use ratatui::text::Span;
use syntect::easy::HighlightLines;
use syntect::highlighting::{
    Color as SyntectColor, FontStyle, HighlightIterator, HighlightState, Highlighter,
    Style as SyntectStyle, Theme,
};
use syntect::parsing::{ParseState, ScopeStack, SyntaxReference, SyntaxSet};
use syntect::util::LinesWithEndings;
use two_face::theme::EmbeddedThemeName;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

/// Skip highlighting inputs exceeding 512 KiB.
pub(crate) const MAX_HIGHLIGHT_BYTES: usize = 512 * 1024;
/// Skip highlighting inputs exceeding 10,000 lines.
pub(crate) const MAX_HIGHLIGHT_LINES: usize = 10_000;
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

/// Extract the primary language token from a Markdown fence info string.
pub(crate) fn fence_language_token(info: &str) -> &str {
    info.split(|ch: char| ch.is_whitespace() || ch == ',')
        .next()
        .unwrap_or("")
        .trim()
}

/// Resolve a language identifier (Markdown fence info string or language name)
/// to a `syntect` syntax definition.
pub(crate) fn find_syntax_by_lang(lang: &str) -> Option<&'static SyntaxReference> {
    let token = fence_language_token(lang).trim_start_matches('.');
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

/// Strip a single trailing `\r\n`, `\n`, or `\r`.
pub(crate) fn strip_line_ending(text: &str) -> &str {
    text.strip_suffix("\r\n")
        .or_else(|| text.strip_suffix('\n'))
        .or_else(|| text.strip_suffix('\r'))
        .unwrap_or(text)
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
        highlighted.push(highlight_single_line(&mut highlighter, line, ss));
    }

    Some(highlighted)
}

/// Incremental per-line highlighter that caches committed `\n`-terminated lines
/// so streaming updates only highlight newly appended lines and the active tail.
pub(crate) struct IncrementalCodeHighlighter {
    lang: String,
    is_light: bool,
    syntax: Option<&'static SyntaxReference>,
    parse_state: Option<ParseState>,
    highlight_state: Option<HighlightState>,
    committed_bytes: usize,
    committed_lines: Vec<Vec<Span<'static>>>,
    total_bytes: usize,
    exceeded_limits: bool,
}

#[expect(
    dead_code,
    reason = "wired into streaming transcript layout in the next commit"
)]
impl IncrementalCodeHighlighter {
    pub(crate) fn new(lang: &str, is_light: bool) -> Self {
        let syntax = find_syntax_by_lang(lang);
        let (parse_state, highlight_state) = match syntax {
            Some(syn) => {
                let highlighter = Highlighter::new(syntax_theme(is_light));
                (
                    Some(ParseState::new(syn)),
                    Some(HighlightState::new(&highlighter, ScopeStack::new())),
                )
            }
            None => (None, None),
        };
        Self {
            lang: lang.to_owned(),
            is_light,
            syntax,
            parse_state,
            highlight_state,
            committed_bytes: 0,
            committed_lines: Vec::new(),
            total_bytes: 0,
            exceeded_limits: false,
        }
    }

    pub(crate) fn matches(&self, lang: &str, is_light: bool) -> bool {
        self.lang == lang && self.is_light == is_light
    }

    /// Update the incremental state against `code` (which must extend the
    /// previously seen prefix) and return highlighted spans for every line in
    /// `code`, or `None` when no grammar exists or guardrails are exceeded.
    pub(crate) fn highlight(&mut self, code: &str) -> Option<Vec<Vec<Span<'static>>>> {
        let _ = self.syntax?;
        if self.exceeded_limits || code.len() > MAX_HIGHLIGHT_BYTES {
            self.exceeded_limits = true;
            return None;
        }
        if code.len() < self.committed_bytes || !code.is_char_boundary(self.committed_bytes) {
            *self = Self::new(&self.lang, self.is_light);
        }

        let ss = syntax_set();
        let highlighter = Highlighter::new(syntax_theme(self.is_light));
        let parse_state = self.parse_state.as_mut()?;
        let highlight_state = self.highlight_state.as_mut()?;

        // Commit every newly completed `\n`-terminated line.
        while let Some(rel_nl) = code[self.committed_bytes..].find('\n') {
            if self.committed_lines.len() >= MAX_HIGHLIGHT_LINES {
                self.exceeded_limits = true;
                return None;
            }
            let end = self.committed_bytes + rel_nl + 1;
            let line = &code[self.committed_bytes..end];
            self.total_bytes += line.len();
            if self.total_bytes > MAX_HIGHLIGHT_BYTES {
                self.exceeded_limits = true;
                return None;
            }
            self.committed_lines.push(highlight_stateful_line(
                parse_state,
                highlight_state,
                &highlighter,
                line,
                ss,
            ));
            self.committed_bytes = end;
        }

        let tail = &code[self.committed_bytes..];
        let mut result =
            Vec::with_capacity(self.committed_lines.len() + usize::from(!tail.is_empty()));
        result.extend(self.committed_lines.iter().cloned());

        if !tail.is_empty() {
            if self.committed_lines.len() >= MAX_HIGHLIGHT_LINES {
                self.exceeded_limits = true;
                return None;
            }
            // Highlight the incomplete trailing line against a cloned parser state
            // so the committed state remains valid for the next streamed chunk.
            let mut tail_parse = parse_state.clone();
            let mut tail_highlight = highlight_state.clone();
            result.push(highlight_stateful_line(
                &mut tail_parse,
                &mut tail_highlight,
                &highlighter,
                tail,
                ss,
            ));
        }

        Some(result)
    }
}

fn highlight_stateful_line(
    parse_state: &mut ParseState,
    highlight_state: &mut HighlightState,
    highlighter: &Highlighter<'_>,
    line: &str,
    ss: &SyntaxSet,
) -> Vec<Span<'static>> {
    let trimmed = strip_line_ending(line);
    if trimmed.len() > MAX_HIGHLIGHT_LINE_BYTES {
        return vec![Span::raw(trimmed.to_owned())];
    }
    match parse_state.parse_line(line, ss) {
        Ok(ops) => {
            let mut spans = Vec::new();
            for (syn_style, slice) in
                HighlightIterator::new(highlight_state, &ops[..], line, highlighter)
            {
                let clean = strip_line_ending(slice);
                if !clean.is_empty() {
                    spans.push(Span::styled(clean.to_owned(), convert_style(syn_style)));
                }
            }
            spans
        }
        Err(_) => vec![Span::raw(trimmed.to_owned())],
    }
}

fn highlight_single_line(
    highlighter: &mut HighlightLines<'_>,
    line: &str,
    ss: &SyntaxSet,
) -> Vec<Span<'static>> {
    let trimmed = strip_line_ending(line);
    if trimmed.len() > MAX_HIGHLIGHT_LINE_BYTES {
        return vec![Span::raw(trimmed.to_owned())];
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
            spans
        }
        Err(_) => vec![Span::raw(trimmed.to_owned())],
    }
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
