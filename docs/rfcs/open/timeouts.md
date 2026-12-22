# RFC — What a timeout promises

**Status** — Proposed, not implemented. Today's rules stay in force until a
decision is made. *Today* describes the compiler at `cc1fe49` (December
2026). *Proposed* describes a possible change. The rules in force are in
[the tasks chapter](../../../guide/src/stdlib/tasks.md#taskswithtimeout).

## Summary

`tasks.withTimeout` already runs its block on the calling task. The block
needs nothing shareable. **That guarantee exists, so no new API is needed
for it.** It is one sentence in the guide, and no test is dedicated to it.

This RFC proposes to:

1. Write the guarantees down as a contract and test each one.
2. Fix a negative limit, which today means *no limit*.
3. Add one method that turns `TimeoutError<E>` into the caller's error.
4. Pass time limits as `Duration`, as a separate change.

It recommends against a timeout that abandons its block, a deadline object,
a way to extend a limit and a way to shield cleanup from one.

## Motivation

The `wisp` timeout middleware is one call around the next handler:
`tasks.withTimeout(milliseconds: limit) { next.call(req) }`. The handler may
hold a file or change a captured `var`. A compiler rule being fixed now asks
whether a closure stays on the calling task, so the answer for `withTimeout`
has to be a promise and not an accident.

### The promise holds today

```finch
import tasks

class Box { var n: Int = 0 }

func main() {
    let box = Box()
    var hits = 0
    let result = tasks.withTimeout(milliseconds: 1000) { () -> Result<Int, Never> in
        box.n += 1
        hits += 1
        return .ok(box.n)
    }
    print(f"{result.unwrapOr(-1)} {hits}")
}
```

It prints `1 1`. `Box` is not `Send`, and `hits` is a captured `var`. Neither
could go to another task. We also ran the block through a generic function, a
trait method, `any Handler`, two nested wrappers and a closure stored in a
struct. All of them compiled and changed the caller's own `Box`.

Inside the compiler, `parRace` marks its closures as crossing to another task
and `withTimeout` does not. The signatures a reader sees do not show this.

### A negative limit never expires

```finch
import tasks

func main() {
    let left = 100 - 130
    let result = tasks.withTimeout(milliseconds: left) { () -> Result<Int, Never> in
        tasks.sleep(milliseconds: 300)
        return .ok(1)
    }
    print(result.isOk)
}
```

This prints `true` after 300 ms. A limit of 0 skips the block, but -30 becomes
about 584 years. The mistake appears exactly when the budget has run out.

### Most callers flatten the error

There are 22 calls outside tests: 10 in `stdlib`, 1 in `examples` and 11 in
`finch-wisps`. In 14 of them the caller turns `.expired` into one case of its
own error. Of the rest, 4 ignore the result, 3 act on expiry and 1 takes an
optional. In 9 of the 14 the block already returns the caller's error type, and
they still need a three-way `match` or a helper function.

## Guide-level explanation

A timeout limits how long a block may run. The block runs where you wrote it,
on your task, so it can use everything the code around it can use.

```finch
import tasks

enum LoadError: Equatable { case tooSlow }

func load(_ ms: Int) -> Result<Int, LoadError> {
    tasks.sleep(milliseconds: ms)
    return .ok(ms)
}

func main() {
    let result = tasks.withTimeout(milliseconds: 20) { load(5000) }
    print(result == .err(.expired))
}
```

It prints `true` after about 21 ms. The block stops at its next wait or loop
iteration. Finch waits for its cleanup and its children, and then returns.
Nothing keeps running. A call into native code has to return first. If it can
take long, give it its own limit or use a [child process](../closed/processes.md).

To return your own error, say what *too slow* means:

```finch,ignore
func bounded(_ ms: Int) -> Result<Int, LoadError> {
    tasks.withTimeout(milliseconds: 20) { load(ms) }
        .mapError { e in e.flattened(expired: .tooSlow) }
}
```

`bounded(0)` gives `.ok(0)`. `bounded(5000)` gives `.err(.tooSlow)`.

## Reference-level explanation

### 1. The contract

**Recommendation:** put this list in the tasks chapter and in the comment on
`withTimeout`. Add the missing tests.

| Guarantee | Test today |
| --- | --- |
| The block runs on the calling task. Its captures, result and error need not be `Send`. | Runtime only: [`timeout_preserves_task_identity…`](../../../crates/finch-rt/tests/sync_and_scopes.rs). **Missing** for captures in Finch code, and through a trait, `any` and a stored closure |
| The block runs at most once. A limit of 0 skips it. | [`deadlineUsesEarliestTimeAndSkipsExpiredWork`](../../../stdlib/tasks/tasks_tests.finch) |
| A negative limit skips it too. | **Missing, and false today** |
| The block stops at a wait or a loop iteration, tail recursion included. | [`tail_recursion.rs`](../../../crates/finchc/tests/tail_recursion.rs), [`structured.finch`](../../../stress/rust_callbacks/profile/src/structured.finch) |
| `onExit` and `Drop` run, and all children finish, before the call returns. | [`timeout_preserves_task_identity…`](../../../crates/finch-rt/tests/sync_and_scopes.rs), [`recursive_tasks.rs`](../../../crates/finchc/tests/recursive_tasks.rs) |
| A block that returned before the deadline keeps its result. | [`deadlineUses…`](../../../stdlib/tasks/tasks_tests.finch), [`timeout_preserves…`](../../../crates/finch-rt/tests/sync_and_scopes.rs) |
| A result finished after the deadline is dropped once. The caller gets `.expired`. | Partly: [`cancellation_boundaries.finch`](../../../stress/cancellation_boundaries.finch) uses a loop, which stops early. **Missing** for a late native call and a late error |
| Children inherit the deadline. | [`deadlineUses…`](../../../stdlib/tasks/tasks_tests.finch) |
| A nested limit can shorten the time, never extend it. | [`deadlineUses…`](../../../stdlib/tasks/tasks_tests.finch) |
| If an outer limit ends first, code after the inner call does not run. | [`outer_timeout_overrides_inner…`](../../../crates/finch-rt/tests/sync_and_scopes.rs), [`cancellation_boundaries.finch`](../../../stress/cancellation_boundaries.finch) |
| A blocking library call does not start after the deadline. | [`exhausted_budget_cannot_start_a_write…`](../../../crates/finchc/tests/ergo_compiler_e2e.rs) |

**Not guaranteed:** a latest time of return, that an effect did not happen,
or that a remote server stopped. A file written before the deadline stays,
although the caller sees `.expired`. An error that arrives late is lost.

#### How late can it be?

Measured on macOS arm64 (M5 Max). Rows with a range are ten release runs. The
others are one run.

| What the block was doing | Limit | Returned late by |
| --- | --- | --- |
| Sleep, mutex wait, semaphore wait | 20 ms | 0.9–1.2 ms |
| Loop with arithmetic, a call, allocation or `yieldNow` | 20 ms | 0.0–1.0 ms |
| SQLite query | 20 ms | under 0.1 ms |
| Failing system DNS lookup | 1 ms | under 0.5 ms |
| Child process | 20 ms | 2.4–2.6 ms |
| Child process that ignores the stop signal | 30 ms | 251 ms |
| Reading a 1 GB file at once | 5 ms | 246–335 ms |
| Argon2 password hash | 5 ms | 378–390 ms |
| Rust binding that sleeps 300 ms | 20 ms | 285 ms |
| Recursion with no loop, `fib(40)` | 20 ms | 1253 ms |

A busy loop *is* interrupted, because the compiler puts a check in loops. It
puts none in an ordinary call, so recursion outside tail position runs to the
end. Treat that as a bug to investigate, since a check in every call may cost
too much. Until then the contract should name it.

#### Closures and traits

The planned rule says that a closure given to a trait method stays on the
calling task unless the method is marked otherwise. `withTimeout` fits
without a marker. A method that forwards its closure to `withTimeout` keeps
that promise. A method that forwards to `parRace` breaks it and needs the
marker. [Sendable closures](../closed/sendable-closures.md) concern storage. A
timeout calls its block and never stores it, so it needs no `& Send`.

### 2. A block that cannot be interrupted

**Recommendation:** do not offer a general hard timeout.

To return while the work still runs, someone else must own the work. It has
to run on another task and OS thread, or in a process. On a thread, everything
it touches must be `Send` or moved, because the caller goes on using its own
data. This is the one case where the task requirement cannot be avoided. It
also breaks the rule that every task ends before its scope does, and each
abandoned call keeps a thread busy.

Finch has the useful cases already:

- DNS lookup gives its thread an owned name. The caller can leave.
- A Rust adapter can use [`finch_runtime::blocking`](../../../guide/src/rust-runtime.md#what-happens-when-the-caller-leaves)
  with owned inputs. The caller can leave and the unused result is dropped.
- `Command.timeoutMs` kills a process, which really ends the work.

The author of an operation knows whether it is safe to abandon. A caller does
not.

### 3. The shape of the result

**Recommendation:** keep `Result<T, TimeoutError<E>>`. Add one method:

```finch,ignore
impl<E> TimeoutError<E> {
    /// The operation's own error, or `expired` if time ran out.
    pub func flattened(expired: E) -> E
}
```

The five-line `match` that ends `http.httpWithDeadline` becomes
`result.mapError { e in e.flattened(expired: .timeout) }`.

| Option | For | Against |
| --- | --- | --- |
| The method above | Needs no new trait or boundary. Serves the 9 calls directly. In the other 5, map the operation's error inside the block | The caller writes `mapError` |
| `withTimeout(…, expired: .timeout)` | Shortest for the 9 | A second way to start a timeout |
| A trait: the error knows how to say *timed out* | Shortest call | Every error type needs an `impl`. `String` and other modules' errors have no obvious one. The meaning is far from the call |
| `T?` | Short | Loses the error. `.ok()` does it already |
| Expiry as an ordinary error inside the block, as in Swift | One layer | Code in the block could catch it and carry on |

The draft for reading SQL rows uses a trait, `FromSqlError`, so that a library
can turn a database error into the caller's. One general trait
`FromError<Source>` could serve both. We tried it. The compiler does not put
the source type into the method (`E0272`) and rejects a second implementation
on one type (`E0265`). If Finch allows this later for SQL, timeouts can use it.
Do not add a second special trait for them.

A block that cannot fail still needs `() -> Result<Int, Never> in`. Guessing
`Never` when the error is unknown would hide a real mistake. Leave it.
`TimeoutError` has no text form at `cc1fe49`. That is being added separately.

### 4. Units

**Recommendation:** fix negative limits now, by treating them as 0. Move to
`Duration` in one separate change before 1.0.

The labels do name their unit, so the unit is rarely the problem. The meaning
of zero and below is:

| Operation | 0 | Negative |
| --- | --- | --- |
| `tasks.withTimeout` | Expires at once | **No limit** |
| `http` `withTimeoutMs` | No limit | No limit |
| `process` `Command.timeoutMs` | No limit | Error |
| `process` `waitWithTimeout` | Looks once | Error |
| `dns.lookup` | Fails | Fails |
| `watch.watchOnce` | Looks once | Looks once |
| `http.Server` `readTimeoutMs` | No limit | Error |
| `websocket.Options` `timeoutMs` | Error | Error |

The proposed rule is that zero means no time is left and `nil` means no limit.
A call becomes `tasks.withTimeout(Duration.milliseconds(250)) { load(id) }`.

`Duration` cannot be negative, and `subtractingClamped` stops at zero. The bug
above could not be written. Calls get longer, because `.seconds(5)` works only
for enum cases today. Allowing it for static functions first would keep them
short.

Counted in `.finch` files, guides and Rust tests, 308 arguments in 96 files
limit time in `finch-lang`, and 62 in 16 files in `finch-wisps`. There are 154
and 26 calls to `sleep`. Other `…Ms:` arguments, such as retry delays, add about
235. Some of those are points in time and would stay. The edit is mechanical,
except where 0 means *no limit*.

### 5. One deadline for several operations

**Recommendation:** nothing to add. Put the operations in one block.

```finch
import tasks

func main() {
    let left = tasks.withTimeout(milliseconds: 60) { () -> Result<Int, Never> in
        tasks.sleep(milliseconds: 40)
        return .ok(tasks.withTimeout(milliseconds: 5000) { () -> Result<Int, Never> in
            .ok(tasks.remainingMilliseconds() ?? -1)
        }.unwrapOr(-1))
    }
    print(left.unwrapOr(99) <= 20)
}
```

It prints `true`. The inner call asked for five seconds and got what was left.
The deadline is an absolute time on a monotonic clock, so nothing drifts. A
separate deadline value would matter only outside the block, where
`remainingMilliseconds()` can be passed on.

### 6. Limits on single operations

**Recommendation:** keep them. Fix the exceptions below.

HTTP, process, socket and watch calls with a 5000 ms limit all stopped in
31–37 ms inside a 30 ms block. With a 30 ms limit inside a 5000 ms block, HTTP
and process calls returned their own error, and the code went on. The shorter
limit wins, and each level reports its own expiry.

| Exception | Found by |
| --- | --- |
| SQLite and HTTP notice a deadline but not a cancellation. After a token was cancelled at 30 ms, a query ran its full 1.5 s and a request its full 2.0 s limit. | Running |
| SQLite, and HTTP with no limit of its own, hand an ordinary error to the block at the deadline. The block can log it before it stops. The final result is still `.expired`. | Running |
| Postgres and MySQL calls close the connection. They send the server no request to stop, so the query may go on. | Reading |
| `waitWithTimeout` leaves the child process running. This is documented. | Reading |

The first one matters most. `http.Server` stops its handlers with a token, so
it has to wait for one that is inside a SQLite query.

### 7. Extending, idle limits and shielding

**Recommendation:** add none of them.

- **Extending.** No call site does it. It would break the promise that an
  outer limit is final.
- **Idle limits.** A timeout around each read is an idle limit already. The
  `wisp_mail` client uses one per step inside one for the whole message. The
  HTTP server gives more time to a client that makes progress. That is the only
  such case, and its rule is its own.
- **Shielding.** Trio needs it because cleanup can wait. In Finch, `onExit` and
  `Drop` must be short and may not wait, and they already run after the
  deadline. Work that waits, such as a commit, belongs in the block.

## Drawbacks

- A written contract limits later changes to the runtime.
- `flattened` lets callers hide that a call timed out.
- `Duration` touches more than 350 limits and makes most calls longer.
- HTTP, its server and process commands read 0 as *no limit*. Code that passes
  0 to them has to pass `nil`.

## Rationale and alternatives

**Only document and test.** This is the smallest useful step, and the others can
be refused without affecting it. Without it, no test fails if the promise breaks.

**Run the block on a child task.** The caller could then stop waiting early.
Every block would need shareable captures, so a `wisp` handler could not use an
open file from outside it.

## Prior art

**Swift** had this same debate. SE-0526, `withDeadline`, was returned twice and
then accepted in 2026. It says that many existing versions need a `@Sendable`,
escaping closure, which is "hard to compose in isolated context". It rejected
that because the block could not use its actor's state. It waits for the block
after cancelling it, and returns a late result as a success. The first version
wrapped errors like `TimeoutError<E>`. The reviewers objected that a real
failure arriving late gets the wrong cause. Swift now puts a reason on the
cancellation error. Finch has the same loss, listed under *not guaranteed*.

**Kotlin** documents that a timeout may happen "even after the block finishes
executing but before the caller gets resumed", so returning a resource needs
care. In Finch a discarded value is released and its `Drop` runs. In Kotlin a
limit of 0 or less skips the block.

**Python** changed `wait_for` in 3.7 to wait for the cancelled work. A race with
completion could still swallow a cancellation. Version 3.12 rebuilt it on
`asyncio.timeout`, which runs in the current task. That limit can be moved.

**Trio** uses nested scopes, each with a deadline. Its author showed that
`timeout=` arguments do not combine. A deadline can change, and cleanup can be
shielded. **Go** passes a deadline in a context, and an earlier parent wins.
Cancelling "does not wait for the work to stop".

**Rust.** Tokio's `timeout` drops the future. One that never yields can finish
late without an error. Whether dropping loses data depends on each future,
which Tokio calls cancellation safety.

**Others** return early and leave the work running: Java's `orTimeout`, .NET's
`WaitAsync` and Elixir's `Task.yield`. Stephen Toub's advice for .NET is that
you can cancel the wait and not the work. In Erlang a late reply could reach
the caller's mailbox until OTP 24. Java's `StructuredTaskScope` waits for its
threads, and one that ignores interrupts can delay it "indefinitely".

## Unresolved questions

1. Should recursion without a loop check for a deadline, and what does it cost?
2. Is `Duration` wanted before 1.0? If so, should `.seconds(5)` work first?
3. Should a late error be kept, for example as a value inside `.expired`?
4. Should Postgres and MySQL ask the server to stop a cancelled query?
5. We measured on macOS only. Does reading a large file on Linux stop sooner?

## Future possibilities

`CancellationError` has the same shape and could gain the same method. Large
file reads could check the deadline between blocks.

## References

- Swift: [SE-0526](https://github.com/swiftlang/swift-evolution/blob/main/proposals/0526-deadline.md),
  [first return](https://forums.swift.org/t/returned-for-revision-se-0526-withdeadline/86438),
  [acceptance](https://forums.swift.org/t/accepted-with-modifications-se-0526-withdeadline/88645)
- Kotlin: [comments in `Timeout.kt`](https://github.com/Kotlin/kotlinx.coroutines/blob/master/kotlinx-coroutines-core/common/src/Timeout.kt)
- Python: [`asyncio` tasks](https://docs.python.org/3/library/asyncio-task.html#timeouts), [issue 86296](https://github.com/python/cpython/issues/86296)
- Trio: [reference](https://trio.readthedocs.io/en/stable/reference-core.html#cancellation-and-timeouts), [Timeouts and cancellation for humans](https://vorpus.org/blog/timeouts-and-cancellation-for-humans/)
- [Go `context`](https://pkg.go.dev/context), Tokio [`timeout`](https://docs.rs/tokio/latest/tokio/time/fn.timeout.html) and [`select!`](https://docs.rs/tokio/latest/tokio/macro.select.html#cancellation-safety)
- Java: [`CompletableFuture`](https://docs.oracle.com/en/java/javase/21/docs/api/java.base/java/util/concurrent/CompletableFuture.html), [JEP 525](https://openjdk.org/jeps/525)
- .NET: [`WaitAsync`](https://learn.microsoft.com/en-us/dotnet/api/system.threading.tasks.task.waitasync), [Toub, 2012](https://devblogs.microsoft.com/pfxteam/how-do-i-cancel-non-cancelable-async-operations/)
- Erlang [`gen_server`](https://www.erlang.org/doc/apps/stdlib/gen_server.html), Elixir [`Task`](https://hexdocs.pm/elixir/Task.html)
