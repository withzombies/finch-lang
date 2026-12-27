# `finch-exports`

A function in [`finch-rt`](../finch-rt/README.md) that compiled code calls is
the only definition of its signature. This crate writes the compiler's rows
in [`finch-abi`](../finch-abi/README.md) from it. A row written by hand could
say `i64` where Rust reads an address, and nothing before the crash would
notice.

```sh
FINCH_WRITE_TABLES=1 cargo test --locked -p finch-exports
```

Without the variable the test fails if a checked-in table is stale. The
[generator](tests/tables/main.rs) reads the source, once for each supported
target, and needs neither the runtime nor the compiler to build. It stops at
a type, a `cfg` or a word that it does not know.
[Another test](../finch-rt/tests/exported_functions/main.rs) compares the rows
with the types that rustc sees.

[`finch-runtime`](../finch-runtime/README.md) calls the runtime by its C names
and declares those functions itself. The generator compares each declaration
with the function, so a changed signature fails here too.

## What the signature says

Count, order and kind of the arguments and the result. The
[MIR verifier](../finch-mir/src/verify/calls.rs) compares each call with them,
so write the type that is true.

| Rust type | Kind |
| --- | --- |
| `bool` | A `Bool`. A `u8` is a byte, a status or a small code |
| `*mut BufferHeader` | A string, an array, a dictionary or a set |
| `*mut ObjHeader`, or a struct that starts with one | A counted object |
| `*mut T`, where `T` is one of these or a number | Memory for a value of that kind |
| `*const ElemOps`, `SetOps` or `DictOps` | The operations of an element, a set or a dictionary |
| A function, or `Option` of one | Code with that number of parameters |
| Any other pointer | An address without a count |

A function for the standard library also names the Finch types. Its
arguments have a kind, such as `text`, `raw_bytes` or `flag`, and its results
are `NewText`, `NewBytes`, `Flag`, `Present` or `Failed`.
[`input.rs`](../finch-rt/src/batteries/input.rs) explains them. A plain
pointer or `u8` is an error there. The names are aliases, so the test sees
that `NewText` is an address and cannot see whether the function made a
string.

## What an attribute says

`#[runtime(...)]` describes a function that generated code calls by itself. An
exported function without an attribute is one of these with none of the facts.

| Word | Meaning |
| --- | --- |
| `parks` | The call may park the task |
| `refuses` | A cancelled call returns a refusal, so the caller has no cancellation edge |
| `takes(0)` | The claim on this argument passes to the runtime |
| `fails(Io)` | It returns a code that selects the case of an error, and the last argument is where the message goes |
| `names_caller` | It finds a mistake itself and names the line of its caller |

`#[builtin("fs", "tempfile", Blocking)]` describes a function that these
modules of the standard library call by its name. One of the
[effects](../finch-abi/src/builtins.rs) follows the modules. `names_caller` is
as above. `labels(at, little)` names the arguments that have a label in Finch.

An operation that the compiler expands or replaces has no function. Its row
is written by hand in [`symbols.rs`](../finch-abi/src/symbols.rs) or
[`builtins.rs`](../finch-abi/src/builtins.rs).
