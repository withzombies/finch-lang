# Designing a Finch API over Rust

The [color query](rust-interop.md#importing-a-public-cargo-crate) answers a
technical question. The screen has a simpler decision to make. Should
it render with the basic palette or with full RGB colors?

## Turn a number into a choice

Keep the `palette` project and its `[rust.crossterm]` entry from the
previous chapter. Add `src/lib.finch` next to `src/main.finch`.
The library owns the rule that chooses a palette. A caller asks for
the choice once and can use an exhaustive `match`.

<div class="listing-label"><strong>Finch</strong> <code>palette/src/lib.finch</code></div>

```finch,ignore
import crossterm

pub enum Palette: Equatable {
    case basic
    case rgb
}

func choose(_ colors: UInt16) -> Palette {
    if colors > 256 { return .rgb }
    return .basic
}

/// Pick the palette for the current terminal.
pub func current() -> Palette {
    choose(crossterm.availableColorCount())
}

@Test
func choosePalette() {
    #expect(choose(8) == .basic)
    #expect(choose(256) == .basic)
    #expect(choose(UInt16.max) == .rgb)
}
```

Replace `src/main.finch`. The executable imports its own Finch library.

<div class="listing-label"><strong>Finch</strong> <code>palette/src/main.finch</code></div>

```finch,ignore
import palette

func main() {
    let description = match palette.current() {
        case .basic => "basic"
        case .rgb => "RGB"
    }
    print(description)
}
```

Run `finch test` and `finch run`. The test passes specific counts to
`choose`, so the result is independent of your terminal. The executable
prints `basic` or `RGB` according to its environment. Only `current`
knows where to get the count. The private `choose` function is the one
place to change the threshold.

## Change a name or a label

Now look at `examples/finch_agent/console/finch.toml`. The agent calls
Crossterm directly for the same color count. Drawing the interface requires
Ratatui callbacks and Rust types, so `examples/finch_agent/terminal` owns
those details and exposes a concrete `Screen`. See [how the drawing closure works](rust-closures.md#who-owns-the-closure).
These are excerpts from
that second binding.

Start with the smallest list of operations you need. If a name or a label
is the only awkward part, let the manifest handle it. For example, a Rust
method `pub async fn prompt(&mut self) -> Option<String>` on `Screen`
can be called as `screen.readLine()`. Finch handles the wait for input
[between Rust polls](rust-futures.md#what-wakes-the-caller). A two-argument
method can use a label to explain its second argument.

<div class="listing-label"><strong>TOML</strong> <code>finch_agent/console/finch.toml</code> <span>Excerpt</span></div>

```toml
[rust.native]
crate = "agent_terminal"
path = "../terminal"
exports = ["Screen::open", "Screen::prompt", "Screen::append"]

[rust.native.renames]
"Screen::prompt" = "readLine"

[rust.native.labels]
"Screen::open" = ["model", "project", "trueColor"]
"Screen::append" = ["_", "text"]
```

Labels describe the arguments in order. The receiver takes no slot.
Write `_` to leave a position unlabeled. Bindgen supplies the type
conversions, so these changes need no forwarding methods.

## Turn terminal events into ordinary Finch values

A screen can finish reading because a person typed something, a background
worker asked for a redraw, or the terminal closed. A caller that sees
`String?` has to learn how the terminal encodes each event. The console
package gives those events names instead.

Here is the public type from `examples/finch_agent/console/src/lib.finch`.

<div class="listing-label"><strong>Finch</strong> <code>finch_agent/console/src/lib.finch</code> <span>Excerpt</span></div>

```finch
pub enum Input {
    case ask(String)
    case clear
    case refresh
}
```

| Result from the Rust screen | What the Finch console does | What the application sees |
| --- | --- | --- |
| A line containing `/clear` | Reset the terminal | `.some(.clear)` |
| A line containing `/help` | Show help and continue reading | No model request or user message |
| An empty wake-up from `Notifier` | Ask the app to check its inbox | `.some(.refresh)` |
| An ordinary question | Trim surrounding whitespace | `.some(.ask(text))` |
| `/quit` or end of input | Stop reading | `nil` |

The console keeps its `native.Screen` field private. The caller
uses `Terminal.nextInput() -> Input?`. A background worker can request a
refresh through a separate `Notifier` without taking over the keyboard.
Here is a caller that reports that refresh.

<div class="listing-label"><strong>Finch</strong> <code>src/main.finch</code> <span>Caller excerpt</span></div>

```finch,ignore
import console

func run(_ terminal: console.Terminal) {
    while let input = terminal.nextInput() {
        match input {
            case .clear => terminal.show("Finch", "Ready for a new conversation.")
            case .refresh => terminal.status("Background update")
            case let .ask(text) => terminal.show("You", text)
        }
    }
}
```

The outer application declares an ordinary Finch dependency.

<div class="listing-label"><strong>TOML</strong> <code>finch_agent/finch.toml</code> <span>Excerpt</span></div>

```toml
# examples/finch_agent/finch.toml
[dependencies]
console = { path = "console" }
```

Its executable links the Rust code transitively. **Reject** `import native`
in the application when only `console/finch.toml` declares `[rust.native]`. Each package
chooses its own direct Rust imports. An alias belongs to the package that
declares it, so two packages can both use `native` for different crates.

## How much should the wrapper do?

Keep an operation in Rust if it needs a Rust lifetime, a generic Ratatui
callback or a private native resource. Keep user-visible behavior such as
commands, policy and error handling in Finch. If a direct binding already
reads well, adding a forwarding method gives the package another signature
to maintain.

Run the real package tests from the repository root. These tests do not
require an interactive terminal or a model key.

<div class="listing-label"><strong>Shell</strong> <code>finch-lang/</code></div>

```sh
finch test --manifest-path examples/finch_agent/finch.toml
```

Continue with [values and Rust handles](rust-values.md), or follow
the [complete agent walkthrough](projects/finch-agent.md).
