# Finch for JetBrains IDEs (RustRover & IntelliJ IDEA)

Syntax highlighting, official Finch bird file icons, Language Server Protocol (LSP) intelligence, comment toggling (`Cmd+/` and `Cmd+Opt+/`), bracket matching, and auto-closing pairs for [Finch](../../README.md) (`.finch`) source files in RustRover and IntelliJ IDEA.

## Files

- `finch.tmbundle/` — Complete TextMate bundle for JetBrains' built-in **TextMate Bundles** plugin:
  - `info.plist` — bundle metadata (`Finch`)
  - `Syntaxes/Finch.tmLanguage.json` — Oniguruma/TextMate grammar (`scopeName: "source.finch"`, `fileTypes: ["finch"]`) covering Finch keywords, contextual actor declarations and `move` arguments, prelude built-ins (`print`, `assert`, `precondition`, `scoped`, `withScope`), core types & traits, `UpperCamelCase` types, function/method declarations and calls, ordered argument labels (`label:`), leading-dot enum cases (`.ok`, `.err`, `.some`, `.none`), `#if`/`#elseif`/`#else`/`#endif`, `@Test`, `#expect`, single-line/multiline/raw strings with escapes and recursive `\(...)` / `\#(...)` / `\##(...)` interpolation, `//` & `///` doc comments, nestable `/* ... */` block comments, numbers (`1_000_000`, `0x`, `0b`, `0o`, floats), and Finch operators (`->`, `=>`, `&+`, `&-`, `&*`, `?.`, `??`, `?`, `!`, `..<`, `...`)
  - `Preferences/Comments.tmPreferences` — line (`// `) and block (`/* ... */`) comment toggling, bracket highlighting, smart typing pairs, and indentation rules
  - `Icons/` — Official vector Finch bird SVGs (`16x16` `finch.svg` / `finch_dark.svg`, and `40x40` `pluginIcon.svg` / `pluginIcon_dark.svg`), JSVG-compatible with transparent backgrounds for both light and dark IDE themes
- `plugin/` — Zero-Gradle companion JetBrains plugin (**Finch**, `org.finchlang.jetbrains`):
  - `resources/META-INF/plugin.xml` — registers `FinchFileIconProvider` on `com.intellij.fileIconProvider` (`com.intellij.modules.platform`, `since-build="222"`, unconstrained upper bound for 2024.x–2026.x+) and declares optional `<depends optional="true" config-file="finch-lsp.xml">com.intellij.modules.lsp</depends>`
  - `resources/META-INF/finch-lsp.xml` — registers `FinchLspServerSupportProvider` on `com.intellij.platform.lsp.serverSupportProvider` when JetBrains' Platform LSP module is present (RustRover, IntelliJ IDEA Ultimate)
  - `resources/META-INF/pluginIcon.svg`, `pluginIcon_dark.svg` — `40x40` Finch bird plugin logo for **Settings → Plugins**
  - `resources/icons/finch.svg`, `finch_dark.svg` — `16x16` Finch bird file icons loaded automatically per IDE light/dark theme via `IconLoader`
  - `src/org/finchlang/jetbrains/FinchIcons.java` — shared icon holder
  - `src/org/finchlang/jetbrains/FinchFileIconProvider.java` — minimal `DumbAware` `FileIconProvider` returning the Finch icon for `.finch` files without replacing `TextMateFileType` or shadowing TextMate syntax highlighting
  - `src/org/finchlang/jetbrains/FinchLspServerSupportProvider.java` — Platform LSP client connecting `.finch` files (`languageId: "finch"`) to `finch-lsp` (lookup order: `FINCH_LSP_BIN` → `~/.cargo/bin/finch-lsp` → `~/.local/bin/finch-lsp` → `PATH`), silently staying idle when `finch-lsp` is not yet installed so the IDE never displays error popups, and showing the Finch icon in the IDE LSP status bar widget
- `filetypes/Finch.xml` — Standalone JetBrains Custom FileType XML fallback (zero plugins required)
- `install.sh` — Idempotent installer for macOS and Linux

## Architecture

