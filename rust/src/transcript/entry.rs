use std::collections::BTreeMap;
use std::ops::Range;

use agent_client_protocol::v1::schema::ToolCallStatus;
use ratatui::style::{Color, Style, Stylize};
use ratatui::text::{Line, Span};

use crate::acp::CompactionPhase;
use crate::highlight::IncrementalCodeHighlighter;
use crate::highlight::diff::{DetailBlock, render_detail_blocks};
use crate::theme::Palette;
use crate::tool_input::count_label;

/// Columns a tool's result is indented by, so it lines up under the `⎿` corner.
const TOOL_BODY_INDENT: usize = 6;

#[derive(PartialEq)]
pub enum Role {
    User,
    Agent,
    Thought,
    Tool,
    Compaction,
    Diff,
    Command(String),
    Note,
    Warning,
    Error,
}

impl Role {
    pub(super) fn is_action(&self) -> bool {
        matches!(self, Self::Thought | Self::Tool)
    }

    pub(super) fn notice_color(&self, palette: &Palette) -> Option<Color> {
        match self {
            Self::Note => Some(palette.system),
            Self::Warning => Some(palette.warning),
            Self::Error => Some(palette.error),
            _ => None,
        }
    }

    pub(super) fn indent(&self, width: usize, nested: bool) -> &'static str {
        if width < 10 || !self.is_action() {
            ""
        } else if nested {
            "   "
        } else {
            "  "
        }
    }

    pub(super) fn label(
        &self,
        palette: &Palette,
        expanded: bool,
        has_detail: bool,
    ) -> Option<Line<'_>> {
        let (name, color) = match self {
            Self::User => ("User", palette.accent),
            Self::Agent => ("Agent", palette.muted),
            Self::Diff => (
                if !has_detail {
                    "Diff"
                } else if expanded {
                    "▾ Diff"
                } else {
                    "▸ Diff"
                },
                palette.muted,
            ),
            Self::Note | Self::Warning | Self::Error => ("System", self.notice_color(palette)?),
            Self::Thought => (
                if expanded {
                    "▾ Reasoning"
                } else {
                    "▸ Reasoning"
                },
                palette.muted,
            ),
            Self::Command(name) => {
                return Some(
                    Line::from(vec![
                        "▌ ".fg(palette.accent),
                        name.as_str().fg(palette.accent).bold(),
                    ])
                    .bg(palette.panel),
                );
            }
            Self::Tool | Self::Compaction => return None,
        };
        Some(Line::styled(name, Style::default().fg(color).bold()))
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ManualApproval {
    Pending,
    Granted,
    Rejected,
}

#[derive(Clone)]
pub(super) struct CompactionMeta {
    pub(super) status: CompactionPhase,
    /// Context size from the last `usage_update` seen before the compaction was reported.
    pub(super) tokens_before: Option<u64>,
    /// Context size from the `usage_update` that directly followed its completion.
    pub(super) tokens_after: Option<u64>,
    pub(super) error: Option<String>,
}

impl CompactionMeta {
    pub(super) fn title(&self) -> String {
        let label = match self.status {
            CompactionPhase::InProgress => "Compacting context…",
            CompactionPhase::Completed => "Context compacted",
            CompactionPhase::Failed => "Compaction failed",
            CompactionPhase::Cancelled => "Compaction cancelled",
        };
        let mut parts = vec![label.to_owned()];
        if let (Some(before), Some(after)) = (self.tokens_before, self.tokens_after) {
            let delta = if before > 0 && after <= before {
                let pct = ((before - after) * 100) / before;
                format!(" ({pct}% saved)")
            } else {
                String::new()
            };
            parts.push(format!(
                "~{} → ~{} tok{delta}",
                format_compact_count(before),
                format_compact_count(after),
            ));
        } else if let Some(before) = self.tokens_before
            && self.status == CompactionPhase::InProgress
        {
            parts.push(format!("~{} tok", format_compact_count(before)));
        }
        if let Some(error) = self.error.as_deref().filter(|text| !text.is_empty()) {
            parts.push(error.to_owned());
        }
        parts.join(" · ")
    }
}

