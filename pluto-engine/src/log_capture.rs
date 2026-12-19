//! Capturing what actually reaches the log, for tests that assert on it.
//!
//! One *global* subscriber, installed once, with a sink swapped in under a
//! lock. A per-call `with_default` is thread-local while tracing's callsite
//! interest cache is global, so under a parallel run a callsite could be
//! cached as uninteresting and the capture came back empty about one run in
//! three.
//!
//! Every capture proves its own plumbing before a caller asserts anything on
//! it: it logs one sentinel through the same subscriber and the same sink the
//! test's events take, and panics if the sentinel is missing. A "the secret is
//! not in the log" assertion is satisfied by an empty capture, so the empty
//! case has to be loud. This is why callers do not each carry their own
//! positive control — the sentinel is the positive control, and it runs for
//! every caller.

use std::sync::{Arc, Mutex, OnceLock};

type Sink = Arc<Mutex<Vec<u8>>>;

static SINK: Mutex<Option<Sink>> = Mutex::new(None);
static CAPTURING: Mutex<()> = Mutex::new(());
/// `Ok` once our subscriber is the global one; `Err(reason)` when something
/// else installed one first, in which case no capture can see anything.
static INSTALLED: OnceLock<Result<(), String>> = OnceLock::new();

/// Written by `capture` itself, at TRACE, to prove the sink is connected.
const SENTINEL: &str = "pluto::log_capture positive control";

struct SinkWriter;

impl std::io::Write for SinkWriter {
    fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
        if let Some(sink) = SINK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
        {
            sink.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .extend_from_slice(buffer);
        }
        Ok(buffer.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Run `body` and return everything it logged, at every level.
///
/// Panics rather than returning an empty capture when the subscriber could not
/// be installed, or when the sentinel never reached the sink: either way the
/// text this would return proves nothing about what the code logged.
///
/// Captures are serialized against each other; events from other threads that
/// happen to run inside the window land in the buffer too, which is why
/// callers assert on their own sentinels rather than on the whole text.
pub fn capture<T>(body: impl FnOnce() -> T) -> String {
    let installed = INSTALLED.get_or_init(|| {
        let subscriber = tracing_subscriber::fmt()
            .with_writer(|| SinkWriter)
            .with_ansi(false)
            .with_max_level(tracing::Level::TRACE)
            .finish();
        tracing::subscriber::set_global_default(subscriber).map_err(|error| error.to_string())
    });
    if let Err(reason) = installed {
        panic!(
            "log capture is unavailable: another global tracing subscriber is installed \
             ({reason}), so this capture would be empty and every \"not in the log\" \
             assertion written against it would pass for the wrong reason"
        );
    }

    let _capturing = CAPTURING
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let buffer: Sink = Arc::new(Mutex::new(Vec::new()));
    *SINK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Arc::clone(&buffer));

    tracing::trace!(target: "pluto::log_capture", "{SENTINEL}");
    body();

    *SINK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
    let captured = buffer
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    let captured = String::from_utf8_lossy(&captured).into_owned();
    assert!(
        captured.contains(SENTINEL),
        "log capture saw nothing: our subscriber is installed but its own sentinel \
         never reached the sink, so any \"not in the log\" assertion on this text \
         would pass vacuously ({} bytes captured)",
        captured.len()
    );
    captured
}
