# Using `print` and f-strings

Use `print` to write a line to the terminal. Use an **f-string** to build
a line that contains several values or needs a particular format. Both
work without an import.

## Print one value per line

`print` takes one value and adds a newline. You can pass a string, a
number, a Boolean, or any other value that implements
[`Display`](stdlib/prelude.md#display). Pass an empty string to leave
a blank line.

```finch
func main() {
    print("Files queued")
    print(3)
    print("")
    print("Starting upload")
}
```

```text
Files queued
3

Starting upload
```

## Put several values on one line

Put an `f` just before the opening quote. Each pair of braces contains
a Finch expression. You can do arithmetic inside the braces or use a
value you already have.

```finch
func main() {
    let total = 3
    let sent = 2
    let status = f"Sent {sent} of {total} files"
    print(status)
    print(f"{total - sent} left")
}
```

```text
Sent 2 of 3 files
1 left
```

`status` is an ordinary `String`. You can return it from a function,
save it, or print it later. Building the string writes nothing to the
terminal.

To include literal braces in an f-string, double them. For example,
`f"{{done}}"` produces `{done}`. Without the `f`, braces are ordinary
characters and `"{sent}"` prints exactly those six characters.

An f-string is the only way to put a value inside text.

**Reject** `\(value)`, the form that Swift uses.

```finch,compile_fail
func main() {
    let name = "Wren"
    print("Hello, \(name)")
}
```

The error points at the value and shows the string to write.

```text
error[E0014]: `\(` does not insert a value
 --> main.finch:3:19
  |
3 |     print("Hello, \(name)")
  |                   ^^^^^^^ use an f-string
  |
  = help: write `f"Hello, {name}"`
```

A field needs a value with [`Display`](stdlib/prelude.md#display). An
optional, an array or a `Result` has only a debug form. Add `!r` to show it,
or say what a reader should see when a value is missing.

```finch
func main() {
    let nickname: String? = nil
    print(f"Hello, {nickname ?? "friend"}")
    print(f"{nickname!r} {[1, 2]!r}")
}
```

```text
Hello, friend
nil [1, 2]
```

**Reject** a call with two arguments. `print` takes a single value.
Write `print(f"Sent {sent} files")` to combine the pieces.

```finch,compile_fail
func main() {
    let sent = 2
    print("Sent", sent)
}
```

## Format numbers and line up columns

Suppose you want a short progress report. In `{name:<10}`, `name` is
the value and the part after `:` tells Finch how to print it. The `<`
puts the name on the left and `10` reserves at least ten positions.

```finch
func main() {
    let name = "photo.jpg"
    let size = 12345
    let progress = 0.875
    let seconds = 2.5
    print(f"|{name:<10}|{size:>8,d} bytes|{progress:>7.1%}|")
    print(f"Elapsed {seconds:.2f} seconds")
    print(f"Part {7:03d}")
}
```

```text
|photo.jpg |  12,345 bytes|  87.5%|
Elapsed 2.50 seconds
Part 007
```

- `>8,d` groups decimal digits with commas and aligns the result to the
  right in eight positions. A larger number gets more room.
- `>7.1%` converts a fraction to a percentage with one digit after the
  decimal point, then aligns it to the right.
- `.2f` shows two digits after the decimal point. The value of `seconds`
  stays the same.
- `03d` pads a decimal integer with leading zeroes to at least three digits.

Try changing `name` to `"a-long-filename.jpg"`. The second column moves
over because the width is a minimum. To limit the name to ten characters,
use `{name:<10.10s}`.

## See exactly what a value contains

Two filenames can look alike in the terminal even when one contains a
trailing space. Use `!r` for the [`Debug`](stdlib/prelude.md#debug)
representation, which quotes strings and escapes invisible characters
such as tabs. Add `=` to include the expression you are checking.

```finch
func main() {
    let name = "photo.jpg "
    print(f"{name!r}")
    print(f"{name=}")
    print(f"{name.count=}")
}
```

```text
"photo.jpg "
name="photo.jpg "
name.count=10
```

For hexadecimal and binary numbers, custom fill characters, dynamic
widths, and rounding rules, see the
[f-string format reference](strings-and-collections.md#formatting-with-f-strings).
