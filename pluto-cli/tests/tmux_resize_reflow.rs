//! Native-history rebuild regressions, driven through a real terminal.
//!
//! Cemented transcript rows live in the terminal's own scrollback and are
//! emitted exactly once, so every rebuild — a resize reflow, a theme swap —
//! has to purge and replay them. Nothing below the driver can observe whether
//! that actually happened, which is why these tests run tmux.

#![cfg(unix)]

pub mod support;

use std::path::Path;
use std::time::Duration;

use support::{IsolatedHome, LaunchSpec, TmuxSession, require_tmux};

/// Lines of the first turn, each of which must appear exactly once. Compact
/// activity keeps provider reasoning private, so the durable receipt replaces
/// the reasoning headline that older versions exposed. Losing one means a
/// rebuild dropped history; seeing one twice means a rebuild appended instead
/// of replacing.
const TURN_ONE: [&str; 4] = [
    "Inspect the repository and summarize the architecture",
    "The workspace contains a CLI and an",
    "The UI is driven by a value-based screen model",
    "✓ Ran $ ls pluto-cli",
];

/// Whether every box border in `capture` is closed on the line that opens it.
///
/// A half-drawn border is the signature of a frame captured mid-rebuild, at an
/// intermediate width. The turn rail's `╭─ n calls` header is deliberately
/// unclosed and is not a border, so it is excluded — a run of dashes is what
/// distinguishes the input box from the rail.
fn borders_balanced(capture: &str) -> bool {
    capture
        .lines()
        .filter(|line| !line.trim_start().starts_with("╭─ "))
        .all(|line| {
            line.contains('╭') == line.contains('╮') && line.contains('╰') == line.contains('╯')
        })
}

/// Everything below the session header.
///
/// The wordmark is lettering, not a box: its P row closes with a lone `╯`,
/// which `borders_balanced` would read as a half-drawn border. The header is
/// cemented first and separated from the transcript by a blank line. The tip
/// can sit beside any wordmark row, so its position is not the header's end.
fn below_session_header(capture: &str) -> &str {
    match capture.find(HEADER_HINT) {
        Some(index) => capture[index..]
            .split_once("\n\n")
            .map_or(capture, |(_, body)| body),
        None => capture,
    }
}

/// Stable across tip selection, widths, and glyph modes.
const HEADER_HINT: &str = "✨ ";

fn occurrences(haystack: &str, needle: &str) -> usize {
    haystack.match_indices(needle).count()
}

#[test]
fn rapid_resize_while_streaming_rebuilds_native_tmux_history() {
    if !require_tmux("tmux resize regression") {
        return;
    }

    let package = Path::new(env!("CARGO_MANIFEST_DIR"));
    let workspace = package
        .parent()
        .expect("pluto-cli package has a workspace parent");
    let binary = Path::new(env!("CARGO_BIN_EXE_pluto"));
    // A fixture of its own, whose last line sits ten minutes out so playback
    // never reaches the `Quit` that `play_automated` sends when a timeline
    // runs dry. `complex.jsonl` quits at 1850 ms — once pluto exits, the
    // alternate screen goes with it and the capture is empty, so this test
    // used to be racing a shutdown it could not see.
    let fixture = package.join("fixtures/resize-reflow.jsonl");
    let server = start_playback(workspace, binary, &fixture);

    // Wait on the app, not the clock. Under a parallel workspace run, process
    // start and every tmux round trip stretch far enough that a fixed sleep
    // began the resizes before the first frame existed.
    let started = server.capture_until(Duration::from_secs(15), |capture| {
        capture.contains(TURN_ONE[0])
    });
    assert!(
        started.contains(TURN_ONE[0]),
        "pluto never rendered its first frame:\n{started}"
    );

    for (width, height) in [(44, 12), (96, 28), (38, 10), (110, 20), (52, 14), (88, 24)] {
        // A detached one-pane tmux window has no sibling pane from which
        // `resize-pane` can take cells, so resize the owning window first.
        // The explicit pane resize remains the operation under test.
        server.resize(width, height).expect("resize tmux terminal");
        std::thread::sleep(Duration::from_millis(55));
    }

    // Poll for the settled frame rather than guessing when it arrives: the
    // last resize is followed by a rebuild and a settled-size recheck, and how
    // long those take is exactly what varies with machine load.
    let capture = server.capture_until(Duration::from_secs(10), |capture| {
        TURN_ONE.iter().all(|line| occurrences(capture, line) == 1)
            && occurrences(capture, "transcript · 42/200k") == 1
            && borders_balanced(capture)
    });

    for unique in TURN_ONE {
        assert_eq!(
            occurrences(&capture, unique),
            1,
            "{unique:?} was lost or duplicated after resize:\n{capture}"
        );
    }
    assert_eq!(
        occurrences(&capture, "transcript · 42/200k"),
        1,
        "expected one live status footer:\n{capture}"
    );
    assert!(
        borders_balanced(below_session_header(&capture)),
        "partial border from an intermediate width:\n{capture}"
    );
}

