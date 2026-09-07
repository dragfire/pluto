//! Capturing what actually reaches the log, for tests that assert on it.
//!
//! One *global* subscriber, installed once, with a sink swapped in under a
//! lock. A per-call `with_default` is thread-local while tracing's callsite
//! interest cache is global, so under a parallel run a callsite could be
//! cached as uninteresting and the capture came back empty about one run in
//! three.

use std::sync::{Arc, Mutex, OnceLock};

type Sink = Arc<Mutex<Vec<u8>>>;

static SINK: Mutex<Option<Sink>> = Mutex::new(None);
static CAPTURING: Mutex<()> = Mutex::new(());
static INSTALLED: OnceLock<()> = OnceLock::new();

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
/// Captures are serialized against each other; events from other threads that
/// happen to run inside the window land in the buffer too, which is why
/// callers assert on their own sentinels rather than on the whole text.
pub fn capture<T>(body: impl FnOnce() -> T) -> String {
    INSTALLED.get_or_init(|| {
        let subscriber = tracing_subscriber::fmt()
            .with_writer(|| SinkWriter)
            .with_ansi(false)
            .with_max_level(tracing::Level::TRACE)
            .finish();
        // An error means something else installed one first; the capture then
        // sees nothing and the assertion says so.
        let _ = tracing::subscriber::set_global_default(subscriber);
    });

    let _capturing = CAPTURING
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let buffer: Sink = Arc::new(Mutex::new(Vec::new()));
    *SINK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Arc::clone(&buffer));

    body();

    *SINK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
    let captured = buffer
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    String::from_utf8_lossy(&captured).into_owned()
}
