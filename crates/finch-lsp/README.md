# `finch-lsp`

The Finch language server speaks LSP over standard input and output.
[Install the toolchain](../../scripts/install-finch.sh) and configure
your editor to start `finch lsp` or `finch-lsp --stdio`. Open the directory
containing `finch.toml` so the server can resolve packages and imported
Rust APIs. A standalone script also works.

## Try it

Open [the workspace demo](../../examples/workspace_demo/finch.toml).
Hover over a call for its signature and documentation. Jump to its
definition, find references, or request completions after a module name
and a dot. Document and workspace symbols are available for navigation.

With inlay hints enabled, `let names = ["wren", "finch"]` shows `: [String]`
beside `names`. The `textDocument/inlayHint` handler matches source names
to checked types in the current buffer. It returns type hints in the
requested UTF-16 range and skips explicit annotations and unresolved types.

In a function, declare `var count = 1` and read it without changing it.
The `finch-lint` warning offers a quick fix to replace `var` with `let`.
The edit applies to the unsaved buffer. When the client supports
versioned document changes, the edit names the exact document version.

The server reports compiler diagnostics from `finch` and default warnings
from [`finch-lint`](../finch-lint/README.md). It waits for a successful
type check before offering lints. To include extended design warnings,
pass the following field in the client's `initialize` parameters.

```json
{
  "initializationOptions": {
    "lint": { "extended": true }
  }
}
```

See [editor setup](../../guide/src/testing-formatting-and-editors.md#language-server-finch-lsp)
for VS Code, IntelliJ IDEA, RustRover, Vim and Neovim.

## Working on the server

[Transport](src/transport.rs) reads and writes framed JSON-RPC messages.
[Workspace discovery](src/workspace.rs) combines files on disk and open
buffers, then caches the checked snapshot used by [analysis providers](src/analysis/).
Use the [position helpers](src/position.rs) for conversions between UTF-8
bytes and editor UTF-16 positions. [Quick fixes](src/analysis/actions.rs)
must use the same snapshot as the diagnostic. Ask the
[cursor tokens](src/analysis/cursor_tokens.rs) what stands at the cursor. They
come from the lexer, so a name is a whole identifier and the text of a string
or a comment is not code. Do not scan the bytes of the document.

```sh
cargo test --locked -p finch-lsp --test project_discovery_matrix
cargo test --locked -p finch-lsp
```
