# repomap

tree-sitter repository mapping: walk a repo, parse each source file, and elide
function bodies so the result is a structural map — signatures and declarations
without implementations — small enough to hand to a model as context.

> **Not wired in.** Nothing in `pluto-engine` or `pluto-cli` calls this crate
> today. It is a standalone experiment kept in the workspace, and it builds and
> tests with everything else. Do not read its presence as a Pluto feature.

## Surface

- `AstParser` — per-language trait. An implementation supplies a tree-sitter
  `Language` and an `elision_query` with a `@func_body` capture; the trait's
  default methods handle parsing and elision.
- `RustParser` — the one implementation so far.
- `RepoMap` — walks a directory with `ignore` (so `.gitignore` is respected)
  and assembles the elided output.

Adding a language means implementing `AstParser` and writing its elision query.

## Tests

```bash
cargo test -p repomap
```

## License

MIT OR Apache-2.0, at your option. See the [workspace README](../README.md).
