use std::collections::HashMap;

use ratatui::layout::Rect;
use ratatui::text::Line;

use super::ScrollBar;
use crate::acp::{PlanContent, PlanUpdateEvent};

#[derive(Default, Debug)]
pub(super) struct PlanState {
    plans: HashMap<String, (u64, PlanContent)>,
    next_seq: u64,
    revision: u64,
}

impl PlanState {
    pub(super) fn apply(&mut self, event: PlanUpdateEvent) -> bool {
        self.revision = self.revision.wrapping_add(1);
        match event {
            PlanUpdateEvent::Upsert { id, content } => {
                let non_empty = !content.is_empty();
                self.next_seq = self.next_seq.saturating_add(1);
                self.plans.insert(id, (self.next_seq, content));
                non_empty
            }
            PlanUpdateEvent::Removed(id) => {
                self.plans.remove(&id);
                false
            }
        }
    }

    pub(super) fn clear(&mut self) {
        self.plans.clear();
        self.next_seq = 0;
        self.revision = self.revision.wrapping_add(1);
    }

    pub(super) fn revision(&self) -> u64 {
        self.revision
    }

    pub(super) fn active(&self) -> Option<(&str, &PlanContent)> {
        self.plans
            .iter()
            .filter(|(_, (_, content))| !content.is_empty())
            .max_by_key(|(_, (seq, _))| *seq)
            .map(|(id, (_, content))| (id.as_str(), content))
    }

    pub(super) fn is_empty(&self) -> bool {
        self.active().is_none()
    }

    pub(super) fn non_empty_count(&self) -> usize {
        self.plans
            .values()
            .filter(|(_, content)| !content.is_empty())
            .count()
    }
}

#[derive(Debug)]
pub(super) struct PlanRenderCache {
    pub(super) revision: u64,
    pub(super) width: u16,
    pub(super) height: u16,
    pub(super) is_light: bool,
    pub(super) needs_bar: bool,
    pub(super) summary: String,
    pub(super) rows: Vec<Line<'static>>,
    pub(super) active_span: Option<(usize, usize)>,
}

#[derive(Debug)]
pub(super) struct PlanPanel {
    pub(super) open: bool,
    pub(super) auto_opened: bool,
    pub(super) focused: bool,
    pub(super) following: bool,
    pub(super) scroll: usize,
    pub(super) max_scroll: usize,
    pub(super) area: Rect,
    pub(super) resize_area: Option<Rect>,
    pub(super) resize_hover: bool,
    pub(super) frame_width: u16,
    pub(super) scroll_bar: Option<ScrollBar>,
    pub(super) bar_hover: bool,
    pub(super) cache: Option<PlanRenderCache>,
}

impl Default for PlanPanel {
    fn default() -> Self {
        Self {
            open: false,
            auto_opened: false,
            focused: false,
            following: true,
            scroll: 0,
            max_scroll: 0,
            area: Rect::default(),
            resize_area: None,
            resize_hover: false,
            frame_width: 0,
            scroll_bar: None,
            bar_hover: false,
            cache: None,
        }
    }
}

impl PlanPanel {
    pub(super) fn reset(&mut self) {
        *self = Self::default();
    }

    pub(super) fn close(&mut self) {
        self.open = false;
        self.focused = false;
        self.clear_geometry();
    }

    pub(super) fn clear_geometry(&mut self) {
        self.area = Rect::default();
        self.resize_area = None;
        self.resize_hover = false;
        self.frame_width = 0;
        self.scroll_bar = None;
        self.bar_hover = false;
    }

    pub(super) fn scroll_by(&mut self, rows: i32) -> bool {
        if self.max_scroll == 0 {
            return false;
        }
        self.following = false;
        self.scroll = self
            .scroll
            .saturating_add_signed(rows as isize)
            .min(self.max_scroll);
        true
    }

    pub(super) fn scroll_to(&mut self, top: usize) {
        self.following = false;
        self.scroll = top.min(self.max_scroll);
    }
}
