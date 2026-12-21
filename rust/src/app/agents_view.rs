use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Margin, Position, Rect};
use ratatui::style::{Style, Stylize};
use ratatui::text::{Line, Span};
use ratatui::widgets::{
    Block, BorderType, Borders, Cell, Clear, List, ListState, Paragraph, Row as TableRow, Table,
    TableState, Wrap,
};
use unicode_width::UnicodeWidthStr;

use super::App;
use super::agents_actions::{
    DeleteDialog, DeleteProgress, RenameDialog, RenameProgress, SessionDialog, WorkspaceInput,
};
use super::picker::{Picker, Row, SessionDetails, Source};
use crate::acp::{ExecutionStatus, ProfileId};
use crate::composer::Composer;
use crate::theme::Palette;

impl App {
    pub(super) fn draw_agents(
        &self,
        frame: &mut Frame,
        area: Rect,
        picker: &Picker,
        palette: &Palette,
    ) -> Option<Position> {
        let Source::Sessions {
            profile,
            dialog,
            notice,
            ..
        } = &picker.source
        else {
            return None;
        };
        let rows = self.picker_rows(picker);
        let selected = rows.get(picker.selected);
        let message = picker.status(rows.is_empty());
        let feedback_text = notice
            .as_deref()
            .unwrap_or(if rows.is_empty() { "" } else { message });
        let area = area.inner(Margin::new(if area.width >= 48 { 2 } else { 1 }, 0));
        let show_full_controls = area.width >= 92;
        // A connection failure can be longer than the view is wide.
        let feedback_line = Paragraph::new(feedback_text)
            .fg(palette.muted)
            .wrap(Wrap { trim: true });
        let feedback_height = if feedback_text.is_empty() {
            0
        } else {
            u16::try_from(feedback_line.line_count(area.width).clamp(1, 3)).unwrap_or(1)
        };
        let [header, filters, content, feedback, footer] = Layout::vertical([
            Constraint::Length(2),
            Constraint::Length(2),
            Constraint::Min(1),
            Constraint::Length(feedback_height),
            Constraint::Length(if area.height < 8 {
                1
            } else if show_full_controls || area.height < 13 {
                2
            } else {
                3
            }),
        ])
        .areas(area);

        let tabs = self.agents_tabs(profile);
        frame.render_widget(
            Paragraph::new(profile_tabs_line(
                picker.title(),
                &tabs,
                profile,
                &self.profile,
                header.width,
                palette,
            ))
            .block(
                Block::new()
                    .borders(Borders::BOTTOM)
                    .border_style(palette.border),
            ),
            header,
        );
        frame.render_widget(
            Paragraph::new(Line::from(vec![
                Span::styled("Search  ", Style::default().fg(palette.muted)),
                Span::raw(picker.query.as_str()),
            ])),
            filters,
        );

        let (list, details) = if content.width >= 92 {
            let [list, details] =
                Layout::horizontal([Constraint::Percentage(62), Constraint::Percentage(38)])
                    .spacing(2)
                    .areas(content);
            (list, details)
        } else if content.height >= 13 && selected.is_some() {
            let [list, details] = Layout::vertical([Constraint::Min(4), Constraint::Length(7)])
                .spacing(1)
                .areas(content);
            (list, details)
        } else {
            (content, Rect::default())
        };
        if rows.is_empty() {
            frame.render_widget(
                Paragraph::new(message)
                    .fg(palette.muted)
                    .wrap(Wrap { trim: true }),
                list,
            );
        } else {
            draw_session_list(frame, list, &rows, picker.selected, palette);
        }
        if !details.is_empty()
            && let Some(row) = selected
        {
            draw_session_details(frame, details, row, palette);
        }
        let (action, color) = if selected
            .and_then(|row| row.session.as_ref())
            .is_some_and(SessionDetails::attached_elsewhere)
        {
            ("Open in another TUI", palette.warning)
        } else if selected.is_some_and(|row| row.active) {
            ("Enter  Return to chat", palette.muted)
        } else if selected.is_some() {
            ("Enter  Open session", palette.muted)
        } else {
            ("", palette.muted)
        };
        frame.render_widget(feedback_line, feedback);
        let controls = match (tabs.len() > 1, show_full_controls) {
            (true, true) => "Esc  Back    ↑/↓  Select    Tab  Profile    Ctrl+R  Refresh",
            (true, false) => "Esc  Back    ↑/↓  Select    Tab  Profile",
            (false, true) => "Esc  Back    ↑/↓  Select    Ctrl+R  Refresh",
            (false, false) => "Esc  Back    ↑/↓  Select",
        };
        let mut footer_text = if footer.height >= 3 {
            vec![
                Line::from(controls).fg(palette.muted),
                Line::from(action).fg(color),
            ]
        } else {
            vec![Line::from(vec![
                Span::styled(controls, Style::default().fg(palette.muted)),
                Span::styled(
                    if action.is_empty() { "" } else { "    " },
                    Style::default(),
                ),
                Span::styled(action, Style::default().fg(color)),
            ])]
        };
        let actions = match (self.features.title, self.features.delete) {
            (true, true) if footer.width >= 66 => {
                "Ctrl+N  New session    F2  Rename session    Delete  Delete session"
            }
            (true, true) => "Ctrl+N New    F2 Rename    Del Delete",
            (true, false) if footer.width >= 44 => "Ctrl+N  New session    F2  Rename session",
            (true, false) => "Ctrl+N New    F2 Rename",
            (false, true) if footer.width >= 44 => "Ctrl+N  New session    Delete  Delete session",
            (false, true) => "Ctrl+N New    Del Delete",
            (false, false) => "Ctrl+N  New session",
        };
        footer_text.insert(0, Line::from(actions).fg(palette.accent));
        frame.render_widget(Paragraph::new(footer_text), footer);
        match dialog.as_deref() {
            Some(SessionDialog::Workspace(input)) => {
                draw_workspace_input(frame, area, input, palette)
            }
            Some(SessionDialog::Rename(dialog)) => draw_rename_dialog(frame, area, dialog, palette),
            Some(SessionDialog::Delete(dialog)) => {
                draw_delete_dialog(frame, area, dialog, palette);
                None
            }
            None => None,
        }
    }
}

