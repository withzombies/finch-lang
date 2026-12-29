# Text Formatting & Tables (`fmt`)

[API reference](../api/index.md) · [`fmt`](../api/fmt.md)

The flag in this label is one grapheme. Padding it to three graphemes adds
two dots.

```finch
import fmt

func main() {
    let label = fmt.padRight("🇮🇪", width: 3, fill: ".")
    precondition(label == "🇮🇪..")
}
```

The `fmt` module provides grapheme-cluster-aware padding, truncation, fixed-width columns, human-readable quantity formatting (byte sizes, durations, ratios, percentages, comma-grouped integers), mapped string joining, and auto-sized table rendering.

- **`Send`**: `Alignment` is an immutable enum (`Equatable`, `Debug`) and automatically `Send`.
- **`onExit` safety**: All functions in `fmt` are pure value transformations.

---

## Alignment, Padding & Columns

### `Alignment`

```finch,ignore
pub enum Alignment: Equatable, Debug {
    case left
    case right
    case center
}
```

### Functions

| Function | Signature | Description |
| :--- | :--- | :--- |
| `repeatGlyph` | `pub func repeatGlyph(_ glyph: String, count: Int) -> String` | Repeats `glyph` `count` times (`""` when `count <= 0`). |
| `padLeft` | `pub func padLeft(_ text: String, width: Int, fill: String = " ") -> String` | Pads `text` on the left until its grapheme count reaches `width`. |
| `padRight` | `pub func padRight(_ text: String, width: Int, fill: String = " ") -> String` | Pads `text` on the right until its grapheme count reaches `width`. |
| `padCenter` | `pub func padCenter(_ text: String, width: Int, fill: String = " ") -> String` | Counts graphemes after joining the fill to the text. An odd extra cluster goes on the right. If the fill cannot reach the width, the original text is returned. |
| `truncate` | `pub func truncate(_ text: String, width: Int, ellipsis: String = "...") -> String` | Truncates `text` to at most `width` grapheme clusters, appending `ellipsis` when shortened. |
| `column` | `pub func column(_ text: String, width: Int, ellipsis: String = "...") -> String` | Left-aligned fixed-width column (truncates if longer, pads if shorter). |
| `column` | `pub func column(_ text: String, width: Int, align: Alignment, ellipsis: String = "...") -> String` | Fixed-width column with explicit `.left`, `.right`, or `.center` alignment. |

---

## Human-Readable Quantities & Numbers

| Function | Signature | Description |
| :--- | :--- | :--- |
| `bytes` | `pub func bytes(_ n: Int) -> String` | Formats a byte count using binary 1024-based units (`B`, `KB`, `MB`, `GB`, `TB`). |
| `duration` | `pub func duration(_ value: time.Duration) -> String` | Formats a duration (`"42ms"`, `"1.85s"`, `"2m 04s"`). |
| `ratio` | `pub func ratio(_ numerator: Int, _ denominator: Int, decimals: Int = 2) -> String` | Formats `numerator / denominator` rounded to `decimals` digits; returns zero when `denominator == 0`. |
| `percent` | `pub func percent(_ part: Int, _ total: Int, decimals: Int = 0) -> String` | Formats `(part / total) * 100` with a trailing `%`; returns `"0%"` (or `"0.0%"`) when `total == 0`. |
| `intWithCommas` | `pub func intWithCommas(_ n: Int) -> String` | Formats an integer with ASCII comma thousands separators (`"1,234,567"`, `"-42,000"`). |

---

## Joining & Auto-Sized Tables

| Function | Signature | Description |
| :--- | :--- | :--- |
| `joinMapped` | `pub func joinMapped<T>(_ items: [T], separator: String = "", _ render: (T) -> String) -> String` | Maps each item with `render` and joins the results with `separator`. |
| `renderTable` | `pub func renderTable(headers: [String], rows: [[String]]) -> String` | Renders an auto-sized, left-aligned table with a Unicode `─` rule beneath `headers`. |
| `renderTable` | `pub func renderTable(headers: [String], rows: [[String]], alignments: [Alignment]) -> String` | Same as above with per-column `Alignment` (defaults to `.left` beyond `alignments.count`). |
| `terminalTable` | `pub func terminalTable(headers: [String], rows: [[term.Line]], alignments: [Alignment]) -> [term.Line]` | Lay out styled cells by terminal width and keep styling separate until output. |

```finch
import fmt
import term

let cell = term.Line.from([term.Span.text("鳥", style: Style.new().fg(.blue))])
let rows = fmt.terminalTable(headers: ["name"], rows: [[cell]], alignments: [.right])
assert(rows[2].plain() == "  鳥")
assert(rows[2].columns() == rows[0].columns())
```

Use [terminal lines](term.md#terminal-cells) to clip a cell before
laying out the table. `fmt.column` and `fmt.renderTable` continue to
count grapheme clusters.

---

## Example

```finch
import fmt
import time

func main() {
    assert(fmt.padLeft("42", width: 5, fill: "0") == "00042")
    assert(fmt.padRight("hi", width: 5) == "hi   ")
    assert(fmt.padCenter("ok", width: 6, fill: "-") == "--ok--")
    assert(fmt.padCenter("🇮", width: 3, fill: "🇪").count == 3)
    assert(fmt.truncate("hello world", width: 8) == "hello...")
    assert(fmt.column("hi", width: 5, align: .right) == "   hi")
    assert(fmt.column("abcdefg", width: 5) == "ab...")

    assert(fmt.bytes(1536) == "1.5 KB")
    assert(fmt.bytes(1048576) == "1.0 MB")
    assert(fmt.duration(time.Duration.milliseconds(42)) == "42ms")
    assert(fmt.duration(time.Duration.milliseconds(1850)) == "1.85s")
    assert(fmt.duration(time.Duration.seconds(124)) == "2m 04s")
    assert(fmt.ratio(49, 20) == "2.45")
    assert(fmt.ratio(5, 0) == "0.00")
    assert(fmt.percent(7, 8, decimals: 1) == "87.5%")
    assert(fmt.intWithCommas(1234567) == "1,234,567")

    let tags = fmt.joinMapped([1, 2, 3], separator: ", ") { n in f"#{n}" }
    assert(tags == "#1, #2, #3")
    assert(fmt.joinMapped([1, 2, 3]) { n in f"{n}" } == "123")

    let table = fmt.renderTable(
        headers: ["Name", "Size"],
        rows: [["a.txt", "12 B"], ["long.bin", "2.0 MB"]],
        alignments: [.left, .right]
    )
    let lines = table.lines()
    assert(lines.count == 4)
    assert(lines[0] == "Name        Size")
    assert(lines[2] == "a.txt       12 B")
}
```
