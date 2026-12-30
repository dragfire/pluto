use dhat::{HeapStats, Profiler};
use pluto_cli::ui::bench::{RenderCase, Workload, benchmark_registry, new_end_to_end};
use pluto_cli::ui::contract::{Key, Reducer, UiEvent};
use pluto_cli::ui::screen::statusline::UiLayout;
use pluto_cli::ui::state::UiState;
use pluto_tui::geometry::Size;
use pluto_tui::theme::Theme;
use std::sync::Arc;

#[global_allocator]
static ALLOCATOR: dhat::Alloc = dhat::Alloc;

fn main() {
    let registry = benchmark_registry();
    for (workload, name) in [
        (Workload::Keystroke, "keystroke"),
        (Workload::PaletteSearch, "palette-search"),
        (Workload::BracketedPaste, "bracketed-paste"),
        (Workload::PromptHistory, "prompt-history"),
        (Workload::ExitConfirmation, "exit-confirmation"),
        (Workload::StreamingMarkdown, "markdown"),
        (Workload::BusyPhases, "busy-phases"),
        (Workload::FileToolPreparation, "file-tool-preparation"),
        (Workload::StateBand, "state-band"),
        (Workload::StateBandQuietModel, "state-band-quiet-model"),
        (Workload::TaskList, "task-list"),
        (
            Workload::CompactActivityQuietModel,
            "compact-activity-quiet-model",
        ),
        (Workload::ToolOutput, "tool"),
        (Workload::SubagentReport, "subagent-report"),
        (Workload::SubagentOccupancy, "subagent-occupancy"),
        (Workload::LargeToolCancellation, "large-tool-cancellation"),
        (Workload::BudgetExhausted, "budget-exhausted"),
        (Workload::Overflow, "overflow"),
        (Workload::Resize, "resize"),
        (Workload::LargeCementAppend, "large-cement-append"),
        (Workload::ToolBatch, "tool-batch"),
        (Workload::CompactActivity, "compact-activity"),
        (Workload::CompactReadBurst, "compact-read-burst"),
        (Workload::FileMutation, "file-mutation"),
        (Workload::DirectoryListing, "directory-listing"),
        (Workload::ThemeSwitch, "theme-switch"),
        (Workload::ModelPicker, "model-picker"),
        (Workload::ModelPickerRefresh, "model-picker-refresh"),
        (Workload::ProviderSetup, "provider-setup"),
        (Workload::AgentPicker, "agent-picker"),
        (Workload::PlanHandoff, "plan-handoff"),
        (Workload::Approval, "approval"),
        (Workload::ExternalApproval, "external-approval"),
        (Workload::LongCommand, "long-command"),
        (Workload::BackgroundJobDetail, "background-job-detail"),
        (Workload::WrappedComposer, "wrapped-composer"),
    ] {
        let new_label = format!("new/{name}/standard");
        measure_case(&new_label, workload, new_end_to_end, Arc::clone(&registry));
    }
    measure_palette_filtering();
}

fn measure_case(
    label: &str,
    workload: Workload,
    render: fn(RenderCase) -> usize,
    registry: Arc<pluto_cli::ui::command::CommandRegistry>,
) {
    let case = RenderCase::new(workload, UiLayout::Transcript, Size::new(120, 40), registry);
    let profiler = Profiler::builder().testing().build();
    let _rows = render(case);
    let stats = HeapStats::get();
    println!(
        "{label}: allocations={} bytes={} peak-blocks={} peak-bytes={} live-blocks={} live-bytes={}",
        stats.total_blocks,
        stats.total_bytes,
        stats.max_blocks,
        stats.max_bytes,
        stats.curr_blocks,
        stats.curr_bytes,
    );
    drop(profiler);
}

fn measure_palette_filtering() {
    let registry = benchmark_registry();
    let profiler = Profiler::builder().testing().build();
    let mut state = UiState::new(registry);
    for key in ['/', 't', 'h', 'e', 'm', 'e', ' ', 'd'].map(Key::Char) {
        let _ = state.reduce(UiEvent::Key(key));
        let frame = state.render_frame(&Theme::dark(), 120, 40);
        std::hint::black_box(frame);
    }
    let stats = HeapStats::get();
    println!(
        "palette/filter: allocations={} bytes={} peak-blocks={} peak-bytes={} live-blocks={} live-bytes={}",
        stats.total_blocks,
        stats.total_bytes,
        stats.max_blocks,
        stats.max_bytes,
        stats.curr_blocks,
        stats.curr_bytes,
    );
    drop(profiler);
}