/// The title followed by one tab per profile: the shown one highlighted, the chat's marked.
/// When the tabs do not fit, the row scrolls to keep the shown tab visible and arrows mark
/// tabs cut off on either side.
fn profile_tabs_line<'a>(
    title: &'a str,
    tabs: &[ProfileId],
    shown: &ProfileId,
    chat: &ProfileId,
    width: u16,
    palette: &Palette,
) -> Line<'a> {
    let labels: Vec<String> = tabs
        .iter()
        .map(|tab| {
            let marker = if tab == chat { " ●" } else { "" };
            format!(" {}{marker} ", tab_label(tab, tabs))
        })
        .collect();
    // Each tab is preceded by one space.
    let widths: Vec<usize> = labels.iter().map(|label| label.width() + 1).collect();
    let selected = tabs.iter().position(|tab| tab == shown).unwrap_or(0);
    let available = usize::from(width).saturating_sub(title.width() + 2);
    // Two columns are kept for each arrow that may be needed.
    let fits = |first: usize, last: usize| {
        let arrows = 2 * (usize::from(first > 0) + usize::from(last < tabs.len()));
        widths[first..last].iter().sum::<usize>() + arrows <= available
    };
    let mut first = 0;
    while first < selected && !fits(first, selected + 1) {
        first += 1;
    }
    let mut last = selected + 1;
    while last < tabs.len() && fits(first, last + 1) {
        last += 1;
    }
    let mut spans = vec![
        Span::styled(title, Style::default().fg(palette.accent).bold()),
        Span::raw("  "),
    ];
    if first > 0 {
        spans.push(Span::styled(" ‹", Style::default().fg(palette.muted)));
    }
    for (index, label) in labels.into_iter().enumerate().take(last).skip(first) {
        let style = if index == selected {
            Style::default()
                .fg(palette.background)
                .bg(palette.accent)
                .bold()
        } else {
            Style::default().fg(palette.muted)
        };
        spans.push(Span::raw(" "));
        spans.push(Span::styled(label, style));
    }
    if last < tabs.len() {
        spans.push(Span::styled(" ›", Style::default().fg(palette.muted)));
    }
    Line::from(spans)
}

/// A tab's name, qualified by its kind when another tab shares it (a profile named `local`).
fn tab_label(tab: &ProfileId, tabs: &[ProfileId]) -> String {
    let label = tab.label();
    if tabs.iter().filter(|other| other.label() == label).count() < 2 {
        return label.to_owned();
    }
    let kind = match tab {
        ProfileId::Builtin => "built-in",
        ProfileId::Saved(_) => "profile",
        ProfileId::AdHoc(_) => "ad hoc",
    };
    format!("{label} ({kind})")
}