fn format_compact_count(value: u64) -> String {
    if value >= 1_000_000 {
        format!("{:.1}M", value as f64 / 1_000_000.0)
    } else if value >= 1_000 {
        format!("{:.1}k", value as f64 / 1_000.0)
    } else {
        value.to_string()
    }
}

/// What a tool entry shows besides its full header and its expanded details.
pub(super) struct ToolMeta {
    /// One-line form of a header that is long or spans lines; shown while collapsed.
    pub(super) short: Option<String>,
    /// The few result lines a collapsed tool shows.
    pub(super) preview: Vec<DetailBlock>,
    /// Result line the output does not carry itself, such as an exit code.
    pub(super) summary: Option<String>,
    /// Lines the result holds, and how many of them `preview` shows.
    pub(super) total_lines: usize,
    pub(super) preview_lines: usize,
}

#[cfg(not(target_family = "wasm"))]
pub(super) struct LinkRange {
    pub columns: Range<usize>,
    pub url: String,
}

pub(super) struct Entry {
    pub(super) role: Role,
    pub(super) text: String,
    pub(super) rows: Vec<Range<usize>>,
    pub(super) code_rows: Vec<bool>,
    pub(super) highlighted_rows: BTreeMap<usize, Line<'static>>,
    #[cfg(not(target_family = "wasm"))]
    pub(super) link_rows: BTreeMap<usize, Vec<LinkRange>>,
    pub(super) code_cache: BTreeMap<usize, IncrementalCodeHighlighter>,
    pub(super) table_rows: BTreeMap<usize, Line<'static>>,
    pub(super) detail: Option<String>,
    pub(super) detail_blocks: Vec<DetailBlock>,
    pub(super) detail_rows: Vec<Range<usize>>,
    pub(super) detail_lines: Vec<Line<'static>>,
    pub(super) tool: Option<ToolMeta>,
    pub(super) shell: bool,
    pub(super) id: Option<String>,
    pub(super) expanded: bool,
    pub(super) tool_status: Option<ToolCallStatus>,
    pub(super) compaction: Option<CompactionMeta>,
    pub(super) approval: Option<ManualApproval>,
    pub(super) notice_title: bool,
    pub(super) action_heading: bool,
    pub(super) action_visible: bool,
    pub(super) action_preview: bool,
    pub(super) end: usize,
}

impl Entry {
    pub(super) fn preview_prefix_width(&self, width: usize) -> usize {
        if self.action_preview && width >= 10 {
            2
        } else {
            0
        }
    }

    /// The header text as it is currently laid out.
    pub(super) fn header(&self) -> &str {
        match self.tool.as_ref().and_then(|tool| tool.short.as_deref()) {
            Some(short) if !self.expanded => short,
            _ => &self.text,
        }
    }

    pub(super) fn has_detail(&self) -> bool {
        self.approval.is_some()
            || self.tool.as_ref().is_some_and(|tool| tool.short.is_some())
            || self
                .detail
                .as_ref()
                .is_some_and(|detail| !detail.is_empty())
            || (self.role == Role::Diff && !self.detail_blocks.is_empty())
    }

