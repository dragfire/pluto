//! Command-domain benchmarks.
//!
//! Two halves, and they carry different weight.
//!
//! The `production_registry` benchmarks — palette, statusline, `/yolo`,
//! `/context`, and `command/parser` — drive real UI paths over the built-ins
//! through public entry points. They held within ~2% across repeated runs, so a
//! change they report is worth reading.
//!
//! `command/parser-scaling` and `command/completion-scaling` build a
//! `synthetic_registry` of up to a thousand commands. Read their numbers with
//! the caveats on [`synthetic_registry`] in mind before acting on one.

use std::hint::black_box;
use std::sync::Arc;
use std::time::Duration;

use criterion::{BatchSize, BenchmarkId, Criterion, criterion_group, criterion_main};
use pluto_cli::ui::command::{
    ArgumentSchema, CommandDescriptor, CommandId, CommandOrigin, CommandPath, CommandRegistry,
    CommandRegistryBuilder, builtin_registry, parse,
};
use pluto_cli::ui::contract::{Key, PlutoEvent, Reducer, UiEvent};
use pluto_cli::ui::state::UiState;
use pluto_engine::agent::{AgentEvent, ContextBudgetSource, ContextSnapshot};
use pluto_engine::config::CompactionMode;
use pluto_tui::theme::Theme;

const SIZE: (u16, u16) = (120, 40);

fn production_registry() -> Arc<CommandRegistry> {
    let package_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    Arc::new(
        builtin_registry(
            &pluto_tui::theme::ThemeCatalog::load(
                package_root
                    .parent()
                    .unwrap_or(package_root)
                    .join("pluto-tui"),
            ),
            &std::collections::BTreeMap::new(),
            // Seeded rather than empty: `/agent` carries an enum schema sized
            // by the catalog, so a zero-entry one would benchmark a palette
            // cheaper than any real install's.
            &pluto_cli::ui::bench::bench_agents(),
        )
        .expect("bundled command registry"),
    )
}

fn reduce_chars(state: &mut UiState, input: &str) {
    for character in input.chars() {
        state.reduce(UiEvent::Key(Key::Char(character)));
    }
}

fn render(state: &mut UiState) -> usize {
    state
        .render_frame(&Theme::dark(), SIZE.0, SIZE.1)
        .lines
        .len()
}

fn palette_filter(c: &mut Criterion) {
    let registry = production_registry();
    c.bench_function("ui/palette/filter_and_render", |bencher| {
        bencher.iter_batched(
            || UiState::new(Arc::clone(&registry)),
            |mut state| {
                reduce_chars(&mut state, "/theme solarized-l");
                black_box(render(&mut state))
            },
            BatchSize::SmallInput,
        );
    });
}

fn palette_navigation(c: &mut Criterion) {
    let registry = production_registry();
    c.bench_function("ui/palette/navigation_and_enum_entry", |bencher| {
        bencher.iter_batched(
            || {
                let mut state = UiState::new(Arc::clone(&registry));
                reduce_chars(&mut state, "/theme");
                state.reduce(UiEvent::Key(Key::Right));
                state
            },
            |mut state| {
                state.reduce(UiEvent::Key(Key::Down));
                black_box(render(&mut state));
                state.reduce(UiEvent::Key(Key::Up));
                black_box(render(&mut state));
                black_box(render(&mut state))
            },
            BatchSize::SmallInput,
        );
    });
}

fn statusline_reordering(c: &mut Criterion) {
    let registry = production_registry();
    c.bench_function("ui/statusline/toggle_reorder_and_render", |bencher| {
        bencher.iter_batched(
            || {
                let mut state = UiState::new(Arc::clone(&registry));
                reduce_chars(&mut state, "/statusline");
                state.reduce(UiEvent::Key(Key::Enter));
                state
            },
            |mut state| {
                state.reduce(UiEvent::Key(Key::Char(' ')));
                state.reduce(UiEvent::Key(Key::ShiftDown));
                black_box(render(&mut state))
            },
            BatchSize::SmallInput,
        );
    });
}

