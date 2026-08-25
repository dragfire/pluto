use std::hint::black_box;
use std::sync::Arc;

use iai_callgrind::{library_benchmark, library_benchmark_group, main};
use pluto_cli::ui::bench::{RenderCase, Workload, benchmark_registry, new_end_to_end};
use pluto_cli::ui::command::CommandRegistry;
use pluto_cli::ui::screen::UiLayout;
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

fn phased_llm_live_case() -> RenderCase {
    RenderCase::new(
        Workload::PhasedLlmLive,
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

fn compact_activity_quiet_model_case() -> RenderCase {
    RenderCase::new(
        Workload::CompactActivityQuietModel,
        UiLayout::Transcript,
        Size::new(120, 40),
        registry(),
    )
}

fn terminal_blocks_case() -> RenderCase {
    RenderCase::new(
        Workload::TerminalBlocks,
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

fn palette_groups_case() -> RenderCase {
    RenderCase::new(
        Workload::PaletteGroups,
        UiLayout::Transcript,
        Size::new(120, 40),
        registry(),
    )
}

fn unified_pickers_case() -> RenderCase {
    RenderCase::new(
        Workload::UnifiedPickers,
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

#[library_benchmark]
#[bench::markdown(markdown_case())]
#[bench::phased_llm_live(phased_llm_live_case())]
#[bench::file_tool_preparation(file_tool_preparation_case())]
#[bench::state_band(state_band_case())]
#[bench::state_band_quiet_model(state_band_quiet_model_case())]
#[bench::compact_activity_quiet_model(compact_activity_quiet_model_case())]
#[bench::terminal_blocks(terminal_blocks_case())]
#[bench::keystroke(keystroke_case())]
#[bench::palette_groups(palette_groups_case())]
#[bench::unified_pickers(unified_pickers_case())]
#[bench::bracketed_paste(bracketed_paste_case())]
fn new(case: RenderCase) -> usize {
    black_box(new_end_to_end(black_box(case)))
}

library_benchmark_group!(
    name = renderer_instructions;
    benchmarks = new
);
main!(library_benchmark_groups = renderer_instructions);
