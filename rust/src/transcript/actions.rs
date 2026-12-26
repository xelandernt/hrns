use std::time::Duration;

use agent_client_protocol::v1::schema::{ToolCallStatus, ToolKind};
use ratatui::style::Stylize;
use ratatui::text::Line;
use web_time::Instant;

use super::entry::{Entry, ManualApproval, Role, ToolMeta};
use crate::preferences::DetailsMode;
use crate::theme::Palette;
use crate::tool_input::count_label;

pub(crate) const ACTION_FRAME_MILLIS: u128 = 100;
const ACTION_SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

#[derive(Default)]
pub(super) struct ActionBlocks {
    blocks: Vec<ActionBlock>,
    active: bool,
    mode: DetailsMode,
}

struct ActionBlock {
    first: usize,
    last: usize,
    tail_start: usize,
    count: usize,
    expanded: bool,
    timing: Option<ActionTiming>,
}

#[derive(Clone, Copy)]
enum ActionTiming {
    Running(Instant),
    Finished(Duration),
}

#[derive(PartialEq, Eq)]
pub(super) enum ActionRows {
    Full,
    Preview,
    Hidden,
}

pub(super) struct ActionHeading {
    count: usize,
    expanded: bool,
    active: bool,
    timing: Option<ActionTiming>,
    summary_entries: Option<usize>,
}

impl ActionHeading {
    pub(super) fn line(
        &self,
        entries: &[Entry],
        palette: &Palette,
        animation_tick: Option<u128>,
    ) -> Line<'static> {
        let arrow = if self.expanded { "▾" } else { "▸" };
        if let Some(len) = self.summary_entries {
            let label = activity_summary(&entries[..len.min(entries.len())], self.active);
            let mut line = Line::from(format!("{arrow} ").fg(palette.muted));
            if self.active
                && let Some(tick) = animation_tick
            {
                let spinner = ACTION_SPINNER[(tick % ACTION_SPINNER.len() as u128) as usize];
                line.push_span(format!("{spinner} ").fg(palette.warning));
            }
            line.push_span(label.fg(palette.muted).bold());
            return line;
        }
        let noun = if self.count == 1 { "action" } else { "actions" };
        let mut line = Line::from(
            format!("{arrow} {} {noun}", self.count)
                .fg(palette.muted)
                .bold(),
        );
        if let Some(timing) = self.timing {
            let elapsed = match timing {
                ActionTiming::Running(start) => start.elapsed(),
                ActionTiming::Finished(elapsed) => elapsed,
            };
            line.push_span(format!(" · {}", format_elapsed(elapsed)).fg(palette.muted));
        }
        if self.active
            && let Some(tick) = animation_tick
        {
            let spinner = ACTION_SPINNER[(tick % ACTION_SPINNER.len() as u128) as usize];
            line.push_span(" · ".fg(palette.muted));
            line.push_span(format!("{spinner} Running").fg(palette.warning));
        }
        line
    }
}

fn activity_summary(entries: &[Entry], active: bool) -> String {
    const TYPES: [(ToolKind, &str, &str); 8] = [
        (ToolKind::Read, "read", "reads"),
        (ToolKind::Search, "search", "searches"),
        (ToolKind::Edit, "edit", "edits"),
        (ToolKind::Execute, "command", "commands"),
        (ToolKind::Fetch, "fetch", "fetches"),
        (ToolKind::Delete, "deletion", "deletions"),
        (ToolKind::Move, "move", "moves"),
        (ToolKind::Other, "tool", "tools"),
    ];
    let mut counts = [0; TYPES.len()];
    let mut has_tools = false;
    for entry in entries.iter().filter(|entry| entry.role == Role::Tool) {
        has_tools = true;
        if entry.approval == Some(ManualApproval::Rejected)
            || !matches!(
                entry.tool_status,
                Some(ToolCallStatus::Completed | ToolCallStatus::Failed)
            )
        {
            continue;
        }
        let kind = entry.tool.as_ref().and_then(|tool| tool.kind);
        let index = TYPES
            .iter()
            .position(|(candidate, _, _)| Some(*candidate) == kind)
            .unwrap_or(TYPES.len() - 1);
        counts[index] += 1;
    }

    let mut labels: Vec<_> = TYPES
        .iter()
        .zip(counts)
        .filter(|&(_, count)| count > 0)
        .map(|(&(_, singular, plural), count)| count_label(count, singular, plural))
        .collect();
    if !active {
        // The turn is over, but it may have left work running in the background.
        let running = |of_type: fn(&ToolMeta) -> bool| {
            entries
                .iter()
                .filter(|entry| {
                    matches!(entry.tool_status, Some(ToolCallStatus::InProgress))
                        && entry.tool.as_ref().is_some_and(of_type)
                })
                .count()
        };
        for (count, singular, plural) in [
            (
                running(|tool| tool.subagent),
                "subagent running",
                "subagents running",
            ),
            (
                running(|tool| tool.background),
                "command running",
                "commands running",
            ),
        ] {
            if count > 0 {
                labels.push(count_label(count, singular, plural));
            }
        }
    }
    if labels.is_empty() {
        return match (active, has_tools) {
            (true, true) => "Running…",
            (true, false) => "Thinking…",
            (false, true) => "No tools completed",
            (false, false) => "Thought",
        }
        .into();
    }
    labels.join(" · ")
}

