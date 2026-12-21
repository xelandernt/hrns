use std::collections::BTreeMap;
use std::ops::Range;

use ratatui::style::{Color, Style, Stylize};
use ratatui::text::{Line, Span};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use crate::highlight;
use crate::theme::Palette;

use super::Transcript;
use super::actions::ActionRows;
#[cfg(not(target_family = "wasm"))]
use super::entry::LinkRange;
use super::entry::{ManualApproval, Role, markdown_heading};
use super::links;
use super::table;

pub(super) enum AnchorRow {
    Start,
    Spacer,
    Text { byte: usize, line_offset: usize },
    Detail(usize),
    Approval,
}

impl Transcript {
    pub fn scroll_page(&mut self, down: bool) {
        let distance = self.viewport_height.saturating_sub(2).max(1) as i32;
        self.scroll(if down { distance } else { -distance });
    }

    pub fn scroll(&mut self, rows: i32) {
        self.selected_prompt = None;
        let end = self.total.saturating_sub(self.viewport_height);
        self.top = self.top.saturating_add_signed(rows as isize).min(end);
        if self.top == end {
            self.follow();
        } else {
            self.following = false;
        }
    }

    /// Moves to `top`, following the tail when the move reaches it.
    pub fn scroll_to(&mut self, top: usize) {
        self.selected_prompt = None;
        let end = self.total.saturating_sub(self.viewport_height);
        self.top = top.min(end);
        if self.top >= end {
            self.follow();
        } else {
            self.following = false;
        }
    }

    pub fn top(&self) -> usize {
        self.top
    }

    pub fn total(&self) -> usize {
        self.total
    }

    pub fn viewport_height(&self) -> usize {
        self.viewport_height
    }

    pub fn following(&self) -> bool {
        self.following
    }

    pub fn begin_replay(&mut self) {
        self.finish_actions();
        self.replay_from = Some(self.entries.len());
    }

    pub fn replaying(&self) -> bool {
        self.replay_from.is_some()
    }

    pub fn cancel_replay(&mut self) -> bool {
        let Some(from) = self.replay_from.take() else {
            return false;
        };
        self.trim(from);
        true
    }

    pub fn retry_replay(&mut self) {
        if let Some(from) = self.replay_from {
            self.trim(from);
        }
    }

    pub fn entry_count(&self) -> usize {
        self.entries.len()
    }

    pub fn last_user_entry_index(&self) -> Option<usize> {
        let start = self.replay_from.unwrap_or(0);
        self.entries[start..]
            .iter()
            .rposition(|entry| entry.role == Role::User)
            .map(|index| start + index)
    }

    /// Truncates the transcript to the first `len` entries (e.g. dropping an in-flight turn on `/fork`).
    pub fn truncate_entries(&mut self, len: usize) {
        if len < self.entries.len() {
            self.trim(len);
            self.follow();
        }
    }

    /// Discards everything from `from` onward, keeping the prefix intact.
    pub(super) fn trim(&mut self, from: usize) {
        self.entries.truncate(from.min(self.entries.len()));
        self.actions.trim(from);
        self.reset_layout();
    }

    pub fn commit_replay(&mut self) {
        if let Some(from) = self.replay_from.take() {
            self.finish_actions();
            self.entries.drain(..from.min(self.entries.len()));
            self.actions.discard_prefix(from);
            self.reset_layout();
            self.follow();
        }
    }

    pub(super) fn reset_layout(&mut self) {
        self.measured = 0;
        self.laid_out = 0;
        self.total = 0;
        self.top = 0;
        self.selected_prompt = None;
    }

    pub(super) fn anchor(&self) -> Option<(usize, AnchorRow)> {
        let index = self.entries[..self.laid_out].partition_point(|entry| entry.end <= self.top);
        let entry = self.entries.get(index)?;
        let row = self.top.saturating_sub(self.entry_start(index));
        let heading = if self.headless {
            0
        } else {
            entry.heading_rows()
        };
        let anchor = match row.checked_sub(heading) {
            Some(row) if row < entry.rows.len() => {
                let byte = entry.rows[row].start;
                let first = entry.rows.partition_point(|range| range.start < byte);
                AnchorRow::Text {
                    byte,
                    line_offset: row - first,
                }
            }
            Some(row) => row
                .checked_sub(entry.rows.len() + entry.approval_rows())
                .map_or(AnchorRow::Approval, |detail| {
                    entry
                        .detail_rows
                        .get(detail)
                        .map_or(AnchorRow::Spacer, |range| AnchorRow::Detail(range.start))
                }),
            None => AnchorRow::Start,
        };
        Some((index, anchor))
    }

