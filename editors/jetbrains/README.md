# Finch for JetBrains IDEs (RustRover & IntelliJ IDEA)

Syntax highlighting, comment toggling (`Cmd+/` and `Cmd+Opt+/`), bracket matching, and auto-closing pairs for [Finch](../../README.md) (`.finch`) source files in RustRover and IntelliJ IDEA.

## Files

- `finch.tmbundle/` — Complete TextMate bundle for JetBrains' built-in **TextMate Bundles** plugin:
  - `info.plist` — bundle metadata (`Finch`)
  - `Syntaxes/Finch.tmLanguage.json` — Oniguruma/TextMate grammar (`scopeName: "source.finch"`, `fileTypes: ["finch"]`) covering exact Finch lexer keywords, prelude built-ins (`print`, `assert`, `precondition`, `scoped`, `withScope`), core types & traits, `UpperCamelCase` types, function/method declarations and calls, ordered argument labels (`label:`), leading-dot enum cases (`.ok`, `.err`, `.some`, `.none`), `#if`/`#elseif`/`#else`/`#endif`, `@Test`, `#expect`, single-line/multiline/raw strings with escapes and recursive `\(...)` / `\#(...)` / `\##(...)` interpolation, `//` & `///` doc comments, nestable `/* ... */` block comments, numbers (`1_000_000`, `0x`, `0b`, `0o`, floats), and Finch operators (`->`, `=>`, `&+`, `&-`, `&*`, `?.`, `??`, `?`, `!`, `..<`, `...`)
  - `Preferences/Comments.tmPreferences` — line (`// `) and block (`/* ... */`) comment toggling, bracket highlighting, smart typing pairs, and indentation rules
- `filetypes/Finch.xml` — Standalone JetBrains Custom FileType XML fallback (zero plugins required)
- `install.sh` — Idempotent installer for macOS and Linux

## Installation

### Recommended: TextMate Bundle (via `install.sh`)

```sh
./editors/jetbrains/install.sh
```

On macOS this installs `finch.tmbundle` to:

```text
~/Library/Application Support/JetBrains/finch.tmbundle
```

On Linux it installs to:

```text
~/.local/share/JetBrains/finch.tmbundle
```

The script then registers `finch.tmbundle` non-destructively in `<IDE config dir>/options/textmate.xml` for every detected `RustRover*`, `IntelliJIdea*`, and `IdeaIC*` profile without removing any other user bundles. It automatically handles both JetBrains 2025.3+/2026.x (`TextMateUserBundlesSettings` JSON-in-CDATA) and earlier (`BundleConfigBean` XML) schemas.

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

1. Restart RustRover or IntelliJ IDEA (if it was running while `install.sh` updated `options/textmate.xml`).
2. Confirm **Finch** appears checked under **Settings / Preferences → Editor → TextMate Bundles**.
3. Open any `.finch` file (for example, `examples/collections_and_traits.finch`) and verify highlighting plus `Cmd+/` / `Cmd+Opt+/` comment toggling.
