# Importing Rust crates

The goal is to expose a whole Rust crate or a chosen part of it through
the same Finch `import` used for native packages. Someone using a published
binding should need only a dependency and an import. The wrapper author
should write Rust only where the generator cannot express the boundary.

## One package declaration, two export policies

Proposed `finch.toml` for an application that needs two operations from
a Rust crate. The names on the left become Finch package names.

```toml
[rust.regex]
crate = "regex"
version = "1"
exports = ["Regex::new", "Regex::is_match"]

[rust.stats]
path = "../stats"
exports = "*"
```

The following sketch assumes a generated name mapping from `new` to
`compile`, `is_match` to `isMatch`, and an unlabeled input to each.
Keep these mappings in the binding description. Imported functions must
follow the same label rules as [native Finch declarations](calls.md).

```finch
import regex

func matches(_ text: String, pattern: String) -> Result<Bool, regex.Error> {
    let re = regex.Regex.compile(pattern)?
    return .ok(re.isMatch(text))
}
```

- **Selected exports.** Resolve the listed public operations and include
  the types needed to name their signatures. Pulling in an opaque type
  does not expose all its methods. **Reject** calling an unselected method
  and suggest its export path. Private Rust items remain private.
- **Whole crate.** Enumerate the public surface of the selected version,
  features, and target, including public re-exports. Generate every
  binding or report the exact unsupported items. Never silently present
  a partial binding as complete. For a crate containing a generic parser,
  for example, offer a concrete adapter or a selection list. Keep a
  generated API snapshot so upgrades expose additions and removals for
  review.
- **No implicit re-export.** Importing a dependency makes it available
  inside the module. Exposing it through another Finch module requires
  explicit public declarations. Reject ambiguous name conversions.

## A minimal adapter

For a first fixture, use a small Rust crate exporting two concrete scalar
functions. Generate a binding from a checked manifest of public paths and
signatures. Build the same crate once with a selection and once with
`"*"`. Compare both generated summaries and run the same call in each.
A public API inventory from the wrapper is enough for this first test.

Later automate the inventory for unmodified crates. Use
[Cargo metadata](https://doc.rust-lang.org/cargo/commands/cargo-metadata.html)
for package resolution, targets, and features. Item signatures need a
separate compiler or documentation extraction step. Test extraction on a
public re-export, a feature-gated item, and a target-specific definition.
A wrapper with an explicit inventory remains the fallback when extraction
cannot reconstruct the public surface.

For signatures requiring a conversion, allow a small Rust adapter in a
companion crate. For example, a borrowed result can become an owned string
before it crosses into Finch. The application still uses the same import.

```rust
pub fn first_word(input: &str) -> Option<String> {
    input.split_whitespace().next().map(str::to_owned)
}
```

The generated declaration could be
`pub func firstWord(_ input: String) -> String?`.
It must also generate allocation and release shims for the owned output.
A selected import should not require adapting unrelated items.

## Start with a written ABI

Build one Rust static library containing the runtime and selected wrappers.
Use the [Rust linkage reference](https://doc.rust-lang.org/reference/linkage.html)
for native link dependencies and the [Rust FFI guide](https://doc.rust-lang.org/nomicon/ffi.html)
for calling conventions and unwind boundaries. Export concrete functions
through a C ABI. Keep Rust enums, slices, generic instantiations, and
compiler-specific layout behind that boundary.

| Crossing | First contract |
| --- | --- |
| Integer | Fixed width, same signedness on both sides. |
| String or bytes | Read-only pointer and byte count, valid for this call. Handle empty inputs explicitly before making a Rust slice. |
| Owned Rust object | Opaque handle with one destructor invoked on final Finch release. |
| Result | Status plus initialized output on success or owned error on failure. |
| Panic | Abort at the boundary in the first prototype. No unwinding through Finch. |

Hold the input owner alive and prohibit mutation during a borrow. Validate
UTF-8 where the wrapper cannot rely on a Finch string invariant. Copy if
the callee wants to retain data. A Rust handle defaults to task-local.
Task migration itself requires thread mobility. Pin thread-affine objects
to their creating thread or decline the binding. Sharing requires a
separate contract covering concurrent use and destruction.

For an opaque handle, [Rust Send and Sync](https://doc.rust-lang.org/nomicon/send-and-sync.html)
answer different questions. Moving the Rust owner to a different worker
requires mobility. Concurrent shared access requires thread-safe shared
references and wrapper methods that preserve that guarantee. Finch
`Send` cannot be derived from Rust `Send` alone. Generate Rust-side trait
checks where possible. Audit destruction, callbacks, and aliasing separately.

## Blocking, cancellation, and packaging

For a normal native call on a green thread, switch to a sufficiently sized
OS stack. For a blocking call, submit owned inputs to a bounded worker pool
and park the caller. Only send values the wrapper permits on another
thread. The job owns its inputs until completion. Cancellation of the Finch
wait cannot free them early. Initially wait for the foreign call to finish,
discard any unclaimed result, then propagate cancellation. This can delay
shutdown. Reject callbacks and reentry in the first bridge.

Once hand-written wrappers work, generate the shim and package metadata
from the same declarations. The manifest identifies a crate and, if needed, a
companion adapter. Check target, ABI version, signatures, ownership,
blocking behavior, and isolation before linking. Changing either side of
the ABI must force regeneration. Test a mismatched version, an invalid
pattern, empty input, embedded zero, and exactly one handle destruction
after copying the Finch value.

## From a Cargo wrapper to a Finch import

Exchanges 65–66 proposed a `finch-bindgen` crate. A wrapper author would
export concrete operations selectively. For example, an opaque
`CompiledRegex` could expose construction from UTF-8 and matching against
a borrowed string. The generated Finch view can rename the handle to
`Regex` and map Rust `Result` to a typed Finch result.

1. Resolve the declared export policy. Use Cargo to build the
   selected wrapper and its Rust dependencies for the Finch target.
   Compose one Rust static library for the runtime and selected wrappers.
2. Generate the same versioned binding description for both the
   `#[finch_export]` shims and the Finch package summary. Require an
   explicit build artifact instead of depending on macro expansion order.
3. Emit concrete C symbols for construct, match, and destroy. Pass a
   pointer and byte count for each input. On success wrap the Rust
   allocation in an opaque Finch owner. Its final destructor calls the
   matching Rust drop shim once. A copy retains the Finch owner.
4. Import the package summary in the type checker. Validate the target,
   layout fingerprint, isolation, ownership, and blocking contracts against
   the linked shim version. Lower each call through the
   [foreign stack bridge](ffi.md).

The wrapper author is responsible for declaring those contracts truthfully.
A proc macro cannot prove a database driver will never block or infer that
a raw pointer is safe to share. Begin with pure parsing, regex, or
compression. Use a blocking wrapper or affinity lane for a synchronous
database. Wrapping a Tokio future requires an explicit executor bridge and
a cancellation contract. That remains a separate design problem.
