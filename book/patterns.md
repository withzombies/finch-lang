# Design patterns in Finch

Two screens request the same report. One closes before the network
reply arrives. Should Finch cancel the fetch? The answer depends on
who still needs it. [Observer](patterns-behavior.md#observer) controls
which screens receive updates. [Single Flight](patterns-concurrency.md#single-flight)
shares the fetch and cancels it when the last interested caller leaves.
[Timeout](patterns-reliability.md#timeout) limits each caller's wait.

This guide covers 74 patterns, including the 23 from
[Design Patterns](https://www.informit.com/store/design-patterns-elements-of-reusable-object-oriented-9780201633610).
Start with a question below, follow [one request through the design](pattern-review.md),
or [find a pattern by name](#alphabetical-index).

| Chapter | Patterns | Question |
| --- | ---: | --- |
| [Creating objects](patterns-creation.md) | 5 | Who can construct a valid value? |
| [Composing types](patterns-structure.md) | 7 | How can a wrapper change behavior while preserving an interface? |
| [Coordinating behavior](patterns-behavior.md) | 11 | Which decisions belong in a trait, an enum or a closure? |
| [Values, functions, and resources](patterns-values.md) | 11 | What survives a copy or an early return? |
| [Application boundaries and persistence](patterns-application.md) | 14 | Where should validation and transactions happen? |
| [Concurrency and coordination](patterns-concurrency.md) | 14 | Who owns a task, its result and its cancellation? |
| [Reliable services and messaging](patterns-reliability.md) | 12 | What can safely happen twice? |

## Reading the examples

Examples are independent unless a section explicitly reuses an earlier
definition. Assume the application supplies its domain types, local
helpers and imports. Top-level statements illustrate a function body
with a compatible return type for `?`. The
[prelude](prelude.md) lists the functions available without imports.
The examples describe the Finch design. There is no compiler yet.

## What to review first

These eight cases expose limits that matter even when the local code
is short. The last column gives an observable check for each design.

| Pattern | Who owns the guarantee? | How to check it |
| --- | --- | --- |
| [Middleware](patterns-application.md#middleware) | The dispatcher ends the acquired span in `onExit`. | Cancel a parked handler. Count one finish. |
| [Circuit Breaker](patterns-reliability.md#circuit-breaker) | A scoped permit admits one recovery probe. | Refuse a second caller, cancel the first and admit another probe. |
| [Single Flight](patterns-concurrency.md#single-flight) | The service owns the fetch. Each caller owns a wait. | Cancel the last waiter, start again and deliver the old result late. Only the new fetch may answer. |
| [Publish Subscribe](patterns-concurrency.md#publish-subscribe) | Each subscriber chooses its own loss policy. | Stall the dashboard. Verify the audit log still records every event. |
| [Select](patterns-concurrency.md#select) | One owner assigns a job, or one lock operation claims a ready slot. | Offer two jobs. One take leaves the other queued. Independent destructive reads cannot promise this. |
| [Typestate](patterns-values.md#typestate) | A shared phase guards an irreversible action across aliases. | Start twice through different handles. Count one transmission attempt. |
| [Active Record](patterns-application.md#active-record) | Storage enforces uniqueness across retries. | Lose the reply to an insert and retry. Check for a single row. |
| [Saga](patterns-reliability.md#saga) | Durable state records each transition and its recovery work. | Stop after an external effect. Resume without duplicating the effect. |

## Alphabetical index

| Pattern | Finch approach |
| --- | --- |
| [Abstract Factory](patterns-creation.md#abstract-factory) | A family of related products |
| [Active Record](patterns-application.md#active-record) | Return a saved value with its new ID and version |
| [Actor](patterns-concurrency.md#actor) | One supervised owner runs typed closures |
| [Adapter](patterns-structure.md#adapter) | A local wrapper implements a trait |
| [Bidirectional Graph](patterns-values.md#bidirectional-graph) | Strong children and a weak parent link for trees |
| [Bridge](patterns-structure.md#bridge) | An abstraction parameterized by its implementation |
| [Builder](patterns-creation.md#builder) | Immutable configuration and validation |
| [Bulkhead](patterns-reliability.md#bulkhead) | Isolate capacity by workload |
| [Cache Aside](patterns-reliability.md#cache-aside) | Load on miss and populate a cache |
| [Chain of Responsibility](patterns-behavior.md#chain-of-responsibility) | First handler to return a value |
| [Circuit Breaker](patterns-reliability.md#circuit-breaker) | Release a single recovery permit on scope exit |
| [Command](patterns-behavior.md#command) | A request represented as data |
| [Competing Consumers](patterns-reliability.md#competing-consumers) | Multiple workers share one durable subscription |
| [Composite](patterns-structure.md#composite) | A recursive enum with an array of children |
| [CQRS](patterns-application.md#cqrs) | Separate a command from its read model |
| [Data Mapper](patterns-application.md#data-mapper) | Convert a storage row through a factory |
| [Data Transfer Object](patterns-application.md#data-transfer-object) | A dedicated wire struct |
| [Dead Letter Queue](patterns-reliability.md#dead-letter-queue) | Quarantine unprocessable messages |
| [Decorator](patterns-structure.md#decorator) | A wrapper preserves the wrapped trait |
| [Dependency Injection](patterns-application.md#dependency-injection) | Supply dependencies in a constructor |
| [Event Sourcing](patterns-application.md#event-sourcing) | Rebuild state from an ordered event log |
| [Facade](patterns-structure.md#facade) | A module exposes a smaller operation |
| [Factory Method](patterns-creation.md#factory-method) | A factory fixes its product type and reports creation errors |
| [Fan-in](patterns-concurrency.md#fan-in) | Merge ready feeds without blocking on idle ones |
| [Fluent Interface](patterns-values.md#fluent-interface) | Methods returning replacement values |
| [Flyweight](patterns-structure.md#flyweight) | Share immutable backing data |
| [Fork Join](patterns-concurrency.md#fork-join) | Join at first read and signal propagated failures immediately |
| [Functional Core and Imperative Shell](patterns-values.md#functional-core-and-imperative-shell) | Pure decisions surrounded by effects |
| [Future](patterns-concurrency.md#future) | A scoped result binding |
| [Idempotent Consumer](patterns-reliability.md#idempotent-consumer) | Deduplicate in the transaction that applies an event |
| [Identity Map](patterns-application.md#identity-map) | One instance per ID within a session |
| [Interpreter](patterns-behavior.md#interpreter) | Evaluate a small language with an enum |
| [Iterator](patterns-behavior.md#iterator) | Open a scoped cursor and advance it with `next()` |
| [Lazy Initialization](patterns-values.md#lazy-initialization) | Cache a value in a task-local class |
| [Loan Pattern](patterns-values.md#loan-pattern) | Keep a checkout alive through ordinary ARC |
| [Mediator](patterns-behavior.md#mediator) | One coordinator owns the interaction |
| [Memento](patterns-behavior.md#memento) | Save a value snapshot for undo and redo |
| [Middleware](patterns-application.md#middleware) | Dispatch once and end the trace on every exit |
| [Model View Controller](patterns-application.md#model-view-controller) | Separate input handling from rendering |
| [Model View ViewModel](patterns-application.md#model-view-viewmodel) | Derive presentation state from the model |
| [Monitor](patterns-concurrency.md#monitor) | A data-owning mutex protects a state transition |
| [Newtype](patterns-values.md#newtype) | One-field structs with independent trait conformances |
| [Null Object](patterns-values.md#null-object) | A do-nothing implementation |
| [Object Pool](patterns-concurrency.md#object-pool) | Reuse a clean session after its last owner releases it |
| [Observer](patterns-behavior.md#observer) | A registration stores a weak owner and passes it to the handler |
| [Pipes and Filters](patterns-concurrency.md#pipes-and-filters) | Deliver ready results in completion order with optional `limit:` |
| [Ports and Adapters](patterns-application.md#ports-and-adapters) | A domain trait with replaceable infrastructure |
| [Producer Consumer](patterns-concurrency.md#producer-consumer) | Pull when the consumer is ready |
| [Prototype](patterns-creation.md#prototype) | A value snapshot with selected changes |
| [Proxy](patterns-structure.md#proxy) | A substitute controls access to a real object |
| [Publish Subscribe](patterns-concurrency.md#publish-subscribe) | Choose snapshot or durable delivery per subscriber |
| [RAII](patterns-values.md#raii) | Final release of a resource class |
| [Railway-oriented programming](patterns-values.md#railway-oriented-programming) | Explicit results and early propagation |
| [Rate Limiter](patterns-reliability.md#rate-limiter) | Refill and spend tokens in one critical section |
| [Repository](patterns-application.md#repository) | A collection-shaped domain API |
| [Request Reply](patterns-reliability.md#request-reply) | Correlate each response with one waiting caller |
| [Retry](patterns-reliability.md#retry) | Bounded attempts with a labeled retry predicate |
| [Saga](patterns-reliability.md#saga) | Persist each transition and its recovery work |
| [Scatter Gather](patterns-concurrency.md#scatter-gather) | Pair each outcome with its supplier ID in completion order |
| [Select](patterns-concurrency.md#select) | One owner assigns one job and leaves the other queued |
| [Service Layer](patterns-application.md#service-layer) | One entry point per use case |
| [Single Flight](patterns-concurrency.md#single-flight) | Cancel the shared fetch when its last waiter leaves |
| [Singleton](patterns-creation.md#singleton) | Issue IDs with `add(1)` on a shared counter |
| [State](patterns-behavior.md#state) | Transitions over an exhaustive enum |
| [Strategy](patterns-behavior.md#strategy) | A function argument chooses the policy |
| [Supervisor](patterns-concurrency.md#supervisor) | One scope for the service lifetime |
| [Template Method](patterns-behavior.md#template-method) | Ordered normalization, validation and save hooks |
| [Timeout](patterns-reliability.md#timeout) | Separate local expiry from operation failure with `TimeoutError<E>` |
| [Transactional Outbox](patterns-reliability.md#transactional-outbox) | Store an event and business update atomically |
| [Typestate](patterns-values.md#typestate) | Types validate phases and shared state gates repeated attempts |
| [Unit of Work](patterns-application.md#unit-of-work) | A transaction retains one connection for related changes |
| [Value Object](patterns-values.md#value-object) | A validated struct |
| [Visitor](patterns-behavior.md#visitor) | Exhaustive operations over a closed data type |
| [Worker Pool](patterns-concurrency.md#worker-pool) | Bound admission before taking work |
