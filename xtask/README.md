# xtask

The repo's gate, as a program. Not part of the product — it is excluded from
`default-members`, so a bare `cargo build` or `cargo test` skips it.

```bash
cargo xtask fast     # fmt, clippy, and the tests that run in seconds
cargo xtask full     # fast + suites needing a terminal or a build of every target
cargo xtask deep     # full + the slow proptest sweep (1024 cases)

cargo xtask merge <branch>   # run the gate and merge <branch> into master
```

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
