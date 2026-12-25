# RFC 0034: Everything in a `*_tests.finch` file is test code

**Status:** Implemented on 24 December 2026. See
[test files](../../guide/src/testing-formatting-and-editors.md#test-files). *Today* describes
the compiler at `6ca47d3d`, before the change.

## Summary

A test often needs a helper, such as a function that opens a signed-in browser. If the helper
names a package from `[dev-dependencies]`, Finch refuses it, even in a file such as
`pages_tests.finch`. Only the body of an `@Test` function may use such a package. I propose
that a file in `src/` whose name ends in `_tests.finch` belongs to the tests as a whole. Its
functions, types and imports exist only for `finch test`. Ordinary code cannot use them, and
an ordinary build does not read the file. All 116 such files in Wisps can be left out today
without an error in the rest.

```finch,ignore
import kit

func signedIn() -> kit.Browser { kit.open() }

@Test
func startsWithoutCookies() { #expect(signedIn().cookies == 0) }
```

## Motivation

The package `kit` is a development dependency of `app`, and this is `app/src/pages_tests.finch`:

```finch,ignore
@Test import kit

func signedIn() -> kit.Browser { kit.open() }

@Test
func startsWithoutCookies() { #expect(signedIn().cookies == 0) }
```

`finch test` answers:

```text
error[E0214]: module `kit` is only imported for tests
 --> app/src/pages_tests.finch:3:20
  |
1 | @Test import kit
  | ---------------- available only inside this module's `@Test` functions
...
3 | func signedIn() -> kit.Browser { kit.open() }
  |                    ^^^^^^^^^^^ ordinary code cannot use a test-only import
  |
  = help: use `import kit` without `@Test` if production code needs this module
```

The help leads the wrong way, because no production code needs the module. Wisps met this
while writing its package `wisp_testing`. What is left today:

- **Repeat the helper** in the body of each test.
- **Move the tests to `tests/`.** Each file there is a program of its own. It sees only the `pub`
  declarations of the library and cannot share a helper with the next file.
- **Move the helper into a package** for tests. That fits a large helper, but it cannot use
  what is private in `app`.

The rule also fails in the other direction. A file named `pages_tests.finch` is an ordinary
file to the compiler, and two mistakes pass `finch check` without a message:

1. Ordinary code calls a helper that stands in a test file.
2. An `import json` in a test file also serves the ordinary files of the module. Whoever
   removes the last test that needs JSON, and the import with it, breaks the program.

And each edit of a test file compiles the program again, since the file belongs to it.

## Guide-level explanation

Put tests beside the code that they check. A few short ones can stand in the same file, marked
with `@Test`. For more, make a file whose name ends in `_tests.finch`:

```text
src/pages.finch
src/pages_tests.finch
```

Everything in the second file is for tests: imports, helpers and types. It can use what is
private in the module, and packages from `[dev-dependencies]`. `finch build`, `finch run` and
programs that import the package never see it. A `pub` helper is there for the tests of the
other modules in the package.

Ordinary code cannot use anything from it. **Reject**, with this message:

```text
error[E0207]: `sampleVisits` exists only for tests
  |
1 | pub func visits() -> Int { sampleVisits() + 1 }
  |                            ^^^^^^^^^^^^ used by ordinary code
  |
  = note: it is declared in `pages_tests.finch`, and files with this ending belong to the tests
  = help: move it to a file without `_tests` in its name
```

## Reference-level explanation

1. **Which files.** A file in a source folder is a *test file* if its name ends in
   `_tests.finch`. Nothing else counts: not `_test.finch`, not a folder `tests` inside `src/`, and
   not what the file contains. The files in the folder `tests/` of a package stay as they are.
2. **What it means.** Each declaration and import of a test file exists only in the graph for
   tests, as an `@Test` function does today. Only tests of the same package load it. The tests of
   a program that depends on the package do not.
3. **What it sees.** All declarations of its module, including private ones, its own imports, the
   `@Test import` lines of the module and other test files of the module.
4. **Who sees it.** `@Test` functions anywhere in the module, and test files. Ordinary code gets
   error `E0207` above. This also holds during `finch test`, so that a passing test never hides a
   program that does not build.
5. **Implementations.** An `impl` in a test file exists only for tests too. Ordinary code that
   relies on it is refused, with the message for a missing implementation. A test file cannot
   give an ordinary type an `init` or `Drop` (`E0208`). Both would change what ordinary code does
   with the type during a test run.
6. **Imports.** `import kit` in a test file is an import for tests (question 76). It no longer
   serves the ordinary files of the module.
7. **`pub`** shares a declaration with the tests of the other modules in the package. The first
   text of this RFC said that it has no use. Folio showed the opposite: tests in three modules
   use the picture that `storage/image_formats_tests.finch` makes.
8. **One file alone.** A module that is one file, such as a suite in `tests/`, is a program. Its
   name says nothing about what is in it.

`@Test` still marks the functions that run. `@Test` functions and `@Test import` in ordinary
files keep their rules.

**In the compiler.** `load_package` in `finch-sema/src/module_loader.rs` already drops `@Test`
functions and imports unless the graph includes tests. It drops whole files at the same place.
In a graph with tests, `collect/test_files.rs` keeps a second set of names, members and
implementations without those of tests, and exchanges the two before each declaration. Lookup
itself does not change, so ordinary code finds in `finch test` what it finds in `finch build`.
The standard library follows the same rule. `finch-pkg` leaves the files out of the fingerprint of a build. The editor shows them
as it shows `@Test` functions. Generated code and the runtime do not change, so nothing
changes for tasks, memory or workers.

## Drawbacks

- **The name of a file gets a meaning.** Renaming `pages_tests.finch` to `pages_checks.finch` turns
  its helpers into ordinary code. Finch has such names already: `main.finch`, `lib.finch`,
  `src/bin` and `tests/`.
- **Programs can stop compiling** if ordinary code uses something from such a file. We found
  none in Wisps, but other programs may have it.
- **`finch check` finds fewer mistakes.** It reads no tests today, but it does report a mistake in
  a helper of a test file. After the change only `finch test` and the editor would.

## Rationale and alternatives

- **A mark in the file**, such as `@Test module` in the first line. It says the same without a
  meaning for the name. But the name is already the convention of the standard library, Wisps
  and our own instructions. A file could then be named like a test and not be one, which is
  the confusion we have today.
- **`@Test` on each helper.** `@Test func signedIn() -> kit.Browser` looks like a test that
  should run. Finch would have to tell them apart by parameters and result, which is a guess.
  A second word such as `@TestOnly` avoids that, but has to be repeated for each function, type
  and `impl`.
- **Infer it.** A helper that only tests call could count as test code. An edit somewhere else
  could then change what a helper may use. The
  [RFC about test imports](0018-test-only-imports.md) turned this down for the same reason.
- **A library instead of a language change.** Helpers in a package of their own work today, and
  stay right for helpers that several packages share. They cannot see private declarations.
- **Do nothing.** Every program can be written. Tests with helpers repeat code or move to
  `tests/`, and the two silent mistakes above stay.

The RFC about test imports named this design as an alternative. It chose `@Test import` as the
smaller step for one test beside its type. That still fits there. It does not fit helpers.

## Prior art

| System | What it does | What it teaches |
| --- | --- | --- |
| **Go** | A file whose name ends in `_test.go` is [excluded from regular builds and included by `go test`](https://pkg.go.dev/testing) | The same rule as here, for the same layout: tests beside the code, with access to private names |
| **Rust** | `#[cfg(test)]` on a module [compiles it only for `cargo test`](https://doc.rust-lang.org/book/ch11-03-test-organization.html). [Development dependencies](https://doc.rust-lang.org/cargo/reference/specifying-dependencies.html#development-dependencies) are only for tests, examples and benchmarks | A group of helpers and imports is marked once, not one by one. Each file in `tests/` is a crate of its own, as in Finch |
| **Kotlin** | Tests are a source set of their own, which [can access the internal declarations of `main`](https://kotlinlang.org/docs/visibility-modifiers.html#modules) | The direction is the same: tests see the program, and the program does not see the tests |
| **Gradle** | [Test fixtures](https://docs.gradle.org/current/userguide/java_testing.html#sec:java_test_fixtures) are a third place for helpers that several projects share | Sharing helpers between packages is a separate need. In Finch a package for tests covers it |
| **Zig** | [`test` blocks are left out of a build](https://ziglang.org/documentation/master/#Zig-Test) that is not a test | Marks single tests, as `@Test` does |
| **Swift** | Tests are targets of their own and use `@testable import` to see internal names *(from memory)* | Finch has this split with `tests/`, without access to private names |

Go users have asked to import helpers from the `_test.go` files of *other* packages, for example
in [issue 31135](https://github.com/golang/go/issues/31135). We only saw a summary of that
discussion. This proposal does not allow it either.

## Verification

- The example above passes `finch test`, in debug and release, with `kit` only in
  `[dev-dependencies]`.
- `finch build` of the same package works without the folder of `kit`.
- One refused program for each way ordinary code can reach a test file: a function, a type, an
  `impl`, an import and a generic function. Each fails in `finch check` and in `finch test`.
- A mistake in a test file does not stop `finch build`, and an edit there leaves it `Fresh`.
- The tests of a dependency are never loaded.
- The library suites run the same number of tests as before. Wisps passes all its tests.

## Plan

1. Drop test files from ordinary builds and refuse their use by ordinary code. Correct what this
   finds in the library and examples.
2. Give imports in test files the new meaning, and update the lints for imports, the formatter,
   the editor and the guide.
3. Tell Wisps, with an entry in the list of breaking changes.

Steps 1 and 2 land together, since a helper needs both.

## Decisions

Ryan answered both on 24 December 2026.

- **75.** Should every file in `src/` whose name ends in `_tests.finch` count as test code? **Yes.**
- **76.** Should an ordinary `import` in such a file count as an import for tests? **Yes.**
  `@Test import` means the same there, and the lint `L0013` with its automatic fix writes
  `import`.

## Future possibilities

Files in `tests/` could share helpers through a common folder. Wisps mentioned this as part of the
same problem, but with this proposal those tests can stay beside the code. It can wait until
somebody needs it for real integration tests.

## What was checked

- **Run** with the installed `6ca47d3d` on macOS arm64: the refused helper, both silent mistakes,
  and the new compilation after an edit of a test file. A mistake in a helper of a test file
  stops `finch build`. An unused helper does not reach the program, in debug or release, so the
  size does not change.
- **Run** on a copy of Wisps at `e84de00`: `finch check` passes with all 116 `*_tests.finch` files
  in `src` folders taken away. They hold about 327 functions without `@Test`, counted with a
  text search. The check took 11.7 s with the files and 10.2 s without, once each on a busy
  machine.
- **Read**: the module loader and the linked pages for Go, Rust, Kotlin, Gradle and Zig.
- **After the change**, on macOS arm64: the library runs the same number of tests in each module.
  Its one mistake was `json.finch`, which used the `import json` of its test file. Wisps gives
  the same test results with the old and the new compiler, without an edit.

## References

- [Imports used only by inline tests](0018-test-only-imports.md)
- [Test-only imports in the guide](../../guide/src/testing-formatting-and-editors.md#test-only-imports)
- The linked pages under *Prior art*
