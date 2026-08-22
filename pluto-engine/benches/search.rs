//! Synchronous search-engine benchmarks, excluding Tokio's blocking-pool
//! dispatch. Run comparisons back-to-back on an otherwise idle machine; this
//! host has performance and efficiency cores, and scheduling across them can
//! dominate small deltas. Run once after compiling before recording either
//! side so compilation does not contaminate only one measurement.
//!
//! Criterion's default comparison target drifts because every run replaces
//! `base`. Save and reuse a named baseline instead:
//!
//! ```text
//! cargo bench -p pluto-engine --features bench-internals --bench search -- --save-baseline reference
//! cargo bench -p pluto-engine --features bench-internals --bench search -- --baseline reference
//! ```
//!
//! A meaningful before/after comparison requires this same benchmark harness
//! on both revisions. Save the baseline on the reference implementation, then
//! compare the candidate without deleting `target/criterion` between runs.

use std::hint::black_box;
use std::time::Duration;

use criterion::{BenchmarkId, Criterion, criterion_group, criterion_main};
use tempfile::TempDir;
use pluto_engine::tools::search::benchmark_search_files;

struct Fixture {
    root: TempDir,
    output_limit: usize,
    pattern: &'static str,
    file_limit: usize,
}

impl Fixture {
    fn dense(bytes: usize, output_limit: usize, pattern: &'static str) -> Self {
        let root = TempDir::new().expect("temporary benchmark workspace");
        let line = b"needle in a dense source line\n";
        let mut body = Vec::with_capacity(bytes);
        while body.len() < bytes {
            body.extend_from_slice(line);
        }
        std::fs::write(root.path().join("dense.txt"), body).expect("dense benchmark fixture");
        Self {
            root,
            output_limit,
            pattern,
            file_limit: bytes * 2,
        }
    }

    fn search(&self) -> String {
        benchmark_search_files(
            self.root.path().to_path_buf(),
            self.pattern,
            self.output_limit,
            self.file_limit,
        )
        .expect("benchmark search")
    }
}

fn dense_search(c: &mut Criterion) {
    const INPUT_BYTES: usize = 16 * 1024 * 1024;
    let mut group = c.benchmark_group("search/dense_matches/early_termination");
    for output_limit in [512, 64 * 1024] {
        let fixture = Fixture::dense(INPUT_BYTES, output_limit, "needle");
        group.bench_with_input(
            BenchmarkId::new("output-bytes", output_limit),
            &fixture,
            |bencher, fixture| bencher.iter(|| black_box(fixture.search())),
        );
    }
    group.finish();

    let fixture = Fixture::dense(INPUT_BYTES, 512, "absent-from-fixture");
    c.bench_function("search/dense_matches/full_scan_no_match", |bencher| {
        bencher.iter(|| black_box(fixture.search()))
    });
}

fn criterion_config() -> Criterion {
    Criterion::default()
        .warm_up_time(Duration::from_secs(3))
        .measurement_time(Duration::from_secs(10))
        .sample_size(100)
}

criterion_group! {
    name = benches;
    config = criterion_config();
    targets = dense_search
}
criterion_main!(benches);
