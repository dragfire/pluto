use dhat::{HeapStats, Profiler};
use pluto_cli::ui::bench::{RenderCase, Workload, legacy_end_to_end, new_end_to_end};
use pluto_cli::ui::geometry::Size;
use pluto_cli::ui::model::UiLayout;

#[global_allocator]
static ALLOCATOR: dhat::Alloc = dhat::Alloc;

fn main() {
    for (workload, name) in [
        (Workload::Keystroke, "keystroke"),
        (Workload::StreamingMarkdown, "markdown"),
        (Workload::ToolOutput, "tool"),
        (Workload::Overflow, "overflow"),
        (Workload::Resize, "resize"),
    ] {
        let legacy_label = format!("legacy/{name}/standard");
        let new_label = format!("new/{name}/standard");
        measure_case(&legacy_label, workload, legacy_end_to_end);
        measure_case(&new_label, workload, new_end_to_end);
    }
}

fn measure_case(label: &str, workload: Workload, render: fn(RenderCase) -> usize) {
    let case = RenderCase::new(workload, UiLayout::Transcript, Size::new(120, 40));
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
