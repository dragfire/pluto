use std::hint::black_box;
use std::sync::Arc;
use std::time::Duration;

use criterion::{BenchmarkId, Criterion, criterion_group, criterion_main};
use tempfile::TempDir;
use pluto_engine::tools::search::SearchFilesTool;
use pluto_engine::tools::{ExecutionContext, ExecutionGrant, ExecutionPolicy, Tool, ToolOutput};

struct Fixture {
    _root: TempDir,
    context: ExecutionContext,
    runtime: tokio::runtime::Runtime,
    arguments: &'static str,
}

impl Fixture {
    fn dense(bytes: usize, output_limit: usize, arguments: &'static str) -> Self {
        let root = TempDir::new().expect("temporary benchmark workspace");
        let line = b"needle in a dense source line\n";
        let mut body = Vec::with_capacity(bytes);
        while body.len() < bytes {
            body.extend_from_slice(line);
        }
        std::fs::write(root.path().join("dense.txt"), body).expect("dense benchmark fixture");
        let policy = ExecutionPolicy::new(Duration::from_secs(30), output_limit, Vec::new())
            .expect("benchmark policy")
            .with_max_file_bytes(bytes * 2)
            .expect("benchmark file limit");
        let context = ExecutionContext::with_policy(root.path().to_path_buf(), policy);
        Self {
            _root: root,
            context,
            runtime: tokio::runtime::Runtime::new().expect("benchmark runtime"),
            arguments,
        }
    }

    fn search(&self) -> ToolOutput {
        self.runtime.block_on(async {
            SearchFilesTool
                .execute(self.arguments, &self.context, ExecutionGrant::sandboxed())
                .await
                .expect("benchmark search")
        })
    }
}

fn dense_search(c: &mut Criterion) {
    const INPUT_BYTES: usize = 16 * 1024 * 1024;
    let mut group = c.benchmark_group("search/dense_matches/early_termination");
    for output_limit in [512, 64 * 1024] {
        let fixture = Arc::new(Fixture::dense(
            INPUT_BYTES,
            output_limit,
            r#"{"pattern":"needle"}"#,
        ));
        group.bench_with_input(
            BenchmarkId::new("output-bytes", output_limit),
            &fixture,
            |bencher, fixture| bencher.iter(|| black_box(fixture.search())),
        );
    }
    group.finish();

    let fixture = Fixture::dense(INPUT_BYTES, 512, r#"{"pattern":"absent-from-fixture"}"#);
    c.bench_function("search/dense_matches/full_scan_no_match", |bencher| {
        bencher.iter(|| black_box(fixture.search()))
    });
}

criterion_group!(benches, dense_search);
criterion_main!(benches);
