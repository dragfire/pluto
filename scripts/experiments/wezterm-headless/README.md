# WezTerm headless feasibility probe

This bounded macOS experiment measures whether a pinned headless WezTerm mux
server can expose ordered physical history and screen rows, geometry, and
cursor state, then compares selected observations against tmux after sending
bytes from Pluto's production Crossterm backend. All vendor APIs, row indices,
escape parsing, and process control stay inside this experiment. It adds no
production extension point. Its cancellation gate also guards a runtime fix
for slow UI acknowledgement during a burst of streamed text.

The measured build is the official WezTerm
[`20240203-110809-5046fc22`](https://github.com/wez/wezterm/releases/tag/20240203-110809-5046fc22),
source commit [`5046fc225992db6ba2ef8812743fadfdfe4b184a`](https://github.com/wez/wezterm/tree/5046fc225992db6ba2ef8812743fadfdfe4b184a).
The official [macOS release archive](https://github.com/wez/wezterm/releases/download/20240203-110809-5046fc22/WezTerm-macos-20240203-110809-5046fc22.zip)
has SHA-256
`e77388cad55f2e9da95a220a89206a6c58f865874a629b7c3ea3c162f5692224`;
the release metadata and checksum are retained under
[`artifacts/release-pin`](artifacts/release-pin/).

## Reproduction

All investigation captures and receipts are preserved in the
[evidence archive](artifacts/wezterm-headless-evidence.tar.gz), with its
[SHA-256 checksum](artifacts/wezterm-headless-evidence.sha256) and
[manifest](artifacts/evidence-manifest.json). Restore the original paths before
following receipt links in this README or the completed plans:

```sh
cd scripts/experiments/wezterm-headless/artifacts
shasum -a 256 -c wezterm-headless-evidence.sha256
tar -xzf wezterm-headless-evidence.tar.gz
```

Each archived file was verified against its original SHA-256 before packaging.
Extracted evidence and new run directories are ignored by Git; the archive
keeps the complete investigation without adding thousands of generated files
to the source tree.

Extract that release and pass the matching binaries to the probes:

```sh
python3 scripts/experiments/wezterm-headless/run_fidelity.py \
  --server /path/to/WezTerm.app/Contents/MacOS/wezterm-mux-server \
  --wezterm /path/to/WezTerm.app/Contents/MacOS/wezterm

python3 scripts/experiments/wezterm-headless/run_resize.py \
  --server /path/to/WezTerm.app/Contents/MacOS/wezterm-mux-server \
  --wezterm /path/to/WezTerm.app/Contents/MacOS/wezterm

python3 scripts/experiments/wezterm-headless/run_comparison.py \
  --server /path/to/WezTerm.app/Contents/MacOS/wezterm-mux-server \
  --wezterm /path/to/WezTerm.app/Contents/MacOS/wezterm
```

The comparison harness builds its standalone encoder helper offline with a
path dependency on `pluto-tui`. To emit the exact production byte cases by
themselves, run:

```sh
cargo run --offline \
  --manifest-path scripts/experiments/wezterm-headless/encoder/Cargo.toml \
  --target-dir /private/tmp/pluto-wezterm-encoder-target
```

Runs create unique evidence directories under `artifacts/`, use a fresh
temporary `HOME`, XDG directories, config, socket, and controlled producer,
and clean only their owned processes and runtime state. They do not read or
modify the developer's terminal config. The comparison also uses a fresh tmux
server and pane per case. These runs were measured on macOS 27.0 arm64 with
Python 3.14.6 and tmux 3.6b; other operating systems and WezTerm releases are
not covered.

## Capture fidelity

The first probe creates an exact 40×10 pane. It writes 215 numbered history
rows, with positional blanks at generated rows 50 and 100, then separately
writes visible rows around interior and trailing blanks and hides the cursor
at viewport position `(7,3)`. The accepted run retained the exact newest 200
history rows, including both blanks, and the six-row capacity truncation;
three captures from distinct atomic snapshot writes agreed at each phase. The
neutral result keeps only ordered rows, geometry, and `{x, y, visible}` cursor
state.

`get_lines_as_text` trims accumulated text and loses positional blank rows, so
it is recorded only as a diagnostic. The capture uses
`get_lines_as_escapes`; the strict experiment parser accepts printable ASCII,
only directly probed Unicode scalars in the application run, the finite SGR
grammar described under Scope, explicit CRLF physical-row delimiters, and the
verified `ESC ( B` G0 ASCII designation. It rejects unsupported controls,
missing rows, and printable unterminated tails. Within an explicitly observed
row it may pad cells to the captured width; it never invents physical rows or
history boundaries.

The first two repeat-capture attempts stalled before producing three distinct
captures. Sampling advanced after automatic config reload was disabled and
snapshot files were placed outside the config directory. The cause of those
initial stalls was not isolated, so this records the successful setup rather
than attributing the stalls to a particular watcher or timer behavior.

Accepted fidelity evidence:

- [Lead reproduction observation](artifacts/20261001T174309Z-6791-0690d09a/observation.json)
- [Capture events and raw snapshots](artifacts/20261001T174309Z-6791-0690d09a/)
- [Mutation validation receipt](artifacts/lead-validation-20261001T145907Z/mutations.json)

## Split-pane resize

The resize probe placed a target pane at the top-left of a fixed 81×21 tab,
with quiet right and bottom neighbors. It confirmed the target at 40×10 before
writing 24 distinctive 75-character lines, then used the pinned CLI's
`adjust-pane-size` route for these exact sequences:

```text
40×10 → 32×10 → 32×7 → 40×7 → 40×10
40×10 → 40×7 → 40×10  (independent height-only cycle)
```

All 24 markers and all 1,800 logical characters remained in order at every
checkpoint. During the combined width-and-height cycle, retained native
history counts were `39 → 63 → 65 → 41 → 38`; the returned physical grid lost
one trailing blank row and its naturally advanced cursor differed from the
initial seed. The independent height-only cycle measured `38 → 41 → 38` and
returned with the same physical rows and cursor as its own starting
checkpoint. This establishes split-pane resizing and reflow observation only;
it does not measure whole-tab resize or promise identical scrollback after
width reflow.

Accepted resize evidence:

- [Resize summary](artifacts/20261001T173232Z-80365-58184da7/resize-results.json)
- [Full command and observation receipts](artifacts/20261001T173232Z-80365-58184da7/)

## Production-byte comparison

The standalone Rust encoder helper calls `pluto_tui::backend::CrosstermBackend`
and `RenderLine`, then emits the exact bytes for 12 cases: two bottom-ending
scroll-region fixtures (40×5, region top 0; 40×4, region top 1) and two clear
modes (`ClearVisible` and `Clear(FromCursorDown)`) at 8×4. Each clear mode
covers an empty display, two written rows, four written rows, a blank middle
row, and an explicit blank tail. The harness appends a separate OSC title
marker for readiness; it does not move the cursor or alter grid contents.

Each terminal receives those same production bytes in a fresh pane. The probe
captures history and the full physical screen separately, records geometry
and cursor state, and takes three agreeing quiet captures from each terminal.
It pads cells only inside explicitly captured rows. The fixtures retained at
most four history rows, below WezTerm's configured 200-row capacity and
tmux's 10,000-row limit; no observed difference is capacity truncation. For
this pinned build, `wezterm cli list --format json` also reports cursor
coordinates and visibility; the comparison checks them against Lua captures.

| Cases | Result | Native history at first difference |
| --- | --- | --- |
| Scroll region, top 0 | Equal | Both retain `r0` |
| Scroll region, top 1 | Different | tmux retains `r1`; WezTerm retains none |
| Clear modes, empty displays (2 cases) | Equal | Both retain none |
| Clear modes, each non-empty shape (8 cases) | Different | tmux retains rows (`r0` first), including blank positions; WezTerm retains none |

All 12 cases had matching geometry, complete visible rows, and visible cursor
`(0,0)`. Three cases were equal; nine differed only in native history. The
nonzero-top observation alone does not establish a shipped Pluto defect: the
current driver paths generally use region top zero, and this probe does not
replay every production `FrameDriver` sequence.

The [accepted comparison result](artifacts/comparison-20261001T175407Z-34516-54581ca5/comparison-results.json)
contains exact encoder bytes and first differences. Each case directory
retains raw terminal captures, full observations, command outputs and stderr,
CLI/Lua cursor agreement, encoder bytes and hash, capture identities, and
cleanup receipts. The [lead's independent reproduction](artifacts/comparison-20261001T175407Z-34516-54581ca5/lead-review.json)
confirmed all 12 observations. The earlier incomplete run remains in
`artifacts/` as a failure receipt; it stopped when a long UNIX socket path
exceeded the platform limit, and the accepted run uses short isolated path
prefixes.

## Selected FrameDriver lifecycle comparison

`run_driver_sequences.py` builds the separate `driver-sequences` helper from
the local offline Cargo project. That helper obtains bytes from Pluto's actual
`FrameDriver` and `CrosstermBackend` public APIs using closed scenario and
outcome enums. The runner sends each delta through persistent producer FIFOs
to persistent tmux and WezTerm panes and captures three stable observations at
each checkpoint. Every capture retains the full history, physical screen,
geometry, and cursor state; separate contracts check ordered cement/live
markers, shell location, and cursor placement.

The 13 scenarios cover the eight narrow-pane cases from
[`tmux_terminal_conformance.rs`](../../../pluto-cli/tests/tmux_terminal_conformance.rs)
(`batch-append`, `reconstruction`, `live-growth`, three overlay/shell
transitions, and pane heights two and one), an in-place cursor-bearing update,
complete and bounded replay followed by ordinary append, and two resize/replay
cycles. The bounded replay is followed by a full canonical frame; its expected
terminal rows keep the bounded subset and append the new row. This exercises
the driver's emission watermark without expecting omitted rows to reappear.

The resize cases use a fixed 81×21 window with quiet right and bottom
neighbors. One follows 40×10 → 32×7 → 40×10; the other changes only height,
40×10 → 40×7 → 40×10. At each native resize the runner captures before
replaying the driver's actual reconstruction bytes, then captures again.
The separate OSC title value is used only to synchronize capture readiness; it
does not move the cursor or alter screen contents.

The final run measured 13 scenarios and 47 checkpoints. All tmux and WezTerm
observations matched, all independent marker/shell/cursor contracts passed,
and there were no infrastructure or cleanup failures. The lead's independent
reproduction compared exact delta bytes and all 47 neutral observations; it
also confirmed cleanup of the target and both owned neighbors in each resize
case. The nine history differences in the preceding synthetic comparison did
not recur in these selected production lifecycle sequences. This does not
cover every `FrameDriver` path.

- [Implementation run](artifacts/driver-sequences/20261001T192028Z-16762-b1308f7c/run.json)
- [Independent reproduction review](artifacts/driver-final-reproduction/20261001T192032Z-17345-68d61ed5/lead-review.json)
- [Exact delta and observation comparison](artifacts/driver-final-reproduction/20261001T192032Z-17345-68d61ed5/independent-reproduction.json)
- [One-row delta-slice mutation caught by both terminal adapters](artifacts/driver-validation-mutations/one-row-delta-slice-20261001T191427Z/validation.json)
- [Batch-prefix mutation that remained observationally idempotent](artifacts/driver-validation-mutations/delta-slice-20261001T191155Z/validation.json)
- [Constructor cleanup fault validation](artifacts/driver-validation-gates/constructor-failure/validation.json)

## Reducer-driven wrapping and resize gate

The opt-in `terminal-compare` xtask gate runs the 13 FrameDriver scenarios
above and a test-only application exporter. It pins `tmux 3.6b`,
`wezterm 20240203-110809-5046fc22`, and
`wezterm-mux-server 20240203-110809-5046fc22`, builds the ignored exporter offline, requires
exactly one matching test to run, and compares three stable captures at each
checkpoint:

```sh
cargo xtask terminal-compare \
  --server /path/to/WezTerm.app/Contents/MacOS/wezterm-mux-server \
  --wezterm /path/to/WezTerm.app/Contents/MacOS/wezterm \
  --tmux /path/to/tmux \
  --artifacts scripts/experiments/wezterm-headless/artifacts/terminal-compare
```

The exporter drives the real `UiState` reducer and private
`ActiveRenderer<CrosstermBackend<SharedBytes>>`. It creates ten completed turns
with long response rows, types a three-line composer draft through reducer
events, performs an ordinary update, a bounded replay at 40 columns, and an
ordinary append after that bounded replay. It then measures native resize,
live-only preview, and settled reconstruction at 32 columns, followed by the
same preview/reconstruction at 40 columns. The nine UI checkpoints retain the
real bytes and check exact expected cement/live rows, geometry, and caret. The
preview contract starts at its explicit row-2 origin and includes the exact
cleared tail; history remains a separate diagnostic there because native
resize may reflow it before replay.

The same test emits 11 direct Crossterm glyph probes. Each writes `A<glyph>B`
at the top-left and verifies the captured UTF-8 row and native cursor advance
against that scalar's declared cell width. The finite vocabulary is `·`, `↑`,
`↓`, `─`, `│`, `╭`, `╮`, `╯`, `╰`, `✨`, and `❯`; `✨` occupies two cells. These
probes justify only the parser width table for this fixture, not general Unicode
support. Fixed independent controls pin wrapped response rows and multiline
input at both 40 and 32 columns. Complete cement and live row lists are also
checked against the private [application expectations](application_expectations.py)
before they become terminal obligations.

The exporter calls the reducer and renderer directly. It does not run the full
interactive event loop or exercise its resize timer. The accepted application
run matched tmux and WezTerm at all 20 checkpoints, with no contract,
infrastructure, or cleanup failures:

- [Application run and checkpoint summary](artifacts/application-wrap-development/20261001T204349Z-70062-39a5fee7/run.json)
- [Independent fixed-content review](artifacts/application-wrap-development/20261001T204349Z-70062-39a5fee7/independent-application-review.json)
- [Raw export, per-checkpoint captures, exact bytes, and cleanup receipts](artifacts/application-wrap-development/20261001T204349Z-70062-39a5fee7/)
- [Final full xtask gate: 14 scenarios and 67 checkpoints](artifacts/application-final-gate/20261001T204956Z-87172-15a89a54/run.json)
- [Independent exact byte/observation reproduction and cleanup](artifacts/application-final-gate/20261001T204956Z-87172-15a89a54/independent-reproduction.json)
- [Final fixed-content review](artifacts/application-final-gate/20261001T204956Z-87172-15a89a54/independent-application-review.json)
- [Actual renderer mutations rejected in both terminals](artifacts/application-final-mutations/validation.json)
- [Completed application gate report](../../../docs/plans/done/WEZTERM_APPLICATION_WRAP_GATE.md)

`run_driver_sequences.py --application-wrap` runs a fresh application-only
measurement. `--application-export PATH` is a development-only replay hook for
source-derived exporter mutations; `--check` without that hook always creates a
fresh reducer-driven export.

## Full-process streaming and resize gate

The separate process gate launches the real Pluto binary with a private local
HTTP/SSE model fixture. Prompts enter through the terminal's keyboard path.
It holds a response open while resizing, checks canonical transcript wrapping
before releasing that response, then checks completion, composer reuse, durable
messages, and clean exit. This crosses the event loop and transport boundaries
that the reducer-driven exporter above does not exercise.

```sh
cargo build --locked -p pluto-cli --bin pluto
cargo xtask terminal-process \
  --server /path/to/WezTerm.app/Contents/MacOS/wezterm-mux-server \
  --wezterm /path/to/WezTerm.app/Contents/MacOS/wezterm \
  --pluto target/debug/pluto
```

All three binary paths are required; `--artifacts` optionally selects the
receipt directory. The command is opt-in and does not run in normal gate tiers.
The [completed process plan](../../../docs/plans/done/WEZTERM_PROCESS_GATE.md) records its
boundary, synchronization, acceptance requirements, and coverage limits.
The accepted run passed nine checkpoints and three real HTTP requests. Both
isolated timer mutations failed the exact held-stream wrap guard. Complete
receipts include raw captures, finite native glyph-width probes, request and
persistence checks, and cleanup verification.

## Interruption and second-process resume gate

The lifecycle gate interrupts a held partial answer through the real Escape key,
checks partial persistence and composer reuse, then exits during another held
answer. It launches a distinct Pluto process with `--resume` against the same
isolated home and workspace. Restoration must be idle, preserve both partial
answers and interruption causes, and send no request automatically during the
recorded observation interval. A new keyboard prompt must carry that exact
durable context to the local model and complete successfully.

```sh
cargo build --locked -p pluto-cli --bin pluto
cargo xtask terminal-lifecycle \
  --server /path/to/WezTerm.app/Contents/MacOS/wezterm-mux-server \
  --wezterm /path/to/WezTerm.app/Contents/MacOS/wezterm \
  --pluto target/debug/pluto
```

The three binary paths are required; `--artifacts` selects an optional receipt
root. This command is separate from the resize gate and normal gate tiers.
The [lifecycle plan](../../../docs/plans/done/WEZTERM_INTERRUPTION_RESUME_GATE.md)
records the stable contracts and capture limits. The final independent run
passed 25 stable checkpoint sets, three exact requests, and two distinct clean
process exits. Both compiled persistence mutations were rejected, and startup
failure cleanup was verified against a reintroduced deadlock. It exercises plain assistant
text without tools; approval modals, tool descendants, and arbitrary Unicode
remain outside this fixture.

## Continuous streaming, approval and process-tree cancellation

The separate cancellation gate keeps paced and bursty SSE text flowing until
the application closes the connection. It proves visible progress before Escape,
measures connection closure and editable-composer recovery separately, and checks
that SQLite and the next request retain the exact partial, including text already
visible before Escape. Three distinct native generations guard each stable idle
checkpoint; bounded observation windows check that cancellation starts no request.

```sh
cargo build --locked -p pluto-cli --bin pluto
cargo xtask terminal-cancel \
  --server /path/to/WezTerm.app/Contents/MacOS/wezterm-mux-server \
  --wezterm /path/to/WezTerm.app/Contents/MacOS/wezterm \
  --pluto target/debug/pluto
```

The gate also distinguishes Escape rejecting an approval modal from Escape
cancelling an approved shell process tree. It checks real side effects, typed
tool results, child process death, and restoration in a distinct `--resume`
process followed by a new prompt. All commands stay inside the isolated workspace;
the model is localhost with a synthetic credential. The command remains opt-in.
Resume displays the latest 12 rendered blocks; the full persisted conversation
and both tool-call/result pairs remain in the next provider request.

The private parser adds the exact observed reset-plus-reverse SGR `0;7` for the
selected approval row. Native cursor probes separately establish one-cell widths
for the fixture's selection/tool glyphs, braille spinner frames, wider logo strokes
and Return hint (`▸•✓✗⊘→…⠋⠙⠹⠸⠼⠴⠦⠧⠇⠏╷╵├┬↵`). Other scalars and controls
still fail closed; rendition attributes are outside the grid equality contract.

The final fixture reproduced a 3.178-second UI delay while connection closure
took 0.012 seconds. During cancellation, the runtime now reduces every queued
text/reasoning chunk in order while deferring its ordinary draw. Ticks, keys,
other events and the actual cancellation acknowledgement still draw. A fixed
debug-build run restored the composer in 0.101 seconds, retaining every saved
chunk. These are local fixture measurements; the two-second gate threshold is
a regression budget for this workload.

The [completed cancellation plan](../../../docs/plans/done/WEZTERM_CANCELLATION_GATE.md)
records the final runs, independent raw/SQLite reviews, compiled approval and
process-group mutations, source-backed profiler and failure cleanup checks.
Both broken tool builds complete the full fixture and fail the intended semantic
contract; a surviving child is reported and safely cleaned up by the harness.

## Pinned source references

The adapter decisions were checked against source at the selected commit:

- [`wezterm-mux-server/src/main.rs`](https://github.com/wez/wezterm/blob/5046fc225992db6ba2ef8812743fadfdfe4b184a/wezterm-mux-server/src/main.rs): server startup and `mux-startup` hook ordering.
- [`lua-api-crates/mux/src/lib.rs`](https://github.com/wez/wezterm/blob/5046fc225992db6ba2ef8812743fadfdfe4b184a/lua-api-crates/mux/src/lib.rs): exact-size `mux.spawn_window` interface.
- [`mux/src/renderable.rs`](https://github.com/wez/wezterm/blob/5046fc225992db6ba2ef8812743fadfdfe4b184a/mux/src/renderable.rs): physical and scrollback bounds, total row accounting, and stable cursor row semantics.
- [`lua-api-crates/mux/src/pane.rs`](https://github.com/wez/wezterm/blob/5046fc225992db6ba2ef8812743fadfdfe4b184a/lua-api-crates/mux/src/pane.rs): `get_lines_as_text` and `get_lines_as_escapes` behavior.
- [`lua-api-crates/termwiz-funcs/src/lib.rs`](https://github.com/wez/wezterm/blob/5046fc225992db6ba2ef8812743fadfdfe4b184a/lua-api-crates/termwiz-funcs/src/lib.rs): physical-line escape serialization and explicit CRLF delimiters.
- [`termwiz/src/render/terminfo.rs`](https://github.com/wez/wezterm/blob/5046fc225992db6ba2ef8812743fadfdfe4b184a/termwiz/src/render/terminfo.rs): terminfo renderer used by the capture serializer; its pinned caller selects truecolor.
- [`lua-api-crates/time-funcs/src/lib.rs`](https://github.com/wez/wezterm/blob/5046fc225992db6ba2ef8812743fadfdfe4b184a/lua-api-crates/time-funcs/src/lib.rs): scheduled callback lifecycle.
- [`pluto-cli/tests/tmux_terminal_conformance.rs`](../../../pluto-cli/tests/tmux_terminal_conformance.rs): source fixture operations used to select the bounded production-byte cases.

## Scope and validation

The parser accepts only `0`, `0;1`, `0;7`, and `39` SGRs plus observed truecolor
`38:2::r:g:b` with channels in range; its rejected-control error retains the
raw offset and nearby text. The pinned `termwiz-funcs` source configures its
`TerminfoRenderer` for truecolor, and the selected release's raw captures show
the colon-form encoding. Unicode support is limited to the directly probed
fixture scalars documented above; other Unicode, cell attributes, whole-tab
resize, other operating systems, other emulator releases, and additional
production sequences remain unmeasured. The cancellation fix changes runtime
redraw scheduling; production renderer policy and framework terminal support
code are unchanged. The retained [workspace test gate](artifacts/cancellation-gates/workspace.log)
passed 1,772 tests with three existing ignored. The [strict-parser foundation recheck](artifacts/application-final-foundation/comparison-20261001T223003Z-25922-ef6186b4/independent-foundation-review.json)
preserved all twelve earlier cases. Workspace formatting, standalone helper
rustfmt, Python syntax, local README links, and `git diff --check` passed.
