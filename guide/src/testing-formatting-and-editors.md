# Testing, Formatting, and Editor Setup

Finch ships with built-in testing (`@Test` and `#expect`), a Markdown documentation test runner (`finch doctest`), an official lossless formatter (`finch fmt`), a Language Server Protocol server (`finch-lsp`), and first-class editor support for **Visual Studio Code**, **RustRover**, **IntelliJ IDEA**, **Vim**, and **Neovim**.

## Writing tests with `@Test` and `#expect`

Mark a test function with `@Test` and use `#expect(...)` to check a condition. A test without arguments takes no parameters.

```finch
// ports.finch
func clampPort(_ port: Int) -> Int {
    if port < 1 { return 1 }
    if port > 65535 { return 65535 }
    return port
}

@Test
func clampsOutOfRangePorts() {
    #expect(clampPort(0) == 1)
    #expect(clampPort(443) == 443)
    #expect(clampPort(99999) == 65535)
}
```

### A step that has to work

Use `#require` for a value that the rest of the test needs. It takes an
optional or a `Result` and gives back what is inside.

```finch
import http

struct Bird: Encode, Decode, Debug { let name: String }

@Test
func readsABird() {
    let reply = http.Response.ok("{\"name\":\"Robin\"}")
    let bird = #require(reply.json<Bird>())
    #expect(bird.name == "Robin")
}
```

On `nil` or `.err` the test ends at this line and fails. The message shows
what was found:

```text
  birds_tests.finch:8: #require(reply.json<Bird>())
    error was JsonError.missingField("name")
```

`#require` also takes a condition, as in `#require(birds.count == 2)`. Use it
before you read `birds[1]`. It gives back nothing then.

The test ends like a cancelled task. Every `onExit` and `Drop` on the way
runs, so temporary folders disappear. The children of the test end too. That
holds in a child task, a `map`, a `withLock`, an actor and the handler of a
server that the test started. No later code of the test runs, even inside a
`tasks.withTimeout` or a `withScope` of its own.

A helper can end the test with a reason. `testing.fail` returns `Never`:

```finch
import strings
import testing

func cents(_ price: String) -> Int {
    guard price.hasPrefix("$") else { testing.fail(f"no dollars in '{price}'") }
    return #require(Int.parse(price.dropFirst())) * 100
}

@Test
func readsAPrice() {
    #expect(cents("$12") == 1200)
}
```

Two places cannot end a test:

* The `==` or `hash` of a dictionary key. The program of the test stops there
  with the message, so the test still fails, but nothing is cleaned up.
* An `onExit` block or a `drop`. **Reject** `#require` there with `E0432` and
  use `#expect`:

```finch,compile_fail
@Test
func countsBirds() {
    let count: Int? = .some(3)
    scoped { print("counting") } onExit: { #require(count == .some(3)) }
}
```

**Reject** any other type with `E0380`. Only an optional, a `Result` and a
`Bool` can fail.

```finch,compile_fail
@Test
func countsBirds() { #require(3) }
```

Outside of a test `#require`, `testing.fail` and `testing.skip` stop the program with
their message. An older test may unwrap with a guard that only fails:

```text
-    guard let row = rows.first() else {
-        #expect(false)
-        return
-    }
+    let row = #require(rows.first())
```

An older test may also have a `match` with an arm that only fails:

```text
-    match rows.first() {
-        case let .some(row) => #expect(row.name == "Wren")
-        case nil => #expect(false)
-    }
+    let row = #require(rows.first())
+    #expect(row.name == "Wren")
```

`finch lint` reports both as `L0032`, and `finch lint --fix` makes these changes. It
only reports a `match` if `row` would then hide another name that the code after it
uses, or if that code would run while a file or an object of the arm is still open.

### Skip a test that cannot run here

Some tests need a server or a tool that is not on every machine. Say so with
`testing.skip`. It ends the test like `testing.fail`, but not as a failure.

```finch
import process
import strings
import testing

func databasePort() -> Int {
    guard let text = process.envVar("BIRDS_PORT") else {
        testing.skip("set BIRDS_PORT")
    }
    return #require(Int.parse(text))
}

@Test
func storesABird() {
    let port = databasePort()
    #expect(port > 0)
}
```

The runner prints the reason and counts the test on its own:

```text
test storesABird ... skipped: set BIRDS_PORT
test result: ok. 812 passed; 0 failed; 1 skipped
```

Where everything must run, such as in CI, add `--deny-skips`. Then a skipped
test makes the run fail. A check that failed before the skip, or in the
cleanup after it, still fails the test.

### Wait for another task