fn statusline_auto_approve(c: &mut Criterion) {
    let registry = production_registry();
    c.bench_function("ui/statusline/auto_approve_indicator", |bencher| {
        bencher.iter_batched(
            || {
                let mut state = UiState::new(Arc::clone(&registry));
                state.set_auto_approve(true);
                state.set_model("provider/model".to_string());
                state
            },
            |mut state| black_box(render(&mut state)),
            BatchSize::SmallInput,
        );
    });
}

fn context_snapshot() -> ContextSnapshot {
    ContextSnapshot {
        context_window_tokens: Some(1_048_576),
        advertised_output_tokens: Some(943_718),
        output_reserve_tokens: Some(65_536),
        safety_tokens: Some(8_192),
        context_limit_tokens: Some(974_848),
        system_prompt_bytes: Some(12_000),
        tool_schema_bytes: Some(6_000),
        plan_bytes: Some(0),
        overhead_bytes: Some(18_000),
        overhead_tokens: Some(6_000),
        history_budget_bytes: Some(2_906_544),
        active_pressure_budget_bytes: Some(2_924_544),
        compaction_threshold_bytes: Some(2_034_580),
        budget_source: ContextBudgetSource::Automatic,
        active_pressure_bytes: 1_200_000,
        archived_history_bytes: 700_000,
        compaction_mode: CompactionMode::Summarize,
        summarization_abandoned: false,
        active_checkpoint_id: None,
        checkpoint_covers_through_id: None,
        active_summary_covered_entries: None,
        bytes_per_token: 3,
    }
}

fn context_window_statusline(c: &mut Criterion) {
    let registry = production_registry();
    c.bench_function("ui/statusline/context_window_occupancy", |bencher| {
        bencher.iter_batched(
            || {
                let mut state = UiState::new(Arc::clone(&registry));
                state.reduce(UiEvent::App(PlutoEvent::Agent(
                    AgentEvent::ContextSnapshot(context_snapshot()),
                )));
                state.reduce(UiEvent::App(PlutoEvent::Agent(AgentEvent::StreamUsage {
                    input_tokens: 530_000,
                    output_tokens: 1_024,
                    cached_input_tokens: Some(0),
                    cache_write_tokens: 0,
                })));
                state
            },
            |mut state| black_box(render(&mut state)),
            BatchSize::SmallInput,
        );
    });
}

fn context_command(c: &mut Criterion) {
    let registry = production_registry();
    c.bench_function("ui/command/context_dispatch_and_report_render", |bencher| {
        bencher.iter_batched(
            || {
                let mut state = UiState::new(Arc::clone(&registry));
                state.reduce(UiEvent::App(PlutoEvent::Agent(
                    AgentEvent::ContextSnapshot(context_snapshot()),
                )));
                reduce_chars(&mut state, "/context");
                state
            },
            |mut state| {
                black_box(state.reduce(UiEvent::Key(Key::Enter)));
                black_box(render(&mut state))
            },
            BatchSize::SmallInput,
        );
    });
}

fn yolo_command(c: &mut Criterion) {
    let registry = production_registry();
    c.bench_function("ui/command/yolo_dispatch_and_render", |bencher| {
        bencher.iter_batched(
            || {
                let mut state = UiState::new(Arc::clone(&registry));
                reduce_chars(&mut state, "/yolo");
                state
            },
            |mut state| {
                black_box(state.reduce(UiEvent::Key(Key::Enter)));
                black_box(render(&mut state))
            },
            BatchSize::SmallInput,
        );
    });
}

fn parser(c: &mut Criterion) {
    let registry = production_registry();
    let mut group = c.benchmark_group("command/parser");
    for (name, input) in [
        ("canonical", "/theme kanagawa-wave"),
        ("alias", "/theme dark"),
        ("yolo", "/yolo"),
        ("unknown", "/missing"),
        ("invalid", "/theme not-a-theme"),
    ] {
        group.bench_function(name, |bencher| {
            bencher.iter(|| black_box(parse(&registry, black_box(input))))
        });
    }
    group.finish();
}

