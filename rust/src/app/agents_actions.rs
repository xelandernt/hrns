use std::path::{Path, PathBuf};

use agent_client_protocol::v1::schema::SessionInfo;

use super::{
    App, Key,
    picker::{BrowseState, Picker, Source},
    session_workspace_path,
};
use crate::acp::SessionTarget;
use crate::composer::Composer;

const OTHER_PROFILE: &str = "Open a session on this profile to rename or delete its sessions";

pub(super) enum SessionDialog {
    Workspace(WorkspaceInput),
    Rename(RenameDialog),
    Delete(DeleteDialog),
}

pub(super) struct RenameDialog {
    id: String,
    pub workspace: String,
    pub editor: Composer,
    pub progress: RenameProgress,
}

pub(super) enum RenameProgress {
    Edit,
    Pending,
    Failed(String),
}

impl RenameDialog {
    fn new(id: String, current_title: Option<&str>, workspace: String) -> Self {
        let mut editor = Composer::default();
        if let Some(title) = current_title {
            editor.set_text(title);
        }
        Self {
            id,
            workspace,
            editor,
            progress: RenameProgress::Edit,
        }
    }

    fn edit_key(&mut self, key: Key) {
        match key {
            Key::Left => self.editor.left(),
            Key::Right => self.editor.right(),
            Key::Home => self.editor.home(),
            Key::End => self.editor.end(),
            Key::Text(ch) if !ch.is_control() => {
                self.editor.insert(ch.encode_utf8(&mut [0; 4]));
                self.progress = RenameProgress::Edit;
            }
            Key::Backspace => {
                self.editor.backspace();
                self.progress = RenameProgress::Edit;
            }
            Key::Delete => {
                self.editor.delete();
                self.progress = RenameProgress::Edit;
            }
            _ => {}
        }
    }
}

pub(super) struct DeleteDialog {
    id: String,
    pub title: String,
    pub workspace: String,
    pub progress: DeleteProgress,
}

pub(super) enum DeleteProgress {
    Confirm,
    Pending,
    Failed(String),
}

pub(super) struct WorkspaceInput {
    pub editor: Composer,
    pub suggestions: Vec<String>,
    pub selected: usize,
    pub error: Option<&'static str>,
    /// The workspace relative paths resolve against.
    base: PathBuf,
    /// Whether the path names a directory on another machine.
    remote: bool,
}

impl WorkspaceInput {
    fn new(base: PathBuf, remote: bool) -> Self {
        let mut editor = Composer::default();
        editor.set_text(&base.to_string_lossy());
        Self {
            editor,
            suggestions: Vec::new(),
            selected: 0,
            error: None,
            base,
            remote,
        }
    }

    fn complete(&mut self, items: &[SessionInfo], browse: bool) {
        let workspace = self.base.as_path();
        let path = self.editor.text();
        self.suggestions = if self.remote {
            let query = path.to_lowercase();
            let paths =
                std::iter::once(workspace).chain(items.iter().map(|item| item.cwd.as_path()));
            if !browse && paths.clone().any(|candidate| candidate == Path::new(path)) {
                Vec::new()
            } else {
                let mut paths: Vec<_> = paths
                    .filter_map(Path::to_str)
                    .filter(|candidate| *candidate != path)
                    .filter_map(|candidate| {
                        let rank = super::path_match_rank(&candidate.to_lowercase(), &query)?;
                        Some((rank, candidate.len(), candidate))
                    })
                    .collect();
                paths.sort_unstable();
                paths.dedup();
                paths
                    .into_iter()
                    .take(50)
                    .map(|(_, _, path)| path.to_owned())
                    .collect()
            }
        } else {
            local_directories(workspace, path, browse)
        };
        self.selected = 0;
        self.error = None;
    }

    fn key(&mut self, key: Key, items: &[SessionInfo]) {
        match key {
            Key::HistoryUp => self.selected = self.selected.saturating_sub(1),
            Key::HistoryDown => {
                self.selected = (self.selected + 1).min(self.suggestions.len().saturating_sub(1))
            }
            Key::Tab | Key::Enter if !self.suggestions.is_empty() => {
                self.editor.set_text(&self.suggestions[self.selected]);
                self.suggestions.clear();
                self.selected = 0;
            }
            Key::Tab => self.complete(items, true),
            Key::Escape => {
                self.suggestions.clear();
                self.selected = 0;
            }
            Key::Left => self.editor.left(),
            Key::Right => self.editor.right(),
            Key::Home => self.editor.home(),
            Key::End => self.editor.end(),
            Key::Text(ch) if !ch.is_control() => {
                self.editor.insert(ch.encode_utf8(&mut [0; 4]));
                self.complete(items, false);
            }
            Key::Backspace | Key::Delete => {
                if matches!(key, Key::Backspace) {
                    self.editor.backspace();
                } else {
                    self.editor.delete();
                }
                self.complete(items, false);
            }
            _ => {}
        }
    }
}

