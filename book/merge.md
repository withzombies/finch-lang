# Merging streams

**Decision.** Read from whichever source has an item
ready. Preserve each source's order, bound read-ahead, and let the
consumer stop with ordinary loop control. Keep the channels private.

```finch
import streams

for event in streams.merge(local.events(), remote.events()) {
    show(event)
    if finished() { break }
}
```

The examples share one `import streams`. The module name is provisional.
See [the prelude](prelude.md#where-other-names-come-from) for which
operations are available without an import.

## Chain, zip and merge

**Proposal.** Give each operation its own name in `streams`. Suppose
`left` produces `[1, 2, 3]` and `right` produces `[10, 20]`. See also
[how the operations behave when a source stays open](comparisons.md).

| Call | Example output | When right is idle | When right ends |
| --- | --- | --- | --- |
| `streams.chain(left, right)` | `1, 2, 3, 10, 20` | Finish left before reading right. | End after both traversals. |
| `streams.zip(left, right)` | `(1, 10), (2, 20)` | Wait for the next pair. | Stop once exhaustion is observed. |
| `streams.merge(left, right)` | `1, 10, 2, 20, 3` | Keep delivering ready left items. | Drain left. |

Try `chain` for two consecutive log segments. This follows the
[iteration order of Python's `chain`](https://docs.python.org/3/library/itertools.html#itertools.chain).

```finch
for entry in streams.chain(morning.entries(), afternoon.entries()) {
    if matches(entry) { break }
}
```

Evaluate both source expressions as ordinary arguments. Open the
afternoon cursor only after the morning cursor ends. A match in the
morning leaves the afternoon cursor unopened. If the first feed stays
open forever, the second never gets a turn. Chaining needs a common
item type and adds no reader task of its own.

The pairs are fixed by position. The merge order shown is one possible
schedule. An idle timer would stall a zipped edit feed, so use merge
when either event should wake the loop.

```finch
let names = ["Ada", "Lin"]
let scores = [10, 20, 30]
for pair in streams.zip(names, scores) {
    print(pair)
}
```

Expect two `(String, Int)` pairs. **Reject** `streams.merge(names, scores)`
and `streams.chain(names, scores)` because there is no single item type.
To keep both kinds of event in a merged feed, wrap each in a case of
the same enum.

Try a pull implementation of zip first. Open both traversals under the
loop, read left then right for each pair, and close both on either end
or on early exit. Pairing itself needs no child tasks or `Send` bounds.
This can consume one unmatched left item when right ends. If left is
parked, the loop can only observe right's end after left responds.
Avoid this version for inputs where losing a read matters or prompt
detection of either end is required.

## Start with two inputs

Accept two independent sources whose item types agree. Their concrete
types can differ. The result is a lazy stream description suitable for
`for` and [bounded pipeline stages](flows.md#fan-in-and-a-bounded-pipeline).
Use [`Iterable`](iteration.md#do-streams-need-another-trait) for both
inputs. Each child opens its own cursor in its own traversal scope.
The [associated type](traits.md#who-chooses-the-item-type) `A.Iter`
names the cursor and `A.Iter.Item` names the item it produces.

```finch
pub func merge<A: Iterable & Send, B: Iterable & Send>(_ a: A, _ b: B)
    -> Merged<A, B>
    where A.Iter.Item == B.Iter.Item, A.Iter.Item: Send
```

For example, an edit feed and a replay log can both yield `Event`.
The equality makes the single `Send` bound cover both item types.
Reject an input yielding `Int` alongside one yielding `Event`. Two feeds
yielding the same task-local class also fail, this time on `Send`.

The first experiment requires shareable items and source descriptions
that are safe to open in separate child tasks. Each child keeps its own
task-local cursor. The bounds above check sharing and item types.
They cannot guarantee [independent readers](iteration.md#which-sources-can-open-independent-readers).
Document the input contract and test the source implementation. Two
aliases of one consuming queue compete for items. Merge cannot turn
them into two subscriptions. Reject a live task-local cursor or a
task-local database connection as input. Later evaluate exclusive `sending`
sources using the ordinary transfer checker.

No tasks start until iteration begins. Open both sources concurrently
under one supervised scope. A [source that fails to open](#when-a-source-fails-to-open)
can report its error while the other reader continues.
Use descriptions that open fresh, independent readers
for each traversal. Each reader lives for one loop. Reopening a live
feed does not promise replay. Keep existing [single-pass handles](iteration.md#single-pass-sources-and-resource-cleanup)
out of this first API. Fallible inputs below report failures as elements.

## Merging a collection

**Decision.** Also accept a finite collection of compatible sources.
Start with an array of one concrete source type. The same sharing
and item bounds apply as for the two-input form.

```finch
import streams

for event in streams.merge(feeds) {
    display(event)
}
```

Open every source concurrently in the traversal scope, with one
green thread per source. An empty array ends immediately. One parked
open or read must leave the others free to publish. Apply the same
opening error rule as for two inputs. A thousand sources mean up to
a thousand pending reads or items, plus source-owned buffers.
Use `buffer(capacity:)` explicitly for additional read-ahead.

## One slot per source

| Slot | What can happen next |
| --- | --- |
| Empty | The source task can start exactly one read. |
| Reading | Wait for one item, exhaustion, or cancellation. |
| Ready with an item | Keep the item until the consumer claims it. No further read. |
| Ended | No further reads or items. |

Keep a FIFO of ready source IDs. Enqueue a source once when its slot
becomes ready. Claim the front item and reopen that slot. A newly
refilled source rejoins at the tail. Avoid scanning idle readers.
When the queue is empty, check for exhaustion and register a waiter
under the same synchronization to prevent a lost wakeup. Release the
lock before parking, waking or calling source code.

[Readiness takes precedence](flows.md#deliver-ready-results-first).
An idle source never gets a reserved turn. When both sources stay
ready, alternate from whichever published first. Preserve each
source's own order. Cross-source order is unspecified. Finish once
all readers end and all slots drain.

## When would ordered merge help?

**Open proposal.** Reserve `streams.orderedMerge` for inputs already
sorted by the same key. Suppose one log offers timestamps 10 and 30.
Another offers 20 and 40. An ordered merge emits 10, 20, 30, 40.
If the second log stalls before its first event, even 10 must wait.
Its next event could be 5. A live feed would need to report a lower
bound on future timestamps to let the consumer advance safely.

For finite unsorted inputs, collect and sort. For consecutive segments
use `chain`. For live events prefer `merge`. Defer a sorted merge API
until a workload needs incremental sorted output.

## Different events and errors

Wrap unrelated events in an enum and map each feed before merging.
This also preserves the origin of an event when needed.

```finch
enum Update {
    case changed(Change)
    case tick(Int)
}

let edits = changes.map { change in Update.changed(change) }
let ticks = timer.map { tick in Update.tick(tick) }

for update in streams.merge(edits, ticks) {
    match update {
        case let .changed(change) => apply(change)
        case let .tick(tick) => refresh(tick)
    }
}
```

Here stream `map` is lazy and each transform is safe to run in its
source task. Assume the two input descriptions meet the same isolation
requirements as the base operation.

For matching `Result<Event, FeedError>` items the caller chooses the
failure policy.

```finch
for result in streams.merge(primary.events(), replica.events()) {
    let event = result?
    process(event)
}
```

Postfix `?` leaves the enclosing function and triggers loop cleanup.
A caller that wants partial results can instead `match` each item.
An error item alone never cancels the other input. A source can end
after emitting a terminal error. Exhaustion remains distinct from
an optional payload whose value is `nil`.

## When a source fails to open

**Decision.** A fallible source reports an opening failure as its
first item and then ends. For a feed of `Result<Event, FeedError>`,
`cursor(in:)` can return a cursor holding the opening error. Its
first `next()` returns `.some(.err(reason))` and every subsequent
call returns `nil`. A source that connects on its first read follows
the same rule. Release any partially acquired resources on failure.

Suppose the primary delivers event 1 while the replica is connecting.
The replica then reports a refused connection. Only after the caller
handles that error does the primary publish event 2.

```finch
for result in streams.merge(primary.events(), replica.events()) {
    match result {
        case let .ok(event) => process(event)
        case let .err(reason) => log(reason)
    }
}
```

Expect the caller to process 1, log one refusal and process 2.
Replace the `match` with `let event = result?` followed by
`process(event)` to propagate the refusal and drain the other reader.
Event 1 stays processed. **Reject** merging a source of `Event`
with one of `Result<Event, FeedError>` directly. Both must agree on
the item type. The caller can map plain events to successes first.

The merge treats every item alike. The error occupies the source's
single slot and takes its normal turn in the ready queue. There is
no wait for all sources to open and no special error priority.

If the scope closes during reader startup, stop admission, cancel
and drain admitted readers and release undelivered items. Propagate
the scope outcome. Never invent a `FeedError` or silently report
exhaustion. For recoverable overload, check the whole set of inputs
against an explicit budget before starting the traversal. A hidden
reader limit could leave the only ready source unstarted. Unrecoverable
[task allocation failure](tasks.md#task-limits-and-runtime-exhaustion)
is fatal, with no cleanup guarantee.

## Cancellation and delivery

On `break`, return, propagation, or cancellation, stop admitting reads,
wake all source tasks, cancel outstanding operations, drain the tasks,
and release undelivered items once. Mark the scope closed before
waking producers. A late completion must retire its item if the slot
can no longer accept it. A nonreturning foreign read can delay exit.

**Important limitation.** A loop that reads one item and breaks may
already have pulled an item from the other source. Use `streams.merge` for
continuous consumption where read-ahead is acceptable. For lossless
jobs, use a delivery and acknowledgement contract. For [atomic
selection](patterns-concurrency.md#select), give one owner control
over both queues and let it assign one job.

## Acceptance tests

- Count cursor opens. With the first input parked and the second ready,
  chain leaves the second unopened, pull zip waits for its first pair
  and merge emits the ready item. In a separate run, supply one left
  item and break out of chain. Check that the second factory never ran.
- Make both inputs ready, then hold one idle. Check per-source order,
  alternation when both are ready, and immediate progress on one side.
- End one input before its first item. End the other after a buffered
  item. Observe that item once before the loop ends.
- Stall the consumer. Verify each input has at most one outstanding
  read or buffered item. Resume and check that no item is duplicated.
- Cancel while a consumer waits and while both slots are full. Race
  cancellation against a late read. Count releases and live children.
- Compare handling a failure with `match` and propagating it with `?`.
  Reject mismatched item types and non-shareable source captures.
