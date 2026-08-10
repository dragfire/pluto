use std::sync::Arc;

use anyhow::Result;
use pluto_engine::agent::AgentRunner;
use pluto_engine::store::HistoryStore;

use super::renderer::ActiveRenderer;
use crate::config::{CliConfig, StatusLinePreferences};
use crate::paths::config_path;
use crate::theme::{ThemeCatalog, ThemeSelection};
use crate::ui::contract::{PromptDispatch, UiEffect};
use crate::ui::model::Screen;
use crate::ui::model::StatusLine;

/// Mutable dependencies needed while executing a batch of reducer effects.
///
/// The executor talks to the engine only through the `AgentRunner` — never to
/// a store directly. Prompt submission *and* prompt persistence live behind
/// it; a concrete `SqliteStore` is a bootstrap/session concern and never
/// crosses into the UI layer.
pub(super) struct ExecuteContext<'a, H: HistoryStore + Send + Sync + 'static> {
    runner: &'a Arc<AgentRunner<H>>,
    session_id: &'a str,
    renderer: &'a mut ActiveRenderer,
    active_theme: &'a mut ThemeSelection,
    catalog: &'a ThemeCatalog,
}

impl<'a, H: HistoryStore + Send + Sync + 'static> ExecuteContext<'a, H> {
    pub(super) fn new(
        runner: &'a Arc<AgentRunner<H>>,
        session_id: &'a str,
        renderer: &'a mut ActiveRenderer,
        active_theme: &'a mut ThemeSelection,
        catalog: &'a ThemeCatalog,
    ) -> Self {
        Self {
            runner,
            session_id,
            renderer,
            active_theme,
            catalog,
        }
    }

    pub(super) async fn execute(
        &mut self,
        effect: UiEffect,
        dispatch: PromptDispatch,
        screen: &Screen,
    ) -> Result<ExecutionOutcome> {
        let outcome = match effect {
            UiEffect::SubmitPrompt(text) => {
                if dispatch == PromptDispatch::SubmitToRunner {
                    // Direct user submit: the runner's actor loop accepts the
                    // prompt and records it (via `record_prompt`) as part of
                    // beginning the turn.
                    self.runner.prompt(text).await?;
                } else {
                    // The driver already called `runner.prompt` (the mock
                    // drivers pre-submit). Those drivers replaced the actor
                    // loop, so nothing there records the prompt — completing
                    // that record step is the executor's one remaining job.
                    // Through the runner, not a store, so the UI layer stays
                    // store-free.
                    self.runner.record_prompt(self.session_id, &text).await?;
                }
                ExecutionOutcome::Continue
            }
            UiEffect::CancelAgent => {
                self.runner.cancel().await?;
                ExecutionOutcome::Continue
            }
            UiEffect::ResolveApproval {
                request_id,
                decision,
            } => {
                self.runner.resolve_approval(request_id, decision).await?;
                ExecutionOutcome::Continue
            }
            UiEffect::SetTheme { slug } => {
                if let Ok(loaded) = self.catalog.resolve(ThemeSelection::Bundled(slug.clone())) {
                    self.renderer.set_theme(loaded.theme);
                    *self.active_theme = ThemeSelection::Bundled(slug);
                } else {
                    tracing::warn!("theme switch rejected");
                }
                ExecutionOutcome::Continue
            }
            UiEffect::SetLayout(_) => ExecutionOutcome::Continue,
            UiEffect::RequestModelSwitch {
                id,
                reasoning_effort,
                persist: _,
            } => {
                // The engine validates and swaps first, then announces the
                // result on the same event channel the reducer consumes. The
                // UI therefore cannot expose or persist a rejected request.
                self.runner
                    .request_model_switch_with_options(&id, reasoning_effort)
                    .await?;
                ExecutionOutcome::Continue
            }
            UiEffect::ClearTranscript => {
                // The reducer already reduced `screen` to its session header.
                // Nothing external to do — but the terminal still holds the old
                // cement rows, and the ordinary append-only Update path can
                // never reclaim them (emit-once watermark, scrollback planned
                // monotonically). Force the reflow/purge path, the only render
                // that rewrites the screen from the model.
                self.renderer.request_transcript_clear();
                ExecutionOutcome::Continue
            }
            UiEffect::PersistPreferences => {
                persist_ui_config(screen, self.active_theme);
                ExecutionOutcome::Continue
            }
            UiEffect::Quit => ExecutionOutcome::Quit,
        };
        Ok(outcome)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum ExecutionOutcome {
    Continue,
    Quit,
}

/// Write the current screen mode/layout and bundled theme back to the global
/// config, `~/.pluto/config.toml`.
fn persist_ui_config(screen: &Screen, selection: &ThemeSelection) {
    let ThemeSelection::Bundled(theme_name) = selection else {
        return;
    };
    let Ok(config_path) = config_path() else {
        return;
    };
    let statusline = screen.statusline.labels().collect::<Vec<_>>();
    let statusline_order = screen
        .statusline
        .order()
        .map(StatusLine::label)
        .collect::<Vec<_>>();
    if let Err(error) = CliConfig::persist_ui_with_statusline_ordered(
        config_path.to_str().unwrap(),
        screen.mode.label(),
        screen.layout.label(),
        theme_name,
        (!screen.model.is_empty()).then_some(screen.model.as_str()),
        screen.reasoning_effort(),
        Some(StatusLinePreferences {
            visible: &statusline,
            order: &statusline_order,
        }),
    ) {
        tracing::warn!(%error, "failed to persist UI config");
    }
}
