# Finch for Visual Studio Code

Syntax highlighting, Markdown fenced code block highlighting, official Finch bird icons, comment and bracket ergonomics, and zero-dependency `finch-lsp` language intelligence for [Finch](../../README.md) (`.finch`) source files in Visual Studio Code (as well as VS Code Insiders, Cursor, and VSCodium).

## Features

- **Exact Finch syntax highlighting (`syntaxes/finch.tmLanguage.json`)** — TextMate grammar (`source.finch`) covering Finch keywords, contextual actor declarations and `move` arguments, prelude built-ins (`print`, `assert`, `precondition`, `scoped`, `withScope`), core types and traits, function/type declarations, ordered argument labels (`label:`), leading-dot enum cases (`.ok`, `.err`, `.some`, `.none`), `#if` / `#elseif` / `#else` / `#endif` directives, `@Test` and `#expect`, single-line / multiline / raw strings with escapes and recursive `\(...)` / `\#(...)` / `\##(...)` interpolation, `///` doc comments, nestable `/* ... */` block comments, numeric literals, and Finch operators (`->`, `=>`, `&+`, `&-`, `&*`, `?.`, `??`, `?`, `!`, `..<`, `...`).
- **Markdown ` ```finch ` highlighting (`syntaxes/markdown-finch.json`)** — injects `source.finch` into fenced `finch` blocks inside `.md` files.
- **Official Finch bird icons (`icons/finch.svg`, `icons/finch_dark.svg`)** — light and dark SVG language icons.
- **Editor ergonomics (`language-configuration.json`)** — `//` and `/* ... */` comment toggling, bracket matching, auto-closing and surrounding pairs, folding markers, indentation rules, and automatic `///` doc-comment continuation on Enter.
- **Zero-dependency `finch-lsp` client (`extension.js` + `lsp-client.js`)** — talks directly to `finch-lsp` over JSON-RPC 2.0 `Content-Length` stdio framing without requiring `npm install` or `node_modules`:
  - Live diagnostics (with severity, error codes, source, and related locations)
  - Hover documentation
  - Inferred types beside names without annotations, including tuple bindings and closure parameters
  - Go to Definition
  - Find References & Document Highlights
  - Document Outline & Workspace Symbols
  - Completions (triggered on `.` and `:`)
  - Signature Help (triggered on `(` and `,`)
  - Status bar indicator (`Finch LSP`), `Finch Language Server` output channel, and automatic crash recovery

## Installation

Use **Editor → Inlay Hints** to control type hints. For example,
`let count = 3` shows `: Int` next to `count`. Replacing `3` with `3.5`
changes the hint to `: Float64` without saving. Run **Finch: Restart
Language Server** after updating `finch-lsp`. Older servers still provide
their existing features.

### One-command installer (`install.sh`)

```sh
./editors/vscode/install.sh
```

This idempotent script:

1. Copies the extension cleanly to `~/.vscode/extensions/finch-lang.finch-lang-0.1.0` (and also into `~/.vscode-insiders/extensions`, `~/.cursor/extensions`, and `~/.vscodium/extensions` if those editor directories exist).
2. When `crates/finch-lsp/Cargo.toml` and `cargo` are present, builds `cargo build --release -p finch-lsp` and installs the binary to `~/.cargo/bin/finch-lsp` (or `~/.local/bin/finch-lsp` if `~/.cargo/bin` does not exist).

To install only the VS Code extension without building `finch-lsp`:

```sh
./editors/vscode/install.sh --no-lsp
```

Reload VS Code (**Command Palette → Developer: Reload Window**) after installing.

## Settings

| Setting | Type | Default | Description |
| --- | --- | --- | --- |
| `finch.lsp.enable` | `boolean` | `true` | Enable or disable the `finch-lsp` language server. |
| `finch.lsp.path` | `string` | `""` | Custom path to the `finch-lsp` executable. When empty, searches `FINCH_LSP_BIN`, `~/.cargo/bin/finch-lsp`, `~/.local/bin/finch-lsp`, and `PATH`. |
| `finch.trace.server` | `"off" \| "messages" \| "verbose"` | `"off"` | Trace JSON-RPC traffic between VS Code and `finch-lsp` in the **Finch Language Server** output channel. |

If `finch-lsp` is not yet installed, syntax highlighting, Markdown highlighting, and icons still work normally and the LSP client stays quietly idle without error popups.

## Commands

- **Finch: Restart Language Server** (`finch.restartServer`) — cleanly shuts down and restarts `finch-lsp` (also triggered by clicking the **Finch LSP** status bar item).