    pub(super) fn restore(&self, (index, anchor): (usize, AnchorRow)) -> usize {
        let entry = &self.entries[index];
        let start = self.entry_start(index);
        if entry.end == start {
            return start;
        }
        if !entry.action_visible {
            return start;
        }
        let row_at = |rows: &[Range<usize>], byte: usize| {
            rows.partition_point(|range| range.start <= byte)
                .saturating_sub(1)
        };
        let heading = if self.headless {
            0
        } else {
            entry.heading_rows()
        };
        match anchor {
            AnchorRow::Spacer => entry.end.saturating_sub(1),
            AnchorRow::Text { byte, line_offset } => {
                let last = row_at(&entry.rows, byte);
                let row = entry.rows.get(last).map_or(last, |range| {
                    let first = entry
                        .rows
                        .partition_point(|candidate| candidate.start < range.start);
                    first + line_offset.min(last - first)
                });
                start + heading + row
            }
            AnchorRow::Detail(byte) if !entry.detail_rows.is_empty() => {
                start
                    + heading
                    + entry.rows.len()
                    + entry.approval_rows()
                    + row_at(&entry.detail_rows, byte)
            }
            AnchorRow::Approval if entry.approval_rows() > 0 => start + heading + entry.rows.len(),
            _ => start,
        }
    }

    pub fn follow(&mut self) {
        self.following = true;
        self.output_pending = false;
        self.selected_prompt = None;
    }

    pub fn output_pending(&self) -> bool {
        self.output_pending
    }

    pub fn jump_prompt(&mut self, forward: bool) {
        self.measure();
        let prompts = self
            .entries
            .iter()
            .enumerate()
            .filter(|(_, entry)| entry.role == Role::User);
        let target = if let Some(selected) = self.selected_prompt {
            if forward {
                prompts
                    .map(|(index, _)| index)
                    .find(|&index| index > selected)
            } else {
                prompts
                    .map(|(index, _)| index)
                    .rfind(|&index| index < selected)
            }
        } else if forward {
            prompts
                .map(|(index, _)| index)
                .find(|&index| self.entry_start(index) > self.top)
        } else {
            prompts
                .map(|(index, _)| index)
                .rfind(|&index| self.following || self.entry_start(index) < self.top)
        };
        if let Some(target) = target {
            self.selected_prompt = Some(target);
            self.following = false;
        }
    }

    pub(super) fn entry_start(&self, index: usize) -> usize {
        index
            .checked_sub(1)
            .map_or(0, |previous| self.entries[previous].end)
    }

    pub fn latest_agent(&self) -> Option<&str> {
        self.entries
            .iter()
            .rev()
            .find(|entry| entry.role == Role::Agent)
            .map(|entry| entry.text.as_str())
    }

    pub fn find(&mut self, query: &str) -> bool {
        let query = query.to_lowercase();
        self.measure();
        let Some((index, in_text)) =
            self.entries
                .iter()
                .enumerate()
                .rev()
                .find_map(|(index, entry)| {
                    if entry.role == Role::Thought && entry.text.trim().is_empty() {
                        return None;
                    }
                    if entry.header().to_lowercase().contains(&query) {
                        Some((index, true))
                    } else if entry.text.to_lowercase().contains(&query)
                        || entry
                            .detail
                            .as_deref()
                            .is_some_and(|detail| detail.to_lowercase().contains(&query))
                    {
                        // Only the full header or the details hold the match.
                        Some((index, false))
                    } else {
                        None
                    }
                })
        else {
            return false;
        };
        let mut reflow = false;
        if self.entries[index].role.is_action()
            && let Some(first) = self.actions.reveal(index)
        {
            self.measured = self.measured.min(first);
            reflow = true;
        }
        let reveal = !in_text || self.entries[index].role == Role::Thought;
        if reveal && !self.entries[index].expanded {
            self.entries[index].expanded = true;
            self.measured = self.measured.min(index);
            reflow = true;
        }
        if reflow {
            self.measure();
        }
        let entry = &self.entries[index];
        let label = entry.heading_rows();
        let matches =
            |text: Option<&str>| text.is_some_and(|text| text.to_lowercase().contains(&query));
        let header = entry.header();
        let header_row = entry
            .rows
            .iter()
            .position(|range| matches(header.get(range.clone())));
        let row = match header_row {
            Some(row) => row + label,
            None if in_text => 0,
            None => entry
                .detail_rows
                .iter()
                .position(|range| {
                    matches(
                        entry
                            .detail
                            .as_deref()
                            .and_then(|detail| detail.get(range.clone())),
                    )
                })
                .map_or(0, |row| {
                    row + label + entry.rows.len() + entry.approval_rows()
                }),
        };
        self.top = index
            .checked_sub(1)
            .map_or(0, |prev| self.entries[prev].end)
            + row;
        self.following = false;
        self.selected_prompt = None;
        true
    }