fn start_playback(workspace: &Path, binary: &Path, fixture: &Path) -> TmuxSession {
    TmuxSession::start(
        IsolatedHome::mock_playback(),
        LaunchSpec {
            binary,
            args: vec!["--mock-playback".into(), fixture.display().to_string()],
            workspace,
            width: 100,
            height: 30,
            linger_after_exit: true,
        },
    )
    .expect("start isolated tmux server")
}

/// A palette is live chrome, even when its unfiltered form exceeds the pane.
/// The short filtered frame must replace that clipped predecessor in place;
/// allowing the normal relative repaint to follow it scrolls the root menu into
/// tmux history. A virtual terminal cannot establish this contract because the
/// observed failure is the emulator's native-scrollback behavior.
#[test]
fn filtering_an_overflowing_palette_does_not_append_root_rows_to_tmux_history() {
    if !require_tmux("tmux overflowing-palette regression") {
        return;
    }

    let package = Path::new(env!("CARGO_MANIFEST_DIR"));
    let workspace = package
        .parent()
        .expect("pluto-cli package has a workspace parent");
    let binary = Path::new(env!("CARGO_BIN_EXE_pluto"));
    let server = TmuxSession::start_with_ui_experiments(
        IsolatedHome::mock_playback(),
        LaunchSpec {
            binary,
            args: vec!["--mock".into()],
            workspace,
            width: 120,
            height: 24,
            linger_after_exit: false,
        },
        "",
    )
    .expect("start isolated overflowing-palette server");

    let started = server.capture_until(Duration::from_secs(15), |capture| capture.contains("│ ❯"));
    assert!(
        started.contains("│ ❯"),
        "Pluto never rendered its editable composer:\n{started}"
    );

    server.send_text("/").expect("open the root palette");
    let root = server.capture_until(Duration::from_secs(10), |capture| {
        capture.contains("  diff         show this session's workspace changes")
            && capture.contains("│ ❯ /")
    });
    assert!(
        root.contains("  diff         show this session's workspace changes"),
        "the root palette never reached the overflowing form:\n{root}"
    );

    server.send_text("m").expect("filter the palette to /m");
    let filtered = server.capture_until(Duration::from_secs(10), |capture| {
        capture.contains("Command palette /m") && capture.contains("│ ❯ /m")
    });
    assert!(
        filtered.contains("Command palette /m"),
        "the first filtered palette did not render:\n{filtered}"
    );

    server.send_text("o").expect("filter the palette to /mo");
    let capture = server.capture_until(Duration::from_secs(10), |capture| {
        capture.contains("Command palette /mo") && capture.contains("│ ❯ /mo")
    });
    assert!(
        capture.contains("Command palette /mo"),
        "the final filtered palette did not render:\n{capture}"
    );
    assert!(
        !capture.contains("  diff         show this session's workspace changes"),
        "the root palette leaked into native scrollback:\n{capture}"
    );
    assert!(
        !capture.contains("  provider     manage providers"),
        "another root-only palette row leaked into native scrollback:\n{capture}"
    );
}

