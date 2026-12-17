# Coordinating behavior

Use an exhaustive `match` when the domain defines a closed set of
actions. Accept a trait or closure when callers supply behavior.
For work that spans several calls, decide who owns the state and
who can stop it. [Iterator](#iterator), [Mediator](#mediator) and
[Observer](#observer) illustrate three different ownership choices.

## Chain of Responsibility

Try each route until one takes responsibility for the request.

```finch
trait Handler {
    func handle(_ request: Request) -> Result<Response?, RouteError>
}

func route(_ request: Request, through handlers: [any Handler])
    -> Result<Response, RouteError> {
    for handler in handlers {
        if let response = handler.handle(request)? {
            return .ok(response)
        }
    }
    return .ok(missingRoute())
}
```

An unmatched route returns `.ok(nil)`. Only that case advances to
the next handler. A response stops the search. An authorization
failure propagates immediately, so a later fallback cannot override
it. Keep the handlers in an array because precedence matters.
[Dictionary and set traversal](everyday.md#unordered-enumeration)
would make that precedence unreliable.

## Command

Queue edits for undo, replay, or later execution.

```finch
enum Edit {
    case rename(String)
    case clear
}

func apply(_ edit: Edit, to page: Page) -> Page {
    return match edit {
        case let .rename(title) => page.copy(title: title)
        case .clear => page.copy(body: "")
    }
}
```

Replaying the same ordered edits on the initial page reproduces the
result. Persist the data if replay matters. A stored closure could
capture a stale page or a live database handle.

## Interpreter

Represent simple filter expressions and evaluate against a row.

```finch
enum Filter {
    case minimum(Int)
    case all([Filter])
}

func accepts(_ rule: Filter, score: Int) -> Bool {
    return match rule {
        case let .minimum(n) => score >= n
        case let .all(rules) => rules.allSatisfy { child in
            accepts(child, score: score)
        }
    }
}
```

Assume a short-circuiting `allSatisfy`. The conjunction of minimums 3
and 7 accepts 7 and rejects 6. Adding a disjunction forces a review of
each exhaustive interpreter.

## Iterator

Walk one collection twice without interfering with another traversal.

```finch
let scores = [10, 20]
withScope { scope in
    let a = scores.cursor(in: scope)
    let b = scores.cursor(in: scope)
    let alias = a
    let first = a.next()
    let second = alias.next()
    let again = b.next()
}
```

Expect 10, 20 and 10 inside the optionals. The alias advances the
same cursor. A second cursor over the array starts at its first
element. Two readers of one [consuming queue](iteration.md#which-sources-can-open-independent-readers)
can divide the elements instead.

A `for` loop supplies the traversal scope and drains producers on
exit. Manual generic code passes the scope explicitly. The [cursor
optimization](iteration.md#avoiding-a-heap-allocation) must preserve
the alias behavior even if it removes the heap allocation.

## Mediator

Let selecting a report update related controls through one object.

```finch
class Editor {
    let preview: Preview
    let toolbar: Toolbar
}

impl Editor {
    func selected(_ page: Page) {
        self.preview.show(page)
        self.toolbar.enableSave(page.dirty)
    }
}
```

Neither control needs the other's identity. For a reverse link, give
the toolbar a stored `weak var editor: Editor?` and dispatch through
`self.editor?.selected(page)`. Retain the toolbar after closing the
editor and check that selection no longer calls the editor.

## Memento

Capture undo state before changing a document.

```finch
var document = Page(title: "Draft", body: "Revenue")
let before = document
document = document.copy(title: "Quarterly review")
let redo = document
document = before
```

After undo the title is `"Draft"`. The saved `redo` still contains the
new title. A [command](#command) records what to do. A memento keeps
the complete state needed to undo it. If a page contains a mutable
class, both snapshots share its identity. Capture the relevant value
fields separately before editing.

## Observer

Let a task-local view subscribe without the model keeping
it alive. Here the model stores one registration per subscriber.

```finch
let subscription = model.observe(owner: self) { view, event in
    view.render(event)
}
```

The library can implement this with a [weak property](weak.md) and
an ordinary stored function. The compiler [infers retention](closures.md)
from the registration, so the handler parameter needs no marker.
Here is the version for a concrete view.

```finch
class Registration {
    weak var owner: View?
    let slot: Slot
    var handler: ((View, Event) -> Void)?
}

impl Registration {
    func deliver(_ event: Event) -> Bool {
        if !self.slot.active { return false }
        guard let view = self.owner else { return false }
        guard let handler = self.handler else { return false }
        handler(view, event)
        return true
    }
}
```

The model stores the registration. Give the caller a [subscription
handle](resources.md#a-subscription-handle) pointing to the same `Slot`.
On `cancel()`, disable the slot, unlink the registration and clear its
handler before returning. A saved list of registrations can then skip
this entry without keeping its captures alive. A running call retains
its local handler. On a false result, remove the registration if present.

Suppose a callback holds the only reference to a pool checkout.
Cancel before the first event. With no call in progress the checkout
returns to the pool immediately, even if the model never emits again.
Dropping the last subscription handle also stops delivery immediately,
with removal deferred to the owning task's next cleanup point.

The callback must use its `view` argument. Capturing the outer `self`
recreates the cycle. If a target disappears while delivery is parked,
the local binding keeps it alive until the call finishes.

Use [pull iteration](flows.md#a-sequence-that-can-stop-early) when one
consumer owns the event loop. Reserve registration for a model that
needs to notify independently attached listeners. The application
can implement `observe(owner:)` with ordinary stored closures.

For a screen with a bounded lifetime, let a helper register its
listener on entry and cancel it on [scope exit](scoped.md).

```finch
return scoped(acquire: screen.subscribe) { subscription in
    screen.run()
} onExit: { subscription in
    subscription.disable()
}
```

**Reject** replacing `disable()` with `cancel()` here. Releasing an
arbitrary callback can tear down an unbounded collection in `onExit`.
Drain in-flight delivery separately.
An API accepting only a bare callback needs [another way to store the
weak link](weak.md#what-we-lose-without-weak-captures).

## State

Make invalid transitions visible at the call site.

```finch
enum Status {
    case draft
    case published
    case archived
}

func publish(_ status: Status) -> Result<Status, EditError> {
    return match status {
        case .draft => .ok(.published)
        case .published => .err(.alreadyPublished)
        case .archived => .err(.locked)
    }
}
```

Publishing twice fails on the second call. For an open set of states,
put transitions behind a trait and test every registered implementation.

## Strategy

Calculate the same quote using different fee rules.

```finch
func quote(_ cents: Int, _ fee: (Int) -> Int) -> Int {
    cents + fee(cents)
}

let standard = quote(1000) { amount in amount / 10 }
let fixed = quote(1000) { _ in 25 }
```

The results are 1100 and 1025. Here `quote` calls the fee function
once and retains nothing. The compiler can infer that the closure
stays local. Running strategies in parallel requires separate
[capture checks](closures.md).

## Template Method

Keep parsing and saving fixed. Let the caller supply the
steps that vary between imports.

```finch
func ingest(_ input: String, _ normalize: (Row) -> Row,
            validate: (Row) -> Result<Void, ImportError>,
            didSave: (Row) -> Void) -> Result<Void, ImportError> {
    let row = normalize(parseRow(input)?)
    validate(row)?
    save(row)?
    didSave(row)
    return .ok(())
}

let result = ingest(text) { row in
    row.copy(name: trim(row.name))
} validate: { row in
    checkRequiredFields(row)
} didSave: { row in
    preview.show(row)
}
```

A malformed input invokes no hooks. A failed validation skips both
the save and preview. Reject swapping the `didSave:` and `validate:`
blocks under the [call rules](calls.md#matching-the-blocks). A callback
after a successful save can be skipped by cancellation. For a mandatory
action on every exit, see [scoped cleanup](scoped.md).

When the steps belong to a type, put the shared algorithm in a
[default trait method](traits.md#default-trait-methods). For example,
`Queryable.queryOne` calls the receiver's `query` and checks the row
count. A conformance can replace the whole algorithm. Keep a step
that must run for every implementation in a separate function like
`ingest` above.

## Visitor

Add rendering without editing the document node declarations.

```finch
enum Node {
    case heading(String)
    case image(String, String)
}

func plainText(_ node: Node) -> String {
    return match node {
        case let .heading(text) => text
        case let .image(_, alt) => alt
    }
}
```

An accessibility checker can be another function over `Node`.
Adding a table case must break both functions until they handle it.
For independently supplied node types, a trait with `accept` and a
visitor with distinct method labels can express double dispatch. An
open set of nodes loses the compiler's exhaustive coverage check.
