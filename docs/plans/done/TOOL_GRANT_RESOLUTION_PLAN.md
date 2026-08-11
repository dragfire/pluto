# Tool Grant Resolution: auto-approve and session-scoped grants

## Status

Implemented. The engine now resolves host grants through `GrantResolution`,
supports per-run `AllowSession` grants keyed by tool and approval reason, and
honors global `[tools].approval = "auto_approve"`, `--yolo`, and the interactive
`/yolo` toggle. The CLI shows the active policy in a protected status-line
segment, including in Zen mode, and records a session update for every toggle.

## Context

Every `bash` call prompts for approval, including read-only ones. This is structural:

- `BashTool::execution_requirement` (`pluto-engine/src/tools/bash.rs:74-91`) has two arms and
  **both** end in `HostApproval` when no sandbox runner is configured — `Sandboxed` without a
  runner yields `HostApproval(SandboxUnavailable)`, `Host` yields
  `HostApproval(ExplicitHostRequest)`. A default install has no `[tools.sandbox_runner]`, so
  nothing escapes the gate.
- There is no allowlist, policy tier, or auto-approve anywhere in the engine.
- The UI already renders **"Approve for this session"** (`ui/model.rs:623`,
  `ui/components/approval.rs:74`), but it is a deliberate no-op: `model.rs:898` re-stashes the
  approval and returns `None`, and `state.rs:270` declines to confirm on it. The doc comment
  at `model.rs:617` says so. From the user's seat it is a button that does nothing.

This cannot be fixed in `pluto-cli`. Three engine-side blockers:

| Blocker | Location |
|---|---|
| `ExecutionGrant::host_approved()` is `pub(crate)` — the CLI cannot construct a host-approved grant | `tools/mod.rs:69` |
| The FSM rewrites the transition to `AwaitingApproval` whenever `approval_reasons` is non-empty, before the CLI is consulted | `agent/runner.rs:664-679` |
| `ApprovalDecision` is `AllowOnce \| Deny` — no variant means "and keep allowing" | `agent/protocol.rs:166` |

Suppressing the prompt alone is not enough: the non-approval dispatch path passes
`ExecutionGrant::sandboxed()` (`runner.rs:781`, `runner.rs:846`), which yields
`ToolError::HostApprovalRequired` from `execute_call` (`tools/mod.rs:208`). **Auto-approve is
not "skip the gate" — it is "resolve the grant differently."**

Auto-approve and session-scoped grants are the same seam. Build it once; both become
configuration on top of it.

## The seam

```
  tool.execution_requirement(args, ctx)               [bash.rs:74]
            │
            ├── Sandboxed ────────────────────────► dispatch(sandboxed())
            │
            └── HostApproval(reason)
                      │
                      ▼
           ┌──────────────────────────┐
           │  resolve_grant(policy,   │   ◄── NEW. Everything lands here.
           │    session_grants,       │
           │    tool, reason)         │
           └──────────────────────────┘
                │              │
         AutoApproved      NeedsAsk(reason)
                │              │
                │              ▼
                │       AwaitingApproval    [runner.rs:675]
                │              │
                │       AllowOnce / AllowSession / Deny
                │              │
                ▼              ▼
         dispatch(host_approved())   /   dispatch(host_denied())
```

Today `runner.rs:631-646` builds `HashMap<CallId, ApprovalReason>` and `runner.rs:837` keys
the grant off `approval_reasons.contains_key(&call.id)`. Replacing the *value* type with a
resolution is what makes auto-approve expressible — a call can then be "needed approval,
already have it" rather than only "needs asking" or "never asked".

## Changes

### 1. `pluto-engine/src/tools/mod.rs` — express the resolution

```rust
/// How a call that requires host approval got — or did not get — it.
pub enum GrantResolution {
    /// Policy or a live session grant already covers this call.
    AutoApproved(ApprovalReason),
    /// The host must be asked.
    NeedsAsk(ApprovalReason),
}
```

Keep `ExecutionGrant::host_approved()` `pub(crate)`. The CLI still must not mint grants; the
policy decision stays in the engine, which is the property worth preserving.

### 2. `pluto-engine/src/tools/context.rs` — static policy on `ExecutionPolicy`

Add an `approval: ApprovalPolicy` field with `Ask` (default) and `AutoApprove`.
`ExecutionPolicy` is the right home: it already reaches the seam via
`&self.execution_context`, and it is already built from `[tools]`, where `sandbox_runner`
lives. Follow the existing builder shape (`with_external_runner`, `context.rs:94`) rather than
widening `ExecutionPolicy::new`, whose three positional args are already at the limit.

### 3. `pluto-engine/src/agent/runner.rs` — the resolver

- Add `session_grants: RwLock<HashSet<(String, ApprovalReason)>>` to `AgentRunner`
  (`runner.rs:80`), initialized empty in `new` (`runner.rs:111`). Session grants are mutable
  per-run, so they cannot live on the cloneable `ExecutionPolicy`.
- Key on `(tool_name, ApprovalReason)`, not tool alone. Granting because no sandbox is
  configured is a different decision from granting an explicit host-execution request;
  collapsing them silently widens the second.
