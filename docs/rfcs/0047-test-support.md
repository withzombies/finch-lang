# RFC 0047: Shorter tests that say what went wrong

**Status:** Accepted by Ryan on 26 December 2026. Steps 1 to 8 of the [plan](#plan) are implemented. *Today* describes the compiler at `c31e12ac` (26 December 2026). Examples marked `ignore` show the proposed syntax and do not compile. It builds on [RFC 0045 on smaller traits](0045-smaller-traits.md), which brings `datetime.ManualClock`.

## Summary

Ryan: "design a test support RFC to make testing easier. I'm thinking things like making mocking, answering, helper functions, fixtures, etc easier."

We counted what the tests of `finch-wisps` (819 test functions) and of the library (1,807) write again and again. **Mocks are not the problem. Failures are.** A test cannot stop with a reason, 47% of the checks show no value when they fail, a failed check skips all cleanup, and 23 tests report `ok` although their server was not there.

```finch,ignore
@Test
func aSaleIsNoted() {
    let shop = openShop()                                   // a temporary database, removed afterwards
    let bird = #require(shop.find("wren"))                  // the value, or the end of this test
    #expect(shop.sell(bird) == .ok(3) && bird.isWild)       // says which half was false, and goes on
    #expect(shop.mail.sent.asked() == ["Sold: Wren"])       // a double that remembers its calls
}
```

I recommend, most useful first: `#require`, an `#expect` that goes on and shows its values, skipping with a reason, a process for each test by default, shared helpers in `tests/support/`, and a small module `testing` with six names. **No generated mocks, no fixture system, no snapshots, no tags and no virtual time,** because no test of today would use them.

## Motivation

### A failed check loses the reason, and the cleanup

```finch
import tempfile
import fs

func load(_ id: Int) -> Result<String, fs.FsError> { .err(.notFound("birds.txt")) }

@Test
func forced() { #expect(load(1).ok()! == "wren") }

@Test
func both() { #expect(1 == 1 && "a" == "b") }

@Test
func leavesAFolder() {
    let done = tempfile.withTempDir { (dir) -> Result<Void, fs.FsError> in
        #expect(dir.path() == "x")
        return .ok(())
    }
    #expect(done.isOk)
}
```

`finchc test` prints, shortened:

```text
finch runtime trap: force unwrap of nil at a_tests.finch:7:25
finch runtime trap: assertion failed at a_tests.finch:10: #expect(1 == 1 && "a" == "b") failed
finch runtime trap: assertion failed at a_tests.finch:15: #expect(dir.path() == "x") failed
  dir.path() was "/var/folders/.../finch-dir-42f1c3c2b9d7c1119eef80cf01173098"
  expected "x"
```

- **The first** had the reason, `notFound("birds.txt")`, and threw it away.
- **The second** does not say which half was false.
- **The third** leaves its folder on the disk. A failed `#expect` stops the process, so neither `onExit` nor `Drop` runs. We found the folder afterwards.

### What is written again and again

Counted by scripts that read text and not types.

| Pattern | `finch-wisps` | Library |
| --- | --- | --- |
| Checks with `#expect` | 3,452 | 9,522 |
| ... that show no value on failure (`&&`, `contains`, `isOk`, `false`) | 1,608 (47%) | 4,117 (43%) |
| Unwrapping with `.ok()!` | 257 | 2 |
| ... with `must(...)`, written by hand in 4 files | 99 | 0 |
| ... with `else { #expect(false) ... }` | 96, 280 extra lines | 238, 645 extra lines |
| ... with `case .err(_) => #expect(false)` | 0 | 499 |
| Tests that return a `Result` to use `?` | 12 | 79 |
| Tests that pass without running, because no server is set | 23 | 0 |
| Temporary folders | 34 | 76 |
| Waiting in a loop that never gives up | 14 | 33 |
| Tables with `@Test(arguments:)` | 56 | 11 |
| Hand-written doubles | 23, 174 lines | 62, 585 lines |
| Files with seeds or random numbers | 18 | 3 |
| Snapshot files, tags | 0 | 0 |

The four `must` show the gap best. `precondition` has no message and does not end a function that returns `T`, so somebody wrote this:

```finch,ignore
func must<T>(_ value: T?) -> T {
    precondition(value.isSome)
    guard let value else { return must(value) }   // never reached, but the compiler wants a value
    return value
}
```

`wisp_testing` has the same trouble 23 times: its `fail` prints the reason, traps, and ends in `while true {}`. The trap names a line in the library and not in the test.

## Guide-level explanation

### `#expect` goes on, `#require` stops

```finch,ignore
@Test
func findsTheWren() {
    let birds = #require(load("birds.txt"))     // Result: the value, or stop and show the error
    let wren = #require(birds.first)            // optional: the value, or stop
    #require(wren.id > 0)                       // condition: stop if false
    #expect(wren.name == "Wren")                // note it and go on
    #expect(wren.isWild && wren.weight < 12)
}
```

```text
test findsTheWren ... FAILED
  birds_tests.finch:6: #expect(wren.name == "Wren")
    wren.name was "Robin"
    expected "Wren"
  birds_tests.finch:7: #expect(wren.isWild && wren.weight < 12)
    wren.isWild was true
    wren.weight was 14
    expected < 12
```

Two spellings, for two different things. `#require` ends the test as a timeout ends a block: each `onExit` and `Drop` runs, children end, and the folder is gone.

### Helpers need nothing special

A failure in a helper names the line in the helper and how the test got there:

```finch,ignore
func checkBird(_ bird: Bird) { #expect(bird.name == "Wren") }
```

```text
  birds_tests.finch:14: #expect(bird.name == "Wren")
    bird.name was "Robin"
    expected "Wren"
    called at birds_tests.finch:31 in findsTheWren
```

A helper that has its own reason says it with `testing.fail`, which returns `Never`:

```finch,ignore
import testing

pub func click(_ words: String) -> Page {
    guard let link = self.link(words) else { testing.fail(f"no link says '{words}' on {self.path}") }
    return self.open(link)
}
```

Such a helper can stand in a library. `connections.checkDriver` and `wisp_testing` are examples.

### Skipping says so

```finch,ignore
@Test
func onPostgres() {
    guard let port = process.envVar("WISP_POSTGRES_PORT") else { testing.skip("set WISP_POSTGRES_PORT") }
    ...
}
```

```text
test onPostgres ... skipped: set WISP_POSTGRES_PORT
test result: ok. 812 passed; 0 failed; 23 skipped
```

`finch test --deny-skips` fails on any skip. Use it where the server has to be there.

### A fixture is a value

It is a function that returns an object. [An object that only a local refers to ends with its block](../../guide/src/structs-and-classes.md#deterministic-final-cleanup-with-drop), and Finch promises that. This runs today:

```finch
import tempfile
import sqlite
import sql

class Office {
    let folder: tempfile.TempDir
    let db: sqlite.SqlitePool
}

func office() -> Office {
    let folder = tempfile.TempDir.create().ok()!
    return Office(folder: folder, db: sqlite.openPool(folder.path() + "/db.sqlite", maxConnections: 4).ok()!)
}

func main() {
    let here = office()
    precondition(sql.exec(here.db, "CREATE TABLE birds (name TEXT)").isOk)
}   // the folder is removed here
```

`finch-wisps` writes this 34 times as a block with a result that has to be checked again. Nothing kept it from using the value except that a failed check left the folder behind.

A server needs a task, so it is a block: `http.withServer(kernel) { address in ... }`.

If cleanup has to wait, as `DROP DATABASE` does, hand it to the test: `testing.afterwards { _ = sql.exec(admin, "DROP DATABASE " + name) }`. It runs when the test has ended, also after `#require`.

### A double is a type you write, with answers from the library

```finch,ignore
class FakeLog {
    let notes: testing.Answers<JobEvent, Void> = testing.Answers.always(())
    let troubles: testing.Answers<String, Void> = testing.Answers.always(())
}

impl JobLog for FakeLog {
    func note(_ event: JobEvent) { self.notes.call(event) }
    func trouble(_ queue: String) { self.troubles.call(queue) }
}
```

`Answers` is a function that remembers what it was asked. It answers in one of three ways:

```finch,ignore
testing.Answers.always(.ok(200))                          // the same each time
testing.Answers.by { letter in .ok(letter.to.count) }     // worked out from the question
testing.Answers.inTurn([.ok(1), .err(.busy), .ok(2)])     // one after the other
```

`asked()` gives the questions in order and `left()` the number of answers not used. One call too many ends the test:

```text
  a fourth call, and only 3 answers were given
    called at mail_tests.finch:12 in FakeMailer.send
    called at mail.finch:88 in Post.deliver
    called at mail_tests.finch:40 in lettersAreSentOnce
```

It also stands in for a closure, which is what most programs take: `retrying { request in answers.call(request) }`.

### Waiting for something

```finch,ignore
let begun = sync.Gate()
scope.spawn { begun.open(); work() }
begun.wait()                                               // no polling, no fixed time

#require(testing.eventually { mail.sent().count == 2 })    // only if nothing can tell you
```

### Tables and random cases

`@Test(arguments: 1...24)` works like the list of 24 numbers that is written out today. A loop over rows is fine too, since `#expect` goes on, and it shows the variables that stand in the condition, so the row is visible.

```finch,ignore
@Test
func sortingKeepsEveryItem() {
    testing.forAll { draw in
        let items = draw.list(upTo: 20) { draw.int(in: -1000...1000) }
        #expect(items.sorted().count == items.count)
    }
}
```

It tries 1,000 lists. After a failure it looks for a smaller one and reports that, with the seed.

## Reference-level explanation

### The end of a test

1. The harness runs each case in a cancellation boundary of its own.
2. A failed `#expect` adds a record and goes on. After 20 records the case stops, so that a loop cannot fill the disk.
3. A failed `#require`, `testing.fail` and `testing.skip` add a record, cancel that boundary and give control away. The path up to the harness is the one that [cancellation](../../guide/src/stdlib/tasks.md#taskswithcancellation) already takes.
4. Then the actions of `afterwards` run, last one first, outside of the boundary. They may wait.
5. The case fails if there is a failure record, or if the process stopped. A failure wins over a skip.

**We tried step 3 as a library, and it works today.** With `stop.cancel()` and `tasks.yieldNow()` a failure three calls deep in a child task ran three `Drop`s, the cleanup of a sibling that slept for five minutes, and removed the folder. It also worked inside `Mutex.withLock` and an actor, which were usable afterwards, inside a nested timeout, and inside `map`. Debug and release agree.

| Where | What `#require` does |
| --- | --- |
| In a child task, a lock or a callback of the test | Ends the test |
| In a task that does not belong to the test, such as a `Service` at module scope | Stops the process, as a trap does |
| In `onExit` or `Drop` | Refused with `E0432`, since it gives control away. `#expect` stays allowed |
| In a program that `finch test` did not start | Stops the program, as `#expect` does today |

A trap, such as an index out of range or `!`, still stops the process without cleanup. So the runner gives each process a temporary folder of its own in `TMPDIR` and removes it. What a test leaves in a database after a trap stays.

**Reject** `#require` with a value that cannot fail:

```text
error: `#require` needs an optional, a `Result` or a `Bool`
  |     let bird = #require(birds[0])
  |                         ^^^^^^^^ this is a `Bird`
```

### What a failure shows

One rule: **the parts of the condition that were evaluated, if they have `Debug`.** Nothing is evaluated twice or in another order.

- For `&&` and `||`, the sides that ran.
- For a comparison, both sides, as today.
- For a call, its receiver and arguments. `reply.isOk` then shows the error.
- For each of these, the local variables that stand in it.

Noncopyable values such as a `Mutex` are left out. Two texts over 256 bytes are cut around their first difference, and not at the start as today. Values of several lines are compared by lines.

### The way to the test

No annotation, and no hidden argument. [The runtime already walks up the frames](../../crates/finch-rt/src/sched/traps.rs) to name the first caller outside of the library, from tables that the compiler writes. Test programs get such rows for every function of the program, and the runner prints them all. Ordinary programs do not change. This needs the proofs of that code again, because it reads more frames.

The frames of a child task end where it started. So a task of a test also notes its own calls when it starts a child, and the report goes on there. The notes stand in the list of values that a child inherits ([`origins.rs`](../../crates/finch-rt/src/scope/origins.rs)). Nobody reads the stack of another task, which would name the line where the parent waits and not the one where the child started. An ordinary program only looks at one flag.

### Running

- **A process for each case, as many at a time as there are cores.** `--jobs 1` runs one after the other. `--serial`, many cases in one process, goes. A case can then never see what another one left in a module, in the environment or in the working directory.
- **`@Test(alone: true)`** is for a case that measures real time. Such cases run after all others, one at a time. We know of about a dozen that need it, see below.
- **`@Test(sharing: "postgres")`** is for cases that share something outside of the program, such as a table with a fixed name. Cases with the same text never run at the same time, also not the rows of `arguments:` or the runs of `--repeat`. All others run beside them. It holds within one `finch test`. Together with `alone: true` it is an error.
- An empty Finch program takes about 33 million instructions on macOS, against 9 million for `/usr/bin/true`.
- Results appear in the order of the source. Only a failed case shows what it printed. The failures are repeated at the end.
- **A limit of 60 seconds for each case.** `@Test(limit: .minutes(5))` changes it. At the limit the case is cancelled, so that it can clean up, and it is stopped 5 seconds later.
- `--repeat 50` runs each selected case that often, for races.
- `finch test` takes several names. A name selects by a part of it, as today.

### The module `testing`

```finch,ignore
pub func fail(_ why: String) -> Never
pub func skip(_ why: String) -> Never
pub func afterwards(_ action: () -> Void)
pub func eventually(within: Duration = .seconds(10), _ holds: () -> Bool) -> Bool
pub func forAll(cases: Int = 1000, seed: UInt64 = 1, _ body: (Draw) -> Void)
pub class Answers<Asked: Send, Answer: Send> { ... }      // Send
```

It imports only `time`, `tasks` and `random`. Import circles are refused, also in tests, so the tests of these three and of `crypto`, which `random` imports, cannot use it. `#require` needs no import and serves them too. Outside of a test, `fail` stops the program with its message, and `skip` and `afterwards` do so too.

`sync.Gate` has `open()`, `wait()` and `wait(within:) -> Bool`. It stands in `sync`, because programs need it as well.

`forAll` changes the numbers that were drawn and not the values made from them, so every smaller case is one that the body could have got. Its cost is the number of tries. The seed is fixed, so a build does not fail by chance. `finch test --seed 7` tries others. [RFC 0044](0044-collections.md) gives each build one hash seed, so the order of a dictionary is the same when the same program runs again. A changed program can have another one, and the failure prints both seeds.

### Shared helpers

| Who shares | Where |
| --- | --- |
| Tests of a package in `src/` | A `pub` function in a `*_tests.finch` file, as today |
| Files in `tests/` | **New:** the folder `tests/support/`, with `import support` |
| Several packages | A package in `[dev-dependencies]`, as `wisp_testing` is |

Each file in `tests/` is a program of its own and cannot see the next one. That is why the function `port` exists eleven times in `finch-wisps`, always in `tests/`. [RFC 0034](0034-test-files.md#future-possibilities) left this open "until somebody needs it".

### In the library

`MockSqlDb`, `MockHttpTransport`, `MockProcessRunner` and `MockWatcher` each have their own way to queue an answer: `expectQuery`, `enqueue`, `pushResult`. They get `Answers` inside and its names outside. Two mistakes go with that:

- An unexpected statement returns `.err(.protocolError(...))` today. Code that handles errors swallows it, and the test passes for the wrong reason. It will end the test.
- `MockSqlDb` belongs to one task, so nothing parallel can be tested with it. It becomes `Send`.

### Design for the whole machine

Records, `Answers` and `Gate` can be used by many tasks. No test shares anything with another one in memory. Records are limited to 20, and output is kept only until a case has ended. `Answers` keeps all questions, so its memory grows with the calls of one test.

## Drawbacks

- **`#expect` changes its meaning.** After `#expect(list.count == 2)` a test now goes on to `list[1]` and may trap there. The first failure is shown, and the trap after it. About 13,000 checks exist, and nobody has looked at all of them.
- **Two forms to choose from.** The guide needs one sentence: use `#require` if the next line makes no sense without it.
- **A process for each case costs more in all** when cases are tiny.
- **Some tests fail when others run beside them.** 11 of 1,420 in `finch-wisps` did in our trial, on a busy machine. Somebody has to mark or repair them.
- **Tests that share a real database with fixed table names collide.** Those of `wisp_orm` do, and need a database each or `sharing:`. We had no server to try it.
- **Two operations of `testing` belong to the current test** and not to an argument: `afterwards` and `skip`. A parameter would have to go through every helper.

## Rationale and alternatives

**Do nothing.** Everything can be written, and 2,600 tests show it. The 23 tests that report `ok` without running are the best argument against it.

**A library only.** `must`, `eventually`, `Answers` and `forAll` can be written today, and we did. Four things need the compiler or the runner: showing values, stopping with cleanup, the way to the test, and skipping.

**`#expect` stops, but cleanly.** One form instead of two, and no program changes. But a test then shows one mistake for each run, and a loop over rows stops at the first. Go and Swift both chose to go on.

**`?` in tests.** It exists, and 12 of 819 tests use it. One error type for a whole test rarely fits, and an optional needs something else anyway.

**`#expect(x, "why")`.** With values, rows and the way to the test we found no case that still needs it. `print` works, and its output is shown on failure.

### A generated double: no

`trait JobLog: Mocked`, or `@Double`, could make a class with one `Answers` for each method. The compiler would have to decide the following.

| Question | What it would mean |
| --- | --- |
| Generic methods, such as `withRows<T, E>` | A field cannot hold a function for every `T`. Refused, so no double for `SqlExecutor`, `Driver` or any trait with a block |
| Associated types | Named by the user, for each double |
| Methods that differ only in labels | Fields need made-up names |
| `Send` | Every argument must be `Send`, or the double is not |
| Defaults of the trait | Keep them, or answer for them? Both are surprises |
| Waiting | Nothing to do. A Finch function does not say whether it waits |

**It would replace about 35 lines.** Of the 23 doubles in `finch-wisps`, 4 only note or ignore calls: `Quiet` twice, `Notes`, `Notebook`. The others do something: fail at the third attempt, forget a session, hang. By hand a method takes two lines with `Answers`. The compiler checks each against its trait, so the well-known trap of Python cannot happen.

The two traits with the most doubles in the library, `Driver` and `WireTransport`, have scripted servers and not mocks. That is the better habit, and Mockito says the same.

**One double would gain from something else.** `VanishingStore` passes 4 of its 7 methods on to a real store. Passing on what a type does not answer itself is useful outside of tests too, and would be an RFC of its own.

### Other things that we leave out

| Idea | Why not |
| --- | --- |
| `@Fixture`, `setUp`, `tearDown` | A function and `Drop` do it, and one can see where a value comes from |
| A fixture for a whole run | With a process for each case, only something outside can be shared, such as a server. An environment variable names it |
| Virtual time | `finch-wisps` sleeps 78 times in tests. Many wait for another task, which `Gate` does. Others go over sockets, where Go's version does not help either. For a date, `ManualClock` is enough |
| Tags, suites, slow tests | Nobody has one. Files and names select |
| Snapshot files | Nobody has one. A long expected text stands in the test, and its first difference is shown |
| Expecting a trap | Only tests of the compiler do this, in Rust. A process for each case makes it easy to add later |
| Known failures | No test is marked like that. `testing.skip` with a reason comes close |
| A free port | `127.0.0.1:0` does it without a race |
| Shuffled order | Cases do not share a process |

## Prior art

| System | What it does | What it teaches |
| --- | --- | --- |
| **Swift Testing** | Replaced [more than 40 assertion functions](https://github.com/swiftlang/swift-evolution/blob/main/visions/swift-testing.md) by `#expect`, which captures operands, and `#require`, which [throws to stop](https://github.com/swiftlang/swift-testing/blob/main/Sources/Testing/Testing.docc/MigratingFromXCTest.md). Parallel by default | The same two names, and we get the values. We stop by cancellation, so a helper needs no `try` |
| **Swift**, traps | [Exit tests](https://github.com/swiftlang/swift-evolution/blob/main/proposals/testing/0008-exit-tests.md) run a block in a process of its own | Easy for us later |
| **Go** | [No assertions](https://go.dev/doc/faq): "letting other tests run after one has failed" gives "a complete picture" | The reason why `#expect` goes on |
| **Go**, helpers | [`t.Helper()`](https://pkg.go.dev/testing) hides a helper from the reported line, and each helper has to call it | Show the whole way, and nobody has to remember anything |
| **Go**, cleanup | `t.Cleanup` runs "last added, first called", `t.TempDir` removes itself | `afterwards`, for what `Drop` cannot do |
| **Go**, mocks | None in the standard library. Google's tool was [given up in 2023](https://github.com/golang/mock) and lives on as a fork | A generator is a promise for many years |
| **Go**, time | [`synctest`](https://go.dev/blog/testing-time) moves a false clock when all tasks wait. I/O and mutexes do not count as waiting, and its first API was replaced | Useful with timers, not with sockets. Wait for a user |
| **Rust**, `mockall` | [One mock for each trait](https://docs.rs/mockall/latest/mockall/). For static methods "the expectations are global", and tests must lock | No state outside of the double |
| **Rust**, `nextest` | [A process for each test](https://nexte.st/docs/design/why-process-per-test/), as a default that nobody has to agree on first | The same, and the same price: nothing shared in memory |
| **Rust**, `insta`, `trybuild` | [Files with expected output](https://docs.rs/insta/latest/insta/), accepted with a command | Good for compilers. Our guide already has `compile_fail` |
| **Python**, `pytest` | [Fixtures by name of a parameter](https://docs.pytest.org/en/stable/how-to/fixtures.html), from `conftest.py` without an import, some for all tests at once | One cannot see where a value comes from. A function call shows it |
| **Python**, `mock` | After a change ["your tests can all pass even though your code is broken"](https://docs.python.org/3/library/unittest.mock.html), and misspelled checks passed. `autospec` repairs it and is not the default | A double must implement the real trait |
| **Elixir**, Mox | ["No ad-hoc mocks"](https://mox.hexdocs.pm/Mox.html), only for a declared behaviour. Its author calls a mock ["a noun, never a verb"](https://dashbit.co/blog/mocks-and-explicit-contracts) | A double is a type and is passed in |
| **Java**, Mockito | Its own page asks: ["If everything is mocked, are we really testing the production code?"](https://github.com/mockito/mockito/wiki/How-to-write-good-tests) | Give the library good real ones: `:memory:`, pipes, servers |
| **Kotlin**, MockK | Strict by default. [Clearing all mocks "is not thread-safe"](https://mockk.io/) | An unexpected call fails, and nothing is global |
| **Kotlin**, Kotest | [`eventually`](https://kotest.io/docs/assertions/eventually.html) instead of sleeps and loops | The same name |
| **Zig** | [`error.SkipZigTest`](https://ziglang.org/documentation/master/#Zig-Test) counts as skipped, without a reason | Ask for the reason |
| **Hypothesis** | ["You can shrink outputs by shrinking inputs"](https://hypothesis.works/articles/compositional-shrinking/), against QuickCheck, which shrinks by type | `forAll` does this. No trait for each type |
| **`proptest`** | [Saves seeds in files](https://proptest-rs.github.io/proptest/proptest/failure-persistence.html), which can lose their case when the test changes | No files. Write the small case as a test |

The same task, with a helper:

```go
func mustFind(t *testing.T, s *Store, id int) Bird {
    t.Helper()
    b, err := s.Find(id)
    if err != nil { t.Fatalf("find %d: %v", id, err) }
    return b
}
```

```python
@pytest.fixture
def bird(store):            # who made `store`? See conftest.py
    return store.find(1)
```

In Finch it is `#require(store.find(1))`, and no helper is left.

## Verification

- Each program under *Motivation*, with its new output, in debug and release.
- `#require` in: a child, a sibling that sleeps, `withLock`, an actor, `map`, a server's handler, a nested timeout. Cleanup runs once, and nothing hangs.
- **It stops the plan** if a failed `#require` can hang in a place that belongs to the test.
- A passing `#expect` evaluates the same things in the same order as today. The MIR interpreter compares both.
- The new frame walk under Miri and Kani, with a mutation that reads one frame too many.
- All tests of the library and of `finch-wisps`, before and after, with the same number of cases.
- Each change of `finch-wisps` in the table below is counted again afterwards.

## Plan

Ordered by how much it removes from real tests. Each step can land alone.

| Step | Work | What it removes |
| --- | --- | --- |
| 1 | *Done.* `#require`, `testing.fail`, and a boundary for each case. An automatic fix rewrites `else { #expect(false) ... }` | About 925 lines, four `must`, 356 unwraps without a reason, and lost cleanup |
| 2 | *Done.* `#expect` goes on and shows its parts. Better differences | The guessing at 5,700 checks |
| 3 | *Done.* `testing.skip`, `--deny-skips`, failures repeated at the end | 23 tests that lie |
| 4 | *Done.* A process for each case by default, its own `TMPDIR`, the limit, `--repeat` | Hanging runs and shared state. First mark the cases that need to be `alone` |
| 5 | *Done.* The way to the test, also from a child task | Repeated context in about 190 helpers |
| 6 | *Done.* `tests/support/` | Eleven copies of `port`, six of `onPostgres` |
| 7 | *Done.* `sync.Gate`, `testing.eventually`, `testing.afterwards`, `http.withServer` | 47 loops without an end, three versions of `eventually` |
| 8 | *Done.* `testing.Answers`, and the four doubles of the library on top of it | Three ways to queue an answer. About 40 counters |
| 9 | *Moved* to [RFC 0050](0050-generated-tests.md), which has a parameter `testing.Draw` in place of `forAll`. Ranges in `@Test(arguments:)`, then `testing.forAll` | Lists of seeds, five hand-written dice |

What steps 7 and 8 do differently from the text above:

- `afterwards` runs its action on another task, so the action can capture only what tasks can share. All children of the test have ended by then.
- `http.withServer` returns `Result<T, HttpError>`, whose error says why the server did not run. A second form, `http.withServer(handler, on: server) { ... }`, takes a server with other limits or a certificate.
- `Answers` also has `tryCall`, which returns nil if no answer is left. A double that chooses between several `Answers` needs it.
- `MockHttpTransport` and `MockSqlDb` have `always`, `by`, `inTurn`, `asked` and `left`. `MockProcessRunner` and `MockWatcher` ask one or two questions, so their `Answers` are public fields.

Steps 1 to 4 are most of the gain. Step 9 has the fewest users, and `forAll` can wait.

## Unresolved questions

- **160. Should a failed `#expect` go on, and `#require` stop the test with all its cleanup and give back the value?** **Answered** on 26 December 2026: yes.
- **161. Should each test run in a process of its own by default, as many at a time as there are cores, and `--serial` go?** **Answered** on 26 December 2026: yes. `--jobs 1` stays, and `@Test(alone: true)` marks a test that measures real time.
- **162. Should there be no generated double, and `testing.Answers` for the ones that are written by hand?** **Answered** on 26 December 2026: yes. Generating would replace about 35 lines of 21,494.
- **163. Should fixtures stay ordinary functions and values, without `@Fixture` or `setUp`, with `testing.afterwards` for cleanup that has to wait?** **Answered** on 26 December 2026: yes.
- **164. Should `testing.skip` report a skipped test with its reason, and `--deny-skips` refuse any?** **Answered** on 26 December 2026: yes.
- **165. Should files in `tests/` share helpers through the folder `tests/support/`?** **Answered** on 26 December 2026: yes.
- **166. Should a test have a limit of 60 seconds unless it names another one?** **Answered** on 26 December 2026: yes.
- **167. Should an unexpected call of the library's doubles end the test, and no longer return an error?** **Answered** on 26 December 2026: yes.
- **168. Should `testing.forAll` come with a fixed seed, as the last step?** **Answered** on 26 December 2026: yes. Leaving it out costs the least of all.
- **218. Should `@Test(sharing: "postgres")` keep only the cases with the same name apart, where `alone: true` keeps away every case?** **Answered** on 27 December 2026: yes. Cases that share a table fail at random side by side, and with `alone` they wait for all others too.

## Future possibilities

- Passing on the methods that a type does not implement itself, for wrappers of every kind.
- `@Test(traps: "...")`, once a library wants to test its own `precondition`.
- Virtual time, when tests of timers without sockets ask for it.
- A temporary database of PostgreSQL and MySQL from the driver itself, on top of `afterwards`.

## What was checked

**Run** with the installed compiler of 26 December 2026 on macOS arm64: the program under *Motivation*, with the folder that stays, the refused forms (`#require`, a range as arguments, a message in `#expect`), and prototypes in Finch of stopping by cancellation, also in release, `Answers` with a trait of three methods, `eventually`, `withServer`, a fixture with `Drop`, and `forAll`. The last one made a failing list of up to 20 numbers into two: `[221, 221]` for a sort that drops equal items. The smallest would be `[0, 0]`, since it changes one number at a time.

**A process for each case,** tried on macOS arm64 with 10 cores and `--jobs 8`, at `2bedb3fa`, while other work ran there (load 30 to 45):

| | Passed | Failed | Then one after the other |
| --- | --- | --- | --- |
| Library, 53 modules | 1,999 | 0 | Not repeated |
| `finch-wisps` at `8d765f0`, without database servers | 1,409 | 11 | The packages of all 11 were run again. These 11 passed, and another test failed |

Nine of the 11 send pictures over WebRTC in real time and count what arrives. One sends signals to itself. One counts sign-ins against the real clock, and `ManualClock` repairs it. With `--jobs 4`, one of the nine failed in each of two runs. The test that failed one after the other, `eachEndHasItsCode`, had passed before, so load alone can do this too.

**Found on the way,** two mistakes of the compiler, both also without tests:

- `func each(_ f: ((Int) -> Int) & Send) -> [Int] { [1, 2, 3].parMapOrdered(f) }` fails with "invalid MIR". With `{ n in f(n) }` it works.
- `class Calls<T: Send> { let all: Mutex<[T]> = Mutex([]) }` is refused with `E0370`, although `T` is `Send`. `Answers` needs it, or an `init`.

**Counted** by scripts that read text. "Lines removed" is an estimate from these counts and not from a rewritten program.

**Read only:** the runner, the lowering of `#expect`, the frame walk, and the linked pages. Apple's page on `#require` did not load, so we read its source file.

**Not tried:** any change to the compiler or the runner, the walk through all frames on x64 and across stack segments, Linux, and how many tests of today go wrong when `#expect` goes on.

## References

- [Testing in the guide](../../guide/src/testing-formatting-and-editors.md)
- [RFC 0018 on test imports](0018-test-only-imports.md), [RFC 0034 on test files](0034-test-files.md), [RFC 0044 on collections](0044-collections.md), [RFC 0045 on traits](0045-smaller-traits.md)
- The linked pages under *Prior art*