fn parser_scaling(c: &mut Criterion) {
    let mut group = c.benchmark_group("command/parser-scaling");
    group.measurement_time(Duration::from_secs(3));
    for count in [10usize, 100, 1_000] {
        let registry = synthetic_registry(count);
        let canonical = format!("/command{}", count - 1);
        let unknown = "/missing".to_string();
        let invalid = format!("/command{} unexpected", count - 1);
        for (case, input) in [
            ("canonical", canonical),
            ("unknown", unknown),
            ("invalid", invalid),
        ] {
            group.bench_with_input(
                BenchmarkId::new(case, count),
                &registry,
                |bencher, registry| {
                    bencher.iter(|| black_box(parse(registry, black_box(input.as_str()))))
                },
            );
        }
    }
    group.finish();
}

/// A registry of `command_count` plugin commands, for the scaling groups.
///
/// Three things to know before optimizing against anything it measures.
///
/// **It models a scale nothing reaches.** `builtin_registry` produces fifteen
/// commands and no mechanism adds more: `CommandOrigin::Plugin` exists only for
/// this function, and plugins are not a feature. The 10 and 100 tiers are
/// already past any real install; 1000 is hypothetical.
///
/// **The 1000 tier cannot resolve small changes.** Two runs of *identical*
/// code measured `parser-scaling/unknown/1000` at 663 ns and 968 ns — a 46%
/// spread — while every 10 and 100 case stayed within ~2%. That case fails on
/// the first byte of each path, so it pointer-chases a thousand separately
/// allocated `Arc<str>`s and reports whatever layout the allocator happened to
/// hand out; it measures the allocator as much as the code. Treat anything
/// under ~50% there as noise, and re-run before believing a result. (Measured
/// on a developer laptop with other builds running, so the true floor may be
/// lower — but it has never been shown to be.)
///
/// **It can reward the wrong change.** Turning `command_exact_at_path` into a
/// map lookup would improve `path-lookup/1000` and make production *slower*:
/// `CommandPath` owns `Vec<Arc<str>>`, so a lookup from `&[&str]` allocates a
/// key first, against fifteen commands that a `segment_count` check rejects
/// almost entirely before comparing a byte. A win here is not a win.
fn synthetic_registry(command_count: usize) -> CommandRegistry {
    let mut builder = CommandRegistryBuilder::new();
    for index in 0..command_count {
        let id = CommandId::new(format!("plugin.synthetic.command{index}"))
            .expect("valid synthetic command id");
        let path = CommandPath::new([format!("command{index}")]).expect("valid path");
        builder.register_command(
            CommandDescriptor::new(
                id,
                path,
                "synthetic command",
                ArgumentSchema::None,
                CommandOrigin::Plugin,
            )
            .expect("valid synthetic command"),
        );
    }
    builder.build().expect("valid synthetic registry")
}

fn completion_scaling(c: &mut Criterion) {
    let mut group = c.benchmark_group("command/completion-scaling");
    group.measurement_time(Duration::from_secs(3));
    let root = CommandPath::root();
    for count in [10usize, 100, 1_000] {
        group.bench_function(BenchmarkId::new("registry-build", count), |bencher| {
            bencher.iter(|| black_box(synthetic_registry(count)))
        });
        let registry = synthetic_registry(count);
        group.bench_with_input(
            BenchmarkId::new("completion", count),
            &registry,
            |bencher, registry| {
                bencher.iter(|| black_box(registry.completion(black_box(&root), "command")))
            },
        );
        let path = [format!("command{}", count - 1)];
        group.bench_with_input(
            BenchmarkId::new("path-lookup", count),
            &registry,
            |bencher, registry| {
                let path = path.iter().map(String::as_str).collect::<Vec<_>>();
                bencher
                    .iter(|| black_box(registry.command_exact_at_path(black_box(path.as_slice()))))
            },
        );
    }
    group.finish();
}

criterion_group!(
    benches,
    palette_filter,
    palette_navigation,
    statusline_reordering,
    statusline_auto_approve,
    context_window_statusline,
    yolo_command,
    context_command,
    parser,
    parser_scaling,
    completion_scaling
);
criterion_main!(benches);
