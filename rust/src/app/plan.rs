use std::collections::HashMap;

use crate::acp::{PlanContent, PlanUpdateEvent};

#[derive(Default, Debug)]
pub(super) struct PlanState {
    plans: HashMap<String, (u64, PlanContent)>,
    next_seq: u64,
}

impl PlanState {
    pub(super) fn apply(&mut self, event: PlanUpdateEvent) -> bool {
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