fn draw_workspace_input(
    frame: &mut Frame,
    area: Rect,
    input: &WorkspaceInput,
    palette: &Palette,
) -> Option<Position> {
    let height = 6 + input.suggestions.len().min(6) as u16;
    let body = agents_dialog(frame, area, "New session · Workspace path", height, palette);
    if body.is_empty() {
        return None;
    }
    let [field, suggestions, feedback, footer] = Layout::vertical([
        Constraint::Length(2),
        Constraint::Min(0),
        Constraint::Length(1),
        Constraint::Length(1),
    ])
    .areas(body);
    let cursor = draw_editor_field(frame, field, &input.editor);
    if !input.suggestions.is_empty() {
        let mut state = ListState::default().with_selected(Some(input.selected));
        let list = List::new(input.suggestions.iter().map(String::as_str))
            .highlight_style(Style::default().fg(palette.background).bg(palette.accent));
        frame.render_stateful_widget(list, suggestions, &mut state);
    }
    if let Some(error) = input.error {
        frame.render_widget(Paragraph::new(error).fg(palette.error), feedback);
    }
    let hint = if input.suggestions.is_empty() {
        "Enter  Create    Tab  Complete path    Esc  Cancel"
    } else {
        "↑/↓  Select    Tab/Enter  Insert    Esc  Close suggestions"
    };
    frame.render_widget(Paragraph::new(hint).fg(palette.muted), footer);
    cursor
}

fn draw_rename_dialog(
    frame: &mut Frame,
    area: Rect,
    dialog: &RenameDialog,
    palette: &Palette,
) -> Option<Position> {
    let body = agents_dialog(frame, area, "Rename session", 7, palette);
    if body.is_empty() {
        return None;
    }
    let [workspace, field, feedback, footer] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(2),
        Constraint::Length(1),
        Constraint::Length(1),
    ])
    .areas(body);
    frame.render_widget(
        Paragraph::new(dialog.workspace.as_str()).fg(palette.muted),
        workspace,
    );
    let cursor = draw_editor_field(frame, field, &dialog.editor)
        .filter(|_| !matches!(dialog.progress, RenameProgress::Pending));
    let hint = match &dialog.progress {
        RenameProgress::Edit => "Enter  Rename    Esc  Cancel",
        RenameProgress::Pending => "Renaming session…",
        RenameProgress::Failed(error) => {
            frame.render_widget(Paragraph::new(error.as_str()).fg(palette.error), feedback);
            "Enter  Retry    Esc  Cancel"
        }
    };
    frame.render_widget(Paragraph::new(hint).fg(palette.muted), footer);
    cursor
}

fn draw_editor_field(frame: &mut Frame, field: Rect, editor: &Composer) -> Option<Position> {
    if field.is_empty() {
        return None;
    }
    let (rows, (row, col)) = editor.display(field.width);
    let scroll = row.saturating_sub(field.height - 1);
    let text: Vec<_> = rows
        .into_iter()
        .map(|range| Line::from(&editor.text()[range]))
        .collect();
    frame.render_widget(Paragraph::new(text).scroll((scroll, 0)), field);
    Some(Position::new(field.x + col, field.y + row - scroll))
}

fn draw_delete_dialog(frame: &mut Frame, area: Rect, dialog: &DeleteDialog, palette: &Palette) {
    let body = agents_dialog(frame, area, "Delete session", 9, palette);
    let [details, footer] =
        Layout::vertical([Constraint::Min(0), Constraint::Length(1)]).areas(body);
    let mut lines = vec![
        Line::from(dialog.title.as_str()).bold(),
        Line::from(dialog.workspace.as_str()).fg(palette.muted),
        Line::default(),
    ];
    let hint = match &dialog.progress {
        DeleteProgress::Confirm => {
            lines.push(
                Line::from("This permanently deletes the session and its history.")
                    .fg(palette.warning),
            );
            "Enter  Delete    Esc  Cancel"
        }
        DeleteProgress::Pending => "Deleting session…",
        DeleteProgress::Failed(error) => {
            lines.push(Line::from(error.as_str()).fg(palette.error));
            "Enter  Retry    Esc  Back"
        }
    };
    frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), details);
    frame.render_widget(Paragraph::new(hint).fg(palette.muted), footer);
}

