# Task isolation and `move`

Suppose two booking desks sell seats on one flight. Before choosing a
concurrency primitive, decide what the desks should see. Should each work
on a copy, both update the same inventory, or should one hand the whole
inventory to the other?

| Declaration | What assignment does | What another task can do |
| --- | --- | --- |
| `struct` | Copies a value, including any references inside it | Work on its own value if every field is shareable |
| `class` | Keeps a reference to the same object | Share an object with fixed, shareable fields, or take ownership of a private one |
| `actor` | Keeps a reference to the same actor | Call methods one turn at a time |

For a worked comparison of overlapping calls and serialized updates,
see [Choosing a struct, class or actor](choosing-a-type.md).

## Value sharing with `Send`

Finch infers `Send` when concurrent tasks can safely use a value.
The compiler checks the actual element type in a collection and the
payloads of a tuple, optional or enum. For example, `[Int]` can cross a
task boundary. An array of private mutable objects still points at those
objects, even when you copy the array.

An ordinary class qualifies when all its fields are fixed with `let` and
everything reachable through those fields is safe to share. A class that
holds a fixed mutex can qualify. A class with a replaceable `var` field
cannot. Atomic reference counts keep an object alive. They give no
ordering to the reads and writes of its fields.

```finch
class Fare {
    let price: Int
}

func quote(_ fare: Fare, seats: Int) -> Int {
    fare.price * seats
}

func main() {
    let fare = Fare(price: 75)
    par let single = quote(fare, seats: 1)
    par let pair = quote(fare, seats: 2)
    precondition(single == 75 && pair == 150)
}
```

**Reject** the following program. Both tasks could see a remaining seat
and both could claim it. Even a single concurrent reader can race with a
writer.

```finch,compile_fail
class Flight { var remaining: Int }

func book(_ flight: Flight) -> Bool {
    if flight.remaining == 0 { return false }
    flight.remaining -= 1
    return true
}

func main() {
    let flight = Flight(remaining: 1)
    par let first = book(flight)
    par let second = book(flight)
    print(first == second)
}
```