    /// Lay out the rows under a tool header: a few result lines and a counter while
    /// collapsed, everything once expanded.
    pub(super) fn tool_body(
        &self,
        width: usize,
        palette: &Palette,
    ) -> (Vec<Range<usize>>, Vec<Line<'static>>) {
        let mut ranges = Vec::new();
        let mut lines: Vec<Line<'static>> = Vec::new();
        let Some(tool) = &self.tool else {
            return (ranges, lines);
        };
        let width = width.saturating_sub(TOOL_BODY_INDENT).max(1);
        let muted = Style::default().fg(palette.muted);
        if let Some(summary) = tool.summary.as_deref() {
            for range in super::wrap(summary, width) {
                ranges.push(0..0);
                lines.push(Line::styled(summary[range].to_owned(), muted));
            }
        }
        if self.expanded {
            for row in render_detail_blocks(&self.detail_blocks, width, palette) {
                ranges.push(row.source);
                lines.push(row.line);
            }
        } else {
            // Each previewed line keeps to one row; a cut line ends in an ellipsis.
            let preview_width = width.saturating_sub(1).max(1);
            for row in render_detail_blocks(&tool.preview, preview_width, palette) {
                if row.continuation {
                    if let Some(last) = lines.last_mut()
                        && last.spans.last().is_none_or(|span| span.content != "…")
                    {
                        last.push_span(Span::styled("…", muted));
                    }
                    continue;
                }
                ranges.push(0..0);
                lines.push(row.line);
            }
            let hidden = tool.total_lines.saturating_sub(tool.preview_lines);
            if hidden > 0 {
                let counter = if lines.is_empty() {
                    count_label(tool.total_lines, "line", "lines")
                } else {
                    format!("… +{}", count_label(hidden, "line", "lines"))
                };
                ranges.push(0..0);
                lines.push(Line::styled(counter, muted));
            }
        }
        for (index, line) in lines.iter_mut().enumerate() {
            let prefix = if index == 0 { "    ⎿ " } else { "      " };
            let style = Style::default().fg(palette.border).bg(palette.background);
            line.spans.insert(0, Span::styled(prefix, style));
        }
        (ranges, lines)
    }

    pub(super) fn heading_rows(&self) -> usize {
        usize::from(self.action_heading)
            + usize::from(
                self.action_visible && !matches!(self.role, Role::Tool | Role::Compaction),
            )
    }

    pub(super) fn compaction_color(&self, palette: &Palette) -> Option<Color> {
        let meta = self.compaction.as_ref()?;
        Some(match meta.status {
            CompactionPhase::InProgress => palette.warning,
            CompactionPhase::Completed => palette.agent_command,
            CompactionPhase::Failed => palette.error,
            CompactionPhase::Cancelled => palette.muted,
        })
    }

    pub(super) fn approval_rows(&self) -> usize {
        usize::from(self.expanded && self.approval.is_some())
    }

