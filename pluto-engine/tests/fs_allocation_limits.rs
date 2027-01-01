//! The file tools must allocate in proportion to their configured
//! limits, not to the size of the file they are pointed at.
//!
//! A counting global allocator is the measurement, which is why this is its
//! own test binary: the peak is process-wide, so nothing else may run beside
//! it. Everything here lives in one `#[test]` for the same reason.

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering};

use pluto_engine::tools::{ExecutionContext, ExecutionGrant, ExecutionPolicy, Tool};

static LIVE: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

struct Counting;

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let live = LIVE.fetch_add(layout.size(), Ordering::Relaxed) + layout.size();
        PEAK.fetch_max(live, Ordering::Relaxed);
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
        LIVE.fetch_sub(layout.size(), Ordering::Relaxed);
        unsafe { System.dealloc(pointer, layout) }
    }

    unsafe fn realloc(&self, pointer: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let live = LIVE.fetch_add(new_size.saturating_sub(layout.size()), Ordering::Relaxed)
            + new_size.saturating_sub(layout.size());
        PEAK.fetch_max(live, Ordering::Relaxed);
        unsafe { System.realloc(pointer, layout, new_size) }
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

/// Peak bytes allocated while `body` ran.
fn peak_during<T>(body: impl FnOnce() -> T) -> (T, usize) {
    PEAK.store(LIVE.load(Ordering::Relaxed), Ordering::Relaxed);
    let before = LIVE.load(Ordering::Relaxed);
    let value = body();
    let peak = PEAK.load(Ordering::Relaxed).saturating_sub(before);
    (value, peak)
}

const SCAN_LIMIT: usize = 1024;
const OUTPUT_LIMIT: usize = 4096;
/// Generous next to a 1 KiB scan limit and tiny next to the 64 MiB file: the
/// claim is proportionality, not a byte count.
const HEADROOM: usize = 1 << 20;

#[test]
fn the_file_tools_allocate_in_proportion_to_their_limits() {
    let runtime = tokio::runtime::Runtime::new().expect("runtime");
    let workspace = tempfile::tempdir().expect("workspace");
    let policy = ExecutionPolicy::new(std::time::Duration::from_secs(30), OUTPUT_LIMIT, Vec::new())
        .expect("policy")
        .with_max_file_bytes(SCAN_LIMIT)
        .expect("file limit");
    let context = ExecutionContext::with_policy(workspace.path().to_path_buf(), policy);

    let one_long_line = workspace.path().join("minified.js");
    std::fs::write(&one_long_line, vec![b'x'; 64 * 1024 * 1024]).expect("write");
    let settles_early = workspace.path().join("head-then-blob.txt");
    let mut body = b"small\n".to_vec();
    body.extend(std::iter::repeat_n(b'x', 32 * 1024 * 1024));
    std::fs::write(&settles_early, body).expect("write");

    let read = |path: &std::path::Path, args: serde_json::Value| {
        let mut args = args;
        args["absolute_path"] = serde_json::json!(path.display().to_string());
        let raw = args.to_string();
        runtime.block_on(async {
            pluto_engine::tools::fs::ReadFileTool
                .execute(&raw, &context, ExecutionGrant::sandboxed())
                .await
                .map(|output| output.content)
                .map_err(|error| error.to_string())
        })
    };

    // A single line larger than the whole limit: refused, and refused without
    // first materializing it. A plain `read_until` would allocate the whole
    // line before the limit was consulted.
    let (result, peak) = peak_during(|| read(&one_long_line, serde_json::json!({})));
    let error = result.expect_err("a line past the scan limit cannot be returned");
    assert!(
        error.contains("longer than the 1024-byte scan limit"),
        "unclassified failure: {error}"
    );
    assert!(
        peak < HEADROOM,
        "reading a 64 MiB line peaked at {peak} bytes against a {SCAN_LIMIT}-byte limit"
    );

    // A requested line that settles the window, followed by a line far larger
    // than the file limit. The look-ahead that proves "there is more" must not
    // read the whole of it.
    let (result, peak) = peak_during(|| {
        read(
            &settles_early,
            serde_json::json!({"start_line": 1, "end_line": 1}),
        )
    });
    let output = result.expect("a settled window is readable whatever follows it");
    assert!(output.contains("small"), "{output}");
    assert!(
        peak < HEADROOM,
        "a one-line window peaked at {peak} bytes against a {SCAN_LIMIT}-byte limit"
    );

    // The mutation path reads a pre-image. A small replacement must not
    // allocate the file it replaces.
    let (result, peak) = peak_during(|| {
        let args = serde_json::json!({
            "absolute_path": one_long_line.display().to_string(),
            "content": "tiny",
            "mode": "overwrite",
        })
        .to_string();
        runtime.block_on(async {
            pluto_engine::tools::fs::WriteFileTool
                .execute(&args, &context, ExecutionGrant::sandboxed())
                .await
                .map(|output| output.content)
                .map_err(|error| error.to_string())
        })
    });
    let error = result.expect_err("a pre-image past the limit cannot be read");
    assert!(
        error.contains("exceeds maximum size"),
        "unclassified failure: {error}"
    );
    assert!(
        peak < HEADROOM,
        "overwriting a 64 MiB file peaked at {peak} bytes against a {SCAN_LIMIT}-byte limit"
    );
    assert_eq!(
        std::fs::metadata(&one_long_line).expect("metadata").len(),
        64 * 1024 * 1024,
        "the refused write changed the file"
    );
}
