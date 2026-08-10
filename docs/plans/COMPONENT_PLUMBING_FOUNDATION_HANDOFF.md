# Component Plumbing Foundation

## Status

Implemented in the current UI and engine plumbing. This document records the
handoff boundaries and the invariants future component work should preserve.

## Scope

The UI uses a thin, statically registered overlay host. `Screen` owns one
optional `OverlayState`; the model picker is the first registered variant.
Overlay behavior returns `OverlayAction` values (`Noop`, `Close`, `Emit`, or
`CloseAndEmit`) and the reducer routes overlay input before approval, composer,
and palette behavior. A future overlay adds its state, view, key handler, and
one enum/layout registration entry; no dynamic plugin registry is involved.

Frames carry the generic `FramePresentation` marker (`Inline` or
`Fullscreen`). The model picker is an inline live-region panel rendered below
cemented transcript rows and above the composer; its navigation and search
updates use the normal live repaint paths. Layout and `Screen` still assign the
marker per overlay, so a future overlay that genuinely owns the viewport can
use `Fullscreen`; the runtime renderer retains the canonical purge/reflow path
for those presentation transitions.

The engine exposes `ModelDescriptor` as the provider-neutral catalog DTO. The
TOML-facing `ModelConfig` remains inside engine configuration/provider setup;
the interactive CLI receives descriptors and does not consume those TOML
structs directly.

Model-switch persistence is a UI concern. The UI records one pending intent
(`id`, reasoning effort, and persistent/session-only policy), ignores another
request while it is pending, and commits only an accepted engine result. The
engine acknowledgement carries only the validated id and reasoning effort.
Persistent preferences are emitted only after acceptance and only for a
persistent intent; rejection clears the intent, leaves the active model alone,
and adds the existing notice.

## Verification

The focused UI tests cover overlay input precedence, picker navigation/search,
effort/provider selection, presentation markers, redraw anchors, pending switch
serialization, accepted/rejected acknowledgements, and descriptor conversion.
`ui::bench::Workload::ModelPicker` exercises inline live-region growth/shrink
and repeated overlay redraws using the production frame/compiler/driver APIs.
