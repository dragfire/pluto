use pluto_engine::tools::{PlanReport, PlanStatus};

pub(crate) const MAX_TASK_ROWS: usize = 8;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TaskListState {
    report: PlanReport,
    cemented: bool,
}

impl TaskListState {
    pub(crate) fn new(report: PlanReport) -> Self {
        Self {
            report,
            cemented: false,
        }
    }

    pub(crate) fn report(&self) -> &PlanReport {
        &self.report
    }

    pub(crate) fn is_live(&self) -> bool {
        !self.cemented && !self.report.items.is_empty()
    }

    pub(crate) fn is_complete(&self) -> bool {
        !self.report.items.is_empty()
            && self
                .report
                .items
                .iter()
                .all(|item| item.status == PlanStatus::Done)
    }

    pub(crate) fn mark_cemented(&mut self) -> bool {
        if self.cemented || self.report.items.is_empty() {
            return false;
        }
        self.cemented = true;
        true
    }

    pub(crate) fn visible_indices(&self, max_items: usize) -> Vec<usize> {
        let len = self.report.items.len();
        if len <= max_items {
            return (0..len).collect();
        }
        if max_items == 0 {
            return Vec::new();
        }
        let focus = self
            .report
            .items
            .iter()
            .position(|item| item.status == PlanStatus::InProgress)
            .unwrap_or(0);
        let start = focus.saturating_sub(max_items / 2).min(len - max_items);
        (start..start + max_items).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pluto_engine::tools::PlanItem;

    fn report(statuses: &[PlanStatus]) -> PlanReport {
        let items = statuses
            .iter()
            .enumerate()
            .map(|(index, status)| PlanItem {
                content: format!("task {index}"),
                status: *status,
            })
            .collect::<Vec<_>>();
        PlanReport {
            done: items
                .iter()
                .filter(|item| item.status == PlanStatus::Done)
                .count(),
            total: items.len(),
            items,
        }
    }

    #[test]
    fn window_keeps_current_item_visible_at_each_boundary() {
        for len in [MAX_TASK_ROWS - 1, MAX_TASK_ROWS, MAX_TASK_ROWS + 1] {
            for focus in [0, len / 2, len - 1] {
                let mut statuses = vec![PlanStatus::Pending; len];
                statuses[focus] = PlanStatus::InProgress;
                let state = TaskListState::new(report(&statuses));
                assert!(state.visible_indices(MAX_TASK_ROWS).contains(&focus));
            }
        }
    }

    #[test]
    fn cementing_is_idempotent() {
        let mut state = TaskListState::new(report(&[PlanStatus::Done]));
        assert!(state.is_complete());
        assert!(state.mark_cemented());
        assert!(!state.mark_cemented());
        assert!(!state.is_live());
    }
}
