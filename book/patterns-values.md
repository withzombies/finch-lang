# Values, functions, and resources

Choose a struct for independently replaceable data. Use a class when
aliases must observe the same state, such as a [checkout](#loan-pattern)
or a [single-use submission](#typestate). For each resource, ask what
happens when a second reference survives the current call.

## Value Object

Represent a quantity whose identity comes entirely from its contents.

```finch
pub struct Quantity {
    let units: Int
}

impl Quantity {
    pub static func checked(_ units: Int) -> Result<Quantity, OrderError> {
        if units < 1 { return .err(.badQuantity) }
        return .ok(Quantity(units: units))
    }
}
```

Two quantities of three units compare equal. The required private
field `units` keeps construction and `copy` module-private. Making it
public would let importers manufacture zero unless the module also
[declares an initializer](construction.md#protecting-a-validated-value).

## Newtype

Use a [one-field struct](conformance.md#one-field-structs)
for each identifier domain.

```finch
struct OrderID { let raw: Int }
struct CustomerID { let raw: Int }

func receipt(_ id: OrderID) -> String {
    format(id.raw)
}

let label = receipt(OrderID(raw: 42))
```

**Reject** `receipt(CustomerID(raw: 42))`. The two IDs can have independent
[trait conformances](conformance.md#a-foreign-trait-and-a-foreign-type).
Expose selected operations through [explicit forwarding](conformance.md#explicit-method-forwarding).

## Null Object

Silence optional tracing without branching at every call.

```finch
trait Trace {
    func record(_ text: String)
}

struct Silent {}

impl Trace for Silent {
    func record(_ text: String) {}
}
```

Pass `Silent()` to a traced operation and expect identical results
without recorded events. If absence changes the business decision,
keep it visible with `T?`.

## Railway-oriented programming

Stop processing when the first stage reports an error.

```finch
func importOrder(_ text: String) -> Result<OrderID, ImportError> {
    let row = parseRow(text)?
    let order = validate(row)?
    return insert(order)
}
```

A validation failure skips insertion. All three stages advertise
`ImportError`. If the parser returns `ParseError` instead, convert it
before propagation with [`mapError`](errors.md#result-methods).

```finch
let row = parseRow(text).mapError { reason in ImportError.parse(reason) }?
```

## Functional Core and Imperative Shell

Keep pricing independent of the clock and database.

```finch
func due(_ cents: Int, credit: Int) -> Int {
    if credit >= cents { return 0 }
    return cents - credit
}

func invoice(_ id: Int) -> Result<Int, StoreError> {
    let account = loadAccount(id)?
    return .ok(due(account.balance, credit: account.credit))
}
```

Test `due(50, credit: 60)` without opening a database. Purity here is
a convention. A normal Finch function can perform I/O or park.

## Fluent Interface

Build a query without changing a reusable base.

```finch
struct Query {
    let limit: Int = 100
    let sort: String = "id"
}

impl Query {
    func limited(to count: Int) -> Query { self.copy(limit: count) }
    func sorted(by key: String) -> Query { self.copy(sort: key) }
}

let base = Query()
let page = base.sorted(by: "name").limited(to: 20)
assert(base.limit == 100 && base.sort == "id")
assert(page.limit == 20 && page.sort == "name")
```

[Declaration defaults](construction.md#defaults-on-immutable-fields)
supply the initial values. Each `copy` preserves omitted fields from
its receiver, so changing the limit keeps the new sort key. Discarding
the return value leaves the original query unchanged.

## Lazy Initialization

Calculate a preview only on the first read.

```finch
class Preview {
    let source: String
    var cached: String? = nil
}

impl Preview {
    func text() -> String {
        if let text = self.cached { return text }
        let text = summarize(self.source)
        self.cached = .some(text)
        return text
    }
}
```

Construct `Preview(source: "April")` and call `text()` twice through
different aliases. A non-reentrant summarizer runs once. The cache
belongs to one task. To share a pending load across callers, use
[Single Flight](patterns-concurrency.md#single-flight) and cache
completed values separately.

## RAII

Let the final reference clean up an input file on every ordinary exit.

```finch
func load(_ path: String) -> Result<String, IOError> {
    let file = File.open(path)?
    return file.readAll()
}
```

A failed read still releases the local reference. An escaped closure
retaining the file delays cleanup. Keep fallible flush or commit
explicit. For cleanup tied to a specific operation, use
[`scoped`](scoped.md) even if the object outlives that operation.

A library can [implement `Drop`](resources.md#user-defined-cleanup)
on a subscription handle class proven free of strong cycles. The hook
can deactivate a local slot, but cannot park on a network request.
Copying a struct containing the handle retains the same subscription.

## Loan Pattern

Use a checked-out connection for a query. Keep the handle
local when the caller only needs a record.

```finch
func lookup(_ id: Int, pool: Pool) -> Result<User?, DbError> {
    let connection = pool.checkout()?
    return connection.findUser(id)
}
```

Assume `connection.findUser(_:)` delegates to the [shared query](sync.md#one-query-across-three-receivers).
A missing row returns `.ok(nil)`. A failed checkout skips the query.
A failed query still releases the local reference. With
no other owner, this returns or retires the connection on every exit.

A same-task callback can deliberately extend the checkout.

```finch
func makeLookup(_ pool: Pool)
    -> Result<(Int) -> Result<User?, DbError>, DbError> {
    let connection = pool.checkout()?
    return .ok(connection.findUser(_:))
}
```

The bound method keeps its receiver. Call it twice and check that both
queries use the same session. Release the last callback alias and check
for one return. The [ARC rule](resources.md#strict-lifetimes-belong-to-operations)
gives the application control over how long it holds capacity. A strict
deadline for returning a loan is outside this pattern's guarantee.

## Typestate

Separate a draft request from a request ready for transmission.

```finch
let draft = Draft(body: "Hello")
let ready = draft.validate()?
let alias = ready
ready.send()?
alias.send()?
```

Requiring `Ready` prevents sending an unvalidated draft. It cannot
prove exactly one send because `Ready` can be copied. For single-use
effects, put the state transition in one task-local handle and return
a typed error on a repeated call. A remote receiver may also need an
[idempotency key](patterns-reliability.md#idempotent-consumer).

For example, this task-local gate permits one attempt through any alias.

```finch
enum Phase {
    case ready
    case spent
}

class Submission {
    let request: Ready
    var phase: Phase = .ready
}

impl Submission {
    func send() -> Result<Void, SendError> {
        let previous = self.phase
        self.phase = .spent
        return match previous {
            case .ready => transmit(self.request)
            case .spent => .err(.alreadyStarted)
        }
    }
}
```

Create `Submission(request: ready)` once. Set the phase before the
first possible suspension in `transmit`. A timeout leaves the attempt
spent. A second gate around the same request bypasses the check, so
this only protects one instance.

For callers in different tasks, put the phase in one shared mutex.
The request must itself be shareable or handled by a single owner task.

```finch
func sendOnce(_ request: Ready, gate: Mutex<Phase>)
    -> Result<Void, SendError> {
    let previous = gate.update { _ in Phase.spent }
    return match previous {
        case .ready => transmit(request)
        case .spent => .err(.alreadyStarted)
    }
}
```

Create `Mutex(Phase.ready)` once and pass the same gate to both callers.
[`update`](sync.md#the-mutex-owns-its-data) returns the previous phase.
Only one caller can observe `.ready`. It calls `transmit` after the
lock is released. Cancellation can leave the request unsent and the
gate spent. If retry matters, track an in-flight generation and define
how to recover an unknown outcome. This is a runtime check across
aliases. The compiler still checks which methods exist on a draft or
ready value.

## Bidirectional Graph

In a tree editor, the parent owns the children. The reverse
link lets a child navigate back while its parent exists.

```finch
class Node {
    var children: [Node] = []
    weak var parent: Node?
}

let parent = Node(parent: nil)
let child = Node(parent: nil)
parent.children = parent.children.appending(child)
child.parent = .some(parent)

if let ancestor = child.parent {
    highlight(ancestor)
}
```

Keep the child, release the last strong parent reference, and check
that [the parent field](weak.md#a-child-can-outlive-its-parent) reads
as `nil`. When reparenting, remove the old parent's child entry too.

An arbitrary graph may have no natural ownership direction. In that
case, let a graph own its nodes and store IDs for navigation, or use
[local cycle collection](cycles.md). Making every edge weak could let
nodes disappear while still needed.