fn agents_dialog(
    frame: &mut Frame,
    area: Rect,
    title: &str,
    height: u16,
    palette: &Palette,
) -> Rect {
    let width = area.width.saturating_sub(2).min(76);
    let height = area.height.min(height);
    let popup = Rect::new(
        area.x + (area.width - width) / 2,
        area.y + (area.height - height) / 2,
        width,
        height,
    );
    let block = Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(palette.accent))
        .style(Style::default().fg(palette.foreground).bg(palette.surface))
        .title(title);
    let body = block.inner(popup);
    frame.render_widget(Clear, popup);
    frame.render_widget(block, popup);
    body
}

fn draw_session_list(
    frame: &mut Frame,
    area: Rect,
    rows: &[Row],
    selected: usize,
    palette: &Palette,
) {
    let state_width = match area.width {
        52.. => 25,
        22.. => 12,
        _ => 0,
    };
    let mut table_rows = Vec::with_capacity(rows.len());
    let mut selected_row = None;
    let mut workspace = None;
    for (index, row) in rows.iter().enumerate() {
        let Some(session) = &row.session else {
            continue;
        };
        let path = session.workspace.as_str();
        if workspace != Some(path) {
            workspace = Some(path);
            let heading = workspace_heading(path, palette);
            table_rows.push(TableRow::new([Cell::from(heading), Cell::default()]));
        }
        if index == selected {
            selected_row = Some(table_rows.len());
        }
        let marker = if row.active { "  Current" } else { "" };
        let state = session.status();
        let owner = session.attached_elsewhere();
        let state_line = if !owner {
            Line::from(state).fg(status_color(session, palette))
        } else if state_width >= 25 {
            Line::from(vec![
                Span::styled(state, Style::default().fg(status_color(session, palette))),
                Span::styled("  Other TUI", Style::default().fg(palette.warning)),
            ])
        } else {
            Line::from("Other TUI").fg(palette.warning)
        };
        table_rows.push(TableRow::new([
            Cell::from(Line::from(vec![
                Span::raw("  "),
                Span::raw(row.label.as_str()),
                Span::styled(marker, Style::default().fg(palette.accent)),
            ])),
            Cell::from(state_line),
        ]));
    }
    let table = Table::new(
        table_rows,
        [Constraint::Min(0), Constraint::Length(state_width)],
    )
    .header(TableRow::new(["Session", "Status"]).fg(palette.muted))
    .column_spacing(1)
    .highlight_symbol("› ")
    .row_highlight_style(Style::default().bg(palette.panel).bold());
    let mut state = TableState::default().with_selected(selected_row);
    frame.render_stateful_widget(table, area, &mut state);
}

fn workspace_heading<'a>(path: &'a str, palette: &Palette) -> Line<'a> {
    let name = Path::new(path)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(path);
    let mut line = Line::from(Span::raw(name).fg(palette.accent).bold());
    if name != path {
        line.push_span(Span::raw("  "));
        line.push_span(Span::raw(path).fg(palette.muted));
    }
    line
}

fn draw_session_details(frame: &mut Frame, area: Rect, row: &Row, palette: &Palette) {
    let Some(session) = &row.session else { return };
    let mut status = Line::from(session.status()).fg(status_color(session, palette));
    if session.attached_elsewhere() {
        status.push_span(Span::styled(
            "  Open in another TUI",
            Style::default().fg(palette.warning),
        ));
    }
    let mut lines = vec![
        Line::from(row.label.as_str()).bold(),
        status,
        Line::default(),
        Line::from("Workspace").fg(palette.muted),
        Line::from(session.workspace.as_str()),
    ];
    if let Some(updated) = &session.updated {
        lines.push(Line::from(vec![
            Span::raw("Updated  ").fg(palette.muted),
            Span::raw(updated),
        ]));
    }
    lines.push(Line::from(vec![
        Span::raw("ID  ").fg(palette.muted),
        Span::raw(row.value.as_str()),
    ]));
    let block = Block::new()
        .borders(Borders::TOP)
        .border_style(palette.border)
        .title(" Session details ")
        .style(Style::default().bg(palette.surface));
    frame.render_widget(
        Paragraph::new(lines).block(block).wrap(Wrap { trim: true }),
        area,
    );
}

fn status_color(session: &SessionDetails, palette: &Palette) -> ratatui::style::Color {
    match session.activity.as_ref().map(|activity| activity.status) {
        Some(ExecutionStatus::Running) => palette.success,
        Some(ExecutionStatus::Waiting) => palette.warning,
        _ => palette.muted,
    }
}
use std::path::Path;
