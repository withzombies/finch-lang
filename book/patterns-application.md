# Application boundaries and persistence

Follow a report from a request to a stored revision and back to a
screen. Choose a [service](#service-layer) to coordinate a use case,
a [repository](#repository) to hide storage, and a [transaction](#unit-of-work)
when changes must succeed together. A [response type](#data-transfer-object)
decides which fields the caller sees.

These independent examples use application-defined database and UI
interfaces. Several follow [Fowler's enterprise application catalog](https://martinfowler.com/eaaCatalog/).

## Dependency Injection

Make time replaceable in a test.

```finch
struct FixedClock {
    let now: Int
}

impl Clock for FixedClock {
    func milliseconds() -> Int { self.now }
}

struct Expiry<C: Clock> {
    let clock: C
}

impl<C: Clock> Expiry<C> {
    func expired(at deadline: Int) -> Bool {
        self.clock.milliseconds() >= deadline
    }
}

let policy = Expiry(clock: FixedClock(now: 10))
assert(policy.expired(at: 10))
assert(!policy.expired(at: 11))
```

Use the [adapter's clock trait](patterns-structure.md#adapter).
The test covers equality at the deadline without sleeping. A generic
dependency preserves its concrete type. Use `any Clock` when a caller
chooses between different clock types at runtime.

## Ports and Adapters

Keep the export policy independent of storage.

```finch
trait Archive {
    func store(_ report: Report) -> Result<Void, ArchiveError>
}

func exportReport<A: Archive>(_ report: Report, to archive: A)
    -> Result<Void, ArchiveError> {
    if report.isDraft { return .err(.unfinished) }
    return archive.store(report)
}
```

Implement `Archive` on a disk adapter and an in-memory fake. Both
must observe zero writes for a draft. A foreign storage error needs
a deliberate translation at the adapter.

## Service Layer

Coordinate domain logic and persistence for a publish request.

```finch
func publishReport(_ id: Int, in reports: Reports)
    -> Result<Receipt, PublishError> {
    let report = reports.load(id)?
    let approved = approve(report)?
    return reports.saveAndRecord(approved)
}
```

Assume all three calls use `PublishError`. An approval failure skips
the write. Have two requests load the same draft. The store must
check the expected version, save the approved revision and append
its publication event in one transaction. Only one request can win.
Return a conflict to the other. See [Unit of Work](#unit-of-work).

## Data Transfer Object

Select only the fields that can leave the service.

```finch
import Json

struct ProfileResponse: Encode {
    let id: Int
    let name: String
}

let response = ProfileResponse(id: user.id, name: user.name)
let body = Json.encode(response)?
```

For a user named Rae with ID 7, expect exactly the keys `id` and
`name`. Adding a token to `User` leaves this response unchanged.
Adding it to `ProfileResponse` includes it in synthesis even if
private. A token without `Encode` makes that synthesis fail.
When every endpoint needs the same fields, a [handwritten `Encode`](reflection.md#redact-the-token-and-encode-the-user)
on `User` can select them directly and keep derived `Debug`.
[Encoding](encoding.md) must support strings for this example.

## Data Mapper

Keep database representation out of the domain model.

```finch
func mapPort(_ row: PortRow) -> Result<Port, PortError> {
    Port.parse(row.number)
}
```

The same validation applies to an invalid persisted port and one
entered by a user. A row containing zero must return
`.err(.outOfRange)`. The [handwritten decoder](decoding.md#validating-a-port)
also calls `Port.parse` and maps the error to `DecodeError`. Use a
separate [input record](reflection.md#validating-decoded-values)
when the caller needs the original `PortError`.

## Repository

Expose lookup without leaking queries or driver cursors.

```finch
trait ReportRepository {
    func find(_ id: Int) -> Result<Report?, StoreError>
}

func title<R: ReportRepository>(_ id: Int, in store: R)
    -> Result<String, StoreError> {
    let report = store.find(id)?
    guard let report else { return .ok("Missing") }
    return .ok(report.title)
}
```

A missing row gets a placeholder. A failed query stays an error.
Exercise both paths with a fake repository. The implementation can
share a [`Queryable` default](sync.md#one-query-across-three-receivers)
across database, connection and transaction lookups.

## Active Record

Saving a new row may allocate an ID and change a version.

```finch
impl Draft {
    func save(to db: Store) -> Result<SavedReport, StoreError> {
        db.insert(self)
    }
}

let saved = draft.save(to: db)?
```

The saved value carries the ID and version. The original draft
remains valid. Calling `save` twice can insert two rows because a
[struct receiver](construction.md) cannot write the ID back into
the draft.

For an application that already uses a repository, make the two
operations explicit. Assume the caller supplies a stable request ID.

```finch
let saved = reports.insert(draft, requestID: requestID)?
let updated = reports.update(saved.copy(title: "April"))?
```

Store the request ID with the insert under a uniqueness constraint.
Return the existing result on a matching retry. Reject reuse of the
ID with different input. Use the saved row's version to detect a stale
update. Here the example runs in the module that can copy the record.

## Unit of Work

Keep related edits in one transaction on one connection.

```finch
func persist(_ changes: Changes, pool: Pool) -> Result<Void, DbError> {
    let connection = pool.checkout()?
    let tx = connection.begin()?
    tx.write(changes.pages)?
    tx.writeIndex(changes.index)?
    return tx.commit()
}
```

The transaction retains the connection. Returning a transaction from
a helper is legal and keeps the checkout alive. A saved alias of the
same transaction observes the same commit state. Reject a second commit
with a typed error. For reads within the unit of work, pass `tx` into
the [shared query helper](sync.md#one-query-across-three-receivers).

If the index update fails, skip commit. An abandoned transaction must
leave the session marked dirty. Keep it out of circulation until a
[supervised owner](sync.md#a-mailbox-as-an-actor) completes rollback
or discards it. Final release cannot wait for network I/O. A commit
with an unknown outcome needs reconciliation before retry.

## Identity Map

Reuse a task-local class when loading the same row twice.

```finch
class Session {
    var users: [Int: User]
}

impl Session {
    func remember(_ user: User) -> User {
        if let existing = self.users[user.id] { return existing }
        self.users[user.id] = user
        return user
    }
}
```

Assume `User` is a class. Changing the first returned user is visible
through a subsequent lookup. Bound the session lifetime. A long-lived
map retains every user, and the class cannot cross tasks.

## Middleware

Let the dispatcher validate a request and invoke the
handler once. The body can return a typed error. End the trace even
when cancellation bypasses the ordinary result.

```finch
func dispatch(_ request: Request) -> Result<Response, RouteError> {
    return scoped(acquire: trace.startSpan) { span in
        span.record(request.id)
        let checked = validate(request)?
        let response = handle(checked)?
        return .ok(addHeaders(response))
    } onExit: { span in
        span.finish()
    }
}
```

The [prelude function](prelude.md#two-kinds-of-scope) declares the
`acquire:` label. The tracing library supplies `trace.startSpan`, a
bound method of type `() -> Span`. The label describes its job. The
method could have any name.

1. Pass the method itself. Writing `trace.startSpan()` here would pass
   an already-created span and fail the type check.
2. `scoped` calls the method once. As it receives the span, it arms
   cleanup before checking for cancellation.
3. The first block receives that span and produces
   `Result<Response, RouteError>`. The exit block receives the same
   span, even if cancellation arrived before validation began.

Use a bounded local `finish` and let a supervised exporter handle I/O.
Invalid input skips the handler. An error from either call reaches
the dispatcher as `.err` after the span ends. Cancel a parked handler
and verify that the span ends once and no headers are added.
[Response dispatch](scoped.md#results-and-cancellation-take-different-paths)
can use `match` to turn errors into responses. Streaming bodies need
their own lifetime after dispatch returns.

## Model View Controller

Translate a button press into a model change and render it.

```finch
func onIncrement(_ model: Counter, view: CounterView) -> Counter {
    let next = model.incremented()
    view.show(next.count)
    return next
}

model = onIncrement(model, view: view)
```

The controller returns the replacement value. A recording view can
verify exactly one render. Keep the view on its owning task.

## Model View ViewModel

Expose a screen-ready value that is easy to test.

```finch
struct ReportViewModel {
    let report: Report
    var title: String { self.report.title }
    var canPublish: Bool { self.report.isDraft && self.report.isValid }
}

let screen = ReportViewModel(report: report)
view.render(screen)
```

Assume `Report` is a struct. Editing a separate copy leaves the
rendered snapshot unchanged. Construct a new snapshot on each
revision. For live updates, keep the [subscription](patterns-behavior.md#observer)
on the view, store the owner weakly in the registration, and render
through the handler's view argument. Capturing the view strongly in
the handler would keep it alive.

## CQRS

Write to one interface and query a projection through another.

```finch
let revision = commands.rename(id: id, title: "April")?
let summary = queries.summary(for: id)?
if summary.revision < revision {
    showPending()
}
```

Delay the projection in a test. If the command returns revision 8
while the query returns 7, show pending state. Refresh the projection
when it catches up. Reissuing a successful command could create a
second event.

## Event Sourcing

Persist facts and rebuild the current state by replaying them.

```finch
func rebuild(_ events: [ReportEvent]) -> Report {
    var report = emptyReport()
    for event in events {
        report = apply(event, to: report)
    }
    return report
}
```

Read the array in revision order. An unordered [merge](merge.md)
or [parallel map](flows.md#fan-in-and-a-bounded-pipeline) can deliver
revision 8 before 7. Require contiguous revisions before applying
changes. Keep `apply` deterministic and free of external effects so
replay never sends a second notification. Check that replay after a
snapshot gives the same report as replay from the beginning.
