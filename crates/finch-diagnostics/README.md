# `finch-diagnostics`

Keep source positions and messages consistent across the compiler,
linter and editor. A [`SourceMap`](src/source_map.rs) assigns each source
file an ID. A [`Span`](src/span.rs) holds that ID and a half-open range of
UTF-8 byte offsets. The end offset is just past the last byte.

Use a [`Diagnostic`](src/diagnostic.rs) with a stable code, a primary
label on the offending source and a secondary label when another site
explains it. Add a note that helps the reader act. Collect results in a
`DiagnosticBag` and sort them deterministically before display.

[The catalog](src/codes.rs) lists every code once with a constant and a
summary. Add a new code there. Its test fails on a code that a crate
writes and the catalog lacks, and on an entry that no crate writes. A code
keeps its meaning: `E9001` is an internal error of MIR lowering only.

[Terminal rendering](src/emitter.rs) handles plain and colored output
through `DiagnosticEmitter::new(map, color)`.
The [language server](../finch-lsp/src/position.rs) converts spans to UTF-16
positions at the editor boundary. [Unified diffs](src/diff.rs) are shared by
[`finch fmt --check`](../finch-fmt/README.md) and
[`finch lint --dry-run`](../finch-lint/README.md).

```sh
cargo test --locked -p finch-diagnostics
cargo test --locked -p finch-lsp --test project_discovery_matrix lint_actions
```

For a location change, test text before and after a multibyte character
and an empty range at end of file.
