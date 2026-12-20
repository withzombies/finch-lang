# Finch for RustRover and IntelliJ IDEA

The Finch language plugin recognizes `.finch` files and `finch.toml` projects.
Its lexer, syntax tree, highlighting, comment shortcuts, matching brackets
and folding work locally. The Finch language server supplies type-aware
navigation and diagnostics.

## Install

Use RustRover or IntelliJ IDEA **2026.3** (build 263) on a supported Finch
host. [Build the Finch tools](../../guide/src/getting-started.md#building-and-installing-the-toolchain)
first. From the repository root, build a standalone plugin archive.

```sh
./editors/jetbrains/build.py
```

In **Settings → Plugins → ⚙ → Install Plugin from Disk**, choose
`target/jetbrains/finch-jetbrains.zip` and restart the IDE. The build uses
the JDK and platform libraries from an installed IDE. It requires Python
3.9+ and works offline. Pass `--ide "/Applications/IntelliJ IDEA.app"`
or the installation directory on Linux to choose a specific SDK.

For a local installation across existing profiles, close the IDEs and
run `./editors/jetbrains/install.sh`. It also builds and installs
`finch-lsp` unless given `--no-lsp`. A custom IDE location can be
specified via `FINCH_JETBRAINS_IDE_LIB=/path/to/IDE/lib`.

## Open and navigate

1. Use **File → Open** on `examples/finch_agent/finch.toml` or its containing
   directory. For a workspace, open the outermost `finch.toml`. Opening
   an isolated source in LightEdit does not open its project.
2. In a trusted project, open `src/main.finch`. A Finch entry in the language
   services widget indicates the IDE has started `finch-lsp --stdio`.
3. Put the caret on a call and use **Navigate → Declaration or Usages**
   (⌘B on macOS, Ctrl+B on Linux). Try **Find Usages** (⌥F7 or Alt+F7) on
   a declaration. The platform LSP client also requests completion, hover,
   parameter information, type inlay hints and symbols from the server.
   For `let count = score(19, 23)`, look for `: Int` beside `count`.
   Configure visibility in **Editor → Inlay Hints**. Availability depends
   on the IDE's Platform LSP module and edition.

The plugin looks for binaries in `~/.cargo/bin`, `~/.local/bin` and the
IDE's `PATH`. Set `FINCH_BIN` or `FINCH_LSP_BIN` in the environment that
starts the IDE to select absolute paths. If `FINCH_BIN` is set, its sibling
`finch-lsp` is also checked. Rebuild both tools and restart the IDE after
changing toolchains.

## Build and run

Use **Build → Build Finch Project** to build the whole package or workspace.
Open **View → Tool Windows → Finch** to pick individual targets. The window
asks `finch metadata` for the packages and binaries in the project. Use
**Reload targets** after editing `finch.toml` or adding a new binary.
Choose **Entire workspace** to check, lint, build or test all packages
together. Choose a package to limit those commands to that package.
**Build** and **Run** use the selected binary when one is present.
Click a diagnostic location in the Run console to open the source.

You can also run a binary from the green gutter icon at `func main` in
`src/main.finch` or `src/bin/<name>.finch`. Open **Run → Edit Configurations**
to save the settings or create a new **Finch** configuration. Enter a
project-relative or absolute manifest path. Quote arguments containing
spaces. The plugin passes them after `--` with no shell expansion. Select
**Emulate terminal in Run console** for an interactive program such as
`finch_agent`. The working directory is the directory containing the
specified manifest.

## Debug native code

Install [LLDB's debug adapter](https://lldb.llvm.org/use/lldbdap.html)
as `lldb-dap` on the IDE's `PATH`. On macOS the plugin can also use
`xcrun lldb-dap` from Xcode. To select a particular executable, set
`FINCH_LLDB_DAP_BIN` in the IDE environment to its absolute path.

1. Click the margin next to an executable statement in a `.finch` file.
2. Select the binary in the Finch tool window and click **Debug**, or
   choose **Debug** for a `finch run` configuration.
3. In the **Debug** window, inspect the call stack and primitive locals.
   Use **Step Over**, **Step Into** and **Resume** as usual.

Debug saves edits, runs `finch build` in the debug profile and launches
the native executable reported by `finch metadata`. It preserves program
arguments. The release and terminal settings apply to **Run** only.
Use a current Finch toolchain with DWARF support. For a build error, use
**Build** to get clickable diagnostics. Stepping follows native threads.
LLDB has no Finch-specific pretty printers for collections or actors.

The plugin targets the experimental Platform DAP API shipped in the
2026.3 versions of these IDEs. Rebuild and test after an IDE upgrade.

## Syntax-only fallback

The installer uses `finch.tmbundle` on older IDEs. `--no-plugin` selects
only the TextMate bundle on every profile. `--filetype-xml` selects the
custom file type fallback when TextMate is unavailable. If a previous
custom file type already owns `*.finch`, remove that association from
**Settings → Editor → File Types** before using the native plugin. The
fallbacks also include the [Finch icons](finch.tmbundle/Icons).

## Check the plugin

```sh
./editors/jetbrains/test.py --ide "$HOME/Applications/RustRover.app"
./editors/jetbrains/test.py --ide "/Applications/IntelliJ IDEA.app"
```

The tests compile against the selected SDK, verify extension class names,
parse the repository's Finch sources with the platform's PSI and exercise
lexer restart positions inside incomplete and interpolated strings. They
use temporary directories and leave installed profiles untouched.

To run the full workflow with a locally built toolchain, choose an IDE
that supports headless startup with a fresh profile and install `lldb-dap`.

```sh
./editors/jetbrains/integration_test.py \
  --ide "/Applications/IntelliJ IDEA.app" \
  --finch "$PWD/target/release/finch"
```

The test launches the IDE with a temporary home, configuration, plugins,
system directory and two-package workspace. It opens the manifest with
the registered project opener, queries the IDE's LSP client, clicks the
Finch tool window controls, starts the IDE's native debugger and checks
the source position and value of a local after stepping. Some IDEs need
an activated profile to start. The SDK tests above run without launching
the product.