    pub fn visible(
        &mut self,
        width: u16,
        height: u16,
        palette: &Palette,
        animation_tick: u128,
        is_command: fn(&str) -> bool,
    ) -> VisibleTranscript<'_> {
        let mut visible = VisibleTranscript::default();
        if width == 0 || height == 0 {
            return visible;
        }
        let reflow = self.width != width
            || self.is_light != palette.is_light
            || self.measured < self.entries.len();
        let anchor = if reflow && !self.following {
            self.anchor()
        } else {
            None
        };
        if self.width != width || self.is_light != palette.is_light {
            self.width = width;
            self.is_light = palette.is_light;
            self.measured = 0;
        }
        self.viewport_height = usize::from(height);
        self.measure();
        if let Some(anchor) = anchor {
            self.top = self.restore(anchor);
        }
        let end = self.total.saturating_sub(self.viewport_height);
        if let Some(selected) = self.selected_prompt {
            self.top = self.entry_start(selected).min(end);
        } else if self.following {
            self.top = end;
        } else {
            self.top = self.top.min(end);
            if self.top == end {
                // Nothing holds the viewport away from the tail, so it follows again.
                self.follow();
            }
        }

        #[cfg(not(target_family = "wasm"))]
        {
            visible.top = self.top;
        }
        let mut row = self.top;
        let mut index = self.entries.partition_point(|entry| entry.end <= row);
        let animation_tick = self.animating_actions().then_some(animation_tick);
        let compact = self.actions.compact();
        visible.lines.reserve(usize::from(height));
        while let Some(entry) = self.entries.get(index) {
            let start = self.entry_start(index);
            let border = entry.role.notice_color(palette);
            let content_rows = if self.headless {
                0
            } else {
                entry.heading_rows()
            } + entry.rows.len();
            while row < entry.end {
                let entry_row = row - start;
                let is_action_heading = !self.headless && entry_row == 0 && entry.action_heading;
                let line_row = if self.headless {
                    entry_row
                        + usize::from(
                            entry
                                .role
                                .label(palette, entry.expanded, entry.has_detail())
                                .is_some(),
                        )
                } else {
                    entry_row.saturating_sub(usize::from(entry.action_heading))
                };
                let mut line =
                    if is_action_heading && let Some(heading) = self.actions.layout(index).0 {
                        heading.line(palette, animation_tick)
                    } else {
                        entry.line(line_row, palette, animation_tick, is_command)
                    };
                let indent = entry
                    .role
                    .indent(usize::from(width), compact && !is_action_heading);
                if !line.spans.is_empty() || line.style.bg.is_some() {
                    if !is_action_heading && entry.preview_prefix_width(usize::from(width)) > 0 {
                        let prefix = if entry_row == usize::from(entry.action_heading) {
                            "↳ "
                        } else {
                            "  "
                        };
                        line.spans.insert(0, prefix.fg(palette.border));
                    }
                    if !indent.is_empty() {
                        line.spans.insert(
                            0,
                            Span::styled(indent, Style::default().bg(palette.background)),
                        );
                    }
                }
                #[cfg(not(target_family = "wasm"))]
                let mut copy_row = CopyRow::default();
                #[cfg(not(target_family = "wasm"))]
                if !is_action_heading
                    && let Some(text_row) = line_row.checked_sub(usize::from(
                        entry.heading_rows() > usize::from(entry.action_heading),
                    ))
                    && let Some(source) = entry.rows.get(text_row)
                {
                    let prefix = indent.width() + entry.preview_prefix_width(usize::from(width));
                    if let Some(links) = entry.link_rows.get(&text_row) {
                        visible.links.extend(links.iter().map(|link| VisibleLink {
                            id: (index, source.start, link.span),
                            row: visible.lines.len() as u16,
                            columns: prefix + link.columns.start..prefix + link.columns.end,
                            url: &link.url,
                        }));
                    }

                    if text_row > 0 && !entry.table_rows.contains_key(&text_row) {
                        let previous_row = text_row - 1;
                        let previous = &entry.rows[previous_row];
                        copy_row.continues = !entry.table_rows.contains_key(&previous_row)
                            && (previous.end == source.start
                                || (previous == source
                                    && !source.is_empty()
                                    && entry.highlighted_rows.contains_key(&text_row)));
                        copy_row.prefix = (prefix
                            + match entry.role {
                                Role::Tool => 4 + 2 * usize::from(entry.approval.is_some()),
                                Role::Compaction => 4,
                                Role::Command(_) => 2,
                                _ => 0,
                            }) as u16;
                    }
                }
                if entry.role == Role::User && entry_row < content_rows {
                    if line.width() == 0 {
                        line.spans.push(Span::raw(" "));
                    }
                    line = if self.selected_prompt == Some(index) {
                        line.bg(palette.panel).bold()
                    } else {
                        line.bg(palette.surface)
                    };
                }
                if let Some(color) = border
                    && entry_row < content_rows
                {
                    visible
                        .notice_borders
                        .push(((row - self.top) as u16, color));
                }
                #[cfg(not(target_family = "wasm"))]
                {
                    copy_row.width = line.width().min(usize::from(width)) as u16;
                    visible.copy_rows.push(copy_row);
                }
                visible.lines.push(line);
                if visible.lines.len() == usize::from(height) {
                    return visible;
                }
                row += 1;
            }
            index += 1;
            if self
                .entries
                .get(index)
                .is_some_and(|entry| entry.end <= row)
            {
                index += self.entries[index..].partition_point(|entry| entry.end <= row);
            }
        }
        visible
    }

    fn measure(&mut self) {
        let palette = crate::theme::palette(if self.is_light { "light" } else { "dark" });
        let compact = self.actions.compact();
        let mut end = self
            .measured
            .checked_sub(1)
            .map_or(0, |prev| self.entries[prev].end);
        for (index, entry) in self.entries.iter_mut().enumerate().skip(self.measured) {
            if entry.role == Role::Thought && entry.text.trim().is_empty() {
                entry.end = end;
                continue;
            }
            if entry.role.is_action() {
                let (heading, rows) = self.actions.layout(index);
                entry.action_heading = heading.is_some();
                entry.action_preview = rows == ActionRows::Preview;
                entry.action_visible =
                    rows != ActionRows::Hidden || entry.approval == Some(ManualApproval::Pending);
                if !entry.action_visible {
                    end += usize::from(entry.action_heading);
                    entry.end = end;
                    continue;
                }
            }
            let viewport_width = usize::from(self.width);
            let width = viewport_width.saturating_sub(
                entry.role.indent(viewport_width, compact).len()
                    + entry.preview_prefix_width(viewport_width),
            );
            entry.table_rows.clear();
            entry.highlighted_rows.clear();
            #[cfg(not(target_family = "wasm"))]
            entry.link_rows.clear();
            if entry.role == Role::Thought && !entry.expanded {
                entry.rows.clear();
                entry.code_rows.clear();
                entry.code_cache.clear();
            } else if matches!(entry.role, Role::Agent | Role::Thought) {
                let layout =
                    MarkdownLayout::new(&entry.text, width, &palette, &mut entry.code_cache);
                entry.rows = layout.rows;
                entry.code_rows = layout.code_rows;
                entry.highlighted_rows = layout.highlighted_rows;
                #[cfg(not(target_family = "wasm"))]
                {
                    entry.link_rows = layout.link_rows;
                }
                entry.table_rows = layout.table_rows;
            } else {
                let indent = match entry.role {
                    Role::Tool => 4 + 2 * usize::from(entry.approval.is_some()),
                    Role::Compaction => 4 + if entry.has_detail() { 16 } else { 0 },
                    Role::Command(_) => 2,
                    _ => 0,
                };
                let width = width.saturating_sub(indent).max(1);
                entry.rows = if entry.role == Role::Tool {
                    wrap_words(entry.header(), width)
                } else {
                    wrap(entry.header(), width)
                };
                entry.code_rows.clear();
            }
            if entry.role == Role::Tool {
                (entry.detail_rows, entry.detail_lines) = entry.tool_body(width, &palette);
            } else if entry.role == Role::Diff {
                entry.detail_lines.clear();
                entry.detail_rows.clear();
                if entry.expanded {
                    for row in
                        highlight::diff::render_detail_blocks(&entry.detail_blocks, width, &palette)
                    {
                        entry.detail_rows.push(row.source);
                        entry.detail_lines.push(row.line);
                    }
                }
            } else {
                entry.detail_lines.clear();
                entry.detail_rows = match entry.detail.as_deref() {
                    Some(detail) if entry.expanded => wrap(detail, width.saturating_sub(2).max(1)),
                    _ => Vec::new(),
                };
            }
            let extra = if self.headless {
                0
            } else {
                1 + entry.heading_rows()
            };
            end += entry.rows.len() + entry.detail_rows.len() + entry.approval_rows() + extra;
            entry.end = end;
        }
        self.measured = self.entries.len();
        self.laid_out = self.measured;
        self.total = end;
    }
}