    pub(super) fn line(
        &self,
        mut row: usize,
        palette: &Palette,
        animation_tick: Option<u128>,
        is_command: fn(&str) -> bool,
    ) -> Line<'_> {
        if let Some(heading) = self.role.label(palette, self.expanded, self.has_detail()) {
            if row == 0 {
                return heading;
            }
            row -= 1;
        }
        if let Some(line) = self.table_rows.get(&row) {
            return Line::from(
                line.spans
                    .iter()
                    .map(|span| Span::styled(span.content.as_ref(), span.style))
                    .collect::<Vec<_>>(),
            );
        }
        if let Some(range) = self.rows.get(row) {
            let text = &self.header()[range.clone()];
            if let Some(color) = self.role.notice_color(palette) {
                let title_end = self
                    .notice_title
                    .then(|| self.text.find('\n').unwrap_or(self.text.len()));
                let in_title = title_end.is_some_and(|end| range.end <= end);
                let line = notice_line(&self.text, range.clone(), color, is_command);
                return if in_title { line.bold() } else { line };
            }
            if let Some(meta) = &self.compaction {
                const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
                let color = self.compaction_color(palette).unwrap_or(palette.accent);
                let (marker, badge) = match meta.status {
                    CompactionPhase::InProgress => (
                        animation_tick.map_or("◐", |tick| {
                            SPINNER[(tick % SPINNER.len() as u128) as usize]
                        }),
                        palette.warning,
                    ),
                    CompactionPhase::Completed => ("◈", color),
                    CompactionPhase::Failed => ("✕", palette.error),
                    CompactionPhase::Cancelled => ("–", palette.muted),
                };
                if row == 0 {
                    let mut spans = vec![
                        "▌ ".fg(badge),
                        marker.fg(badge).bold(),
                        " ".into(),
                        text.fg(badge).bold(),
                    ];
                    if self.has_detail() {
                        let disclosure = if self.expanded {
                            "  ▾ hide summary"
                        } else {
                            "  ▸ summary"
                        };
                        spans.push(disclosure.fg(palette.muted));
                    }
                    return Line::from(spans).bg(palette.panel);
                }
                return Line::from(vec!["▌   ".fg(badge), text.fg(badge)]).bg(palette.panel);
            }
            if let Some(status) = self.tool_status {
                let (marker, color) = match status {
                    _ if self.approval == Some(ManualApproval::Rejected) => ("–", palette.muted),
                    _ if self.approval == Some(ManualApproval::Pending) => ("○", palette.muted),
                    ToolCallStatus::Pending => ("○", palette.muted),
                    ToolCallStatus::InProgress => ("◐", palette.warning),
                    ToolCallStatus::Completed => ("✓", palette.success),
                    ToolCallStatus::Failed => ("✕", palette.error),
                    _ => ("·", palette.muted),
                };
                let bullet = if row == 0 {
                    marker.fg(color).bold()
                } else {
                    " ".into()
                };
                let disclosure = if row != 0 || !self.has_detail() {
                    " "
                } else if self.expanded {
                    "▾"
                } else {
                    "▸"
                };
                let mut spans = vec![bullet, " ".into()];
                if let Some(approval) = self.approval {
                    let diamond = match (row, approval) {
                        (0, ManualApproval::Pending) => "◈".fg(palette.warning),
                        (0, ManualApproval::Granted) => "◆".fg(palette.accent),
                        (0, ManualApproval::Rejected) => "◇".fg(palette.error),
                        _ => " ".into(),
                    };
                    spans.extend([diamond, " ".into()]);
                }
                spans.extend([disclosure.fg(palette.muted), " ".into()]);
                let arguments = if self.shell {
                    palette.accent
                } else {
                    palette.muted
                };
                // The first row opens with the tool name; the rest is its arguments.
                let name_end = if row == 0 {
                    text.find('(').unwrap_or(text.len())
                } else {
                    0
                };
                let (name, rest) = text.split_at(name_end);
                if !name.is_empty() {
                    spans.push(name.fg(palette.foreground).bold());
                }
                if !rest.is_empty() {
                    spans.push(rest.fg(arguments));
                }
                return Line::from(spans);
            }
            if let Some(line) = self.highlighted_rows.get(&row) {
                let spans: Vec<Span<'_>> = line
                    .spans
                    .iter()
                    .map(|span| Span::styled(span.content.as_ref(), span.style))
                    .collect();
                let mut styled = Line::from(spans).style(line.style);
                if self.code_rows.get(row).copied().unwrap_or(false) && styled.style.bg.is_none() {
                    styled = styled.bg(palette.surface);
                }
                return styled;
            }
            if self.code_rows.get(row).copied().unwrap_or(false) {
                return Line::styled(text, Style::default().fg(palette.foreground))
                    .bg(palette.surface);
            }
            if matches!(self.role, Role::Agent | Role::Thought) {
                let at_line_start = range.start == 0 || self.text[..range.start].ends_with('\n');
                if at_line_start && let Some(heading) = markdown_heading(text) {
                    return Line::styled(
                        heading,
                        Style::default().add_modifier(ratatui::style::Modifier::BOLD),
                    );
                }
                let line = Line::from(inline(text));
                return if self.role == Role::Thought {
                    line.fg(palette.muted).italic()
                } else {
                    line
                };
            }
            if matches!(self.role, Role::Command(_)) {
                let mut parts = vec!["▏ ".fg(palette.border)];
                if let Some(agent_row) = text.strip_prefix("agent:") {
                    if let Some((name, description)) = agent_row.split_once("  ") {
                        parts.push(name.fg(palette.agent_command).bold());
                        parts.push(" [agent]".fg(palette.agent_command));
                        parts.push("  ".into());
                        parts.push(description.fg(palette.foreground));
                    } else {
                        parts.push(agent_row.fg(palette.agent_command));
                    }
                } else if let Some((name, description)) = text.split_once("  ") {
                    parts.push(name.fg(palette.accent));
                    parts.push("  ".into());
                    parts.push(description.fg(palette.foreground));
                } else {
                    parts.push(text.fg(palette.foreground));
                }
                return Line::from(parts).bg(palette.panel);
            }
            return Line::raw(text);
        }
        let body_row = row - self.rows.len();
        if body_row == 0
            && self.expanded
            && let Some(approval) = self.approval
        {
            let (label, color) = match approval {
                ManualApproval::Pending => ("Approval · Waiting for your choice", palette.warning),
                ManualApproval::Granted => ("Approval · Manual", palette.accent),
                ManualApproval::Rejected => ("Approval · Rejected", palette.error),
            };
            return Line::from(vec!["    ".into(), label.fg(color)]);
        }
        let detail_row = body_row - self.approval_rows();
        if let Some(line) = self.detail_lines.get(detail_row) {
            return Line::from(
                line.spans
                    .iter()
                    .map(|span| Span::styled(span.content.as_ref(), span.style))
                    .collect::<Vec<_>>(),
            )
            .style(line.style);
        }
        if let Some(detail) = &self.detail
            && let Some(range) = self.detail_rows.get(detail_row)
        {
            let text = &detail[range.clone()];
            if self.role == Role::Compaction {
                let border = self.compaction_color(palette).unwrap_or(palette.border);
                let at_line_start = range.start == 0 || detail[..range.start].ends_with('\n');
                let heading =
                    at_line_start
                        .then(|| markdown_heading(text))
                        .flatten()
                        .map(|heading| {
                            vec![Span::styled(
                                heading,
                                Style::default().fg(palette.foreground).bold(),
                            )]
                        });
                let styled = heading.unwrap_or_else(|| {
                    inline(text)
                        .into_iter()
                        .map(|span| {
                            if span.style.fg.is_none() {
                                span.fg(palette.muted)
                            } else {
                                span
                            }
                        })
                        .collect()
                });
                let mut spans = Vec::with_capacity(styled.len() + 1);
                spans.push("▏ ".fg(border));
                spans.extend(styled);
                return Line::from(spans).bg(palette.surface);
            }
        }
        Line::default()
    }
}

