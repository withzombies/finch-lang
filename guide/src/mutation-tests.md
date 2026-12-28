# Finding Missing Tests

A test that passes does not say what it would have noticed. `finch mutate`
changes your code in small ways, one at a time, and runs the tests that come
to the changed place. If all of them still pass, it tells you the line and
the change.

```finch
pub func isLow(_ port: Int) -> Bool { port < 1024 }

@Test
func portsBelow1024AreLow() {
    #expect(isLow(80))
    #expect(!isLow(5000))
}
```

```console
$ finch mutate
src/lib.finch:1: `port < 1024` could be `<=`
    1 test comes here, and both sides are never equal
2 changes: 1 noticed, 1 not. 0.2 s
```

No test asks about port 1024. Add `#expect(!isLow(1024))`, and the entry is gone.

The command changes only the package that you name. Its tests, its `tests`
folder and its dependencies stay as they are. Nothing is written to your
source files. All changes are in one test program, and each run uses one of
them, so your package is compiled once.

This program does the same as yours while no change is in use, and can copy a
collection where yours works in place. So `testing.expectInPlace` always passes
in it.

## Read the report

Each entry has a reason:

| Reason | What to do |
| --- | --- |
| `no test comes here` | Write the first test of this code |
| `3 tests come here, and both sides are never equal` | Add a test with the value at the border |
| `3 tests come here, and it is always false` | Add a test in which the condition holds |
| `3 tests come here, and it never gives another value` | Add a test in which the two forms differ |
| `3 tests come here, and all of them pass with the change` | A result is wrong and nobody checks it. Check it |

The report shows one entry for each line, because one test often settles all
of them. `--all` shows every entry.

Some changes make no difference to anybody. `if a > b { a } else { b }` gives
the same with `>=`. No tool can recognize all of these, so there is no score
to reach, and the command succeeds whatever it finds. Read an entry as a
question: would I want to know if somebody wrote this?

To answer it in the source, write a comment above the line or at its end. Above
a function it counts for the whole function, and at the top of a file for the
file. `allow(all)` is for every kind.

```finch
func larger(_ a: Int, _ b: Int) -> Int {
    // Both are the same number then.
    // finch-mutate: allow(border)
    if a > b { a } else { b }
}

@Test
func theLargerOfTwo() {
    #expect(larger(1, 2) == 2)
    #expect(larger(3, 2) == 3)
}
```

The first run of a test tells which changes could make a difference to it, and
the test runs again only for those. That is right for a test that sees the same
values each time. A test that waits for a file watcher or a server can see
others in the next run, so an entry can come and go.

All tests have to pass without a change. If one fails, the command shows it and stops.

Test files run one after the other, as in `finch test`. But one test can run for
several changes at the same time, as with `--repeat`. So a test that uses
something outside of the program, such as a table with a fixed name, needs
[`sharing:`](testing-formatting-and-editors.md#a-process-for-each-test) even if
it is the only one. Such tests take turns, and a run with many of them is slow.
Every ten seconds the command says how many changes it has tried.

## Choose what to change

```sh
# One module of the package, or one file
finch mutate src/ports
finch mutate src/ports/parser.finch

# Only some kinds, or one more than usual
finch mutate --only border,equal
finch mutate --also number

# Only lines that differ from a branch, for a review
finch mutate --changed main

# Only show the changes
finch mutate --list

# Fail if a change is not noticed, for a package that wants it so
finch mutate --deny-missed
```

`--changed` compares as [`finch test --coverage --changed`](coverage.md#in-a-review) does.
`-p`, `--workspace`, `--lib`, `--test` and `--jobs` work as in
[`finch test`](testing-formatting-and-editors.md#running-and-filtering-tests).

| Kind | Change | By default |
| --- | --- | --- |
| `condition` | A condition is always true, or always false | yes |
| `negate` | A condition is reversed | yes |
| `border` | `<` and `<=`, `>` and `>=` | yes |
| `exact` | `<` and `>` to `!=`, `<=` and `>=` to `==` | asked |
| `equal` | `==` and `!=` | yes |
| `logic` | `&&` and `\|\|` | yes |
| `side` | `a && b` to `a` or `b`, the same for `\|\|` | yes |
| `arithmetic` | `+` and `-`, `*` and `/`, `%` to `*`, also in `+=` and `&+` | yes |
| `plain` | `x += e` to `x = e` | yes |
| `bits` | `&` and `\|`, `^` to `&`, `<<` and `>>` | yes |
| `sign` | `-a` to `a`, `!a` to `a` | yes |
| `range` | `..<` and `...` | yes |
| `flag` | `true` and `false`, where written | yes |
| `number` | A written number plus one, minus one, or zero | asked |

Two forms that give the same change appear once. For example, `equal` reverses
the condition `a == b`, so `negate` leaves it alone.

An operand always runs once and in the order of the source, and the right side of
`&&` and `||` runs only when its form needs it.

## Changes that never end

`i += 1` as `i = 1` can loop for ever. A changed program stops after ten times
the rounds of its first run and a million more. It also stops at ten times the
memory and 256 MiB more. A test that only waits stops at its `limit:`, or at ten
times its first run and ten seconds more. A change that is stopped is noticed.

## Where nothing is changed

Texts for people and sizes that only save work do not need tests. So these stay
as they are:

- the arguments of `print`
- the arguments of `log.log`, `log.trace`, `log.debug`, `log.info`, `log.warn` and `log.error`,
  also as methods of a logger
- the capacity in `buffer` of a stream or an array, `mem.withBuffer` and `mem.checkout`
- the methods of `Display` and `Debug`
- everything in tests, in `*_tests.finch` files and in the `tests` folder

`while true`, the constants of a module and the default values of fields and
parameters stay too.

**Reject** a kind that does not exist. `finch mutate --only borders` says that
`--only` expects the names of kinds, and `finch help mutate` lists them.
