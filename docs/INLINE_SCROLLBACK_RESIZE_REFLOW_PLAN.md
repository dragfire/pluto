# Main-Buffer Scrollback Resize Reflow

## Status

Implemented.

Pluto keeps the main terminal buffer and native scrollback. `Screen` is the
canonical logical transcript; terminal history is a replaceable projection.
Resize previews render only live content. A settled resize purges physical
history, renders a capped canonical suffix at the final width, inserts it
through a restricted scroll region, and redraws the bottom-aligned live
viewport.

## Runtime protocol

- Resize events update `TranscriptReflowState` and move a trailing 75 ms
  deadline.
- Live previews are coalesced to a 16 ms cadence.
- Agent, tick, command, paste, and keyboard events continue reducing while a
  resize is pending. Any visible model change marks the next preview dirty.
- Preview layout is read-only and cannot cement live content.
- At the quiet deadline the runtime queries the terminal size again. A changed
  result starts a new trailing interval instead of rebuilding an intermediate
  size.
- A successful rebuild schedules one 75 ms settled-size recheck.
- A resize observed while streaming schedules another immediate rebuild when
  the stream becomes idle, including completion, cancellation, and error
  transitions.
- Widths below the reserved-content minimum defer visible rendering without
  clearing the pending rebuild.

The cursor position is queried before constructing Crossterm's `EventStream`,
so a cursor-position response cannot be consumed as an input event. The
startup cursor row anchors the initial inline viewport and preserves shell
output until the first resize reconstruction.

## Canonical history

Ordinary updates retain append-once cement emission. Resize previews render
only `LiveContent`. Settled reconstruction performs one final-size overflow
normalization, then renders cemented items newest-to-oldest until the replay
row limit is satisfied.

The history tail renderer:

- preserves chronological item and separator ownership;
- trims excess rows only from the oldest emitted edge;
- retains every logical `CementedItem` in `Screen`;
- advances the emission watermark across the complete logical cement state,
  including items omitted by the physical replay cap;
- uses the active skin and theme.

`ui.resize_reflow_max_rows` defaults to `10_000`. Zero resolves to unlimited.
Persistence updates existing UI selections without deleting this key.

## Terminal transaction

Resize preview and reconstruction use synchronized updates, hidden cursor
state, absolute positioning, and an explicit bottom-aligned `InlineViewport`.
The final terminal column remains reserved to avoid wrap-pending behavior.

A reconstruction transaction:

1. begins a synchronized update and hides the cursor;
2. resets margins and purges the visible screen plus scrollback;
3. creates a history-only scroll region when a history band exists;
4. inserts canonical history with styled writes separated by CRLF;
5. resets margins;
6. clears and redraws the complete clipped live viewport;
7. restores the caret and cursor;
8. ends the synchronized update and flushes once.

Ordinary finalized-history insertion uses the same restricted scroll region
without purging prior history. Ordinary no-append typing retains the surgical
relative-cursor path.

Cleanup attempts margin reset, cursor restoration, synchronized-update end,
and flush after every backend failure. If cleanup also fails, the original
rendering error is retained.

Terminals with no valid history band keep canonical history in memory and show
only the clipped live tail. A later larger resize rebuilds native history.

## Renderer parity

The production backend, legacy `TermSink`, and shadow renderer share layout,
history selection, viewport geometry, emission state, and render intent. Their
terminal encoders remain independent.

`VirtualTerminal` models absolute movement, scroll margins, region scrolling,
row-zero history promotion, visible clearing, scrollback purge, synchronized
updates, and deterministic resize. Resize correctness tests assert the
source-backed post-resize rebuild rather than treating clip/pad geometry as a
terminal oracle.

## Verification coverage

Coverage includes:

- configuration defaults, unlimited resolution, and persistence;
- trailing debounce, observed/rebuilt separation, dirty previews, late
  rechecks, and post-stream repair;
- preview purity and top-clipped bottom-aligned live layout;
- exact capped history tails, separator ownership, Unicode width, styles, and
  logical watermark advancement;
- one-column and one-row terminals;
- exact ANSI synchronized-update, movement, margin, clear, and purge encoding;
- injected failure at every backend command/write/flush boundary;
- new/legacy/shadow convergence and resize property sequences;
- a named rapid-resize streaming regression;
- a Unix/macOS tmux integration test using an isolated server and deterministic
  playback fixture.

The renderer profiler reports preview duration, reflow layout duration,
formatted/replayed rows, payload bytes, purge count, preview count, settled
rebuild count, and post-stream rebuild count. Its production resize workload
contains more logical history than the 10,000-row default, active markdown
reasoning, alternating width/height previews, one settled replay, and one
post-consolidation replay. Renderer and allocation benchmarks exercise the
same public production driver paths.

## Accepted tradeoffs

- The first resize reconstruction may discard shell scrollback from before
  Pluto started.
- Native terminal replay is capped while the full logical transcript remains
  in memory.
- Replayed history uses the currently active theme.
- Alternate-screen mode is outside this change.
