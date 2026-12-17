# Resource ownership with RAII

**Decision.** Use reference-counted classes for task-local resources. Assigning a
file, passing it to a function, or storing it in a struct keeps the
original binding usable. Finch has no move-only types or `Copyable`
bound. The last strong release runs cleanup for an ordinary acyclic
resource. When an operation must finish at a particular scope boundary,
give that operation a scoped API.

## One file, several references

```finch
func readHeader(_ file: File) -> Result<String, IOError> {
    file.readLine()
}

func preview(_ path: String) -> Result<String, IOError> {
    let file = File.open(path)?
    let alias = file
    let first = readHeader(alias)?
    let second = readHeader(file)?
    return .ok(first + second)
}
```

Assume the sample file has two lines and the reader returns a string
per call. The second call reads the second line. Both names refer to
one open file with one position. On success, error, or cancellation,
cleanup releases the live local references. If no other reference
survives, the file is released once. A returned reference, a saved
closure, or a cache can keep it alive beyond this function.

This rule applies to ordinary function parameters too. A helper can
retain the file within its task. The compiler can omit retain and
release pairs when doing so preserves the observable lifetime.

## Sharing a socket

**Decision.** A connected `Socket` is a thread-safe standard library
handle with reference semantics. It satisfies [`Send`](markers.md).
Copying the handle retains the same connection through ARC. A read
through either copy consumes bytes from the same stream.

Assume `readByte(_:)` returns `Result<Int, IOError>` and
`writePing(_:)` returns `Result<Void, IOError>`. The peer waits for
the ping before replying with the byte 42.

```finch
func ping(_ socket: Socket) -> Result<Int, IOError> {
    let reader = socket
    par let reply = readByte(reader)?
    writePing(socket)?
    return .ok(reply)
}
```

