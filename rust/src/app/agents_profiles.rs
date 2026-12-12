//! The Agents view's profile tabs and the browsing connection behind them.

use super::picker::{BrowseState, Picker, Source};
use super::{App, ConnectionChange, LocalEffect};
use crate::acp::{Browse, BrowseInfo, ProfileId, SessionTarget};
use crate::transcript::Role;

impl App {
    /// The Agents view's profile tabs: `local`, the saved profiles, and the chat's own
    /// connection when it belongs to no saved profile. The web client cannot open other
    /// connections, so it shows only its own.
    pub(super) fn profile_tabs(&self) -> Vec<ProfileId> {
        if cfg!(target_family = "wasm") {
            return vec![self.profile.clone()];
        }
        let mut tabs = vec![ProfileId::Builtin];
        tabs.extend(self.saved_profiles.iter().cloned().map(ProfileId::Saved));
        if !tabs.contains(&self.profile) {
            tabs.push(self.profile.clone());
        }
        tabs
    }

    /// The tab the open Agents view shows, if it is open.
    pub(super) fn shown_profile(&self) -> Option<ProfileId> {
        match &self.picker.as_ref()?.source {
            Source::Sessions { profile, .. } => Some(profile.clone()),
            _ => None,
        }
    }

    /// Whether the open Agents view lists through the chat connection.
    pub(super) fn agents_on_chat_tab(&self) -> bool {
        matches!(
            self.picker.as_ref().map(|picker| &picker.source),
            Some(Source::Sessions { browse: None, .. })
        )
    }

    /// Whether `profile`'s tab lists through the chat connection: the chat's own profile does
    /// while that connection is open or opening. Once it has closed, the tab browses like any
    /// other, so the profile's sessions stay reachable. The web client cannot browse.
    pub(super) fn lists_through_chat(&self, profile: &ProfileId) -> bool {
        cfg!(target_family = "wasm")
            || *profile == self.profile
                && (self.ready
                    || self.preparing_switch
                    || matches!(self.status, "Connecting" | "Reconnecting"))
    }

    /// No session has opened since launch, so there is no chat to show: open the Agents view
    /// on the chat's profile, where another session can be opened or created. The web client
    /// cannot browse, so it reports the failure in the chat.
    pub(super) fn start_failed(&mut self, reason: String) {
        if cfg!(target_family = "wasm") {
            self.transcript.push(Role::Error, reason);
            return;
        }
        match self.shown_profile() {
            // Its tab was waiting on the chat connection; list through a browsing one.
            Some(shown) if shown == self.profile => self.show_profile(shown),
            // Another profile is being browsed; the notice names the one that failed.
            Some(_) => {}
            None => self.show_sessions(),
        }
        let message = format!(
            "Could not open a session on {}: {reason}",
            self.profile.label()
        );
        if let Some(Picker {
            source: Source::Sessions { notice, .. },
            ..
        }) = &mut self.picker
        {
            *notice = Some(message);
        }
    }

    /// The tabs of the open view: the profile tabs, plus the shown one when it has left the
    /// list (removed from the document, or no longer the chat's ad-hoc connection).
    pub(super) fn agents_tabs(&self, shown: &ProfileId) -> Vec<ProfileId> {
        let mut tabs = self.profile_tabs();
        if !tabs.contains(shown) {
            tabs.push(shown.clone());
        }
        tabs
    }

    pub fn profiles_loaded(&mut self, names: Result<Vec<String>, String>) {
        match names {
            Ok(names) => self.saved_profiles = names,
            Err(error) => {
                if let Some(Picker {
                    source: Source::Sessions { notice, .. },
                    ..
                }) = &mut self.picker
                {
                    *notice = Some(error);
                }
            }
        }
    }

    pub(super) fn cycle_profile(&mut self, forward: bool) {
        let Some(Picker {
            source: Source::Sessions { profile, .. },
            ..
        }) = &self.picker
        else {
            return;
        };
        let tabs = self.agents_tabs(profile);
        if tabs.len() < 2 {
            return;
        }
        let index = tabs.iter().position(|tab| tab == profile).unwrap_or(0);
        let next = if forward {
            (index + 1) % tabs.len()
        } else {
            (index + tabs.len() - 1) % tabs.len()
        };
        self.show_profile(tabs[next].clone());
    }

    /// Show `next`'s sessions: through the chat connection, or through a browsing one.
    pub(super) fn show_profile(&mut self, next: ProfileId) {
        // The web client cannot browse; it only ever shows its own connection.
        let next = if cfg!(target_family = "wasm") {
            self.profile.clone()
        } else {
            next
        };
        let browse = (!self.lists_through_chat(&next)).then(|| {
            self.browse_generation = self.browse_generation.wrapping_add(1);
            BrowseState {
                generation: self.browse_generation,
                info: None,
            }
        });
        let Some(Picker {
            source:
                Source::Sessions {
                    items,
                    cursor,
                    profile,
                    browse: current,
                    loading,
                    error,
                    refresh,
                    dialog,
                    notice,
                },
            selected,
            ..
        }) = &mut self.picker
        else {
            return;
        };
        items.clear();
        *cursor = None;
        *loading = false;
        *error = None;
        *refresh = None;
        *dialog = None;
        *notice = None;
        *selected = 0;
        *profile = next.clone();
        // A browse that is no longer shown is closed by `sync_browse`.
        if let Some(state) = &browse {
            self.browsing = Some(state.generation);
            self.local_effects
                .push_back(LocalEffect::Browse(Browse::Open {
                    generation: state.generation,
                    profile: next,
                }));
        }
        *current = browse;
        self.request_sessions(false);
    }

