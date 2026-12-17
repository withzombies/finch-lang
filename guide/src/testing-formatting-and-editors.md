# Testing, Formatting, and Editor Setup

Finch ships with built-in testing (`@Test` and `#expect`), a Markdown documentation test runner (`finch doctest`), an official lossless formatter (`finch fmt`), a Language Server Protocol server (`finch-lsp`), and first-class editor support for **Visual Studio Code**, **RustRover**, **IntelliJ IDEA**, **Vim**, and **Neovim**.

## Writing tests with `@Test` and `#expect`

Mark any zero-parameter test function with `@Test` and assert conditions with `#expect(...)`:

```finch
func clampPort(_ port: Int) -> Int {
    if port < 1 { return 1 }
    if port > 65535 { return 65535 }
    return port
}

@Test
func clampsOutOfRangePorts() {
    #expect(clampPort(0) == 1)
    #expect(clampPort(443) == 443)
    #expect(clampPort(99999) == 65535)
}
```

### Unit tests vs. integration tests

Finch supports two test locations automatically:

1. **Unit tests (`src/**/*.finch`):** Place `@Test` functions right alongside your module code to test both `pub` and module-private helpers.
2. **Integration tests (`tests/*.finch`):** Place standalone `.finch` test files under `tests/` to exercise your package strictly through its `pub` library API (linking any `[dev-dependencies]` declared in `finch.toml`).

```finch,ignore
// tests/metrics_api.finch
import finch_metrics

@Test
func aggregatesPublicSamples() {
    let sample = finch_metrics.makeSample(name: "latency", value: 42)
    #expect(sample.value == 42)
}
```

### Running and filtering tests

Use `finch test` from your package or workspace directory:

```sh
# Run all unit and integration tests in the current package
finch test

# Run tests across every member of a workspace
finch test --workspace

# Filter tests by substring match on test function name
finch test clampsOutOfRange

# Run only library unit tests or one named integration test suite
finch test --lib
finch test --test metrics_api

# Run tests for a single standalone .finch file via finchc
finchc test tests/metrics_api.finch
```

In a multi-package workspace, each package's `@Test` functions run strictly inside their owning package (upstream library tests are never duplicated when testing downstream binaries).

### Verifying Markdown examples with `finch doctest`

Like Rust's `rustdoc` / `mdbook test`, Finch can extract and type-check every ` ```finch ` code block inside your Markdown documentation:

```sh
# Check every finch block under guide/src (parse + sema + MIR verification)
finch doctest guide/src

# Check and natively execute runnable examples (asserting exit code 0)
finch doctest guide/src --run

# Check a single Markdown file directly with finchc
finchc doctest README.md
```

Fenced blocks support Rust-book-style modifiers (`finch`, `finch,no_run`, `finch,compile_fail`, `finch,ignore`) and `# `-prefixed hidden setup lines that are compiled during `finch doctest` while staying hidden in rendered mdBook pages (without affecting Finch `#if` or `#expect` directives).

Both `book.toml` and `guide/book.toml` also wire `[preprocessor.finch-doctest]` (`finchc doctest --mdbook-preprocessor`), so every `mdbook build` and `mdbook serve` automatically parses, type-checks, and MIR-verifies every ` ```finch ` code block and aborts the build on any compiler diagnostic.

## Formatting code with `finch fmt`

`finch fmt` formats `.finch` source files into canonical Finch style (4-space indentation, consistent operator/label/generic spacing, single trailing newline) while preserving comments (`//`, `///`, nested `/* ... */`), multiline and raw strings, and inactive `#if` conditional compilation branches verbatim.

```sh
# Format the current package in place
finch fmt

# Format every package in a workspace
finch fmt --workspace

# Verify formatting in CI without modifying files (prints unified diff & exits 1 on mismatch)
finch fmt --check --workspace

# Format specific files
finch fmt src/main.finch tests/metrics_api.finch
```

If a file contains a syntax error, `finch fmt` refuses to overwrite it and reports the parse diagnostic instead.

## Language server (`finch-lsp`)

`finch-lsp` implements Language Server Protocol (LSP) 3.17 over `--stdio` (launchable directly as `finch-lsp` or via `finch lsp`). It provides:

- Live compiler diagnostics (`publishDiagnostics`) with error codes and clearing on fix
- Rich hover documentation (ordered-label signatures, `///` doc comments, synthesized `init`/`copy`, `Send`/`Drop` facts)
- Go to definition, find references, and document highlights across files and packages
- Document and workspace symbols
- Context-aware dot-member, leading-dot `.case`, module, and keyword completions
- Parameter signature help with active parameter tracking

