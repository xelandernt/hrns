use std::fmt::Write as _;
use std::num::NonZeroU16;
use std::ops::Range;
use std::sync::Arc;

use ratatui::Frame;
use ratatui::buffer::CellDiffOption;
use ratatui::layout::{Position, Rect};
use ratatui::style::{Modifier, Style};
use unicode_width::UnicodeWidthStr;

use super::{App, CopyTarget, LocalEffect};
use crate::transcript::{CopyRow, VisibleTranscript};

#[derive(Default)]
pub(super) struct TranscriptPointer {
    area: Rect,
    session: Option<String>,
    top: usize,
    links: Vec<Link>,
    rows: Vec<CopyRow>,
    press: Option<Position>,
    selection: Option<(Position, Position)>,
    text: String,
}

struct Link {
    id: (usize, usize, usize),
    y: u16,
    columns: Range<usize>,
    url: Arc<str>,
}

impl TranscriptPointer {
    pub(super) fn clear(&mut self) {
        self.press = None;
        self.selection = None;
        self.text.clear();
    }

    pub(super) fn set_view(
        &mut self,
        mut area: Rect,
        session: Option<&str>,
        transcript: &VisibleTranscript<'_>,
    ) {
        area.height = area.height.min(transcript.lines.len() as u16);
        if self.area != area || self.top != transcript.top || self.session.as_deref() != session {
            self.clear();
            self.area = area;
            self.top = transcript.top;
            if self.session.as_deref() != session {
                self.session = session.map(str::to_owned);
            }
        }
        self.links.clear();
        self.rows.clone_from(&transcript.copy_rows);
        let x = usize::from(area.x);
        self.links.extend(
            transcript
                .links
                .iter()
                .filter(|link| link.row < area.height)
                .map(|link| Link {
                    id: link.id,
                    y: area.y + link.row,
                    columns: x + link.columns.start
                        ..(x + link.columns.end).min(usize::from(area.right())),
                    url: link.url.clone(),
                }),
        );
    }

    pub(super) fn paint(&mut self, frame: &mut Frame) {
        self.text.clear();
        let Some((start, end)) = self.selection else {
            return;
        };
        let buffer = frame.buffer_mut();
        for y in start.y..=end.y {
            let row = self.rows[usize::from(y - self.area.y)];
            let from = if y == start.y {
                start.x
            } else if row.continues {
                self.area.x.saturating_add(row.prefix)
            } else {
                self.text.push('\n');
                self.area.x
            };
            let row_end = self.area.x + row.width.min(self.area.width);
            let to = if y == end.y {
                (end.x + 1).min(row_end)
            } else {
                row_end
            };
            let mut x = self.area.x;
            while x < to {
                let cell = &mut buffer[(x, y)];
                let symbol = cell.symbol();
                let next = x.saturating_add(symbol.width().max(1) as u16);
                if next > from {
                    self.text.push_str(symbol);
                    for column in x..next.min(self.area.right()) {
                        buffer[(column, y)]
                            .set_style(Style::new().add_modifier(Modifier::REVERSED));
                    }
                }
                x = next;
            }
        }
    }

    fn extend(&mut self, position: Position) -> bool {
        let Some(start) = self.press else {
            return false;
        };
        let end = Position::new(
            position.x.clamp(self.area.left(), self.area.right() - 1),
            position.y.clamp(self.area.top(), self.area.bottom() - 1),
        );
        let selection = if (end.y, end.x) < (start.y, start.x) {
            (end, start)
        } else {
            (start, end)
        };
        if start != position || self.selection.is_some() {
            self.selection = Some(selection);
        }
        true
    }
}

impl App {
    /// Attach OSC 8 metadata after rendering and selection have read the plain cells.
    pub fn annotate_transcript_links(&self, frame: &mut Frame) {
        let buffer = frame.buffer_mut();
        let mut symbol = String::new();
        for link in &self.transcript_pointer.links {
            let (entry, line, span) = link.id;
            symbol.clear();
            let _ = write!(
                symbol,
                "\x1b]8;id=hrns-{entry}-{line}-{span};{}\x1b\\",
                link.url
            );
            let prefix_len = symbol.len();
            let mut column = link.columns.start;
            while column < link.columns.end {
                let run_start = column;
                let style = buffer[(column as u16, link.y)].style();
                symbol.truncate(prefix_len);

                while column < link.columns.end {
                    let cell = &buffer[(column as u16, link.y)];
                    let text = cell.symbol();
                    let width = text.width().max(1);
                    if cell.style() != style || column + width > link.columns.end {
                        break;
                    }
                    symbol.push_str(text);
                    column += width;
                }

                let Some(width) = NonZeroU16::new((column - run_start) as u16) else {
                    break;
                };
                symbol.push_str("\x1b]8;;\x1b\\");
                buffer[(run_start as u16, link.y)]
                    .set_symbol(&symbol)
                    .set_diff_option(CellDiffOption::ForcedWidth(width));

                // A style run is written as one diff cell. If it later shrinks, its former
                // continuation cells compare unequal to plain cells and lose their old links.
                for covered in run_start + 1..column {
                    buffer[(covered as u16, link.y)].set_diff_option(CellDiffOption::Skip);
                }
            }
        }
    }

    pub fn native_pointer_down(&mut self, position: Position) -> bool {
        let pointer = &mut self.transcript_pointer;
        let cleared = pointer.selection.is_some();
        pointer.clear();
        if pointer.area.contains(position)
            && !self
                .plan_panel
                .resize_area
                .is_some_and(|area| area.contains(position))
        {
            pointer.press = Some(position);
            return true;
        }
        self.pointer_down(position) || cleared
    }

    pub fn native_pointer_drag(&mut self, position: Position) -> bool {
        self.transcript_pointer.extend(position) || self.pointer_drag(position)
    }

    pub fn native_pointer_up(&mut self, position: Position) -> bool {
        let pointer = &mut self.transcript_pointer;
        pointer.extend(position);
        if pointer.press.take().is_none() {
            return self.pointer_up(position);
        }
        if pointer.selection.is_some() {
            return true;
        }
        if let Some(link) = pointer
            .links
            .iter()
            .find(|link| link.y == position.y && link.columns.contains(&usize::from(position.x)))
        {
            let url = link.url.to_string();
            self.push_local_effect(LocalEffect::OpenUrl(url));
            return true;
        }
        self.pointer_down(position) | self.pointer_up(position)
    }

    pub fn show_quit_hint(&mut self, show: bool) -> bool {
        const HINT: &str = "Press Ctrl+C again to quit";
        if show {
            self.command_status = Some(HINT.into());
            true
        } else if self.command_status.as_deref() == Some(HINT) {
            self.command_status = None;
            true
        } else {
            false
        }
    }

    pub fn copy_transcript_selection(&mut self) -> bool {
        if self.transcript_pointer.text.trim().is_empty() {
            return false;
        }
        self.push_local_effect(LocalEffect::Copy {
            text: self.transcript_pointer.text.clone(),
            target: CopyTarget::Command,
        });
        true
    }
}