impl App {
    pub(super) fn agents_action_key(&mut self, key: Key) -> bool {
        let chat_blocker = self.agents_new_blocker();
        let profile_blocker = self.profile_switch_blocker();
        let chat_managed = self.features.managed_sessions;
        let chat_workspace = self.workspace.clone();
        let chat_remote = self.remote;
        let Some(Picker {
            source:
                Source::Sessions {
                    profile,
                    browse,
                    dialog,
                    notice,
                    items,
                    ..
                },
            ..
        }) = &mut self.picker
        else {
            return false;
        };
        if matches!(dialog.as_deref(), Some(SessionDialog::Delete(_))) {
            self.agents_delete_key(key);
            return true;
        }
        if matches!(dialog.as_deref(), Some(SessionDialog::Rename(_))) {
            self.agents_rename_key(key);
            return true;
        }
        if let Some(SessionDialog::Workspace(input)) = dialog.as_deref_mut() {
            if matches!(key, Key::Agents)
                || matches!(key, Key::Escape) && input.suggestions.is_empty()
            {
                *dialog = None;
            } else if matches!(key, Key::Enter) && input.suggestions.is_empty() {
                let path = input.editor.text();
                let blocker = if browse.is_some() {
                    profile_blocker
                } else {
                    chat_blocker
                };
                input.error =
                    blocker.or_else(|| workspace_path_error(&input.base, path, input.remote));
                if input.error.is_none() {
                    let target = SessionTarget {
                        cwd: Some(session_workspace_path(&input.base, path, input.remote)),
                        session: None,
                    };
                    if browse.is_some() {
                        let profile = profile.clone();
                        self.open_profile(profile, target);
                    } else {
                        self.picker = None;
                        self.switch_session(target);
                    }
                }
            } else {
                input.key(key, items);
            }
            return true;
        }
        match key {
            Key::Delete if browse.is_some() => {
                *notice = Some(OTHER_PROFILE.into());
                return true;
            }
            Key::RenameSession if browse.is_some() => {
                *notice = Some(OTHER_PROFILE.into());
                return true;
            }
            Key::Delete => {
                self.begin_agents_delete();
                return true;
            }
            Key::RenameSession => {
                self.begin_agents_rename();
                return true;
            }
            Key::NewSession => *notice = None,
            _ => return false,
        }
        match browse {
            Some(BrowseState { info: None, .. }) => {
                *notice = Some("Wait for the profile to connect".into());
            }
            Some(BrowseState {
                info: Some(info), ..
            }) => {
                if let Some(message) = profile_blocker {
                    *notice = Some(message.into());
                } else if info.managed_sessions {
                    *dialog = Some(Box::new(SessionDialog::Workspace(WorkspaceInput::new(
                        info.workspace.clone(),
                        info.remote,
                    ))));
                } else {
                    let profile = profile.clone();
                    let cwd = info.workspace.clone();
                    self.open_profile(
                        profile,
                        SessionTarget {
                            cwd: Some(cwd),
                            session: None,
                        },
                    );
                }
            }
            None => {
                if let Some(message) = chat_blocker {
                    *notice = Some(message.into());
                } else if chat_managed {
                    if let Some(workspace) = chat_workspace {
                        *dialog = Some(Box::new(SessionDialog::Workspace(WorkspaceInput::new(
                            workspace,
                            chat_remote,
                        ))));
                    }
                } else {
                    self.picker = None;
                    self.new_session();
                }
            }
        }
        true
    }

    pub(super) fn agents_paste(&mut self, text: &str) {
        if let Some(Picker {
            source:
                Source::Sessions {
                    dialog: Some(dialog),
                    items,
                    ..
                },
            ..
        }) = &mut self.picker
        {
            match dialog.as_mut() {
                SessionDialog::Workspace(input) => {
                    let text: String = text.chars().filter(|ch| !ch.is_control()).collect();
                    input.editor.insert(&text);
                    input.complete(items, false);
                }
                SessionDialog::Rename(dialog)
                    if !matches!(dialog.progress, RenameProgress::Pending) =>
                {
                    let text: String = text.chars().filter(|ch| !ch.is_control()).collect();
                    dialog.editor.insert(&text);
                    dialog.progress = RenameProgress::Edit;
                }
                SessionDialog::Rename(_) | SessionDialog::Delete(_) => {}
            }
        } else {
            self.paste_into_picker(text);
        }
    }

