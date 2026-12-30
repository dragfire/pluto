//! Stable benchmark workloads for renderer profiling tools.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use pluto_engine::agent::{
    AgentEvent, ApprovalCall, BudgetKind, BudgetUsage, SubagentOccupancySnapshot, ToolBatchCall,
    ToolStatus,
};
use pluto_engine::config::ModelDescriptor;
use pluto_engine::history::SubagentMode;
use pluto_engine::history::ToolCallOccurrence;
use pluto_engine::identity::SubagentId;
use pluto_engine::models::{
    CacheWriteStatus, MetadataStatus, ModelsFile, ProviderOutcome, ProviderRefreshStatus,
    RefreshReason, RefreshReport, SyncSummary,
};
use pluto_engine::providers::ToolCallId;
use pluto_engine::tools::ApprovalReason;
use pluto_engine::tools::subagent::{SubagentEvent, SubagentSnapshot, SubagentStatus};

use crate::ui::command::availability::AvailabilityFacts;
use crate::ui::command::{CommandRegistry, builtin_registry};
use crate::ui::contract::{Key, PlutoEvent, Reducer, UiEvent};
use crate::ui::provider_setup::ProviderOption;
use crate::ui::screen::Screen;
use crate::ui::screen::statusline::{StatusLineConfig, UiLayout};
use crate::ui::state::{ConfigDefaults, UiState};
use crate::ui::transcript::ActivityDetail;
use crate::ui::view;
use pluto_tui::driver::FrameDriver;
use pluto_tui::frame::{EmissionState, FrameCompiler, plan_scrollback};
use pluto_tui::geometry::{Position, Size, inline_content_width};
use pluto_tui::render::{RenderFrame, RenderIntent, ReplayScope};
use pluto_tui::term::VirtualTerminal;
use pluto_tui::theme::{Theme, ThemeCatalog};

fn set_input_with_registry(
    screen: &mut Screen,
    input: impl Into<String>,
    registry: &CommandRegistry,
) {
    let facts = AvailabilityFacts::new(screen.turn().is_busy(), screen.turn().is_cancelling());
    screen
        .composer_mut()
        .set_input_with_registry(input, registry, facts);
}

fn seed_subagent_renderer_workload(screen: &mut Screen) {
    const ROOT: &str = "bench-root";
    screen.start_session(ROOT);
    let calls = (1..=3)
        .map(|ordinal| ToolBatchCall {
            id: format!("bench-delegate-{ordinal}"),
            name: "delegate".to_string(),
        })
        .collect();
    screen.on_event(AgentEvent::ToolBatch {
        issuing_message_id: 90.into(),
        calls,
    });
    for ordinal in 1..=3u16 {
        let id = SubagentId::try_from(format!("sa_{ordinal:032x}"))
            .expect("benchmark child id is canonical");
        screen.on_subagent_event(
            id.clone(),
            ordinal,
            SubagentEvent::Spawned {
                snapshot: SubagentSnapshot {
                    id: id.clone(),
                    ordinal,
                    agent: "reviewer".into(),
                    title: format!("Review module {ordinal}"),
                    mode: SubagentMode::Spawn,
                    status: SubagentStatus::Working,
                },
                occurrence: ToolCallOccurrence {
                    parent_session_id: ROOT.to_string(),
                    issuing_message_id: 90.into(),
                    call_id: ToolCallId::from(format!("bench-delegate-{ordinal}")),
                },
                model: "anthropic/claude-opus-5".into(),
                child_session_id: format!("bench-child-{ordinal}"),
            },
        );
    }
    // Settle the delegate calls as well as spawning their children. A cemented
    // subagent row parses both of its payloads to name the child, and the
    // truncation predicate builds the whole view rather than taking the width
    // shortcut the other tools take — both per row, per frame. A workload that
    // only spawned children measured the child views and none of that.
    for ordinal in 1..=3u16 {
        screen.on_event(AgentEvent::ToolStarted {
            id: format!("bench-delegate-{ordinal}"),
            name: "delegate".to_string(),
            args: serde_json::json!({
                "agent": "reviewer",
                "prompt": "Review the changed module and report anything its tests do not cover.",
                "mode": "spawn",
                "title": format!("Review module {ordinal}")
            })
            .to_string(),
        });
        screen.on_event(AgentEvent::ToolResult {
            id: format!("bench-delegate-{ordinal}"),
            name: "delegate".to_string(),
            output: serde_json::json!({
                "id": format!("sa_{ordinal:032x}"),
                "ordinal": ordinal,
                "outcome": serde_json::Value::Null
            })
            .to_string(),
            status: ToolStatus::Ok,
        });
    }
    // One steer as well: its row names its child from neither payload, so it
    // is the shape that resolves a child record at cement time and renders the
    // frozen result per frame. The delegate rows above cover neither.
    screen.on_event(AgentEvent::ToolStarted {
        id: "bench-steer".to_string(),
        name: "subagent_send".to_string(),
        args: serde_json::json!({
            "id": format!("sa_{:032x}", 1),
            "text": "Stop editing the parser and report what you have so far."
        })
        .to_string(),
    });
    screen.on_event(AgentEvent::ToolResult {
        id: "bench-steer".to_string(),
        name: "subagent_send".to_string(),
        output: r#"{"route":"steered"}"#.to_string(),
        status: ToolStatus::Ok,
    });
    let selected = screen.cycle_subagent_selection(true);
    if let Some(id) = selected {
        screen.select_subagent_for_inspection();
        screen.on_subagent_event(
            id,
            1,
            SubagentEvent::Inner(Box::new(AgentEvent::TextChunk(
                "Checking the changed module and its tests.".into(),
            ))),
        );
        screen.on_subagent_event(
            SubagentId::try_from(format!("sa_{:032x}", 1))
                .expect("benchmark child id is canonical"),
            1,
            SubagentEvent::Inner(Box::new(AgentEvent::ToolBatch {
                issuing_message_id: 91.into(),
                calls: vec![ToolBatchCall {
                    id: "reused-child-call".into(),
                    name: "read_file".into(),
                }],
            })),
        );
    }
}

/// Representative agents for the fixture registry.
///
/// Not empty: `/agent` carries an enum schema sized by the catalog, and a
/// benchmark that measured a zero-entry schema would report a palette cheaper
/// than any real install's.
pub fn bench_agents() -> Vec<crate::ui::agent_picker::AgentChoice> {
    use crate::ui::agent_picker::AgentChoice;
    vec![
        AgentChoice::new("build", Some("Full-access coding agent".into()), "built-in"),
        AgentChoice::new("plan", Some("Read-only planning agent".into()), "built-in"),
        AgentChoice::new("reviewer", Some("Reviews a diff".into()), "file"),
    ]
}

