use std::hint::black_box;
use std::sync::Arc;

use iai_callgrind::{library_benchmark, library_benchmark_group, main};
use pluto_cli::ui::bench::{
    RenderCase, Workload, benchmark_registry, legacy_end_to_end, new_end_to_end,
};
use pluto_cli::ui::command::CommandRegistry;
use pluto_cli::ui::geometry::Size;
use pluto_cli::ui::model::UiLayout;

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

fn keystroke_case() -> RenderCase {
    RenderCase::new(
        Workload::Keystroke,
        UiLayout::Transcript,
        Size::new(120, 40),
        registry(),
    )
}

#[library_benchmark]
#[bench::markdown(markdown_case())]
#[bench::keystroke(keystroke_case())]
fn legacy(case: RenderCase) -> usize {
    black_box(legacy_end_to_end(black_box(case)))
}

#[library_benchmark]
#[bench::markdown(markdown_case())]
#[bench::keystroke(keystroke_case())]
fn new(case: RenderCase) -> usize {
    black_box(new_end_to_end(black_box(case)))
}

library_benchmark_group!(
    name = renderer_instructions;
    benchmarks = legacy, new
);
main!(library_benchmark_groups = renderer_instructions);
