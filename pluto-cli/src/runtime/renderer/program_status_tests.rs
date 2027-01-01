use super::*;
use crate::runtime::event_loop::{UiMessage, reduce_ui_message};
use crate::ui::command::test_registry;
use crate::ui::contract::{Key, Reducer, UiEvent};
use pluto_engine::agent::AgentEvent;
use std::io::Write;
use std::sync::{Arc, Mutex};

#[derive(Clone, Default)]
struct Bytes(Arc<Mutex<Vec<u8>>>);

impl Write for Bytes {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn reports(bytes: &[u8]) -> Vec<String> {
    let text = String::from_utf8_lossy(bytes);
    let mut synchronized = false;
    let mut reports = Vec::new();
    for (index, _) in text.match_indices('\x1b') {
        let tail = &text[index..];
        if tail.starts_with("\x1b[?2026h") {
            synchronized = true;
        } else if tail.starts_with("\x1b[?2026l") {
            synchronized = false;
        } else if tail.starts_with("\x1b]7501;") {
            assert!(!synchronized, "report inside synchronized frame");
            reports.push(tail.split_once("\x1b\\").unwrap().0.to_string());
        }
    }
    reports
}

#[test]
fn program_status_changes_survive_pending_resize_and_ignore_ticks_and_chunks() {
    let bytes = Bytes::default();
    let mut renderer = ActiveRenderer::with_backend(
        CrosstermBackend::with_writer(bytes.clone()),
        Theme::dark(),
        80,
        24,
        Position::new(0, 0),
        None,
    );
    let mut state = UiState::new(test_registry());
    renderer.report_status(&state);
    renderer
        .render(&mut state, 80, 24, FrameRequest::Update)
        .unwrap();
    for _ in 0..3 {
        reduce_ui_message(UiMessage::Tick, &mut state);
        renderer.report_status(&state);
    }
    state.reduce(UiEvent::Paste("secret prompt".into()));
    state.reduce(UiEvent::Key(Key::Enter));
    renderer.observe_resize(90, 24, true, Instant::now());
    assert!(renderer.resize_pending());
    renderer.report_status(&state);
    for _ in 0..3 {
        reduce_ui_message(
            UiMessage::Agent(AgentEvent::TextChunk("secret chunk".into())),
            &mut state,
        );
        renderer.report_status(&state);
    }
    renderer
        .render(&mut state, 90, 24, FrameRequest::ResizePreview)
        .unwrap();
    reduce_ui_message(
        UiMessage::Agent(AgentEvent::PromptTurnComplete {
            response: "secret answer".into(),
        }),
        &mut state,
    );
    renderer.report_status(&state);
    for _ in 0..3 {
        reduce_ui_message(UiMessage::Tick, &mut state);
        renderer.report_status(&state);
    }
    drop(renderer);
    let bytes = bytes.0.lock().unwrap();
    let reports = reports(&bytes);
    assert_eq!(
        reports,
        [
            "\x1b]7501;state=idle:app=pluto:msg=V2FpdGluZyBmb3IgcHJvbXB0",
            "\x1b]7501;state=working:app=pluto:msg=V29ya2luZw==",
            "\x1b]7501;state=done:app=pluto:msg=VHVybiBjb21wbGV0ZWQ=",
            "\x1b]7501;state=clear:app=pluto",
        ]
    );
    assert!(bytes.ends_with(b"\x1b]7501;state=clear:app=pluto\x1b\\"));
}

#[test]
fn program_status_unwind_ends_sync_before_clear() {
    let bytes = Bytes::default();
    let result = std::panic::catch_unwind({
        let bytes = bytes.clone();
        move || {
            let mut renderer = ActiveRenderer::with_backend(
                CrosstermBackend::with_writer(bytes),
                Theme::dark(),
                80,
                24,
                Position::new(0, 0),
                None,
            );
            renderer.report_status(&UiState::new(test_registry()));
            renderer
                .backend_mut()
                .command(pluto_tui::backend::TerminalCommand::BeginSynchronizedUpdate)
                .unwrap();
            panic!("test unwind");
        }
    });
    assert!(result.is_err());
    let bytes = bytes.0.lock().unwrap();
    assert_eq!(reports(&bytes).len(), 2);
    assert!(bytes.ends_with(b"\x1b[?2026h\x1b[?2026l\x1b]7501;state=clear:app=pluto\x1b\\"));
}

#[test]
fn program_status_explicit_cleanup_is_not_repeated_on_drop_and_unused_backends_stay_silent() {
    let bytes = Bytes::default();
    {
        let mut renderer = ActiveRenderer::with_backend(
            CrosstermBackend::with_writer(bytes.clone()),
            Theme::dark(),
            80,
            24,
            Position::new(0, 0),
            None,
        );
        renderer.report_status(&UiState::new(test_registry()));
        renderer.finish_status();
    }
    assert_eq!(reports(&bytes.0.lock().unwrap()).len(), 2);
    let bytes = Bytes::default();
    drop(CrosstermBackend::with_writer(bytes.clone()));
    assert!(bytes.0.lock().unwrap().is_empty());
}

#[test]
fn program_status_write_failure_does_not_end_the_session() {
    #[derive(Debug)]
    struct Gone;
    impl Write for Gone {
        fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
            Err(std::io::Error::from(std::io::ErrorKind::BrokenPipe))
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut renderer = ActiveRenderer::with_backend(
        CrosstermBackend::with_writer(Gone),
        Theme::dark(),
        80,
        24,
        Position::new(0, 0),
        None,
    );
    renderer.report_status(&UiState::new(test_registry()));
    renderer.finish_status();
}
