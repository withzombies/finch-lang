# Terminal Styling & TUI Primitives (`term`)

```finch
import term
```

The `term` module provides ANSI SGR colors (`Color`), an immutable fluent `Style` builder, shorthand styling helpers, ANSI-escape-aware width and padding utilities, horizontal rules, span bars, and progress bars.

- **`Send`**: `Color` and `Style` are immutable value types (`Equatable`, `Debug`) and automatically `Send`.
- **`onExit` safety**: All functions and methods in `term` are pure value transformations (they return styled `String`s without performing terminal I/O).

---

## `Color`

Foreground and background colors:

- Standard: `.defaultColor`, `.black`, `.red`, `.green`, `.yellow`, `.blue`, `.magenta`, `.cyan`, `.white`
- Bright: `.brightBlack`, `.brightRed`, `.brightGreen`, `.brightYellow`, `.brightBlue`, `.brightMagenta`, `.brightCyan`, `.brightWhite`
- Extended: `.ansi256(Int)` (256-color palette) and `.rgb(Int, Int, Int)` (24-bit truecolor)

---

## `Style`

Immutable fluent ANSI SGR style builder:

| Method | Signature | Description |
| :--- | :--- | :--- |
| `Style.new` | `pub static func new() -> Style` | Creates an empty style with no attributes. |
| `fg` | `pub func fg(_ color: Color) -> Style` | Sets the foreground color. |
| `bg` | `pub func bg(_ color: Color) -> Style` | Sets the background color. |
| `bold` | `pub func bold() -> Style` | Enables bold weight. |
| `dim` | `pub func dim() -> Style` | Enables dim / faint intensity. |
| `italic` | `pub func italic() -> Style` | Enables italic text. |
| `underline` | `pub func underline() -> Style` | Enables underline. |
| `inverse` | `pub func inverse() -> Style` | Enables inverse video. |
| `paint` | `pub func paint(_ text: String, enabled: Bool = true) -> String` | Wraps `text` in `\u{001B}[...m...\u{001B}[0m` when `enabled` is `true` and at least one attribute is set; otherwise returns `text` unchanged. |

---

## Shorthand Helpers & Badges

Every shorthand accepts `enabled: Bool = true` so callers can disable ANSI output cleanly when writing to files or non-TTY pipes:

- Attributes: `bold(_:enabled:)`, `dim(_:enabled:)`, `underline(_:enabled:)`
- Colors: `red(_:enabled:)`, `green(_:enabled:)`, `yellow(_:enabled:)`, `blue(_:enabled:)`, `magenta(_:enabled:)`, `cyan(_:enabled:)`, `gray(_:enabled:)` (bright black)
- Badges:

```finch,ignore
pub func badge(_ label: String, color: Color, bold isBold: Bool = true, enabled: Bool = true) -> String
```

Renders `"[label]"` styled with `color` and optional bold weight.

---

## ANSI-Aware Layout & Bars

| Function | Signature | Description |
| :--- | :--- | :--- |
| `stripAnsi` | `pub func stripAnsi(_ text: String) -> String` | Strips ANSI CSI escape sequences (`\u{001B}[...m`) from `text`. |
| `visibleWidth` | `pub func visibleWidth(_ text: String) -> Int` | Returns `stripAnsi(text).count` (visible grapheme-cluster width). |
| `padVisibleRight` | `pub func padVisibleRight(_ text: String, width: Int) -> String` | Pads `text` on the right with spaces using `visibleWidth(text)`. |
| `padVisibleLeft` | `pub func padVisibleLeft(_ text: String, width: Int) -> String` | Pads `text` on the left with spaces using `visibleWidth(text)`. |
| `rule` | `pub func rule(_ width: Int, glyph: String = "─") -> String` | Renders a horizontal rule of `width` repetitions of `glyph`. |
| `bar` | `pub func bar(startCol: Int, spanCols: Int, width: Int, fill: String = "█", track: String = "·") -> String` | Renders a single-line span bar of total `width` where `[startCol, startCol + spanCols)` uses `fill` (clamped to `0...width`). |
| `progressBar` | `pub func progressBar(completed: Int, total: Int, width: Int = 30, useUnicode: Bool = true) -> String` | Renders a progress bar for `completed / total` (`█`/`░` when Unicode, `#`/`-` when ASCII). |

---

## Example

```finch
import term

func main() {
    let warning = term.Style.new().fg(.ansi256(208)).bold().paint("WARN")
    assert(warning == "\u{001B}[1;38;5;208mWARN\u{001B}[0m")
    assert(term.red("err", enabled: false) == "err")
    assert(term.badge("PASS", color: .green) == "\u{001B}[1;32m[PASS]\u{001B}[0m")
    assert(term.badge("INFO", color: .cyan, bold: true, enabled: false) == "[INFO]")

    let colored = "\(term.green("OK")) \(term.gray("12ms"))"
    assert(term.stripAnsi(colored) == "OK 12ms")
    assert(term.visibleWidth(colored) == 7)
    assert(term.visibleWidth(term.padVisibleRight(colored, width: 10)) == 10)
    assert(term.padVisibleLeft(term.red("9"), width: 3).hasPrefix("  "))

    assert(term.rule(5) == "─────")
    assert(term.bar(startCol: 2, spanCols: 3, width: 8) == "··███···")
    assert(term.progressBar(completed: 5, total: 10, width: 10) == "█████░░░░░")
    assert(term.progressBar(completed: 1, total: 4, width: 8, useUnicode: false) == "##------")
}
```
