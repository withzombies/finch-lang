# Choosing a struct, class or actor

Two customers search for a flight with one seat left. Both can see a
price. Only one can buy the seat. Should the second customer have to
wait while the first customer looks up a fare?

**Use a shared class when calls can overlap. Use an actor when each
call must see the changes made by the previous call.** A struct is a
good fit for the quote each customer takes away.

| Start with | What assignment gives you | What happens in two tasks |
| --- | --- | --- |
| [`struct`](#a-struct-for-each-search-result) | An independent value | Each customer can change their own quote. |
| [`class`](#a-shared-class-for-overlapping-requests) | The same instance | Both tasks can call a shareable client at once. |
| [`actor`](#an-actor-for-the-last-seat) | The same actor | The inventory decides one sale at a time. |

The distinction between `class` and `actor` is **who takes turns and for
how long**. Both can have identity and both can be shared. A class lets
you protect just one step of an operation.

## A struct for each search result

```finch
struct Offer {
    let flight: String
    let cents: Int
    let seatsShown: Int
}

func main() {
    let original = Offer(flight: "F12", cents: 9000, seatsShown: 1)
    let discounted = original.copy(cents: 7500)
    precondition(original.cents == 9000)
    precondition(discounted.cents == 7500)
}
```

Each customer can hold a different quote. Neither quote owns the seat.
A copy preserves any references inside it. If an `Offer` contains a class
reference, both offers can still refer to the same object.

## An actor for the last seat

Keep the test and the change in a **single turn**. A method that checked
availability followed by a separate method that decremented it would
leave a gap where a second caller could take the seat.

```finch
actor Inventory {
    var remaining: Int
}

impl Inventory {
    func reserve() -> Bool {
        guard self.remaining > 0 else { return false }
        self.remaining -= 1
        return true
    }

    func seatsLeft() -> Int { self.remaining }
}

func main() {
    let seats = Inventory(remaining: 1)
    par let a = seats.reserve()
    par let b = seats.reserve()
    precondition(a != b)
    precondition(seats.seatsLeft() == 0)
}
```

Exactly one reservation succeeds. Finch leaves the identity of the
winner to the schedule. Callers can share the actor while its fields
stay isolated inside its methods.

## A shared class for overlapping requests

Suppose the client needs a sequence number for every quote. Allocating
the next number is a short update. Fetching the price might take seconds.

```finch
import tasks

struct Quote {
    let request: Int
    let cents: Int
}

class FareClient {
    let counter: Mutex<Int>
}

impl FareClient {
    func quote(_ cents: Int) -> Quote {
        let id = self.counter.withLock { last in
            let next = last + 1
            return (next, next)
        }
        // The lock has been released. Simulate waiting for a remote price.
        tasks.sleep(milliseconds: 10)
        return Quote(request: id, cents: cents)
    }
}

func main() {
    let fares = FareClient(counter: Mutex(0))
    par let first = fares.quote(9000)
    par let second = fares.quote(7500)
    precondition(first.request != second.request)
    precondition(first.cents + second.cents == 16500)
    precondition(fares.counter.read() == 2)
}
```

Both calls use the same client. Finch infers `Send` because every field
is a `let` and its type is safe to share. The mutex owns the integer.
The closure returns a pair. The first element replaces the protected
value and `withLock` returns the second to the caller. Here both are
the new ID.

Why use a class for this? A mutex has one owner. Putting it inside a
copyable struct would make it unclear what to copy. Two references to a
`FareClient` unambiguously reach the same counter. The lock protects only
the read, increment and write. Reading a snapshot with `read()` and then
writing the next value in a separate call would let both tasks issue
the same ID.

| While the first price request is waiting | Can the second call begin? |
| --- | --- |
| `quote` runs as a method on one actor | No. The actor still holds its turn. |
| `quote` holds a mutex for the entire request | It can enter the method, then waits for the same lock. |
| `quote` uses a mutex just to assign an ID | Yes. The two price requests can overlap. |

In this possible schedule, A starts first. The ID updates take turns in
both versions. Watch when B can begin to look up a price.

```text
                 Time moves to the right →
One actor        A  id  look up price
                 B                    id  look up price

Shared class     A  id  look up price
                 B      id  look up price
```

A parked green thread frees its worker to run other work. It **keeps**
any actor turn or lock it holds. The example checks unique IDs and the
final count. It makes no assumption about which call finishes first.

### When an atomic is enough

A request ID needs a single addition. `add(1)` increments the counter
and returns the new value as one operation.
Use a mutex when the update needs to inspect or replace several values together.

```finch
class FareClient {
    let counter: Atomic<Int>
}

impl FareClient {
    func nextRequest() -> Int { self.counter.add(1) }
}

func main() {
    let fares = FareClient(counter: Atomic(0))
    let sameClient = fares
    par let first = fares.nextRequest()
    par let second = sameClient.nextRequest()
    precondition(first != second)
    precondition(sameClient.counter.read() == 2)
}
```

## A class can own an actor

Use a class for the slow work and an actor for a decision that changes
several related fields. Here both callers can fetch prices. Only the
inventory decides whether a price is still valid when it sells a seat.

```finch
import tasks

actor Inventory {
    var remaining: Int
    var minimumCents: Int
}

impl Inventory {
    func sell(at cents: Int) -> Bool {
        guard self.remaining > 0 && cents >= self.minimumCents else {
            return false
        }
        self.remaining -= 1
        self.minimumCents += 100
        return true
    }
}

class BookingClient {
    let inventory: Inventory
}

impl BookingClient {
    func book(_ offer: Int) -> Bool {
        tasks.sleep(milliseconds: 5)  // Wait for the price service.
        return self.inventory.sell(at: offer)
    }
}

func main() {
    let stock = Inventory(remaining: 2, minimumCents: 7500)
    let client = BookingClient(inventory: stock)
    par let first = client.book(7500)
    par let second = client.book(7500)
    precondition(first != second)
}
```

One seat is still available, but the first sale raised the price. The
second decision sees both updated fields. `BookingClient` only stores
an actor reference, so a struct could also carry it. Copies would still
reach the same inventory. Choose a class if the client itself needs
identity or owns a counter, connection or lock.

### The same choice in the website archiver

In the [working archiver](projects/website-archiver.md), a
`FrontierItem` struct describes one URL. Workers share a `CrawlContext`
class that holds the HTTP client, cancellation token and active fetch
counter. Its `Frontier` actor decides whether a URL is new and assigns
its local path. Two pages can link to the same URL. The actor checks and
records that decision in one turn, then the workers download different
pages in parallel.

Making the whole crawler an actor and downloading inside a turn would
leave every other download waiting for the slowest site.

## When to keep a class in one task

A parser or draft order may have ordinary mutable fields. Keep it in a
single task. To give it to another task exclusively, use
[`move` at the call site](isolation-and-sending.md#handing-ownership-to-a-child).

**Reject** sharing this class across two children. Both could read the
same count and overwrite each other's updates. A `let` binding fixes
which object you hold, while the object's `var` field remains mutable.

```finch,compile_fail
class Draft { var count: Int }

func add(_ draft: Draft) -> Int {
    draft.count += 1
    return draft.count
}

func main() {
    let draft = Draft(count: 0)
    par let first = add(draft)
    par let second = add(draft)
    print(first + second)
}
```

Choose a [mutex or atomic](stdlib/sync.md) for a small, clearly bounded
update. Choose an [actor](actors-locks-and-cleanup.md#one-turn-per-actor)
when one owner should protect the rules for a whole group of fields.
Keep expensive operations outside either critical section when possible.
