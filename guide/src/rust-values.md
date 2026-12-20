# Values and Rust handles

A Rust function can return a slice of a string or a handle to a live
object. Finch can keep the string independently. Two names for the
handle still reach the same object. That difference determines when
an alias is safe to use, and what can cross a task boundary.

## Values that cross the boundary

A Rust helper can return part of the text it borrowed. The Finch caller
can keep the result after the input goes away. Try it in a new package.

<div class="listing-label"><strong>Shell</strong></div>

```sh
finch new labels
cd labels
cargo new --lib --edition 2024 --vcs none wire
```

Replace `wire/src/lib.rs` with this function.

<div class="listing-label"><strong>Rust</strong> <code>wire/src/lib.rs</code></div>

```rust
pub fn first_word(line: &str) -> Option<&str> {
    line.split_whitespace().next()
}
```

Append the binding to `finch.toml`.

<div class="listing-label"><strong>TOML</strong> <code>finch.toml</code></div>

```toml
[rust.wire]
crate = "wire"
path = "wire"
exports = ["first_word"]
```

The signature appears to Finch as `firstWord(_ line: String) -> String?`.
Replace `src/main.finch` with this program and run `finch run`.
Both checks should pass without printing anything.

<div class="listing-label"><strong>Finch</strong> <code>src/main.finch</code></div>

```finch,ignore
import wire

func main() {
    let bird = wire.firstWord("  green finch") ?? "unknown"
    precondition(bird == "green")
    precondition(wire.firstWord("   ") == nil)
}
```

The wrapper copies the returned word while the borrow is still valid.
The Finch caller can keep the word even when the original string or Rust
object goes away. Empty text and `nil` remain distinct.

| Rust declaration | Finch value | What happens during a call |
| --- | --- | --- |
| `&str` or `&[u8]` parameter | `String` or `[UInt8]` | Borrow the bytes for the entire call, including any waits in Rust. Embedded zero bytes count as data. |
| `String` or `Vec<u8>` parameter | `String` or `[UInt8]` | Give Rust its own copy. The caller keeps its original value. |
| String or byte slice returned by value or by reference | `String` or `[UInt8]` | Copy into Finch storage and release the temporary Rust buffer once. |
| `Option<T>` | `T?` | Translate a presence flag. Pass `nil` or `.some(value)` as usual. |
| `Result<T, E>` or `Result<Option<T>, E>` returned | `Result<T, E>` or `Result<T?, E>` | Read only the active payload. Use `match` or `?` in Finch. |
| Owned Rust object | Opaque handle | Aliases refer to one Rust object. The last Finch release drops it unless a by-value call already consumed it. |

Rust object handles are task-local by default. `send_types` requires the
Rust compiler to establish `Send + Sync`. If the selected operations also
take mutable or consuming access, use an exclusive transfer between tasks.
Do not pass the same handle twice to a call that needs exclusive access,
or use a handle after Rust has taken it by value.

**Reject** a Rust function returning `&Widget`. An arbitrary borrowed Rust
object has no general value conversion. Select an operation returning an
owned `Widget`, or expose the data the caller needs, such as its name.

## Borrowing and consuming a Rust handle

Keep the `labels` project. Append the following type to `wire/src/lib.rs`.

<div class="listing-label"><strong>Rust</strong> <code>wire/src/lib.rs</code> <span>Append</span></div>

```rust
pub struct Label {
    text: String,
}

impl Label {
    pub fn new(text: &str) -> Self {
        Self { text: text.to_owned() }
    }

    pub fn value(&self) -> &str {
        &self.text
    }

    pub fn append(&mut self, suffix: &str) {
        self.text.push_str(suffix);
    }

    pub fn finish(self) -> String {
        self.text
    }
}
```

Replace the `exports` line inside `[rust.wire]`.

<div class="listing-label"><strong>TOML</strong> <code>finch.toml</code> <span>Replace exports</span></div>

```toml
exports = [
    "first_word",
    "Label::new", "Label::value", "Label::append", "Label::finish",
]
```

`value` borrows the label for a read. `append` borrows it exclusively to
make a change. `finish` consumes it and returns the text. A Finch alias
refers to the same Rust object, so finishing it through one name ends use
through all its names.

Replace `src/main.finch` with this second program and run `finch run`.

<div class="listing-label"><strong>Finch</strong> <code>src/main.finch</code> <span>Replace</span></div>

```finch,ignore
import wire

func finish(_ label: wire.Label) -> String {
    label.finish()
}

func main() {
    let label = wire.Label.new("bird")
    let alias = label
    let before = label.value()
    alias.append("song")
    precondition(before == "bird")
    precondition(finish(move label) == "birdsong")
}
```

The returned text is an independent copy. The helper calls `finish(self)`
on its parameter, so the compiler infers that its caller must transfer a
named handle with `move`. A fresh `finish(wire.Label.new("bird"))` has no
other owner and needs no marker. A consuming method uses the ordinary
`label.finish()` spelling.

**Reject** `alias.value()` after the call to `finish(move label)`, or after
`label.finish()`. **Reject** passing `label` and `alias` to a single Rust
function that takes `&mut Label` and `&Label`. Both borrows would be live
at once. Two shared `&Label` borrows are fine.

The next chapter shows how a handle can bring [a Rust callback’s data
to a Finch closure](rust-closures.md). For a Rust function that returns
a future, see [running Rust futures on Finch](rust-futures.md).