pub(super) fn notice_line(
    text: &str,
    row: Range<usize>,
    color: Color,
    is_command: fn(&str) -> bool,
) -> Line<'_> {
    let mut spans = Vec::new();
    // Recognize the full command even when the viewport splits it across rows.
    let start = text[..row.start].rfind(char::is_whitespace).unwrap_or(0);
    let end = text[row.end..]
        .find(char::is_whitespace)
        .map_or(text.len(), |offset| row.end + offset);
    let mut offset = start;
    let mut plain_start = row.start;
    for word in text[start..end].split_inclusive(char::is_whitespace) {
        let token = word.trim_start_matches(['`', '\'', '"', '(', '[']);
        let command = token.trim_end_matches(|ch: char| {
            ch.is_whitespace()
                || matches!(
                    ch,
                    '`' | '\'' | '"' | ')' | ']' | '.' | ',' | ':' | ';' | '!' | '?'
                )
        });
        if command.starts_with('/') && is_command(command) {
            let command_start = offset + word.len() - token.len();
            let start = command_start.max(row.start);
            let end = (command_start + command.len()).min(row.end);
            if start < end {
                spans.push(Span::raw(&text[plain_start..start]));
                spans.push(text[start..end].fg(color).bold());
                plain_start = end;
            }
        }
        offset += word.len();
    }
    spans.push(Span::raw(&text[plain_start..row.end]));
    Line::from(spans)
}

pub(crate) fn inline(text: &str) -> Vec<Span<'_>> {
    inline_links(text, |_, _| {})
}

