# RFC — Colored spans and a line builder for term

**Status** — Implemented. See [spans, lines and builders](../../../guide/src/stdlib/term.md#spans-lines-and-builders)
and [terminal tables](../../../guide/src/stdlib/fmt.md#joining--auto-sized-tables).

## Write the log line once

A web archiver wants to color the result and dim the
target. A log file should get the very same words without any
terminal controls.

```finch
import term

func fetched(_ path: String, status: Int) -> term.Line {
    let color: Color = if status < 400 { .green } else { .red }
    let code = Style.new().fg(color).bold()
    let target = Style.new().dim()
    let row = LineBuilder.new()
    row.append("GET ")
    row.append(path, style: target)
    row.append(" ")
    row.append(f"{status}", style: code)
    return row.build()
}

func main() {
    let line = fetched("/birds", status: 200)
    print(line.render(mode: .auto, to: .stdout))
    precondition(line.plain() == "GET /birds 200")
}
```

| Text | Appearance on a capable terminal | File output |
| --- | --- | --- |
| `GET ` | Default | `GET ` |
| `/birds` | Dim | `/birds` |
| One space | Default | One space |
| `200` | Bold green | `200` |

Changing the status to `404` turns the number red. Nothing else
changes. Neither the application nor the log collector manages
reset codes.

## Compatibility helpers

```finch
import term
func main() {
    let badge = Style.new().fg(.green).bold().paint("ok")
    let row = badge + " " + term.dim("GET") + " /birds"
    print(term.stripAnsi(row))
    print(term.visibleWidth(row))
    print(term.visibleWidth("界"))
    print(term.visibleWidth("🐦"))
}
```

This prints `ok GET /birds`, `13`, `1` and `1` in both native profiles.
[Style.paint](../../../stdlib/term/term.finch) produces a string with its own
controls and reset. [The archiver's logger](../../../examples/web_archiver/src/logger.finch)
now builds one line, lays it out before rendering and checks the actual
destination for color support.

## For short lines, use values

A span is literal text with one resolved style. The
same span can appear in several lines. Qualify `term.Span` in code
that also imports the calendar’s `datetime.Span`.

```finch
import term

func summary(_ count: Int) -> term.Line {
    let key = term.Span.text("pages", style: Style.new().fg(.cyan))
    let value = term.Span.text(f"{count}", style: Style.new().bold())
    return term.Line.from([key, term.Span.text(" "), value])
}

func main() {
    let row = summary(12)
    precondition(row.plain() == "pages 12")
    precondition(row.columns() == 8)
    precondition(row.paddedRight(to: 10).plain() == "pages 12  ")
}
```

Use [Rich’s text append model](https://rich.readthedocs.io/en/stable/text.html)
and [Ratatui’s lines](https://docs.rs/ratatui/latest/ratatui/text/struct.Line.html)
and [spans](https://docs.rs/ratatui/latest/ratatui/text/struct.Span.html)
as precedents. Keep these as normal Finch values. Strings such as
`"[red]"` stay literal. A template language or inline markup parser
would make paths and user-provided text harder to print reliably.

| Declaration | Semantics |
| --- | --- |
| `term.Span.text(_:)` and `term.Span.text(_:style:)` | A styled value. No escape sequences generated. |
| `term.Line.from(_ spans: [term.Span])` | Immutable snapshot. Drop empty spans and coalesce adjacent equal styles. |
| `line.appending(_ span: term.Span)` | Return a replacement line. Leave the original available. |
| `LineBuilder.new()` | Task-local class for conditionals and repeated appends. |
| `append(_:)` and `append(_:style:)` | Append literal text. Return `Void`. |
| `append(span:)`, `append(line:)` | Retain supplied styles. Distinct argument labels avoid type-only overloading. |
| `build()` | Return a snapshot. Later appends cannot change it. |
| `clear()` | Start a fresh line. Already built lines are unaffected. |

Use existing `fg`, `bg`, `bold`, `dim`, `italic`, `underline`
and `inverse`. A plain append always starts with the default style.
A span’s style applies only to that span. An outer layout helper
that sets a background must apply it to each span and its padding
explicitly. The builder itself has no hidden style stack.

**Reject** `builder.append(aSpan)` with a diagnostic suggesting
`append(span: aSpan)`. The unlabeled form takes a string. A mutable
builder cannot cross a task boundary by shared capture. Send a
finished line to the task that owns the terminal.

## Rendering and trust

- `plain()` returns one printable line. `render(mode: .never)` produces
  the same bytes. `.always` enables styling even for a pipe.
  For deterministic snapshots use `render(mode: .always)`.
- `.auto` checks the actual destination, separately for stdout and
  stderr. Use plain text if redirected, detection fails, `TERM=dumb`
  or [NO_COLOR](https://no-color.org/) is nonempty. A caller’s
  explicit choice wins. Isolate detection at the output boundary.
  Pure rendering takes a supplied capability value and needs no I/O.
- Choose truecolor, indexed or basic color from that capability.
  Quantize unsupported colors consistently. Clamp RGB and indexed
  components to 0…255 before encoding. Emit styles only for nonempty
  text. Close the last active style once. Reset and reapply on a
  transition that drops an attribute. Coalesce identical neighbors.
  An unstyled line emits no controls even in `.always`.
- A line is single-line text. Render CR, LF and tab as the visible
  two-character spellings `\r`, `\n`, `\t`. Escape other C0, DEL
  and C1 controls as printable hex, including ESC. Apply this
  before measuring in both plain and colored output. Keep original
  data available to a separate structured log if needed. Only the
  renderer can emit control sequences. `stripAnsi` remains a
  compatibility utility for previously painted text.
- Render one logical line into one output buffer. The sink serializes
  complete records so concurrent writers cannot splice styles into
  each other. Do not hold the output lock while building a line.

## Layout is measured in terminal cells

[visibleWidth](../../../stdlib/term/term.finch) counts clusters.
Keep its documented behavior. Introduce `columns()`, `paddedRight(to:)`,
`paddedLeft(to:)` and `truncated(to:ellipsis:)` on `Line`. Segment
the concatenated text into [extended grapheme clusters](https://www.unicode.org/reports/tr29/)
even when a style boundary falls between a letter and combining
mark. Use the first code point’s style for the full cluster. Measure
the same clusters that will be emitted.

Use a tested terminal-width implementation with a documented Unicode
version. Prefer one cell for ambiguous characters by default and allow
a wide policy. Make common emoji sequences and wide characters two
cells in the default fixtures, combining marks within a cluster add
zero. [Unicode’s East Asian Width annex](https://www.unicode.org/reports/tr11/)
explains why a width table alone cannot predict every emulator.
Permit caller-supplied capabilities for deterministic tests.

Clip only at cluster boundaries. A negative width means zero.
Reserve space for the ellipsis before clipping. Omit an ellipsis
that cannot fit. Treat padding as plain spaces. Keep layout separate
from [field formatting](f-strings.md). Format the number first,
style the resulting text and finally align the line in terminal cells.

## Adoption and checks

Start with the archiver logger and summary table. Reuse the existing
SGR encoder in `Style.paint`. Give `badge`, progress bars and rules
span-returning construction paths so a caller can include one in a
line without first painting it. Keep existing functions available.

Test empty spans, adjacent identical and changing styles, a final
plain span, explicit policy overrides, a pipe, independent stderr,
embedded controls, a combining mark split across spans, CJK, a
multi-scalar emoji and widths 0, 1 and 2. Check that stripping the
renderer’s own controls exactly recovers `plain()`. Mutate and clear
a builder after `build` and verify previous snapshots. Exercise a
real pseudo-terminal and an ordinary file with the same line. Compare
allocation counts on a long line built from thousands of spans.