#[cfg(not(target_family = "wasm"))]
pub struct VisibleLink<'a> {
    pub id: (usize, usize, usize),
    pub row: u16,
    pub columns: Range<usize>,
    pub url: &'a std::sync::Arc<str>,
}

#[cfg(not(target_family = "wasm"))]
#[derive(Clone, Copy, Default)]
pub(crate) struct CopyRow {
    pub width: u16,
    pub prefix: u16,
    pub continues: bool,
}

#[derive(Default)]
pub struct VisibleTranscript<'a> {
    #[cfg(not(target_family = "wasm"))]
    pub top: usize,
    #[cfg(not(target_family = "wasm"))]
    pub links: Vec<VisibleLink<'a>>,
    #[cfg(not(target_family = "wasm"))]
    pub(crate) copy_rows: Vec<CopyRow>,
    pub lines: Vec<Line<'a>>,
    pub notice_borders: Vec<(u16, Color)>,
}

#[derive(Default)]
pub(super) struct MarkdownLayout {
    rows: Vec<Range<usize>>,
    code_rows: Vec<bool>,
    highlighted_rows: BTreeMap<usize, Line<'static>>,
    #[cfg(not(target_family = "wasm"))]
    link_rows: BTreeMap<usize, Vec<LinkRange>>,
    table_rows: BTreeMap<usize, Line<'static>>,
}

