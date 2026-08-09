use std::sync::Arc;

use anyhow::Result;
use pluto_engine::agent::AgentRunner;
use pluto_engine::store::{HistoryStore, Message, Role, SqliteStore};

use super::renderer::ActiveRenderer;
use crate::config::CliConfig;
use crate::paths::config_path;
use crate::theme::{ThemeCatalog, ThemeSelection};
use crate::ui::contract::{PromptDispatch, UiEffect};
use crate::ui::model::Screen;

/// Mutable dependencies needed while executing a batch of reducer effects.
pub(super) struct ExecuteContext<'a, H: HistoryStore + Send + Sync + 'static> {
    runner: &'a Arc<AgentRunner<H>>,
    db: &'a Arc<SqliteStore>,
    session_id: &'a str,
    renderer: &'a mut ActiveRenderer,
    active_theme: &'a mut ThemeSelection,
    catalog: &'a ThemeCatalog,
}

impl<'a, H: HistoryStore + Send + Sync + 'static> ExecuteContext<'a, H> {
    pub(super) fn new(
        runner: &'a Arc<AgentRunner<H>>,
        db: &'a Arc<SqliteStore>,
        session_id: &'a str,
        renderer: &'a mut ActiveRenderer,
        active_theme: &'a mut ThemeSelection,
        catalog: &'a ThemeCatalog,
    ) -> Self {
        Self {
            runner,
            db,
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
                    self.runner.prompt(text).await?;
                } else {
                    self.db
                        .save_message(
                            self.session_id,
                            Message {
                                role: Role::User,
                                content: text,
                                tool_call_id: None,
                                tool_calls: Vec::new(),
                                reasoning: None,
                            },
                        )
                        .await?;
                }
                ExecutionOutcome::Continue
            }
            UiEffect::CancelAgent => {
                self.runner.cancel().await?;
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
            UiEffect::SetModel { id } => {
                // Best-effort, like `SetTheme`: a failed swap is logged, not
                // fatal, and the status line keeps the requested model (the
                // effect already landed on `screen.model` before this ran).
                if let Err(error) = self.runner.set_model(&id).await {
                    tracing::warn!(model = %id, %error, "model switch rejected");
                }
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
    if let Err(error) = CliConfig::persist_ui(
        config_path.to_str().unwrap(),
        screen.mode.label(),
        screen.layout.label(),
        theme_name,
        (!screen.model.is_empty()).then_some(screen.model.as_str()),
    ) {
        tracing::warn!(%error, "failed to persist UI config");
    }
}
