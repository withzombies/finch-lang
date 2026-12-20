# `finch-diagnostics`

Keep source positions and messages consistent across the compiler,
linter and editor. A [`SourceMap`](src/source_map.rs) assigns each source
file an ID. A [`Span`](src/span.rs) holds that ID and a half-open range of
UTF-8 byte offsets. The end offset is just past the last byte.

Use a [`Diagnostic`](src/diagnostic.rs) with a stable code, a primary
label on the offending source and a secondary label when another site
explains it. Add a note that helps the reader act. Collect results in a
`DiagnosticBag` and sort them deterministically before display.

[Terminal rendering](src/emitter.rs) handles plain and colored output.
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
