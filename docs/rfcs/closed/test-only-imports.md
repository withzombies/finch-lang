# RFC — Imports used only by inline tests

**Status** — Implemented. See [test-only imports](../../../guide/src/testing-formatting-and-editors.md#test-only-imports) and [development dependencies](../../../guide/src/modules-and-workspaces.md#local-dependencies-and-dev-dependencies).
Since 24 December 2026 a helper can stand in a [test file](test-files.md).
The original proposal below records the previous behavior and motivation.

## Does importing time bring in JSON?

An application does not get to call `json.encode` just because it
imports `time`. Finch requires its own `import json`. But the import
in [duration.finch](../../../stdlib/time/duration.finch) is an
ordinary module dependency today, even though only
[one test](../../../stdlib/time/duration.finch) needs it.

```finch
import time

func main() {
    print(Duration.seconds(2).asMilliseconds())
}
```

This prints `2000`. The front end sees `time`’s import of `json`.
The generated MIR for this program contained no JSON call. Dependency
resolution, visibility to the caller and code that actually executes
are three different questions.

**Reject today.** This produces `E0214`, “module `json` is not imported”.

```finch,compile_fail
import time

func main() {
    let value = json.encode(Duration.seconds(2))
    print(value.isOk)
}
```

The [embedded module loader](../../../crates/finch-sema/src/module_loader.rs)
removes `@Test` functions before collecting imports. The import
declaration survives. When checking a file directly, Finch checks
its inline tests too. I checked a temporary copy of `duration.finch`
without the import. Keeping the tests produced `E0214`. Removing
the tests made the file check successfully, including `Duration`’s
`Encode` and `Decode` conformances. The original file passed all
ten tests.

## What to use today

[Integration tests and development dependencies](../../../guide/src/modules-and-workspaces.md#local-dependencies-and-dev-dependencies)
let a package put public-API tests in `tests/` with their own imports.
An external helper package used there belongs in `[dev-dependencies]`.
The [package loader](../../../crates/finch-pkg/src/linker.rs)
has a distinct path for those edges. A standard-library import has
no such manifest switch. Moving an import into a second ordinary file
in the same module still contributes an import to that module.

## Proposed spelling

Reuse the existing test attribute. Keep the import near the top of
the source so the difference is visible in a review.

```finch,ignore
import time
@Test import json

@Test
func durationRoundTrip() {
    let original = Duration.milliseconds(4500)
    match json.encode(original) {
        case let .ok(encoded) => {
            #expect(encoded == "{\"millis\":4500}")
            let decoded: Result<Duration, JsonError> = json.decode(encoded)
            match decoded {
                case let .ok(back) => #expect(back == original)
                case .err(_) => #expect(false)
            }
        }
        case .err(_) => #expect(false)
    }
}
```

In `duration.finch` itself, omit the example’s `import time`.
The [parser today](../../../crates/finch-syntax/src/parser/decl.rs)
rejects `@Test import json` with `E0122`. This RFC extends the
attribute to one additional declaration kind. It adds no keyword.

## Rules

| Where the name is used | Visible? |
| --- | --- |
| An inline `@Test` function in the owning module | Yes, including completion, navigation and diagnostics. |
| Ordinary code, even during `finch test` | No. Keep its production dependency graph unchanged. |
| A normal helper called only by a test | No. Keep the helper local to the test or use a separate integration suite. |
| A consumer or another module’s tests | No. Imports never leak through a dependency. |

Report an ordinary use at its source and point to the test-only
import. Suggest making the import ordinary if the application really
requires it. A test-only import of an already ordinary dependency is
redundant. Offer a lint to remove the duplicate. No silent promotion
because an ordinary declaration happens to refer to a test name.

**Alternative.** A `tests/` file is enough for public API tests today.
A convention such as `*_test.finch` would also isolate whole groups
of helpers, but needs new file discovery rules. Inline imports are
a smaller change for a single round trip beside its type. Avoid
inferring the dependency’s role from its current callers. A later
edit should make a dependency change visible.

## Compiler and tests

Represent ordinary and test-only edges separately in the AST and
loader. Resolve and check production declarations with the ordinary
edges, then extend the environment for each test body. Drop test
edges along with test declarations when importing a dependency,
before cycle checking or queuing embedded modules. Test-only cycles
are errors in the selected test graph. Include the graph mode in
incremental cache keys. Teach the formatter, LSP, doctest item
scanner and package tool the same rules.

Run the example as an inline test and check its consumer in both
debug and release. Test an unavailable dev dependency, a normal
function using the test import, cross-file use, a test-only cycle,
and a package whose dependency also has private tests. Assert that
importing `time` alone creates no test edge to `json`. Keep the
`Duration` round trip as the end-to-end acceptance test.
