use std::collections::HashMap;

use agent_client_protocol::v1::schema::SessionInfo;

use super::{Picker, Row, SessionDetails, Source};
use crate::acp::{Action, ExecutionStatus, SessionPage, session_activity};
use crate::app::App;

impl App {
    pub(in crate::app) fn show_sessions(&mut self) {
        self.picker = Some(Picker {
            source: Source::Sessions {
                items: Vec::new(),
                cursor: None,
                all_workspaces: self.features.managed_sessions,
                loading: false,
                error: None,
                refresh: None,
                dialog: None,
                notice: None,
            },
            query: String::new(),
            selected: 0,
            provider_tab: 0,
        });
        self.request_sessions(false);
    }

    #[cfg(not(target_family = "wasm"))]
    pub fn refresh_agents(&mut self) {
        if self.features.managed_sessions
            && self.ready
            && let Some(Picker {
                source:
                    Source::Sessions {
                        loading: false,
                        error: None,
                        refresh,
                        ..
                    },
                ..
            }) = &mut self.picker
        {
            *refresh = Some(Vec::new());
            self.request_sessions(false);
        }
    }

    pub(in crate::app) fn load_waiting_sessions(&mut self) {
        if matches!(
            self.picker.as_ref().map(|picker| &picker.source),
            Some(Source::Sessions { loading: true, .. })
        ) {
            self.request_sessions(false);
        }
    }

    pub(super) fn request_sessions(&mut self, next: bool) {
        let Some(Picker {
            source:
                Source::Sessions {
                    loading,
                    error,
                    cursor,
                    all_workspaces,
                    ..
                },
            ..
        }) = &mut self.picker
        else {
            return;
        };
        self.session_request = self.session_request.wrapping_add(1);
        if self.ready && !self.preparing_switch {
            *loading = self
                .actions
                .unbounded_send(Action::ListSessions {
                    request_id: self.session_request,
                    cursor: if next { cursor.clone() } else { None },
                    cwd: if *all_workspaces {
                        None
                    } else {
                        self.workspace.as_ref().map(Into::into)
                    },
                })
                .is_ok();
            *error = (!*loading).then(|| "Connect to an agent to list sessions".into());
        } else if self.preparing_switch || matches!(self.status, "Connecting" | "Reconnecting") {
            *loading = true;
            *error = None;
        } else {
            *loading = false;
            *error = Some("Connect to an agent to list sessions".into());
        }
    }

    pub(in crate::app) fn sessions_received(
        &mut self,
        request_id: u64,
        result: Result<SessionPage, String>,
    ) {
        if request_id != self.session_request {
            return;
        }
        let selection = self.picker.as_ref().and_then(|picker| {
            self.picker_rows(picker)
                .get(picker.selected)
                .map(|row| row.value.clone())
        });
        let Some(Picker {
            source:
                Source::Sessions {
                    items,
                    cursor,
                    loading,
                    error,
                    refresh,
                    ..
                },
            ..
        }) = &mut self.picker
        else {
            return;
        };
        *loading = false;
        match result {
            Ok(page) => {
                *cursor = page.cursor.filter(|next| cursor.as_ref() != Some(next));
                if let Some(snapshot) = refresh {
                    snapshot.extend(page.items);
                    if snapshot.len() < items.len() && cursor.is_some() {
                        self.request_sessions(true);
                        return;
                    }
                    *items = std::mem::take(snapshot);
                    *refresh = None;
                    self.restore_agents_selection(selection.as_deref());
                    self.maybe_page_sessions();
                    return;
                }
                for session in page.items {
                    if !items
                        .iter()
                        .any(|item| item.session_id == session.session_id)
                    {
                        items.push(session);
                    }
                }
                self.restore_agents_selection(selection.as_deref());
            }
            Err(message) => {
                *refresh = None;
                *error = Some(message);
            }
        }
        self.maybe_page_sessions();
    }

    fn restore_agents_selection(&mut self, selection: Option<&str>) {
        let Some(picker) = &self.picker else {
            return;
        };
        let rows = self.picker_rows(picker);
        let selected = rows
            .iter()
            .position(|row| Some(row.value.as_str()) == selection)
            .unwrap_or_else(|| picker.selected.min(rows.len().saturating_sub(1)));
        if let Some(picker) = &mut self.picker {
            picker.selected = selected;
        }
    }

