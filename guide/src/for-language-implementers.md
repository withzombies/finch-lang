# Finch for language implementers

Two customers try to buy the last seat on a flight. Exactly one should
succeed. What has to be true of the compiler, the heap and the scheduler
for this program to work?

```finch
actor Flight {
    var remaining: Int
}

impl Flight {
    func reserve() -> Bool {
        guard self.remaining > 0 else {
            return false
        }
        self.remaining -= 1
        return true
    }
}

func main() {
    let flight = Flight(remaining: 1)
    par let a = flight.reserve()
    par let b = flight.reserve()
    precondition(a != b)
}
```

There are two calls, one allocation for the flight, and no promise about
which customer wins. Both children can hold the same handle. Only one
can execute the body of `reserve` at a time. An atomic read followed by
an atomic write would still let both customers read `1`. The operation
that has to be indivisible is **deciding and selling**.

Finch compiles ahead of time to native code. Tasks have separate stacks
in a shared address space. The compiler decides which references may
cross between tasks, while the runtime keeps those references alive,
queues calls to the actor and parks callers that have to wait. Change
`actor` to `class` and this program fails at compile time. To see why,
we'll follow the decisions in roughly the order the compiler makes them.

## What does a function signature tell you?

The compiler resolves the name, receiver and ordered argument labels.
A programmer can distinguish `lookup(id:)` from `lookup(name:)` at
the call site. Two declarations that differ only in the type of an
argument cannot overload one another. This leaves the type checker a
specific declaration against which to check arguments and infer local
types. Functions declare their parameter and return types.

**How much of a type survives compilation?** Consider a function that
reads a price. The two bodies below do the same work, but the compiler
gets different information at the call sites.

```finch
trait Priced {
    func cents() -> Int
}

struct Fare { let amount: Int }
impl Priced for Fare {
    func cents() -> Int { self.amount }
}

func price<T: Priced>(_ item: T) -> Int { item.cents() }
func priceAny(_ item: any Priced) -> Int { item.cents() }

func main() {
    let fare = Fare(amount: 1250)
    precondition(price(fare) == priceAny(fare))
}
```