fn format_elapsed(elapsed: Duration) -> String {
    let total = elapsed.as_secs();
    let seconds = total % 60;
    let minutes = total / 60;
    if minutes < 60 {
        format!("{minutes}m {seconds:02}s")
    } else {
        format!("{}:{:02}:{seconds:02}", minutes / 60, minutes % 60)
    }
}

impl ActionBlocks {
    pub(super) fn mode(&self) -> DetailsMode {
        self.mode
    }

    pub(super) fn compact(&self) -> bool {
        self.mode != DetailsMode::On
    }

    pub(super) fn animating(&self) -> bool {
        self.compact() && self.active
    }

    pub(super) fn set_mode(&mut self, mode: DetailsMode) -> bool {
        if self.mode == mode {
            return false;
        }
        self.mode = mode;
        for block in &mut self.blocks {
            block.expanded = false;
        }
        true
    }

    pub(super) fn push(&mut self, index: usize, live: bool) -> usize {
        if self.active
            && let Some(block) = self.blocks.last_mut()
        {
            let dirty = if self.mode == DetailsMode::Less && !block.expanded && block.count >= 2 {
                block.tail_start
            } else {
                index
            };
            block.tail_start = block.last;
            block.last = index;
            block.count += 1;
            return dirty;
        }
        self.blocks.push(ActionBlock {
            first: index,
            last: index,
            tail_start: index,
            count: 1,
            expanded: false,
            timing: live.then(|| ActionTiming::Running(Instant::now())),
        });
        self.active = true;
        index
    }

    pub(super) fn finish(&mut self) -> Option<usize> {
        if !std::mem::take(&mut self.active) {
            return None;
        }
        let block = self.blocks.last_mut()?;
        block.expanded = false;
        if let Some(ActionTiming::Running(start)) = block.timing {
            block.timing = Some(ActionTiming::Finished(start.elapsed()));
        }
        (self.mode != DetailsMode::On).then_some(block.first)
    }

    pub(super) fn can_extend(&self, index: usize) -> bool {
        self.active || self.blocks.last().is_none_or(|block| index > block.last)
    }

    pub(super) fn trim(&mut self, from: usize) {
        // Replay boundaries always finish the previous block.
        self.blocks
            .truncate(self.blocks.partition_point(|block| block.first < from));
        self.active = false;
    }

    pub(super) fn discard_prefix(&mut self, from: usize) {
        let first = self.blocks.partition_point(|block| block.first < from);
        self.blocks.drain(..first);
        for block in &mut self.blocks {
            block.first -= from;
            block.last -= from;
            block.tail_start -= from;
        }
    }

    fn block_index(&self, index: usize) -> Option<usize> {
        let candidate = self.blocks.partition_point(|block| block.first <= index);
        candidate
            .checked_sub(1)
            .filter(|&candidate| index <= self.blocks[candidate].last)
    }

    pub(super) fn layout(&self, index: usize) -> (Option<ActionHeading>, ActionRows) {
        if !self.compact() {
            return (None, ActionRows::Full);
        }
        let Some(block_index) = self.block_index(index) else {
            return (None, ActionRows::Full);
        };
        let block = &self.blocks[block_index];
        let active = self.active && block_index + 1 == self.blocks.len();
        let heading = (index == block.first).then_some(ActionHeading {
            count: block.count,
            expanded: block.expanded,
            active,
            timing: block.timing,
            summary_entries: (self.mode == DetailsMode::Off)
                .then_some(block.last - block.first + 1),
        });
        let rows = if block.expanded {
            ActionRows::Full
        } else if self.mode == DetailsMode::Less && active && index >= block.tail_start {
            ActionRows::Preview
        } else {
            ActionRows::Hidden
        };
        (heading, rows)
    }

    pub(super) fn toggle(&mut self, index: usize) {
        if let Some(block_index) = self.block_index(index) {
            let block = &mut self.blocks[block_index];
            block.expanded = !block.expanded;
        }
    }

    pub(super) fn reveal(&mut self, index: usize) -> Option<usize> {
        if self.layout(index).1 != ActionRows::Hidden {
            return None;
        }
        let block_index = self.block_index(index)?;
        let block = &mut self.blocks[block_index];
        block.expanded = true;
        Some(block.first)
    }
}
