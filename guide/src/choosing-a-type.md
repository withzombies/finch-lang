# Choosing a struct, class or actor

Two customers try to buy the last seat on a flight. A search result can
go stale. The airline's inventory must never sell that seat twice. And
while one customer waits for a payment provider, another should still
be able to search.

Those are three different jobs for a type.

| What the caller needs | Start with | What assignment gives you |
| --- | --- | --- |
| A fare, search result or receipt | `struct` | A value you can replace independently |
| One client or resource whose requests can overlap | `class` | Another reference to the same instance |
| One inventory that makes decisions in order | `actor` | Another reference to the same actor |

**Sharing alone doesn't require an actor.** Decide which operations must
take turns. If two calls can safely run side by side, a shared class can
keep that concurrency.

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

Both calls borrow the same client. Finch infers `Send` because its only
field is a fixed, shareable mutex. `withLock` returns a pair from the
closure. The first element replaces the protected value and the second
becomes the result of the call. Here both happen to be the new ID.
For this particular counter, `Atomic<Int>.add(1)` also does the job.

| While the first price request is waiting | Can the second call begin? |
| --- | --- |
| `quote` runs as a method on one actor | No. The actor still holds its turn. |
| `quote` holds a mutex for the entire request | It can enter the method, then waits for the same lock. |
| `quote` uses a mutex just to assign an ID | Yes. The two price requests can overlap. |

A parked green thread frees its worker to run other work. It **keeps**
any actor turn or lock it holds. The example checks unique IDs and the
final count. It makes no assumption about which call finishes first.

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
second decision sees both updated fields. The [website archiver](projects/website-archiver.md)
uses this division of work to admit URLs while downloads run in parallel.

## When to keep a class private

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