For `price(fare)`, [monomorphization](https://github.com/withzombies/finch-lang/blob/main/crates/finch-mir/src/lower_hir/monomorphize.rs)
produces a version for `Fare`. Its field layout and implementation of
`cents` are known. The tradeoff is code size as more concrete types
instantiate the function. This also explains a
[restriction on generic recursion](traits-and-generics.md#recursion-in-generic-code).
Calling `f<T>` recursively at `[T]` can demand an unending sequence of
specializations, even if a runtime counter would eventually stop the calls.

A caller of `priceAny` packages a value with a **witness table**, a
set of operations supplied by the concrete type. The body can call the
slot for `cents` without knowing which type it received. This indirection
lets the same code handle a mixture of types. For `any A & B`, Finch
[builds one witness table](https://github.com/withzombies/finch-lang/blob/main/crates/finch-mir/src/lower_hir/witness.rs)
for the combined requirements. A common ancestor contributes its slots once.

**What can the call do?** An ordinary function may suspend. A caller
can wait for an actor exactly as it waits for a helper to return.
Some contexts need stronger guarantees. For example, if cancellation
triggers cleanup, letting cleanup itself suspend would introduce another
point at which the resource might be abandoned. A
[transitive check](https://github.com/withzombies/finch-lang/blob/main/crates/finch-sema/src/exit_check.rs)
requires bounded, infallible work in `onExit` and `Drop`. It rejects
blocking, suspension, spawning and calls with unknown effects. A wrapper
around a blocking operation inherits the restriction.

## How does heap isolation work?

Imagine copying an array of flights. The array is a value. At first
both copies share a backing buffer. Changing a slot can force a private
copy of the buffer, but each copied slot still points at the **same
flight**. Two tasks that only *read* their respective arrays could
still race inside `reserve`. A separate allocation for each array
would leave the problem intact.

Finch therefore checks the graph of references that a task could
receive. **Isolation is a rule about access to objects.** A task needs
no private address space or special heap allocator to own a mutable
object exclusively.

### Inferring which values can be shared

Finch's [`Send`](isolation-and-sending.md) means concurrent tasks may
use a value. A reader used to Rust may expect separate questions about
moving a value and sharing a reference. Finch uses a single predicate
for sharing, with no second `Sync` bound in Finch code. Exclusive
transfer is checked separately at the point of use.

| Representation of a flight | Why two tasks can or cannot use it |
| --- | --- |
| `class` with `var remaining: Int` | A second reference can read during a write. The class is task-local. |
| `class` with `let seats: Mutex<Int>` | Both references reach the same lock. Check and decrement inside one `withLock`. Other work can overlap. |
| `actor` with `var remaining: Int` | Both references reach a handle. Access to the stored state goes through serialized turns. |

A fixed field alone proves little. If `Booking` has a field
`let flight: Flight`, making `Flight` a mutable class also rules out sharing
`Booking`. Conversely, a pair of immutable types referring to one
another need not be rejected just because a recursive check visits
the same type twice.

The [inference pass](https://github.com/withzombies/finch-lang/blob/main/crates/finch-sema/src/isolation.rs)
solves this as a **greatest fixed point**. Start by treating candidates
as shareable. Remove ordinary classes with mutable or weak fields,
then remove candidates whose stored fields or enum payloads fail the
test. Repeat until nothing changes. A mutually dependent group can
survive if every storage edge is safe. An actor handle ends this
traversal because the actor controls access to its own fields. For a
generic `Box<T>` that stores a `T`, sharing the box requires a
shareable `T`. An unused type parameter carries no such value.

### Transferring an object with aliases

Suppose only one task needs the flight at a time. A mutable class is
enough. The child can update the original allocation and give it back.

```finch
class Flight { var remaining: Int }

func reserve(_ f: Flight) -> Flight {
    if f.remaining > 0 { f.remaining -= 1 }
    return f
}

func dispatch(_ f: Flight) -> Flight {
    par let updated = reserve(move f)
    return updated
}

func main() {
    let flight = Flight(remaining: 1)
    let updated = dispatch(move flight)
    precondition(updated.remaining == 0)
}
```

Why are there two `move`s and none in the declarations? The inner one
gives the child exclusive access. To make that promise, `dispatch` must
itself have received exclusive access. The compiler follows forwarding
calls until those obligations stop changing and publishes them in
[module metadata](modules-and-workspaces.md#ownership-across-module-boundaries).
A caller can therefore be required to change when a helper starts
transferring a parameter, even if its declared signature stays the same.

**Reject** the final read of `alias`. Here the child has already
returned, so what would be wrong with using the old name?

```finch,compile_fail
class Flight { var remaining: Int }
func reserve(_ f: Flight) -> Flight { f }

func main() {
    let flight = Flight(remaining: 1)
    let alias = flight
    par let updated = reserve(move flight)
    print(updated.remaining)
    print(alias.remaining)
}
```

Joining proves the child finished. It says nothing about where the
child put the original object. It could have transferred it again or
returned a different flight. Only the returned binding has the new
ownership guarantee. [Ownership analysis](https://github.com/withzombies/finch-lang/blob/main/crates/finch-sema/src/ownership.rs)
associates each binding with a set of possible origins. Assignment
copies the origin, and a control-flow join takes the union of the
incoming sets. Moving an identity invalidates every sender alias whose
origins overlap it. This can conservatively reject a read through an
alias that pointed elsewhere on one branch. For a moved
value, independent value copies can remain usable. The stricter rule
here concerns shared identity.

## What does sharing cost?

Automatic reference counting (ARC) associates a strong count with each
allocation. A local object with two references can change its count
from 2 to 3 with a relaxed load and store. If two workers did that
simultaneously they could both store 3, losing one retain. A later
release could free the object while one task still uses it.

The [object header](https://github.com/withzombies/finch-lang/blob/main/crates/finch-rt/src/arc/header.rs)
encodes the mode in the sign. For live objects, `+2` means two local
claims and `−2` means two shared claims. Zero means dead. Shared
retains and releases use atomic read-modify-write instructions.
That extra synchronization protects the lifetime of the allocation.
It provides no mutual exclusion for the seat count inside it.

### Which calls change the count?

A call that only reads its argument does not need a claim of its own. The caller already holds the
object and waits until the call returns. So the compiler lends the argument, and eight tasks can read one
object without meeting at its count:

```finch
class Settings { let name: String; let limit: Int }

func allows(_ settings: Settings, _ size: Int) -> Bool { size <= settings.limit }

func main() {
    let settings = Settings(name: "birds", limit: 100)
    precondition(allows(settings, 40))
}
```

The compiler looks at every known function to find out what it keeps. A function that stores or returns its
argument, or changes a buffer in place, takes a claim over. At a call through a closure or a trait
the caller cannot see the function. It lends the closure's captured values or the receiver, which it holds
anyway, and hands the arguments over.

A closure written directly at `withLock`, `sync.withLocks`, `update` or `withPermit` is called once and
only there. The compiler turns it into a function that takes the captured values as further arguments, so
no object is allocated for it, and they can be lent like any others. A closure that gives a captured object
to another task keeps its object, because that has to be empty afterwards.

Many blocks under a lock only read, as in `{ held in (held, held.count) }`. If every result has the guarded
value as it came in, the function returns the reply alone and nothing is stored. Such a block costs as
much as `read()`.

What if a function passes a large text on, and then waits for a client? If the text were lent, it would
stay in memory for the whole wait. So a function also takes a claim over if a call, an allocation or a
loop can follow the place where its parameter ends. Lending never keeps a value for the time of other work.

An object with a [`drop` method](structs-and-classes.md#deterministic-final-cleanup-with-drop), or one
that a `weak` field watches, is handed over whenever the function passes it on. A program sees when
such an object ends, so its end does not move at all.

The verifier checks the finished code. Each borrowed value needs a holder on every path, also on the way
out after an error or a cancellation, and no work may follow the last use of a lent parameter.

### Which objects get a cache line?

A processor changes a count in its own copy of a whole cache line. Suppose
`first` and `second` are two small objects next to each other in memory, and
one task uses each of them. The tasks share nothing, but every retain of
`first` takes the line away from the task that uses `second`. The compiler
therefore looks at [what each new task captures](https://github.com/withzombies/finch-lang/blob/main/crates/finch-mir/src/captured.rs)
and gives such an object 128 bytes with a matching alignment. It marks a
class as a whole. It follows a closure or a boxed trait value back to the
code that makes it, so other closures of the same type stay small. Elements
of a captured array and messages to an actor also stay small. A captured
actor or mutex is such an object too, but not a mutex in a field of one.

A `Mutex` is one object as well. The lock lies between the header and the
value, so a task that has the object has the lock with it. The runtime makes
the lock after the allocation and ends it when the last claim is gone.

### Who owes the next release?

A callback receives a borrowed pointer. It wants to keep that object
after it returns. A second callback receives the same pointer as an
owned result. Which one should increment the count?

The first callback needs a new reference. The second already owns one.
If it increments again, it leaks the original. If the first skips the
increment, the caller can free the object while the callback still uses
it. Both mistakes can start with an aligned pointer and a count of one.

The Rust runtime uses a [`Claim` guard](https://github.com/withzombies/finch-lang/blob/main/crates/finch-rt/src/arc/claim.rs)
to represent one obligation to release. Here is a local object making
a round trip across a raw interface. The caller keeps its original
reference throughout.

| Step | Strong count | Who owes a release |
| --- | ---: | --- |
| Borrow the pointer | 1 | Caller |
| `Claim::retain` keeps a copy | 2 | Caller and guard |
| Clone the guard | 3 | Caller and two guards |
| `into_raw` hands one claim to the interface | 3 | Caller, remaining guard and recipient |
| Drop the remaining guard | 2 | Caller and recipient |
| `Claim::take` adopts the result | 2 | Caller and recipient's guard |
| Drop that guard | 1 | Caller |

The [Kani proof](https://github.com/withzombies/finch-lang/blob/main/crates/finch-rt/src/kani_proofs/claims.rs)
checks the count after each step. It also tries a shared object, a null
pointer and either choice of guard to export. A separate precondition
checks for a live header when the runtime increments a non-null pointer.
The distinction matters. Checking a count can catch a retain after the
count reached zero. Only the handoff tells us which callback needed a
retain in the first place.

### Why publication has an order

Consider moving a private flight that contains a string the caller
also holds. The flight changes owners. The string buffer may now have
owners on two workers. Deciding the counting mode once for the whole
object would either miss the string or impose shared counting on
private state.

By this point the compiler has lowered the typed program into its
mid-level intermediate representation (MIR), a graph of basic blocks
with explicit branches and ownership operations. The
[handoff pass](https://github.com/withzombies/finch-lang/blob/main/crates/finch-mir/src/passes/handoff.rs)
orders the work at a task boundary.

1. Put a moved root in an outgoing slot. This keeps it alive while
   redundant sender aliases are released.
2. When cyclic storage may be involved, drain the sender's pending
   cycle candidates. The sender must finish inspecting its private
   graph before a different task can change it.
3. For a shared copy, promote the reachable local graph to shared
   counting. For an exclusive transfer, the compiler can promote just
   the shareable descendants and leave private nodes local.
4. Only now can the receiving task start using the payload.

An actor handle starts shared. Its private state can still have a single
owner. Say a new actor receives two linked nodes via `move`. Promoting
both nodes would hide their ring from the local collector. Finch promotes
the shareable objects behind the nodes and keeps the private links local.
It drains pending checks before another task can enter the actor. The
same distinction matters when a child consumes a closure or gives a
private object back to its parent as an error.

A copy-on-write buffer can take the reverse
path at a mutation site where Finch establishes exclusive, unpinned
access. The buffer can return to local counting. Any object stored
inside it may still have owners elsewhere, so each child keeps its
own counting mode.

Consider a node that stores a dictionary whose keys point back to
nodes. **Sharing** requires the key *and* the value to be safe to share.
**Cycle detection** needs to follow the buffer if *either* can lead
back. Reversing either rule can promote private data or leave a ring
alive. The compiler puts both facts in the element operations it emits.
The runtime uses those facts when it allocates a buffer or copies one.
If the dictionary is the last outside handle to a ring, releasing that
handle can make the buffer itself a cycle candidate.

## How can reference counting reclaim cycles?

Suppose `A` points to `B` and `B` points back to `A`. Discard the last
client reference to `A`. Neither strong count reaches zero. Ordinary
ARC has no reason to destroy either object. Finch asks two different
questions at two different times.

### Can this kind of object form a cycle?

At compile time the vertices are **types**. A strong stored reference
adds an edge. A [`weak var`](structs-and-classes.md#breaking-reference-cycles-with-weak-var)
does not keep its target alive and contributes no strong edge. The
compiler finds strongly connected components, groups in which each
vertex can reach every other. A component with multiple types, or a
type with an edge back to itself, admits a cycle.

Suppose `Index` owns the head of a list of `Node`s and each `Node` can
point to another `Node`. There is no link back to `Index`. A node can
*belong to* a cycle. The index can only *reach* one. The distinction
lets the runtime skip recording the index as a possible cycle member,
while a handoff of the index still has to account for its descendants.

Finch repeats the analysis on concrete layouts. A field of type `T` in
`Cell<T>` can close a cycle when `T` is an owner of that cell. A stored
closure or an `any` value can hide the return edge. Suppose a cell stores
a callback that captures the cell. A client can keep either the cell or
the callback alive. Releasing the last client of **either** allocation
must make the cycle eligible for another collection.

A class with [a user-defined `Drop`](structs-and-classes.md#deterministic-final-cleanup-with-drop)
must be proven unable to reach a strong cycle. Otherwise its cleanup
could run while other members of the same group were being dismantled.
Acyclic resources can still be owned *by* a cycle. The direction of
the edge matters.

### Is this particular cycle still in use?

At runtime the vertices are **allocations**. A nonfinal release of
a potentially cyclic local object makes it a candidate. For
[Bacon–Rajan trial deletion](https://github.com/withzombies/finch-lang/blob/main/crates/finch-rt/src/arc/cycles.rs),
the collector walks from candidates and makes scratch copies of
counts. It subtracts one for every internal strong edge it visits.
The remainder measures support from outside the trial graph.

| Owners of `A → B → A` | Real counts (A, B) | Trial counts (A, B) |
| --- | --- | --- |
| Just the two links | (1, 1) | (0, 0) |
| One client also holds A | (2, 1) | (1, 0) |

The second row explains why zero alone cannot decide the result.
`B` has a trial count of zero, but the client can reach it through
`A`. The collector marks everything reachable from a positive trial
count as live. In the first row no such starting point exists. The
remaining group can be reclaimed.

**When should a task try this?** Imagine building a linked list by
prepending one node at a time. Moving the head drops the old binding,
but the new node still points to the entire list. Scanning after every
128 candidates would walk the same tail over and over. Finch starts at
128 and raises the next threshold to at least a quarter of the live
nodes visited on the last pass. The work to grow a live chain is then
spread across progressively larger batches. A pass that finds mostly
garbage can lower the threshold again.

Each task has its own candidates. Otherwise a worker switching tasks
could trace another task's partially updated graph. The child drains
its list before publishing completion. During this last pass a returned
object is still rooted by the result, even if the parent will run on
a different worker.

The local walk stops at shared objects. Before freeing any member of
a dead group, the runtime invalidates weak references to the entire
group. Releases to outside objects run after the sweep, so a final
release of an acyclic resource can run its cleanup outside the
collector. A possible cycle gives no deadline for cleanup. Use a
[managed operation](stdlib/resource-lifetimes.md) when the end of
a resource's lifetime is part of the program's behavior.

### What if other tasks can reach the group?

Two actors can each keep a handle to the other. Two shared objects can do
the same through mutexes. Other workers may use and change them during the
search, so the rules of the local collector do not hold. The
[shared collector](https://github.com/withzombies/finch-lang/blob/main/crates/finch-rt/src/arc/actors.rs)
stops no task. It may read something that is out of date, but it has to
hear of the change before it frees anything.

**Where does the search start?** Fields of a shared object never change,
except inside a mutex or an actor. So every cycle passes through one of
these. The runtime keeps a [table](https://github.com/withzombies/finch-lang/blob/main/crates/finch-rt/src/arc/actors/roots.rs)
of those whose type can be part of a cycle. A mutex enters it when it is first
shared, an actor with its first call. An entry is no claim. The last release
takes it out before it frees anything.

**When may it read a field?** A mutex must be free and an actor idle. The
search leaves a note there and reads. It does not lock the object. Whoever
uses the object next finds the note and reports to the search before it goes
on. If the object is busy, a task is using it, and it counts as live.

**What does a report mean?** The object that was reported is live, with all
that the search has *read* it to lead to. The fields of today would be wrong:

| Step | Count of `x` | What the search knows |
| --- | --- | --- |
| The search reads that mutex `a` leads to `x` | 1 | One claim, from `a` |
| A task locks `a` and moves `x` into a local variable | 1 | `a` was reported |
| The search compares the counts | 1 | The claim from `a` still explains the count |

`x` looks dead, and `a` does not lead there any more. `a` may even be freed
by now. The report of `a` saves `x`, because the search has written down
that `a` led to it.

**When is a group dead?** The claims from inside the group must explain the
whole count of each member. During the last comparison, a task that takes a
new reference to a member reports that too, also through a weak reference.
Nobody has reported a member at the end, so no task has one and none can get
one. Everything else stays, and the dead groups are still freed.

**Who does the work?** The search runs in slices of a millisecond, at points
where a task could yield anyway. It uses about a hundredth of the running
time. That is not enough for a program that makes cycles all the time. So
there is a limit, and a task that adds a mutex or an actor above it pays for
a part of the search:

- The limit is twice the number that the last search left alive, or 2,048 more
  than that number if this is higher. It also rises if they lead to many objects.
  A program whose live mutexes grow needs one search each time their number
  doubles.
- A dead mutex or actor counts until its memory is free again.
- For each 64 entries above the limit, the task pays for a part of the search.
  The last search shows how many steps that is. The payments of all tasks stand
  in a row, and a task goes on when the steps up to its own are done. It does
  them itself, or waits while another task does. Either way, other tasks run
  after each millisecond.
- It stops as soon as it is cancelled or its deadline has passed.
- When another task waits for a mutex or an actor that it has, it pays later.
  Above twice the limit it cannot put that off any more, and the other task
  waits a little longer.

Why steps and not milliseconds? We tried time first. On a busy computer, eight
tasks paid for their time while the searching thread did not run, and a million
dead objects piled up. With steps there were never more than fifteen thousand
in the same program.

In a program where eight tasks make nothing but cycles, the longest time for
one new cycle was 17 milliseconds. The computer was busy with other work, and
the same program took up to 14 milliseconds there before tasks had to pay.

Streams are not part of this. If a stored stream refers back to its owner,
the group is not reclaimed yet.

## How do failure and cancellation reach native code?

What should happen if a child fails and nobody ever reads its result?
The location of `?` answers that question. Here the inner child
propagates a failure. The outer child returns the resulting enum as
ordinary data.

```finch
import tasks

enum BookingError { case soldOut }

func reject() -> Result<Int, BookingError> { .err(.soldOut) }

func attempt() -> Result<Int, BookingError> {
    par let unread = reject()?
    return .ok(99)
}

func main() {
    let result = tasks.withPool(limit: 1) {
        par let outer = attempt()
        return outer
    }
    guard case .err(.soldOut) = result else {
        precondition(false)
        return
    }
}
```

Why doesn't `.ok(99)` win? The child runs the `?` as part of its
initializer. On error it signals its scope, which closes admission
and requests sibling cancellation. A parent reading a binding joins
that child and caches the result. A parent leaving the scope must
drain the children it never read, even on an early return. The
propagated error therefore reaches `attempt` either way. Remove
the inner `?` and the child successfully produces a `Result` value
that the parent is free to ignore.

There is a second problem here. The outer child can hold the only
available pool slot. Waiting for a second slot to start `reject`
would leave the parent waiting on itself. Finch can run the inner
initializer [inline](https://github.com/withzombies/finch-lang/blob/main/crates/finch-rt/src/scope/owned_par.rs)
when admission would stall. It still owes the same error handling
and cleanup.

### Three ways to leave a call

A native caller needs to distinguish a value from a request to change
control flow. For cancellable or fallible MIR functions, the
[calling convention](https://github.com/withzombies/finch-lang/blob/main/crates/finch-codegen/src/abi.rs)
passes an outcome pointer and returns a status byte. A 16-byte header
precedes the payload. A direct function with neither cancellation nor
an error exit can use the simpler native return convention.

| Status | Meaning in this example |
| --- | --- |
| 0, normal | `reject` returned an initialized enum. Its tag happens to be `.err`. |
| 1, propagated error | The child initializer inspected that tag and applied `?`. Its scope now owns the error. |
| 2, interruption | A waiting parent can be interrupted to handle the failure. The interruption can identify the scope that must consume it. |

A call takes one of these exits. A parent already draining the scope
can discover the error directly, without an interrupt. After draining,
`attempt` returns `.err(.soldOut)`
as a normal value to its own caller. The outer initializer has no `?`.

One field in that header belongs to the caller. Suppose a child can
return a tuple of three `Int` values, while its parent returns one `Int`.
Both can propagate an eight-byte error. The child needs 24 bytes of
payload space and the parent needs eight. On error, Finch forwards the
status, flags, scope ID and error bytes. The parent keeps its own
capacity. On cancellation it keeps the same capacity and copies no
payload. Copying the whole header would make the parent later ask the
allocator to free an eight-byte payload as if it held 24 bytes.

The [layout checks](https://github.com/withzombies/finch-lang/blob/main/crates/finch-codegen/src/kani_proofs.rs)
ask which bytes should cross that boundary for arbitrary return sizes.
A [native test](https://github.com/withzombies/finch-lang/blob/main/crates/finch-codegen/tests/native_exec.rs)
also runs all three exits and compares each heap record's capacity at
release with its original allocation. Equal-sized test values used to
hide this bug.

### Why verify MIR before generating machine code?

Imagine a cancellation request arriving as a semaphore grants a
permit. The grant has already reduced the available count. If the
next instruction checks cancellation and exits, nobody puts the permit
back. A correct lowering first arms the release, then allows cancellation
to take the cleanup path. A [dataflow verifier](https://github.com/withzombies/finch-lang/blob/main/crates/finch-mir/src/verify.rs)
checks these obligations across control-flow edges before Cranelift
emits native objects. Checking here catches a mistake while the compiler
still knows what an acquisition and a cleanup action mean.

### How does an executable know its runtime matches?

A compiled program and the runtime must agree on field offsets, calling
conventions and who releases each value. Consider the two ownership
flags on a collection element. An older runtime expects a shorter
record. A dictionary stores two element records side by side, so the
runtime could read the second one at the wrong address even if every
function name matched.

Finch includes the ABI version in cached metadata and in the native
entry symbol that a regular executable imports. The compiler checks
the runtime archive before linking. The linker can also catch an old
object file asking for a different entry symbol. This costs no extra
instructions when the program runs. An embedder that bypasses the
Finch entry point must keep the object files and runtime in sync.

### How does a small program stay small?

The runtime archive holds the native part of the whole standard library,
such as TLS and compression. The linker drops what the program cannot
reach, in both profiles. On macOS arm64 that takes a program that prints
one line from 11.5 to 1.2 MB, and linking it takes less time too.

One table has no visible user. For each instruction that can trap, the
compiler records the source line, and the runtime searches for that table
only when a program is about to stop. Left alone, the macOS linker drops it,
and every trap loses its line. So on macOS the table carries a mark saying
that it lives as long as the functions it describes. On Linux the runtime names the
start and the end of the table, and that keeps it.

## What moves between workers?

A task is the unit of work a Finch programmer starts. A worker is an
OS thread that runs one task at a time. If a task parks, its registers
and stack tell the runtime how to resume it. The worker can run a
different task during the wait. This is the basis of Finch's M:N
scheduler.

[Each worker has two queues](https://github.com/withzombies/finch-lang/blob/main/crates/finch-rt/src/sched/worker.rs).
Another worker can steal a task that has never started. It has no stack
yet. The worker that first runs it supplies one, so a long queue costs
little memory. Once a task
starts, a later wakeup makes it runnable on its original worker.
This lets an active task keep thread-affine state across a wait.
There is a cost. A worker stuck in a foreign call can delay its
already-started peers. The runtime can hand off execution capacity
and make unstarted work available to a spare worker. A spare cannot
resume a pinned continuation.

### Which worker starts a new task?

The first run decides where a task stays, so this is the only moment to keep
the workers even. Without a rule, the worker of an accept loop is nearly always
the first that is free. In a test with eight workers it kept 43 of 50 tasks
that started 2 ms apart. Queue lengths did not show it, because nearly all of
those tasks were waiting.

Each worker therefore counts its live tasks, which are those that have started
there and have not ended. That alone is not enough, because the same number of
tasks can mean very different work. In a test each worker had about 110 tasks
that waited for HTTP clients. Next to them a lead of 14 tasks looked small, and
one worker of ten started 23 of 50 video connections.

So each worker also counts its busy tasks. A task is busy if it ran in two
windows of 100 ms, one after the other. A new task counts at once and until the
end of the next window. A timer that fires once a second is never busy, and one
that fires every 20 ms always is.

Before a worker starts another task, it compares both counts with those of
every free worker. A worker is free if it runs no task at that moment and can
get an execution permit. A long calculation or a blocking call makes it
occupied. [Two small functions](https://github.com/withzombies/finch-lang/blob/main/crates/finch-rt/src/sched/worker/spread.rs)
decide. First they compare the weights. A busy task weighs one, and so do 64
quiet ones together. If the weights are about even, they compare the live tasks.
Both comparisons use the same margin:

| This worker owns | A free worker owns | Who starts the task? |
| --- | --- | --- |
| 1 | 0 | This one. A parent and its short child stay together. |
| 2 | 0 | The free one |
| 57 | 50 | This one. The margin is one task and an eighth of the smaller count. |
| 58 | 50 | The free one |

Quiet tasks need some weight, or the worker with the most of them could collect
all others too. A limit on the live tasks alone does harm. The worker of a task
that starts 1,000 others is occupied meanwhile and gets few of them. With such
a limit it then got 43 of the next 50 busy tasks.

The runtime does not move tasks later, and it cannot know what a new task will
do. If 50 tasks start at once and one of them then works harder than the rest,
it keeps its neighbors. If many tasks on one worker end, new ones fill it up again.

There is no shared counter. Only its own worker writes a count, and a worker
with one live task or none does not look at the others at all. A switch between
tasks reads the clock as often as before, and it changes the count of busy
tasks only when a task runs for the first time in a window.

A worker that leaves a task to another one may go to sleep. First it announces
that, looks at the queues again and wakes the emptier worker if that one is
asleep. [A test](https://github.com/withzombies/finch-lang/blob/main/crates/finch-rt/src/sched/worker/idle_tests.rs)
goes through the possible orders of these steps for two and three workers and
checks that no task stays behind.

The tasks of a parallel stream are an exception. They hand every item to each
other, and on different threads each item can cost a wake. They start next to
each other until a call takes more than 100 µs. After that, new stage workers
follow the rule above, and those that started together part.

### What does a task wait for?

Take a task that needs more bytes from a socket. The runtime arranges
a wakeup with a reactor, a thread that waits for I/O events and timers.
It uses kqueue on macOS and io_uring with an epoll fallback on Linux.
The task can park until there is progress to make. A computation that
never asks for I/O also needs to yield occasionally. Compiler-inserted
poll points, including at loop backedges, let a running task notice
requests for cancellation or a turn for another task. A loop loads one
[word of its task](https://github.com/withzombies/finch-lang/blob/main/crates/finch-rt/src/sched/requests.rs)
in each round and calls the runtime only if somebody has set a bit in it.

A recursion such as `fib` has no loop. It does ask at each call whether
its frame still fits on the stack. A cancellation raises the task's
floor above every address, so this check fails. The slow path then
finds the cancellation, releases the arguments of the call and returns
the cancelled status. [Go stopped its goroutines this way](https://github.com/golang/go/blob/go1.23.0/src/runtime/preempt.go)
before it used signals. The usual path does not get longer.

For the two calls to `reserve`, a caller may wait for another actor
turn. An actor method keeps the turn even while its task is parked.
A slow network call inside the method therefore releases a worker
but keeps every other request to that flight waiting. For expensive
price lookups, a [shareable class](choosing-a-type.md) can run the
lookups concurrently and send the final purchase decision to a small
actor, or hold a mutex only for that decision.

Each actor has room for 64 waiting requests. Further callers wait for
admission, applying backpressure to producers. At admission and at turn
selection the oldest live waiter goes first, skipping cancellations.

### The other kind of cycle

Suppose a task holds a turn on actor A and needs a turn on B. A second
task holds B and needs A. Strong counts could look entirely normal,
yet neither task can finish. Here the useful graph has **tasks** as
vertices. An edge means one task requires another to make progress.

Finch's [wait graph](https://github.com/withzombies/finch-lang/blob/main/crates/finch-rt/src/sync/actor/waits.rs)
tracks mandatory dependencies, including joins. A timer or a child
that can still fail and cancel its siblings can provide another way
out. An unknown wait ends the search. A proven cycle reports the call
sites and traps. This check deliberately leaves some hangs undiagnosed.
The memory collector answers who keeps an object alive. The wait graph
answers who has to run next.

## How do stacks grow, and which tail calls disappear?

A task starts with 64 KiB of usable virtual address space plus a guard
page. At 5,000 tasks that is about 313 MiB of usable stack reservation.
Physical pages are touched as needed. Giving every task enough initial
space for the deepest call in the program would multiply that cost
by the number of tasks, even if most were waiting in shallow calls.

### Why link segments?

Consider a caller that reserves space for a large return value and
passes the address to a callee. The callee goes deeper and the task
runs out of space. Copying all the frames elsewhere would invalidate
the address. Repairing it would require finding every such pointer,
including hidden result pointers, register spills and pointers passed
to native code. This problem exists even if the source language never
lets a programmer take the address of a local.

The [backend measures frames](https://github.com/withzombies/finch-lang/blob/main/crates/finch-codegen/src/lower/stack.rs)
after register allocation, when spills and saved registers are known.
A check can cover a bounded chain of calls. When space is short, Finch
enters the callee on another guarded segment.

![A callee on the extension writes to a result slot on the original segment before returning to the suspended caller.](images/linked-stack.svg)

The first segment stays mapped even if the callee suspends. No live
frame needs copying. An [escape analysis](https://github.com/withzombies/finch-lang/blob/main/crates/finch-codegen/src/lower/captures.rs)
can keep a mutable scalar and a closure environment pointing to it in
the caller's frame when every use stays within its lifetime. Stable
addresses solve only half the problem. A closure saved for use after
the function returns would still point into a dead frame.

The awkward case for linking is a loop just below the segment boundary.
Each iteration calls a function that barely crosses it and returns.
This **hot split** can turn a cheap call into repeated mapping and
unmapping. A worker [caches two empty 128 KiB extensions](https://github.com/withzombies/finch-lang/blob/main/crates/finch-rt/src/sched/segments.rs)
for reuse. Reuse saves the allocation work. Each crossing still switches
stacks. Oversized frames can require larger segments. The checks cover
Finch call boundaries, so arbitrary native recursion has its own limits.

### When can a task disappear along with the frame?

```finch
func gcd(_ a: Int, _ b: Int) -> Int {
    if b == 0 { return a }
    par let rest = gcd(b, a % b)
    return rest
}

func main() {
    precondition(gcd(48, 18) == 6)
}
```

Each parent would have nothing left to do except wait and forward
one answer. Growing a stack would help a sequential recursion, but a
literal implementation of this program would also create a chain of
parked tasks. Finch preserves the first child, including admission
and joining. The child computes the rest in a loop with cancellation
checks.

| Execution | Old arguments | Next arguments |
| --- | --- | --- |
| Caller starts a child | (48, 18) | (18, 12) |
| Child iterates | (18, 12) | (12, 6) |
| Child iterates | (12, 6) | (6, 0) |
| Child returns | (6, 0) | Answer 6 |

Both next arguments have to be computed from the old pair. Assigning
`a = b` first would turn `a % b` into `b % b`. For a direct
`return gcd(b, a % b)`, the whole loop runs in the current task.

Two passes do this. The [`par let` rule](https://github.com/withzombies/finch-lang/blob/main/crates/finch-mir/src/lower_hir/tail.rs)
accepts nongeneric free functions with scalar arguments and a restricted
prefix of tests and arithmetic. The [ordinary call rule](https://github.com/withzombies/finch-lang/blob/main/crates/finch-mir/src/passes/tail_loop.rs)
works on MIR and does not look at argument types. It follows the success
path after the call and checks that the function returns the same value.
Splitting a `Result` with `?` and rebuilding it with `.ok(r)` passes that
check. Swapping the two cases does not.

The second pass runs before ownership operations are inserted, so the
later pass releases each old argument where the loop overwrites it. That
release now happens before the function returns. If a `Drop` hook could
notice, the call stays. Closures stay too, since one may point into the
frame that the next turn reuses. Mutual recursion falls outside both rules.
A general program cannot rely on constant-space tail calls.

### Can a waiting parent lend its stack?

A parent that must add one to the answer needs its frame. It does not need
a second stack. If a child is the last one started before a wait, the
compiler asks the runtime for permission to call it directly. For a
`scope.spawn` that ends a `withScope` body, the runtime holds the child back
until the scope drains, so no worker can take it first. A parent
that reaches a wait can also claim a child that no worker has started.
The worker and the parent settle this under the scope lock, and the loser
leaves the child alone.

Generated code makes the call, so stack checks still work and no Rust
frame sits below Finch code. The parent claims a child only if its scoped
values, deadline and cancellation mask match those at launch and no pool
applies. Otherwise a worker runs it. Cancelling a claimed child targets
its scope. It must not mark the parent's whole task as cancelled.

## Who polls a Rust future?

In [Finch Agent](https://github.com/withzombies/finch-lang/tree/main/examples/finch_agent)
a call to `view.nextInput()` can spend minutes waiting for a key.
The Rust side exposes an `async fn`. Calling it creates a **future**,
an object that holds the state needed to continue. Rust's `poll`
either produces `Ready(value)` or returns `Pending` after arranging a
notification through a `Waker`. Someone must call `poll` again when
that notification arrives. Finch takes that responsibility for the
imported future.

Three guarantees make this possible.

- **The arguments stay put.** A future borrowing text from the caller
  can keep that borrow across `.await`. The call remains live on the
  Finch stack until the wrapper finishes with the future.
- **The future stays put.** The [generated wrapper](https://github.com/withzombies/finch-lang/blob/main/crates/finch-bindgen/src/future_slot.rs)
  allocates the future once and polls it through a pinned reference.
  Rust can keep pointers into the future's own state across suspensions.
- **The worker stays the same.** A future may keep a Rust `Rc` across
  `.await`. Another thread may send a wakeup, but it never receives
  the future itself. This is why the imported future can be `!Send`.

### A wakeup that arrives too early

The [two-call example](rust-futures.md#try-two-calls) deliberately
wakes itself *inside* its first poll and then returns `Pending`.
If the runtime registered the wait after the poll, the only wakeup
could be lost. The [actual polling loop](https://github.com/withzombies/finch-lang/blob/main/crates/finch-rt/src/ffi/future.rs)
handles both early and late notifications.

1. The task registers a wait, say generation 7. Its
   [`Waker`](https://github.com/withzombies/finch-lang/blob/main/crates/finch-bindgen/src/future_poll.rs)
   carries a callback, a task ID and that generation.
2. Rust polls on the worker's native stack. The wake for 7 marks the
   wait as notified. The poll returns `Pending`.
3. Back on the green stack, parking consumes the notification without
   sleeping. The task can yield for fairness. Another task can now use
   the worker's native stack.
4. The next poll uses generation 8. A delayed copy of the wake for 7
   cannot complete this new wait. `Ready` delivers the answer.

If cancellation wins while the future is pending, the bridge calls
the wrapper in cancellation mode. It drops the future in place on
the owner before releasing the borrowed arguments. It never polls
the cancelled future again.

A `poll` that waits synchronously for a key would still block the
worker. The [`finch-runtime` crate](rust-runtime.md) gives Rust
adapters access to Finch timers and a bounded pool for blocking
operations. A [Tokio-dependent crate](rust-futures.md#when-the-crate-needs-tokio)
can use Tokio's drivers for notifications while Finch continues to
poll the imported future. For a Rust object deliberately shared
between tasks, [the handle rules](rust-values.md) are stricter.
Selecting `send_types` requires Rust `Send + Sync`, and exposing
mutable or consuming operations can still require exclusive transfer.

### Would we catch a stale wakeup?

Imagine a task with ID 42. It waits twice, first with generation 7 and
then with generation 8. The callback needs two numbers because the task
ID stays the same across both waits.

| Notification | While waiting for generation 8 |
| --- | --- |
| Task 42, generation 7 | Ignore the late notification. |
| Task 42, generation 8 | Make this wait ready. |
| Task 42, generation 42 | Ignore it. No such wait is active. |

The last row looks contrived. It describes an easy mistake in the Rust
adapter. Both fields fit in a `u64`. Copying the task ID into the generation
field compiles, and a test that uses 1 for both numbers can still pass.

The [Kani harness](https://github.com/withzombies/finch-lang/blob/main/crates/finch-bindgen/src/kani_proofs.rs)
uses symbolic IDs and calls the actual adapter. It lets a small future
finish, suspend and resume, or be cancelled. It keeps the wakers, drops
the future, then wakes each one and records the pair it delivers. Two
questions matter here.

- **Can the interesting case occur?** A `cover!` goal requires an execution
  where the second wait has a different, nonzero generation.
- **Does the adapter preserve the right number?** An assertion checks each
  recorded generation against the one the caller supplied for that poll.

Try breaking just that assignment in a temporary copy. With Kani installed,
run this from the repository root.

```sh
python3 -I scripts/kani_mutations.py --case future-wrong-wait-generation
```

The [runner](https://github.com/withzombies/finch-lang/blob/main/scripts/kani_mutations.py)
checks the original, changes the assignment, then restores it and checks
again. The middle run must fail with `waker lost the wait generation`.
A compiler error or timeout leaves the question open.

This proof follows one future through at most two visits to its adapter.
It checks what the callback sends. Whether a real worker parks, wakes
and drains a cancelled task is a separate question for the
[native runtime tests](https://github.com/withzombies/finch-lang/blob/main/docs/verification-report.md#how-to-read-a-kani-result).
