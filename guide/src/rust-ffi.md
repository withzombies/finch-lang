# Calling C through Rust

A vendor ships a C library. Its manual shows a function that takes a
pointer to a string. Where should you write the declaration, and who
keeps the string alive?

**Put the foreign function interface (FFI) in Rust.** Finch has no
`extern "C"` declaration or raw pointer API for applications. A
`[rust.*]` import selects a safe, public Rust function. The compiler
generates the code that connects Finch to that function. The Rust crate
owns the separate call into C.

| Caller | Operation | Who is responsible |
| --- | --- | --- |
| Finch application | `text.byteCount(name)` | Pass a `String` and handle a `Result<UInt, String>`. |
| Rust adapter | `byte_count(text: &str)` | Check the input and keep a terminated copy alive. |
| C library | `strlen(const char *)` | Read up to the first zero byte and return a byte count. |

## A complete adapter

Use `strlen` from the system C library so you can run the example on
any supported Finch target. In application code `text.utf8.count` already
counts bytes. The interesting part here is what happens to a string
like `"A\u{0}B"`. Finch and Rust both keep the zero. C would stop at it
and silently ignore the rest of the input.

Create a new project. Cargo supplies a normal library manifest for the
Rust adapter. The top-level `src/` holds Finch code. The inner `src/` holds Rust code.

<div class="listing-label"><strong>Shell</strong></div>

```sh
finch new names
cd names
cargo new --lib --edition 2024 --vcs none c_text
```

<div class="listing-label"><strong>Project layout</strong> <code>names/</code></div>

```text
names/
├── finch.toml
├── src/main.finch
└── c_text/
    ├── Cargo.toml
    └── src/lib.rs
```

### 1. Keep the pointer in Rust

Replace `c_text/src/lib.rs` with the following file.

<div class="listing-label"><strong>Rust</strong> <code>c_text/src/lib.rs</code></div>

```rust
use std::ffi::{c_char, CString};

// SAFETY: The signature matches size_t strlen(const char *) on Finch targets.
unsafe extern "C" {
    fn strlen(s: *const c_char) -> usize;
}

pub fn byte_count(text: &str) -> Result<usize, String> {
    let name = CString::new(text).map_err(|_| "embedded zero byte".to_owned())?;
    // SAFETY: name owns a terminated buffer for the entire call.
    // strlen only reads it and never keeps the pointer.
    let length = unsafe { strlen(name.as_ptr()) };
    Ok(length)
}

#[cfg(test)]
mod tests {
    use super::byte_count;

    #[test]
    fn distinguishes_empty_text_from_an_embedded_zero() {
        assert_eq!(byte_count(""), Ok(0));
        assert_eq!(byte_count("café"), Ok(5));
        assert_eq!(byte_count("A\0B"), Err("embedded zero byte".to_owned()));
    }
}
```

The [Rust declaration](https://doc.rust-lang.org/edition-guide/rust-2024/unsafe-extern.html)
has to match the library’s header. The Rust compiler cannot check that
agreement for you. Here the C runtime already supplies the symbol.
For a third-party library, arrange the target library and its linker
flags on the Rust side and check the final Finch link on every target.

[`CString::new`](https://doc.rust-lang.org/std/ffi/struct.CString.html#method.new)
rejects any interior zero byte and adds the final terminator. The named
variable keeps the storage alive until `strlen` returns. The adapter
returns an ordinary integer. No pointer survives the call.

### 2. Expose only the safe operation

Append this section to the project's `finch.toml`. The path is relative
to that file.

<div class="listing-label"><strong>TOML</strong> <code>finch.toml</code></div>

```toml
[rust.text]
crate = "c_text"
path = "c_text"
exports = ["byte_count"]
```

**Reject** `exports = ["strlen"]`. The private C declaration has no
public Rust operation for Finch to import. Exposing an unsafe Rust
function or a pointer parameter would also leave Finch unable to check
the call. Keep those details inside `byte_count`.

### 3. Handle success and failure in Finch

Replace `src/main.finch` with this caller.

<div class="listing-label"><strong>Finch</strong> <code>src/main.finch</code></div>

```finch,ignore
import text

func describe(_ name: String) -> String {
    return match text.byteCount(name) {
        case let .ok(count) => f"{count} bytes"
        case let .err(message) => f"Rejected: {message}"
    }
}

func main() {
    print(describe("café"))
    print(describe("A\u{0}B"))
}

@Test
func checkAdapter() {
    #expect(describe("") == "0 bytes")
    #expect(describe("café") == "5 bytes")
    #expect(describe("A\u{0}B") == "Rejected: embedded zero byte")
}
```

Run both sets of tests and the program from `names/`.

<div class="listing-label"><strong>Shell</strong> <code>names/</code></div>

```sh
cargo test --manifest-path c_text/Cargo.toml
finch test
finch run
```

<div class="listing-label"><strong>Output</strong></div>

```text
5 bytes
Rejected: embedded zero byte
```

The final `é` occupies two UTF-8 bytes. The second call returns an error
before C can see the truncated name. If the C API accepts a pointer and
a length, a Rust slice may be a better fit. Such APIs can often preserve
zero bytes without copying the data into a terminated string.

## Before wrapping a larger library

- **Who releases a result?** Copy borrowed bytes before the owner expires.
  For a C allocation, use the library’s matching release function in Rust.
  If the resource must stay live, put it in a Rust owner with `Drop` and
  expose an [opaque handle](rust-values.md#borrowing-and-consuming-a-rust-handle).
- **Can another thread use it?** Keep a thread-affine handle on its owner.
  A library that retains a pointer needs owned storage for the entire
  registration, including any callbacks still in flight. Keep [callbacks
  in Rust](rust-closures.md#when-a-rust-library-calls-back-on-another-thread).
- **Can the call wait?** A quick call like `strlen` can run inline. Use
  `blocking` for a synchronous wait that can move to the pool. Inside an
  async adapter, use [`finch_runtime::blocking`](rust-runtime.md#move-a-blocking-operation-off-the-worker)
  with owned inputs. If the library supplies an event or a waker, consider
  a [Rust future](rust-futures.md).
  Putting a blocking C call inside `async fn` still blocks the polling worker.
- **Does it call `select`?** A Finch program [can have more than 1024 files
  open](files-and-networking.md#how-many-files-a-program-can-have-open). `select`
  can't handle a descriptor above 1023, and a careless library then writes outside
  its own memory. Prefer one that uses `poll`, `epoll` or `kqueue`. Otherwise refuse
  larger descriptors in Rust.
- **Does it start programs?** They inherit the raised limit for open files. Start
  them with Finch's `process` if they need the old one.
- **What happens on failure?** Check status codes and null results in Rust.
  Return an `Option` or `Result` to Finch. Keep Rust panics and C++ exceptions
  from unwinding through the boundary.

The [standard library guides](stdlib/intro.md) cover the native operations
Finch already provides.
