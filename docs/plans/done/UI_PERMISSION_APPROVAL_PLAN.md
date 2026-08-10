# Permission approval UI

## Status

Shipped in the approval-prompt UI change.

## Delivered

- Approval requests render as a focused, palette-style list with command
  context, reason text, numbered actions, selected-row styling, and navigation
  help.
- The composer and status line are hidden while approval is pending; the
  existing composer is restored after rejection.
- Allow-once and reject use the existing engine decision contract. The
  session-scoped action remains visible but inert until session grant plumbing
  exists. Reject-with-feedback currently falls back to deny while restoring the
  composer and displaying the rejection summary.
- Reducer, golden, benchmark, and deterministic profiler coverage protect the
  state transition and render geometry.
