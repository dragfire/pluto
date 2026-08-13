use std::path::Path;
use std::sync::Arc;

use anyhow::Result;
use pluto_engine::agent::AgentRunner;
use pluto_engine::tools::ApprovalPolicy;

use super::renderer::ActiveRenderer;
use crate::config::{CliConfig, StatusLinePreferences};
use crate::paths::{config_path, state_path};
use crate::state::CliState;
use crate::theme::ThemeSelection;
use crate::ui::contract::{PromptDispatch, UiEffect};
use crate::ui::model::Screen;
use crate::ui::model::StatusLine;
use pluto_tui::theme::ThemeCatalog;

/// Mutable dependencies needed while executing a batch of reducer effects.
///
/// The executor talks to the engine only through the `AgentRunner` — never to
/// a store directly. Prompt submission *and* prompt persistence live behind
/// it; the concrete history service is a bootstrap/session concern and never
/// crosses into the UI layer.
pub(super) struct ExecuteContext<'a> {
    runner: &'a Arc<AgentRunner>,
    session_id: &'a str,
    renderer: &'a mut ActiveRenderer,
    active_theme: &'a mut ThemeSelection,
    catalog: &'a ThemeCatalog,
    /// CLI-local machine state (MRU lists), written on the same effect that
    /// persists preferences. Not a persistence backend: `ui/` still names no store,
    /// and conversation persistence still goes through the runner alone.
    cli_state: &'a mut CliState,
    workspace: &'a Path,
    /// Where an effect sends work whose result must reach the reducer. Only
    /// the provider flow uses it today; it is the same route the driver takes.
    control: tokio::sync::mpsc::Sender<crate::control::UiCommand>,
}

impl<'a> ExecuteContext<'a> {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn new(
        runner: &'a Arc<AgentRunner>,
        session_id: &'a str,
        renderer: &'a mut ActiveRenderer,
        active_theme: &'a mut ThemeSelection,
        catalog: &'a ThemeCatalog,
        cli_state: &'a mut CliState,
        workspace: &'a Path,
        control: tokio::sync::mpsc::Sender<crate::control::UiCommand>,
    ) -> Self {
        Self {
            runner,
            session_id,
            renderer,
            active_theme,
            catalog,
            cli_state,
            workspace,
            control,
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
            UiEffect::SubmitSteer(request) => {
                self.runner.steer(request).await?;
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
                persist,
            } => {
                if persist {
                    self.cli_state.touch_model(&id);
                }
                // The engine validates and swaps first, then announces the
                // result on the same event channel the reducer consumes. The
                // UI therefore cannot expose or persist a rejected request.
                self.runner
                    .request_model_switch_with_options(&id, reasoning_effort)
                    .await?;
                ExecutionOutcome::Continue
            }
            UiEffect::RequestAgentSwitch { name, persist } => {
                // Same shape as the model switch: ask, and let the engine's
                // acknowledgement decide what the screen commits. The MRU is
                // recorded here rather than on acceptance because it records
                // what the user asked for, which is true either way.
                if persist {
                    self.cli_state.touch_agent(&name, self.workspace);
                }
                self.runner.request_agent_switch(&name).await?;
                ExecutionOutcome::Continue
            }
            UiEffect::SetAutoApprove(enabled) => {
                self.runner.set_approval_policy(if enabled {
                    ApprovalPolicy::AutoApprove
                } else {
                    ApprovalPolicy::Ask
                });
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
                persist_ui_config(screen, self.active_theme, self.cli_state);
                ExecutionOutcome::Continue
            }
            UiEffect::AddProvider { name, api_key } => {
                // Spawned, and the result returns as a `UiCommand` the reducer
                // handles. Effects take `&Screen` and may not write to the
                // model — the engine's model-switch acknowledgement takes the
                // same route for the same reason. Awaiting here would also
                // block the whole event loop for the length of two network
                // round trips, freezing input and rendering with it.
                let control = self.control.clone();
                tokio::spawn(async move {
                    let outcome = crate::runtime::providers::add(
                        crate::runtime::providers::ProviderSetup::for_name(&name, api_key),
                    )
                    .await
                    .map(|outcome| describe_setup(&outcome))
                    // `{error:#}` walks the chain: the useful sentence is
                    // usually the innermost context, not the outermost.
                    .map_err(|error| format!("{error:#}"));
                    if control
                        .send(crate::control::UiCommand::ProviderSetupFinished(outcome))
                        .await
                        .is_err()
                    {
                        // The UI is gone, so there is nowhere to report to —
                        // but the provider may well have been written, and a
                        // silent drop would leave no record of that at all.
                        tracing::warn!("provider setup finished after the UI closed");
                    }
                });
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
/// One line for the transcript: what was added, and that a restart is
/// needed. The restart is stated because the provider registry is built once
/// at launch, so the new models are not selectable in this session.
fn describe_setup(outcome: &crate::runtime::providers::SetupOutcome) -> String {
    let models = match outcome.synced_models {
        Some(count) => format!(", synced {count} models"),
        None => String::new(),
    };
    format!(
        "Added provider {}{models} — restart pluto to use it",
        outcome.name
    )
}

fn persist_ui_config(screen: &Screen, selection: &ThemeSelection, cli_state: &CliState) {
    if let Ok(path) = state_path()
        && let Err(error) = cli_state.store(&path)
    {
        tracing::warn!(%error, "failed to persist CLI state");
    }
    let ThemeSelection::Bundled(theme_name) = selection else {
        return;
    };
    let Ok(config_path) = config_path() else {
        return;
    };
    // `persist_ui_with_statusline_ordered` takes `&str`; a non-UTF-8 config
    // path cannot be written through it. Persistence is best-effort here (every
    // other failure in this function is warned and swallowed), so this is too.
    let Some(config_path) = config_path.to_str() else {
        tracing::warn!("config path is not valid UTF-8; skipping UI config persist");
        return;
    };
    let statusline = screen.statusline.labels().collect::<Vec<_>>();
    let statusline_order = screen
        .statusline
        .order()
        .map(StatusLine::label)
        .collect::<Vec<_>>();
    if let Err(error) = CliConfig::persist_ui_with_statusline_ordered(
        config_path,
        (!screen.agent.is_empty()).then_some(screen.agent.as_str()),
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
    if let Err(error) = CliConfig::persist_ui_activity_detail(config_path, screen.activity_detail) {
        tracing::warn!(%error, "failed to persist activity detail");
    }
}
