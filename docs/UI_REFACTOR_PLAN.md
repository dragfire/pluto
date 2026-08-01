# Pluto CLI UI Architecture

## Goal

Keep terminal rendering deterministic and testable while preserving the
inline live-region interaction. The UI is a value pipeline:

```text
AgentEvent / Key / Tick
          |
          v
      Screen model
          |
          | layout(screen, width, height, theme)
          v
        Frame
          |
          | repaint(previous, next)
          v
       Vec<TermOp>
          |
          v
   TermSink (stdout or virtual terminal)
```

The model, layout, and repaint functions do not perform I/O. Terminal size
and spinner ticks enter through function arguments or model events; no UI
layer reads terminal state or wall-clock time.

## Model

`pluto-cli/src/ui/model.rs` owns `Screen`, the complete UI state:

- `live`: the currently changing content;
- `cemented`: completed content that must remain in scrollback;
- `input`: the editable prompt;
- token counters and spinner tick;
- a busy flag used by the driver to ignore idle ticks.

`Screen::on_event` maps `AgentEvent` values to model transitions. A change
between reasoning and assistant text cements the previous content. Tool
results are cemented before the model returns to a thinking spinner. User
input is cemented as an echo when submitted. Cancellation clears only the
live content, so partial output is not incorrectly preserved as completed
output.

Cemented items receive monotonically increasing IDs. `Frame` can therefore
reflow old content after a resize without `repaint` emitting it a second time.

## View

`pluto-cli/src/ui/view.rs` contains the pure `layout` function. It is the only
place that knows about:

- `termimad` markdown rendering;
- Unicode display-width wrapping;
- theme styling;
- spinner rows;
- physical row counts.

`Frame::height` is calculated from the exact rows that will be written. If
live content plus the input bar exceeds the supplied terminal height,
`Renderer` asks `Screen` to cement the live content and lays it out again.
This prevents cursor-up clamping from leaving ghost content at the top of a
short terminal.

## Terminal Operations

`pluto-cli/src/ui/term.rs` defines the small terminal IR:

- `HideCursor` and `ShowCursor`;
- `MoveUp` and `MoveToColumn`;
- `ClearFromCursorDown`;
- `Write` for styled rows and CRLF separators.

`repaint` is pure. It erases exactly the previous frame's live/input height,
writes newly cemented rows, writes the new live rows, and redraws the input.
`StdoutSink` translates operations to crossterm. `VirtualTerminal` interprets
the same operations into a screen buffer and scrollback buffer for behavioral
tests.

## Driver

`main.rs` owns the event loop and supplies terminal dimensions to
`Renderer::draw`. Agent events and ticks are forwarded through a UI message
channel. The driver calls `runner.prompt` and `runner.cancel`; it does not
construct engine input messages or maintain a second agent phase machine.

The mock driver supports deterministic built-in scripts and JSONL fixtures:

```text
cargo run -- --mock
cargo run -- --mock-fixture pluto-cli/fixtures/complex.jsonl
cargo run -- --mock-playback pluto-cli/fixtures/complex.jsonl
cargo run -- --mock-playback-all
```

`--mock-fixture` waits for each user prompt, then replays the next fixture
segment. `--mock-playback` drives prompts, events, cancellation, and quit
without keyboard input. `--mock-playback-all` splices every bundled fixture
into one back-to-back timeline (timestamps rebased, intermediate `Quit`s
dropped), useful for a full demo or soak. Fixture timestamps are absolute
`at_ms` offsets from the beginning of playback and must be nondecreasing:

```jsonl
{"at_ms":0,"kind":"prompt","text":"Inspect the repository"}
{"at_ms":100,"kind":"text_chunk","text":"The answer starts here."}
{"at_ms":300,"kind":"turn_complete"}
{"at_ms":450,"kind":"quit"}
```

Supported actions include `prompt`, `text_chunk`, `reasoning_chunk`,
`tool_started`, `tool_result`, `stream_usage`, `turn_complete`, `error`,
`cancel`, and `quit`. The fixture playback uses the same runner event channel
and public prompt/cancel APIs as the normal CLI path.

## Bug Coverage

| Issue | Value-pipeline fix |
|---|---|
| Input line off-by-one | `wrap_text` determines input rows directly |
| CJK and emoji width | `unicode-width` display columns |
| Content taller than terminal | cement and re-layout policy |
| Missing terminal-height awareness | `layout` receives terminal height |
| Finalized content losing the input bar | every frame contains input rows |
| Render/count mismatch | frame height derives from rendered rows |
| Cancellation aborting the driver | driver requests cooperative `runner.cancel()` |
| Idle tick redraws | tick advances model only while busy |
| Duplicated app/display state | `Screen` is the UI source of truth |

## Tests

The CLI tests cover:

- model transitions and cementing;
- Unicode wrapping and ANSI stripping;
- frame height and tall-content policy;
- repaint behavior through `VirtualTerminal`;
- end-to-end frame repaint assertions on visible terminal rows;
- all mock scripts producing terminal events.
- JSONL parsing, timestamp validation, prompt segmentation, and bundled
  complex fixtures.