/// A palette covers the transcript and gives it back. In a short pane the
/// rows it covers were being evicted into tmux's history on the way up and
/// redrawn from the canonical frame on the way down, so every open/close left
/// another copy of the session header above the transcript.
///
/// Only a real terminal can establish this: the duplicate lives in native
/// scrollback, which is the emulator's, not the application's.
#[test]
fn opening_and_closing_a_palette_does_not_duplicate_the_transcript() {
    if !require_tmux("tmux palette close regression") {
        return;
    }

    let package = Path::new(env!("CARGO_MANIFEST_DIR"));
    let workspace = package
        .parent()
        .expect("pluto-cli package has a workspace parent");
    let binary = Path::new(env!("CARGO_BIN_EXE_pluto"));
    let server = TmuxSession::start_with_ui_experiments(
        IsolatedHome::mock_playback(),
        LaunchSpec {
            binary,
            args: vec!["--mock".into()],
            workspace,
            // Short enough that the palette fills the pane, which is the
            // shape that displaces the transcript at all.
            width: 110,
            height: 14,
            linger_after_exit: false,
        },
        "",
    )
    .expect("start isolated palette-close server");

    let started = server.capture_until(Duration::from_secs(15), |capture| capture.contains("│ ❯"));
    assert!(
        started.contains("│ ❯"),
        "Pluto never rendered its editable composer:\n{started}"
    );

    for cycle in 1..=3 {
        server.send_text("/").expect("open the root palette");
        // A pane this short clips the palette's own header, so readiness is
        // keyed on a row that is actually on screen.
        const PALETTE_ROW: &str = "permissions  review and revoke saved approvals";
        let open = server.capture_until(Duration::from_secs(10), |capture| {
            capture.contains(PALETTE_ROW) && capture.contains("│ ❯ /")
        });
        assert!(
            open.contains(PALETTE_ROW),
            "cycle {cycle}: the palette never opened:\n{open}"
        );

        server.send_escape().expect("dismiss the palette");
        let closed = server.capture_until(Duration::from_secs(10), |capture| {
            !capture.contains(PALETTE_ROW)
        });
        assert!(
            !closed.contains(PALETTE_ROW),
            "cycle {cycle}: the palette never closed:\n{closed}"
        );

        // The wordmark's `>_` row is unique to the session header, and the
        // session has exactly one header however many times a palette has
        // covered it.
        assert_eq!(
            occurrences(&closed, ">_ │"),
            1,
            "cycle {cycle}: the header was duplicated by a palette open/close:\n{closed}"
        );

        server.send_key("BSpace").expect("clear the typed slash");
        server.capture_until(Duration::from_secs(10), |capture| capture.contains("│ ❯  "));
    }
}

// End-to-end smoke coverage of the final-state contract: real key routing, a
// real SIGWINCH and the emulator's own scrollback, which the virtual terminal
// only models.
//
// Not a regression guard for the deferral. Against a reintroduced defect this
// fails in roughly half of isolated runs and passes under parallel load,
// because the runtime's follow-up size recheck often repaints correctly before
// the pane settles. The deterministic guards are `pluto-tui`'s driver tests and
// `runtime::renderer`'s blocked-reflow tests.
//
// Only the height changes, so a dropped row is loss rather than a rewrap.
#[test]
fn resizing_under_an_open_palette_loses_no_transcript_row() {
    if !require_tmux("tmux resize-under-palette regression") {
        return;
    }

    let package = Path::new(env!("CARGO_MANIFEST_DIR"));
    let workspace = package
        .parent()
        .expect("pluto-cli package has a workspace parent");
    let binary = Path::new(env!("CARGO_BIN_EXE_pluto"));
    let fixture = package.join("fixtures/resize-reflow.jsonl");
    // Short enough that the palette fills the pane at this size and after the
    // resize below.
    let server = TmuxSession::start(
        IsolatedHome::mock_playback(),
        LaunchSpec {
            binary,
            args: vec!["--mock-playback".into(), fixture.display().to_string()],
            workspace,
            // Narrow enough that the transcript outgrows the pane, so keeping
            // it across the reconstruction requires native scrollback and not
            // just screen rows.
            width: 80,
            height: 14,
            linger_after_exit: true,
        },
    )
    .expect("start isolated resize-under-palette server");

    let started = server.capture_until(Duration::from_secs(15), |capture| {
        TURN_ONE.iter().all(|line| capture.contains(line)) && capture.contains("│ ❯")
    });
    for unique in TURN_ONE {
        assert!(
            started.contains(unique),
            "{unique:?} never rendered before the palette opened:\n{started}"
        );
    }

    // A pane this short clips the palette's own header, so readiness is keyed
    // on a row that is actually on screen.
    const PALETTE_ROW: &str = "permissions  review and revoke saved approvals";
    server.send_text("/").expect("open the root palette");
    let open = server.capture_until(Duration::from_secs(10), |capture| {
        capture.contains(PALETTE_ROW) && capture.contains("│ ❯ /")
    });
    assert!(
        open.contains(PALETTE_ROW),
        "the palette never opened:\n{open}"
    );

    // Still shorter than the palette, so the overlay fills the pane at both
    // sizes and the reflow has no rows to replay the transcript into.
    const GROWN_HEIGHT: u16 = 18;
    // The palette clips to the pane, so this row is on screen only once Pluto
    // has repainted for the taller pane — which is the observable that
    // separates "tmux resized" from "the application handled it".
    const GROWN_ONLY_ROW: &str = "provider     manage providers";
    assert!(
        !open.contains(GROWN_ONLY_ROW),
        "the readiness row was already visible before the resize, so it cannot \
         establish that the resize was handled:\n{open}"
    );
    server
        .resize(80, GROWN_HEIGHT)
        .expect("resize tmux terminal");
    // `borders_balanced` is not usable here: it needs the blank line below the
    // session header to skip the wordmark, and a covering palette removes it.
    let resized = server.capture_until(Duration::from_secs(10), |capture| {
        server.pane_height() == Some(GROWN_HEIGHT)
            && capture.contains(GROWN_ONLY_ROW)
            && capture.contains(PALETTE_ROW)
    });
    // Every condition waited on is asserted: `capture_until` also returns on
    // timeout, so checking a subset accepts the rest having never held.
    assert_eq!(
        server.pane_height(),
        Some(GROWN_HEIGHT),
        "tmux never applied the resize:\n{resized}"
    );
    assert!(
        resized.contains(GROWN_ONLY_ROW) && resized.contains(PALETTE_ROW),
        "Pluto never repainted the palette for the taller pane:\n{resized}"
    );

    server.send_escape().expect("dismiss the palette");
    // The reflow is deferred while the palette covers the pane, so the settled
    // reconstruction happens after this dismissal. Gate only on the palette
    // being gone and let quiescence establish that the reconstruction finished;
    // gating on the transcript itself would wait out a wrong frame.
    let closed = server
        .capture_when_stable(Duration::from_secs(10), |capture| {
            !capture.contains(PALETTE_ROW) && capture.contains("│ ❯")
        })
        .expect("the pane never settled after the palette closed");
    assert!(
        !closed.contains(PALETTE_ROW),
        "the palette never closed:\n{closed}"
    );
    assert!(
        borders_balanced(below_session_header(&closed)),
        "the settled frame was captured mid-repaint:\n{closed}"
    );

    for unique in TURN_ONE {
        assert_eq!(
            occurrences(&closed, unique),
            1,
            "{unique:?} was lost or duplicated by a resize under the palette:\n{closed}"
        );
    }
    assert_eq!(
        occurrences(&closed, ">_ │"),
        1,
        "the session header was lost or duplicated:\n{closed}"
    );
}

