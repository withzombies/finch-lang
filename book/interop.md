# Importing Rust crates

The goal is to expose a whole Rust crate or a chosen part of it through
the same Finch `import` used for native packages. Someone using a published
binding should need only a dependency and an import. The wrapper author
should write Rust only where the generator cannot express the boundary.

## One package declaration, two export policies

On **macOS arm64**, `finch-bindgen` parses `finch.toml` manifests with
strict unknown-field rejection and validates `[package].target` (or the
explicit `--target` flag) against the three supported triples before
inspecting any Rust crate. The keys under `[rust.<pkg>]` become Finch
package names.

```toml
[package]
name = "demo_app"
version = "0.1.0"

[rust.regex]
crate = "regex"
version = "1"
features = ["unicode"]
exports = ["Regex::new", "Regex::is_match"]
renames = { "Regex::new" = "compile" }
send_types = ["Regex"]

[rust.stats]
path = "../stats"
exports = "*"
adapter = "../stats-adapter"
blocking = ["slow_query"]
labels = { "mean" = ["_"] }
```

Each `[rust.<pkg>]` table supports `crate`, `version`, `path`,
`features`, `default-features`, `exports` (`["Path::item", ...]` or
`"*"`), `adapter` (companion Rust adapter crate), `renames` (Rust path
to Finch identifier), `blocking` (paths routed through the bounded
blocking pool), `send_types` (opaque Rust types explicitly declared
Finch `Send`, verified with generated Rust `Send + Sync` compile-time
assertions), and `labels` (optional external Finch argument label
overrides, defaulting to unlabeled `_`).

**Reject** `exports = []`, duplicate paths in `exports`, `exports = "all"`,
or a `[rust.<pkg>]` block specifying neither `path` nor `version` (with
`crate`). **Reject** unsupported target triples such as
`x86_64-pc-windows-msvc` or `x86_64-apple-darwin` before loading any
Rust crate.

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

| Crossing | Implemented macOS arm64 contract |
| --- | --- |
| Integer | Fixed width, same signedness on both sides. |
| String or bytes | Read-only pointer and byte count, valid for this call. Pin `BufferHeader.foreign_borrows` during the borrow and handle empty inputs explicitly before calling `slice::from_raw_parts`. |
| Owned Rust object | Opaque handle with one destructor invoked on final Finch release. |
| Result | Status plus initialized output on success or owned error on failure. |
| Panic | Every generated C-ABI entry point and destructor wraps its Rust body in `std::panic::catch_unwind(AssertUnwindSafe(...))` and calls `std::process::abort()` on panic. No unwinding through Finch. |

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

Exchanges 65–66 proposed a `finch-bindgen` crate. On **macOS arm64**,
`finch-bindgen` implements this pipeline end to end for local and
companion-adapter Rust crates (with Linux arm64 and Linux x86-64 builds
remaining open). A wrapper author exports concrete operations selectively
or with `"*"`. For example, an opaque `CompiledRegex` exposes
construction from UTF-8 and matching against a borrowed string, while
`renames` maps `Regex::new` to `compile` and Rust `Result` maps to a
typed Finch result.

1. Resolve `finch.toml` and the declared export policy (`Selected` vs
   `All`). Extract the public Rust API inventory and validate renames,
   labels, `blocking`, and `send_types`.
2. Generate an isolated companion Rust `staticlib` crate
   (`finch_shim_<pkg>` with `Cargo.toml`, `crate-type = ["staticlib"]`,
   and `#![deny(unsafe_op_in_unsafe_fn)]` in `src/lib.rs`) alongside a
   versioned `BindingPackageSummary` containing the target triple,
   `ABI_VERSION`, and an FNV-1a interface fingerprint.
3. Emit concrete `extern "C"` symbols for constructors, methods, free
   functions, and drop shims — each guarded by `std::panic::catch_unwind`
   with `std::process::abort()` on panic, null/empty-slice checks, and
   compile-time `Send + Sync` assertions exclusively for types listed in
   `send_types`. On success wrap owned Rust allocations in an opaque
   Finch `ObjHeader` whose final destructor calls the matching Rust drop
   shim once. A copy retains the Finch owner.
4. Import the package summary into `finch-sema` (verifying target, ABI
   version, fingerprint, isolation, and blocking contracts) and lower
   each call through the [foreign stack bridge](ffi.md), compiling and
   linking the generated `staticlib` alongside `libfinch_rt.a`.

The wrapper author is responsible for declaring those contracts truthfully.
A proc macro cannot prove a database driver will never block or infer that
a raw pointer is safe to share. Begin with pure parsing, regex, or
compression. Use a blocking wrapper or affinity lane for a synchronous
database. Wrapping a Tokio future requires an explicit executor bridge and
a cancellation contract. That remains a separate design problem.