A test of tasks often has to wait until one of them has got somewhere. Give it a
[`sync.Gate`](stdlib/sync.md#gate), and let the task open it:

```finch
import sync
import time

@Test
func theNestIsBuiltFirst() {
    let nestIsReady = sync.Gate()
    withScope { scope in
        scope.spawn { nestIsReady.open() }
        #require(nestIsReady.wait(within: time.Duration.seconds(10)))
    }
}
```

The gate wakes the test, so there is no fixed time to choose. If nobody opens it,
the test ends at this line. `nestIsReady.wait()` has no limit of its own.

Sometimes nothing can tell you, for example when another program writes a file.
Then ask again and again with `testing.eventually`:

```finch
import fs
import tempfile
import testing

@Test
func theReportIsWritten() {
    let folder = #require(tempfile.TempDir.create())
    let report = folder.path() + "/report.txt"
    withScope { scope in
        scope.spawn { #require(fs.writeString(report, "3 finches")) }
        #require(testing.eventually { fs.exists(report) })
    }
}
```

It returns `true` as soon as the block does, and `false` after 10 seconds.
`testing.eventually(within: time.Duration.minutes(1)) { ... }` waits longer. A
question that is still running at the limit is cancelled. The test sleeps between
two questions, at first for a millisecond and later for 16. Do not write a loop with
`while` for this, because it never ends when something is broken.

### Clean up after a test

A value that cleans up in its `Drop`, such as a `tempfile.TempDir`, needs nothing.
It disappears when the test ends, however it ends. A helper can return such a value,
or a class that holds several of them.

A `Drop` must not wait. For cleanup that has to, such as `DROP DATABASE` on a server,
use `testing.afterwards`:

```finch
import sqlite
import testing

func birdsTable(_ db: sqlite.SqliteDb) {
    testing.afterwards { #expect(db.execute("DROP TABLE birds", params: []).isOk) }
    #require(db.execute("CREATE TABLE birds (name TEXT)", params: []))
}

@Test
func startsWithoutBirds() {
    let db = #require(sqlite.inMemory())
    birdsTable(db)
    let birds = #require(db.query("SELECT name FROM birds", params: []))
    #expect(birds.rows.isEmpty)
}
```

The action runs when the test and all its tasks have ended: after a pass, a failure, a
skip and a cancellation. With several actions the last one runs first, so what was
made last goes first. Ask for the cleanup before you make the thing. Then it also
runs if the test is cancelled halfway.

A failed check in an action fails the test and is shown after the failures of the
test itself. `#require` ends only this action, and the others still run. A trap, such
as an index out of range, stops the process, and no action runs then.

The [limit of the test](#a-process-for-each-test) covers its actions too. One that hangs
is cancelled at the limit, and the others still run.

The action runs on another task. **Reject** a capture that tasks cannot share with
`E0423`, as for `scope.spawn`. Outside of a test the call stops the program.

### Stand in for something else

Code that takes a trait or a closure can get another one in a test. Write the type yourself,
and let `testing.Answers` remember the calls and answer them:

```finch
import testing

struct Order { let item: String; let price: Int }

trait Mailer {
    func send(_ text: String) -> Result<Int, String>
}

func confirm<M: Mailer>(_ order: Order, _ mailer: M) -> Bool {
    // Once more after an error.
    mailer.send(f"Sold: {order.item}").isOk || mailer.send(f"Sold: {order.item}").isOk
}

class FakeMailer {
    let sent: testing.Answers<String, Result<Int, String>> = testing.Answers.inTurn([.err("busy"), .ok(1)])
}

impl Mailer for FakeMailer {
    func send(_ text: String) -> Result<Int, String> { self.sent.call(text) }
}

@Test
func asksAgainWhenTheServerIsBusy() {
    let mailer = FakeMailer()
    #expect(confirm(Order(item: "Wren", price: 250), mailer))
    #expect(mailer.sent.asked() == ["Sold: Wren", "Sold: Wren"] && mailer.sent.left() == 0)
}
```

There are three kinds:

| | Answers |
| --- | --- |
| `testing.Answers.always(.ok(1))` | The same each time |
| `testing.Answers.by { text in .ok(text.count) }` | Worked out from the question |
| `testing.Answers.inTurn([.err("busy"), .ok(1)])` | One after the other |

`asked()` gives the questions in order, and `left()` how many answers of `inTurn` nobody
used. One call too many **ends the test**, also if the code under test handles every error.
A second order at the end of this test would show:

```text
  mail_tests.finch:19: call 3, and only 2 answers were given
    called at mail_tests.finch:11 in confirm
    called at mail_tests.finch:27 in asksAgainWhenTheServerIsBusy
```

Several tasks can call the same `Answers`. A method with several parameters asks with a
tuple, `self.sent.call((to, text))`. In the place of a closure write
`{ text in answers.call(text) }`.

The doubles of the library use the same names, so an unexpected request, statement, command
or poll ends the test too:

```finch
import http
import sql

@Test
func triesTheStockAgain() {
    let shop = http.MockHttpTransport.create()
    shop.inTurn(.get, "/stock", [.fail(.timeout), .respond(http.Response.ok("4"))])
    let client = http.clientWithTransport(shop)
    #expect(client.get("https://shop.example/stock").isErr)
    #expect(#require(client.get("https://shop.example/stock")).text() == .ok("4"))
    #expect(shop.asked().count == 2 && shop.left() == 0)
}

@Test
func marksABirdAsSold() {
    let db = sql.MockSqlDb.create()
    db.always("UPDATE birds", .exec(rowsAffected: 1, lastInsertId: nil))
    #expect(#require(db.execute("UPDATE birds SET sold = 1 WHERE id = $1", params: [.int(7)])).rowsAffected == 1)
    #expect(db.asked()[0].params == [.int(7)])
}
```

`process.MockProcessRunner` and `watch.MockWatcher` take their `Answers` when you create
them. A real thing is often as short as a double and proves more: `sqlite` with `":memory:"`,
`http.withServer`, or a pair of pipes from `io.MemoryDuplexTransport.pair()`.

### Returning an error from a test

A test returns nothing or `Result<Void, E>`. With a `Result`, use `?` for
the steps that have to work before the check.

```finch
import strings

@Test
func readsAPort() -> Result<Void, strings.ParseIntError> {
    let port = Int.parse("8080")?
    #expect(port == 8080)
    return .ok(())
}
```

A test that returns `.err` fails, and the other tests still run. The message has the name of the test, the line of its
declaration and the error. With `Int.parse("http")?` it includes

```text
test readsAPort returned an error
  error was ParseIntError.invalidDigit("h")
```

The error is shown with `Debug`, or else with `Display`. An error with
neither fails the test without the second line. Tests with
[arguments](#running-tests-with-different-arguments) can return a `Result`
too. The message then has the name and the line of the row.

**Reject** any other return type, because nothing would read the value.
The error is at the return type.

```finch,compile_fail
@Test
func portIsOpen() -> Bool { true }
```

### What a failed check shows

A failed `#expect` is noted and the test goes on, so one run shows everything
that is wrong. After 20 failed checks the test ends, because a check in a loop
would never stop reporting. Use [`#require`](#a-step-that-has-to-work) where
nothing after a failure makes sense.

```finch,ignore
@Test
func describesTheWren() {
    let wren = Bird(name: "Robin", weight: 14, isWild: true)
    let reply = load(3)
    #expect(wren.name == "Wren")
    #expect(wren.isWild && wren.weight < 12)
    #expect(reply.isOk)
}
```

```text
  birds_tests.finch:12: #expect(wren.name == "Wren")
    wren.name was "Robin"
    expected "Wren"
  birds_tests.finch:13: #expect(wren.isWild && wren.weight < 12)
    wren.isWild was true
    wren.weight was 14
    expected < 12
  birds_tests.finch:14: #expect(reply.isOk)
    reply was err(LoadError.notFound("3"))
```

You see the parts of the condition that ran and have
[`Debug`](stdlib/prelude.md#debug):

* both sides of a comparison
* the receiver and the arguments of a call
* the sides of `&&` and `||` that ran, and which of them were true
* the local variables in the condition

So write `#expect(birds.contains("Wren"))` as it is. The message has `birds`.
Nothing runs twice or in another order for this, and a check that holds never
calls `debugDescription()`. A noncopyable value such as a `Mutex` is left out,
and so is the variable of a `move`.

A value takes up at most 256 UTF-8 bytes. If two longer ones should be equal,
both are cut around their first difference. Two texts of several lines show
the lines that differ:

```text
  page_tests.finch:9: #expect(page == wanted)
    page differs from line 2 on, - expected, + found
      <ul>
    - <li>Wren</li>
    + <li>Robin</li>
      </ul>
```

### Find the failures of a long run

Both commands repeat every failure at the end, below the output of the other
tests. A test that stopped its process shows the trap, or else the signal:

```text
failures:

test describesTheWren, unittests src/lib.finch (birds)
  birds_tests.finch:12: #expect(wren.name == "Wren")
    wren.name was "Robin"
    expected "Wren"

test readsTheLastBird, unittests src/lib.finch (birds)
  finch runtime trap: array index 2 out of bounds for length 2 at birds_tests.finch:20:15
  signal: 6 (SIGABRT)
```

### Updates in place

An array, dictionary or set with one owner [changes in place](strings-and-collections.md).
With a second owner its items are copied first. The result is the same, so a
test for the result cannot tell. `testing.expectInPlace` can:

```finch
@Test import testing

struct Deck { let cards: [Int]; let dealt: Int = 0 }
impl Deck {
    func dealing() -> Deck {
        self.copy(cards: self.cards.removingLast(), dealt: self.dealt + 1)
    }
}

@Test
func dealingDoesNotCopy() {
    testing.expectInPlace {
        var deck = Deck(cards: [3, 1, 2])
        deck = deck.dealing()
        #expect(deck.cards == [3, 1])
    }
}
```

If the block copies, the test ends as with `testing.fail`, and the message has
the number of items and the line:

```text
deck_tests.finch:12: 2 items were copied, because the old collection has another owner
```

Growing an array, building a new one and copying text do not count. Start no
tasks in the block, since the count belongs to one task. Declare the variable inside the block. A
variable from outside belongs to the block and its function together, and an
update of it can copy.

### The way to a failed check

A failure in a helper names the check in the helper. The lines below it say how
the test got there:

```finch,ignore
func checkBird(_ bird: Bird) { #expect(bird.name == "Wren") }

@Test
func findsTheWren() { checkBird(find("wren")) }
```

```text
test findsTheWren
  birds_tests.finch:1: #expect(bird.name == "Wren")
    bird.name was "Robin"
    expected "Wren"
    called at birds_tests.finch:4 in findsTheWren
```

This needs no annotation, and it works for `#require` and `testing.fail` too. A
closure has the name of the function that it stands in. The way leaves out the
standard library. Equal lines appear once, and a long way shows its two ends.

The way of a check in a child task goes on where the task started, and further up
from there. Here the request of a client has no answer:

```finch,ignore
import http

@Test
func asksForTheWren() {
    let mock = http.MockHttpTransport.create()
    mock.always(.get, "/wren", .respond(http.Response.statusOnly(200)))
    let client = http.clientWithBaseUrl("https://birds.example", transport: mock)
    withScope { scope in
        scope.spawn { sendsOnce(client, "/wren") }
        scope.spawn { sendsOnce(client, "/robin") }
    }
}

func sendsOnce<T: http.HttpTransport>(_ client: http.Client<T>, _ path: String) {
    _ = client.send(http.Request.get(path))
}
```

```text
test asksForTheWren
  birds_tests.finch:15: MockHttpTransport has no answer for GET https://birds.example/robin
    called at birds_tests.finch:10 in asksForTheWren
    started at birds_tests.finch:10 in asksForTheWren
    called at birds_tests.finch:8 in asksForTheWren
```

This is the same for `scope.spawn`, `par let`, `parMap` and `tasks.parRace`, on any
worker, and also when the parent has gone on. Only a test notes where its tasks
start. An ordinary program does no work for it.

Two parts of a way can be missing. If the standard library calls a closure from
its native part, as a `map` of a stream does, the way has no line for the loop
that reads the stream. A chain of more than 1,024 calls ends with
`and more calls`.

### Running tests with different arguments

Put the rows in `@Test(arguments: [...])`. Write one expression per
case for a single parameter and a tuple in declaration order for
multiple parameters. Each row is type-checked at its source location.

```finch
@Test import http

@Test(arguments: [(199, false), (200, true), (299, true), (300, false)])
func successStatus(_ status: Int, _ expected: Bool) {
    #expect(http.Response.statusOnly(status).isSuccess() == expected)
}
```

A range such as `@Test(arguments: 1...24)` gives one case for each number, up to
1,000 of them.

The runner lists four cases with zero-based indices. Run only the
third case with `finch test 'successStatus[2]'`. In a standalone file,
use `finchc test status.finch --filter 'successStatus[2]'`.

**Reject** a row with the wrong argument type. The second value of
the last row must be a `Bool`.

```finch,compile_fail
@Test(arguments: [(200, true), (300, 0)])
func checkStatus(_ status: Int, _ expected: Bool) {
    #expect((status < 300) == expected)
}
```

### Let Finch choose the values

You think of a few cases. Finch can try a thousand others. Take a `testing.Draw` and
ask it for values, then check something that holds for all of them:

```finch
@Test import json
@Test import testing

@Test
func namesComeBackFromJson(_ draw: testing.Draw) {
    let names = draw.list(upTo: 4) { draw.text(upTo: 9) }
    let back: Result<[String], JsonError> = json.decode(#require(json.encode(names)))
    #expect(back == .ok(names))
}
```

This test runs 1,000 times, each time with other names. If one of them fails, Finch
looks for the smallest values with which the test still fails, and shows only those.
Take a link between two pages that is wrong for some paths:

```text
test linksLeadThere ... FAILED at try 45 of 1000, made smaller in 21 tries
  links_tests.finch:9: #expect(... .path == uri.normalizePath(to))
    ... .path was "//"
    expected "/"
  drawn:
    links_tests.finch:6: "//.."
    links_tests.finch:7: "/"
```

Copy these values into an ordinary test if the case has to stay for years. To search for
longer than a build may take, use [`finch fuzz`](fuzzing.md).

| Ask for | You get |
| --- | --- |
| `draw.int(in: 1...6)` | A number. The ends, zero and small numbers come more often |
| `draw.bool()` | `true` or `false` |
| `draw.float(in: 0.0...1.0)`, `draw.anyFloat()` | A `Float64`. The second one also gives NaN and infinities |
| `draw.text(upTo: 9)` | Any text of up to nine Unicode scalars, with emoji and line breaks |
| `draw.text(upTo: 9, of: ["a", "/", ".."])` | Up to nine of these pieces in a row |
| `draw.bytes(upTo: 64)` | Bytes for a decoder |
| `draw.pick(["wren", "robin"])` | One of these. The first one counts as the simplest |
| `draw.list(upTo: 4) { ... }` | An array. The block makes each item |
| `draw.steps(upTo: 60)` | The rounds of a loop |

Write a function for your own types. It can keep any rule, since Finch makes the drawn
numbers smaller and calls the function again. Here `last` never comes before `first`:

```finch
import testing

struct Stay: Debug { let first: Int; let last: Int }

func someStay(_ draw: testing.Draw) -> Stay {
    let first = draw.int(in: 1...365)
    return Stay(first: first, last: first + draw.int(in: 0...30))
}
```

Such a function belongs in a [test file](#test-files), as other helpers of tests do.

For something that changes in many steps, do the same to a simple model and compare:

```finch
@Test import collections
@Test import testing

@Test
func aDequeIsLikeAnArray(_ draw: testing.Draw) {
    var birds = collections.Deque<Int>()
    var model: [Int] = []
    for _ in draw.steps(upTo: 60) {
        match draw.int(in: 0...1) {
            case 0 => {
                let bird = draw.int(in: 0...50)
                birds = birds.prepending(bird)
                model = model.inserting(bird, at: 0)
            }
            case _ => {
                birds = birds.removingFirst()
                model = model.removingFirst()
            }
        }
        #require(birds.toArray() == model)
    }
}
```

If this fails, Finch leaves out each round that does not matter. A system with
several members and a state that it loads again has [a section below](#check-a-system-in-many-steps).

- **The values are the same every time**, so a build never fails by chance. `finch test
  --seed 7` gives others, and `--tries 100000` makes more tries. No file is written: the
  same command shows the same failure.
- A trap and a try that hangs are made smaller too. The time limit holds for all tries
  together. A single try hangs if it takes more than a sixth of that. For a slow test,
  such as one with a database, ask for fewer: `@Test(tries: 20)`.
- `@Test(memory: .mib(64))` [limits the memory](#a-process-for-each-test) of each try alone.
  What an earlier try took and freed does not count. A try above it is made smaller like
  any other failure.
- `testing.skip` after a draw leaves out this try and makes another one. If more than nine of ten are
  left out, the test fails, because it checks less than it seems to. Before the first draw
  it skips the test.
- Each try has its own `testing.afterwards`. Several tries share a process and its
  `TMPDIR`, so remove what one leaves behind. If a try fails only after others, the report
  says so.
- Several groups of tries run at the same time, each in a process of its own. If they would
  meet at something outside of the program, such as one table, add `sharing:`. Then the
  tries come one after the other, and the [name is taken](#a-process-for-each-test) until
  the smallest failure is found.
- A `Draw` stays on the task of the test. Draw first, then start tasks with the values.

**Reject** a test that takes something else too.

```finch,compile_fail
@Test import testing

@Test
func sorts(_ draw: testing.Draw, _ size: Int) {
    #expect(draw.int(in: 0...size) <= size)
}
```

The compiler answers with `E0237`, at `size`: draw that number as well, or give the test
its rows with `@Test(arguments: [...])` and no `Draw`.

### Check a system in many steps

A cluster, a cache or a store with a log goes wrong after some order of steps that nobody
thought of. Let Finch draw the steps. Here three stations count birds. Each one keeps the
highest count in memory and in a log, hears from the others, and can stop and start again:

```finch
import testing

struct Sighting: Equatable, Debug { let bird: String; let count: Int }

// Keeps the highest count of each bird, in memory and in a log.
class Station {
    var isRunning: Bool = true
    var highest: [String: Int] = [:]
    var log: [Sighting] = []
}

impl Station {
    func note(_ new: Sighting) {
        if new.count <= self.highest[new.bird] ?? 0 { return }
        self.highest[new.bird] = new.count
        self.log = self.log.appending(new)
    }

    func hear(from other: Station) {
        for (bird, count) in other.highest { self.note(Sighting(bird: bird, count: count)) }
    }

    func stop() { self.isRunning = false; self.highest = [:] }

    func start() { self.isRunning = true; self.highest = loaded(self.log) }
}

func loaded(_ log: [Sighting]) -> [String: Int] {
    var highest: [String: Int] = [:]
    for old in log { highest[old.bird] = old.count.max(highest[old.bird] ?? 0) }
    return highest
}

enum Step: Debug {
    case note(Int, Sighting)
    case hear(Int, from: Int)
    case stop(Int)
    case start(Int)
}

func someStep(_ draw: testing.Draw) -> Step {
    let station = draw.int(in: 0...2)
    return match draw.int(in: 0...3) {
        case 0 => .note(station, Sighting(bird: draw.pick(["wren", "robin"]), count: draw.int(in: 1...9)))
        case 1 => .hear(station, from: draw.int(in: 0...2))
        case 2 => .stop(station)
        case _ => .start(station)
    }
}

@Test
func stationsAgree(_ draw: testing.Draw) {
    let stations = [Station(), Station(), Station()]
    var model: [String: Int] = [:]
    for _ in draw.steps(upTo: 40) {
        match someStep(draw) {
            case let .note(at, new) => {
                if !stations[at].isRunning { continue }
                stations[at].note(new)
                model[new.bird] = new.count.max(model[new.bird] ?? 0)
            }
            case let .hear(at, other) => {
                if at == other || !stations[at].isRunning || !stations[other].isRunning { continue }
                stations[at].hear(from: stations[other])
            }
            case let .stop(at) => stations[at].stop()
            case let .start(at) => stations[at].start()
        }
        for station in stations {
            if station.isRunning { #require(station.highest == loaded(station.log)) }
        }
    }

    for station in stations { station.start() }
    for station in stations {
        for other in stations { station.hear(from: other) }
        #expect(station.highest == model)
    }
}
```

The test asks two questions:

- **After each step: is what is in memory the same as what a fresh start would load?** You
  need no model for this, and it notices most mistakes in code that keeps something twice.
  With real files, open a second store on the same folder and compare the two.
- **At the end, when all have heard from all: do they agree with a simple model?** In the
  middle they may differ, so there it would be wrong to ask.

Let `hear` forget the log, with `self.highest[bird] = ...` in place of `self.note(...)`.
Finch then finds a failure and leaves out every step that it does not need:

```text
test stationsAgree ... FAILED at try 2 of 1000, made smaller in 51 tries
  stations_tests.finch:70: #require(station.highest == loaded(station.log))
    station.highest was ["wren": 1]
    expected []
  drawn:
    stations_tests.finch:56: Step.note(1, Sighting(bird: "wren", count: 1))
    stations_tests.finch:56: Step.hear(0, 1)
```

**A step has to mean the same when an earlier one is gone.** Finch leaves out a step and runs
the test again with the numbers of the others. So:

- **Draw the target from all members, and do nothing if it cannot take the step**, as with
  `continue` above. Do not write `draw.pick(running)`. Without an earlier `stop`, the same number is
  another station there, and the failure can go away. In this test, such a version kept a
  `stop` in its report that had nothing to do with the fault.
- **Draw everything for a step before you look at the state.** `someStep` gets only the `Draw`.
- Name a thing that a step made by a small number too, such as "the third order", and skip the
  step if there are not so many yet.
- Take all chance from the `Draw`, also the seed of a generator that you have already. A
  test that fails only sometimes cannot be made smaller. Hold the time as a number that a
  step moves on, and do not sleep.

**The 60 seconds are for all tries together**, and one try hangs after a sixth of them. A
simulation is often slower than a parser, so say how many tries belong to the limit:
`@Test(tries: 200, limit: .minutes(2))`. With more tries on the command line the limit grows
in proportion: `--tries 20000` gives this test 200 minutes. Have few tries in each
build and many at night. Keep the choice of names small, as with the two birds here, so
that the steps meet at the same thing.

### Unit tests vs. integration tests

Finch supports two test locations automatically:

1. **Unit tests (`src/**/*.finch`):** Place `@Test` functions right alongside your module code to test both `pub` and module-private helpers.
2. **Integration tests (`tests/*.finch`):** Place standalone `.finch` test files under `tests/` to exercise your package strictly through its `pub` library API (linking any `[dev-dependencies]` declared in `finch.toml`).

In the [`metrics` package](modules-and-workspaces.md#directory-as-module-and-pub-visibility),
create `tests/metrics_api.finch`. This test exercises the same public
function as the executable. It can check how the library handles a
negative reading without calling its private helper.

```finch,ignore
// tests/metrics_api.finch
import metrics

@Test
func clampsNegativeSamples() {
    let normal = metrics.makeSample(name: "latency", value: 42)
    let negative = metrics.makeSample(name: "latency", value: -5)
    #expect(normal.value == 42)
    #expect(negative.value == 0)
    #expect(negative.name == "latency")
}
```

Run `finch test --test metrics_api` from the package root. The package
tool builds the library and makes `import metrics` available to the test.

### Helpers for several integration tests

Each file directly in `tests/` is a program of its own and cannot see the next
one. Put what they share into the folder `tests/support/`. It is the module
`support` in all of them:

```text
tests/
  metrics_api.finch       import support
  metrics_cli.finch       import support, import support.readings
  support/
    checks.finch          pub func checkClamped(_ value: Int)
    readings/
      samples.finch       a folder below it is a module of its own
```

```finch,ignore
// tests/support/checks.finch
import metrics

pub func checkClamped(_ value: Int) {
    #expect(metrics.makeSample(name: "latency", value: value).value >= 0)
}
```

The helpers use the `pub` functions of the package and its
`[dev-dependencies]`, as the tests do. Only what is `pub` is visible in the
tests. `src/` cannot import the folder, and a build does not read it. Several
packages share helpers through a package in `[dev-dependencies]`.

**Reject** a `@Test` in `tests/support/` (`E0239`), since every file in `tests/` would run
it again. Move it to a file directly in `tests/`. A dependency with the name
`support` is refused too as long as the folder exists.

### Test files

Put a few short tests beside the code that they check. For more, make a file
whose name ends in `_tests.finch`:

```text
src/pages.finch
src/pages_tests.finch
```

Everything in the second file is for tests: imports, helper functions and
types. `finch build`, `finch check`, `finch run` and the consumers of the
package leave it out, and an edit there does not compile the program again.

```finch
import json

struct Visit: Encode, Decode, Equatable, Debug { let page: String }

func sample() -> Visit { Visit(page: "home") }

@Test
func visitsSurviveJson() -> Result<Void, JsonError> {
    let text = json.encode(sample())?
    let back: Visit = json.decode(text)?
    #expect(back == sample())
    return .ok(())
}
```

A test file can use what is private in its module, and the packages in
[`[dev-dependencies]`](modules-and-workspaces.md#local-dependencies-and-dev-dependencies).
It can also add an `impl` for tests to a type of the module, but not an `init`
or `Drop`, because these would change the type for ordinary code too (`E0208`).
Mark a helper `pub` to use it in the tests of other modules of the package.

**Reject** a call of `sample()` in `pages.finch`. Ordinary code cannot use what
stands in a test file, also not during `finch test`:

```text
error[E0207]: `sample` exists only for tests
 --> src/pages.finch:1:28
  |
1 | pub func first() -> Int { sample() + 1 }
  |                           ^^^^^^^^ used by ordinary code
  |
  = note: it is declared in `pages_tests.finch`, and files with this ending belong to the tests
  = help: move it to a file without `_tests` in its name
```

Only the ending `_tests.finch` counts. A file in `tests/` is a program of its
own, whatever its name is.

### Test-only imports

In a file with ordinary code, use `@Test import` when only the `@Test`
functions need a module. All `@Test` functions and test files in the same
directory can use that import. An `import` in a test file is for tests in any
case and needs no `@Test`. Tests also see the ordinary imports, so a test
import cannot bring in [a second module of the same last
name](modules-and-workspaces.md#importing-modules) (`E0283`).

For example, the following test encodes a duration as JSON and checks that
decoding it gives back the same duration.

```finch
import time
@Test import json

@Test
func durationRoundTrip() {
    let original = Duration.milliseconds(4500)
    let text = #require(json.encode(original))
    #expect(text == "{\"millis\":4500}")
    let decoded: Result<Duration, JsonError> = json.decode(text)
    #expect(decoded == .ok(original))
}
```

`finch test` runs the test. Production builds and consumers of this module
omit its test functions and their imports. An application that imports
`time` alone can use `Duration` without loading JSON for this round trip.

**Reject.** The helper below stands in an ordinary file. Even when only
a test calls it, the compiler reports `E0214` at `json.encode` and points
to the test-only import.

```finch,compile_fail
@Test import json

func helper() -> Bool {
    json.encode(2).isOk
}

@Test
func encodes() {
    #expect(helper())
}
```

Keep the operation inside a test or move the helper into a test file. If
ordinary code needs JSON, write `import json` once. Tests share
that import. For a test helper package, also declare it in
[`[dev-dependencies]`](modules-and-workspaces.md#local-dependencies-and-dev-dependencies).

### Running and filtering tests

Use `finch test` from your package or workspace directory:

```sh
# Run all unit and integration tests in the current package
finch test

# Run tests across every member of a workspace
finch test --workspace

# Run the tests whose name contains one of these
finch test clampsNegative keepsTheLast

# Run only library unit tests or one named integration test suite
finch test --lib
finch test --test metrics_api
```

A name selects which tests run. `finch test` still compiles every test of
the package before it starts the first one, so a type error in another
test is reported even when its name does not match. `--lib` and
`--test` limit both steps to the targets that they name.

**Only what changed is compiled.** The library, each program and each file in
`tests/` is a test program of its own. `finch test` says which of them it compiles:

```text
   Compiling metrics (tests/metrics_api.finch)
```

It keeps the finished program in `target/`. The next run starts it again if nothing that went
into it changed: its sources, those of its dependencies, `tests/support/`, `finch.toml`, the
runtime, the Rust libraries, the files of `[files]` and the profile. The tests themselves always
run. Their warnings are shown again too. `-v` also names the programs that are `Fresh`.

- An edit in `tests/metrics_api.finch` compiles that file, and an edit in `src/` all programs
  of the package. A `*_tests.finch` file in `src/` belongs only to the program of its module.
- A run with a name compiles nothing if the program with all tests is up to date. It starts
  only the tests that you name. After an edit it compiles a smaller program for them, which
  is fast. The next run without a name then compiles the one with all tests.
- Up to four programs are compiled at a time. `--jobs 1` compiles and runs one after the
  other. What is printed is the same.

For a standalone file that only needs the standard library, run the
compiler directly. Save the first example in this chapter as `ports.finch`.

```sh
finchc test ports.finch
```

In a multi-package workspace, each package's `@Test` functions run strictly inside their owning package (upstream library tests are never duplicated when testing downstream binaries).

To find code that no test runs, use [`finch test --coverage`](coverage.md). To
find what your tests do not check, run
[`finch mutate`](mutation-tests.md). It changes the code in small ways and
names each change that no test notices.

### A process for each test

Each test case runs in a process of its own. It never sees what another one left
in an `Atomic` at module scope, in the environment or in the working directory.
As many cases run at a time as the machine has cores. The report has the order
of the source all the same:

```sh
finch test --jobs 1            # one after the other
finch test --repeat 50 races   # each case 50 times, to find a race
```

A case that crashes, stops at a trap or ends its own process has failed, and
the others go on. The report repeats what a failed case printed. A test that
passed shows nothing.

**A case has 60 seconds.** Then it is cancelled, so its cleanup runs, and
five seconds later its process is stopped. A longer one says so:

```finch
import tasks
import time

@Test(limit: .minutes(5))
func theLongImport() {
    tasks.sleep(time.Duration.milliseconds(1))
}

@Test(alone: true)
func twoTicksAreFarApart() {
    let start = time.elapsed()
    tasks.sleep(time.Duration.milliseconds(20))
    #expect(time.elapsed() - start < time.Duration.seconds(2))
}

@Test(arguments: ["wren", "robin"], sharing: "postgres")
func theTableOfBirdsKeeps(_ name: String) {
    #expect(name.count > 3)
}
```

`limit:` takes `.milliseconds`, `.seconds`, `.minutes` or `.hours`, up to one
day. Cases with `alone: true` run after all others, one at a time. Use it for a
case that measures real time.

**Cases that share something outside of the program need `sharing:`**, for example
those that use one table of a database server or a file with a fixed name. Side by side
they fail at random. Cases with the same text after `sharing:` never run at the same
time, also those of one test with `arguments:` and the runs of `--repeat`. All others
run beside them. Without a shared name, such as with a new table for each case, they
stay faster.

This holds for the cases of one program. Suites run one after the other, so the cases of
two suites cannot meet either. Two `finch test` commands can run at the same time in one
workspace, and each runs the programs that it built or found. Their cases know nothing of each
other, and `sharing:` cannot help there.

**Memory has no limit unless you set one.** `memory:` takes `.bytes`, `.kib`, `.mib` or
`.gib`, like [`mem.ByteSize`](api/mem.md):

```finch
func joined(_ lines: Int) -> Int {
    var length = 0
    for line in 0..<lines { length += f"line {line}\n".utf8.count }
    return length
}

@Test(memory: .mib(64))
func aLongReportNeedsLittleMemory() {
    #expect(joined(100_000) > 1_000_000)
}
```

A test that takes more is cancelled, so its cleanup runs, and it fails:

```text
test aLongReportNeedsLittleMemory ... FAILED
  report_tests.finch:3: the test used 71.4 MiB, more than its limit of 64 MiB
```

The line is where a loop of the test was when Finch noticed it, close to the code that
takes the memory. It is missing if the test waited or was already at its end.

What counts is the most memory that the process had at one time, minus what it had before
the test. That is everything: objects and buffers, the stacks of tasks, and what native
code takes. It includes copies that lived for a moment and freed memory that the system
did not get back. The number changes by a few MiB from run to run and more between systems,
so choose a limit that is twice what the test needs, and at least 16 MiB. On Linux the
runner sets `MALLOC_ARENA_MAX=1` for such a test, because the number would change much more
with a heap for each thread. A test that goes on to 512 MiB
above its limit is stopped at once, without its cleanup.

All options go together, in any order. Only `alone: true` with `sharing:` is an error,
because it already keeps every other case away.

`TMPDIR` names an empty folder that belongs to the case, and
[`tempfile`](stdlib/fs-and-process.md) uses it. The runner removes it, and it stops
every process that the case started, also after a failure or Ctrl-C.

A case that prints more than 64 MiB is stopped and has failed. It has no
terminal and no input. Two cases can still meet outside of their
processes, for example at a fixed port or a table of a database. Bind port 0,
and give each case a table of its own or use `sharing:`.

**Reject** a limit that is no time.

```finch,compile_fail
@Test(limit: 5)
func fetchesAPage() {
    #expect(true)
}
```

**Reject** a size without a unit. Zero, a negative number and a size that is not written
as a number are refused too, since the runner reads it before the test starts.

```finch,compile_fail
@Test(memory: 64)
func readsALargeFile() {
    #expect(true)
}
```

**Reject** a shared thing without a name.

```finch,compile_fail
@Test(sharing: "")
func addsABird() {
    #expect(true)
}
```

### Repeating a failure that depends on an order

[Dictionaries and sets have no order](strings-and-collections.md#make-ordering-explicit).
Each build of the tests has its own, made from the source, the profile and the
target. Two runs of one build agree. After an edit, a test that relied on the
order can start to fail:

```finch
func initials(_ people: [String: Int]) -> String {
    people.keys().sorted().map { name in name.prefix(1) }.join("")
}

@Test
func everyInitialAppears() {
    // Without `sorted()` this passes only with some orders.
    #expect(initials(["Ada": 1, "Lin": 2, "Ray": 3]) == "ALR")
}
```

A failed run ends with the seed that repeats its order, also after you add a
`print` or change the test:

```text
note: FINCH_HASH_SEED=9130664571188273127 repeats the order that dictionaries and sets had in this run
```

```sh
FINCH_HASH_SEED=9130664571188273127 finch test everyInitialAppears
```

To look for such tests, run them with a few seeds:

```sh
for seed in 1 2 3 4 5; do FINCH_HASH_SEED=$seed finch test || break; done
```

### Testing the standard library

To test the library that ships with your compiler, use its public API.
Save this example as `powers.finch` and run `finchc test powers.finch`.
Shifting the only set bit 130 places left gives a number with 131 bits.

```finch
import bignum

@Test
func shiftingPastOneWord() {
    let value = bignum.BigUInt.one().shl(130)
    #expect(value.bitLength() == 131)
}
```

To work on Finch itself, build the compiler and runtime in the same
checkout as the source files. Only that compiler can supply the private
runtime calls used by `stdlib/bignum`.

```sh
cargo build --release --locked -p finchc -p finch-rt
target/release/finchc test stdlib/bignum
```

**Reject** `finchc test stdlib/bignum` with a downloaded compiler.
For an unchanged copy, `E0206` points to the first private call it
cannot resolve. Run the commands above from the repository root.

### Verifying Markdown examples with `finch doctest`

Run `finch doctest` on a Markdown file or a directory. It checks the
Finch code in each fenced example, runs the same [lint rules](#static-linting-with-finch-lint)
as `finch lint` and verifies the compiler’s intermediate code. For
[generated API pages](api/index.md), edit the example in its original
`stdlib/*.finch` source. The diagnostic points there.

```sh
# Check every example and show warnings.
finch doctest guide/src

# Run the examples and fail if any example produces a lint warning.
finch doctest guide/src --run --deny-warnings

# Include design advice such as L0027 for possible success flags.
finch doctest guide/src --extended

# Check just one file with either driver.
finchc doctest README.md
```

| Fence | What happens |
| --- | --- |
| `finch` | Check and lint the example. With `--run`, run it and require a successful exit. |
| `finch,no_run` | Check and lint the example, even when execution would require an external service. |
| `finch,compile_fail` | Require a compiler error. A lint warning cannot make a rejection example pass. |
| `finch,ignore` | Skip this example. |

Prefix a setup line with `# ` to compile it without displaying it in the
book. Finch directives such as `#if` and `#expect` remain visible.

`mdbook build` and `mdbook serve` check the examples and report warnings.
With `--run`, each example runs as a program of its own. When it ends, or when
you stop the run with Ctrl-C, its processes and temporary files are gone.

Warnings are advisory by default. Use `--deny-warnings` with `finch doctest`
or `finchc doctest` to treat them as failures. `-D warnings` is the short
form, as in `finch lint`. Add `--extended` to check
the same optional rules as `finch lint --extended`. Either flag works
with `--mdbook-preprocessor`. The workspace test for this guide enables
both flags and runs the executable examples on each supported platform.

The [Rust interop chapters](rust-interop.md) use `finch,ignore` for callers
that need a manifest, a Cargo crate and generated bindings. A separate
test builds those projects from the listings, runs the examples and checks
the expected diagnostics. It type-checks the interactive console example
without opening a terminal. To try it from the Finch checkout, put your
current `finch` on `PATH`. The first command caches the agent’s Rust
dependencies so the guide test can run offline.

```sh
finch test --release --manifest-path examples/finch_agent/finch.toml
python3 -I scripts/test-rust-guide.py
```

## Checking execution with `finch interpret`

An optimization can produce code that passes type checking and still
changes the answer. Take an iterator with two names. Save the following
program as `resume.finch`.

```finch
func main() {
    let items = [1, 2, 3]
    let first = items.iter()
    let alias = first.iter()
    for item in first {
        print(item)
        break
    }
    print(alias.next().unwrapOr(0))
    print(first.next().unwrapOr(0))
    precondition(alias.next().isNone)
}
```

Both names refer to [one position](stdlib/streams.md). The loop prints
`1` and stops. Reading through `alias` prints `2`. Reading through
`first` prints `3`. If an optimization accidentally created two
independent positions, the second line would be `1` again.

```sh
finch interpret resume.finch --compare --stats
finchc run resume.finch
```

The compiler first converts Finch into a sequence of simpler operations
called mid-level intermediate representation (MIR). `interpret` executes
those operations directly. It checks which locals have values, which
references have moved and when an object can be released. An invalid
read reports the Finch source location and the calls that led to it.

With `--compare`, the interpreter runs the same checked program before
and after MIR optimization. It compares standard output, standard error,
exit status and any failure, including its source location. Matching
output appears once. The statistics for each run go to standard error.
In this example, look at `cursors`. The optimizer can remove the cursor
allocation while keeping its position in a local variable. The printed
numbers must stay the same.

| Command or option | When to use it |
| --- | --- |
| `finch interpret` | Interpret the current package. You may also pass a package path or one `.finch` file. |
| `finch interpret src/bin/a.finch` | Choose one of several binaries in `src/bin`. There is no `--bin` here. The file runs alone, so it cannot import the library or the dependencies of its package. At a workspace root, pass a package path instead. |
| `--test --filter resume` | Run matching `@Test` functions and stop at the first failure. Omit the filter to run them all. In a package with a library and several binaries, `--test` runs the tests of the library. |
| `--release` | Run optimized MIR with debug assertions disabled. With `--compare`, both runs disable them. |
| `--trace` | Show the last 32 MIR instructions from each run. |
| `--steps 100000` | Stop each run after this many instructions. The default is 50 million. |
| `-- --verbose` | Pass `--verbose` to the Finch program. |

The interpreter handles a single task. It models operations such as
arithmetic, string and collection access, calls, closures, iterators,
weak references and cleanup. It stops at the first unsupported operation
it reaches. That includes spawning a task, calling foreign code and
accessing files or the network. Use `finch run` or `finch test` to check
the native runtime. A successful comparison can still miss a mistake
common to both versions, so keep an independent expected answer.

## Formatting code with `finch fmt`

`finch fmt` formats `.finch` source files into canonical Finch style (4-space indentation, consistent operator/label/generic spacing — including `impl<T>` with no interior spaces inside `<...>`, fluent multi-line `.method()` chain alignment, multi-line statement-level `if`/`else` blocks, and a single trailing newline) while preserving comments (`//`, `///`, nested `/* ... */`), multiline and raw strings, and inactive `#if` conditional compilation branches verbatim.

```sh
# Format the current package in place
finch fmt

# Format every package in a workspace
finch fmt --workspace

# Verify formatting in CI without modifying files (prints unified diff & exits 1 on mismatch)
finch fmt --check --workspace

# Format specific files
finch fmt src/main.finch tests/metrics_api.finch
```

If a file contains a syntax error, `finch fmt` refuses to overwrite it and reports the parse diagnostic instead.

## Static linting with `finch lint`

Use `finch lint` for a package or workspace. Both `finch lint` and `finchc lint`
accept a single file or directory. The linter checks the syntax and the
types that the compiler resolved. A compile error stops linting and exits
with status `1`. With `--fix`, the linter first repairs
[a missing `.some`](#adding-a-missing-some).

```sh
# List every rule, its group and whether it can offer a fix
finch lint --list

# Run the default checks, then include the optional API design checks
finch lint
finch lint --extended

# Review proposed changes, then apply the checked edits
finch lint --fix --dry-run
finch lint --fix

# Lint a specific package manifest and fail CI on any warning
finch lint --deny-warnings --manifest-path examples/web_archiver/finch.toml

# Short-flag equivalent (-D warnings) and workspace-wide linting
finch lint -D warnings --workspace

# Suppress specific lint rules on the command line (by code or name)
finch lint --allow L0001 --allow too-many-parameters

# Lint a single standalone file with finch or finchc
finch lint src/main.finch
finchc lint --deny-warnings src/main.finch
```

Warnings normally leave the exit status at `0`. With `--deny-warnings`,
a warning gives status `1`. A dry run reports the original warnings.
After `--fix`, only remaining warnings count. The linter checks edits
together in memory before writing them. If a fix could remove a comment,
depend on an inactive target branch, or change an API, review it by hand.
Run `finch test` after editing.

### Lint catalog

| Code | Name | What it checks |
| :--- | :--- | :--- |
| `L0001` | `never-mutated-var` | `var` local binding that is never reassigned or mutated via compound, index, or field assignment; prefer `let`. |
| `L0002` | `c-style-index-loop` | `var i = 0` (or `1`) followed by `while i < seq.count { ...; i += 1 }` (or `i = i + 1`); prefer `for item in seq` or `seq.slice(...)`. |
| `L0003` | `collapsible-match` | Two-arm `match` on `Result` or `Optional` replaceable by `.unwrapOr(...)`, `??`, `.mapError { _ in ... }?`, `.isOk`, `.isErr`, or `!= nil`. |
| `L0004` | `anonymous-wide-tuple` | Function or method return type containing a tuple with 3 or more elements (including inside `T?` or `Result`); prefer a named `struct`. |
| `L0005` | `too-many-parameters` | Function, method, or initializer taking more than 6 parameters; consider grouping related parameters into a named `struct`. |
| `L0006` | `redundant-bool-expr` | `if cond { return true } else { return false }` (or inverted) and `expr == true` / `expr == false` comparisons. |
| `L0007` | `repeated-compile-in-loop` | Constructing a regex via `compile`, `compileWith`, `build` or `buildWith` inside a loop. Reuse an unchanged pattern. |
| `L0008` | `sequential-work-in-loop` | Calling `client.get`, `client.send`, `http.get`, `http.send`, `compress.gzip`, `filesystem.atomicWriteBytes`, or `fs.atomicWriteBytes` inside a sequential loop (outside `withScope` / `spawn`); consider parallelizing with `withScope` or `streams.parMap`. |
| `L0009` | `manual-middleware-stack` | Manual 3-layer nested `RetryingTransport(inner: DefaultHeadersTransport(inner: NativeHttpTransport()...))`; prefer `http.resilientClient(userAgent: ...)` or fluent `.withUserAgent(...).withRetries()`. |
| `L0010` | `deep-nesting` | Control-flow or closure nesting depth exceeding 4; flatten with `guard let`, `?`, or helper functions. |
| `L0011` | `prefer-guard-early-return` | Trailing `if` in a loop body or nested `if let` pyramid; prefer `guard ... else { continue }` or `guard let`. |
| `L0012` | `single-line-if-else-statement` | Statement-level `if`/`else` written on a single line; format across multiple lines or bind a value with `let x = if ...`. |
| `L0013` | `redundant-test-import` | Remove `@Test import` when an ordinary import of the module covers it. In a `*_tests.finch` file write `import`. |
| `L0014` | `file-too-long` | A source file exceeds 500 lines, including comments, blank lines and tests. |
| `L0015` | `unused-import` | Remove an unused `import` or `@Test import`. Move it when a sibling file still relies on it. |
| `L0016` | `prefer-tuple-destructuring` | Name the elements of a local tuple when you read several positions and never use the tuple as a whole. |
| `L0017` | `prefer-is-empty` | Use `isEmpty` when comparing the count of a collection or string to zero. |
| `L0018` | `unused-result` | Handle a discarded `Result` or use `let _ =` to document an intentional discard. |
| `L0019` | `manual-swap` | Swap two locals with `(a, b) = (b, a)` when the temporary has no other use. |
| `L0020` | `self-assignment` | A local is assigned its current value. |
| `L0021` | `self-comparison` | A comparison of the same local on both sides gives a constant answer. |
| `L0022` | `redundant-bool-operand` | An operand repeats a test or has no effect on a short-circuit expression. |
| `L0023` | `unused-copy` | A synthesized `copy` returns a replacement and the caller discards it. |
| `L0024` | `manual-coalesce` | An `if let` expression only supplies a fallback. Consider `??`. |
| `L0025` | `duplicate-condition` | An `else if` repeats an earlier condition on the same value. |
| `L0026` | `empty-loop-range` | The literal bounds of a `for` loop give it no values to visit. |
| `L0027` | `boolean-status-return` | **Extended only.** A returned pair appears to encode success using a Boolean. |
| `L0028` | `endless-recursion` | Every path through a function calls or starts it again, directly or through other functions. |
| `L0029` | `collection-copied-in-loop` | An update in a loop copies the whole collection on every iteration. |
| `L0030` | `collection-copied-through-variable` | A collection is changed in a variable while its old place still holds it. |
| `L0031` | `operator-not-arithmetic` | The method behind `+`, `-`, `*`, `/` or `%` joins what both sides hold in a type with more signs than `+`, never reads its other side or always stops the program. See [arithmetic operators](traits-and-generics.md#arithmetic-operators). |
| `L0032` | `guard-that-fails-a-test` | A `guard` whose `else` only has `#expect(false)` and leaves, or a `match` with such an arm. [`#require`](#a-step-that-has-to-work) says what was missing. |
| `L0033` | `collection-read-after-change` | A collection is changed while its old value is needed later, which [copies it](strings-and-collections.md#updating-a-collection-in-place). Checked in loops and in methods that return their own type. |
| `L0034` | `field-copied-by-call` | A method copies the collection in a field of a class or an actor, or the value under a lock, because [something that it runs](strings-and-collections.md#when-a-field-keeps-its-value) could look at the field or wait. The warning names that call and its line. |

### Adding a missing `.some`

Finch reports `E0371` for a plain value where an optional is expected. This
error has one exact repair, so `finch lint --fix` makes it before the rules
run, and `--dry-run` shows it:

```text
-    return port
+    return .some(port)
```

It works in every place with a known type: a `return`, the last expression,
the arms of a `match`, arguments, fields, assignments and elements. It also
turns `.left` into `.some(.left)` for a `Side?`. On the last of several
lines it writes `return .some(port)`, because a line that starts with a dot
continues the line above. In the block of a `match` arm it writes
`Optional.some(port)`. The file is checked again after each round. If other
errors remain, the repairs stay, the rules do not run and the status is `1`.
Your editor offers the same change as a quick fix.

Without the edit the program does not compile, so nothing changes its
meaning. The linter leaves an error alone if there is a choice to make:

* `Int?` where `Int??` is expected. Both `.some(value)` and passing on `nil`
  make sense.
* `port == 80` for an `Int?`. [Unwrap it first](enums-and-matching.md#2-if-let-and-else-if-let).
* Any other pair of types.

### Returning one outcome

A function returning `(Int?, Bool)` could produce `(nil, true)`. What should
the caller do with that? If there are only two outcomes, let `Int?` express
presence or let `Result<Int, E>` carry the reason for failure. When the
operation has more outcomes, give each one a name.

The HTTP encoders look for a header in a table. An exact match saves the
whole header. A name match saves only the name. A miss needs no index.
One table starts at zero, so zero cannot stand for a miss.

```finch
enum HeaderMatch {
    case exact(Int)
    case nameOnly(Int)
    case missing
}

func findHeader(_ name: String, _ value: String) -> HeaderMatch {
    // A one-row table containing the header ":path" with value "/".
    if name != ":path" { return .missing }
    if value == "/" { return .exact(0) }
    return .nameOnly(0)
}

func main() {
    let matchAt = findHeader(":path", "/guide")
    let description = match matchAt {
        case let .exact(i) => f"use row {i}"
        case let .nameOnly(i) => f"use name {i} and send the value"
        case .missing => "send both fields"
    }
    precondition(description == "use name 0 and send the value")
}
```

**Reject with `--extended --deny-warnings`** a lookup that returns
`(index, true)` on success and `(-1, false)` on failure. `L0027` points to
the returns that led to the warning. It also recognizes flags such as
`found` or `ok` and a redundant `(value, value.isSome)`. It checks both
orders of a two-element pair. A `let` that names the pair or saves a
presence test on an immutable value keeps that information. A saved
test of a `var` may describe an older value, so the rule skips it.

The type alone cannot tell you whether `Bool` means success. A pair like
`(price, fromCache)` can hold two independent facts. This is why the rule
is opt-in and never rewrites a signature. For an example where **both**
cases return a resource, see [handing ownership to a child](isolation-and-sending.md#handing-ownership-to-a-child).

### Naming tuple elements

**Reject with `--deny-warnings`** a binding such as `let start = connect()?`
followed by `let session = start.0` and `let clientHello = start.1`.
The call already returns both values. [Destructure](basics.md#tuples)
them in one line with `let (session, clientHello) = connect()?`.

`L0016` reports one warning per immutable local. Reading only `pair.0`,
even several times, is fine. So is passing the whole pair to another
function. The rule leaves mutable bindings and named tuple fields alone.
It also looks at `if let`, `guard let` and `while let`, where
[a tuple pattern](enums-and-matching.md#naming-the-parts-of-a-tuple) works too.
There it only gives advice and `--fix` changes nothing.

### Checking imports

`finch lint` follows the compiler's name resolution. A call to the
unqualified `words("a b")` counts as a use of `import strings`. A
comment that mentions `strings`, a string literal and a local variable
named `strings` do not count. If another file needs the import, the warning
points at a use in that file. One declaration still covers the module.

**Reject with `--deny-warnings`** a file containing just `@Test import json`
in a module whose tests never use JSON. Remove the import or add a test
that exercises the dependency.

### Keeping a file easy to read

`L0014` points to line 501 and reports the total length once per file.
A final newline does not add an extra line. The warning is a prompt to
find a useful boundary in the code. A reader should be able to understand
one topic without holding the entire module in memory.

For example, keep a client's documented entry points in `client.finch`,
move response parsing to `response.finch` and put a large test fixture next
to its tests in `client_tests.finch`. In a package, files in the same
directory share a module, so helpers can stay private. Keep useful comments.
Check the package or directory to include all the files. A standalone
script still compiles as one file.

Use `--allow file-too-long` or a file-header directive when a longer file
is clearer. Like other warnings, this becomes a failing check only with
`--deny-warnings` or `-D warnings`.

### Suppressing lints inline

Add a `// finch-lint: allow(...)` comment (accepting comma-separated codes, kebab-case names, or `all`) immediately above an item or statement, as a trailing comment on the same line, or in the file header (separated from the first declaration by a blank line or placed above a leading `import`):

```finch
// finch-lint: allow(L0005)
func configure(a: Int, b: Int, c: Int, d: Int, e: Int, f: Int, g: Int) -> Int {
    // finch-lint: allow(never-mutated-var)
    var total = a + b + c + d + e + f + g
    return total
}

func main() {
    assert(configure(a: 1, b: 1, c: 1, d: 1, e: 1, f: 1, g: 1) == 7)
}
```

## Language server (`finch-lsp`)

Start the language server with `finch lsp` or `finch-lsp --stdio`.
It speaks Language Server Protocol (LSP) 3.17.

- Live errors from `finch` and warnings from `finch-lint`, cleared as you edit
- Quick fixes for lint warnings with a suggested edit
- Rich hover documentation (ordered-label signatures, `///` doc comments, synthesized `init`/`copy`, `Send`/`Drop` facts)
- Go to definitions across files and packages, find references across workspace members, and highlight occurrences in a document
- Document and workspace symbols
- Inferred types beside unannotated names, including `par let` and tuple bindings
- Context-aware dot-member, leading-dot `.case`, module, and keyword completions
- Parameter signature help with active parameter tracking

For example, try `var answer = 42` inside a function and read `answer`
without changing it. Place the cursor on the warning and choose the
quick fix to replace `var` with `let`. The edit uses the current editor
buffer. You can undo it or save it as usual.

### See what type Finch inferred

Open a Finch file in an editor with inlay hints enabled. In this example
you should see `: String` beside `name` and `: Int` beside `count`.

```finch
func main() {
    let (name, count) = ("wren", 3)
    print(f"{name} {count}")
}
```

The hints are part of the editor display. They never change the file.
Try changing `3` to `3.5` without saving. The second hint changes to
`: Float64`. If you write the type yourself, Finch leaves that binding
alone. You can also see what type a closure parameter receives or what
`guard let` unwraps.

VS Code uses **Editor → Inlay Hints**. RustRover and IntelliJ IDEA
use the platform LSP client and **Editor → Inlay Hints**. If hints are
missing after an upgrade, restart the language server so the editor
can discover its new capabilities.

### Extended lints

Editors that pass server initialization options can opt into API design
warnings with the following setting. `L0027` asks you to choose an enum
and has no automatic edit.

<div class="listing-label"><strong>JSON</strong></div>

```json
{
  "initializationOptions": {
    "lint": { "extended": true }
  }
}
```

Install `finch-lsp` in `~/.cargo/bin` or alongside `finch`.

```sh
cargo install --path crates/finch-lsp
```

## Editor setup: Visual Studio Code

The repository ships a zero-dependency VS Code extension under `editors/vscode/`:

- **Syntax highlighting & Markdown fences:** Exact Finch TextMate grammar (`source.finch`) plus a Markdown injection grammar so ` ```finch ` code blocks inside `.md` files highlight automatically.
- **Official Finch bird icons & language configuration:** Light and dark `.finch` file icons, bracket matching, auto-closing pairs, and automatic `///` doc-comment continuation on Enter.
- **Built-in `finch-lsp` client:** Connects directly to `finch-lsp` over stdio (no `npm install` required) for live diagnostics, hover, go-to-definition (including jumping into `[rust.*]` bridge sources), find references, document/workspace symbols, completions, and signature help.

Install the extension (and build/install `finch-lsp` into `~/.cargo/bin/finch-lsp`) from the repository root:

```sh
./editors/vscode/install.sh
```

The installer deploys into `~/.vscode/extensions/` (and Cursor / VS Code Insiders / VSCodium if present). Reload VS Code, open any `.finch` file, and use **Finch: Restart Language Server** from the Command Palette if you rebuild `finch-lsp`. Configure `finch.lsp.path` or `finch.lsp.enable` in VS Code settings as needed.

## Editor setup: RustRover and IntelliJ IDEA

The native Finch plugin targets RustRover and IntelliJ IDEA 2026.3
(build 263) with the Platform DAP module. It recognizes `.finch` files
and `finch.toml` projects. Syntax highlighting, folding and bracket
matching work locally. Navigation and live diagnostics also need the
IDE's optional Platform LSP module and `finch-lsp`.

### Install and open a package

[Install the Finch tools](getting-started.md#building-and-installing-the-toolchain)
first. From the repository root, build the plugin archive using Python
3.9 or newer and the JDK in an installed IDE.

```sh
./editors/jetbrains/build.py
```

In **Settings → Plugins → ⚙ → Install Plugin from Disk**, choose
`target/jetbrains/finch-jetbrains.zip` and restart. To select a particular
IDE when building, pass `--ide` and its installation path to `build.py`.
For an older IDE, `./editors/jetbrains/install.sh --no-plugin --no-lsp`
installs just the TextMate syntax bundle in local profiles.

Choose **File → Open** and select a local `finch.toml` or its directory.
For a workspace, open the outer manifest so the IDE can find every member.
Try `examples/workspace_demo/finch.toml` in the Finch checkout. The Finch
tool window looks for a manifest at the project root. Opening a single
source file in LightEdit skips project setup.

### Follow a call across files

Open `apps/pulse_hub/src/main.finch` in the trusted workspace. The Finch
entry in the language services widget indicates that the IDE has started
`finch-lsp --stdio`.

1. Place the caret on `aggregatePulse`. Use **Navigate → Declaration or
   Usages** (⌘B on macOS or Ctrl+B on Linux) to open `src/lib.finch` in
   the same package.
2. On the declaration, use **Find Usages** (⌥F7 or Alt+F7) to find the
   call in `main.finch`.
3. Back in `main.finch`, follow `finch_wire.encodeFrame` to
   `crates/finch_wire/src/lib.finch`.
4. Run **Find Usages** on the `encodeFrame` declaration. You should see
   both its test in `lib.finch` and the call in `apps/pulse_hub/src/main.finch`.

For a public Finch declaration, **Find Usages** follows dependencies between
[workspace members](modules-and-workspaces.md#multi-package-workspaces),
including calls in secondary binaries and integration tests. It checks
unsaved edits and unopened files. Two functions with the same name in
different packages have separate results. The search stays within the
declared workspace, so a sibling project outside it won't appear.

If Finch tools are missing, check the environment that starts the IDE.
The plugin searches `~/.cargo/bin`, `~/.local/bin` and the IDE's `PATH`.
Set `FINCH_BIN` and `FINCH_LSP_BIN` to absolute executable paths to override
discovery, then restart. With only `FINCH_BIN` set, the plugin first looks
beside that executable for `finch-lsp`.

### Build and run a target

**Build → Build Finch Project** builds the whole package or workspace.
For individual targets, open **View → Tool Windows → Finch**. The plugin
reads `finch metadata`. Click **Reload targets** after changing a manifest
or adding a binary.

- Choose **Entire workspace** in a multi-package workspace to **Check**,
  **Lint**, **Build** or **Test** all members. Choose a package to narrow
  the command. Click a diagnostic location in the Run console to open it.
- Select package `pulse_hub` and binary `pulse_probe`, then click **Run**.
  Expect `pulse_probe: total=42 avg=14 ticks=3`. **Build** also uses the
  selected binary.
- The gutter icon at `func main` in `src/main.finch` or `src/bin/<name>.finch`
  creates a run configuration for that entry point.

Use **Run → Edit Configurations** to save a **Finch** configuration.
Select `finch run` under **Command**. The **Manifest** path can be absolute
or project-relative. Its parent directory is the working directory.
Quote spaces in **Program arguments**. The plugin passes those arguments
after `--` without shell expansion. For an interactive application such
as Finch Agent, select **Emulate terminal in Run console**.

### Step through a native executable

Install `lldb-dap` on the IDE's `PATH` or set `FINCH_LLDB_DAP_BIN` to its
absolute path. On macOS the plugin can also use `xcrun lldb-dap`. Try this
small program in `src/main.finch` of a fresh `finch new robin` package.

```finch
func score(_ a: Int, _ b: Int) -> Int {
    let sum = a + b
    let value = sum * 2
    return value
}

func main() {
    let count = score(19, 23)
    print(count)
}
```

1. Click the gutter beside `let sum = a + b` to set a line breakpoint.
2. Select `robin` in the Finch tool window and click **Debug**, or debug
   its `finch run` configuration. The plugin saves edits, builds the debug
   profile and starts the executable identified by `finch metadata`.
   Program arguments carry over. Debug ignores release and terminal settings.
3. Choose **Step Over**. At `let value = sum * 2`, inspect `sum` in the
   Debug window. Expect `42`. **Resume** prints `84`.

Stepping follows native threads. A Finch green task can park while its
thread runs other work. Finch emits DWARF locations for named integer,
`Bool` and `Float64` parameters and locals only where the compiler can
locate them in a register or stack slot. For example, `a` and `b` may
already show as unavailable when `sum` first becomes visible. LLDB has
no Finch-specific display for strings, collections
or actors. To inspect a collection, store its count in an integer that
a later statement uses.

## Editor setup: Vim and Neovim

The repository includes syntax highlighting, filetype detection (`*.finch`), comment settings, and smart indentation under `editors/vim/`.

### Vim 8+ / Neovim native packages

```sh
mkdir -p ~/.vim/pack/finch/start
ln -s /path/to/finch-lang/editors/vim ~/.vim/pack/finch/start/finch
```

### Plugin managers

<div class="listing-label"><strong>Vimscript</strong> <code>vim-plug</code></div>

```vim
Plug '/path/to/finch-lang', { 'rtp': 'editors/vim' }
```

<div class="listing-label"><strong>Lua</strong> <code>lazy.nvim</code> <span>Neovim</span></div>

```lua
{ dir = "/path/to/finch-lang/editors/vim" }
```

To verify in Vim or Neovim, open any `.finch` file and run `:set filetype?` and `:echo b:current_syntax` — both should report `finch`.

You can also connect Neovim's built-in LSP client (`vim.lsp.start`) or `vim-lsp` to `finch-lsp` (or `finch lsp`) for the same diagnostics, hover, go-to-definition, and completions available in JetBrains IDEs.

---

Next, [use a Rust crate from Finch](rust-interop.md). To look up a
built-in type or library, go to the [standard library guides](stdlib/intro.md)
or the [API reference](api/index.md).
