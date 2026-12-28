use pluto_engine::tools::{BackgroundJobDetail, BackgroundJobSummary, BackgroundUiSnapshot};

use crate::ui::contract::{Key, UiEffect};
use crate::ui::overlay::OverlayAction;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BackgroundJobsMode {
    List,
    Detail,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackgroundJobsState {
    pub(crate) mode: BackgroundJobsMode,
    pub(crate) detail_task_id: Option<String>,
    pub(crate) jobs: Vec<BackgroundJobSummary>,
    pub(crate) detail: Option<Box<BackgroundJobDetail>>,
    pub(crate) selected_task_id: Option<String>,
    pub(crate) notice: Option<String>,
}

impl BackgroundJobsState {
    pub(crate) fn new_list(snapshot: BackgroundUiSnapshot) -> Self {
        let selected_task_id = snapshot.jobs.first().map(|job| job.task_id.clone());
        Self {
            mode: BackgroundJobsMode::List,
            detail_task_id: None,
            jobs: snapshot.jobs,
            detail: None,
            selected_task_id,
            notice: None,
        }
    }

    pub(crate) fn apply_snapshot(&mut self, snapshot: BackgroundUiSnapshot) {
        let previous_index = self.selected_index();
        self.jobs = snapshot.jobs;

        if self.mode == BackgroundJobsMode::Detail {
            let target = self.detail_task_id.as_deref();
            if let Some(incoming) = snapshot.detail
                && Some(incoming.summary.task_id.as_str()) == target
            {
                self.detail = Some(Box::new(incoming));
            } else if let Some(current) = self.detail.as_ref()
                && Some(current.summary.task_id.as_str()) != target
            {
                self.detail = None;
            }
        } else {
            self.detail = None;
        }

        if self.jobs.is_empty() {
            self.selected_task_id = None;
        } else if !self
            .selected_task_id
            .as_deref()
            .is_some_and(|selected| self.jobs.iter().any(|job| job.task_id == selected))
        {
            let index = previous_index
                .unwrap_or(0)
                .min(self.jobs.len().saturating_sub(1));
            self.selected_task_id = Some(self.jobs[index].task_id.clone());
        }

        if self.mode == BackgroundJobsMode::Detail
            && let Some(target) = self.detail_task_id.as_deref()
            && !self.jobs.iter().any(|job| job.task_id == target)
        {
            let safe_id: String = target
                .chars()
                .map(|ch| {
                    if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' {
                        ch
                    } else {
                        '_'
                    }
                })
                .take(48)
                .collect();
            self.mode = BackgroundJobsMode::List;
            self.detail_task_id = None;
            self.detail = None;
            self.notice = Some(format!("Background task {safe_id} is no longer retained"));
        }
    }

    pub(crate) fn is_detail_active(&self) -> bool {
        if self.mode != BackgroundJobsMode::Detail {
            return false;
        }
        if let Some(active) = self.detail.as_ref().map(|detail| detail.summary.is_active) {
            return active;
        }
        self.detail_task_id.as_deref().is_some_and(|id| {
            self.jobs
                .iter()
                .find(|job| job.task_id == id)
                .is_some_and(|job| job.is_active)
        })
    }

    fn selected_index(&self) -> Option<usize> {
        let selected = self.selected_task_id.as_deref()?;
        self.jobs.iter().position(|job| job.task_id == selected)
    }

    fn move_selection(&mut self, delta: isize) {
        if self.jobs.is_empty() {
            self.selected_task_id = None;
            return;
        }
        let current = self.selected_index().unwrap_or(0);
        let next = if delta < 0 {
            current.saturating_sub(delta.unsigned_abs())
        } else {
            current
                .saturating_add(delta as usize)
                .min(self.jobs.len() - 1)
        };
        self.selected_task_id = Some(self.jobs[next].task_id.clone());
    }

    pub(crate) fn handle_key(&mut self, key: Key) -> OverlayAction {
        match self.mode {
            BackgroundJobsMode::List => match key {
                Key::Esc => OverlayAction::Close,
                Key::Up => {
                    self.move_selection(-1);
                    OverlayAction::Noop
                }
                Key::Down => {
                    self.move_selection(1);
                    OverlayAction::Noop
                }
                Key::Enter => {
                    let Some(task_id) = self
                        .selected_index()
                        .and_then(|index| self.jobs.get(index))
                        .map(|job| job.task_id.clone())
                    else {
                        return OverlayAction::Noop;
                    };
                    self.mode = BackgroundJobsMode::Detail;
                    self.detail_task_id = Some(task_id.clone());
                    self.detail = self
                        .detail
                        .take()
                        .filter(|detail| detail.summary.task_id == task_id);
                    OverlayAction::Emit(UiEffect::RefreshBackgroundJobs {
                        detail_task_id: Some(task_id),
                    })
                }
                key @ (Key::Char('x') | Key::Char('X')) => {
                    let force = key == Key::Char('X');
                    let selected = self
                        .selected_index()
                        .and_then(|index| self.jobs.get(index))
                        .filter(|job| job.is_active);
                    match selected {
                        Some(job) => OverlayAction::Emit(UiEffect::StopBackgroundJob {
                            task_id: job.task_id.clone(),
                            force,
                            detail_task_id: None,
                        }),
                        None => OverlayAction::Noop,
                    }
                }
                Key::Backspace
                | Key::Tab
                | Key::BackTab
                | Key::Left
                | Key::Right
                | Key::ShiftUp
                | Key::ShiftDown
                | Key::Ctrl(_)
                | Key::Alt(_)
                | Key::Home
                | Key::End
                | Key::PageUp
                | Key::PageDown
                | Key::Delete
                | Key::Insert
                | Key::Function(_)
                | Key::ShiftLeft
                | Key::ShiftRight
                | Key::Char(_) => OverlayAction::Noop,
            },
            BackgroundJobsMode::Detail => match key {
                Key::Left => {
                    self.mode = BackgroundJobsMode::List;
                    self.detail_task_id = None;
                    OverlayAction::Emit(UiEffect::RefreshBackgroundJobs {
                        detail_task_id: None,
                    })
                }
                Key::Esc | Key::Enter | Key::Char(' ') => OverlayAction::Close,
                key @ (Key::Char('x') | Key::Char('X')) => {
                    let force = key == Key::Char('X');
                    let task_id = self.detail_task_id.clone().or_else(|| {
                        self.detail
                            .as_ref()
                            .map(|detail| detail.summary.task_id.clone())
                    });
                    match task_id.filter(|_| self.is_detail_active()) {
                        Some(task_id) => OverlayAction::Emit(UiEffect::StopBackgroundJob {
                            task_id,
                            force,
                            detail_task_id: self.detail_task_id.clone(),
                        }),
                        None => OverlayAction::Noop,
                    }
                }
                Key::Backspace
                | Key::Tab
                | Key::BackTab
                | Key::Up
                | Key::Down
                | Key::Right
                | Key::ShiftUp
                | Key::ShiftDown
                | Key::Ctrl(_)
                | Key::Alt(_)
                | Key::Home
                | Key::End
                | Key::PageUp
                | Key::PageDown
                | Key::Delete
                | Key::Insert
                | Key::Function(_)
                | Key::ShiftLeft
                | Key::ShiftRight
                | Key::Char(_) => OverlayAction::Noop,
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use pluto_engine::tools::{BackgroundTaskStatus, BackgroundUiSnapshot};

    use super::*;

    fn job(id: &str, active: bool) -> BackgroundJobSummary {
        BackgroundJobSummary {
            task_id: id.to_string(),
            status: if active {
                BackgroundTaskStatus::Running
            } else {
                BackgroundTaskStatus::Exited
            },
            owner: "root".to_string(),
            command_preview: format!("sleep {id}"),
            started_at: Instant::now(),
            ended_at: None,
            exit_code: None,
            signal: None,
            is_active: active,
        }
    }

    fn snapshot(
        jobs: Vec<BackgroundJobSummary>,
        detail: Option<BackgroundJobDetail>,
    ) -> BackgroundUiSnapshot {
        BackgroundUiSnapshot { jobs, detail }
    }

    fn detail_for(summary: BackgroundJobSummary) -> BackgroundJobDetail {
        BackgroundJobDetail {
            summary,
            command: "sleep 30".to_string(),
            command_truncated: false,
            lines: Vec::new(),
            has_more_lines: false,
            detail: None,
        }
    }

    #[test]
    fn selection_survives_reorder_and_empty_lists_never_panic() {
        let mut state = BackgroundJobsState::new_list(snapshot(
            vec![job("bg_a", true), job("bg_b", true), job("bg_c", false)],
            None,
        ));
        assert_eq!(state.handle_key(Key::Down), OverlayAction::Noop);
        assert_eq!(state.selected_task_id.as_deref(), Some("bg_b"));

        state.apply_snapshot(snapshot(
            vec![job("bg_c", false), job("bg_b", true), job("bg_a", true)],
            None,
        ));
        assert_eq!(state.selected_task_id.as_deref(), Some("bg_b"));
        assert_eq!(
            state
                .selected_index()
                .and_then(|index| state.jobs.get(index))
                .map(|job| job.task_id.as_str()),
            Some("bg_b")
        );

        state.apply_snapshot(snapshot(Vec::new(), None));
        assert_eq!(state.selected_task_id, None);
        assert_eq!(state.handle_key(Key::Up), OverlayAction::Noop);
        assert_eq!(state.handle_key(Key::Down), OverlayAction::Noop);
        assert_eq!(state.handle_key(Key::Enter), OverlayAction::Noop);
        assert_eq!(state.handle_key(Key::Char('x')), OverlayAction::Noop);
    }

    #[test]
    fn selection_clamps_to_old_position_when_selected_job_disappears() {
        let mut state = BackgroundJobsState::new_list(snapshot(
            vec![job("bg_a", true), job("bg_b", true), job("bg_c", true)],
            None,
        ));
        state.handle_key(Key::Down);
        state.handle_key(Key::Down);
        state.apply_snapshot(snapshot(vec![job("bg_a", true)], None));
        assert_eq!(state.selected_task_id.as_deref(), Some("bg_a"));
    }

    #[test]
    fn detail_eviction_falls_back_to_list_with_bounded_notice() {
        let mut state = BackgroundJobsState::new_list(snapshot(
            vec![job("bg_a", true), job("bg_b", true)],
            None,
        ));
        state.handle_key(Key::Down);
        assert_eq!(
            state.handle_key(Key::Enter),
            OverlayAction::Emit(UiEffect::RefreshBackgroundJobs {
                detail_task_id: Some("bg_b".to_string()),
            })
        );
        assert!(state.is_detail_active());

        state.apply_snapshot(snapshot(
            vec![job("bg_a", true), job("bg_b", true)],
            Some(detail_for(job("bg_other", true))),
        ));
        assert_eq!(state.mode, BackgroundJobsMode::Detail);
        assert_eq!(state.detail, None, "mismatched detail is not installed");

        state.apply_snapshot(snapshot(vec![job("bg_a", true)], None));
        assert_eq!(state.mode, BackgroundJobsMode::List);
        assert_eq!(state.detail_task_id, None);
        assert_eq!(state.detail, None);
        let notice = state.notice.as_deref().expect("eviction notice");
        assert!(notice.contains("bg_b"), "{notice}");
        assert!(notice.is_ascii() && notice.len() <= 96, "{notice}");
        assert!(!state.is_detail_active());
    }

    #[test]
    fn detail_keys_route_back_close_and_stop_without_leaking() {
        let active = job("bg_a", true);
        let mut state = BackgroundJobsState::new_list(snapshot(vec![active.clone()], None));
        state.handle_key(Key::Enter);

        assert_eq!(
            state.handle_key(Key::Char('x')),
            OverlayAction::Emit(UiEffect::StopBackgroundJob {
                task_id: "bg_a".to_string(),
                force: false,
                detail_task_id: Some("bg_a".to_string()),
            })
        );
        assert_eq!(
            state.handle_key(Key::Char('X')),
            OverlayAction::Emit(UiEffect::StopBackgroundJob {
                task_id: "bg_a".to_string(),
                force: true,
                detail_task_id: Some("bg_a".to_string()),
            })
        );

        for close_key in [Key::Esc, Key::Enter, Key::Char(' ')] {
            assert_eq!(state.handle_key(close_key), OverlayAction::Close);
        }

        assert_eq!(
            state.handle_key(Key::Left),
            OverlayAction::Emit(UiEffect::RefreshBackgroundJobs {
                detail_task_id: None
            })
        );
        assert_eq!(state.mode, BackgroundJobsMode::List);
        assert_eq!(state.detail_task_id, None);

        state.handle_key(Key::Enter);
        state.apply_snapshot(snapshot(
            vec![active.clone()],
            Some(detail_for(job("bg_a", false))),
        ));
        assert!(!state.is_detail_active());
        assert_eq!(state.handle_key(Key::Char('x')), OverlayAction::Noop);
    }

    #[test]
    fn list_stop_requires_an_active_selected_job() {
        let mut state = BackgroundJobsState::new_list(snapshot(
            vec![job("bg_done", false), job("bg_live", true)],
            None,
        ));
        assert_eq!(state.handle_key(Key::Char('x')), OverlayAction::Noop);
        state.handle_key(Key::Down);
        assert_eq!(
            state.handle_key(Key::Char('x')),
            OverlayAction::Emit(UiEffect::StopBackgroundJob {
                task_id: "bg_live".to_string(),
                force: false,
                detail_task_id: None,
            })
        );
    }
}