- At `runner.rs:631-646`, change the map to `HashMap<CallId, GrantResolution>` and consult
  policy plus session grants when a reason comes back.
- At `runner.rs:664-679`, enter `AwaitingApproval` only if some value is `NeedsAsk`.
- At `runner.rs:837-847`, select the grant from the resolution: `AutoApproved` →
  `host_approved()`, `NeedsAsk` → the decision, absent → `sandboxed()`.

Preserve the existing batch semantics: one `ApprovalDecision` covers every call in the batch
that needed one. Do not make it per-call as a side effect.

### 4. `pluto-engine/src/agent/protocol.rs` — `ApprovalDecision::AllowSession`

Add the variant. On receipt, insert `(tool, reason)` into `session_grants`, then treat it as
`AllowOnce` for the current batch. Match sites are exhaustive per `AGENTS.md`, so the compiler
lists every site needing an update — `runner.rs:839` and the CLI mapping.

### 5. `pluto-cli` — small

- `ui/model.rs:886-900`: map `ApprovalAction::AllowSession` to the new decision; delete the
  no-op arm and the now-stale doc comment at `model.rs:617-619`.
- `ui/state.rs:270`: drop the `!= AllowSession` guard so confirming it works.
- A config key under `[tools]` and a `--yolo` flag. **Load from the global config only.**
  There is no repo-level `pluto.toml` loading today (the `dir.join("pluto.toml")` hits in
  `pluto-cli/src/config.rs` are all test temp dirs) — keep it that way for this key. A
  repo-settable auto-approve is exactly the prompt-injection hole
  `docs/ARCHITECTURE_PERMISSIONS.md` §3 describes, and the workspace-trust gate that document
  names as the defense does not exist.
- Auto-approve must be *visible* while active. The status line is already segment-configurable
  (`ui/model.rs:319` `StatusLine`), so a segment is the natural fit — but adding one is a
  render-policy change; see the gate below.

### 6. `docs/ARCHITECTURE_PERMISSIONS.md` — stop asserting fiction

That document describes `PermissionProfile` (`Relaxed`/`Balanced`/`Strict`), `ToolPolicy`
(`Read`/`Write`/`Danger`), `tools.overrides`, a `~/.pluto/trust.db` with Merkle config
hashing, `pluto trust`, and TTL-scoped grants. None of it exists:
`rg 'PermissionProfile|enum ToolPolicy|AutoApprove'` over `pluto-engine/src` returns nothing,
and the real `ToolsConfig` (`pluto-engine/src/config.rs:298`) holds only `max_output_bytes`,
`max_file_bytes`, `command_timeout_secs`, and `sandbox_runner`. Per `AGENTS.md` — *"Do not
leave a doc asserting something the code contradicts"* — add a `## Status` block marking §2
Phase 2 onward as aspirational, and describe what actually ships: `ExecutionRequirement`,
`ExecutionGrant`, `GrantResolution`, and the new policy.

## Test gate

- `pluto-engine` unit tests for the resolver: `Ask` with no grant → `NeedsAsk`; `AutoApprove`
  → `AutoApproved`; session-grant hit → `AutoApproved`; session grant for a *different*
  `ApprovalReason` → still `NeedsAsk`. The last one is what catches a too-wide key.
- `pluto-engine/tests/agent_fsm_test.rs` already exercises the approval FSM. Extend it so an
  auto-approved batch never enters `AwaitingApproval`, and so `AllowSession` suppresses the
  prompt on a *second* call to the same tool.
- `cargo test -p pluto-cli`
- `cargo test -p pluto-tui --all-features --all-targets`
- `cargo check -p pluto-cli --all-targets` and `cargo check -p pluto-tui --all-targets`
- `cargo clippy -p pluto-cli -p pluto-tui --all-targets -- -D warnings`, `cargo fmt --check`
- Boundary check: `rg -n '\b(Screen|CommandRegistry|cement_live_separator)\b' pluto-tui/src`
  must produce no matches.
- **Profiling and benchmark gate:** an auto-approve status segment adds a render state, so
  `pluto-cli/src/ui/profile.rs`, `pluto-cli/src/ui/bench.rs`, and `pluto-cli/benches/commands.rs`
  must be inspected — `commands.rs` already carries statusline workloads from commit `8a6dcf6`.
  Either extend them or state why no change is needed.
- New goldens for the status segment via `cargo insta review`.

## Verification

1. With approval left at `ask` (the default), `bash` still prompts — no regression.
2. Approve one `bash` call with **"Approve for this session"**; the next `bash` call runs
   without a prompt, and the indicator reflects it.
3. Enable auto-approve; `bash` runs unprompted from the first call, with a persistent visible
   indicator.
4. Restart: the session grant is gone (per-run, by design); the config key persists.

## Sequencing

Land §1–§3 first, with resolver tests green and behavior unchanged at `ApprovalPolicy::Ask`.
That is a pure refactor and reviewable on its own. Then §4–§5 as one change, then §6.