    fn agents_new_blocker(&self) -> Option<&'static str> {
        if !self.ready || self.workspace.is_none() {
            Some("Connect to an agent to create a session")
        } else {
            self.session_switch_blocker()
        }
    }

    fn agents_dialog(&mut self) -> Option<&mut Option<Box<SessionDialog>>> {
        match &mut self.picker.as_mut()?.source {
            Source::Sessions { dialog, .. } => Some(dialog),
            _ => None,
        }
    }

    fn agents_delete_dialog(&mut self) -> Option<&mut DeleteDialog> {
        match self.agents_dialog()?.as_deref_mut()? {
            SessionDialog::Delete(dialog) => Some(dialog),
            SessionDialog::Workspace(_) | SessionDialog::Rename(_) => None,
        }
    }

    fn agents_rename_dialog(&mut self) -> Option<&mut RenameDialog> {
        match self.agents_dialog()?.as_deref_mut()? {
            SessionDialog::Rename(dialog) => Some(dialog),
            SessionDialog::Workspace(_) | SessionDialog::Delete(_) => None,
        }
    }

    fn begin_agents_rename(&mut self) {
        let Some(picker) = &self.picker else { return };
        let rows = self.picker_rows(picker);
        let Some((row, session)) = rows
            .get(picker.selected)
            .and_then(|row| Some((row, row.session.as_ref()?)))
        else {
            return;
        };
        if let Some(message) = self.session_rename_blocker() {
            if let Some(Picker {
                source: Source::Sessions { notice, .. },
                ..
            }) = &mut self.picker
            {
                *notice = Some(message.into());
            }
            return;
        }
        let current_title = match &picker.source {
            Source::Sessions { items, .. } => items
                .iter()
                .find(|item| item.session_id.0.as_ref() == row.value)
                .and_then(|item| item.title.clone())
                .filter(|title| !title.is_empty()),
            _ => None,
        };
        let id = row.value.clone();
        let workspace = session.workspace.clone();
        if let Some(dialog) = self.agents_dialog() {
            *dialog = Some(Box::new(SessionDialog::Rename(RenameDialog::new(
                id,
                current_title.as_deref(),
                workspace,
            ))));
        }
    }

    fn agents_rename_key(&mut self, key: Key) {
        let Some(dialog) = self.agents_rename_dialog() else {
            return;
        };
        if matches!(dialog.progress, RenameProgress::Pending) {
            return;
        }
        match key {
            Key::Escape | Key::Agents => {
                if let Some(dialog) = self.agents_dialog() {
                    *dialog = None;
                }
            }
            Key::Enter => {
                let id = dialog.id.clone();
                let title = dialog.editor.text().trim().to_owned();
                if title.is_empty() {
                    dialog.progress = RenameProgress::Failed("Enter a session title".into());
                    return;
                }
                let result = self.request_session_title(&id, &title);
                if let Some(dialog) = self.agents_rename_dialog() {
                    dialog.progress = match result {
                        Ok(()) => RenameProgress::Pending,
                        Err(error) => RenameProgress::Failed(error.into()),
                    };
                }
            }
            other => dialog.edit_key(other),
        }
    }

    pub(super) fn agents_rename_failed(&mut self, id: &str, error: &str) -> bool {
        if let Some(dialog) = self.agents_rename_dialog()
            && dialog.id == id
            && matches!(dialog.progress, RenameProgress::Pending)
        {
            dialog.progress = RenameProgress::Failed(error.into());
            return true;
        }
        false
    }

    pub(super) fn agents_rename_interrupted(&mut self) {
        if let Some(dialog) = self.agents_rename_dialog()
            && matches!(dialog.progress, RenameProgress::Pending)
        {
            dialog.progress =
                RenameProgress::Failed("Disconnected before rename was confirmed".into());
        }
    }

    pub(super) fn agents_rename_completed(&mut self, id: &str, title: String) {
        if self
            .agents_rename_dialog()
            .is_some_and(|dialog| dialog.id == id)
            && let Some(dialog) = self.agents_dialog()
        {
            *dialog = None;
        }
        self.update_agent_session_title(id, title);
    }

    fn begin_agents_delete(&mut self) {
        let Some(picker) = &self.picker else { return };
        let rows = self.picker_rows(picker);
        let Some((row, session)) = rows
            .get(picker.selected)
            .and_then(|row| Some((row, row.session.as_ref()?)))
        else {
            return;
        };
        let blocker = self.session_delete_blocker(&row.value).or_else(|| {
            session
                .attached_elsewhere()
                .then_some("The session is open in another TUI")
        });
        if let Some(message) = blocker {
            if let Some(Picker {
                source: Source::Sessions { notice, .. },
                ..
            }) = &mut self.picker
            {
                *notice = Some(message.into());
            }
        } else if let Some(dialog) = self.agents_dialog() {
            *dialog = Some(Box::new(SessionDialog::Delete(DeleteDialog {
                id: row.value.clone(),
                title: row.label.clone(),
                workspace: session.workspace.clone(),
                progress: DeleteProgress::Confirm,
            })));
        }
    }

    fn agents_delete_key(&mut self, key: Key) {
        let Some(dialog) = self.agents_delete_dialog() else {
            return;
        };
        if matches!(dialog.progress, DeleteProgress::Pending) {
            return;
        }
        match key {
            Key::Escape | Key::Agents => {
                if let Some(dialog) = self.agents_dialog() {
                    *dialog = None;
                }
            }
            Key::Enter => {
                let id = dialog.id.clone();
                let result = self.request_session_delete(&id);
                if let Some(dialog) = self.agents_delete_dialog() {
                    dialog.progress = match result {
                        Ok(()) => DeleteProgress::Pending,
                        Err(error) => DeleteProgress::Failed(error.into()),
                    };
                }
            }
            _ => {}
        }
    }

    pub(super) fn agents_delete_failed(&mut self, id: &str, error: &str) -> bool {
        if let Some(dialog) = self.agents_delete_dialog()
            && dialog.id == id
            && matches!(dialog.progress, DeleteProgress::Pending)
        {
            dialog.progress = DeleteProgress::Failed(error.into());
            return true;
        }
        false
    }

    pub(super) fn agents_delete_interrupted(&mut self) {
        if let Some(dialog) = self.agents_delete_dialog()
            && matches!(dialog.progress, DeleteProgress::Pending)
        {
            dialog.progress =
                DeleteProgress::Failed("Disconnected before deletion was confirmed".into());
        }
    }

    pub(super) fn agents_delete_completed(&mut self, id: &str, active: bool) {
        if self
            .agents_delete_dialog()
            .is_some_and(|dialog| dialog.id == id)
        {
            if active {
                self.picker = None;
            } else if let Some(dialog) = self.agents_dialog() {
                *dialog = None;
            }
        }
        self.remove_agent_session(id);
    }
}