impl MarkdownLayout {
    fn new(
        text: &str,
        width: usize,
        palette: &Palette,
        code_cache: &mut BTreeMap<usize, highlight::IncrementalCodeHighlighter>,
    ) -> Self {
        let width = width.max(1);
        let mut layout = Self::default();
        let mut start = 0;
        for table in table::parse(text) {
            layout.push_text(
                &text[start..table.source.start],
                start,
                width,
                palette,
                code_cache,
            );
            for (source, line) in table.lines(width) {
                layout.table_rows.insert(layout.rows.len(), line);
                layout.rows.push(source);
                layout.code_rows.push(false);
            }
            start = table.source.end;
        }
        layout.push_text(&text[start..], start, width, palette, code_cache);
        layout
    }

    fn push_text(
        &mut self,
        text: &str,
        mut start: usize,
        width: usize,
        palette: &Palette,
        code_cache: &mut BTreeMap<usize, highlight::IncrementalCodeHighlighter>,
    ) {
        let mut fence: Option<CodeFence> = None;
        for line in text.split_inclusive('\n') {
            let line_start = start;
            start += line.len();

            if let Some(active) = fence.as_mut() {
                if is_closing_fence(line, active.ch, active.len) {
                    if let Some(completed) = fence.take() {
                        self.flush_code_block(completed, width, palette, code_cache);
                    }
                    let row_range =
                        line_start..line_start + highlight::strip_line_ending(line).len();
                    self.highlighted_rows
                        .insert(self.rows.len(), Line::default());
                    self.rows.push(row_range);
                    self.code_rows.push(false);
                } else {
                    let trimmed_len = highlight::strip_line_ending(line).len();
                    active.code.push_str(line);
                    active
                        .line_ranges
                        .push(line_start..line_start + trimmed_len);
                }
                continue;
            }

            if let Some((ch, len, info)) = parse_opening_fence(line) {
                let row_range = line_start..line_start + highlight::strip_line_ending(line).len();
                let lang = highlight::fence_language_token(info);
                if !lang.is_empty() {
                    let label_range = wrap(lang, width)
                        .into_iter()
                        .next()
                        .unwrap_or(0..lang.len());
                    self.highlighted_rows.insert(
                        self.rows.len(),
                        Line::from(Span::styled(
                            lang[label_range].to_owned(),
                            Style::default().fg(palette.muted),
                        )),
                    );
                } else {
                    self.highlighted_rows
                        .insert(self.rows.len(), Line::default());
                }
                self.rows.push(row_range);
                self.code_rows.push(false);
                fence = Some(CodeFence {
                    open_offset: line_start,
                    ch,
                    len,
                    lang: lang.to_owned(),
                    code: String::new(),
                    line_ranges: Vec::new(),
                });
                continue;
            }

            let trimmed = highlight::strip_line_ending(line);
            if (trimmed.contains("://") || trimmed.contains("]("))
                && self.push_link_line(trimmed, line_start, width)
            {
                continue;
            }
            for range in wrap(line, width) {
                self.rows
                    .push(line_start + range.start..line_start + range.end);
                self.code_rows.push(false);
            }
        }

        if let Some(unclosed) = fence {
            self.flush_code_block(unclosed, width, palette, code_cache);
        }
    }