For a shared inventory, put the test and decrement together in
[one actor method](actors-locks-and-cleanup.md#one-turn-per-actor).
Ordinary helpers can keep accepting `_ flight: Flight`.

An actor, a `Mutex` or an object of a class that a `par let` or a `scope.spawn`
captures takes at least 128 bytes, so tasks with different objects do not slow
each other down. A small one takes about 100 bytes more than it would without a
task. When several tasks use the same object, each new reference to it still
costs more than one to a private object, because the processors take turns with
its count.

### Sharing a nested value

Copying a box copies its fields. With `Box<Box<Int>>` that gives each
task its own number. With `Box<Box<Flight>>` the innermost field still
points at the same mutable flight.

```finch
struct Box<T> { let value: T }
func read(_ box: Box<Box<Int>>) -> Int { box.value.value }

func main() {
    let inner = Box<Int>(value: 1)
    let nested = Box<Box<Int>>(value: inner)
    par let count = read(nested)
    precondition(count == 1)
}
```

**Reject** the following call. Finch reports `E0421` at `nested` in
`seats(nested)` because the parent could change the seat count during the
child's read.

```finch,compile_fail
struct Box<T> { let value: T }
class Flight { var remaining: Int }
func seats(_ box: Box<Box<Flight>>) -> Int { box.value.value.remaining }

func main() {
    let flight = Flight(remaining: 1)
    let inner = Box<Flight>(value: flight)
    let nested = Box<Box<Flight>>(value: inner)
    par let count = seats(nested)
    flight.remaining = 0
    print(count)
}
```

Only the type parameters that a generic type stores have to be `Send`. One
that appears in no field or enum payload carries no reference across the task
boundary. The rule is the same for a type of your own module and an imported
one, and for a value that holds either. A `Ticket<Flight>` only names the kind of
thing that was booked, so `Receipt` can be shared:

```finch
class Flight { var remaining: Int }
struct Ticket<T> { let number: Int }
class Receipt { let ticket: Ticket<Flight> }
func number(_ receipt: Receipt) -> Int { receipt.ticket.number }

func main() {
    let receipt = Receipt(ticket: Ticket<Flight>(number: 7))
    par let first = number(receipt)
    par let second = number(receipt)
    precondition(first == 7 && second == 7)
}
```

**Reject** the same call once the ticket stores the flight. `E0421` is at
`receipt` in `seats(receipt)`, and its note says that `Flight` has the mutable
field `remaining`:

```finch,compile_fail
class Flight { var remaining: Int }
struct Ticket<T> { let item: T }
class Receipt { let ticket: Ticket<Flight> }
func seats(_ receipt: Receipt) -> Int { receipt.ticket.item.remaining }

func main() {
    let receipt = Receipt(ticket: Ticket(item: Flight(remaining: 1)))
    par let count = seats(receipt)
    print(count)
}
```

### Sharing a type that stores an associated type

A generic type can store a value whose type each implementation chooses. Declare
that [associated type](traits-and-generics.md) `Send` if tasks share the owner:

```finch
trait Endpoint {
    associatedtype Conn: Send
    func open() -> Self.Conn
}

class Pool<E: Endpoint & Send> {
    let endpoint: E
    let idle: Mutex<[E.Conn]>
}

struct Echo { let port: Int }
impl Endpoint for Echo { func open() -> Int { self.port } }

func main() {
    let pool = Pool(endpoint: Echo(port: 7), idle: Mutex([]))
    par let opened = pool.endpoint.open()
    _ = pool.idle.update { items in items.appending(opened) }
    precondition(pool.idle.read() == [7])
}
```

With `: Send` after `Conn`, an `impl` that chooses a type with ordinary mutable state is
an error. Without it, only an owner whose endpoint is known, such as `Pool<Echo>`, can be
shared, and only if the type that this endpoint chose is `Send`.

**Reject:** a generic function does not know the endpoint. This one could be called with
one whose connection must stay on its task, so the compiler reports the capture of `pool`:

```finch,compile_fail
trait Endpoint {
    associatedtype Conn
    func open() -> Self.Conn
}

class Pool<E: Endpoint & Send> {
    let endpoint: E
    let idle: Mutex<[E.Conn]>
}

func countIdle<E: Endpoint & Send>(_ pool: Pool<E>) -> Int {
    par let count = pool.idle.read().count
    return count
}
```

### Sharing a stored closure

A function type says nothing about the variables a closure captured. A
struct with a `() -> Int` field can cross to another task only while Finch
can still see how the closure was made. Declare the field as
`(() -> Int) & Send` and the struct becomes `Send` itself. It can then be
returned, kept in an array or handed to an actor. See
[storing a closure that several tasks call](functions-and-closures.md#storing-a-closure-that-several-tasks-call).

A `move` into the struct keeps what Finch knows about the closure. Here
`greet` captures a `String`, so two tasks can call it through `run`:

```finch
struct Job { let run: () -> String }

func main() {
    let name = "Ada"
    let greet = { () -> String in f"Hello, {name}" }
    let job = Job(run: move greet)
    let run = job.run
    par let first = run()
    par let second = run()
    precondition(first == second)
}
```

The same program is an error if `greet` changes a `var`. It is also an
error if `greet` is a parameter of the function, because `move` does not ask
its callers what the closure captured. Leave out the `move` or declare the
parameter as `(() -> String) & Send`.

### Values returned by a method

A shareable result can go to another task even when the object that
produced it cannot. Here `Inbox` stays with its owner. Each line is a
`String` and carries no reference back to the inbox.

```finch
class Inbox { var lines: [String] }

impl Inbox {
    func next() -> String? {
        let line = self.lines.first
        self.lines = self.lines.dropFirst(1)
        return line
    }
}

func announce(_ line: String, _ count: Atomic<Int>) {
    withScope { scope in
        scope.spawn { _ = count.add(line.utf8.count) }
    }
}

func main() {
    let inbox = Inbox(lines: ["hi", "bye"])
    let count = Atomic(0)
    while let line = inbox.next() { announce(line, count) }
    precondition(count.read() == 5)
}
```

## Handing ownership to a child

For a **private** mutable inventory, write `move` on the argument. A
child can edit it and return it, including when a booking fails. Here the
first call sells the seat. The second call receives the updated flight
and reports that it is sold out. Both `Reservation` cases give the
caller the flight back. The case name says what happened to the seat.

```finch
class Flight { var remaining: Int }

enum Reservation {
    case booked(Flight)
    case soldOut(Flight)
}

func reserve(_ flight: Flight) -> Reservation {
    if flight.remaining == 0 { return .soldOut(flight) }
    flight.remaining -= 1
    return .booked(flight)
}

func dispatch(_ input: Flight) -> Reservation {
    par let reply = reserve(move input)
    return reply
}

func main() {
    let original = Flight(remaining: 1)
    guard case let .booked(updated) = dispatch(move original) else {
        precondition(false)
        return
    }
    par let next = reserve(move updated)
    guard case let .soldOut(last) = next else {
        precondition(false)
        return
    }
    precondition(last.remaining == 0)
}
```

There are two handoffs on the first booking. The caller gives `original`
to `dispatch`, then `dispatch` gives `input` to its child. The compiler
infers the requirement on `dispatch` from the inner `move`. It follows
forwarding calls, so there is no ownership annotation in the parameter
list. A freshly constructed argument has no previous owner to invalidate.

An ordinary helper that just reads the flight can use `flight` directly
inside the child. If a helper starts requiring ownership, callers must
supply it. Assigning that helper to an ordinary callback type would hide
this obligation, so Finch rejects the assignment.

### Sharing a counter while moving a private object

A job can carry a reference to a shared counter. Each worker owns its
job and can change it. The caller keeps reading the counter. Constructing
the job in a helper leaves that distinction intact.

```finch
class Progress { let finished: Atomic<Int> = Atomic(0) }
class Job {
    let progress: Progress
    var remaining: Int
}

func makeJob(_ progress: Progress) -> Job {
    Job(progress: progress, remaining: 1)
}

func finish(_ job: Job) -> Int {
    job.remaining -= 1
    return job.progress.finished.add(1)
}

func main() {
    let progress = Progress()
    let job = makeJob(progress)
    par let count = finish(move job)
    precondition(count == 1)
    precondition(progress.finished.read() == 1)
}
```

An explicit `move progress` would require exclusive ownership of the
counter itself. Finch reports `E0412` if you attempt that handoff while
the child can still use it.

### Sender-side alias invalidation

The returned flight has a new binding. Old names stay invalid, even after
the join. **Reject** the read of `alias` here. It reaches the object that
the child received.

```finch,compile_fail
class Buffer { var bytes: [Int] }

func count(_ buffer: Buffer) -> Int { buffer.bytes.count }

func main() {
    let original = Buffer(bytes: [1, 2, 3])
    let alias = original
    par let size = count(move original)
    print(size)
    print(alias.bytes.count)
}
```

If a helper stores one private object in a field of another, moving the
owner also invalidates aliases of the stored object. Finch records which
argument receives the reference, even across module boundaries.

The same rule applies when a callback saves an element of a collection.
The array contains a reference to the original buffer. Reading an element
with `iter().next()` or `withCursor` yields that same reference.

**Reject** the final read through `saved`. The callback finished before
the handoff, but it left a second way to reach the buffer.

```finch,compile_fail
class Buffer { var bytes: [Int] }
class Preview { var saved: Buffer? = nil }

func count(_ buffer: Buffer) -> Int { buffer.bytes.count }

func main() {
    let original = Buffer(bytes: [1, 2, 3])
    let preview = Preview()
    [original].forEach { item in preview.saved = .some(item) }
    par let size = count(move original)
    print(size)
    if let buffer = preview.saved {
        print(buffer.bytes.count)
    }
}
```

To keep a preview, save a snapshot such as `item.bytes` or `item.bytes.count`.
Operations that only read the element leave it available for a later move.

An enum payload or a retained closure can keep an alias too. A closure
that gives away a captured object cannot run twice. When a helper needs
a callback it can repeat, create a fresh object inside each invocation or
pass a shareable actor.

The rule follows the object even when the closure gives it a new name.
Here `box` and `parcel` identify one object. Moving `box` uses up the
capture. The caller can invoke `open` once.

```finch
class Parcel { var count: Int }

func unpack(_ parcel: Parcel) -> Int { parcel.count }

func main() {
    let parcel = Parcel(count: 3)
    let open = {
        let box = parcel
        return unpack(move box)
    }
    precondition(open() == 3)
}
```

**Reject.** Copying the closure gives it a second name. Both names still
use the same capture. Finch reports `E0424` at `again()` and points to
`open()` as the call that already consumed the parcel.

```finch,compile_fail
# class Parcel { var count: Int }
# func unpack(_ parcel: Parcel) -> Int { parcel.count }
func main() {
    let parcel = Parcel(count: 3)
    let open = {
        let box = parcel
        return unpack(move box)
    }
    let again = open
    print(open())
    print(again())
}
```

Storing the callback in an array or forwarding it through a helper
keeps the same limit. Here the call through `jobs[0]` uses the parcel
that `open` captured. Passing it back through `forward` does not
create another parcel.

```finch
# class Parcel { var count: Int }
# func unpack(_ parcel: Parcel) -> Int { parcel.count }
func forward(_ job: () -> Int) -> () -> Int { job }

func main() {
    let parcel = Parcel(count: 3)
    let open = { unpack(move parcel) }
    let jobs = [forward(open)]
    let count = jobs[0]()
    print(count)
    print(count)
}
```

**Reject.** Replacing the second `print(count)` with `print(open())`
would transfer the same parcel twice. `E0424` marks the call to `open()`
and points back to `jobs[0]()`.

```finch,compile_fail
# class Parcel { var count: Int }
# func unpack(_ parcel: Parcel) -> Int { parcel.count }
# func forward(_ job: () -> Int) -> () -> Int { job }
func main() {
    let parcel = Parcel(count: 3)
    let open = { unpack(move parcel) }
    let jobs = [forward(open)]
    let count = jobs[0]()
    print(count)
    print(open())
}
```

Two jobs can run once each when they capture different parcels. For
an immutable array of named callbacks, Finch can tell which one a
constant index selects.

```finch
# class Parcel { var count: Int }
# func unpack(_ parcel: Parcel) -> Int { parcel.count }
func main() {
    let red = Parcel(count: 3)
    let blue = Parcel(count: 5)
    let openRed = { unpack(move red) }
    let openBlue = { unpack(move blue) }
    let jobs = [openRed, openBlue]
    precondition(jobs[0]() + jobs[1]() == 8)
}
```

With a computed index, a mutable collection or several callback fields
on one object, Finch may have to assume that two calls select the same
job. Use separate local bindings if that happens. If every call needs a
new parcel, construct it inside the callback.

Calling a method can spend a callback too. In the example below, either
branch can run `self.action`. The two branches are mutually exclusive,
so one call to `handle` can transfer the parcel at most once.

```finch
# class Parcel { var count: Int }
# func unpack(_ parcel: Parcel) -> Int { parcel.count }
class Job { var action: () -> Int }

impl Job {
    func handle(_ double: Bool) -> Int {
        if double { return self.action() * 2 }
        return self.action()
    }
}

func main() {
    let parcel = Parcel(count: 3)
    let job = Job(action: { 0 })
    job.action = { unpack(move parcel) }
    precondition(job.handle(true) == 6)
}
```

**Reject.** Calling `job.handle(false)` after `job.handle(true)` spends
the same callback twice. Finch reports `E0424` at the second method
call. A method that calls the callback twice in sequence would fail
at its first use with this job.

```finch,compile_fail
# class Parcel { var count: Int }
# func unpack(_ parcel: Parcel) -> Int { parcel.count }
# class Job { var action: () -> Int }
# impl Job {
#     func handle(_ double: Bool) -> Int {
#         if double { return self.action() * 2 }
#         return self.action()
#     }
# }
func main() {
    let parcel = Parcel(count: 3)
    let job = Job(action: { 0 })
    job.action = { unpack(move parcel) }
    print(job.handle(true))
    print(job.handle(false))
}
```

Moving a value consumes the named binding. Other independent value
copies survive. A move of an object requires exclusive control of its
identity, including any outstanding uses by children. Reading a copy
of a ticket that contains a shareable actor handle is safe. Giving away
the actor itself while that ticket can still use it is a different
operation.

## Types that stay on one task

Values and handles of the standard library can be used from several tasks.
These types are the exceptions. The documentation of each one repeats its
reason. A type that contains one of them stays on one task too.

| Types | Why they stay on one task | For parallel work |
| --- | --- | --- |
| `File`, `Reader`, `bytes.ByteReader`, `io.LimitedReader`, `compress.GzipReader`, `tar.TarReader`, `zip.ZipReader`, `http.MultipartReader`, `http.Part` | Every read moves one position. | Open a reader in each task, for a file from one [`io.SharedFile`](files-and-networking.md#one-file-for-several-tasks), or read in one task and hand on what it returns. |
| `iter.PullSource`, `collections.ListCursor`, `collections.SlotCursor`, `collections.EntryCursor`, `fs.WalkCursor`, `watch.BatchCursor`, `watch.WatchStreamCursor`, `sql.SqlRowCursor`, `pubsub.MessageCursor` | Every step moves one position. | Open a cursor in each task, or collect the items and use `parMap`. |
| `bytes.ByteWriter`, `io.FileWriter`, `fs.PendingFile`, `http.BodyWriter`, `http.EventWriter`, `compress.GzipWriter`, `tar.TarWriter`, `zip.ZipWriter`, `asn1.Asn1Encoder`, `toml.TomlEncoder`, `term.LineBuilder` | The output depends on the order of the writes. | Prepare the parts in several tasks and write them in one. |
| `Hasher`, `hash.Sha256Writer`, `encoding.CsvParser`, `strings.TextDecoder`, `http.HpackDecoder`, `asn1.Asn1Decoder`, `asn1.Asn1RecordDecoder`, `asn1.Asn1ListDecoder`, `toml.TomlDecoder`, `toml.TomlRecordDecoder`, `toml.TomlListDecoder`, `codec.ErrorPaths`, `archive.Index` | Each call depends on the input before it. | Use one for each input. |
| `random.Xoshiro256PlusPlus`, `random.SplitMix64` | Every draw changes the state. | Seed one generator in each task. |
| `testing.Draw`, `testing.DrawnSteps` | The order of the draws is a part of the test case. | Draw first, then start tasks with the values. |
| `mem.Slab`, `mem.BytePool` | They change in place without a lock. | Keep a slab in an actor. Use one pool in each task. |
| `mem.SecretBytes` | Wiping must not overlap a read. | Use `mem.Secret` for a value that several tasks read. |
| `Scope`, `http.BodyReader`, `http.ResponseStream` | They are valid only in the block that lends them. | Open a scope or send a request in each task. Give the pieces of a body to other tasks. |
| `iter.PullIterable`, `ranges.View`, `ranges.ReversibleView`, `http.UpgradeReply`, `http.Intake`, `http.Answer`, `http.AnswerBody` | Their callbacks may use captured variables. | Call `toArray()` on a view and share the array. The server runs an upgrade, an intake and an answer on the task of its connection. Share the `Response` from `answer.whole()`. |
| `tls.TlsStream`, `websocket.Connection` | One task owns the connection and its input. | Write from other tasks through `writer()` or `sender()`, or share a `tls.TlsConnection`. |

## Reading compiler isolation diagnostics

`E0421` reports a value that a call or a `par let` gives to another task.
`E0423` reports a variable that a closure of another task captures, whether
it is a parameter, a `let`, a `var` or a name in a pattern. A snapshot of
plain data can go:

```finch
func watch(_ count: Int) {
    withScope { scope in scope.spawn { print(count) } }
}

func main() { watch(3) }
```

**Reject** the capture of an object that can change. `E0423` points to
`tally` inside the closure and always reads the same way: "cannot capture
non-`Send` variable `tally` (`Tally`) across tasks".

```finch,compile_fail
class Tally { var count: Int = 0 }

func watch(_ tally: Tally) {
    withScope { scope in scope.spawn { print(tally.count) } }
}
```

For a captured closure, a note adds what its type does not show, such as
"captures mutable `var hits`".

When a type is not `Send` because of what it stores, `E0421` says so as a
failed `Send` bound does (`E0368`). A note names the stored value, as in
"field `Job.run`: `(Int) -> Int` can capture values that it changes", and the
help names the change, here "write the type as `((Input) -> Output) & Send`".
A library handle or a Rust type gives the reason of its own declaration.

| What failed | How to fix it |
| --- | --- |
| A child captures a private class | Pass a snapshot, transfer ownership with `move`, or give the shared state an actor |
| A stored closure or a struct that holds one | Declare the function type with `& Send`, as in `let run: ((Int) -> Int) & Send` |
| A trait method starts a task with its closure parameter | Add `& Send` to that parameter in the trait, or call the closure on the same task |
| An element enters `parMap`, `parEach`, `buffer` or another stage that starts a task | Make its type `Send`, or use `map`, `forEach` or `batched(size:)` in the calling task |
| A generic function reads its source in another task | Pass a collection or a stream of one instead of a cursor or a view |
| A helper needs ownership | Follow the diagnostic to its inner handoff, then pass a fresh value or use `move` |
| A binding has already been transferred | Read it before the handoff or use the returned binding |
| A second argument or callback still reaches the object | Finish the other use first or separate the state |

Continue with [actors, scoped services and mutexes](actors-locks-and-cleanup.md).
