use std::ops::Range;

use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Position, Rect};
use ratatui::style::{Style, Stylize};
use ratatui::text::Text;
use ratatui::widgets::{Block, BorderType, Borders, Paragraph};

use crate::composer::Composer;
use crate::theme::Palette;

pub(super) const MARKER_WIDTH: u16 = 2;

/// The box the user writes a message in.
pub(in crate::app) struct PromptBox<'a> {
    pub(in crate::app) marker: &'a str,
    pub(in crate::app) placeholder: &'a str,
    pub(in crate::app) border: ratatui::style::Color,
    pub(in crate::app) framed: bool,
}

impl PromptBox<'_> {
    /// The columns a framed box takes from the text.
    pub(in crate::app) const FRAME_WIDTH: u16 = MARKER_WIDTH + 2;

    /// Draw `draft`, whose rows `style` turns into text, and return where its cursor is.
    pub(in crate::app) fn draw<'t>(
        self,
        frame: &mut Frame,
        area: Rect,
        draft: &'t Composer,
        style: impl FnOnce(Vec<Range<usize>>) -> Text<'t>,
        palette: &Palette,
    ) -> Option<Position> {
        let mut block = Block::default().style(Style::default().bg(palette.surface));
        if self.framed {
            block = block
                .borders(Borders::ALL)
                .border_type(BorderType::Rounded)
                .border_style(Style::default().fg(self.border));
        }
        let input = block.inner(area);
        frame.render_widget(block, area);
        if input.width <= MARKER_WIDTH || input.height == 0 {
            return None;
        }
        let [marker, input] =
            Layout::horizontal([Constraint::Length(MARKER_WIDTH), Constraint::Min(1)]).areas(input);
        frame.render_widget(Paragraph::new(self.marker).fg(self.border).bold(), marker);
        let (rows, (row, column)) = draft.display(input.width);
        let scroll = row.saturating_sub(input.height - 1);
        if draft.text().is_empty() {
            frame.render_widget(Paragraph::new(self.placeholder).fg(palette.muted), input);
        } else {
            frame.render_widget(Paragraph::new(style(rows)).scroll((scroll, 0)), input);
        }
        Some(Position::new(input.x + column, input.y + row - scroll))
    }
}