    pub(in crate::app) fn remove_agent_session(&mut self, id: &str) {
        let Some(Picker {
            source: Source::Sessions { items, refresh, .. },
            ..
        }) = &mut self.picker
        else {
            return;
        };
        items.retain(|item| item.session_id.0.as_ref() != id);
        *refresh = Some(Vec::new());
        self.restore_agents_selection(None);
        self.request_sessions(false);
    }

    pub(in crate::app) fn update_agent_session_title(&mut self, id: &str, title: String) {
        let selection = self.picker.as_ref().and_then(|picker| {
            self.picker_rows(picker)
                .get(picker.selected)
                .map(|row| row.value.clone())
        });
        let Some(Picker {
            source: Source::Sessions { items, refresh, .. },
            ..
        }) = &mut self.picker
        else {
            return;
        };
        for item in items.iter_mut() {
            if item.session_id.0.as_ref() == id {
                item.title = Some(title.clone());
            }
        }
        if let Some(snapshot) = refresh.as_mut() {
            for item in snapshot.iter_mut() {
                if item.session_id.0.as_ref() == id {
                    item.title = Some(title.clone());
                }
            }
        }
        self.restore_agents_selection(selection.as_deref());
    }

    pub(in crate::app) fn maybe_page_sessions(&mut self) {
        let Some(picker) = self.picker.as_ref() else {
            return;
        };
        if let Source::Sessions {
            cursor: Some(_),
            loading: false,
            error: None,
            ..
        } = &picker.source
            && (self.picker_rows(picker).len() <= picker.selected + 3)
        {
            self.request_sessions(true);
        }
    }

    pub(super) fn session_picker_rows(&self, items: &[SessionInfo]) -> Vec<Row> {
        workspace_sessions(items)
            .into_iter()
            .map(|item| {
                let value = item.session_id.to_string();
                let active = self.session.as_deref() == Some(&value);
                let session = SessionDetails {
                    workspace: item.cwd.display().to_string(),
                    activity: self
                        .features
                        .managed_sessions
                        .then(|| session_activity(item))
                        .flatten(),
                    updated: item
                        .updated_at
                        .as_ref()
                        .map(|timestamp| timestamp.replace('T', " ")),
                };
                let owner = if session.attached_elsewhere() {
                    "Open in another TUI"
                } else {
                    ""
                };
                let detail = format!(
                    "{} {} {} {owner}",
                    session.workspace,
                    session.status(),
                    session.updated.as_deref().unwrap_or("")
                );
                Row {
                    active,
                    value,
                    label: item
                        .title
                        .clone()
                        .filter(|title| !title.is_empty())
                        .unwrap_or_else(|| {
                            item.cwd.file_name().map_or_else(
                                || "Untitled session".into(),
                                |directory| format!("Untitled · {}", directory.to_string_lossy()),
                            )
                        }),
                    detail,
                    session: Some(session),
                }
            })
            .collect()
    }
}

impl SessionDetails {
    pub fn status(&self) -> &'static str {
        match self.activity.as_ref().map(|activity| activity.status) {
            Some(ExecutionStatus::Running) => "Running",
            Some(ExecutionStatus::Waiting) => "Needs input",
            Some(ExecutionStatus::Idle) => "Idle",
            None => "Saved",
        }
    }

    pub fn attached_elsewhere(&self) -> bool {
        self.activity
            .as_ref()
            .is_some_and(|activity| activity.attached_elsewhere)
    }
}

fn workspace_sessions(items: &[SessionInfo]) -> Vec<&SessionInfo> {
    // Session pages arrive newest first. A workspace takes the position of its newest session.
    let mut workspace_positions = HashMap::new();
    let mut sessions: Vec<_> = items
        .iter()
        .enumerate()
        .map(|(index, item)| (*workspace_positions.entry(&item.cwd).or_insert(index), item))
        .collect();
    sessions.sort_by_key(|&(position, _)| position);
    sessions.into_iter().map(|(_, item)| item).collect()
}