pub(super) fn inline_links<'a>(
    text: &'a str,
    mut record_link: impl FnMut(Range<usize>, &'a str),
) -> Vec<Span<'a>> {
    let mut spans = Vec::new();
    let mut rest = text;
    while !rest.is_empty() {
        if let Some((label, url, tail)) = link(rest) {
            let start = spans.len();
            spans.push(Span::styled(
                label,
                Style::default().add_modifier(ratatui::style::Modifier::UNDERLINED),
            ));
            if !url.is_empty() {
                spans.push(Span::raw(" "));
                spans.push(Span::styled(url, Style::default().fg(Color::Blue)));
            }
            if crate::elicitation::is_safe_http_url(url) {
                record_link(start..spans.len(), url);
            }
            rest = tail;
            continue;
        }
        let offset = text.len() - rest.len();
        if let Some(url) = bare_url(text, offset) {
            let start = spans.len();
            spans.push(url.fg(Color::Blue).underlined());
            record_link(start..spans.len(), url);
            rest = &rest[url.len()..];
            continue;
        }
        if let Some(tail) = rest.strip_prefix("**")
            && let Some(end) = tail.find("**")
        {
            spans.push(Span::styled(
                &tail[..end],
                Style::default().add_modifier(ratatui::style::Modifier::BOLD),
            ));
            rest = &tail[end + 2..];
            continue;
        }
        if let Some(tail) = rest.strip_prefix('`')
            && let Some(end) = tail.find('`')
        {
            spans.push(Span::styled(&tail[..end], Style::default().fg(Color::Cyan)));
            rest = &tail[end + 1..];
            continue;
        }
        if let Some(marker) = rest.chars().next().filter(|ch| matches!(ch, '*' | '_'))
            && let Some(tail) = rest.strip_prefix(marker)
            && let Some(end) = tail.find(marker)
        {
            spans.push(Span::styled(
                &tail[..end],
                Style::default().add_modifier(ratatui::style::Modifier::ITALIC),
            ));
            rest = &tail[end + marker.len_utf8()..];
            continue;
        }
        let next = rest
            .char_indices()
            .skip(1)
            .find(|&(index, ch)| {
                matches!(ch, '*' | '_' | '`' | '[')
                    || (matches!(ch, 'h' | 'H') && bare_url(text, offset + index).is_some())
            })
            .map_or(rest.len(), |(index, _)| index);
        spans.push(Span::raw(&rest[..next]));
        rest = &rest[next..];
    }
    spans
}

pub(crate) fn markdown_heading(text: &str) -> Option<&str> {
    let trimmed = text.trim_start();
    let hashes = trimmed.chars().take_while(|ch| *ch == '#').count();
    ((1..=6).contains(&hashes) && trimmed[hashes..].starts_with(' '))
        .then(|| trimmed[hashes..].trim_start())
}

fn link(text: &str) -> Option<(&str, &str, &str)> {
    let tail = text.strip_prefix('[')?;
    let close = tail.find("](")?;
    let rest = &tail[close + 2..];
    let mut depth = 0;
    for (offset, ch) in rest.char_indices() {
        match ch {
            '(' => depth += 1,
            ')' if depth == 0 => {
                let destination = rest[..offset].trim();
                let url = if let Some(angle) = destination.strip_prefix('<') {
                    angle.split_once('>')?.0
                } else {
                    destination.split_whitespace().next().unwrap_or("")
                };
                return Some((&tail[..close], url, &rest[offset + 1..]));
            }
            ')' => depth -= 1,
            _ => {}
        }
    }
    None
}

fn bare_url(text: &str, start: usize) -> Option<&str> {
    let rest = &text[start..];
    if text[..start]
        .chars()
        .next_back()
        .is_some_and(|ch| ch.is_alphanumeric() || matches!(ch, '_' | '/' | '@'))
    {
        return None;
    }
    if !rest
        .get(..8)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("https://"))
        && !rest
            .get(..7)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("http://"))
    {
        return None;
    }
    let end = rest
        .find(|ch: char| ch.is_whitespace() || matches!(ch, '<' | '>' | '"' | '`'))
        .unwrap_or(rest.len());
    let mut url = rest[..end].trim_end_matches(['.', ',', ';', ':', '!', '?', '\'']);
    loop {
        let pair = match url.as_bytes().last() {
            Some(b')') => ('(', ')'),
            Some(b']') => ('[', ']'),
            _ => break,
        };
        if url.matches(pair.1).count() <= url.matches(pair.0).count() {
            break;
        }
        url = &url[..url.len() - 1];
    }
    crate::elicitation::is_safe_http_url(url).then_some(url)
}