    fn push_link_line(&mut self, source: &str, start: usize, width: usize) -> bool {
        let heading = markdown_heading(source);
        let Some(linked) = links::parse(heading.unwrap_or(source)) else {
            return false;
        };
        let spans = linked.spans;

        let text: String = spans.iter().map(|span| span.content.as_ref()).collect();
        let mut offset = 0;
        let positioned: Vec<_> = spans
            .iter()
            .map(|span| {
                let start = offset;
                offset += span.content.len();
                start..offset
            })
            .collect();
        let mut first_span = 0;
        let mut rows = wrap(&text, width);
        if rows.is_empty() {
            rows.push(0..0);
        }
        for row in rows {
            let mut styled = Vec::new();
            #[cfg(not(target_family = "wasm"))]
            let mut row_links: Vec<LinkRange> = Vec::new();
            while positioned
                .get(first_span)
                .is_some_and(|span| span.end <= row.start)
            {
                first_span += 1;
            }
            for (index, span_range) in positioned.iter().enumerate().skip(first_span) {
                if span_range.start >= row.end {
                    break;
                }
                let start = span_range.start.max(row.start);
                let end = span_range.end.min(row.end);
                let content = &text[start..end];
                styled.push(Span::styled(content.to_owned(), spans[index].style));
                #[cfg(not(target_family = "wasm"))]
                if let Some(destination) = linked.links.get(&index) {
                    let columns = text[row.start..start].width()..text[row.start..end].width();
                    if let Some(previous) = row_links.last_mut()
                        && previous.span == destination.id
                        && previous.columns.end == columns.start
                    {
                        previous.columns.end = columns.end;
                    } else {
                        row_links.push(LinkRange {
                            span: destination.id,
                            columns,
                            url: destination.url.clone(),
                        });
                    }
                }
            }
            let row_index = self.rows.len();
            let mut line = Line::from(styled);
            if heading.is_some() {
                line = line.bold();
            }
            self.highlighted_rows.insert(row_index, line);
            #[cfg(not(target_family = "wasm"))]
            self.link_rows.insert(row_index, row_links);
            self.rows.push(start..start + source.len());
            self.code_rows.push(false);
        }
        true
    }

    fn flush_code_block(
        &mut self,
        block: CodeFence,
        width: usize,
        palette: &Palette,
        code_cache: &mut BTreeMap<usize, highlight::IncrementalCodeHighlighter>,
    ) {
        let highlighted = if block.lang.is_empty() {
            None
        } else {
            let entry = code_cache.entry(block.open_offset);
            let highlighter = match entry {
                std::collections::btree_map::Entry::Occupied(mut occupied) => {
                    if !occupied.get().matches(&block.lang, palette.is_light) {
                        *occupied.get_mut() = highlight::IncrementalCodeHighlighter::new(
                            &block.lang,
                            palette.is_light,
                        );
                    }
                    occupied.into_mut()
                }
                std::collections::btree_map::Entry::Vacant(vacant) => vacant.insert(
                    highlight::IncrementalCodeHighlighter::new(&block.lang, palette.is_light),
                ),
            };
            highlighter.highlight(&block.code)
        };

        if let Some(lines) = highlighted
            && lines.len() == block.line_ranges.len()
        {
            for (source_range, spans) in block.line_ranges.into_iter().zip(lines) {
                for wrapped in highlight::wrap_spans(&spans, width) {
                    self.highlighted_rows
                        .insert(self.rows.len(), Line::from(wrapped));
                    self.rows.push(source_range.clone());
                    self.code_rows.push(true);
                }
            }
            return;
        }

        for (line, source_range) in block.code.split_inclusive('\n').zip(block.line_ranges) {
            let trimmed = highlight::strip_line_ending(line);
            let wrapped = wrap(trimmed, width);
            if wrapped.is_empty() {
                self.rows.push(source_range.start..source_range.start);
                self.code_rows.push(true);
            } else {
                for range in wrapped {
                    self.rows
                        .push(source_range.start + range.start..source_range.start + range.end);
                    self.code_rows.push(true);
                }
            }
        }
    }
}

