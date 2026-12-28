# Finding Untested Code

`finch test --coverage` runs your tests as always. After them it lists the code
that none of them came to:

```finch
pub func portName(_ port: Int) -> String {
    match port {
        case 80 => "http"
        case 443 => "https"
        case _ => "unknown"
    }
}

pub func isPort(_ number: Int) -> Bool { number > 0 && number < 65536 }

pub func isLow(_ port: Int) -> Bool { port < 1024 }

@Test
func webPortsHaveNames() {
    #expect(portName(80) == "http")
    #expect(!isPort(0))
}
```

```console
$ finch test --coverage
...
src/lib.finch
  4   `case 443`           never runs
  5   `case _`             never runs
  9   `number > 0 && ...`  the left side is always false
  11  func isLow           no test calls it

app: 4 places that no test reaches, of 7
```

A **place** is where a program can take another way: a function, a branch, a
closure, the body of a loop, the right side of `&&`, or the code after an early
return. So the list also knows that a line runs while half of it never does.

`finch mutate` asks the next question: [would a test notice a mistake
there](mutation-tests.md)? Code that runs is not yet code that is tested. This
test runs much of `Int.parse` and checks nothing:

```finch
import strings

@Test
func parses() {
    _ = Int.parse("12")
    _ = Int.parse("x")
}
```

## Read the list

| Entry | What to do |
| --- | --- |
| `no test calls it` | Write the first test of this function, or remove it |
| `never runs` | Add a test that takes this way |
| `the left side is always true`, or `false` | Add a test in which the right side decides |
| `the condition is always true`, for an `if` without `else` | Add a test in which it does not hold |
| ``is always `nil` ``, for `a?.b` | Add a test with a value |
| `never fails`, for `call()?` and `call().mapError { ... }` | Add a test in which the call returns an error |

A function that no test calls is one entry. What is inside is not listed again,
and the same holds for each other place.

A value that is never missing, in `a ?? b` or `a?.b`, is not in the list. Mostly it
cannot be missing at all, and then no test would help. One line counts these places:

```text
app: in 2 more places a value is never missing, listed with -v
```

With `-v` they are entries that say `always has a value`. A test with `nil` reaches
them. `--deny-untested` never fails because of them.

Two kinds of entries share a line, because one test often reaches many of them:

```text
  12-34    `case .css` to `case .png`  23 cases never run
  105-131  func JobQueue.push          9 calls never fail
```

A test with a closed database can make all nine calls fail. The total still counts each
place. `-v` gives each one a line of its own, and shows the share of each file, such as
`src/lib.finch: 3 of 7`.

If a test fails, the list says so at its end. The test may have stopped early,
and then the list has entries that will go away.

## Leave a place out

An entry is a question and not a fault. An error that needs a full disk may
not be worth a test. Say so above the line or at its end:

```finch
enum SaveError { case full; case denied }

func message(_ error: SaveError) -> String {
    match error {
        // No test can fill a disk.
        // finch-coverage: allow(untested)
        case .full => "the disk is full"
        case .denied => "you may not write there"
    }
}

@Test
func aDeniedSaveSaysSo() {
    #expect(message(.denied) == "you may not write there")
}
```

The last line counts it apart: `0 places that no test reaches, of 3, and 1 allowed`.
Above a function the comment counts for the whole function, and at the top of a
file for the file.

There is no share to reach. Tests that only make a number larger help nobody.

## In a review

```sh
finch test --coverage --changed main --deny-untested
```

`--changed` lists only places on lines that differ from a branch, a tag or a commit. With
`--deny-untested` the command fails if there is an entry. Old code does not matter then, so
a project can begin on any day.

- The other side is the commit where the two branches parted. What others did
  on `main` since then is not in the list.
- Your side is what is on the disk, committed or not. A new file counts as a
  whole, also before `git add`, unless `.gitignore` names it.
- A file that you renamed or moved keeps its old lines.
- A line that you only removed has no place.

One entry stands for all that is inside it. So a function that no test calls is
listed if one line in it differs.

All tests run, since each can reach the new lines. [`finch mutate
--changed`](mutation-tests.md#choose-what-to-change) follows the same rules.

**Reject** a comparison that git cannot make. A folder without a repository, a
repository without a commit, an unknown name and a branch without a common
commit each have an error of their own, before the first test runs. In a job
that clones with `--depth 1`, fetch the branch first and enough of its history.

`--changed`, `--deny-untested` and `--lcov` need `--coverage` and say so.

## In an editor or on a website

```sh
finch test --coverage --lcov target/coverage.info
```

LCOV is the format that most editors and services read. The file has each line,
function and branch of the package. In the field for how often a line ran it has
the number of tests that came there, because Finch does not count runs. The paths begin at
the folder of the package. For several packages they begin at the folder of the workspace.
`--changed` does not make the file smaller. It also holds the values that are never missing.

## What is counted

- **Only what you wrote.** Methods that Finch derives have no places. A
  constant and the default value of a field or a parameter have none either.
- **Only the package itself.** `--workspace` gives each package its own list. The
  library and dependencies are not in it.
- **No tests.** `@Test` functions, `*_tests.finch` files and the `tests` folder
  have no places.
- **A generic function counts once**, whatever types it is used with.
- **A file that nobody imports is listed**, and so is a program in `src/bin`.
- **A trap is no way out.** Code after a call that trapped counts as reached,
  if no other place begins between them.

The other options of [`finch
test`](testing-formatting-and-editors.md#running-and-filtering-tests) work as
always. A name runs only some tests, and the list shows what these do not reach.
With `--lib` or `--test` it leaves out programs in `src/bin`.

A place is noted once in each process and only read afterwards. So tasks do
not wait for each other. The tests of the library take up to 4% longer. A test that
spends its time in calls of very small functions can take more than twice as long. A test that traps, is
stopped by its limit or ends its process keeps what it reached.

One thing differs in a program for coverage. A function that ends with a call
of itself and `?`, such as `return .ok(next(n - 1)?)`, normally runs without a new
stack frame for each call. Here each call has one, so a very deep recursion of
this form needs more memory.