    /// Close the browsing connection once the Agents view no longer shows its tab.
    pub(super) fn sync_browse(&mut self) {
        let Some(generation) = self.browsing else {
            return;
        };
        let shown = matches!(
            &self.picker,
            Some(Picker {
                source: Source::Sessions {
                    browse: Some(state),
                    ..
                },
                ..
            }) if state.generation == generation
        );
        if !shown {
            self.browsing = None;
            self.local_effects
                .push_back(LocalEffect::Browse(Browse::Close));
        }
    }

    fn shown_browse(&mut self, generation: u64) -> Option<&mut BrowseState> {
        match &mut self.picker.as_mut()?.source {
            Source::Sessions {
                browse: Some(state),
                ..
            } if state.generation == generation => Some(state),
            _ => None,
        }
    }

    pub(super) fn browse_ready(&mut self, generation: u64, info: BrowseInfo) {
        if let Some(state) = self.shown_browse(generation) {
            state.info = Some(info);
            self.request_sessions(false);
        }
    }

    pub(super) fn browse_failed(&mut self, generation: u64, message: String) {
        if self.shown_browse(generation).is_none() {
            return;
        }
        if let Some(Picker {
            source:
                Source::Sessions {
                    loading,
                    error,
                    refresh,
                    ..
                },
            ..
        }) = &mut self.picker
        {
            *loading = false;
            *refresh = None;
            *error = Some(message);
        }
    }

    /// Move the chat connection to `profile` and open `target` there.
    pub(super) fn open_profile(&mut self, profile: ProfileId, target: SessionTarget) {
        if let Some(message) = self.profile_switch_blocker() {
            if let Some(Picker {
                source: Source::Sessions { notice, .. },
                ..
            }) = &mut self.picker
            {
                *notice = Some(message.into());
            }
            return;
        }
        self.picker = None;
        let request = self.begin_connection_change(profile.label());
        self.push_local_effect(LocalEffect::OpenProfile {
            request,
            profile,
            target,
        });
    }

    /// Start a connection change, superseding any still being prepared. Preparing it may wait
    /// on the user (a keychain prompt), so the chat keeps working meanwhile.
    pub(super) fn begin_connection_change(&mut self, label: &str) -> u64 {
        self.connection_request = self.connection_request.wrapping_add(1);
        self.pending_connection = Some(self.connection_request);
        self.command_status = Some(format!("Connecting to {label}…"));
        self.connection_request
    }

    /// Whether a prepared connection change may happen now: it must be the latest one asked
    /// for, and the chat must still be free to change connection.
    pub fn connection_resolved(&mut self, request: u64) -> bool {
        if self.pending_connection != Some(request) {
            return false;
        }
        self.pending_connection = None;
        self.command_status = None;
        if let Some(message) = self.profile_switch_blocker() {
            self.transcript.push(
                Role::Warning,
                format!("The connection was not changed: {message}"),
            );
            // Prompts held for the change go to the connection the chat stays on.
            self.flush_queue();
            return false;
        }
        self.switching = Some(ConnectionChange::Applying);
        true
    }

    /// Whether the chat is moving to another connection: prompts queue for it meanwhile.
    pub(super) fn connection_changing(&self) -> bool {
        self.pending_connection.is_some() || self.switching.is_some()
    }

    /// The worker switched connections; the change lasts until the new session is ready.
    pub(super) fn connection_switched(&mut self) {
        if self.switching.is_some() {
            self.switching = Some(ConnectionChange::Connecting);
        }
    }

    /// A session became ready, ending any connection change. The worker falls back to the
    /// current connection when the browser client rejects a target, so readiness during
    /// `Applying` ends the change too.
    pub(super) fn connection_change_ready(&mut self) {
        self.switching = None;
    }

    /// The connection closed. If it was the one a change switched to, prompts held for it are
    /// cleared rather than sent to whichever session is opened next.
    pub(super) fn connection_change_lost(&mut self) {
        if self.switching == Some(ConnectionChange::Connecting) {
            self.switching = None;
            if !self.queue.is_empty() {
                self.queue.clear();
                self.transcript.push(
                    Role::Note,
                    "Cleared queued items: the new connection could not be opened".into(),
                );
            }
        }
    }

    /// `/clear-queue` also gives up a change still being prepared, such as one waiting on an
    /// unanswered keychain prompt.
    pub(super) fn cancel_pending_connection(&mut self) {
        if self.pending_connection.take().is_some() {
            self.command_status = None;
            self.transcript
                .push(Role::Note, "Cancelled the connection change".into());
        }
    }

    /// A connection change could not be prepared; stale failures are dropped.
    #[cfg(not(target_family = "wasm"))]
    pub fn connection_failed(&mut self, request: u64, error: String) {
        if self.pending_connection == Some(request) {
            self.pending_connection = None;
            self.command_status = None;
            self.connection_not_opened(error);
        }
    }

    /// A resolved connection change could not be applied; the chat stays where it is, and
    /// prompts held for the change go to it.
    #[cfg(not(target_family = "wasm"))]
    pub fn connection_not_opened(&mut self, error: String) {
        self.switching = None;
        self.transcript.push(Role::Error, error);
        self.flush_queue();
    }

    pub(super) fn profile_switch_blocker(&self) -> Option<&'static str> {
        if self.forking {
            Some("Wait for the session fork to finish before changing the connection")
        } else if self.turns > 0 || self.remote_busy() {
            Some("Stop the running turn before changing the connection")
        } else {
            self.session_switch_blocker()
        }
    }
}
