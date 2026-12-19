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
   parameter information and symbols from the server. Availability depends
   on the IDE's Platform LSP module and edition.

The plugin looks for binaries in `~/.cargo/bin`, `~/.local/bin` and the
IDE's `PATH`. Set `FINCH_BIN` or `FINCH_LSP_BIN` in the environment that
starts the IDE to select absolute paths. If `FINCH_BIN` is set, its sibling
`finch-lsp` is also checked. Rebuild both tools and restart the IDE after
changing toolchains.

## Build and run

Open **View → Tool Windows → Finch**. The window asks `finch metadata`
for the packages and binaries in the project. Use **Reload targets** after
editing `finch.toml` or adding a new binary. Choose **Entire workspace**
to check, lint, build or test all packages together. Choose a package to
limit those commands to that package. **Build** and **Run** use the selected
binary when one is present. Click a diagnostic location in the Run console
to open the source.

You can also run a binary from the green gutter icon at `func main` in
`src/main.finch` or `src/bin/<name>.finch`. Open **Run → Edit Configurations**
to save the settings or create a new **Finch** configuration. Enter a
project-relative or absolute manifest path. Quote arguments containing
spaces. The plugin passes them after `--` with no shell expansion. Select
**Emulate terminal in Run console** for an interactive program such as
`finch_agent`. Build and run from the directory containing the specified
manifest.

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