/// Build the process snapshot used by standalone benchmark binaries.
///
/// Benchmarks may be launched from any working directory, so their fixture
/// registry must resolve the repository's `pluto-tui/themes` fixtures relative
/// to the package rather than the caller's current directory.
pub fn benchmark_registry() -> Arc<CommandRegistry> {
    let package_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    Arc::new(
        builtin_registry(
            &ThemeCatalog::load(
                package_root
                    .parent()
                    .unwrap_or(package_root)
                    .join("pluto-tui"),
            ),
            &std::collections::BTreeMap::new(),
            &bench_agents(),
        )
        .expect("bundled benchmark registry"),
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Workload {
    Keystroke,
    /// A fuzzy root-palette query through the same registry and view path used
    /// by production. This keeps grouped traversal and match allocations in
    /// the recurring renderer workloads.
    PaletteSearch,
    /// One multiline bracketed-paste event through the production reducer and
    /// frame path. This is intentionally one event: the terminal adapter no
    /// longer turns each pasted character into a separate repaint.
    BracketedPaste,
    /// Repeated prompt submission, recall navigation, and draft restoration
    /// through the production reducer and frame driver.
    PromptHistory,
    /// First Ctrl-C while a slash palette is open: preserve the transient UI
    /// and composer while adding the timed exit-confirmation row.
    ExitConfirmation,
    /// A keystroke into a composer already holding a pasted multi-row prompt.
    /// The box wraps to several rows, so every frame re-wraps the prompt and
    /// re-derives the caret from the last of them (`render_input_box`,
    /// `view::derive_caret`) — and the live region is that many rows taller to
    /// repaint. `Keystroke` is the same path over a single row.
    WrappedComposer,
    /// Maximum pending-steer stack plus an editable draft.
    PendingSteers,
    StreamingMarkdown,
    /// An in-flight turn walking its busy phases: the detail-bearing
    /// connecting spinner, then the bounded reasoning window. This keeps the
    /// busy render path in the recurring renderer and allocation workloads.
    BusyPhases,
    /// A visible root answer waiting for several owned children, followed by
    /// the connecting render when the next model request resumes.
    ChildrenWait,
    /// A large file tool call while its arguments are still streaming from the
    /// model. This is a distinct pre-execution phase from `ToolOutput` and
    /// from a running `write_file` row.
    FileToolPreparation,
    /// A full executing batch rendered through the persistent `state-band`
    /// branch, including a draft composer beneath it. This is separate from
    /// `ToolBatch`: the band owns the live tool state and has different height
    /// accounting on every busy repaint.
    StateBand,
    /// A compact reasoning stream that has gone quiet without ending its turn.
    /// This separately measures the state band's provider-update age wording,
    /// which has different allocation and width-fallback behavior from the
    /// tool-heavy `StateBand` workload.
    StateBandQuietModel,
    /// A persistent multi-row task list sharing the state-band budget with
    /// model status and the composer.
    TaskList,
    /// A compact activity rail after every tool has settled and the model has
    /// gone quiet. Unlike `CompactActivity`, this isolates the static
    /// liveness-recovery row from the rail's normal animated tool rows.
    CompactActivityQuietModel,
    ToolOutput,
    /// A completed collection report whose one-line child summaries exceed
    /// the collapsed column limit, exercising clipping and the expansion hint
    /// on every transcript render.
    SubagentReport,
    LargeToolCancellation,
    /// An operation stopped by its budget after a completed tool batch and a
    /// partial answer. A distinct terminal shape from `LargeToolCancellation`:
    /// it cements a bordered multi-row block *below* retained streamed content
    /// and clears running tools in the same frame, so the repaint spans the
    /// live region rather than replacing it.
    BudgetExhausted,
    Overflow,
    Resize,
    /// Repeated `PromptTurnComplete` cycles with tall answers through the ordinary
    /// non-purge append path — the large-cement discontinuity case repaired
    /// by `driver::cement_inline_rows`.
    LargeCementAppend,
    /// One announced batch of `read_file` calls, held and collapsed by the
    /// grouping path: mid-batch the live region shows a railed row per call
    /// with held results marked `✓`, and settling cements a single `ToolGroup`.
    ToolBatch,
    /// A long mixed compact segment: bounded live receipt updates followed by
    /// cementing and expansion of the deterministic activity transcript.
    CompactActivity,
    /// A long successful exploration burst. The fold pass should do more work
    /// to derive one count while the rendered rail remains one row.
    CompactReadBurst,
    /// A `write_file` result: the mutation-report path, where the body is a
    /// multi-hunk unified diff walked for its line numbers and rendered over a
    /// gutter (`toolview::ToolView::rows`) rather than as opaque output.
    FileMutation,
    /// A `/theme` switch over a settled multi-screen transcript. The swap
    /// invalidates every cemented row, so it purges the terminal and replays
    /// history from the model — the same cost shape as a resize, but with no
    /// size change and no preview frames to amortize it.
    ThemeSwitch,
    /// Repeated navigation/search redraws inside the statically-hosted inline
    /// model overlay, which is one of the five surfaces on the shared picker
    /// component. This covers live-region growth/shrink, the shared legend,
    /// row, and footer allocations, and repainting through the production
    /// frame pipeline.
    ModelPicker,
    /// A large open model picker while a refresh marks the overlay as loading
    /// and replaces the catalog. This keeps refresh-specific redraw and
    /// selection reconciliation in profiling workloads.
    ModelPickerRefresh,
    /// Provider selection followed by masked key entry in the onboarding
    /// overlay. This covers the new modal's own input buffer and its live
    /// redraw path without ever putting a credential in the composer.
    ProviderSetup,
    /// Repeated navigation and repainting of the focused approval palette.
    /// The composer is intentionally absent for this workload, matching the
    /// production approval state rather than a normal palette-open screen.
    /// The persistent status-line state shown while host approval is automatic.
    AutoApproveStatus,
    /// An active mixed child set overriding a hidden status-line preference.
    SubagentOccupancy,
    /// The `/agent` overlay open over a transcript, with a filter typed into
    /// it. Same inline live-region shape as `ModelPicker`, over the simpler
    /// agent state.
    AgentPicker,
    /// The `/resume` overlay open over a transcript, with a filter typed into
    /// it. Same inline live-region shape as the other pickers, over the
    /// session list the runtime flattened for display.
    SessionPicker,
    /// The completed built-in plan handoff modal, including selection movement
    /// and Escape routing back to the editable composer.
    PlanHandoff,
    Approval,
    /// The prompt for external files, which fits itself to the pane on every
    /// frame, with more arguments than there is room for.
    ExternalApproval,
    /// A `list_directory` result: the summary-carrying path, where every frame
    /// scans the output for the `--- summary ---` separator to find where the
    /// body ends (`toolview::summary_body`, called per cemented item by the
    /// truncation predicate) and lifts the JSON tail into the headline.
    DirectoryListing,
    /// A `bash` result whose command runs past `toolview::MAX_TARGET_COLUMNS`:
    /// the headline-elision path, where every frame both parses the args to
    /// find the target (`toolview::is_truncated`, per cemented item, for the
    /// expand ordinals) and cuts it to the column budget
    /// (`CallTarget::elided`, per rendered row). `ToolOutput` covers the same
    /// renderer with a short command, so the pair isolates what the cut costs.
    LongCommand,
    /// An open `/bg` detail overlay on a running shell job, redrawn with fresh
    /// tail output lines through the normal overlay layout path.
    BackgroundJobDetail,
}

fn bench_model_catalog(generation: usize) -> BTreeMap<String, ModelDescriptor> {
    const MODELS: usize = 342;
    const VENDORS: usize = 12;
    let providers = ["openrouter", "opencode", "opencode-go", "lmstudio"];
    let retained = if generation == 0 { MODELS } else { MODELS - 1 };
    let mut models = (0..retained)
        .map(|index| {
            let provider = providers[index % providers.len()];
            let wire_model = format!("vendor-{:02}/model-{index:03}", index % VENDORS);
            let id = format!("{provider}/{wire_model}");
            (
                id.clone(),
                ModelDescriptor {
                    id,
                    provider: provider.into(),
                    wire_model,
                    display_name: Some(format!(
                        "Vendor {:02}: Model {index:03} (catalog {generation})",
                        index % VENDORS
                    )),
                    max_context_size: Some(128_000),
                    ..Default::default()
                },
            )
        })
        .collect::<BTreeMap<_, _>>();
    if generation > 0 {
        let id = "openrouter/refresh/new-model".to_string();
        models.insert(
            id.clone(),
            ModelDescriptor {
                id,
                provider: "openrouter".to_string(),
                wire_model: "refresh/new-model".to_string(),
                display_name: Some("Refresh-added model".to_string()),
                max_context_size: Some(128_000),
                ..Default::default()
            },
        );
    }
    models
}

/// The report a completed Ctrl+R publishes for [`bench_model_catalog`].
///
/// The picker now annotates the rows a refresh produced and dates the catalog
/// from the provider timestamps, so a workload that only swapped the catalog
/// stopped covering what a post-refresh frame actually does: a delta lookup per
/// visible row, and the tab-row freshness measured against the clock.
fn bench_refresh_report(catalog: &BTreeMap<String, ModelDescriptor>) -> RefreshReport {
    let providers = ["openrouter", "opencode", "opencode-go", "lmstudio"];
    let checked_at = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_secs())
        .saturating_sub(300);
    let mut cache = ModelsFile::default();
    for provider in providers {
        cache
            .provider_checked_at
            .insert(provider.to_string(), checked_at);
        cache.providers.entry(provider.to_string()).or_default();
    }
    // A real refresh restates the whole catalog: every id it re-observed is a
    // set member the visible rows are looked up against.
    let mut summary = SyncSummary {
        complete: true,
        ..SyncSummary::default()
    };
    for id in catalog.keys() {
        if id.ends_with("refresh/new-model") {
            summary.added.insert(id.clone());
        } else {
            summary.updated.insert(id.clone());
        }
    }
    RefreshReport {
        cache,
        outcomes: providers
            .iter()
            .map(|provider| ProviderOutcome {
                provider: (*provider).to_string(),
                status: ProviderRefreshStatus::Updated(summary.clone()),
                issues: Vec::new(),
            })
            .collect(),
        metadata: MetadataStatus::Fresh,
        cache_write: CacheWriteStatus::Saved,
        generation: 0,
        // The workload models a completed Ctrl+R, which is the case that also
        // cements transcript rows; an automatic sweep would measure less.
        reason: RefreshReason::PickerAction,
    }
}

#[derive(Debug, Clone)]
pub struct RenderCase {
    pub screen: Screen,
    pub size: Size,
    pub registry: Arc<CommandRegistry>,
    workload: Workload,
}

impl RenderCase {
    pub fn new(
        workload: Workload,
        layout: UiLayout,
        size: Size,
        registry: Arc<CommandRegistry>,
    ) -> Self {
        let mut screen = Screen::new();
        screen.set_layout(layout);
        match workload {
            Workload::Keystroke => {
                screen.on_text_chunk("A stable live answer above the input.".repeat(4));
                set_input_with_registry(&mut screen, "hello worl".to_string(), &registry);
                let facts =
                    AvailabilityFacts::new(screen.turn().is_busy(), screen.turn().is_cancelling());
                screen
                    .composer_mut()
                    .push_char_with_registry('d', &registry, facts);
            }
            Workload::PaletteSearch => {
                set_input_with_registry(&mut screen, "/t", &registry);
            }
            Workload::BracketedPaste => {
                set_input_with_registry(&mut screen, BRACKETED_PASTE_TEXT.to_string(), &registry);
            }
            Workload::PromptHistory => {}
            Workload::ExitConfirmation => {
                set_input_with_registry(&mut screen, "/theme", &registry);
                screen.composer_mut().arm_exit_confirmation(
                    std::time::Instant::now() + std::time::Duration::from_secs(60),
                );
            }
            Workload::WrappedComposer => {
                screen.on_text_chunk("A stable live answer above the input.".repeat(4));
                // Explicit newlines and a long unbroken token: the two ways a
                // composer grows past one row.
                set_input_with_registry(
                    &mut screen,
                    concat!(
                        "rewrite the caret derivation so it follows the last row:\n",
                        "  - the composer owns the wrap\n",
                        "  - the view only clamps to the viewport\n",
                        "see pluto-cli/src/ui/components/input.rs::render_input_box",
                    )
                    .to_string(),
                    &registry,
                );
                let facts =
                    AvailabilityFacts::new(screen.turn().is_busy(), screen.turn().is_cancelling());
                screen
                    .composer_mut()
                    .push_char_with_registry('!', &registry, facts);
            }
            Workload::PendingSteers => {
                set_input_with_registry(&mut screen, "initial operation", &registry);
                screen.submit_input();
                for index in 0..pluto_engine::agent::MAX_PENDING_STEERS {
                    set_input_with_registry(
                        &mut screen,
                        format!(
                            "pending steering message {index}: {}",
                            "production-sized guidance ".repeat(8)
                        ),
                        &registry,
                    );
                    screen.submit_steer();
                }
                set_input_with_registry(
                    &mut screen,
                    "draft while the pending steers wait",
                    &registry,
                );
            }
            Workload::StreamingMarkdown => {
                set_input_with_registry(&mut screen, "render markdown".to_string(), &registry);
                screen.submit_input();
                screen.on_text_chunk(
                    "## Report\n\n| backend | latency |\n|---|---:|\n| sqlite | 90µs |\n"
                        .repeat(8)
                        + "\n```rust\nfn measure() -> Result<u64, Error> {\n    let value = 42;\n    Ok(value)\n}\n```\n",
                );
            }
            Workload::BusyPhases => {
                screen.set_model("anthropic/claude-opus-5".into());
                set_input_with_registry(&mut screen, "profile phased live rendering", &registry);
                screen.submit_input();
                screen.turn_mut().set_tick(163);
                screen.on_reasoning_chunk(
                    "Inspecting the workspace before composing the answer.\n".repeat(12),
                );
                screen.turn_mut().set_tick(175);
            }
            Workload::ChildrenWait => {
                screen.set_activity_detail(ActivityDetail::Compact);
                screen.set_model("anthropic/claude-opus-5".into());
                seed_subagent_renderer_workload(&mut screen);
                set_input_with_registry(
                    &mut screen,
                    "profile waiting for child outcomes",
                    &registry,
                );
                screen.submit_input();
                screen.on_event(AgentEvent::TextChunk(
                    "The root answer is ready while its children finish.".into(),
                ));
                screen.on_event(AgentEvent::ChildrenWaitStarted);
                screen.turn_mut().set_tick(20_225);
            }
            Workload::FileToolPreparation => {
                screen.set_activity_detail(ActivityDetail::Compact);
                screen.set_model("anthropic/claude-opus-5".into());
                set_input_with_registry(
                    &mut screen,
                    "profile a generated browser shell",
                    &registry,
                );
                screen.submit_input();
                screen.turn_mut().set_tick(163);
                screen.on_event(AgentEvent::ToolCallPreparing {
                    name: "write_file".into(),
                    args_bytes: 1_742,
                });
                screen.turn_mut().set_tick(175);
            }
            Workload::StateBand => {
                screen.set_activity_detail(ActivityDetail::Compact);
                screen.set_model("anthropic/claude-opus-5".into());
                set_input_with_registry(&mut screen, "profile state-band rendering", &registry);
                screen.submit_input();
                screen.on_event(AgentEvent::ToolBatch {
                    issuing_message_id: 1.into(),
                    calls: (0..5)
                        .map(|index| ToolBatchCall {
                            id: format!("bench-state-band-{index}"),
                            name: "read_file".into(),
                        })
                        .collect(),
                });
                for index in 0..5 {
                    screen.on_event(AgentEvent::ToolStarted {
                        id: format!("bench-state-band-{index}"),
                        name: "read_file".into(),
                        args: format!(r#"{{"absolute_path":"src/module_{index}.rs"}}"#),
                    });
                }
                seed_subagent_renderer_workload(&mut screen);
                set_input_with_registry(&mut screen, "draft while the batch runs", &registry);
                screen.turn_mut().set_tick(175);
            }
            Workload::StateBandQuietModel => {
                screen.set_activity_detail(ActivityDetail::Compact);
                screen.set_model("anthropic/claude-opus-5".into());
                set_input_with_registry(&mut screen, "profile a quiet model wait", &registry);
                screen.submit_input();
                screen.turn_mut().set_tick(20_000);
                screen.on_event(AgentEvent::ReasoningChunk(
                    "Checking the next browser implementation step.".into(),
                ));
                screen.turn_mut().set_tick(20_225);
            }
            Workload::TaskList => {
                screen.set_activity_detail(ActivityDetail::Compact);
                set_input_with_registry(&mut screen, "profile task-list rendering", &registry);
                screen.submit_input();
                screen.on_event(AgentEvent::ToolStarted {
                    id: "bench-task-list".into(),
                    name: "update_plan".into(),
                    args: "{}".into(),
                });
                screen.on_event(AgentEvent::ToolResult {
                    id: "bench-task-list".into(),
                    name: "update_plan".into(),
                    output: serde_json::json!({
                        "items": (0..12).map(|index| serde_json::json!({
                            "content": format!("profile task {index}"),
                            "status": if index < 4 { "done" } else if index == 4 { "in_progress" } else { "pending" }
                        })).collect::<Vec<_>>(),
                        "done": 4,
                        "total": 12
                    }).to_string(),
                    status: ToolStatus::Ok,
                });
            }
            Workload::CompactActivityQuietModel => {
                screen.set_activity_detail(ActivityDetail::Compact);
                set_input_with_registry(
                    &mut screen,
                    "profile a quiet compact activity rail",
                    &registry,
                );
                screen.submit_input();
                screen.turn_mut().set_tick(20_000);
                screen.on_event(AgentEvent::ReasoningChunk(
                    "Checking the next browser implementation step.".into(),
                ));
                screen.turn_mut().set_tick(20_100);
                screen.on_event(AgentEvent::ToolStarted {
                    id: "bench-quiet-activity".into(),
                    name: "bash".into(),
                    args: r#"{"command":"node .smoketest/rc9-test.js"}"#.into(),
                });
                screen.turn_mut().set_tick(20_150);
                screen.on_event(AgentEvent::ToolResult {
                    id: "bench-quiet-activity".into(),
                    name: "bash".into(),
                    output: "ok".into(),
                    status: ToolStatus::Ok,
                });
                screen.turn_mut().set_tick(20_225);
            }
            Workload::ToolOutput => {
                screen.on_event(AgentEvent::ToolStarted {
                    id: "bench-tool".into(),
                    name: "bash".into(),
                    args: "cargo test".into(),
                });
                screen.on_event(AgentEvent::ToolResult {
                    id: "bench-tool".into(),
                    name: "bash".into(),
                    output: (0..80)
                        .map(|line| format!("diagnostic line {line}"))
                        .collect::<Vec<_>>()
                        .join("\n"),
                    status: ToolStatus::Ok,
                });
            }
            Workload::SubagentReport => {
                screen.on_event(AgentEvent::ToolStarted {
                    id: "bench-subagent-report".into(),
                    name: "subagent_result".into(),
                    args: r#"{"mode":"all"}"#.into(),
                });
                screen.on_event(AgentEvent::ToolResult {
                    id: "bench-subagent-report".into(),
                    name: "subagent_result".into(),
                    output: subagent_report_output(),
                    status: ToolStatus::Ok,
                });
                screen.on_event(AgentEvent::ToolStarted {
                    id: "bench-awaited-delegate".into(),
                    name: "delegate".into(),
                    args: r#"{"agent":"reviewer","prompt":"Review the report.","mode":"await"}"#
                        .into(),
                });
                screen.on_event(AgentEvent::ToolResult {
                    id: "bench-awaited-delegate".into(),
                    name: "delegate".into(),
                    output: serde_json::json!({
                        "id": "sa_00000000000000000000000000000004",
                        "ordinal": 4,
                        "outcome": {
                            "status": "completed",
                            "summary": "Completed the bounded rendering review.",
                            "changed_files": {
                                "tracked": [],
                                "shared": [],
                                "untracked_writes_possible": false,
                                "truncated": false
                            },
                            "verification": [],
                            "unresolved": [],
                            "truncation": {
                                "summary": false,
                                "verification": false,
                                "unresolved": false
                            }
                        },
                        "reported_input_tokens": 37,
                        "reported_output_tokens": 11,
                        "elapsed_ms": 2_100
                    })
                    .to_string(),
                    status: ToolStatus::Ok,
                });
            }
            Workload::LargeToolCancellation => {
                screen.on_event(AgentEvent::ToolStarted {
                    id: "large-result".into(),
                    name: "bash".into(),
                    args: "produce bounded diagnostics".into(),
                });
                screen.on_event(AgentEvent::ToolResult {
                    id: "large-result".into(),
                    name: "bash".into(),
                    output: (0..2_000)
                        .map(|line| format!("bounded diagnostic line {line}"))
                        .collect::<Vec<_>>()
                        .join("\n"),
                    status: ToolStatus::Ok,
                });
                screen.on_event(AgentEvent::ToolStarted {
                    id: "cancelled-tool".into(),
                    name: "bash".into(),
                    args: "long-running operation".into(),
                });
                screen.on_event(AgentEvent::ToolResult {
                    id: "cancelled-tool".into(),
                    name: "bash".into(),
                    output: "Tool call cancelled because the user interrupted the turn.".into(),
                    status: ToolStatus::Cancelled,
                });
                screen.on_event(AgentEvent::PromptTurnCancelled);
            }
            Workload::BudgetExhausted => {
                set_input_with_registry(
                    &mut screen,
                    "audit every call site".to_string(),
                    &registry,
                );
                screen.submit_input();
                screen.on_event(AgentEvent::ToolStarted {
                    id: "search".into(),
                    name: "search_files".into(),
                    args: r#"{"pattern":"max_turns"}"#.into(),
                });
                screen.on_event(AgentEvent::ToolResult {
                    id: "search".into(),
                    name: "search_files".into(),
                    output: (0..400)
                        .map(|line| format!("pluto-engine/src/agent/runner.rs:{line}: match"))
                        .collect::<Vec<_>>()
                        .join("\n"),
                    status: ToolStatus::Ok,
                });
                screen.on_text_chunk(
                    "I have found the call sites and started rewriting them, but ".to_string(),
                );
                screen.on_event(AgentEvent::BudgetExhausted {
                    kind: BudgetKind::ModelRequests,
                    limit: 800,
                    usage: BudgetUsage {
                        model_requests: 800,
                        active_millis: 3_600_000,
                        tool_calls: 1_240,
                        reported_input_tokens: 4_000_000,
                        reported_output_tokens: 900_000,
                        cached_input_tokens: 3_100_000,
                        cache_write_tokens: 900_000,
                    },
                });
            }
            Workload::Overflow => {
                screen.on_text_chunk(
                    (0..120)
                        .map(|line| format!("overflow transcript row {line}\n"))
                        .collect(),
                );
            }
            Workload::Resize => {
                for index in 0..10_050 {
                    set_input_with_registry(
                        &mut screen,
                        format!("canonical resize history row {index}"),
                        &registry,
                    );
                    screen.submit_input();
                    screen.cement_live();
                }
                set_input_with_registry(
                    &mut screen,
                    "resize while streaming".to_string(),
                    &registry,
                );
                screen.submit_input();
                // A completed first line ensures Resize exercises zen's cached
                // one-row headline as well as transcript's full reasoning
                // window through the same production rendering path.
                screen.on_event(AgentEvent::ReasoningChunk(
                    "## Inspecting active reasoning during resize\n".to_string(),
                ));
                screen.on_event(AgentEvent::ReasoningChunk(
                    "A markdown paragraph that is deliberately reflowed across terminal widths. "
                        .repeat(30),
                ));
            }
            Workload::LargeCementAppend => {
                // Turn 0 begins mid-stream; the cycle driver fires
                // `PromptTurnComplete` and starts the next turn on each iteration,
                // so every consolidated frame hits the non-purge large-cement
                // append path (`FrameDriver::render_explicit`) with the live
                // block shrinking far below its streaming height.
                set_input_with_registry(
                    &mut screen,
                    "benchmark tall answer turn 0".to_string(),
                    &registry,
                );
                screen.submit_input();
                screen.on_text_chunk(tall_answer(0));
            }
            Workload::ToolBatch => {
                // The batch starts mid-flight: the roster announced, every
                // call started, two results already held — so the ordinary
                // normalize/compile stages render the live verbose tool rail
                // with settled and running rows via `Transcript::live_tool_rows`,
                // and the cycle driver settles the rest to cement the group.
                screen.on_event(AgentEvent::ToolBatch {
                    issuing_message_id: 1.into(),
                    calls: batch_roster(TOOL_BATCH_SIZE),
                });
                for index in 0..TOOL_BATCH_SIZE {
                    screen.on_event(AgentEvent::ToolStarted {
                        id: batch_call_id(index),
                        name: "read_file".into(),
                        args: format!("{{\"path\": \"src/module_{index}.rs\"}}"),
                    });
                }
                for index in [3, 0] {
                    screen.on_event(batch_read_result(index));
                }
            }
            Workload::CompactActivity => {
                screen.set_activity_detail(ActivityDetail::Compact);
                screen.on_event(AgentEvent::ReasoningChunk(
                    "Planning the next set of independent checks. ".into(),
                ));
                for index in 0..18 {
                    let name = match index % 4 {
                        0 => "read_file",
                        1 => "search_files",
                        2 => "bash",
                        _ => "list_directory",
                    };
                    let id = format!("compact-{index}");
                    // Each tool is given the argument key it actually receives
                    // in production: a bash call keyed on `path` never reaches
                    // `shell_summary` or the command highlighter, so the
                    // workload would miss the rail's most expensive row.
                    let args = if name == "bash" {
                        format!(
                            r#"{{"command":"cd /workspace && cargo test -p pluto-cli module_{index} 2>&1 | tail -20"}}"#
                        )
                    } else {
                        format!(r#"{{"absolute_path":"src/module_{index}.rs"}}"#)
                    };
                    screen.on_event(AgentEvent::ToolStarted {
                        id: id.clone(),
                        name: name.into(),
                        args,
                    });
                    screen.on_event(AgentEvent::ToolResult {
                        id,
                        name: name.into(),
                        output: format!("result for compact call {index}"),
                        status: ToolStatus::Ok,
                    });
                }
            }
            Workload::CompactReadBurst => {
                screen.set_activity_detail(ActivityDetail::Compact);
                screen.on_event(AgentEvent::ReasoningChunk(
                    "Inspecting the workspace before reporting the result. ".into(),
                ));
                for index in 0..64 {
                    let id = format!("compact-read-{index}");
                    screen.on_event(AgentEvent::ToolStarted {
                        id: id.clone(),
                        name: "read_file".into(),
                        args: format!(
                            r#"{{"absolute_path":"pluto-cli/src/ui/components/file_{index}.rs"}}"#
                        ),
                    });
                    screen.on_event(AgentEvent::ToolResult {
                        id,
                        name: "read_file".into(),
                        output: format!("read result {index}"),
                        status: ToolStatus::Ok,
                    });
                }
            }
            Workload::ThemeSwitch => {
                // Settled history only: nothing is live, because the cost this
                // workload exists to measure is the replay of cemented rows.
                // Every turn carries the roles a palette swap actually
                // recolors — prompt, reasoning, a tool headline and its muted
                // body — so the repaint walks the same render paths a real
                // transcript does, not a wall of plain text.
                for turn in 0..THEME_SWITCH_TURNS {
                    set_input_with_registry(
                        &mut screen,
                        format!("theme switch history turn {turn}"),
                        &registry,
                    );
                    screen.submit_input();
                    screen.cement_live();
                    screen.on_event(AgentEvent::ReasoningChunk(format!(
                        "Weighing the options for step {turn} before acting.\n"
                    )));
                    screen.on_event(AgentEvent::ToolStarted {
                        id: format!("theme-switch-{turn}"),
                        name: "read_file".into(),
                        args: format!("{{\"path\": \"src/module_{turn}.rs\"}}"),
                    });
                    screen.on_event(AgentEvent::ToolResult {
                        id: format!("theme-switch-{turn}"),
                        name: "read_file".into(),
                        output: (0..6)
                            .map(|line| format!("module {turn} source line {line:02}"))
                            .collect::<Vec<_>>()
                            .join("\n"),
                        status: ToolStatus::Ok,
                    });
                    screen.on_text_chunk(format!(
                        "Turn {turn} answer: the file defines the expected symbol.\n"
                    ));
                    screen.on_event(AgentEvent::PromptTurnComplete {
                        response: String::new(),
                    });
                }
            }
            Workload::ModelPicker | Workload::ModelPickerRefresh => {
                // Sized and shaped like a synced catalog, not a hand-written
                // one. `pluto models sync` returns 342 discovered models
                // from OpenRouter alone, under ids of the form
                // `provider/vendor/model`. A few dozen flat ids are an order of
                // magnitude short of that, across every path the picker runs per
                // keystroke: provider tabs, search filtering, and the visible
                // window.
                let models = bench_model_catalog(0);
                screen.set_model("openrouter/vendor-00/model-000".into());
                screen.set_model_catalog(&models);
                screen.open_model_picker();
                if workload == Workload::ModelPickerRefresh {
                    screen.begin_model_refresh();
                }
            }
            Workload::AgentPicker => {
                screen.selection_mut().set_agent_catalog(bench_agents());
                screen.open_agent_picker();
                screen.handle_overlay_key(crate::ui::contract::Key::Char('r'));
            }
            Workload::SessionPicker => {
                // Like the other pickers, a realistic number of selectable
                // rows plus a typed filter, so the workload measures the
                // filtered-list redraw rather than the empty case.
                screen.open_resume_picker(
                    (0..48)
                        .map(|index| {
                            let choice = crate::ui::session_picker::SessionChoice::new(
                                format!("s-{index:03}"),
                                format!("fix the iterated build step {index}"),
                                index,
                            );
                            // Every third row carries a workspace label, so the
                            // measured rows are the mix production renders — a
                            // uniformly unlabelled list would understate the
                            // width each row has to truncate to.
                            if index % 3 == 0 {
                                choice.from_elsewhere("~/dev/worktrees/pluto-feat")
                            } else {
                                choice
                            }
                        })
                        .collect(),
                );
                screen.handle_overlay_key(crate::ui::contract::Key::Char('i'));
            }
            Workload::PlanHandoff => {
                screen.selection_mut().set_agent("plan".to_string());
                screen.on_event(AgentEvent::PromptTurnComplete {
                    response: "## Implementation Plan\n\n1. Update the runtime.\n".to_string(),
                });
            }
            Workload::ProviderSetup => {
                screen.selection_mut().set_provider_catalog(vec![
                    ProviderOption::new("openrouter", "OpenRouter models", true, false),
                    ProviderOption::new("opencode", "OpenCode Zen models", true, false),
                    ProviderOption::new("opencode-go", "OpenCode Go models", true, false),
                ]);
                screen.open_provider_setup();
            }
            Workload::Approval => {
                screen.on_event(AgentEvent::ApprovalRequested {
                    issuing_message_id: pluto_engine::history::MessageId::from(1),
                    request_id: "benchmark-approval".into(),
                    calls: vec![ApprovalCall::new(
                        "benchmark-approval-call",
                        "bash",
                        r#"{"command":"cargo test -p pluto-cli","cwd":"/workspace/pluto"}"#,
                        ApprovalReason::ExplicitHostRequest,
                    )],
                });
            }
            Workload::ExternalApproval => {
                screen.on_event(AgentEvent::ApprovalRequested {
                    issuing_message_id: pluto_engine::history::MessageId::from(1),
                    request_id: "benchmark-external-approval".into(),
                    calls: crate::ui::profile::external_approval_calls(),
                });
            }
            Workload::AutoApproveStatus => {
                screen.set_auto_approve(true);
                screen.set_model("provider/model".into());
            }
            Workload::SubagentOccupancy => {
                let hidden: [String; 0] = [];
                screen
                    .statusline_state_mut()
                    .set_config(StatusLineConfig::from_labels_with_order(
                        Some(&hidden),
                        None,
                    ));
                let capacity = SubagentOccupancySnapshot::default().capacity;
                screen.update_subagent_occupancy(SubagentOccupancySnapshot {
                    capacity,
                    operation_owned: capacity.min(2),
                });
            }
            Workload::FileMutation => {
                screen.on_event(AgentEvent::ToolStarted {
                    id: "bench-mutation".into(),
                    name: "write_file".into(),
                    args: r#"{"absolute_path":"pluto-cli/src/ui/toolview.rs"}"#.into(),
                });
                screen.on_event(AgentEvent::ToolResult {
                    id: "bench-mutation".into(),
                    name: "write_file".into(),
                    output: mutation_report(),
                    status: ToolStatus::Ok,
                });
            }
            Workload::DirectoryListing => {
                screen.on_event(AgentEvent::ToolStarted {
                    id: "bench-listing".into(),
                    name: "list_directory".into(),
                    args: r#"{"absolute_path":"pluto-cli/src/ui"}"#.into(),
                });
                screen.on_event(AgentEvent::ToolResult {
                    id: "bench-listing".into(),
                    name: "list_directory".into(),
                    output: directory_listing(),
                    status: ToolStatus::Ok,
                });
            }
            Workload::LongCommand => {
                let args = format!(r#"{{"command":"{}"}}"#, long_command());
                screen.on_event(AgentEvent::ToolStarted {
                    id: "bench-long-command".into(),
                    name: "bash".into(),
                    args: args.clone(),
                });
                screen.on_event(AgentEvent::ToolResult {
                    id: "bench-long-command".into(),
                    name: "bash".into(),
                    // Two lines: inside the body budget, so the row is truncated
                    // by the headline alone — the case a body-only predicate
                    // misses.
                    output: "src/ui/view.rs:60\nsrc/ui/model.rs:212".into(),
                    status: ToolStatus::Ok,
                });
            }
            Workload::BackgroundJobDetail => {
                screen.open_background_jobs(bench_background_snapshot(0));
                let effects = screen.handle_overlay_key(crate::ui::contract::Key::Enter);
                debug_assert!(!effects.is_empty());
            }
        }
        Self {
            screen,
            size,
            registry,
            workload,
        }
    }
}

fn bench_background_snapshot(seq: u64) -> pluto_engine::tools::BackgroundUiSnapshot {
    use pluto_engine::tools::{
        BackgroundJobDetail, BackgroundJobSummary, BackgroundOutputLine, BackgroundTaskStatus,
        BackgroundUiSnapshot,
    };
    let task_id = "bg_00000000000000000000000000000001".to_string();
    let summary = BackgroundJobSummary {
        task_id: task_id.clone(),
        status: BackgroundTaskStatus::Running,
        owner: "root".to_string(),
        command_preview: "cd ~/dev/nawa; caffeinate -i python3 nawa.py final".to_string(),
        started_at: Instant::now() - Duration::from_secs(1924),
        ended_at: None,
        exit_code: None,
        signal: None,
        is_active: true,
    };
    BackgroundUiSnapshot {
        jobs: vec![summary.clone()],
        detail: Some(BackgroundJobDetail {
            summary,
            command: "cd ~/dev/nawa; N=baa-baa-black-sheep-northern-little-baskets; echo '- 2026-12-27: the person said yes to the final on Runpod.' >> projects/$N/notes.md; caffeinate -i python3 nawa.py final $N --runpod 0.89 2>&1".to_string(),
            command_truncated: false,
            lines: (0..10)
                .map(|i| BackgroundOutputLine {
                    elapsed_secs: 1390 + (i as u64 * 64),
                    text: format!("rendering, {} of 2719 are here", 1401 + seq * 10 + i as u64),
                })
                .collect(),
            has_more_lines: true,
            detail: None,
        }),
    }
}

fn new_background_detail_cycle(mut case: RenderCase) -> usize {
    debug_assert!(case.screen.background_detail_active());
    let compiler = FrameCompiler::new(Theme::dark());
    let mut driver = FrameDriver::new(VirtualTerminal::new(case.size.width, case.size.height));
    let previous = RenderFrame::default();
    let content_width = inline_content_width(case.size.width)
        .expect("benchmark widths have an inline content column");
    let normalized = view::layout_with_registry(
        &case.screen,
        content_width,
        case.size.height,
        compiler.theme(),
        &case.registry,
    );
    let first_frame = compiler.compile_layout(normalized, case.size);
    driver
        .render(&first_frame, &previous)
        .expect("initial background detail frame")
        .expect_drawn();
    let mut previous_overlay = first_frame;
    let mut rows = 0usize;
    for seq in 1..=16u64 {
        case.screen
            .update_background_jobs_snapshot(bench_background_snapshot(seq));
        let layout = view::layout_with_registry(
            &case.screen,
            content_width,
            case.size.height,
            compiler.theme(),
            &case.registry,
        );
        rows += 1;
        let next = compiler.compile_layout(layout, case.size);
        driver
            .render(&next, &previous_overlay)
            .expect("virtual background detail redraw")
            .expect_drawn();
        previous_overlay = next;
    }
    rows
}

pub fn normalize(case: &mut RenderCase) -> usize {
    let width = inline_content_width(case.size.width)
        .expect("benchmark widths have an inline content column");
    let frame = view::normalize_with_registry(
        &mut case.screen,
        &Theme::dark(),
        width,
        case.size.height,
        &case.registry,
    );
    frame.lines.len()
}

pub fn normalized_layout(case: &RenderCase) -> view::Frame {
    let compiler = FrameCompiler::new(Theme::dark());
    let width = inline_content_width(case.size.width)
        .expect("benchmark widths have an inline content column");
    view::layout_with_registry(
        &case.screen,
        width,
        case.size.height,
        compiler.theme(),
        &case.registry,
    )
}

pub fn compile(layout: view::Frame, size: Size) -> RenderFrame {
    FrameCompiler::new(Theme::dark()).compile_layout(layout, size)
}

pub fn plan(frame: &RenderFrame) -> usize {
    let plan = plan_scrollback(frame, EmissionState::default());
    plan.append.len() + plan.live_tail.len()
}

pub fn new_end_to_end(mut case: RenderCase) -> usize {
    if case.workload == Workload::BracketedPaste {
        return new_bracketed_paste_cycle(
            case.registry,
            case.screen.statusline_state().layout(),
            case.size,
        );
    }
    if case.workload == Workload::PromptHistory {
        return new_prompt_history_cycle(
            case.registry,
            case.screen.statusline_state().layout(),
            case.size,
        );
    }
    if case.workload == Workload::Resize {
        return new_resize_cycle(case);
    }
    if case.workload == Workload::LargeCementAppend {
        return new_large_cement_append_cycle(case);
    }
    if case.workload == Workload::ToolBatch {
        return new_tool_batch_cycle(case);
    }
    if case.workload == Workload::ThemeSwitch {
        return new_theme_switch_cycle(case);
    }
    if case.workload == Workload::SubagentOccupancy {
        return new_subagent_occupancy_cycle(case);
    }
    if case.workload == Workload::ChildrenWait {
        return new_children_wait_cycle(case);
    }
    if case.workload == Workload::BackgroundJobDetail {
        return new_background_detail_cycle(case);
    }
    let compiler = FrameCompiler::new(Theme::dark());
    let mut driver = FrameDriver::new(VirtualTerminal::new(case.size.width, case.size.height));
    let previous = RenderFrame::default();
    let content_width = inline_content_width(case.size.width)
        .expect("benchmark widths have an inline content column");
    let normalized = view::normalize_with_registry(
        &mut case.screen,
        compiler.theme(),
        content_width,
        case.size.height,
        &case.registry,
    );
    let frame = compiler.compile_layout(normalized, case.size);
    driver
        .render(&frame, &previous)
        .expect("virtual frame driver")
        .expect_drawn();
    if matches!(
        case.workload,
        Workload::ModelPicker | Workload::ModelPickerRefresh
    ) {
        let mut previous_overlay = frame.clone();
        if case.workload == Workload::ModelPickerRefresh {
            // The first redraw observes the loading state and changed catalog
            // together, which is the expensive path after refresh completion
            // while the picker remains open.
            let catalog = bench_model_catalog(1);
            case.screen.set_model_catalog(&catalog);
            case.screen
                .note_model_refresh(&bench_refresh_report(&catalog));
        }
        for character in "model".chars() {
            let _ = case
                .screen
                .handle_overlay_key(crate::ui::contract::Key::Char(character));
            let layout = view::layout_with_registry(
                &case.screen,
                content_width,
                case.size.height,
                compiler.theme(),
                &case.registry,
            );
            let next = compiler.compile_layout(layout, case.size);
            driver
                .render(&next, &previous_overlay)
                .expect("virtual inline overlay redraw")
                .expect_drawn();
            previous_overlay = next;
        }
    }
    if case.workload == Workload::ProviderSetup {
        let mut previous_overlay = frame.clone();
        for key in std::iter::once(crate::ui::contract::Key::Enter).chain(
            "sk-profile-provider-key"
                .chars()
                .map(crate::ui::contract::Key::Char),
        ) {
            let _ = case.screen.handle_overlay_key(key);
            let layout = view::layout_with_registry(
                &case.screen,
                content_width,
                case.size.height,
                compiler.theme(),
                &case.registry,
            );
            let next = compiler.compile_layout(layout, case.size);
            driver
                .render(&next, &previous_overlay)
                .expect("virtual provider setup redraw")
                .expect_drawn();
            previous_overlay = next;
        }
    }
    if case.workload == Workload::PlanHandoff {
        let mut previous_overlay = frame.clone();
        for key in [
            crate::ui::contract::Key::Down,
            crate::ui::contract::Key::Up,
            crate::ui::contract::Key::Esc,
        ] {
            let _ = case.screen.handle_overlay_key(key);
            let layout = view::layout_with_registry(
                &case.screen,
                content_width,
                case.size.height,
                compiler.theme(),
                &case.registry,
            );
            let next = compiler.compile_layout(layout, case.size);
            driver
                .render(&next, &previous_overlay)
                .expect("virtual plan handoff redraw")
                .expect_drawn();
            previous_overlay = next;
        }
    }
    if matches!(
        case.workload,
        Workload::Approval | Workload::ExternalApproval
    ) {
        let mut previous_approval = frame.clone();
        for key in [
            crate::ui::contract::Key::Down,
            crate::ui::contract::Key::Down,
            crate::ui::contract::Key::Up,
            crate::ui::contract::Key::Down,
        ] {
            if let Some(approval) = case.screen.modals_mut().approval_mut() {
                approval.move_selection(match key {
                    crate::ui::contract::Key::Up => -1,
                    crate::ui::contract::Key::Down => 1,
                    _ => 0,
                });
            }
            let layout = view::layout_with_registry(
                &case.screen,
                content_width,
                case.size.height,
                compiler.theme(),
                &case.registry,
            );
            let next = compiler.compile_layout(layout, case.size);
            driver
                .render(&next, &previous_approval)
                .expect("virtual approval palette redraw")
                .expect_drawn();
            previous_approval = next;
        }
    }
    driver.backend().scrollback_lines().len() + driver.backend().visible_lines().len()
}

const BRACKETED_PASTE_TEXT: &str = concat!(
    "// A multiline paste should arrive as one reducer event.\n",
    "fn pasted_source() -> &'static str {\n",
    "    \"literal newlines stay intact\"\n",
    "}\n",
);

fn new_bracketed_paste_cycle(
    registry: Arc<CommandRegistry>,
    layout: UiLayout,
    size: Size,
) -> usize {
    let mut state = UiState::new(registry);
    state.apply_config(ConfigDefaults {
        layout: Some(layout),
        ..ConfigDefaults::default()
    });
    assert!(
        state
            .reduce(UiEvent::Paste(BRACKETED_PASTE_TEXT.to_owned()))
            .is_empty(),
        "composer paste should only mutate UI state"
    );

    let compiler = FrameCompiler::new(Theme::dark());
    let frame = compiler.compile_layout(
        state.render_frame(compiler.theme(), size.width, size.height),
        size,
    );
    let mut driver = FrameDriver::new(VirtualTerminal::new(size.width, size.height));
    driver
        .render(&frame, &RenderFrame::default())
        .expect("virtual frame driver")
        .expect_drawn();
    driver.backend().scrollback_lines().len() + driver.backend().visible_lines().len()
}

fn new_prompt_history_cycle(registry: Arc<CommandRegistry>, layout: UiLayout, size: Size) -> usize {
    let mut state = UiState::new(registry);
    state.apply_config(ConfigDefaults {
        layout: Some(layout),
        ..ConfigDefaults::default()
    });
    let compiler = FrameCompiler::new(Theme::dark());
    let mut driver = FrameDriver::new(VirtualTerminal::new(size.width, size.height));
    let mut previous = RenderFrame::default();

    let mut repaint = |state: &mut UiState, previous: &mut RenderFrame| {
        let frame = compiler.compile_layout(
            state.render_frame(compiler.theme(), size.width, size.height),
            size,
        );
        driver
            .render(&frame, previous)
            .expect("virtual prompt-history frame")
            .expect_drawn();
        *previous = frame;
    };

    for prompt in ["first prompt", "second prompt"] {
        for character in prompt.chars() {
            drop(state.reduce(UiEvent::Key(Key::Char(character))));
            repaint(&mut state, &mut previous);
        }
        drop(state.reduce(UiEvent::Key(Key::Enter)));
        repaint(&mut state, &mut previous);
        drop(state.reduce(UiEvent::App(PlutoEvent::Agent(
            AgentEvent::PromptTurnComplete {
                response: String::new(),
            },
        ))));
        repaint(&mut state, &mut previous);
    }

    for character in "unsent draft".chars() {
        drop(state.reduce(UiEvent::Key(Key::Char(character))));
        repaint(&mut state, &mut previous);
    }
    for key in [Key::Up, Key::Up, Key::Down, Key::Down] {
        drop(state.reduce(UiEvent::Key(key)));
        repaint(&mut state, &mut previous);
    }

    driver.backend().scrollback_lines().len() + driver.backend().visible_lines().len()
}

fn reflow_layout(
    screen: &mut Screen,
    compiler: &FrameCompiler,
    registry: &CommandRegistry,
    size: Size,
) -> (view::Frame, EmissionState) {
    let content_width =
        inline_content_width(size.width).expect("benchmark widths have an inline content column");
    let mut live = view::normalize_live_with_registry(
        screen,
        compiler.theme(),
        content_width,
        size.height,
        registry,
    );
    let (mut history, emission, _, _) =
        view::render_history_tail(screen, content_width, compiler.theme(), Some(10_000));
    history.append(&mut live.lines);
    live.lines = history;
    (live, emission)
}

fn resize_preview(
    screen: &Screen,
    compiler: &FrameCompiler,
    registry: &CommandRegistry,
    size: Size,
) -> RenderFrame {
    let content_width =
        inline_content_width(size.width).expect("benchmark widths have an inline content column");
    let layout = view::layout_live_with_registry(
        screen,
        content_width,
        size.height,
        compiler.theme(),
        registry,
    );
    compiler.compile_layout(layout, size)
}

fn resize_sizes(final_size: Size) -> [Size; 3] {
    [
        Size::new(
            final_size.width.saturating_div(2).max(10),
            final_size.height,
        ),
        Size::new(
            final_size.width.saturating_mul(2).max(10),
            final_size.height.saturating_div(2).max(2),
        ),
        final_size,
    ]
}

fn new_resize_cycle(mut case: RenderCase) -> usize {
    let compiler = FrameCompiler::new(Theme::dark());
    let mut driver = FrameDriver::with_viewport(
        VirtualTerminal::new(case.size.width, case.size.height),
        case.size,
        Position::new(0, 0),
    );
    let mut previous = RenderFrame::default();

    for size in resize_sizes(case.size) {
        driver.backend_mut().resize(size.width, size.height);
        let preview = resize_preview(&case.screen, &compiler, &case.registry, size);
        driver
            .render_with_intent(&preview, &previous, RenderIntent::ResizePreview)
            .expect("virtual new resize preview")
            .expect_drawn();
        previous = preview;
    }

    let (settled, emission) = reflow_layout(&mut case.screen, &compiler, &case.registry, case.size);
    let settled = compiler.compile_layout(settled, case.size);
    driver
        .render_reflow_with_emission(&settled, emission, ReplayScope::Complete)
        .expect("virtual new settled reflow");
    case.screen.on_event(AgentEvent::PromptTurnComplete {
        response: String::new(),
    });
    let (consolidated, emission) =
        reflow_layout(&mut case.screen, &compiler, &case.registry, case.size);
    let consolidated = compiler.compile_layout(consolidated, case.size);
    driver
        .render_reflow_with_emission(&consolidated, emission, ReplayScope::Complete)
        .expect("virtual new post-stream reflow");
    driver.backend().scrollback_lines().len() + driver.backend().visible_lines().len()
}

/// Turns of settled history for [`Workload::ThemeSwitch`]. Each turn cements
/// four blocks, so this is a transcript several screens deep at every benchmark
/// size — enough that the replay dominates the measurement — while staying far
/// under `resize_reflow_max_rows`, where the cap, not the theme swap, would
/// decide how much is redrawn.
const THEME_SWITCH_TURNS: usize = 150;

/// Repaint an entire settled transcript under a new palette, the way
/// `ActiveRenderer::set_theme` does: swap the compiler's theme, then take the
/// immediate-reflow path it schedules. There is no preview stage and no size
/// change — a theme swap has neither.
fn new_theme_switch_cycle(mut case: RenderCase) -> usize {
    let mut compiler = FrameCompiler::new(Theme::dark());
    let mut driver = FrameDriver::with_viewport(
        VirtualTerminal::new(case.size.width, case.size.height),
        case.size,
        Position::new(0, 0),
    );

    // Establish the pre-switch terminal state through the ordinary append path,
    // so the replay measured below is genuinely revising rows already emitted.
    let content_width = inline_content_width(case.size.width)
        .expect("benchmark widths have an inline content column");
    let settled = view::normalize_with_registry(
        &mut case.screen,
        compiler.theme(),
        content_width,
        case.size.height,
        &case.registry,
    );
    let settled = compiler.compile_layout(settled, case.size);
    driver
        .render(&settled, &RenderFrame::default())
        .expect("virtual new pre-switch append")
        .expect_drawn();

    compiler.set_theme(Theme::light());
    let (repainted, emission) =
        reflow_layout(&mut case.screen, &compiler, &case.registry, case.size);
    let repainted = compiler.compile_layout(repainted, case.size);
    driver
        .render_reflow_with_emission(&repainted, emission, ReplayScope::Complete)
        .expect("virtual new theme repaint");
    driver.backend().scrollback_lines().len() + driver.backend().visible_lines().len()
}

/// The batch size for [`Workload::ToolBatch`]: comfortably over
/// `toolview::GROUP_MIN`, with a body per call realistic enough for the
/// cemented group to wrap a target line.
const TOOL_BATCH_SIZE: usize = 6;

fn batch_call_id(index: usize) -> String {
    format!("batch-{index}")
}

fn batch_roster(count: usize) -> Vec<ToolBatchCall> {
    (0..count)
        .map(|index| ToolBatchCall {
            id: batch_call_id(index),
            name: "read_file".into(),
        })
        .collect()
}

fn batch_read_result(index: usize) -> AgentEvent {
    AgentEvent::ToolResult {
        id: batch_call_id(index),
        name: "read_file".into(),
        output: (0..12)
            .map(|line| format!("module {index} source line {line:02}"))
            .collect::<Vec<_>>()
            .join("\n"),
        status: ToolStatus::Ok,
    }
}

/// A `list_directory` result as the engine's `Listing` serializes one. Long
/// enough that deserializing it is not free — the per-frame truncation check
/// parses this for every cemented listing on every frame.
fn directory_listing() -> String {
    let entries: Vec<String> = (0..80)
        .map(|entry| format!("pluto-cli/src/ui/component_{entry}.rs\t{}", entry * 137))
        .collect();
    serde_json::json!({
        "entries": entries, "directories": 0, "files": 80, "truncated": false
    })
    .to_string()
}

/// A completed collection report with several summaries past the collapsed
/// column limit, exercising clipping through the production event path.
fn subagent_report_output() -> String {
    let finished = (1..=3)
        .map(|ordinal| {
            serde_json::json!([
                format!("sa_{ordinal:032x}"),
                {
                    "status": "completed",
                    "summary": format!(
                        "Reviewed the execution path and verified the relevant behavior. {}",
                        "Checked the reducer, renderer, and retained child snapshot. ".repeat(5)
                    ),
                    "changed_files": {
                        "tracked": ["pluto-cli/src/ui/subagents.rs"],
                        "shared": [],
                        "untracked_writes_possible": false,
                        "truncated": false
                    },
                    "verification": [],
                    "unresolved": [],
                    "truncation": {
                        "summary": false,
                        "verification": false,
                        "unresolved": false
                    }
                }
            ])
        })
        .collect::<Vec<_>>();
    serde_json::json!({
        "finished": finished,
        "pending": [],
        "failed": [],
        "timed_out": false
    })
    .to_string()
}

/// A shell command past `toolview::MAX_TARGET_COLUMNS`, shaped like the ones
/// that motivated the cut: a `cd`, a pipeline, and enough paths that the
/// interesting flag sits well past the column budget.
fn long_command() -> String {
    let paths: Vec<String> = (0..8)
        .map(|module| format!("pluto-cli/src/ui/component_{module}.rs"))
        .collect();
    format!(
        "cd /workspace/pluto && grep -n 'fn render' {} | head -40",
        paths.join(" ")
    )
}

/// The `mutation_report` JSON a `write_file` returns, shaped like the engine's
/// (`pluto_engine::tools::diff`): four hunks of context, deletions and
/// insertions, starting far enough into the file that the gutter is several
/// columns wide. Forty rows, all of which now render — a mutation has no body
/// budget — so the workload walks and numbers the whole diff, as production
/// does.
fn mutation_report() -> String {
    let mut diff = String::new();
    for hunk in 0..4 {
        let start = 120 + hunk * 90;
        diff.push_str(&format!("@@ -{start},7 +{start},8 @@\n"));
        for line in 0..3 {
            diff.push_str(&format!(" context row {line} of hunk {hunk}\n"));
        }
        diff.push_str(&format!("-let removed = hunk_{hunk}();\n"));
        diff.push_str(&format!("+let inserted = hunk_{hunk}(width, theme);\n"));
        diff.push_str(&format!("+let also_inserted = hunk_{hunk}();\n"));
        for line in 3..6 {
            diff.push_str(&format!(" context row {line} of hunk {hunk}\n"));
        }
    }
    serde_json::json!({
        "operation": "edit",
        "path": "pluto-cli/src/ui/toolview.rs",
        "final_size": 4_096,
        "sha256": "0".repeat(64),
        "lines_added": 8,
        "lines_removed": 4,
        "diff": diff.trim_end(),
        "diff_truncated": false,
    })
    .to_string()
}

/// A tall markdown answer: enough rows to span most of the benchmark
/// terminal while streaming, so cementing it at `PromptTurnComplete` is a large
/// append that shrinks the live block back to composer + status.
fn tall_answer(turn: usize) -> String {
    (0..48)
        .map(|line| format!("turn {turn} answer row {line:02}: lorem ipsum dolor sit amet\n"))
        .collect()
}

/// Drives the batch workload through its two render states on the ordinary
/// non-purge path: first the mid-batch frame (live rail with held results
/// already marked `✓`), then the remaining results — whose final `ToolResult`
/// triggers `Transcript::flush_batch` and cements the group — and its frame.
fn new_tool_batch_cycle(mut case: RenderCase) -> usize {
    let compiler = FrameCompiler::new(Theme::dark());
    let mut driver = FrameDriver::new(VirtualTerminal::new(case.size.width, case.size.height));
    let content_width = inline_content_width(case.size.width)
        .expect("benchmark widths have an inline content column");
    let mut previous = RenderFrame::default();

    let mut render = |case: &mut RenderCase, previous: &mut RenderFrame| {
        let layout = view::normalize_with_registry(
            &mut case.screen,
            compiler.theme(),
            content_width,
            case.size.height,
            &case.registry,
        );
        let frame = compiler.compile_layout(layout, case.size);
        driver
            .render(&frame, previous)
            .expect("virtual new tool batch")
            .expect_drawn();
        *previous = frame;
    };

    // Mid-batch: the live rail over held and running calls. Two results were
    // already held by the constructor; settle the rest in completion order,
    // so the final result flushes the roster and cements the group in order.
    render(&mut case, &mut previous);
    for index in [1, 4, 2, 5] {
        case.screen.on_event(batch_read_result(index));
        render(&mut case, &mut previous);
    }
    case.screen.on_event(AgentEvent::PromptTurnComplete {
        response: String::new(),
    });
    render(&mut case, &mut previous);
    driver.backend().scrollback_lines().len() + driver.backend().visible_lines().len()
}

/// Repaint the production status line as admission moves between empty, owned,
/// and detached child sets while its preference remains hidden.
fn new_subagent_occupancy_cycle(mut case: RenderCase) -> usize {
    let compiler = FrameCompiler::new(Theme::dark());
    let mut driver = FrameDriver::new(VirtualTerminal::new(case.size.width, case.size.height));
    let content_width = inline_content_width(case.size.width)
        .expect("benchmark widths have an inline content column");
    let mut previous = RenderFrame::default();
    let capacity = SubagentOccupancySnapshot::default().capacity;

    for total in 0..=capacity {
        case.screen
            .update_subagent_occupancy(SubagentOccupancySnapshot {
                capacity,
                operation_owned: total,
            });
        let layout = view::normalize_with_registry(
            &mut case.screen,
            compiler.theme(),
            content_width,
            case.size.height,
            &case.registry,
        );
        let frame = compiler.compile_layout(layout, case.size);
        driver
            .render(&frame, &previous)
            .expect("virtual subagent occupancy frame")
            .expect_drawn();
        previous = frame;
    }
    driver.backend().scrollback_lines().len() + driver.backend().visible_lines().len()
}

/// Repaint the owned-child wait, the model connection that follows it, and
/// the resumed answer through the ordinary append path.
fn new_children_wait_cycle(mut case: RenderCase) -> usize {
    let compiler = FrameCompiler::new(Theme::dark());
    let mut driver = FrameDriver::new(VirtualTerminal::new(case.size.width, case.size.height));
    let content_width = inline_content_width(case.size.width)
        .expect("benchmark widths have an inline content column");
    let mut previous = RenderFrame::default();

    let mut render = |case: &mut RenderCase, previous: &mut RenderFrame| {
        let layout = view::normalize_with_registry(
            &mut case.screen,
            compiler.theme(),
            content_width,
            case.size.height,
            &case.registry,
        );
        let frame = compiler.compile_layout(layout, case.size);
        driver
            .render(&frame, previous)
            .expect("virtual children-wait frame")
            .expect_drawn();
        *previous = frame;
    };

    render(&mut case, &mut previous);
    case.screen.on_event(AgentEvent::ChildrenWaitEnded);
    render(&mut case, &mut previous);
    case.screen.on_event(AgentEvent::TextChunk(
        "The model resumed with its answer.".into(),
    ));
    render(&mut case, &mut previous);
    case.screen.on_event(AgentEvent::PromptTurnComplete {
        response: "The model resumed with its answer.".into(),
    });
    render(&mut case, &mut previous);

    driver.backend().scrollback_lines().len() + driver.backend().visible_lines().len()
}

/// Drives repeated turn cycles — stream a tall answer, `PromptTurnComplete`, next
/// prompt — through the ordinary non-purge render path (`FrameDriver::render`),
/// so each consolidated frame cements a large append while the live block
/// shrinks: the discontinuity case repaired by `driver::cement_inline_rows`.
///
/// Profilers must use the same injected dependencies and public execution
/// paths as production (`VirtualTerminal`, `FrameCompiler`, `view::normalize`,
/// `FrameDriver::render`), with no test-only helpers. Returns the same
/// scrollback + visible row count shape as the other end-to-end workloads.
fn new_large_cement_append_cycle(mut case: RenderCase) -> usize {
    let compiler = FrameCompiler::new(Theme::dark());
    let mut driver = FrameDriver::new(VirtualTerminal::new(case.size.width, case.size.height));
    let content_width = inline_content_width(case.size.width)
        .expect("benchmark widths have an inline content column");
    let mut previous = RenderFrame::default();

    for turn in 0..4 {
        for complete in [false, true] {
            if complete {
                case.screen.on_event(AgentEvent::PromptTurnComplete {
                    response: String::new(),
                });
            }
            let layout = view::normalize_with_registry(
                &mut case.screen,
                compiler.theme(),
                content_width,
                case.size.height,
                &case.registry,
            );
            let frame = compiler.compile_layout(layout, case.size);
            driver
                .render(&frame, &previous)
                .expect("virtual new large-cement append")
                .expect_drawn();
            previous = frame;
        }
        set_input_with_registry(
            &mut case.screen,
            format!("benchmark tall answer turn {}", turn + 1),
            &case.registry,
        );
        case.screen.submit_input();
        case.screen.on_text_chunk(tall_answer(turn + 1));
    }
    driver.backend().scrollback_lines().len() + driver.backend().visible_lines().len()
}

#[cfg(test)]
mod tests {
    use super::{RenderCase, Workload, benchmark_registry, new_end_to_end, normalized_layout};
    use crate::ui::contract::PlutoEvent;
    use crate::ui::frame::ScreenCompile;
    use crate::ui::screen::Screen;
    use crate::ui::screen::statusline::UiLayout;
    use crate::ui::screen::test_api::ScreenTestExt;
    use crate::ui::transcript::{CementedItem, LiveContent};
    use pluto_tui::driver::FrameDriver;
    use pluto_tui::frame::FrameCompiler;
    use pluto_tui::geometry::Size;
    use pluto_tui::render::RenderFrame;
    use pluto_tui::term::{TermOp, VirtualTerminal};
    use pluto_tui::theme::Theme;
    use std::sync::Arc;

    #[test]
    fn model_picker_workload_exercises_inline_live_redraws() {
        let registry = benchmark_registry();
        let rows = new_end_to_end(RenderCase::new(
            Workload::ModelPicker,
            UiLayout::Transcript,
            Size::new(120, 40),
            Arc::clone(&registry),
        ));
        assert!(rows > 0);
    }

    #[test]
    fn model_picker_refresh_workload_exercises_large_catalog_replacement() {
        let registry = benchmark_registry();
        let rows = new_end_to_end(RenderCase::new(
            Workload::ModelPickerRefresh,
            UiLayout::Transcript,
            Size::new(120, 40),
            Arc::clone(&registry),
        ));
        assert!(rows > 0);
    }

    #[test]
    fn bracketed_paste_workload_runs_through_the_production_reducer() {
        let registry = benchmark_registry();
        let rows = new_end_to_end(RenderCase::new(
            Workload::BracketedPaste,
            UiLayout::Transcript,
            Size::new(120, 40),
            registry,
        ));
        assert!(rows > 0);
    }

    #[test]
    fn palette_search_workload_exercises_the_grouped_root_path() {
        let registry = benchmark_registry();
        let rows = new_end_to_end(RenderCase::new(
            Workload::PaletteSearch,
            UiLayout::Transcript,
            Size::new(120, 40),
            registry,
        ));
        assert!(rows > 0);
    }

    #[test]
    fn budget_block_workload_exercises_the_turn_end() {
        let registry = benchmark_registry();
        let rows = new_end_to_end(RenderCase::new(
            Workload::BudgetExhausted,
            UiLayout::Transcript,
            Size::new(120, 40),
            registry,
        ));
        assert!(rows > 0);
    }

    #[test]
    fn busy_phases_workload_exercises_the_busy_renderer() {
        let registry = benchmark_registry();
        let rows = new_end_to_end(RenderCase::new(
            Workload::BusyPhases,
            UiLayout::Transcript,
            Size::new(120, 40),
            registry,
        ));
        assert!(rows > 0);
    }

    #[test]
    fn file_tool_preparation_workload_exercises_the_pre_execution_renderer() {
        let registry = benchmark_registry();
        let rows = new_end_to_end(RenderCase::new(
            Workload::FileToolPreparation,
            UiLayout::Transcript,
            Size::new(120, 40),
            registry,
        ));
        assert!(rows > 0);
    }

    #[test]
    fn state_band_workload_exercises_the_persistent_busy_renderer() {
        let registry = benchmark_registry();
        let rows = new_end_to_end(RenderCase::new(
            Workload::StateBand,
            UiLayout::Transcript,
            Size::new(120, 40),
            registry,
        ));
        assert!(rows > 0);
    }

    #[test]
    fn task_list_workload_exercises_the_persistent_panel() {
        let registry = benchmark_registry();
        let rows = new_end_to_end(RenderCase::new(
            Workload::TaskList,
            UiLayout::Transcript,
            Size::new(120, 40),
            registry,
        ));
        assert!(rows > 0);
    }

    #[test]
    fn state_band_quiet_model_workload_exercises_the_freshness_renderer() {
        let registry = benchmark_registry();
        let rows = new_end_to_end(RenderCase::new(
            Workload::StateBandQuietModel,
            UiLayout::Transcript,
            Size::new(120, 40),
            registry,
        ));
        assert!(rows > 0);
    }

    #[test]
    fn children_wait_workload_renders_owned_children_and_the_resumed_model() {
        let registry = benchmark_registry();
        let case = RenderCase::new(
            Workload::ChildrenWait,
            UiLayout::Transcript,
            Size::new(120, 40),
            Arc::clone(&registry),
        );
        assert_eq!(case.screen.subagents().band_children().count(), 3);
        assert_eq!(
            case.screen.transcript().live(),
            &LiveContent::WaitingChildren
        );
        let waiting = normalized_layout(&case)
            .lines
            .iter()
            .map(|line| line.plain_text())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(waiting.contains("Waiting for subagents"), "{waiting}");
        assert!(new_end_to_end(case) > 0);
    }

    #[test]
    fn compact_activity_quiet_model_workload_exercises_the_static_wait_rail() {
        let registry = benchmark_registry();
        let rows = new_end_to_end(RenderCase::new(
            Workload::CompactActivityQuietModel,
            UiLayout::Transcript,
            Size::new(120, 40),
            registry,
        ));
        assert!(rows > 0);
    }

    #[test]
    fn prompt_history_workload_runs_through_the_production_reducer() {
        let registry = benchmark_registry();
        let rows = new_end_to_end(RenderCase::new(
            Workload::PromptHistory,
            UiLayout::Transcript,
            Size::new(120, 40),
            registry,
        ));
        assert!(rows > 0);
    }

    #[test]
    fn subagent_report_workload_renders_completed_bounded_rows() {
        let registry = benchmark_registry();
        let case = RenderCase::new(
            Workload::SubagentReport,
            UiLayout::Transcript,
            Size::new(120, 40),
            Arc::clone(&registry),
        );
        assert!(case.screen.transcript().cemented().iter().any(|item| {
            matches!(&item.content, LiveContent::ToolComplete { name, .. } if name == "subagent_result")
        }));
        let rendered = normalized_layout(&case)
            .lines
            .iter()
            .map(|line| line.plain_text())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(rendered.contains("ctrl+o to expand"), "{rendered}");
        assert!(rendered.contains("48 tokens · 2s"), "{rendered}");
        assert!(
            !rendered.contains("retained child snapshot"),
            "collapsed reports must use the bounded form: {rendered}"
        );
        assert!(new_end_to_end(case) > 0);
    }

    #[test]
    fn subagent_occupancy_workload_repaints_the_live_status_override() {
        let registry = benchmark_registry();
        for layout in [UiLayout::Transcript, UiLayout::Zen] {
            let case = RenderCase::new(
                Workload::SubagentOccupancy,
                layout,
                Size::new(120, 40),
                Arc::clone(&registry),
            );
            let status = normalized_layout(&case)
                .lines
                .iter()
                .filter(|line| line.region == pluto_tui::render::Region::Status)
                .map(|line| line.plain_text())
                .collect::<Vec<_>>()
                .join(" ");
            assert_eq!(status, "2 subagents · Alt+a list");
            assert!(new_end_to_end(case) > 0);
        }
    }

    #[test]
    fn provider_setup_workload_exercises_masked_key_redraws() {
        let registry = benchmark_registry();
        let rows = new_end_to_end(RenderCase::new(
            Workload::ProviderSetup,
            UiLayout::Transcript,
            Size::new(120, 40),
            Arc::clone(&registry),
        ));
        assert!(rows > 0);
    }

    #[test]
    fn agent_picker_workload_exercises_inline_live_redraws() {
        let registry = benchmark_registry();
        let rows = new_end_to_end(RenderCase::new(
            Workload::AgentPicker,
            UiLayout::Transcript,
            Size::new(120, 40),
            Arc::clone(&registry),
        ));
        assert!(rows > 0);
    }

    #[test]
    fn session_picker_workload_exercises_inline_live_redraws() {
        let registry = benchmark_registry();
        let rows = new_end_to_end(RenderCase::new(
            Workload::SessionPicker,
            UiLayout::Transcript,
            Size::new(120, 40),
            Arc::clone(&registry),
        ));
        assert!(rows > 0);
    }

    #[test]
    fn background_job_detail_workload_redraws_live_overlay_without_touching_scrollback() {
        let registry = benchmark_registry();
        let check = RenderCase::new(
            Workload::BackgroundJobDetail,
            UiLayout::Transcript,
            Size::new(120, 40),
            Arc::clone(&registry),
        );
        assert!(check.screen.background_detail_active());
        let detail_frame = normalized_layout(&check);
        assert!(
            detail_frame
                .lines
                .iter()
                .any(|line| line.plain_text().contains("Runtime:")),
            "benchmark must render detail mode, not the list view"
        );
        let rows = new_end_to_end(check);
        assert!(rows > 0);
        let mut probe = RenderCase::new(
            Workload::BackgroundJobDetail,
            UiLayout::Transcript,
            Size::new(120, 40),
            registry,
        );
        for seq in 0..4 {
            probe
                .screen
                .update_background_jobs_snapshot(super::bench_background_snapshot(seq));
        }
        assert_eq!(probe.screen.transcript().cemented().len(), 0);
    }

    #[test]
    fn plan_handoff_workload_exercises_modal_navigation_and_escape() {
        let registry = benchmark_registry();
        let rows = new_end_to_end(RenderCase::new(
            Workload::PlanHandoff,
            UiLayout::Transcript,
            Size::new(120, 40),
            Arc::clone(&registry),
        ));
        assert!(rows > 0);
    }

    /// Shift+Tab is evaluated on every keystroke dispatch, which makes it a new
    /// recurring hot path. Driven through the production reducer so the
    /// workload measures `reduce_key` -> `cycle_agent` -> effect vector, not a
    /// direct call to the model.
    #[test]
    fn agent_cycling_runs_through_the_production_reducer() {
        let registry = benchmark_registry();
        use crate::ui::contract::Reducer;
        let mut state = crate::ui::state::UiState::new(registry);
        state.set_agent_catalog(super::bench_agents());

        let mut requested = 0usize;
        for _ in 0..16 {
            let effects = state.reduce(crate::ui::contract::UiEvent::Key(
                crate::ui::contract::Key::BackTab,
            ));
            requested += effects
                .iter()
                .filter(|effect| {
                    matches!(
                        effect,
                        crate::ui::contract::UiEffect::RequestAgentSwitch { .. }
                    )
                })
                .count();
            // The engine's acknowledgement is what releases the next request;
            // without it the workload would measure the refusal path only.
            state.reduce(crate::ui::contract::UiEvent::App(PlutoEvent::Agent(
                pluto_engine::agent::AgentEvent::AgentSwitchAccepted {
                    agent: "plan".to_string(),
                },
            )));
            state.reduce(crate::ui::contract::UiEvent::App(PlutoEvent::Agent(
                pluto_engine::agent::AgentEvent::AgentSwitchAccepted {
                    agent: "build".to_string(),
                },
            )));
        }
        assert_eq!(requested, 16);
    }

    #[test]
    fn approval_workloads_exercise_focused_palette_redraws() {
        let registry = benchmark_registry();
        for workload in [Workload::Approval, Workload::ExternalApproval] {
            let rows = new_end_to_end(RenderCase::new(
                workload,
                UiLayout::Transcript,
                Size::new(120, 40),
                Arc::clone(&registry),
            ));
            assert!(rows > 0);
        }
    }

    #[test]
    fn pending_steers_workload_exercises_the_bounded_stack() {
        let registry = benchmark_registry();
        let rows = new_end_to_end(RenderCase::new(
            Workload::PendingSteers,
            UiLayout::Transcript,
            Size::new(120, 40),
            registry,
        ));
        assert!(rows > 0);
    }

    #[test]
    fn compact_activity_workload_exercises_bounded_live_receipts() {
        let registry = benchmark_registry();
        let rows = new_end_to_end(RenderCase::new(
            Workload::CompactActivity,
            UiLayout::Transcript,
            Size::new(120, 40),
            Arc::clone(&registry),
        ));
        assert!(rows > 0);
    }

    #[test]
    fn compact_read_burst_workload_exercises_the_fold_pass() {
        let registry = benchmark_registry();
        let rows = new_end_to_end(RenderCase::new(
            Workload::CompactReadBurst,
            UiLayout::Transcript,
            Size::new(120, 40),
            Arc::clone(&registry),
        ));
        assert!(rows > 0);
    }

    #[test]
    fn auto_approve_status_workload_exercises_the_persistent_indicator() {
        let registry = benchmark_registry();
        let rows = new_end_to_end(RenderCase::new(
            Workload::AutoApproveStatus,
            UiLayout::Transcript,
            Size::new(120, 40),
            Arc::clone(&registry),
        ));
        assert!(rows > 0);
    }

    #[test]
    fn model_picker_open_and_close_repaint_only_the_live_region() {
        let registry = benchmark_registry();
        let size = Size::new(120, 40);
        let mut screen = Screen::new();
        for id in 1..=48 {
            screen
                .transcript_mut()
                .push_cemented_for_test(CementedItem::new(
                    id,
                    LiveContent::Echo(format!("durable transcript {id:02}")),
                ));
        }
        let compiler = FrameCompiler::new(Theme::dark());
        let mut driver = FrameDriver::new(VirtualTerminal::new(size.width, size.height));
        driver.backend_mut().start_recording();
        let initial = compiler.compile_with_registry(&screen, &registry, size);
        driver
            .render(&initial, &RenderFrame::default())
            .expect("initial inline frame")
            .expect_drawn();
        driver.backend_mut().drain_last();

        screen.open_model_picker();
        let picker = compiler.compile_with_registry(&screen, &registry, size);
        driver
            .render(&picker, &initial)
            .expect("inline picker frame")
            .expect_drawn();
        let open_ops = driver.backend_mut().drain_last();
        assert!(!open_ops.contains(&TermOp::ClearVisibleAndScrollback));

        screen.handle_overlay_key(crate::ui::contract::Key::Esc);
        let closed = compiler.compile_with_registry(&screen, &registry, size);
        driver
            .render(&closed, &picker)
            .expect("closed inline picker frame")
            .expect_drawn();
        let close_ops = driver.backend_mut().drain_last();
        assert!(!close_ops.contains(&TermOp::ClearVisibleAndScrollback));

        let terminal = driver.backend();
        let transcript = terminal
            .scrollback_lines()
            .into_iter()
            .chain(terminal.visible_lines())
            .collect::<Vec<_>>()
            .join("\n");
        for id in 1..=48 {
            assert_eq!(
                transcript
                    .matches(&format!("durable transcript {id:02}"))
                    .count(),
                1,
                "cemented row {id} was duplicated or lost across the overlay transition"
            );
        }
        assert!(!transcript.contains("Select a model"));
    }
}