struct CodeFence {
    open_offset: usize,
    ch: char,
    len: usize,
    lang: String,
    code: String,
    line_ranges: Vec<Range<usize>>,
}

fn parse_opening_fence(line: &str) -> Option<(char, usize, &str)> {
    let trimmed = highlight::strip_line_ending(line);
    let leading_spaces = trimmed.bytes().take_while(|&b| b == b' ').count();
    if leading_spaces > 3 {
        return None;
    }
    let rest = &trimmed[leading_spaces..];
    let fence_char = rest.chars().next().filter(|ch| matches!(ch, '`' | '~'))?;
    let fence_len = rest.chars().take_while(|&ch| ch == fence_char).count();
    if fence_len < 3 {
        return None;
    }
    let info = &rest[fence_len * fence_char.len_utf8()..];
    if fence_char == '`' && info.contains('`') {
        return None;
    }
    Some((fence_char, fence_len, info))
}

fn is_closing_fence(line: &str, ch: char, min_len: usize) -> bool {
    let trimmed = highlight::strip_line_ending(line);
    let leading_spaces = trimmed.bytes().take_while(|&b| b == b' ').count();
    if leading_spaces > 3 {
        return false;
    }
    let rest = &trimmed[leading_spaces..];
    let count = rest.chars().take_while(|&c| c == ch).count();
    count >= min_len && rest[count * ch.len_utf8()..].trim().is_empty()
}

pub(crate) fn wrap(text: &str, width: usize) -> Vec<Range<usize>> {
    wrap_up_to(text, width, usize::MAX)
}

/// Wrap like [`wrap`], but end a row after its last space when it has one, so a tool
/// header breaks between arguments instead of inside one.
pub(crate) fn wrap_words(text: &str, width: usize) -> Vec<Range<usize>> {
    let mut rows = Vec::new();
    let mut line_start = 0;
    let mut columns = 0;
    // Byte offset just past the row's last space, and the columns up to there.
    let mut last_space: Option<(usize, usize)> = None;
    for (index, grapheme) in text.grapheme_indices(true) {
        if grapheme == "\n" {
            rows.push(line_start..index);
            line_start = index + 1;
            columns = 0;
            last_space = None;
            continue;
        }
        let next = grapheme.width();
        if columns != 0 && columns + next > width {
            if let Some((after, used)) = last_space.take() {
                rows.push(line_start..after);
                line_start = after;
                columns -= used;
            }
            // The row has no space, or what follows its last space still does not fit.
            if columns != 0 && columns + next > width {
                rows.push(line_start..index);
                line_start = index;
                columns = 0;
            }
        }
        columns += next;
        if grapheme == " " {
            last_space = Some((index + 1, columns));
        }
    }
    if line_start < text.len() {
        rows.push(line_start..text.len());
    }
    rows
}

pub(crate) fn wrap_up_to(text: &str, width: usize, limit: usize) -> Vec<Range<usize>> {
    let mut rows = Vec::new();
    let mut line_start = 0;
    let mut columns = 0;
    for (index, grapheme) in text.grapheme_indices(true) {
        if grapheme == "\n" {
            rows.push(line_start..index);
            if rows.len() == limit {
                return rows;
            }
            line_start = index + 1;
            columns = 0;
            continue;
        }
        let next = grapheme.width();
        if columns != 0 && columns + next > width {
            rows.push(line_start..index);
            if rows.len() == limit {
                return rows;
            }
            line_start = index;
            columns = 0;
        }
        columns += next;
    }
    if line_start < text.len() {
        rows.push(line_start..text.len());
    }
    rows
}