/// The SGR foreground sequence tmux reports for a theme role, e.g.
/// `38;2;149;127;184`. Read from the shipped asset rather than written as a
/// literal, so correcting a palette does not silently invalidate this test.
fn role_sequence(
    slug: &str,
    role: fn(&pluto_cli::theme::Theme) -> crossterm::style::Color,
) -> String {
    let theme_root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("pluto-cli package has a workspace parent")
        .join("pluto-tui");
    let catalog = pluto_cli::theme::ThemeCatalog::load(theme_root);
    let loaded = catalog
        .resolve(pluto_cli::theme::ThemeSelection::Bundled(slug.into()))
        .unwrap_or_else(|error| panic!("bundled theme {slug} must resolve: {error}"));
    let crossterm::style::Color::Rgb { r, g, b } = role(&loaded.theme) else {
        panic!("theme assets are always 24-bit colors");
    };
    format!("38;2;{r};{g};{b}")
}

/// `/theme` must recolor the transcript already in scrollback, not just the
/// live region and chrome. Cement is emit-once, so the switch only lands if
/// `ActiveRenderer::set_theme` schedules the reflow that purges and replays it.
#[test]
fn theme_switch_repaints_cemented_native_history() {
    if !require_tmux("tmux theme regression") {
        return;
    }

    let package = Path::new(env!("CARGO_MANIFEST_DIR"));
    let workspace = package
        .parent()
        .expect("pluto-cli package has a workspace parent");
    let binary = Path::new(env!("CARGO_BIN_EXE_pluto"));
    // The same never-quitting fixture the resize test uses: playback must
    // outlive the switch, or the alternate screen goes with the process.
    let fixture = package.join("fixtures/resize-reflow.jsonl");
    // Themes resolve relative to the working directory, so the workspace root
    // is not incidental here — from anywhere else the catalog is empty and
    // every switch is rejected.
    let server = start_playback(workspace, binary, &fixture);

    let started = server.capture_until(Duration::from_secs(15), |capture| {
        capture.contains(TURN_ONE[3])
    });
    assert!(
        started.contains(TURN_ONE[3]),
        "pluto never cemented its first turn:\n{started}"
    );

    let before = server.capture_pane(true);
    // Observe a role owned by the cemented transcript itself. `tool_call` used
    // to appear in the status line too, which let this assertion pass without
    // proving that native history had been repainted.
    let default_palette = role_sequence("ember-dark", |theme| theme.tool_result);
    let solarized = role_sequence("solarized-dark", |theme| theme.tool_result);
    assert!(
        before.contains(&default_palette),
        "expected the default palette's tool-result color ({default_palette}) before the switch"
    );

    server
        .run_checked(&[
            "send-keys",
            "-t",
            &server.pane,
            "/theme solarized-dark",
            "Enter",
            "x",
        ])
        .expect("submit the theme command and immediately start typing");

    let after = server.capture_pane_until(true, Duration::from_secs(10), |capture| {
        capture.contains(&solarized)
            && !capture.contains(&default_palette)
            && capture.contains("│ ❯ x")
    });
    assert!(
        after.contains(&solarized),
        "the tool headline kept its old color after /theme; \
         cemented rows were never repainted:\n{after}"
    );
    assert!(
        !after.contains(&default_palette),
        "part of the transcript is still painted in the previous palette:\n{after}"
    );

    assert_eq!(
        occurrences(&after, HEADER_HINT),
        1,
        "session header was duplicated by input immediately after the theme switch:\n{after}"
    );

    // A repaint that loses or duplicates history is not a repaint. Compare the
    // text, which the switch must leave exactly as it was.
    let plain = server.capture();
    for unique in TURN_ONE {
        assert_eq!(
            occurrences(&plain, unique),
            1,
            "{unique:?} was lost or duplicated by the theme repaint:\n{plain}"
        );
    }
    assert!(
        borders_balanced(below_session_header(&plain)),
        "partial border after the theme repaint:\n{plain}"
    );
}