1. **TextMate syntax highlighting (`finch.tmbundle`)** provides rich lexical highlighting, comment toggling, bracket matching, and auto-closing pairs across every JetBrains edition.
2. **Companion File Icons (`FinchFileIconProvider`)** runs in every JetBrains IDE (including IntelliJ IDEA Community) because JetBrains' bundled `intellij.textmate` plugin hardcodes `AllIcons.FileTypes.Text` for `TextMateFileType.getIcon()` and does not read file icons from TextMate or VS Code bundles. `FileIconProvider` overrides only the icon without replacing `TextMateFileType`, preserving 100% of TextMate highlighting.
3. **Optional Platform LSP Client (`FinchLspServerSupportProvider`)** activates automatically in IDEs that ship `com.intellij.modules.lsp` (RustRover, IntelliJ IDEA Ultimate) once `finch-lsp` is installed, providing diagnostics, hover, go-to-definition, find references, document/workspace symbols, completions, and signature help.

## Installation

### Recommended: All-in-One Installer (`install.sh`)

```sh
./editors/jetbrains/install.sh
```

On macOS this:

1. Installs `finch.tmbundle` (with `Icons/`) to:
   ```text
   ~/Library/Application Support/JetBrains/finch.tmbundle
   ```
2. Registers `finch.tmbundle` non-destructively in `<IDE config dir>/options/textmate.xml` for every detected `RustRover*`, `IntelliJIdea*`, and `IdeaIC*` profile without removing any other user bundles (supporting both JetBrains 2025.3+/2026.x JSON-in-CDATA and earlier `BundleConfigBean` XML schemas).
3. Compiles `plugin/` reproducibly with `javac --release 17` against the detected local JetBrains IDE `lib/*.jar` (no Gradle or network access needed) and installs:
   ```text
   ~/Library/Application Support/JetBrains/<Profile>/plugins/finch-jetbrains/lib/finch-jetbrains.jar
   ```
4. When `crates/finch-lsp/Cargo.toml` and `cargo` are present in the workspace, builds `cargo build --release -p finch-lsp` and installs the binary to `~/.cargo/bin/finch-lsp` (or `~/.local/bin/finch-lsp` if `~/.cargo/bin` does not exist).

On Linux it installs `finch.tmbundle` to `~/.local/share/JetBrains/finch.tmbundle`, registers it under `~/.config/JetBrains/<Profile>/options/textmate.xml`, and installs the companion plugin under `~/.local/share/JetBrains/<Profile>/plugins/finch-jetbrains/lib/finch-jetbrains.jar`.

If no local JetBrains IDE installation or `javac` is detected, `install.sh` gracefully skips the companion plugin while still completing the TextMate bundle installation. Optional flags and environment overrides:

- `--no-plugin` — skip building/installing `finch-jetbrains.jar`.
- `--no-lsp` — skip building/installing `finch-lsp`.
- `FINCH_JETBRAINS_IDE_LIB=/path/to/IDE/lib` — override automatic IDE `lib/` discovery when compiling `finch-jetbrains.jar`.
- `FINCH_LSP_BIN=/path/to/finch-lsp` — override runtime `finch-lsp` binary discovery in the IDE.

If no IDE profile directory exists yet, the bundle is still copied into place; either re-run `./editors/jetbrains/install.sh` after launching your IDE, or register it manually in the UI:

1. Open **Settings / Preferences → Editor → TextMate Bundles**.
2. Click **`+`** and select `finch.tmbundle`.
3. Click **Apply** and **OK**.

### Fallback: Custom FileType XML (no TextMate plugin)

If you have disabled the bundled **TextMate Bundles** plugin, install the standalone Custom FileType definition instead:

```sh
./editors/jetbrains/install.sh --filetype-xml
```

> **Note:** Do not install `filetypes/Finch.xml` into a profile that uses `finch.tmbundle`. JetBrains Custom FileTypes take precedence over TextMate bundles and would shadow the richer TextMate highlighting.

## Verification

1. Restart RustRover or IntelliJ IDEA (if it was running while `install.sh` updated `options/textmate.xml` and `plugins/`).
2. Confirm **Finch** appears checked under **Settings / Preferences → Editor → TextMate Bundles**.
3. Confirm **Finch** (with the `40x40` Finch bird logo) appears enabled under **Settings / Preferences → Plugins → Installed**.
4. Open any `.finch` file (for example, `examples/collections_and_traits.finch`) and verify:
   - The official Finch bird icon appears in the Project tree, editor tab, breadcrumbs, and Goto File.
   - Full TextMate syntax highlighting and `Cmd+/` / `Cmd+Opt+/` comment toggling work cleanly.
   - Once `finch-lsp` is installed, the **Finch** LSP server indicator appears in the status bar with diagnostics, hover, go-to-definition, references, symbols, completions, and signature help.
