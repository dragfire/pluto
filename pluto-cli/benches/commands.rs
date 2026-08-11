use std::hint::black_box;
use std::sync::Arc;
use std::time::Duration;

use criterion::{BatchSize, BenchmarkId, Criterion, criterion_group, criterion_main};
use pluto_cli::ui::command::{
    ArgumentSchema, CommandDescriptor, CommandId, CommandOrigin, CommandPath, CommandRegistry,
    CommandRegistryBuilder, PluginId, builtin_registry, parse,
};
use pluto_cli::ui::contract::{Key, Reducer, UiEvent};
use pluto_cli::ui::state::UiState;
use pluto_tui::theme::Theme;

const SIZE: (u16, u16) = (120, 40);

fn production_registry() -> Arc<CommandRegistry> {
    let package_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    Arc::new(
        builtin_registry(
            &pluto_tui::theme::ThemeCatalog::load(package_root.parent().unwrap_or(package_root)),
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

fn synthetic_registry(command_count: usize) -> CommandRegistry {
    let plugin = PluginId::new("synthetic").expect("valid benchmark plugin");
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
                CommandOrigin::Plugin(plugin.clone()),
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
    yolo_command,
    parser,
    parser_scaling,
    completion_scaling
);
criterion_main!(benches);