Expect `.ok(42)` even if the read parks first. Holding one lock
across both directions would stall the exchange. The library
[coordinates each direction independently](scheduler.md#sharing-a-poll-registration).

- Two reads take turns. If the peer sends two bytes, two successful
  one-byte reads receive one each. Either caller can get the first.
- Two writes take turns per call. A partial write can leave a prefix
  on the wire. If a message takes multiple calls, coordinate its writers
  or use one writer task to preserve message boundaries.
- Cancelling a wait removes only that operation. Other copies remain
  usable. Bytes already read or written stay consumed or sent.
- Explicit close affects every copy. Wake pending operations and
  report `.err(.closed)` for uncommitted reads and writes. Preserve
  committed progress. Repeated close is harmless. Each operation holds
  a claim while active, so dropping another copy cannot interrupt it.
  Final release retires an open connection once.

**Reject** capturing a task-local class containing a socket and a
mutable parser in two children. Share the socket alone. A shared
transport gives no permission to share the parser.

## Independent read positions

**Library proposal.** Use `file.reader()` when two consumers need to read
the same file independently. Each call returns a fresh task-local reader
starting at byte zero. Assigning a reader preserves its class identity.

```finch
let a = file.reader()?
let alias = a
let b = file.reader()?

let first = a.readLine()?       // line 1
let second = alias.readLine()?  // line 2
let again = b.readLine()?       // line 1
```

Each reader retains the open file and owns its byte offset and read-ahead
buffer. Use positional reads so advancing either reader leaves the
other reader and `file.readLine()` alone. The readers share the underlying
contents. They provide no snapshot of the bytes or additional permission
to cross tasks.

Return `Result<Reader, IOError>` so a source without positional reads,
such as a pipe, can report `.err(.unsupported)` before consuming input.
Dropping one reader releases its reference. Explicitly closing the file
makes every reader report `.err(.closed)`, even with buffered data.

## Structs and collections

```finch
struct Input {
    let label: String
    let file: File
}

let input = Input(label: "primary", file: file)
let backup = input.copy(label: "backup")
let files = [input.file, backup.file]
```

The labels are independent values. Both array elements refer to the
same file. Copying the array or a containing struct preserves that
identity. Opening another file produces an independent handle. The
same rules apply to optionals, enums, and generic containers.

A file class remains task-local. **Reject** capturing the same file in
two concurrent children, even through different structs. An explicit
[`sending` handoff](isolation.md) still requires exclusive access and
invalidates all sender aliases. This check protects a task boundary.
Ordinary assignment never requests a handoff.

## When cleanup happens

| Situation | Required behavior |
| --- | --- |
| Acquisition fails | Release any initialized intermediate state. |
| A local goes out of scope | Release its claim. Other aliases remain valid. |
| Last strong reference disappears | Run bounded cleanup once, then release the fields. |
| A reference cycle remains | Cleanup may be delayed indefinitely. See [cycle handling](cycles.md). |
| A scoped operation exits | Run its cleanup on normal return, early return, error, or cancellation. A fatal trap has no cleanup guarantee. |

**Proposed close behavior.** If a resource exposes `close()`, closing
through one alias changes the state seen by all aliases. A later read
returns `.err(.closed)`. Make repeated close harmless. Record whether
the native handle is still live so final release cannot close a reused
descriptor. If closing can fail or park, define the point of no return
and the state after failure or cancellation for each adapter.

Use explicit fallible operations for flushing, committing, or graceful
shutdown. Final release cannot report a recoverable error or wait for
I/O. A wrapper needing slow cleanup can hand work to a supervised owner
through a reserved slot. Never abandon work in a detached task.

## Strict lifetimes belong to operations

A library uses [`scoped { ... } onExit: { ... }`](scoped.md) when an
action must run at operation exit. Include `acquire:` if the library
needs to obtain a resource first. A [mutex](sync.md#task-owned-mutual-exclusion)
arms unlock before reading or running a closure. Application code cannot
retain a guard or a reference to the protected slot. The library
unlocks on exit even if a copy of the mutex handle survives.

A [pooled connection](sync.md#checking-out-a-connection) follows
ordinary ARC. Each checkout creates a new task-local wrapper. Returning
it, storing it in a struct or capturing it in a closure keeps that
checkout alive. The pool can reuse the driver connection only after
the last strong reference disappears and the session is clean.

```finch
func openSession(_ pool: Pool) -> Result<Connection, DbError> {
    let connection = pool.checkout()?
    return .ok(connection)
}

let saved = openSession(pool)?
let user = saved.findUser(id)?
```

This is valid. Exiting `openSession` releases its locals while the
returned value keeps the same connection usable. No separate view type,
automatic invalidation or compiler escape restriction is needed.
Cancellation releases the cancelled operation's claims. It cannot
revoke a surviving alias. A driver failure can still fail a query.

## User-defined cleanup

**Decision.** A class's defining module can implement the standard
`Drop` trait. Only the runtime invokes the hook, once at final strong
release. A pure Finch library can give a resource the same lifetime
as a file even when a helper returns it to its caller.

### A subscription handle

Give each [observer registration](patterns-behavior.md#observer) a
shared flag within one task. The publisher keeps the flag so it can
skip inactive registrations. The subscriber owns the handle that
disables it. If the publisher also kept the handle, giving up the
last subscriber reference would leave the subscription active.
This excerpt shows the flag and handle. For a registered slot the
library supplies two operations described below.

```finch
class Slot {
    var active: Bool
}

impl Slot {
    func disable() {
        self.active = false
    }
}

class Subscription {
    let slot: Slot
}

impl Subscription {
    func cancel() {
        self.slot.disable()
        self.slot.detach()
    }

    func disable() {
        self.slot.disable()
        self.slot.requestRemoval()
    }
}

impl Drop for Subscription {
    func drop() {
        self.slot.disable()
        self.slot.requestRemoval()
    }
}
```

Give each subscription a fresh slot. Both paths prevent new calls
immediately and let an active handler finish, even during self-cancellation.

- In ordinary code, `cancel()` detaches the registration and releases
  the publisher's claim on the handler before returning. Other references
  follow ordinary ARC rules.
- In `onExit` use `disable()`. Like final release, it requests removal
  without tearing down arbitrary captures inside the exit action.
  Reserve a removal record at registration. The request only marks it
  pending and signals the owning task through a bounded runtime operation.
  Drain pending removals outside exit actions at the next task cleanup
  point, before parking or finishing. Wake a parked owner for cleanup
  without completing its wait. No publisher event is required.

Keep the handler out of the slot's strong graph. For example, use a
weak link to the registry and a stable registration ID. Only ordinary
detachment needs to promote that link. A pending request carries the ID,
never the dying handle. Repeated requests and removal of an absent ID
are harmless. Explicit cancellation still detaches a pending entry.
The standalone flag below has no registry, so both operations do nothing.

```finch
let slot = Slot(active: true)
var first: Subscription? = .some(Subscription(slot: slot))
var backup = first
first = nil
print(slot.active)
backup = nil
print(slot.active)
```

Expect `true` then `false`. Assigning `backup` copies a reference to
the same instance. The last assignment releases its final claim.
If a struct or a saved callback also holds the subscription, the flag
stays active until that claim goes away or someone calls `cancel()`.
A library that needs registration to end at a particular scope exit
should call `disable()` from [`onExit`](scoped.md).

### What the compiler checks

- Permit a hook on a fully initialized class. **Reject** an implementation
  on a struct. A struct can hold a resource class and copy its reference
  normally. This gives one lifetime to the resource across value copies.
- **Reject** `subscription.drop()` and taking `subscription.drop` as a
  bound method. Keep the hook out of ordinary call dispatch. An explicit
  operation like `cancel()` remains an ordinary method.
- Allow access to initialized fields. **Reject** retaining `self`,
  returning it to a registry or capturing it in a closure. In the
  initial design, allow field access through `self` and reject passing
  the dying receiver itself to a helper. The example calls a helper on
  the live `Slot`.
- Apply [the same checks as `onExit`](scoped.md#checking-exit-actions)
  to the hook and its callees, including implicit releases. **Reject**
  a socket flush, a lock acquisition that may park, a child spawn or
  an unverified callback. [Audited queue synchronization](scoped.md#what-the-runtime-can-do-during-cleanup)
  is allowed. Count releases caused by the hook, including field
  replacements. After the hook returns, ordinary field teardown can
  scale with the remaining graph. If an enclosing exit action caused
  the final release, its check includes that teardown too. Keep
  fallible work in an explicit method.
- Initially require [`reaches_cycle`](cycles.md#two-facts-for-the-compiler)
  to be false for the class. Reject an unknown graph conservatively.
  A diagnostic should show the field path that prevented the proof.
  Keep that analysis internal. A library can put the hook on a small
  handle and keep callbacks and cyclic state in a separate owner.

### When the hook runs

On the final strong release, make the instance unavailable to weak
reads, then run its hook once on the owning task with cancellation
masked. Keep the fields alive until the hook returns. Release them
through the ordinary destruction worklist. A failed construction
releases initialized fields without invoking the incomplete object's
hook. Cancellation releases a task's claims and preserves surviving
aliases. A successful `sending` transfer moves the release obligation
with the owner.

When [assignment](memory.md#what-cleanup-sees-during-assignment)
causes final release, the entire replacement is visible before
the displaced object's hook runs. The hook can still read its own
initialized fields.

A reference cycle can keep even a simple subscription alive. If a dead
ring owns the last handle, [finish the sweep](cycles.md#an-acyclic-resource-owned-by-a-cycle)
before running its hook. The time until collection is unbounded.
A strong reference held by a live callback can delay cleanup indefinitely.

### Alternatives considered

| Approach | Benefit | Cost for the subscription |
| --- | --- | --- |
| Restricted `Drop` (chosen) | The handle can escape its creator and clean up after the last alias. | The compiler must check the hook and its storage graph. |
| A library cleanup token holding a closure | Allows one-off cleanup without writing an `impl`. | The token still needs runtime support. The closure can retain its owner and hide a cycle. |
| Only trusted resource classes have hooks | Smallest initial runtime. Ordinary classes can wrap built-in resources. | A pure Finch subscription needs explicit cancellation or an operation with a fixed scope. |

Implement trusted resource classes first. Enable user-defined `Drop`
once the checks and final release path pass the [cleanup tests](plan.md#5-check-isolation-and-abstraction).
See [Swift and Rust](comparisons.md#who-can-run-a-destructor) for
precedents.

## Acceptance tests

Read two lines through aliases. Retain a file inside a returned closure
and check it remains open until the closure and every other alias are
gone. Cancel a read while another alias survives. Close through one
alias and read through the other. Count exactly one native close in
each completed case. Repeat with nested structs and a copied array.

Advance the file before creating two readers. Interleave their reads
through a buffer boundary and check the file's original position.
Retain one reader past the file binding's scope. Test explicit close
with unread buffered data and rejected reader creation on a pipe.

Return a checked-out connection in a struct and in a closure. Verify
both aliases stay usable, the last release returns the connection
once and a second checkout never sees a dirty session. Exercise
cancellation while opening, during commit, and during pool shutdown.
Verify a cyclic holder never causes cleanup inside a collector sweep.
