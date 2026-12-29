# Finding Missing Tests

A test that passes does not say what it would have noticed. `finch mutate`
changes your code in small ways, one at a time, and runs the tests that come
to the changed place. If all of them still pass, it tells you the line and
the change.

```finch
pub func isAllowed(_ port: Int, asRoot: Bool) -> Bool { asRoot || port >= 1024 }

@Test
func lowPortsAreForRoot() {
    #expect(isAllowed(5000, asRoot: false))
    #expect(!isAllowed(80, asRoot: false))
}
```

```console
$ finch mutate
src/lib.finch:1: `asRoot || port >= 1024` could be `port >= 1024`
    1 test comes here, and it never gives another value
3 changes: 2 noticed, 1 not. 0.2 s
```

No test asks about root. Add `#expect(isAllowed(80, asRoot: true))`, and the entry is gone.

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

`could be left out` means that a statement can be gone. An entry about a function of
the library also says which test is missing:

```console
src/shop/orders.finch:41: `sql.withTransaction(db) { ... }` could be `body(db)`
    3 tests come here, and all of them pass with the change. Let the second statement fail and look at what the first one wrote
```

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
finch mutate --also border,number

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
| `strings` | `prefix` and `suffix`, `trimmed` left out, and the like | yes |
| `collections` | `last` to `first`, `sorted` left out, and the like | yes |
| `numbers` | `min` and `max`, another `RoundingMode`, `abs` left out, and the like | yes |
| `dates` | `addingMonths` and `addingDays`, `next` and `previous`, and the like | yes |
| `files` | `fs.append` to `fs.writeString` | yes |
| `database` | `sql.withTransaction` runs its block without a transaction | yes |
| `web` | A header, a query parameter or `errorForStatus` left out | yes |
| `security` | `verifyPassword` or the check of a signature always succeeds | yes |
| `tasks` | `tasks.retry` tries once | yes |
| `call` | A call whose result nobody uses is left out | yes |
| `store` | `x = e` is left out | yes |
| `ignore` | `save()?` goes on after an error | asked |
| `condition` | A condition is always true, or always false | yes |
| `negate` | A condition is reversed | yes |
| `missing` | `if let`, `guard let` and `?.` find `nil` | yes |
| `fallback` | `a ?? b` and `a.unwrapOr(b)` to `b` | yes |
| `loop` | A `for` loop runs no round | yes |
| `jump` | `continue` to `break` | yes |
| `border` | `<` and `<=`, `>` and `>=` | asked |
| `exact` | `<` and `>` to `!=`, `<=` and `>=` to `==` | asked |
| `equal` | `==` and `!=` | yes |
| `order` | `.less` and `.greater` | yes |
| `logic` | `&&` and `\|\|` | yes |
| `side` | `a && b` to `a` or `b`, the same for `\|\|` | yes |
| `arithmetic` | `+` and `-`, `*` and `/`, `%` to `*`, also in `+=` and `&+` | yes |
| `plain` | `x += e` to `x = e` | yes |
| `bits` | `&` and `\|`, `^` to `&`, `<<` and `>>` | yes |
| `sign` | `-a` to `a`, `!a` to `a` | yes |
| `range` | `..<` and `...` | asked |
| `flag` | `true` and `false`, where written | yes |
| `number` | A written number plus one, minus one, or zero | asked |

The first nine change only calls of the library, and the rows are in
[`stdlib/mutations.tsv`](https://github.com/withzombies/finch-lang/blob/main/stdlib/mutations.tsv).
Kinds that are *asked* found too few missing tests in our own programs. Try `border` where the
limits matter: `port < 1024` as `<=` asks for a test with port 1024.

Two forms that give the same change appear once. For example, `equal` reverses
the condition `a == b`, so `negate` leaves it alone.

An operand always runs once and in the order of the source, and the right side of
`&&` and `||` runs only when its form needs it.

## Changes that never end

`i += 1` as `i = 1` can loop for ever. A changed program stops after ten times
the rounds of its first run and a million more. It also stops at ten times the
memory and 256 MiB more. A test that only waits stops at its `limit:`, or at ten
times its first run and ten seconds more. A test with a `memory:` stops there, and one
that draws values keeps to it only in its first try. A change that is stopped is noticed.

## Where nothing is changed

Texts for people and sizes that only save work do not need tests. So these stay
as they are:

- the arguments of `print`
- the arguments of `precondition` and `assert`, which show only in a program that stops
- the arguments of `log.log`, `log.trace`, `log.debug`, `log.info`, `log.warn` and `log.error`,
  also as methods of a logger
- the capacity in `buffer` of a stream or an array, `mem.withBuffer` and `mem.checkout`
- the methods of `Display` and `Debug`
- calls of `tasks.sleep` and `tasks.yieldNow`, which are never left out
- calls of `hash(into:)` inside the `hash(into:)` of a type, since with one of them less a set
  is only slower
- everything in tests, in `*_tests.finch` files and in the `tests` folder

`while true`, the constants of a module and the default values of fields and
parameters stay too.

Only code you write can change. When an array's `last` property satisfies
a trait, the compiler supplies the getter for `impl<T> HasLast for [T] {}`.
There is no change on that line. If you write a getter that reads
`self.cells.last`, the `collections` kind can try `first` there.

**Reject** a kind that does not exist. `finch mutate --only borders` says that
`--only` expects the names of kinds, and `finch help mutate` lists them.
