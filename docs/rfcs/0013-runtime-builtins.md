# RFC 0013: Who can call a Finch runtime builtin?

**Status:** Implemented through ordinary Finch declarations. See the
[public API](../../guide/src/stdlib/binary-and-bignum.md) and the
[compiler registry](../../crates/finch-abi/src/builtins.rs).

## Recommendation

**Give users the operation through an ordinary typed declaration.**
For example, a programmer who wants to print a large number in base 36
should be able to call `value.toRadixString(36)`. They should never need
to know which byte in a runtime reply signals success.

The old `__rt_bignum_str_op` dispatcher has been replaced by [separate, identically named Finch and Rust
functions](#one-operation-one-spelling) for parsing and formatting. Keep
those declarations private to `bignum`. Leave `__`, `__rt_` and `rt_`
legal in user identifiers. Let only the compiler register
a particular declaration as a builtin. If an author wants to ship
their own native implementation, the [Rust package bridge](#shipping-your-own-native-operation)
already gives them ordinary Finch syntax.

| If you want to… | Write… | Who supplies it? |
| --- | --- | --- |
| Parse a big integer | `bignum.BigUInt.parseRadix("ff", radix: 16)` | The public library |
| Format in an arbitrary base | `value.toRadixString(36)` | The public library |
| Count set bits | `bits.countOnes(word)` | A portable function with a compiler optimization |
| Package native code | `stats.countOnes(word)` | Your own library through `[rust.stats]` |
| Implement the bignum library itself | A private, compiler-registered operation | Finch’s standard library and runtime |

## What is reserved?

A user can define a function with the same spelling and signature as
a private hook. Both profiles print `42`. An identifier starting with
`__rt_` or `rt_` has no special privileges.

```finch
import bignum

func rt_bignum_parse_radix(_ text: String, radix: Int) -> [UInt8]? {
    return .some([UInt8(42)])
}

func __rt_example(_ value: UInt8) -> UInt8 { value }

func main() {
    guard let bytes = rt_bignum_parse_radix("ff", radix: 16) else { return }
    print(__rt_example(bytes[0]))
}
```

**Reject.** An import gives access to public declarations.
`E0234` points to `BigUInt.parseRadix(_:radix:)` for this operation.
A bare private name without a local definition produces `E0233`.

```finch,compile_fail
import bignum

func main() {
    let _ = bignum.rt_bignum_parse_radix("ff", radix: 16)
}
```

The [module loader](../../crates/finch-sema/src/module_loader.rs) identifies
the toolchain sources. A sibling file, a directory named `stdlib/bignum`
or a package with that name cannot introduce private operations.
A Rust dependency can shadow a standard module name.

## Follow one call through the compiler

Parse the hexadecimal number `ff` and print `255`.

```finch
import bignum

func main() -> Result<Void, bignum.BigNumError> {
    let value = bignum.BigUInt.parseRadix("ff", radix: 16)?
    print(value.toString())
    return .ok(())
}
```

1. [`BigUInt.parseRadix`](../../stdlib/bignum/bignum.finch) checks the
   base and calls `rt_bignum_parse_radix(s, radix: radix)`.
2. [The type checker](../../crates/finch-sema/src/collect.rs) installs a
   private declaration in `bignum`. The compiler records the association
   of its resolved declaration with a typed operation ID.
3. [MIR](../../crates/finch-mir/src/lower_hir/calls.rs) preserves the ID.
   A local function or a Rust import goes through ordinary call lowering.
4. [Code generation](../../crates/finch-codegen/src/lower/builtins.rs)
   checks the argument and result shapes before calling the C symbol.
   It passes the borrowed text, an `i64` radix and a writable output
   slot. The returned byte records whether parsing succeeded.
5. [The runtime](../../crates/finch-rt/src/batteries/bignum_rt.rs) checks
   the base before invoking `num-bigint`. For `ff` it writes a handle
   to the magnitude `[255]` and returns `1`. For `0` it stores an empty
   handle and still returns `1`. Invalid input gives an empty handle
   and `0`. The Finch wrapper keeps the original input for the error.

## One operation, one spelling

A developer reading Finch should be able to copy a
private call’s name and find the Rust function with exactly that name.
Remove both the spelling translation and the numeric operation
selector. Keep a registry for declaration identity, type checking,
effects and linkage. Its compiler ID never travels as an argument.

The [registry](../../crates/finch-abi/src/builtins.rs) also tells MIR where
a cancellation can take effect. Check the budget after evaluating the
arguments to new blocking work. A `Wait` returns an owned result, so ARC
must see that result before a second cancellation check. `Suspend` uses
a separate cancellation status and empty output slots. An acquisition
must reach its owner before the next cancellation point. `Release` can
block while disposing of an existing handle, even after the budget has
expired. Only bounded cleanup operations qualify for `onExit`.

| Layer | Parse hexadecimal | Format in base 36 |
| --- | --- | --- |
| Application | `BigUInt.parseRadix("ff", radix: 16)` | `n.toRadixString(36)` |
| Private Finch call | `rt_bignum_parse_radix("ff", radix: 16)` | `rt_bignum_format_radix(n.bytes, radix: 36)` |
| MIR call target | `rt_bignum_parse_radix` | `rt_bignum_format_radix` |
| Rust C export and linker name | `rt_bignum_parse_radix` | `rt_bignum_format_radix` |

A target’s normal C symbol decoration, such as a leading underscore
in a Mach-O symbol table, is applied by the platform. No extra
`batt` component. No empty text or byte array to fill a slot the
other operation needed. In particular, do not hide a shared
`match op` inside two wrappers.

See the [actual wrappers](../../stdlib/bignum/bignum.finch) for the parse
and format calls. A private formatting helper checks that the runtime
returned at least one digit.

### Retire both big-number switches

The [runtime](../../crates/finch-rt/src/batteries/bignum_rt.rs) exposes
one C symbol per operation. The former numeric selectors are included
for migration history. `M` means unsigned
magnitude bytes in little-endian order, with zero represented by an
empty array. `S` means a sign and an `M`, with exactly one zero.
Private `Result` rows use a fixed integer error code. The public wrappers map failures to `BigNumError`. A question
mark in a result denotes an optional.

| Old selector | Single Finch and Rust name | Inputs | Successful value |
| --- | --- | --- | --- |
| String 1 | `rt_bignum_parse_radix` | text, radix | `M?`, absent for invalid syntax |
| String 2 | `rt_bignum_format_radix` | `M`, radix | `String` |
| Numeric 1 | `rt_bignum_add` | `M, M` | `M` |
| 2 | `rt_bignum_checked_sub` | `M, M` | `M?`, absent for underflow |
| 3 | `rt_bignum_mul` | `M, M` | `M` |
| 4 | `rt_bignum_div_rem` | dividend, divisor | `Result` with `(M, M)` |
| 5 | `rt_bignum_pow` | `M`, integer exponent | `Result` with `M` |
| 6 | `rt_bignum_mod_pow` | base, exponent, modulus as `M` | `Result` with `M` |
| 7 | `rt_bignum_gcd` | `M, M` | `M` |
| 8 | `rt_bignum_lcm` | `M, M` | `M` |
| 9 | `rt_bignum_shl` | `M`, bit count | `Result` with `M` |
| 10 | `rt_bignum_shr` | `M`, bit count | `Result` with `M` |
| 11 | `rt_bignum_cmp` | `M, M` | `Int` ordering sign |
| 12 | `rt_bignum_bit_len` | `M` | `Int` |
| 13 | `rt_bignum_test_bit` | `M`, index | `Bool` |
| 14 | `rt_bignum_signed_extended_gcd` | `S, S` | `(S, S, S)` for gcd and two coefficients |
| 15 | `rt_bignum_signed_mod_inverse` | `S`, signed modulus | `Result` with `S?`, absent if no inverse |
| 16 | `rt_bignum_signed_div_rem_euclid` | `S, S` | `Result` with `(S, S)` |
| 17 | `rt_bignum_signed_div_rem_trunc` | `S, S` | `Result` with `(S, S)` |
| 18 | `rt_bignum_strip_trailing_tens` | `M`, optional strip limit | `(M, Int)` for magnitude and count |

Make the names in this table the declaration names in both languages.
Keep magnitude normalization, sign validation, exponent limits, radix
checks and division-by-zero checks in shared helpers. Distinguish
optionals from errors. Subtracting 5 from 5 returns `.some([])` on
the magnitude boundary, while subtracting 6 from 5 gives `nil`.
The public unsigned `sub` still saturates at zero. Preserve both
[division conventions](0006-floor-division.md) and test them with negative
divisors. Replace the private `-1` unlimited strip sentinel with an
optional in Finch.

### What crosses the machine boundary?

Use ordinary typed results in Finch. Generate a small C adapter per
operation. For parse, borrow an immutable text handle, pass an `i64`
radix and a writable output slot, and return a fixed-width success
flag. Initialize the slot to empty before any failure. Parsing `"0"`
returns success and an empty handle. Parsing `"?"` returns failure
and an empty handle. Zero and failure remain distinguishable.
Formatting borrows a magnitude and returns one owned string. Validate
the radix before reaching any Rust library function with a restricted
domain. An invalid internal precondition must never unwind across C.

Single scalars use their declared ABI widths. Return additional
values through separately typed output slots. Lower an optional to
a presence flag plus payload. A fallible call returns a defined
status code. Transfer ownership of all results together on success,
release temporaries on every failure and never pass a Rust tuple,
enum, `Vec`, `String` or `Result` by layout. Status codes express
outcomes. They never select which operation runs. For signed values
pass the sign and magnitude as separate typed arguments. The caller
owns each input until the call returns.

The [common C adapter](../../crates/finch-rt/src/batteries/input.rs)
borrows [inputs](../../crates/finch-rt/src/ffi/buffer.rs) for one call.
It initializes all typed output slots before validating other slots.
The compiler's rows are [generated](../../crates/finch-exports/README.md) from
these functions. The [link test](../../crates/finch-rt/tests/exported_functions/main.rs)
compares each row with the type of its Rust function and links the symbol.

### Direct operations in the other batteries

All nine numeric selectors in the 44 original hooks have been retired.
The [registry](../../crates/finch-abi/src/builtins.rs) gives each replacement
its own prototype and owning toolchain module.

| Retired family | Replacement |
| --- | --- |
| Big numbers | The twenty calls above |
| `math_unary`, `math_binary` | A symbol for each of the eleven unary and two binary functions, such as `rt_math_sqrt`, `rt_math_pow` and `rt_math_atan2` |
| `fs_op` | Direct read, write, metadata, directory, copy and other file operations. Separate changes with different contracts, such as remove-file and remove-directory. |
| `datetime_tz_info` | One call per timezone query |
| `tls_io` | Feed ciphertext, write plaintext, request closure and inspect a session separately |
| `process_child_io` and `process_env_op` | Separate pipe reads and writes, close, wait, kill, argument and environment queries |

Each former selector chose a different operation. A parameter such as a radix, a hash algorithm in a typed digest API or
a file mode can remain data when it has the same input and result
contract. Keep one implementation of common validation and buffer
handling across operations.

Direct operations now share one name across both languages.
For example `__rt_random_bytes` and `rt_batt_crypto_random_bytes`
became `rt_crypto_random_bytes`. There are no forwarding exports.
For filesystem and child-process cleanup, a disposal operation queues
owned data for the task. OS work runs after the outer cancellation
mask and ARC destruction worklist have ended.

## How other languages draw the line

Take a small operation, counting the set bits of 13. Its binary form is
`1101`, so the answer is 3. The same operation can be exposed in several ways.

| Language | What a programmer sees | Lesson for Finch |
| --- | --- | --- |
| [Swift](https://github.com/swiftlang/swift/blob/main/stdlib/public/core/IntegerTypes.swift.gyb#L360-L370) | `x.nonzeroBitCount` wraps a compiler operation in the standard library. | The public name can describe the value and hide the instruction. |
| [Go](https://go.dev/src/math/bits/bits.go) | `bits.OnesCount64(x)` has source code. The compiler may replace the call on a supported target. | A readable fallback gives every backend the same answer. |
| [Rust](https://doc.rust-lang.org/core/intrinsics/index.html) | [`x.count_ones()`](https://doc.rust-lang.org/std/primitive.u64.html#method.count_ones) is ordinary stable API. The compiler-facing module is experimental. | Stabilize the operation independently of the internal interface. |
| [Zig](https://ziglang.org/documentation/0.15.2/#popCount) | `@popCount(x)` is a language builtin. | A dedicated spelling makes compiler involvement visible. It also gives callers a second category of function to learn. |
| [OpenJDK](https://github.com/openjdk/jdk/blob/master/src/java.base/share/classes/jdk/internal/vm/annotation/IntrinsicCandidate.java) | The VM recognizes selected library methods. An annotation alone cannot install a new intrinsic. | Validate the declaration against a compiler-owned list. |
| [Kotlin/Native](https://kotlinlang.org/docs/native-c-interop.html) | Its interop tool generates declarations for C libraries. | Third-party native code belongs in the package and binding tools. |

There is an important split here. Counting bits can be a compiler
optimization with a small fallback. Arbitrary-precision division calls
a real library with allocations and errors. A process launch also
depends on the OS. Sharing a private naming convention does not make
these operations interchangeable.

## Public syntax choices

| Choice | Example | What the library author accepts |
| --- | --- | --- |
| **A. Ordinary APIs in the module that owns the operation** | `n.toRadixString(36)` or `bits.countOnes(x)` | Document a result, errors and behavior on all targets. Keep the implementation replaceable. |
| B. A public module of typed intrinsics | `intrinsics.countOnes(x)` | A discoverable list of low-level operations. Decide which belong here and avoid duplicating existing APIs. |
| C. A dedicated builtin spelling | `@countOnes(x)` | Add expression syntax, completions and a second resolution rule. Today Finch uses `@` on declarations such as `@Test`. |
| D. Let callers name raw runtime symbols | `__rt_bignum_str_op(2, "", bytes, 36)` | Callers now depend on numeric tags, buffer layout, failure encoding and runtime lifetime rules. |

**Choose A.** If a family of low-level operations lacks a natural home,
B is a reasonable future library design. Require the same typed
contracts and portability criteria there. Exposing arbitrary runtime
symbol lookup would bind every package to internal compiler decisions.

A separate spelling question is whether to reject declarations beginning
with `__rt_` or `rt_`. Treat `rt_` as a naming convention. No new lexer
restriction, no blanket ban on `__`, and no magic behavior based on
the source spelling. If the compiler later needs a namespace for names
it generates, use an internal identifier that cannot collide with a
source declaration.

### Expose an operation the runtime already supports

[`BigUInt.toRadixString`](../../guide/src/stdlib/binary-and-bignum.md#arbitrary-precision-numbers-import-bignum)
returns `Result<String, BigNumError>`.

```finch
import bignum

func main() -> Result<Void, bignum.BigNumError> {
    let n = bignum.BigUInt.parseRadix("ff", radix: 16)?
    let text = n.toRadixString(36)?
    print(text)
    let again = bignum.BigUInt.parseRadix(text, radix: 36)?
    precondition(again == n)
    precondition(n.toRadixString(1) == .err(.invalidRadix(1)))
    return .ok(())
}
```

Expect `73` because `7 × 36 + 3 = 255`. Use lowercase digits, no
prefix or separators, and `"0"` for zero. Check the base even for zero.
Return `.invalidRadix` outside `2...36`. Keep the fixed-base methods
infallible. Route all four through the same internal formatter.
If a valid request gets a malformed runtime reply, report an internal
contract failure. Silently returning an empty string would lose data.

### Expose an operation the compiler can accelerate

This portable function works in an application. Each iteration
clears the least significant set bit. The zero test protects the
subtraction under Finch’s checked arithmetic rules.

```finch
func countOnes(_ value: UInt) -> Int {
    var bits = value
    var count = 0
    while bits != UInt(0) {
        bits = bits & (bits - UInt(1))
        count += 1
    }
    return count
}

func main() {
    precondition(countOnes(UInt(0)) == 0)
    print(countOnes(UInt(13)))
}
```

The [`bits` module](../../stdlib/bits/bits.finch) contains this fallback.
In a debug build, it executes the loop. In a release build, the compiler
can emit Cranelift’s `popcnt` for the exact registered declaration.
The source body still works for targets without a hardware instruction.
The following program prints `3` in both profiles.

```finch
import bits

func main() {
    print(bits.countOnes(UInt(13)))
}
```

## Shipping your own native operation

The following is a complete local package. Both debug and
release print `3`. The author supplies the Rust implementation and the
package manifest. Finch generates the C-compatible wrapper.

**`finch.toml`**

```toml
[package]
name = "bit_demo"
version = "0.1.0"

[rust.stats]
crate = "native_stats"
path = "native_stats"
exports = ["count_ones"]
```

**`native_stats/Cargo.toml`**

```toml
[package]
name = "native_stats"
version = "0.1.0"
edition = "2024"
```

**`native_stats/src/lib.rs`**

```rust
pub fn count_ones(value: u64) -> i64 {
    i64::from(value.count_ones())
}
```

**`src/main.finch`**

```finch,ignore
import stats

func main() {
    print(stats.countOnes(UInt(13)))
}
```

Run `finch run` and `finch run --release` from the package directory.
The example needs its local crate, so the standalone document runner
skips this one block. The [binding generator](../../crates/finch-bindgen/src/inventory/mod.rs)
maps Rust `u64` to Finch `UInt`. Passing `UInt64(13)` in this example
produces `E0371`. The distinction matters even on a 64-bit machine.

The author may [select exports or request a compatible whole crate](../../guide/src/rust-interop.md).
This example transfers two integers. A wrapper for a buffer or native
resource also has to specify ownership, validity, thread safety,
blocking and failure handling. Keep Rust layout and unwinding behind
the wrapper. A package author cannot ask the compiler to treat an
arbitrary function as safe inside `onExit`.

## Compiler and runtime checks

Each [entry](../../crates/finch-abi/src/builtins/exported.rs) supplies a module,
typed parameters and labels, a result, ownership, effects, target
availability and a native symbol or compiler lowering. Only the five
ordinary prelude functions are implicit. Calls to external code retain
their own cleanup checks. An unknown or inconsistent private operation
fails before object emission.

The [sema tests](../../crates/finch-sema/tests/stdlib_typecheck.rs)
cover toolchain membership and diagnostics. The [LSP tests](../../crates/finch-lsp/tests/lsp_features_comprehensive.rs)
check standalone editing and consumer completions. The [native program](../../crates/finchc/tests/plan_milestones_e2e.rs)
checks nested side effects, ignored parameters, ordinary local functions,
both bit-count implementations and large integer round trips.

## Acceptance

Run `finch doctest docs/rfcs/0013-runtime-builtins.md --run` and repeat with
`--release`. Test the native package separately. Keep the same-name
example passing and the private call rejected. The [big-number
tests](../../crates/finch-rt/tests/wave2_tls_bignum_mem_test.rs) cover
parse and format round trips for bases 2 through 36, zero, large
magnitudes and invalid bases. The [native tests](../../crates/finchc/tests/plan_milestones_e2e.rs)
compare software and accelerated bit counts on the same inputs. See [the Kani plan](../kani-regressions.md#runtime-builtins)
for what an ABI guard proves and what still needs a native program.