Install `finch-lsp` into `~/.cargo/bin/finch-lsp` (or alongside `finch`):

```sh
cargo install --path crates/finch-lsp
```

## Editor setup: Visual Studio Code

The repository ships a zero-dependency VS Code extension under `editors/vscode/`:

- **Syntax highlighting & Markdown fences:** Exact Finch TextMate grammar (`source.finch`) plus a Markdown injection grammar so ` ```finch ` code blocks inside `.md` files highlight automatically.
- **Official Finch bird icons & language configuration:** Light and dark `.finch` file icons, bracket matching, auto-closing pairs, and automatic `///` doc-comment continuation on Enter.
- **Built-in `finch-lsp` client:** Connects directly to `finch-lsp` over stdio (no `npm install` required) for live diagnostics, hover, go-to-definition (including jumping into `[rust.*]` bridge sources), find references, document/workspace symbols, completions, and signature help.

Install the extension (and build/install `finch-lsp` into `~/.cargo/bin/finch-lsp`) from the repository root:

```sh
./editors/vscode/install.sh
```

The installer deploys into `~/.vscode/extensions/` (and Cursor / VS Code Insiders / VSCodium if present). Reload VS Code, open any `.finch` file, and use **Finch: Restart Language Server** from the Command Palette if you rebuild `finch-lsp`. Configure `finch.lsp.path` or `finch.lsp.enable` in VS Code settings as needed.

## Editor setup: RustRover and IntelliJ IDEA

The repository includes full JetBrains IDE support under `editors/jetbrains/`:

- **TextMate bundle (`finch.tmbundle`):** Rich syntax highlighting for exact Finch keywords, prelude functions, ordered argument labels, leading-dot enum cases, `#if` directives, `@Test`/`#expect`, multiline/raw/interpolated strings, nested block comments, comment toggling (`Cmd+/` and `Cmd+Opt+/`), bracket matching, and auto-closing pairs.
- **Official Finch bird file icons (`FinchFileIconProvider`):** Displays the Finch bird icon on `.finch` files in both light and dark IDE themes while preserving full TextMate highlighting.
- **Platform LSP integration (`FinchLspServerSupportProvider`):** Connects `.finch` files automatically to `finch-lsp` in RustRover and IntelliJ IDEA Ultimate (resolving `FINCH_LSP_BIN` -> `~/.cargo/bin/finch-lsp` -> `~/.local/bin/finch-lsp` -> `PATH`) and shows the Finch icon in the LSP status bar widget.

Run the idempotent installer from the repository root:

```sh
./editors/jetbrains/install.sh
```

Then restart RustRover or IntelliJ IDEA. Verify that:

1. **Finch** is checked under **Settings / Preferences -> Editor -> TextMate Bundles**.
2. **Finch** (with the Finch bird logo) is enabled under **Settings / Preferences -> Plugins -> Installed**.
3. Opening any `.finch` file displays the Finch bird file icon, syntax highlighting, and live diagnostics/completions from `finch-lsp`.

> **Tip:** Pass `--no-plugin` or `--no-lsp` if you only want TextMate highlighting, or `--filetype-xml` if you have disabled the bundled TextMate plugin. Set `FINCH_LSP_BIN=/path/to/finch-lsp` to point the IDE at a custom `finch-lsp` build.

## Editor setup: Vim and Neovim

The repository includes syntax highlighting, filetype detection (`*.finch`), comment settings, and smart indentation under `editors/vim/`.

### Vim 8+ / Neovim native packages

```sh
mkdir -p ~/.vim/pack/finch/start
ln -s /path/to/finch-lang/editors/vim ~/.vim/pack/finch/start/finch
```

### Plugin managers

With `vim-plug`:

```vim
Plug '/path/to/finch-lang', { 'rtp': 'editors/vim' }
```

With `lazy.nvim` (Neovim):

```lua
{ dir = "/path/to/finch-lang/editors/vim" }
```

To verify in Vim or Neovim, open any `.finch` file and run `:set filetype?` and `:echo b:current_syntax` — both should report `finch`.

You can also connect Neovim's built-in LSP client (`vim.lsp.start`) or `vim-lsp` to `finch-lsp` (or `finch lsp`) for the same diagnostics, hover, go-to-definition, and completions available in JetBrains IDEs.

---

Congratulations — you have finished the tutorial chapters of **The Finch Programming Language**! From here, explore the runnable examples in `examples/` and continue to Part VI: [Standard Library Overview](stdlib/intro.md) for the complete day-to-day API reference across the prelude, core types, `time`, `math`, `strings`, `collections`, `tasks`, `sync`, `streams`, `io`, `Json`, `Tiny`, and `codec`.
