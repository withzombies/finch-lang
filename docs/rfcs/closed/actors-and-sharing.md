# RFC — Actors and caller-side `move` in Finch

**Status** — Implemented. See [isolation and ownership](../../../guide/src/isolation-and-sending.md)
and [actor turns](../../../guide/src/actors-locks-and-cleanup.md). Actors
serialize calls through suspension. Fixed, shareable class storage permits
concurrent access. The compiler checks explicit moves through helpers,
aliases and captures. An unresolved ownership requirement rejects the
handoff, including a conversion to a plain callback that could hide it.

The [semantic tests](../../../crates/finch-sema/tests/actors_and_moves.rs) and
[native regressions](../../../crates/finchc/tests/ergo_compiler_e2e.rs) cover
exclusive transfers, actor turns, a one-worker pool, cancellation, and
destruction of unread child results. Kani and Miri exercise the child
payload handoff. In the design record below, *today* describes
`1a4f209` and *proposed* describes the implemented rules. The archiver
appendix records a design sketch. See the [running project](../../../examples/web_archiver)
for its current implementation.

## Summary

A booking desk has one seat left. Two customers ask for it at the same
time. The desk needs one answer for each customer and exactly one sale.

This proposal lets the programmer write `book(flight)` whether one task
owns the flight or many tasks share it. The declaration of `Flight` says
how the seat count is protected. A caller that gives up the flight writes
`book(move flight)`. A child can give it back in an ordinary return
value. A parent that needs the flight even when the sale fails can
[ask for both the flight and the outcome](#returning-the-flight-even-when-the-sale-fails).

| Decision | Finch today | Proposed Finch |
| --- | --- | --- |
| Give each caller its own copy | `struct` | Keep `struct`. |
| Give two names to the same object | `class` stays in one task. | Keep `class`. Allow sharing when the compiler proves it safe. |
| Let many tasks update one object, one request at a time | Put the object behind `Service<Flight>`. | Declare `actor Flight`. Clients pass a `Flight`. |
| Hand the object to a new owner | The function declares `sending Flight`. | The caller writes `move flight`. The parameter is `Flight`. |
| Get the same private object back from a child | Finch rejects handing this private flight to a child with `par let`. | Return `(Flight, Bool)`. Bind the result with `let (flight, sold) = attempt`. |

**Proposed change.** Add `actor`, infer which classes are safe to share
and replace `sending` with caller-side `move`. Keep ordinary functions,
structured child tasks and `Service` for resources that need explicit
startup and shutdown.

**Scope.** This RFC can stand on its own with Finch’s current mutexes.
[Noncopyable types](noncopyable-types.md) considers a separate change
to which values a program can copy.

## Contents

1. [Why a single counter is tricky](#motivation)
2. [How Finch works today](#how-finch-works-today)
3. [How programs would change](#how-programs-would-change), including [getting ownership back](#getting-the-flight-back)
4. [How to keep slow calls from holding up other clients](#when-one-slow-call-holds-up-everyone)
5. [The real web archiver](#the-web-archiver)
6. [Language rules](#language-rules), including [mailbox order](#which-request-goes-next) and [deadlocks](#when-a-wait-is-a-deadlock)
7. [Compiler and runtime work](#compiler-and-runtime-work), including [actor lifetimes](#5-manage-the-lifetime-of-actor-state)
8. [Tradeoffs and alternatives](#tradeoffs-and-alternatives)
9. [Evidence and acceptance tests](#evidence-and-acceptance-tests)
10. [Appendix with the crawler changes](#appendix)

## Motivation

A **task** is a piece of a program that Finch can schedule independently.
Two tasks can take turns on one processor or run on different processors.
Both arrangements can produce this sequence.

| Step | Desk A | Desk B | Seats stored |
| --- | --- | --- | --- |
| 1 | Reads 1 | | 1 |
| 2 | | Reads 1 | 1 |
| 3 | Writes 0 and confirms a sale | | 0 |
| 4 | | Writes 0 and confirms a sale | 0 |

Each desk used the 1 it read to calculate `1 - 1`. The final count
looks right. Two people have tickets.

An **atomic** read or write happens as one indivisible step. Even if
every row in the table is atomic, the sequence is possible. The operation
that must stay together is **check availability, take a seat and report
success**. A second booking must wait until the first decision is complete.

Finch can already enforce that order. The design question is how much of
the program must change when a second desk opens.

## How Finch works today

### One desk

A `struct` gives each caller a value it can copy. A `class` gives the
caller a **reference**, a way to reach one particular object. Two names
for that object are **aliases**. Both see the same changes.

`impl Flight` groups the operations on a flight. Inside a method,
`self` is that flight. A `let` binding fixes which object a name refers
to. Its `var remaining` field can still change.

```finch
class Flight {
    var remaining: Int
}

impl Flight {
    func reserve() -> Flight? {
        if self.remaining == 0 { return nil }
        self.remaining -= 1
        return .some(self)
    }

    func seatsLeft() -> Int { self.remaining }
}

func book(_ flight: Flight) -> Flight? {
    flight.reserve()
}

func main() {
    let flight = Flight(remaining: 1)
    let first = book(flight)
    let second = book(flight)

    print(first.isSome)          // true
    print(second.isSome)         // false
    print(flight.seatsLeft())    // 0
}
```

**What does `book` return?** The `_` lets the caller write `book(flight)`.
Finch returns the last expression of a function, so `book` returns exactly
what `flight.reserve()` returns. Its type, `Flight?`, is short for
[`Optional<Flight>`](../../../guide/src/stdlib/option-and-result.md).

| Call | Seats before | What `reserve()` does | Result of `book` | `.isSome` |
| --- | --- | --- | --- | --- |
| First | 1 | Takes the seat | `.some(self)`, containing the flight | `true` |
| Second | 0 | Leaves the count alone | `nil`, an empty optional | `false` |

`.isSome` reads the result of that particular attempt. It never books
another seat. Both callers could read `seatsLeft() == 0` afterward, so
the final count alone cannot tell them who got the seat.

### Two desks

`par let` starts a child task. Reading its result waits for it to finish.
Here the two children both try to reserve the last seat.

```finch,compile_fail
class Flight {
    var remaining: Int
}

impl Flight {
    func reserve() -> Flight? {
        if self.remaining == 0 { return nil }
        self.remaining -= 1
        return .some(self)
    }

    func seatsLeft() -> Int { self.remaining }
}

func book(_ flight: Flight) -> Flight? {
    flight.reserve()
}

func main() {
    let flight = Flight(remaining: 1)
    par let bookingA = book(flight)
    par let bookingB = book(flight)

    let soldA = bookingA.isSome
    let soldB = bookingB.isSome
    precondition(soldA != soldB)
    precondition(flight.seatsLeft() == 0)
    print("One booking")
}
```

**Reject today** with `E0421`. Both children would have direct access to
the same mutable field. Finch currently keeps every user-defined class
local to one task, even a class with only fixed integer fields.

### The booking service today

The usual solution is a `Service<Flight>`. One task owns the flight.
Clients submit work through a queue called a **mailbox**. The owner
finishes one request before taking another.

`scope.serve` starts the owner. The factory returns `.ok` with the initial
flight. `Never` means the factory has no error value to return. Startup
itself can still fail, so `?` forwards that failure out of the scope.

```finch
class Flight {
    var remaining: Int
}

impl Flight {
    func reserve() -> Flight? {
        if self.remaining == 0 { return nil }
        self.remaining -= 1
        return .some(self)
    }

    func seatsLeft() -> Int { self.remaining }
}

func book(_ flight: Flight) -> Flight? {
    flight.reserve()
}

func requestSeat(_ owner: Service<Flight>) -> Result<Bool, ServiceError> {
    owner.call { flight in
        let booking = book(flight)
        return booking.isSome
    }
}

func main() {
    let started: Result<Void, StartupError<Never>> = withScope { scope in
        let owner = Service<Flight>()
        scope.serve(owner) { .ok(Flight(remaining: 1)) }?

        par let a = requestSeat(owner)
        par let b = requestSeat(owner)
        precondition(a.isOk && b.isOk)
        precondition(a.ok() != b.ok())
        print("One booking")
        return .ok(())
    }
    precondition(started.isOk)
}
```

The service owns a private class. Its `Flight?` result could contain a
reference to that class, so the owner checks `booking.isSome` and sends
just the Boolean back. `.ok(true)` means a sale. `.ok(false)` means
the flight was full. A service error means the caller did not get a
normal reply. The first `precondition` checks for two replies. The
second compares their answers.

The program starts the owner with `scope.serve` inside `withScope`.
A **scope** keeps a group of tasks together until they finish. Even a
helper that only forwards requests has to accept the service handle or
a wrapper around it.

### Handing the flight to another owner

At `1a4f209`, the receiving function declared an exclusive transfer
with `sending`. This historical spelling is no longer accepted.

```finch,ignore
class Flight {
    var remaining: Int
}

func accept(_ flight: sending Flight) -> Int {
    flight.remaining -= 1
    return flight.remaining
}

func main() {
    let flight = Flight(remaining: 1)
    let other = flight
    let left = accept(flight)
    print(left)               // 0
    print(other.remaining)    // Reject today with E0410.
}
```

Remove the last `print` and the program prints zero. Reading `other`
afterward is illegal because the caller gave up every route to the object.
You have to inspect `accept` to see that `accept(flight)` transfers it.

The compiler at `1a4f209` also accepted `sending` on a result, as in
`func make() -> sending Buffer`, and in a function type such as
`(sending Buffer) -> Int`. Yet `par let left = accept(flight)` still
fails with `E0421`. The compiler checks whether the child may capture
the object before the receiving parameter can establish the handoff.

## How programs would change

### One booking function

*Proposed.* Here is the complete two-desk program. Compared with the
[rejected class program](#two-desks), only the word
`class` changes to `actor`. The methods, `book` and `main` stay identical.

```finch
actor Flight {
    var remaining: Int
}

impl Flight {
    func reserve() -> Flight? {
        if self.remaining == 0 { return nil }
        self.remaining -= 1
        return .some(self)
    }

    func seatsLeft() -> Int { self.remaining }
}

func book(_ flight: Flight) -> Flight? {
    flight.reserve()
}

func main() {
    let flight = Flight(remaining: 1)
    par let bookingA = book(flight)
    par let bookingB = book(flight)

    let soldA = bookingA.isSome
    let soldB = bookingB.isSome
    precondition(soldA != soldB)
    precondition(flight.seatsLeft() == 0)
    print("One booking")
}
```

**Why `.isSome`?** The booking happens inside `reserve()`. The helper
`book` returns that method’s result, a `Flight?`. The winner receives
`.some(self)`, which contains a public reference to the actor. The other
caller receives `nil`. Reading `.isSome` on either result gives `true`
for a sale and `false` for a full flight.

The shorter expression `book(flight).isSome` combines these two steps.
Here `bookingA` holds the optional and `soldA` holds the Boolean. No
second request goes to the actor to find out whether A succeeded.

| Who gets the seat? | `bookingA` | `bookingB` | `soldA` | `soldB` |
| --- | --- | --- | --- | --- |
| Desk A | `.some(flight)` | `nil` | `true` | `false` |
| Desk B | `nil` | `.some(flight)` | `false` | `true` |

`precondition(soldA != soldB)` checks that exactly one desk made a sale.
It fails if both succeed or both fail. The second check confirms that
zero seats remain. With both checks satisfied, the program prints
`One booking`.

**Where does the ordering come from?** An actor controls access to
its own state. Each outside method call requests a place in a queue. A **turn**
lasts from the start of one request until it finishes. Either desk
can go first. If A starts `reserve()` first, B must wait until A has
checked the count, changed it to zero and returned `.some(self)`.
B then sees zero and returns `nil`.

`book` runs in the calling task. Only `reserve()` needs a turn to make
the sale. The later `seatsLeft()` query takes another turn. There is no
`Service<Flight>` parameter to pass through the program. The caller
writes no `async` or `await`.

### Choosing a declaration

The same `func book(_ flight: Flight) -> Flight?` works in three programs.
The difference shows up when the caller reads the original flight again.

| Declaration | What `let other = flight` does | After one successful booking from one seat |
| --- | --- | --- |
| `struct Flight` | Copies the value. | The returned value has zero seats. The original still has one. |
| `class Flight` | Creates another name for one local object. | Both names see zero. This mutable class stays local. |
| `actor Flight` | Copies a reference to one actor. | Both names see zero. Other tasks can safely use either reference. |

**Why return `Flight?` instead of `Bool`?** For an actor or class, a
yes-or-no answer would be enough for this sale. A struct needs to give
the caller a new value with one fewer seat. Returning `Flight?` lets
the same `book` function do both jobs. Here is the complete struct version
that works in Finch today.

```finch
struct Flight {
    let remaining: Int
}

impl Flight {
    func reserve() -> Flight? {
        if self.remaining == 0 { return nil }
        return .some(self.copy(remaining: self.remaining - 1))
    }

    func seatsLeft() -> Int { self.remaining }
}

func book(_ flight: Flight) -> Flight? {
    flight.reserve()
}

func main() {
    let flight = Flight(remaining: 1)
    let booking = book(flight)
    if let updated = booking {
        print(updated.seatsLeft())    // 0
    }
    print(flight.seatsLeft())         // 1
}
```

`if let` opens the optional and gives the new flight the name `updated`.
If the caller kept only `book(flight).isSome`, it would know the booking
succeeded but lose the updated value. Two tasks working from the same
snapshot can both succeed on their own copies.

The examples so far change the declaration of `Flight` in one program.
To use several flight types side by side, give each a distinct name.
Each implements the same **trait**, a promise to supply `reserve()`.
Then one function and one method can serve all three types.

```finch
trait Reservable {
    func reserve() -> Self?
}

func book<F: Reservable>(_ flight: F) -> F? {
    flight.reserve()
}

struct Desk {
    let open: Bool
}

impl Desk {
    func checkout<F: Reservable>(_ flight: F) -> F? {
        if !self.open { return nil }
        return book(flight)
    }
}
# actor Flight { var remaining: Int }
# impl Reservable for Flight {
#     func reserve() -> Flight? {
#         if self.remaining == 0 { return nil }
#         self.remaining -= 1
#         return .some(self)
#     }
# }
# func main() {
#     let flight = Flight(remaining: 1)
#     let desk = Desk(open: true)
#     precondition(Desk(open: false).checkout(flight).isNone)
#     par let first = desk.checkout(flight)
#     par let second = desk.checkout(flight)
#     precondition(first.isSome != second.isSome)
# }
```

`Self` is the type implementing the trait. `F` stands for the particular
flight type at a call site. A closed desk returns `nil` without touching
the flight. An open desk returns the result of `book`. The compiler can
generate different instructions for each type from this one definition.

### Moving ownership at the call site

*Proposed.* The same [`accept` example](#handing-the-flight-to-another-owner)
would change in two places. Its body would stay the same.

| Location | Today | Proposed |
| --- | --- | --- |
| Declaration | `func accept(_ flight: sending Flight) -> Int` | `func accept(_ flight: Flight) -> Int` |
| Exclusive call | `accept(flight)` | `accept(move flight)` |

The new `accept` only updates its argument. Calling it without `move`
would also work locally and leave the caller’s names usable. A move
gives up those names even when the caller stays on the same task.

**Reject** the final read with `E0410`. Both names referred to the
same object when `accept` took ownership.

```finch,compile_fail
class Flight { var remaining: Int }

func accept(_ flight: Flight) -> Int {
    flight.remaining -= 1
    return flight.remaining
}

func main() {
    let flight = Flight(remaining: 1)
    let other = flight
    print(accept(move flight))
    print(other.remaining)
}
```

#### Getting the flight back

Switch back to a mutable `class Flight` with two seats. The parent
only needs a yes or no for the first sale, so it checks `.isSome`.
After handing the object to a child, the parent wants the flight itself
back. This time it keeps the optional and opens it with `if let`.

```finch
class Flight {
    var remaining: Int
}

impl Flight {
    func reserve() -> Flight? {
        if self.remaining == 0 { return nil }
        self.remaining -= 1
        return .some(self)
    }

    func seatsLeft() -> Int { self.remaining }
}

func book(_ flight: Flight) -> Flight? {
    flight.reserve()
}

func main() {
    let flight = Flight(remaining: 2)
    let alias = flight
    precondition(book(flight).isSome)
    print(alias.seatsLeft())             // 1

    par let booking = book(move flight)
    if let next = booking {
        print(next.seatsLeft())          // 0
    }
}
```

The local call leaves both names usable. The handoff to the child
consumes both. If the booking succeeds, the child returns the same
object under a new name, `next`. If it returns `nil`, the parent gets
no object back.

**Reject** `alias.seatsLeft()` after the handoff, even after the child
finishes. Also reject `par let booking = book(flight)` for this mutable
class. That call would allow the parent and child to use the same object.

For an actor, the ordinary call `par let booking = book(flight)` is the
one to use. Both original names stay valid.

#### Returning the flight even when the sale fails

Suppose the parent needs to keep both a morning flight and an evening
flight available for later bookings. Two children can work independently
because each gets a different flight. The evening flight is full.
A failed sale should still leave the parent with that flight.

**Return the object and the outcome together.** The first part of
`(Flight, Bool)` answers “Which flight can I use next?” The second
answers “Did I sell a seat?” The ordinary return value carries ownership
back. No second `move` or special return type is needed.

```finch
class Flight {
    var remaining: Int
}

impl Flight {
    func reserve() -> Flight? {
        if self.remaining == 0 { return nil }
        self.remaining -= 1
        return .some(self)
    }

    func seatsLeft() -> Int { self.remaining }
}

func book(_ flight: Flight) -> Flight? {
    flight.reserve()
}

func attemptBooking(_ flight: Flight) -> (Flight, Bool) {
    if let updated = book(flight) {
        return (updated, true)
    }
    return (flight, false)
}

func main() {
    let morning = Flight(remaining: 2)
    let evening = Flight(remaining: 0)

    par let first = attemptBooking(move morning)
    par let second = attemptBooking(move evening)

    let (morning, soldMorning) = first
    let (evening, soldEvening) = second
    print(soldMorning)             // true
    print(morning.seatsLeft())     // 1
    print(soldEvening)             // false
    print(evening.seatsLeft())     // 0
}
```

On success, `attemptBooking` returns the value from `book`. That detail
also lets the helper work with a struct, where the updated flight is
a replacement. On a sold-out result it returns the input unchanged.

Reading `first` waits for the morning child. The line
`let (morning, soldMorning) = first` creates a **new binding** named
`morning`. It refers to the same object, now with one seat. The evening
child returns the unchanged flight and `false`. The parent can hand
either flight to another task.

**Reject** a read of `morning` between the handoff and the new binding.
If the parent made an alias before the handoff, that alias stays invalid
even after the result arrives.

Why not restore the old names automatically? A child may have given the
object to another owner. Simply finishing cannot establish who owns it.
If the child is cancelled before delivering a result, cleanup follows
the current owner. A temporary loan that guarantees the object comes
back even on cancellation would need a separate rule forbidding escape.

Use this pattern for work in stages, such as filling a private buffer
and handing it back for reuse. If several tasks need to keep using
the same flight, share an actor instead.

### What happens inside a forwarding helper

*Proposed.* Now `dispatch` starts a child of its own. The function
`finish` is the place where the program turns the `Flight?` from `book`
into a `Bool`. Both levels of tasks share the same actor reference.

```finch
actor Flight {
    var remaining: Int
}

impl Flight {
    func reserve() -> Flight? {
        if self.remaining == 0 { return nil }
        self.remaining -= 1
        return .some(self)
    }

    func seatsLeft() -> Int { self.remaining }
}

func book(_ flight: Flight) -> Flight? {
    flight.reserve()
}

func finish(_ flight: Flight) -> Bool {
    let booking = book(flight)
    return booking.isSome
}

func dispatch(_ flight: Flight) -> Bool {
    par let booked = finish(flight)
    return booked
}

func main() {
    let flight = Flight(remaining: 1)
    par let soldA = dispatch(flight)
    par let soldB = dispatch(flight)
    precondition(soldA != soldB)
    precondition(flight.seatsLeft() == 0)
}
```

Each `dispatch` waits for its own child when it reads `booked`. The
two branches take turns only in `reserve()`. The extra child illustrates
nesting. A real helper with nothing else to do could just return
`finish(flight)`.

#### When the helper needs ownership

With a **private class**, only one branch can take the flight. Compare
the two calls that pass `flight` down the chain. `book`, `finish` and
the declaration of `dispatch` stay the same.

```finch
class Flight {
    var remaining: Int
}

impl Flight {
    func reserve() -> Flight? {
        if self.remaining == 0 { return nil }
        self.remaining -= 1
        return .some(self)
    }

    func seatsLeft() -> Int { self.remaining }
}

func book(_ flight: Flight) -> Flight? {
    flight.reserve()
}

func finish(_ flight: Flight) -> Bool {
    let booking = book(flight)
    return booking.isSome
}

func dispatch(_ flight: Flight) -> Bool {
    par let booked = finish(move flight)
    return booked
}

func main() {
    let flight = Flight(remaining: 1)
    let sold = dispatch(move flight)
    precondition(sold)
}
```

There are two handoffs. The caller gives the object to `dispatch`.
Then `dispatch` gives it to its child. **Reject** `dispatch(flight)`
here. The diagnostic should point to the missing marker at the call
and the inner `move` that requires it.

**A plain call leaves the caller’s name usable.** To enforce that rule,
the compiler has to remember which helpers give an argument away. This
requirement can change even when the written signature stays the same.
Changing `class` to `actor` preserves an explicit `move`. Remove the
inner marker to let callers share the actor.

### Changing a class to an actor and back

A one-word edit works when each method already makes a complete decision
and its inputs and outputs can travel between tasks. Before switching,
check three things.

1. **Fields.** Replace an outside read of `flight.remaining` with a query.
   Put the check and update in `reserve()`. A query followed by a setter
   takes two turns and can still oversell.
2. **References.** A method that returns the private mutable seating chart
   would let clients bypass the actor. Return a copy of the data they need
   or offer an operation on the chart.
3. **Waiting.** An outside call can wait for a turn. Keep it out of cleanup
   that must finish immediately. Check for children that call back into a
   waiting parent. If many requests wait on slow I/O, consider
   [giving the actor a smaller job](#when-one-slow-call-holds-up-everyone).

Switching back to a class is straightforward when only one task uses it.
If several still do, the compiler must prove the fields safe to share.
The programmer must also preserve the whole booking decision. The
[counter example](#motivation) shows why these are separate checks.

## When one slow call holds up everyone

Suppose a booking desk checks each customer with a remote service. A
customer’s eligibility is independent of the seat count. Customer 1’s
check takes 100 ms. Customer 2’s answer is already available. Here is
a proposed actor with a timer standing in for the remote call.

```finch
import tasks

func eligible(_ customer: Int) -> Bool {
    if customer == 1 { tasks.sleep(milliseconds: 100) }
    return customer > 0
}

actor BookingDesk {
    var remaining: Int
}

impl BookingDesk {
    func request(_ customer: Int) -> Bool {
        guard eligible(customer) else { return false }
        if self.remaining == 0 { return false }
        self.remaining -= 1
        return true
    }

    func seatsLeft() -> Int { self.remaining }
}

func main() {
    let desk = BookingDesk(remaining: 1)
    par let a = desk.request(1)
    par let b = desk.request(2)
    precondition(a != b)
    precondition(desk.seatsLeft() == 0)
}
```

Suppose customer 1’s request, A, starts before customer 2’s request, B.
Finch can park A’s green thread and run other tasks while it waits.
**A keeps the desk’s turn.** B cannot even start its check. A third
caller asking only for `seatsLeft()` must wait too. This is called
*head-of-line blocking*. More workers or a larger mailbox cannot shorten
the time the desk spends on that check.

| While A is waiting | Can B start its check? | Can a reader see the current count? |
| --- | --- | --- |
| The desk is one actor | No | No |
| A class checks eligibility, then calls a flight actor | Yes | Yes, in a short turn |
| A class locks only the count | Yes | Yes, under the lock |

The choice can change **who gets the seat**. If the desk promises service
in request order, keeping the wait inside the turn may be correct. If
the desk can accept whichever eligible customer reaches the seat count
first, let the checks overlap. All three designs must sell the last seat
exactly once.

### Let a class own a small actor

*Proposed.* Keep `eligible` and `main` above. Replace `BookingDesk` with
this class and use the [`Flight` actor](#one-booking-function). The class
creates the flight and holds a fixed reference to it. Two callers can
enter `request` on the same desk at the same time.

```finch
# func eligible(_ customer: Int) -> Bool { customer > 0 }
# actor Flight { var remaining: Int }
# impl Flight {
#     func reserve() -> Flight? {
#         if self.remaining == 0 { return nil }
#         self.remaining -= 1
#         return .some(self)
#     }
#     func seatsLeft() -> Int { self.remaining }
# }
class BookingDesk {
    let flight: Flight
}

impl BookingDesk {
    init(remaining: Int) {
        self.flight = Flight(remaining: remaining)
    }

    func request(_ customer: Int) -> Bool {
        guard eligible(customer) else { return false }
        return self.flight.reserve().isSome
    }

    func seatsLeft() -> Int { self.flight.seatsLeft() }
}
# func main() {
#     let desk = BookingDesk(remaining: 1)
#     par let a = desk.request(1)
#     par let b = desk.request(2)
#     precondition(a != b)
#     precondition(desk.seatsLeft() == 0)
# }
```

The slow check runs in each caller. Only `reserve()` and `seatsLeft()`
need turns on the flight. If B finishes checking first it can reserve
the seat while A is still waiting. When A arrives, `reserve()` checks
the **current** count and refuses the sale. The flight handles requests
in the order they reach it. The desk itself has no queue.

If the desk has no other job, a free function can do the same work.
It takes the ordinary `Flight` parameter and saves the extra class.

```finch
# func eligible(_ customer: Int) -> Bool { customer > 0 }
# actor Flight { var remaining: Int }
# impl Flight {
#     func reserve() -> Flight? {
#         if self.remaining == 0 { return nil }
#         self.remaining -= 1
#         return .some(self)
#     }
#     func seatsLeft() -> Int { self.remaining }
# }
func request(_ customer: Int, on flight: Flight) -> Bool {
    guard eligible(customer) else { return false }
    return flight.reserve().isSome
}
# func main() {
#     let f = Flight(remaining: 1)
#     precondition(!request(0, on: f))
#     precondition(request(1, on: f))
#     precondition(!request(2, on: f))
# }
```

### Let a class lock just the shared data

*Proposed.* For a single count, a [`Mutex<Int>`](../../../guide/src/stdlib/sync.md)
can own the seats. Use the same `eligible` and `main`. Add `import sync`
alongside `import tasks`. The desk’s methods can overlap. Only access to
the number has to wait for the lock.

```finch
# import sync
# func eligible(_ customer: Int) -> Bool { customer > 0 }
class BookingDesk {
    let seats: Mutex<Int>
}

impl BookingDesk {
    init(remaining: Int) {
        self.seats = Mutex(remaining)
    }

    func request(_ customer: Int) -> Bool {
        guard eligible(customer) else { return false }
        return self.seats.withLock { left in
            if left == 0 { return (left, false) }
            return (left - 1, true)
        }
    }

    func seatsLeft() -> Int { self.seats.read() }
}
# func main() {
#     let desk = BookingDesk(remaining: 1)
#     par let a = desk.request(1)
#     par let b = desk.request(2)
#     precondition(a != b)
#     precondition(desk.seatsLeft() == 0)
# }
```

`withLock` stores the first part of the pair and returns the second to
the caller. With one seat, `(0, true)` leaves zero and reports success.
The next caller sees zero and returns `(0, false)`. Reading with `read()`
and then decrementing in a separate operation would recreate the
[original race](#motivation). Calling `eligible` inside `withLock` would
make the other callers wait through the slow check again.

Passing the desk copies the class reference. The lock protects the only
mutable state in that class. An unprotected `var remaining: Int` would
make it unsafe to share again. The [companion RFC](noncopyable-types.md#what-a-struct-copies-today)
explains what happens if you put the same mutex in a struct.

### When the slow work depends on the state

A seat count read before a long wait can be stale. If the check depends
on a price, read the price and a revision number together. Do the slow
work outside the actor or lock. In one short turn or `withLock`, check
the revision **and** availability before recording the sale. If the
price changed, ask for a fresh quote. For an operation that has to hold
a seat, record a reservation ID with an expiry, then confirm or release
that ID. Handle duplicate replies and abandoned holds explicitly.

Use separate actors for independent flights if one flight is delaying
another. Keep a decision that spans both flights under one owner or
use `sync.withLocks`. Finch never opens an actor to another request just
because a method suspended.

## The web archiver

A seat is easy to count. A real program often has to update two pieces
of state together. Finch’s [web archiver](../../../examples/web_archiver/src/crawler.finch)
downloads pages and rewrites their links for offline reading. It must
remember which URLs it has accepted **and** how much of its page budget
remains. The set of accepted URLs is called the *frontier*.

### Today the worker has to undo a reservation

Today the crawler uses a `struct CrawlContext`. Workers copy the context
and share the concurrent map, atomic page counter and mutex for the peak
fetch count. It already runs without a `Service`. Inside `tryAdmit`
a worker checks the map, reserves a slot and tries to insert the URL. If
someone else got there first, the worker returns its slot.

Imagine two slots remain. A and B both see that `/docs/` is missing.
Each reserves a slot. C sees a full budget and skips `/about/`. B then
loses the race to insert `/docs/` and returns a slot. C has already
moved on. Every individual operation was safe, but one page was missed.

### From one page at a time to two

*Proposed.* Use a [class that owns an actor](#let-a-class-own-a-small-actor).
Keep HTTP requests, parsing and file writes in `class CrawlContext`.
Its `let frontier: Frontier` holds an actor shared by the workers. The
actor owns the map and page count. Its [`admit` method](#one-decision-per-document)
decides which new links fit and returns their local paths in one turn.

Each run has one context and the workers can call its methods at the
same time. A short lock protects the peak count. The actor protects the
page budget and the URL map together. Making the entire context an actor
would let one slow HTTP response hold up every worker. Here is the
proposed `CrawlContext.plan` method.

```finch,ignore
func plan(_ body: String, base: uri.Uri, depth: Int, kind: ResourceKind) -> Discovery {
    let links = match kind {
        case .html => self.htmlLinks(body, base: base)
        case .css => extractCssUrls(body, base: base, rx: self.rx)
        case .tocJs => extractTocJsLinks(body, base: base, rx: self.rx)
        case .binary => []
    }
    if links.isEmpty { return Discovery(toFetch: [], urlToLocal: [:]) }
    let candidates = links.map { link in self.candidate(link, depth: depth + 1) }
    return self.frontier.admit(candidates, rewrite: kind == .html || kind == .css)
}
```

To see where sharing starts, take two downloaded pages. With a local
`class Frontier`, the same task can plan them in sequence.

```finch,ignore
let a = ctx.plan(intro, base: introUrl, depth: 1, kind: .html)
let b = ctx.plan(guide, base: guideUrl, depth: 1, kind: .html)
```

Now change `class Frontier` to `actor Frontier` and start the pages in
parallel.

```finch,ignore
par let a = ctx.plan(intro, base: introUrl, depth: 1, kind: .html)
par let b = ctx.plan(guide, base: guideUrl, depth: 1, kind: .html)
```

The `plan` and `admit` methods stay the same. Each page can already scan
for ordinary links and search indexes in parallel. Those scans use only
the text, base URL and search patterns. The outer tasks also need the
same frontier. **Reject** those outer calls if the frontier is still a
mutable class. The other fields of `ctx` must also be safe to share.

The full crawler already uses a worklist, a queue of URLs to fetch.
These two calls show where sharing starts. The one-word edit works
because the new `admit` method already makes the whole decision.

### What the workers get back

Suppose one slot remains and the pages link to `/docs/` and
`/docs/index.html`. Without a query string these names identify the
same download. The actor checks for an existing path **before** testing
the page limit.

| If A goes first | New work in `toFetch` | Path in `urlToLocal` |
| --- | --- | --- |
| A asks for `/docs/` | One download | `docs/index.html` |
| B asks for `/docs/index.html` | None | `docs/index.html` |
| C asks for a different page | None | None. Keep the original link. |

Both pages can now link to one file. The worker queues the downloads after
the turn. Network requests, rewriting, compression, disk writes and database
updates can overlap. A large batch can take the remaining slots before
another page gets a turn. Cancellation between admission and queuing can
leave work unfinished. This crawler discards its frontier if the run stops.

The [worker pipeline](#from-an-http-response-to-new-work) carries the
chosen path with the download. That also fixes a separate problem in the example. A link to
`/download` can point at `download/index.html` while a PDF response is
saved as `_assets/download.bin`. Using the admitted path keeps the file
and link together, even if the PDF keeps an `.html` suffix. An actor
alone would not fix that mismatch.

### A server still joins its workers

An actor can outlive the function that creates it. In the
[key-value server](../../../examples/kv_network_server.finch), a factory could
return a plain `KvStore` actor reference. A handler could then call
`store.set(key: key, value: val)`. Today the handler submits that call
through `Service<KvStore>`.

The server still uses `withScope` to wait for a variable number of
connection handlers. It still closes the listener with `scoped`. Use
`Service` when clients need an explicit startup result and the resource
must shut down at scope exit, even if clients still hold references.

## Language rules

The following rules define the proposed behavior. The compiler may choose
different instructions as long as the program observes these rules.

### What may cross a task boundary

`Send` answers whether different tasks can safely use a value. A
caller writes `move` when it gives up access to a specific value.
A flight shared through an actor needs no handoff. A private mutable
class can change owners even though two tasks cannot use it together.

| Value | Can two tasks use it? | Reason |
| --- | --- | --- |
| A struct containing integers | Yes | Each task has a value. |
| A class with `let number: Int` as its only field | Yes | No caller can change the number. |
| A class with `var remaining: Int` | No | Two tasks could write the same memory. |
| A class with `let flight: Flight` where `Flight` is that mutable class | No | Fixing the reference still leaves the flight mutable. |
| A class with a fixed `Atomic<Int>` or `Mutex<Int>` | Yes, if all other state qualifies | Each caller can hold a class reference. The class adds no ordering between methods. |
| An actor reference | Yes | Only the active turn can touch the actor’s fields. |

For ordinary values and classes, derive `Send` by checking fields and
the objects they reach. Stop at a handle that already enforces safe
access, such as an actor reference. Check the actual type arguments,
captured variables, foreign resources and cleanup code. Callers could
race to replace a handle declared `var counter: Atomic<Int>`, even
though each counter operation is safe. Keep the additional check for safe
simultaneous access internal. Users need no separate `Sync` annotation.

### What a move consumes

Write `move` on a whole local name or parameter, after the label if one
exists, as in `queue.submit(job: move batch)`. A move by itself starts no
task. The call `book(move flight)` still begins on the current task.

- **Value.** Moving a struct consumes the named copy. Independent copies
  survive. The compiler must still account for any private objects inside.
- **Reference.** Moving a class or actor requires control of every usable
  reference to that identity. Invalidate all of the sender’s aliases.
  Reject the move if a different task, an outstanding request or an
  escaping callback could still use it.
- **Destination.** A private object can cross tasks only if the new owner
  can use it and clean it up there. An active scope or a foreign resource
  tied to one thread can block a transfer even with a single owner.

Consider a ticket that contains a reference to the
[`Flight` actor](#one-booking-function). A second actor, `Archive`, keeps
the ticket so that other clients can use it later.

```finch
# actor Flight { var remaining: Int }
# impl Flight { func seatsLeft() -> Int { self.remaining } }
struct Ticket {
    let flight: Flight
}

actor Archive {
    var tickets: [Ticket] = []
}

impl Archive {
    func save(_ ticket: Ticket) {
        self.tickets = self.tickets.appending(ticket)
    }
}

func main() {
    let archive = Archive()
    let flight = Flight(remaining: 1)
    let ticket = Ticket(flight: flight)
    let copy = ticket
    archive.save(move ticket)
    print(copy.flight.seatsLeft())    // 1
}
```

The call consumes `ticket`. Both `copy` and the saved ticket refer to
the same flight. **Reject** a subsequent `book(move flight)` because
the archive still holds a reference. Ordinary `book(flight)` is valid.

**Reject** `move self.flight` and `move queue[0]`. The container would
still hold a reference. Also reject `pair(move flight, alias)` in either
argument order. Check the method receiver and variables captured by the
called function for the same overlap.

### When a move takes effect

| Situation | Rule |
| --- | --- |
| Ordinary call or actor request | The caller gives up the value when the marked argument is evaluated. If a later argument or submission fails, release the value once. |
| `par let x = book(move flight)` | Transfer at child creation, before the child can run. This also applies when the child runs on the parent’s stack. |
| Read a private object from a child result | Take ownership of the returned object once the child has finished. All aliases consumed at launch stay invalid. |
| `scope.spawn { use(move batch) }` | Transfer the outer variable when the parent creates the child’s block of work. Reject a callback that could make the same move twice. |
| Branch or loop | A name must be valid on every path that reaches a read. Each iteration must supply fresh ownership for a move. |
| Cancellation | The current owner releases the value. Cancellation cannot revive an old name. |

A child can construct its own private object. The proposal accepts
`par let ok = finish(Flight(remaining: 1))` because the parent never
holds the flight. Today that inline construction fails with `E0421`.

### Returning ownership from a child

A child may return an ordinary `Send` value. It may also return a private
object if, when the child finishes, only the recipient can reach it and
the object is safe to use and release there. The same rule covers objects
the child built and objects it received with `move`. Use ordinary `return`.
The function needs no special result type or ownership annotation.

| What the child returns | What the parent gets |
| --- | --- |
| `Flight?` | The flight on `.some`. Nothing on `nil`. |
| `(Flight, Bool)` | [The flight on both paths](#returning-the-flight-even-when-the-sale-fails), plus the outcome. |
| `Result<Buffer, WriteError>` | The buffer on success. The error alone on failure. |
| `(Buffer, Result<Int, WriteError>)` | The buffer even if the write fails. The parent can recover it before using `?`. |

Only a delivered value gives the parent access. Joining the child never
restores a consumed name. Reusing a name creates a fresh binding. If the
child moves the flight elsewhere, it cannot also return it. Check every
possible exit, including errors forwarded by `?`. Cancellation can prevent
delivery altogether. Release an abandoned result exactly once.

An actor or service can stay alive to handle later calls. Its replies
must be `Send`. Returning `self` gives the client the public actor
reference. Reject a reply that exposes the private seat map.

### Callbacks and generic functions

An ordinary function can return a new object or an alias of one it was
given. If `echo(flight)` returns its argument, moving the result also
invalidates `flight`. The compiler needs to know where the reference came
from before it can prove exclusive ownership.

A callback is a function stored as a value. The type `(Flight) -> Bool`
permits `work(flight)`. A caller can also choose `work(move flight)`.
**Reject** assigning the version of `dispatch` that requires a move to
this callback type. Doing so would hide a requirement from the caller.
A method implementing a trait must honor the same promise.

A generic function can work with several types. A bound such as
`T: Send` means it may share values of whichever type takes the place
of `T`. A move cannot establish that promise for a private class.
Conversely, a shareable actor may have many clients. Knowing `T: Send`
does not prove that a caller can give away the only reference.

### What an actor protects

A client may call methods. Only the actor may read or write its stored
fields. This rule holds even in the same module, the group of files
that defines the actor. Finish initialization before exposing `self`.
Only direct field access is available during construction. Call actor
methods and pass the actor to helpers after `init` returns.
A caller can give a private map to a new actor
with `Flight(seats: move seats)` if its initializer takes a `SeatMap`.
Reject a reply or a function that gives the client access to that map.

An outside call submits a request and waits for the declared result.
There is no extra `ServiceError` because an actor has no independent
shutdown operation. A method can still report an application error
with `Result<T, E>`.

| Who calls the actor? | What happens? |
| --- | --- |
| An outside client | Wait for a turn. Different actors may run in parallel. |
| A helper called directly within the same actor’s turn | Continue that turn, even through another name for the same actor. |
| A child task, delayed callback or a different actor | Request a new turn. The caller’s permission never travels with the reference. |

A turn remains active while its method waits for I/O. Other tasks can
use the processor. Other requests for this actor have to wait. Keep
[slow work outside the turn](#when-one-slow-call-holds-up-everyone)
when the work can run independently. [Swift actors](https://github.com/swiftlang/swift-evolution/blob/main/proposals/0306-actors.md#actor-reentrancy)
allow other calls during suspension, so their methods may have to check
state again after `await`. Finch keeps the same turn until the call ends.

### Which request goes next

Each actor has a bounded mailbox. Start with **64 queued requests**,
matching the [current service default](../../../crates/finch-rt/src/sync/service.rs).
The active turn and callers waiting for space are outside that count.
The runtime can tune the capacity. There is no public setting.

1. **Admission.** When full, park the caller’s green thread. Reserve the
   next free slot for the oldest caller still waiting. A newcomer cannot
   take that slot while the chosen caller wakes up.
2. **Execution.** Start the oldest queued request that has not been
   cancelled. A caller that withdraws and tries again joins the back.
   Direct calls inside the current turn skip both queues.

For example, if the actor is busy and its mailbox is full, A and then B
arrive. If A cancels, B gets the next opening ahead of a new caller C.
B still waits behind the requests already admitted. This is first in,
first out (FIFO). Arrival at the mailbox decides order. Two simultaneous
callers can arrive in either order, regardless of where their `par let`
lines appear. Parked callers can still hold arguments in memory.

[Tokio’s bounded channel](https://docs.rs/tokio/latest/tokio/sync/mpsc/struct.Sender.html#method.send)
also gives waiting senders an ordered place and removes it on cancellation.
[Swift](https://github.com/swiftlang/swift-evolution/blob/main/proposals/0306-actors.md)
allows priorities to influence the next turn. Finch favors predictable
order and accepts the cost of waiting behind slow requests.

### When a wait is a deadlock

Inside a flight’s turn, [`finish(self)`](#what-happens-inside-a-forwarding-helper)
runs directly. Now suppose that turn calls `dispatch(self)` instead.

1. The flight keeps its turn while `dispatch` waits for its child.
2. The child calls `book`, which requests a turn for `flight.reserve()`.
3. Only the original turn can give up the flight, and it needs the child
   to finish first. Neither can proceed.

When the runtime proves such a **cycle of waits**, it reports the actor
and task identities, the calls and the source locations around the cycle,
then **traps and stops the program**. This is a programming error, like a
failed `precondition`. The program loses unrelated work too. Methods keep
their declared result types and no second turn enters the actor.

A slow response, a full queue or a timeout alone proves nothing. If a
cancellation could still end the cycle, the runtime prints the report once
as a warning and the program goes on. The guide lists
[what can end a cycle](../guide/src/actors-locks-and-cleanup.md#when-tasks-wait-for-each-other).
Mutexes follow the same rule.
[Go’s runtime](https://go.dev/src/runtime/proc.go#L6519) stops on certain
program-wide deadlocks. Finch can prove this particular cycle even while
unrelated tasks are making progress.

### Cancellation and partial work

A request can be waiting for room in the queue, queued, running or
finished. The runtime must decide exactly once whether cancellation
withdraws a request or the actor starts it.

- **Withdrawn.** The method never runs. Release its arguments once.
- **Started.** Signal cancellation to the running method. Finish or
  unwind it, wait for its children and run cleanup before giving the next
  request a turn. The caller must account for this work before leaving
  its scope.

A turn prevents another request from interrupting the decision. It cannot
undo a write. Suppose `reserve` decrements the count, waits for a receipt
and then records the booking. Failure during that wait loses a seat.
Prepare slow work first. In one short turn, recheck availability and
record the sale and request ID without waiting between writes. If the
reply is lost, the caller can ask about the ID before retrying.

## Compiler and runtime work

The **compiler** checks the program and produces native instructions.
The **runtime** is the library in the executable that schedules tasks,
queues requests and releases memory. The compiler can catch a reference
used after a move. Only the runtime knows which of two requests arrived
first.

### 1. Recognize the syntax

In [`finch-syntax`](../../../crates/finch-syntax/src), add an actor declaration
and a transfer flag on each [call argument](../../../crates/finch-syntax/src/ast/expr.rs).
Keep the location of the marker for error messages.

- Recognize `actor` where a type declaration can start, including after
  `pub`. The existing server uses `actor` as a local name and argument label.
- Recognize `move name` in argument position. Keep `move(value)` legal
  as a call to a function named `move`. Resolve the same function with
  or without the marker.
- Remove `sending` from parameters, results and function types. Update
  the formatter, editor, linter and guide together. Editor help should
  show when an argument must be moved and which operation required it.

### 2. Prove who can still use an object

Today [`isolation.rs`](../../../crates/finch-sema/src/isolation.rs) reads transfer
flags from the receiving function. When a child uses a variable from
its parent, it *captures* that variable. The [capture check](../../../crates/finch-sema/src/closures.rs)
and the call checker must agree about who owns it. Both need to see
the caller’s marker before deciding whether two tasks could use the object.

1. Group references that can reach the same private state. Finch calls
   this group a **region**. Follow fields, collections, optional values,
   weak references and variables captured by functions.
2. For each move, check every route back into the region, including
   pending cleanup. Reject a competing use. Mark the sender’s old
   names invalid on every path after transfer.
3. For each function, record which inputs it can give away, which
   references it can retain and which inputs its return value can reach.
   For functions that call one another, repeat until the answers stop
   changing. Moving the helper’s own copy of a shareable struct does
   not consume the caller’s copy.
4. Put those facts in the compiled module for other callers to read.
   Check all possible targets of an indirect call. If information is
   missing, reject any handoff that depends on it.
5. Check each child result after accounting for the child’s own children
   and cleanup. Prove no other task retains access to its private objects.
   Associate the delivered references with the parent’s new bindings.
   Preserve alias relationships inside the result, even if the child
   returned the same reference twice. Keep all pre-move aliases invalid.

One current bug shows why step 4 matters. A callback of type
`(sending Buffer) -> Int` takes the buffer away.
Change the type of the variable holding it to `(Buffer) -> Int`. Finch
at `1a4f209` then accepts a read through the old alias.
[Function comparison](../../../crates/finch-sema/src/assoc.rs) checks inputs
and outputs but skips the transfer flags. The new checker must reject a
conversion that hides a required move.

### 3. Generate the right kind of call

Finch turns checked source into an intermediate representation called
**MIR**. It lists the operations and branches of a program.
[`finch-mir`](../../../crates/finch-mir/src) must make ownership, task creation
and cleanup explicit before
[`finch-codegen`](../../../crates/finch-codegen/src) emits machine code.

| Source operation | Required behavior |
| --- | --- |
| Call `reserve` on a struct | Pass the value and return the replacement to the caller. |
| Call a class method | Pass a reference directly after checking access. |
| Call an actor from outside | Package the method and its arguments into a request, queue it, wait and receive the declared result. |
| Call the actor from its own turn | Run directly. If two names might refer to the same actor, check the active turn at runtime. |
| Move into a child or request | Record the new owner before it can run. Ensure every failure and cancellation path releases each owned value exactly once. |
| Return a private object from a child | Let the result slot own it once the child finishes. Transfer it to the parent on delivery or release it if discarded. Only one path can win. |

#### What the compiler generates

Finch already emits different machine code from one generic definition.
On `1a4f209`, using the [generic helper and method](#choosing-a-declaration)
with a struct and a class produces separate versions of `book` and
`Desk.checkout`. An actor can have its own version too. Optimization
may remove a call if it preserves every turn boundary a different caller
can observe.

### 4. Schedule turns and diagnose waits

Reuse the queue and reply machinery in
[`service.rs`](../../../crates/finch-rt/src/sync/service.rs) where its behavior
matches the proposal. An idle actor needs no dedicated worker. Enqueuing
the first request must start one turn, even if the previous turn is just
finishing. Each turn follows its own caller’s cancellation state.

Keep an ordered list of callers waiting for space. When a slot opens,
admit the oldest live request on its caller’s behalf before a later
arrival can claim the slot. Removing a cancelled request must also
pass any freed slot to the next waiter. Coordinate this with dispatch
so a request cannot both run and be withdrawn.

**Track the request across worker changes.** A green thread is a
task the runtime can pause and resume on another operating system thread.
Keep the current actor and request together as the turn’s identity.
[The worker pool](../../../crates/finch-rt/src/scope/pool.rs) can run a child on
its parent’s stack when full. Save the parent’s permission, clear it for
the child and restore it afterward.

A worker pool limits how many tasks can be active. At a limit of one,
a waiting client could hold the only slot the actor needs. The scheduler
must allow a turn to run even if every caller is waiting for queue space
or a reply. One option is to lend a waiting caller’s slot to the turn.

Extend today’s [mutex diagnostics](../../../crates/finch-rt/src/sync/diagnostics.rs)
to follow waits for admission, turns, replies, children and locks. Record
each dependency and its source location when a task parks. Remove it
when the wait ends. Include a parent waiting for its children at scope
exit, even if the parent never reads their results.

Before trapping, recheck that every dependency in the cycle is still
required. Account for cancellation, timers and alternative ways to make
progress. A queue blocked by one slow owner can look just like a cycle
in a stale snapshot. If the runtime cannot prove a cycle, it can report
a stall for debugging and keep running.

### 5. Manage the lifetime of actor state

**Automatic reference counting (ARC)** tracks how many references keep an
object alive. It cannot decide who may change the object. A client shares
an actor handle. The actor keeps one logical owner for its private state
across all turns.

A strong reference keeps its target alive. Finch’s
[`rt_make_shared`](../../../crates/finch-rt/src/arc/header.rs) normally follows
strong references and changes how it counts them so multiple tasks can
hold them safely. It must stop at the public handle instead of walking
into the private fields. The [cycle collector](../../../crates/finch-rt/src/arc/cycles.rs)
looks for groups of objects that keep each other alive. It runs within
one task and stops at shared objects.

**Collect unreachable groups automatically.** Suppose a `Room` actor
keeps a list of `Member` actors and each member holds the room. After
the last client leaves, every reference count can stay positive. These
actors can be idle and still keep each other alive. This is a cycle of
**references**, separate from a [cycle of waits](#when-a-wait-is-a-deadlock).

Keep ARC for the ordinary last-reference case. Add a detector for groups
of actors, as [Pony](https://tutorial.ponylang.io/runtime-basics/garbage-collection)
does for its actors. The runtime must do three things.

1. Track references between actors, including those held indirectly in
   classes, containers and captured variables. A turn can publish which
   handles its private state holds without giving a collector access to
   that state while it is changing.
2. Keep everything reachable from outside the group alive. Count clients,
   running turns, waiting and queued requests, replies in transit and
   pending callbacks that can still run. An idle mailbox alone says
   nothing about outside clients.
3. Confirm the whole group is still unreachable before retiring it. Recheck
   if a handle, request or reference changed during the check. Prevent new
   admissions during retirement and arrange for each actor’s private state
   to be released once on a task allowed to clean it up.

Dropping a handle must never wait for collection. Keep user code out of
the collector and keep `weak var` and `Drop` limited to classes. A class
with `Drop` still needs proof that it cannot reach a strong cycle.
Collection has no timing guarantee. Use `scoped` for prompt release.
Reject calls from `onExit` or `Drop` that could wait for another turn,
including calls through helpers.

## Tradeoffs and alternatives

Why add a language feature when Finch already has ways to coordinate tasks?

| Alternative | Where it fits | What the programmer must still do |
| --- | --- | --- |
| Keep only `Service<State>` | An owner that can fail to start or must close at a specific time | Pass the handle or a wrapper, arrange startup and handle service failures. |
| [Let a class own an actor](#let-a-class-own-a-small-actor) | Expensive work around a small shared decision | Keep slow work in the class. Check the latest state inside the actor. |
| [Let a class own a mutex](#let-a-class-lock-just-the-shared-data) | A short update or a decision involving several locks | Put related reads and writes in one protected operation. Use `sync.withLocks` for several mutexes. |
| Make each field access atomic | Independent counters | Protect the entire check and update when they form one decision. |
| Keep `sending` in signatures | A reader can tell directly from the declaration that the receiver takes ownership. | Each receiving helper and callback type must carry that choice. The call itself looks ordinary. |
| Infer a move from the last use of a name | Cases where the compiler can prove an optimization is safe | A local last use says little about other aliases. Adding a log statement could change whether the call transfers ownership. |

**Costs of this proposal.** An actor call looks ordinary but may queue
and wait. A slow request delays every other client of that actor.
A turn protects one actor. A transfer between two accounts still needs
one owner for both balances or an explicit operation across locks.
An inferred ownership requirement can make callers change when a helper
starts moving an argument. Editor hints and precise diagnostics matter.

## Evidence and acceptance tests

### Running the examples

The guide describes [task isolation](../../../guide/src/isolation-and-sending.md),
[parallel calls](../../../guide/src/green-threads.md) and
[scoped services](../../../guide/src/actors-locks-and-cleanup.md).
From the repository root with `finch` on the path, run both commands.

```sh
finch doctest docs/rfcs/closed/actors-and-sharing.md --run
finch doctest docs/rfcs/closed/actors-and-sharing.md --run --release
```

The runnable blocks cover a local class, service, struct, actor,
moving a private class through a child and returning it to the caller.
The `finch,compile_fail` blocks reject the shared mutable class and
a consumed alias. The `finch,ignore` blocks preserve the retired syntax,
partial excerpts and design sketches. See the [companion RFC](noncopyable-types.md#checking-the-proposal)
for tests of mutexes and other resources.

### What experiments established

An earlier temporary compiler recognized caller-side `move` and inferred
requirements for simple helpers. It checked 35 small programs and 12
additional cases. The [flight round trip](#getting-the-flight-back)
printed `1` then `0` in 25 runs each in debug and release. Using either
old name failed with `E0410`. Omitting `move` failed with `E0421`.
This experiment left general result analysis and cross-module checks open.

The same temporary compiler ran the [two-flight example](#returning-the-flight-even-when-the-sale-fails)
20 times in each build mode. Both flights came back, including the one
that was already full. A second check sent the returned flight to another
child. Reading an old alias after rebinding the name failed with `E0410`.
These checks cover normal returns. Cancellation still needs separate tests.

A separate experiment used a `Service` to hold the seat count for
[nested bookings](#what-happens-inside-a-forwarding-helper). Exactly one
customer succeeded in 25 runs at each worker limit of one, two, four
and unbounded, in both build modes. These results test the existing
service queue. Native actor scheduling still needs its own tests.

### Checking the crawler

Two temporary versions of the real archiver used a service to own the
proposed `admit` body and a struct for the worker context. Both passed
the 12 package tests and six extra checks in debug and release, including
20 repeat runs per build. The two-page test requested one chapter and
one search index in total. Both pages received both paths.

The compiler at `1a4f209` rejected the generic worker’s use of `self` in
parallel stages (`E0423`) and a filesystem passed through `self` to
parallel writes (`E0421`). One version used concrete test dependencies.
The other passed the context explicitly to free functions for `crawl`,
`writeStage` and `save`. The latter also ran the CLI against a local site.
It matched the five original files. A separate PDF test verified the
rewritten link, file bytes, compressed copy and both JSON and SQLite
records. The [current crawler](../../../examples/web_archiver) uses a real actor, a shared
context and generic dependencies.

### Acceptance criteria

See the [ownership checks](../../kani-regressions.md#language-and-library-regressions) for the
callback conversion that previously lost a transfer requirement.

| Test the proposed compiler and runtime | Required result |
| --- | --- |
| Book one seat with two children, including a pool of one | Exactly one succeeds. Both finish and the pool gets its slots back. |
| Share a fixed integer class, then try a class that holds a mutable flight | Accept the first. Reject the second, including through a generic helper. |
| Move a flight into a child and return it | Accept the new binding on a sale or a sold-out result. Allow another handoff. Reject old aliases, overlapping arguments and callbacks that retained one. |
| Fail a child job, abandon its result or cancel during delivery | Honor the actual result payload. Release discarded private state once. Keep old names invalid. |
| Hide a required move behind a module, trait or callback | Keep the requirement visible or reject the conversion. |
| Hold a slow eligibility check open while a second caller arrives | A single desk actor queues the second call. A class with an inner flight actor or mutex lets the second caller book. Sell once in each case. |
| Fill a mailbox and cancel both waiting and queued callers | Honor the bound. Give the next slot and turn to the oldest remaining requests, even with racing newcomers. |
| Cancel just as a turn starts | Withdraw or finish exactly once. Preserve committed writes. Never revive a moved value. |
| Call directly within a turn, then call from a child the turn must join | Run the direct call. Queue the child even on the parent’s stack. Report the proven cycle with source lines and trap in a test subprocess. |
| Delay I/O or release a wait through a timer | Keep running. Never turn elapsed time alone into a deadlock. |
| Drop the last client during a request or while a reply is in flight | Retain each object until its last use. Release each resource exactly once. |
| Form a room–member cycle and remove its last outside reference | Collect the unreachable group automatically. Preserve it while a client or queued call can still reach it. |
| Run the [web archiver](#the-web-archiver) with the proposed frontier | Pass the package and regression tests without a service substitute. Check limits, duplicate paths, failures and cancellation. |

For changes to low-level memory or scheduler code, extend the runtime’s
[verification checks](../../../scripts/verify-unsafe.sh). Use Miri to exercise
unsafe memory operations and Kani to check bounded cases, including
competing cancellation and dispatch. Measure the cost of a local call,
an idle actor and several clients competing for one actor before making
performance claims.

---

## Appendix

These are the proposed changes to the [actual web archiver](../../../examples/web_archiver/src/crawler.finch).
The excerpts follow the shared data from startup to the worker pool.
They use the package’s existing [URL helpers](../../../examples/web_archiver/src/url_rewrite.finch)
and omit unrelated logging, codecs and reporting. They need the proposed
compiler. See [what ran in the experiments](#checking-the-crawler).

### One decision per document

The seed page uses the first slot. A zero page limit means unlimited
pages. Assets such as stylesheets use no slots. A worker can still ask
for an existing path when it is too deep to schedule a new download.

```finch,ignore
struct FrontierItem {
    let url: String
    let depth: Int
    let isAsset: Bool
}

/// A nil path permits a lookup only. An existing link can still be rewritten.
struct Candidate {
    let item: FrontierItem
    let path: String?
}

/// The writer and every referring document use this same path.
struct PlannedFetch {
    let item: FrontierItem
    let localPath: String
}

struct Discovery {
    let toFetch: [PlannedFetch]
    let urlToLocal: [String: String]
}

actor Frontier {
    let maxPages: Int
    var pages: Int = 1  // The seed uses the first slot.
    var paths: [String: String]
}

impl Frontier {
    init(seed: String, path: String, maxPages: Int) {
        self.maxPages = maxPages
        self.paths = [urlDedupKey(seed): path]
    }

    func admit(_ candidates: [Candidate], rewrite: Bool) -> Discovery {
        var toFetch: [PlannedFetch] = []
        var urlToLocal: [String: String] = [:]

        for candidate in candidates {
            let item = candidate.item
            let key = urlDedupKey(item.url)
            if let known = self.paths[key] {
                if rewrite { urlToLocal[item.url] = known }
                continue
            }

            guard let path = candidate.path else { continue }
            if !item.isAsset {
                if self.maxPages > 0 && self.pages >= self.maxPages { continue }
                self.pages += 1
            }
            self.paths[key] = path
            toFetch = toFetch.appending(PlannedFetch(item: item, localPath: path))
            if rewrite { urlToLocal[item.url] = path }
        }
        return Discovery(toFetch: toFetch, urlToLocal: urlToLocal)
    }
}
```

### One context for the run

The actor owns the admission decision. The other fields can be used
by several workers. For instance, `peakInFlight` guards one number.
`fetchStage` releases that lock before beginning the network request.

```finch,ignore
class CrawlContext<
    T: http.HttpTransport & Send, FS: fs.FileSystem & Send,
    S: log.LogSink, E: trace.SpanExporter
> {
    let client: http.Client<T>
    let filesystem: FS
    let config: ArchiveConfig
    let logger: log.Logger<S>
    let tracer: trace.Tracer<E, trace.AlwaysOnSampler>
    let parent: trace.SpanContext
    let seedUri: uri.Uri
    let webRoot: String
    let rx: CrawlRegexes
    let frontier: Frontier
    let readyDirs: sync.ConcurrentSet<String>
    let activeFetches: sync.Atomic<Int>
    let peakInFlight: Mutex<Int>
}
```

In `runArchiver` the initial URL, its path and the page budget all
belong to the same run. Every worker uses the same frontier.

```finch,ignore
let start = FrontierItem(url: canonicalSeed, depth: 0, isAsset: false)
let seedPath = localPathForUrl(seedUri, webRoot: webRoot, isHtml: true)
let seed = PlannedFetch(item: start, localPath: seedPath)
let frontier = Frontier(seed: canonicalSeed, path: seedPath, maxPages: config.maxPages)
let ctx = CrawlContext(
    client: client, filesystem: filesystem, config: config,
    logger: logger, tracer: tracer, parent: root.context,
    seedUri: seedUri, webRoot: webRoot, rx: rx, frontier: frontier,
    readyDirs: sync.ConcurrentSet<String>.new(),
    activeFetches: sync.Atomic(0), peakInFlight: Mutex(0)
)
let outcome = ctx.crawl(seed, store: store)
```

### From an HTTP response to new work

These methods belong to `CrawlContext`. A worker updates the peak count
and calls `fetchOnce`. The exit action decrements the active count even
when a request fails or is cancelled.

```finch,ignore
/// Stage 1 fetches a response and schedules its new links.
func fetchStage(
    _ job: PlannedFetch,
    feeder: streams.Feeder<PlannedFetch>
) -> Result<StageItem<FetchedPage>, String> {
    return scoped(acquire: { self.activeFetches.add(1) }) { active in
        let _ = self.peakInFlight.update { old in if active > old { active } else { old } }
        return .ok(self.fetchOnce(job, feeder: feeder))
    } onExit: { _ in
        let _ = self.activeFetches.add(-1)
    }
}
```

On a successful response, `fetchOnce` uses `let lp = job.localPath`.
It hands text to [`plan`](#from-one-page-at-a-time-to-two), which calls
these two helpers before entering the actor.

```finch,ignore
func candidate(_ link: ExtractedLink, depth: Int) -> Candidate {
    let item = FrontierItem(url: link.resolved, depth: depth, isAsset: link.isAsset)
    let lookup = Candidate(item: item, path: nil)
    guard let url = uri.parse(item.url).ok() else { return lookup }
    guard self.seedUri.isSameOrigin(url) else { return lookup }
    if !item.isAsset {
        guard depth <= self.config.maxDepth else { return lookup }
        guard isWithinWebRoot(webRoot: self.webRoot, candidate: url) else { return lookup }
    }
    let path = localPathForUrl(url, webRoot: self.webRoot, isHtml: !item.isAsset)
    return Candidate(item: item, path: .some(path))
}

func htmlLinks(_ body: String, base: uri.Uri) -> [ExtractedLink] {
    let rx = self.rx
    par let links = extractLinks(body, base: base, rx: rx)
    par let index = extractSearchIndexLinks(body, base: base, rx: rx)
    return links.appending(contentsOf: index)
}
```

This is where `fetchOnce` adds work to the shared worklist. The actor
has already returned by the time `feeder.pushAll` can wait for space.

```finch,ignore
let isText = kind != .binary
let bodyText = if isText { resp.text().unwrapOr("") } else { "" }
let base = uri.parse(item.url).unwrapOr(self.seedUri)
let plan = self.plan(bodyText, base: base, depth: item.depth, kind: kind)
if !plan.toFetch.isEmpty { feeder.pushAll(plan.toFetch) }
return .ready(FetchedPage(
    item: item, base: base, response: resp, proto: proto, contentType: contentType,
    bodyText: bodyText, kind: kind, localPath: lp, urlToLocal: plan.urlToLocal,
    netMs: netMs, startMs: startMs, archivedAt: archivedAt, spanContext: spanCtx
))
```

The worker pool overlaps fetching, rewriting, compression and file
writes. One consumer writes batches to the manifest database.

```finch,ignore
func crawl<DB: sql.SqlExecutor>(
    _ seed: PlannedFetch,
    store: ManifestStore<DB>
) -> Result<([ArchivedEntry], Int), String> {
    return tasks.withPool(limit: self.config.concurrency) {
        let pipeline = streams.worklist(
            seeds: [seed],
            dedupBy: { job in urlDedupKey(job.item.url) }
        ) { job, feeder in
            self.fetchStage(job, feeder: feeder)
        }
            .tryParMap { page in self.prepareStage(page) }
            .tryParMap { page in self.writeStage(page) }

        var entries: [ArchivedEntry] = []
        var inserted = 0
        for batch in pipeline.batched(size: 50, flushAfterMs: 100) {
            var rows: [ArchivedEntry] = []
            for result in batch {
                let entry = result?
                rows = rows.appending(entry)
            }
            guard !rows.isEmpty else { continue }
            inserted += store.insertBatch(rows).mapError { error in
                f"failed to insert manifest rows: {error}"
            }?
            entries = entries.appending(contentsOf: rows)
        }
        return .ok((entries, inserted))
    }
}
```

### Two workers and the last slot

The limit of two includes the seed. Either worker may arrive first.
The whole run should fetch one additional page, with a usable rewrite
for both spellings of its URL.

```finch,ignore
@Test
func testOneFetchForTwoSpellings() {
    let frontier = Frontier(seed: "https://site.test/", path: "index.html", maxPages: 2)
    let dir = FrontierItem(url: "https://site.test/docs/", depth: 1, isAsset: false)
    let index = FrontierItem(url: "https://site.test/docs/index.html", depth: 1, isAsset: false)
    let path = "docs/index.html"
    let a = Candidate(item: dir, path: .some(path))
    let b = Candidate(item: index, path: .some(path))

    par let first = frontier.admit([a], rewrite: true)
    par let second = frontier.admit([b], rewrite: true)

    let jobs = first.toFetch.appending(contentsOf: second.toFetch)
    precondition(jobs.count == 1)
    precondition(jobs[0].localPath == path)
    precondition(first.urlToLocal[dir.url] == .some(path))
    precondition(second.urlToLocal[index.url] == .some(path))
}
```

[Back to the walkthrough](#the-web-archiver) · [Contents](#contents)
