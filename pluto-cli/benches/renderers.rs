use std::hint::black_box;
use std::sync::Arc;
use std::time::Duration;

use criterion::{BatchSize, BenchmarkId, Criterion, criterion_group, criterion_main};
use pluto_cli::ui::bench::{
    RenderCase, Workload, benchmark_registry, compile, new_end_to_end, normalize,
    normalized_layout, plan,
};
use pluto_cli::ui::screen::statusline::UiLayout;
use pluto_tui::geometry::Size;

const CASES: [(Workload, &str); 36] = [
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
];
const SIZES: [(Size, &str); 4] = [
    (Size::new(20, 8), "tiny"),
    (Size::new(40, 24), "narrow"),
    (Size::new(120, 40), "standard"),
    (Size::new(240, 40), "wide"),
];

fn end_to_end(c: &mut Criterion) {
    let registry = benchmark_registry();
    let mut group = c.benchmark_group("renderer/end-to-end");
    group
        .sample_size(40)
        .warm_up_time(Duration::from_secs(2))
        .measurement_time(Duration::from_secs(5))
        .noise_threshold(0.03);
    for (workload, workload_name) in CASES {
        for (size, size_name) in SIZES {
            for layout in [UiLayout::Transcript, UiLayout::Zen] {
                let parameter = format!("{workload_name}/{size_name}/{layout:?}");
                let case = RenderCase::new(workload, layout, size, Arc::clone(&registry));
                group.bench_with_input(
                    BenchmarkId::new("new", parameter),
                    &case,
                    |bencher, input| {
                        bencher.iter_batched(
                            || input.clone(),
                            |case| black_box(new_end_to_end(case)),
                            BatchSize::SmallInput,
                        );
                    },
                );
            }
        }
    }
    group.finish();
}

fn stages(c: &mut Criterion) {
    let registry = benchmark_registry();
    let mut group = c.benchmark_group("renderer/stages");
    group
        .sample_size(60)
        .warm_up_time(Duration::from_secs(2))
        .measurement_time(Duration::from_secs(5))
        .noise_threshold(0.03);
    for (workload, name) in CASES {
        let case = RenderCase::new(
            workload,
            UiLayout::Transcript,
            Size::new(120, 40),
            Arc::clone(&registry),
        );
        group.bench_with_input(
            BenchmarkId::new("normalize", name),
            &case,
            |bencher, input| {
                bencher.iter_batched(
                    || input.clone(),
                    |mut case| black_box(normalize(&mut case)),
                    BatchSize::SmallInput,
                );
            },
        );
        let layout = normalized_layout(&case);
        group.bench_with_input(
            BenchmarkId::new("compile", name),
            &(layout.clone(), case.size),
            |bencher, input| {
                bencher.iter_batched(
                    || input.clone(),
                    |(layout, size)| black_box(compile(layout, size)),
                    BatchSize::SmallInput,
                );
            },
        );
        let frame = compile(layout, case.size);
        group.bench_with_input(BenchmarkId::new("plan", name), &frame, |bencher, input| {
            bencher.iter(|| black_box(plan(black_box(input))));
        });
    }
    group.finish();
}

fn program_status(c: &mut Criterion) {
    c.bench_function("program-status/unchanged", |bencher| {
        bencher.iter(|| pluto_cli::ui::profile::profile_program_status_workload(black_box(10_000)));
    });
}

criterion_group!(benches, end_to_end, stages, program_status);
criterion_main!(benches);
