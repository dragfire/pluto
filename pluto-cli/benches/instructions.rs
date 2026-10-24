use std::hint::black_box;
use std::sync::Arc;

use iai_callgrind::{library_benchmark, library_benchmark_group, main};
use pluto_cli::ui::bench::{RenderCase, Workload, benchmark_registry, new_end_to_end};
use pluto_cli::ui::command::CommandRegistry;
use pluto_cli::ui::screen::statusline::UiLayout;
use pluto_tui::geometry::Size;

fn registry() -> Arc<CommandRegistry> {
    benchmark_registry()
}

fn markdown_case() -> RenderCase {
    RenderCase::new(
        Workload::StreamingMarkdown,
        UiLayout::Transcript,
        Size::new(120, 40),
        registry(),
    )
}

fn busy_phases_case() -> RenderCase {
    RenderCase::new(
        Workload::BusyPhases,
        UiLayout::Transcript,
        Size::new(120, 40),
        registry(),
    )
}

fn file_tool_preparation_case() -> RenderCase {
    RenderCase::new(
        Workload::FileToolPreparation,
        UiLayout::Transcript,
        Size::new(120, 40),
        registry(),
    )
}

fn subagent_report_case() -> RenderCase {
    RenderCase::new(
        Workload::SubagentReport,
        UiLayout::Transcript,
        Size::new(120, 40),
        registry(),
    )
}

fn subagent_occupancy_case() -> RenderCase {
    RenderCase::new(
        Workload::SubagentOccupancy,
        UiLayout::Zen,
        Size::new(120, 40),
        registry(),
    )
}

fn state_band_case() -> RenderCase {
    RenderCase::new(
        Workload::StateBand,
        UiLayout::Transcript,
        Size::new(120, 40),
        registry(),
    )
}

fn state_band_quiet_model_case() -> RenderCase {
    RenderCase::new(
        Workload::StateBandQuietModel,
        UiLayout::Transcript,
        Size::new(120, 40),
        registry(),
    )
}

fn task_list_case() -> RenderCase {
    RenderCase::new(
        Workload::TaskList,
        UiLayout::Transcript,
        Size::new(120, 40),
        registry(),
    )
}

fn compact_activity_quiet_model_case() -> RenderCase {
    RenderCase::new(
        Workload::CompactActivityQuietModel,
        UiLayout::Transcript,
        Size::new(120, 40),
        registry(),
    )
}

fn keystroke_case() -> RenderCase {
    RenderCase::new(
        Workload::Keystroke,
        UiLayout::Transcript,
        Size::new(120, 40),
        registry(),
    )
}

fn palette_search_case() -> RenderCase {
    RenderCase::new(
        Workload::PaletteSearch,
        UiLayout::Transcript,
        Size::new(120, 40),
        registry(),
    )
}

fn bracketed_paste_case() -> RenderCase {
    RenderCase::new(
        Workload::BracketedPaste,
        UiLayout::Transcript,
        Size::new(120, 40),
        registry(),
    )
}

fn prompt_history_case() -> RenderCase {
    RenderCase::new(
        Workload::PromptHistory,
        UiLayout::Transcript,
        Size::new(120, 40),
        registry(),
    )
}

fn model_picker_refresh_case() -> RenderCase {
    RenderCase::new(
        Workload::ModelPickerRefresh,
        UiLayout::Transcript,
        Size::new(120, 40),
        registry(),
    )
}

#[library_benchmark]
#[bench::markdown(markdown_case())]
#[bench::busy_phases(busy_phases_case())]
#[bench::file_tool_preparation(file_tool_preparation_case())]
#[bench::subagent_report(subagent_report_case())]
#[bench::subagent_occupancy(subagent_occupancy_case())]
#[bench::state_band(state_band_case())]
#[bench::state_band_quiet_model(state_band_quiet_model_case())]
#[bench::task_list(task_list_case())]
#[bench::compact_activity_quiet_model(compact_activity_quiet_model_case())]
#[bench::keystroke(keystroke_case())]
#[bench::palette_search(palette_search_case())]
#[bench::bracketed_paste(bracketed_paste_case())]
#[bench::prompt_history(prompt_history_case())]
#[bench::model_picker_refresh(model_picker_refresh_case())]
fn new(case: RenderCase) -> usize {
    black_box(new_end_to_end(black_box(case)))
}

library_benchmark_group!(
    name = renderer_instructions;
    benchmarks = new
);
main!(library_benchmark_groups = renderer_instructions);
