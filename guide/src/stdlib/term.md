# Terminal Styling & TUI Primitives (`term`)

[API reference](../api/index.md) · [`term`](../api/term.md)

```finch
import term

func main() {
    let status = term.Span.text("OK", style: Style.new().fg(.green))
    let line = term.Line.from([status, term.Span.text(" · 3 files")])
    precondition(line.render(mode: .never) == "OK · 3 files")
}
```

Build a line from literal spans, lay it out in terminal cells and choose
a color policy at the output destination. Use `term.Span` when another
import also defines `Span`, such as `datetime`.

## Spans, lines and builders

`Span.text(_:)` makes an unstyled value. `Span.text(_:style:)` applies
one `Style` to its content. `Line.from(_:)` takes an array of spans,
discards empty spans and combines adjacent equal styles. `line.appending(_:)`
returns a new line. Styles never carry into a plain append.

```finch
import term

func fetched(_ path: String, status: Int) -> term.Line {
    let color: Color = if status < 400 { .green } else { .red }
    let row = LineBuilder.new()
    row.append("GET ")
    row.append(path, style: Style.new().dim())
    row.append(" ")
    row.append("\(status)", style: Style.new().fg(color).bold())
    return row.build()
}

func main() {
    let line = fetched("/birds", status: 200)
    assert(line.plain() == "GET /birds 200")
    assert(line.render(mode: .never) == line.plain())
    assert(term.stripAnsi(line.render(mode: .always)) == line.plain())
    print(line.render(mode: .auto, to: .stdout))
}
```

`LineBuilder.new()` is a task-local class. `append(_:)` and
`append(_:style:)` add literal strings. `append(span:)` and
`append(line:)` keep supplied styles. Each `build()` returns an
immutable snapshot. You can append again or `clear()` the builder
without changing previous lines. A finished line can cross tasks.

**Reject** an unlabeled span. `append(_:)` takes a `String`. Call
`builder.append(span: aSpan)` to preserve the span's style.

```finch,compile_fail
import term
let builder = LineBuilder.new()
let aSpan = term.Span.text("ok")
builder.append(aSpan)
```

**Reject** sharing the mutable builder with parallel workers. Build
a line first or let each worker use its own builder.

```finch,compile_fail
import term
let builder = LineBuilder.new()
[1, 2].parEach { n in builder.append("\(n)") }
```

## Rendering and output

Literal input cannot introduce terminal controls. CR, LF and tab appear
as `\r`, `\n` and `\t`. Other C0 controls, DEL and C1 controls become
printable hexadecimal escapes such as `\x1B` for ESC. Markup-like text
such as `[red]` stays literal. `plain()` returns that printable line.
Keep original input separately for structured logging.

- `render(mode: .never)` returns the same text as `plain()`.
- `render(mode: .always)` forces truecolor, even for redirected output.
- `render(mode: .auto, to: .stdout)` and the `.stderr` form check the
  selected stream independently. Redirected output, failed detection,
  `TERM=dumb` and a nonempty `NO_COLOR` request plain text. Explicit
  modes take priority. Omitting `to:` selects stdout.
- `Capabilities.detect(to:)` performs the same check. Pass `.plain`,
  `.basic`, `.indexed` or `.truecolor` to `render(capabilities:)` for
  deterministic rendering without I/O. Color components are clamped
  to 0 through 255. Unsupported colors use the nearest palette entry
  by squared RGB distance, favoring the lowest index on ties.
- `line.write(mode: .auto, to: .stderr)` builds the record before
  taking the output lock. It writes the complete line and a newline,
  then flushes. It returns `false` if the write or flush fails.

Do detection and output outside `onExit`. Rendering emits controls
only for styled text. Dropping an attribute resets the old style
and reapplies the next one. The last active style closes once.

## Terminal cells

`columns()` measures the printable line with Unicode 18 grapheme
segmentation and the `unicode-width` 0.2.3 width tables. A combining
mark and its base share a cell. Many emoji sequences and East Asian
characters use two cells. Ambiguous characters default to one cell.
Pass `wideAmbiguous: true` to use the wide policy for measurement,
padding or clipping. An emulator's actual widths may vary.

Style boundaries never divide a grapheme. The first code point's
style applies across the cluster. `paddedLeft(to:)` and `paddedRight(to:)`
add plain spaces. `truncated(to:ellipsis:)` clips at a cluster boundary,
reserving room for the ellipsis (default `"…"`) if it fits. A negative
width means zero. Use `ellipsis: ""` for a hard limit without a marker.

```finch
import term
let key = term.Span.text("鳥", style: Style.new().fg(.cyan))
let row = term.Line.from([key, term.Span.text(" 12")])
assert(row.columns() == 5)
assert(row.paddedRight(to: 7).plain() == "鳥 12  ")
assert(row.truncated(to: 3).plain() == "鳥…")
assert(row.truncated(to: 1, ellipsis: "").plain() == "")
let alert = term.Line.from([term.Span.text("stop\n\u{1B}[2J")])
assert(alert.plain() == "stop\\n\\x1B[2J")
```

For a status line, use `badgeSpan(_:color:bold:)`, `ruleSpan(_:style:glyph:)`,
`barSpan(startCol:spanCols:width:style:fill:track:)` or
`progressBarSpan(completed:total:style:width:useUnicode:)`.
Supply the resulting span to `append(span:)`. For multiple columns,
see [terminal tables](fmt.md#joining--auto-sized-tables).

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

Both bars return an empty string for a nonpositive width. Progress rounds
down to the number of complete columns. It uses integer arithmetic even
when the counters are too large to multiply by the width directly.

---

## Example

```finch
import term

func main() {
    let warning = term.Style.new().fg(.ansi256(208)).bold().paint("WARN")
    assert(warning == "\u{001B}[1;38;5;208mWARN\u{001B}[0m")
    assert(term.red("err", enabled: false) == "err")
    assert(term.badge("PASS", color: .green) == "\u{001B}[1;32m[PASS]\u{001B}[0m")
    assert(term.badge("INFO", color: .cyan, enabled: false) == "[INFO]")

    let colored = "\(term.green("OK")) \(term.gray("12ms"))"
    assert(term.stripAnsi(colored) == "OK 12ms")
    assert(term.visibleWidth(colored) == 7)
    assert(term.visibleWidth(term.padVisibleRight(colored, width: 10)) == 10)
    assert(term.padVisibleLeft(term.red("9"), width: 3).hasPrefix("  "))

    assert(term.rule(5) == "─────")
    assert(term.bar(startCol: 2, spanCols: 3, width: 8) == "··███···")
    assert(term.progressBar(completed: 5, total: 10, width: 10) == "█████░░░░░")
    assert(term.progressBar(completed: 1, total: 4, width: 8, useUnicode: false) == "##------")
    let total = Int.max
    assert(term.progressBar(completed: total - 1, total: total, width: 5) == "████░")
}
```