/// Selecting `/model` closes a multi-row palette and surfaces an engine
/// rejection. Those former palette rows must be cleared rather than left as a
/// blank band before the composer.
#[test]
fn model_switch_closes_the_palette_without_a_blank_band() {
    if !require_tmux("tmux model-switch regression") {
        return;
    }

    let package = Path::new(env!("CARGO_MANIFEST_DIR"));
    let workspace = package
        .parent()
        .expect("pluto-cli package has a workspace parent");
    let binary = Path::new(env!("CARGO_BIN_EXE_pluto"));
    // A fixture of its own, identical to `resize-reflow` except that the turn
    // is held open. What this test proves — that the rejection notice owns
    // exactly one separator before the live transcript — only exists while the
    // assistant stream is live: the notice cements *above* the live region,
    // and that is what puts the transcript beneath it. `resize-reflow` calls
    // `turn_complete` 200ms after its last chunk, so the send raced completion
    // and the markdown cemented out from under the assertion. Widening the
    // window there would have retimed the three other tests sharing it.
    let fixture = package.join("fixtures/model-switch.jsonl");
    let server = start_playback(workspace, binary, &fixture);
    // The subject of this test is a *rejected* switch, and mock playback builds
    // no provider registry, so the rejection reads "invalid agent configuration:
    // unknown provider for model …". Declared, because the harness otherwise
    // treats that phrase as Pluto having failed — which is the point of the
    // check everywhere else.
    server.permit_failure("invalid agent configuration");
    server.permit_failure("unknown provider");
    let started = server.capture_until(Duration::from_secs(15), |capture| {
        capture.contains(TURN_ONE[2])
    });
    assert!(
        started.contains(TURN_ONE[2]),
        "pluto did not start:\n{started}"
    );

    server
        .run_checked(&[
            "send-keys",
            "-t",
            &server.pane,
            "/model mock/alternate",
            "Enter",
        ])
        .expect("type model command");
    // Wait for the whole shape the assertions below measure, not just for the
    // notice. The transcript line is already on screen from turn one, so the
    // condition is that it appears *again* beneath the rejection — which is
    // still streaming when the notice lands. Polling on the notice alone left
    // the assertions racing the stream.
    let rejection = "Model switch to mock/alternate rejected:";
    let capture = server.capture_until(Duration::from_secs(10), |capture| {
        let lines = capture.lines().collect::<Vec<_>>();
        lines
            .iter()
            .position(|line| line.contains(rejection))
            .is_some_and(|update| {
                lines[update + 1..]
                    .iter()
                    .any(|line| line.contains(TURN_ONE[2]))
            })
    });
    let lines = capture.lines().collect::<Vec<_>>();
    let update = lines
        .iter()
        .position(|line| line.contains(rejection))
        .expect("model-switch rejection was not rendered");
    let following = lines[update + 1..]
        .iter()
        .position(|line| line.contains("The UI is driven by a value-based screen model"))
        .map(|offset| update + 1 + offset)
        .expect("streaming transcript was not rendered after model-switch rejection");
    assert_eq!(
        following,
        update + 3,
        "the rejection notice owns exactly one separator before the live transcript:\n{capture}"
    );
    assert!(lines[update + 2].trim().is_empty());
}
