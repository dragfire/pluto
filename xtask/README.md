# xtask

The repo's gate, as a program. Not part of the product — it is excluded from
`default-members`, so a bare `cargo build` or `cargo test` skips it.

```bash
cargo xtask fast     # fmt, clippy, and the tests that run in seconds
cargo xtask full     # fast + suites needing a terminal or a build of every target
cargo xtask deep     # full + the slow proptest sweep (1024 cases)

cargo xtask terminal-compare --server /path/to/wezterm-mux-server \
    --wezterm /path/to/wezterm [--tmux /path/to/tmux] \
    [--artifacts /path/to/receipts]

cargo xtask terminal-process --server /path/to/wezterm-mux-server \
    --wezterm /path/to/wezterm --pluto /path/to/pluto \
    [--artifacts /path/to/receipts]

cargo xtask terminal-lifecycle --server /path/to/wezterm-mux-server \
    --wezterm /path/to/wezterm --pluto /path/to/pluto \
    [--artifacts /path/to/receipts]

cargo xtask terminal-cancel --server /path/to/wezterm-mux-server \
    --wezterm /path/to/wezterm --pluto /path/to/pluto \
    [--artifacts /path/to/receipts]

cargo xtask merge <branch>   # run the gate and merge <branch> into master
```

`terminal-compare` is an independent, opt-in gate for the selected production
rendering contracts measured in tmux 3.6b and headless WezTerm
`20240203-110809-5046fc22`. It requires Python 3, the local offline Rust build
dependencies, and explicit WezTerm binary paths; it does not download binaries.
tmux is located on `PATH` unless supplied. Binary/version mismatches, startup or
capture failures, contract violations, and cleanup failures return nonzero.
Exact bytes, repeated physical captures, and diagnostics are retained under the
supplied artifact root or the experiment's default artifact directory.

Relative binary and artifact paths resolve from the invoking directory. This
command does not run the fast/full/deep tiers. The
[experiment README](../scripts/experiments/wezterm-headless/README.md) describes
the selected cases and capture limits.

`terminal-process` exercises real keyboard input, HTTP streaming, and rapid
resize reconstruction. `terminal-lifecycle` exercises Escape cancellation of a
partial stream, composer reuse, active shutdown, and restoration in a second
Pluto process using the same isolated home. Both require an explicit Pluto
binary in addition to the pinned WezTerm binaries and retain captures, request,
persistence, and cleanup receipts. They are independent of the normal gate tiers.

`terminal-cancel` adds paced and bursty text streams that keep sending until
Escape closes the connection, measured cancellation latency, approval rejection,
approved tool process-tree cancellation, and a distinct process resuming without
replaying work. It uses the same explicit binaries and isolated local model, and
retains timing, tool, transcript, persistence, and cleanup evidence separately.

## Why it exists

[`AGENTS.md`](../AGENTS.md) documents what must be green before a change lands.
Pull requests and pushes to `master` run `fast` in CI; local hooks invoke the
same program. Before this shared gate existed, enforcement depended on whoever
remembered it, and four defects shipped in one session that the documented
gate would have caught.

Stating it once here means the git hook, an agent hook, and a person at a
terminal all run the same commands and cannot drift from each other or from the
document.

`fast` is deliberately short. A gate that takes a minute gets bypassed, and a
bypassed gate is worse than no gate, because it is still believed.

The crate has no dependencies on purpose: the gate has to run when the
workspace does not compile, which is exactly when a task runner that needs
building first is useless.

## License

MIT OR Apache-2.0, at your option. See the [workspace README](../README.md).