fn workspace_path_error(workspace: &Path, path: &str, remote: bool) -> Option<&'static str> {
    if path.is_empty() {
        return Some("Enter a workspace path");
    }
    #[cfg(not(target_family = "wasm"))]
    if !remote && !workspace.join(path).is_dir() {
        return Some("Workspace directory does not exist");
    }
    #[cfg(target_family = "wasm")]
    let _ = (workspace, remote);
    None
}

#[cfg(not(target_family = "wasm"))]
fn local_directories(workspace: &Path, path: &str, browse: bool) -> Vec<String> {
    let exact = workspace.join(path).is_dir();
    if exact && !browse && !path.is_empty() && !path.ends_with(std::path::is_separator) {
        return Vec::new();
    }
    let (parent, query) = if exact && browse {
        (path, "")
    } else {
        let split = path
            .rfind(std::path::is_separator)
            .map_or(0, |index| index + 1);
        path.split_at(split)
    };
    let query = query.to_lowercase();
    let mut paths: Vec<_> = std::fs::read_dir(workspace.join(parent))
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let name = entry.file_name().into_string().ok()?;
            if name.chars().any(char::is_control)
                || (name.starts_with('.') && !query.starts_with('.'))
            {
                return None;
            }
            let rank = super::path_match_rank(&name.to_lowercase(), &query)?;
            entry.path().is_dir().then_some((rank, name.len(), name))
        })
        .collect();
    if paths.len() > 50 {
        paths.select_nth_unstable(50);
        paths.truncate(50);
    }
    paths.sort_unstable();
    paths
        .into_iter()
        .filter_map(|(_, _, name)| {
            Path::new(parent)
                .join(name)
                .into_os_string()
                .into_string()
                .ok()
        })
        .collect()
}

#[cfg(target_family = "wasm")]
fn local_directories(_: &Path, _: &str, _: bool) -> Vec<String> {
    Vec::new()
}
