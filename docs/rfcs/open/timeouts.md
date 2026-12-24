# RFC — What a timeout promises

**Status** — Accepted on 23 December 2026, being built. The [plan](#plan) has the steps. Steps 1, 2,
4 and 6 and the HTTP half of step 3 are done. [What became a `Duration`](#what-became-a-duration)
has the inventory of step 4. Today's rules stay in force until each step lands. *Today*
describes the compiler at `cc1fe49` (December 2026). *Proposed* describes a possible change. The rules in force are in
[the tasks chapter](../../../guide/src/stdlib/tasks.md#taskswithtimeout).

## Summary

`tasks.withTimeout` already runs its block on the calling task. The block
needs nothing shareable. **That guarantee exists, so no new API is needed
for it.** It is one sentence in the guide, and no test is dedicated to it.

This RFC proposes to:

1. Write the guarantees down as a contract and test each one.
2. Fix a negative limit, which today means *no limit*.
3. Add one method that turns `TimeoutError<E>` into the caller's error.
4. Pass time limits as `Duration`, as a separate change before 1.0.
5. Stop a recursion at its deadline, if that costs almost nothing.
6. Ask PostgreSQL to stop a query that nobody waits for any more.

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
`withTimeout`. Add the missing tests. *Done.* The rules are in
[the chapter](../../../guide/src/stdlib/tasks.md#what-you-can-rely-on).

| Guarantee | Test |
| --- | --- |
| The block runs on the calling task. Its captures, result and error need not be `Send`. | Runtime: [`timeout_preserves_task_identity…`](../../../crates/finch-rt/tests/sync_and_scopes.rs). Captures in Finch code, through a trait, `any` and a stored closure: [`aBlockChangesWhatItsCallerOwns`](../../../stdlib/tasks/timeout_tests.finch). Result and error: [`aResultAndAnErrorNeedNotBeSend`](../../../stdlib/tasks/timeout_tests.finch) |
| The block runs at most once. A limit of 0 skips it. | [`deadlineUsesEarliestTimeAndSkipsExpiredWork`](../../../stdlib/tasks/tasks_tests.finch) |
| A negative limit skips it too. | [`aNegativeLimitSkipsTheBlock`](../../../stdlib/tasks/timeout_tests.finch). False before step 1 |
| The block stops at a wait or a loop iteration, tail recursion included. | [`tail_recursion.rs`](../../../crates/finchc/tests/tail_recursion.rs), [`structured.finch`](../../../stress/rust_callbacks/profile/src/structured.finch) |
| `onExit` and `Drop` run, and all children finish, before the call returns. | [`timeout_preserves_task_identity…`](../../../crates/finch-rt/tests/sync_and_scopes.rs), [`recursive_tasks.rs`](../../../crates/finchc/tests/recursive_tasks.rs) |
| A block that returned before the deadline keeps its result. | [`deadlineUses…`](../../../stdlib/tasks/tasks_tests.finch), [`timeout_preserves…`](../../../crates/finch-rt/tests/sync_and_scopes.rs) |
| A result finished after the deadline is dropped once. The caller gets `.expired`. | [`cancellation_boundaries.finch`](../../../stress/cancellation_boundaries.finch) uses a loop, which stops early. A late native call: [`aLateResultIsDroppedOnce`](../../../stdlib/tasks/timeout_tests.finch). A late error: [`aLateErrorIsDroppedOnceAndABlockCanRecordItsOwn`](../../../stdlib/tasks/timeout_tests.finch) |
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
| Reading a 1 GB file at once | 5 ms | 246–335 ms, Linux 233–241 ms |
| Argon2 password hash | 5 ms | 378–390 ms |
| Rust binding that sleeps 300 ms | 20 ms | 285 ms |
| Recursion with no loop, `fib(40)` | 20 ms | 1253 ms, Linux 1801–1819 ms |

The Linux numbers are five release runs on arm64 with 10 cores, at `4a4b8fac`, while a
test suite was running.

A busy loop *is* interrupted, because the compiler puts a check in loops. It
puts none in an ordinary call, so recursion outside tail position runs to the
end. [Section 8](#8-a-recursion-without-a-loop) proposes a repair. Until then
the contract should name it.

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

**Recommendation:** keep `Result<T, TimeoutError<E>>`. Add one method. *Done.*

```finch,ignore
impl<E> TimeoutError<E> {
    /// The operation's own error, or `expired` if time ran out.
    pub func flattened(expired: E) -> E
}
```

The five-line `match` that ended `http.httpWithDeadline` became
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

*Done in step 1:* a negative limit leaves no time in `tasks.withTimeout` and in `http`
`withTimeoutMs`, where the request returns `.timeout` and sends nothing. There, 0
meant *no limit* until step 4. The table shows the state before both steps.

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
above could not be written. A permit and a pool, which have a `waitingAtMost:`,
would take a `Duration` too.

**Write the type out.** `.seconds(5)` works only for enum cases today. Finch does
not look up static functions that way, and the compiler tells the caller to write
the type. `Duration.seconds(5)` is a few letters longer, has one spelling and needs
no change to the language. If Finch allows the short form one day, these calls stay
valid. So the units need not wait for it.

Counted in `.finch` files, guides and Rust tests, 308 arguments in 96 files
limit time in `finch-lang`, and 62 in 16 files in `finch-wisps`. There are 154
and 26 calls to `sleep`. Other `…Ms:` arguments, such as retry delays, add about
235. Some of those are points in time and would stay. The edit is mechanical,
except where 0 means *no limit*.

#### What became a `Duration`

Step 4 found these public operations that took or returned a time as a number. In the last
column, *none* means the old and the new form agree about 0. A negative number was an error,
0 or no limit, depending on the operation. It can no longer be written.

| Module | Operations | What 0 meant, if it changed |
| --- | --- | --- |
| `tasks` | `sleep`, `withTimeout`, `remainingMilliseconds`, `retry`, `RetryPolicy` | none |
| built in | `Semaphore.withPermit`, `Socket.connect`, `Stream.batched` | `batched`: no limit |
| `connections`, `sql`, `sqlite`, `redis` | `waitingAtMost`, `openingAtMost`, `replacingAfter`, `pingingAfterIdle`, `waitLimit`, `stillBusy`, the two default limits, `checkDriver` | none |
| `redis` | `setEx`, `advanceClock`, in seconds | none |
| `http` | `Request`, `Server.bind` with its five limits, `withRetries`, `resilientClient`, `RetryingTransport` | request, `readTimeout`, `bodyTimeout` and `writeTimeout`: no limit |
| `websocket` | `Options`, `AcceptOptions` | `pingInterval`: no pings |
| `process` | `Command.timeoutMs`, `pipeline`, `waitWithTimeout`, `ProcessError.timedOut` | the first two: no limit |
| `dns` | `lookup`, `HostResolver`, `DnsClient.query` | none |
| `watch` | `watchOnce`, `poll`, `batches`, `eventStream`, `watchPull` | none |
| `fmt`, `log`, `trace` | `durationMs`, `elapsedMillis`, `durationMillis` | none |

[The table for users](../../durations.md) has the old and the new form of each call. A test,
`public_times_are_durations_or_have_a_reason`, fails when a public name says a time and its
type is a number. It lists the exceptions with their reasons: points in time and calendar
steps, measurements in microseconds and the `ttl` of a DNS record.

**The resolution stays 1 ms.** The runtime takes milliseconds everywhere, so no limit, pause
or interval loses anything. Only the microseconds that `log` and `trace` record would. They
stay numbers. A finer `Duration` can come later without changing a call.

**`Duration` needs `import time`.** The prelude stays small, and `time` imports no other
module outside its tests, so every module can import it without a cycle. Adding the type to
the prelude later breaks nothing.

**A constant `Duration` is a constant.** Defaults of arguments and fields and a module `let`
must be known to the compiler, and `time.Duration.seconds(30)` was not. The compiler now
evaluates the five factories when their argument is a constant.

**The numbers under the library did not change.** The runtime still reads 0 as *no limit* for
a process and a buffered HTTP request. The library answers a limit of zero itself and never
sends it. `rt_stream_batched` now takes a negative number for *no limit*, so 0 can mean *flush
at once*.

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

*Done for HTTP in step 3:* a request notices a cancelled token at once, and code after a
stopped request does not run. The task waits for libcurl's sockets without a thread. That
was necessary: a task that has started stays on its thread, so a request that blocked the
thread could also hold up the task that wanted to cancel it. A SQLite query still blocks its
thread. Its progress check notices a token, but only if the task that cancels can run.

Because threads no longer limit the number of requests, the runtime does. The limit is one
running request for every eight files that the process may open. All threads share the idle
connections, sorted by host.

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

### 8. A recursion without a loop

**Built.** On one fast core of a quiet Linux arm64 machine `fib` is 3% faster than before and a
second recursive program 20%. No benchmark got slower beyond the noise.

A function that calls itself has no point where it can stop. The simple repair is a check in
every call. A loop of one turn makes today's compiler add one, so we could measure it:

| Linux arm64, five release runs | Plain | With a check in every call |
| --- | --- | --- |
| `fib(38)` | 695–706 ms | 1498–1546 ms |
| `fib(40)` with a limit of 20 ms, late by | 1801–1819 ms | 0 ms |

It stops on time and takes **2.2 times as long**. That is too much. There is a cheaper way.
A function that calls itself already asks at its start whether enough stack is left:

```text
is there room for my frame?   yes: go on       (the usual case)
                              no:  slow path   (link another piece of stack)
```

When a task has to stop, the runtime claims that no stack is left. The next call then takes the
slow path, which looks for the real reason. The usual case gets no new instruction.
[Go did this](https://github.com/golang/go/blob/go1.23.0/src/runtime/preempt.go) for years.

**What it costs.** The first version of this section expected a second cost: that recursive
functions would have to start returning a status, which callers test. That was wrong. Every
ordinary Finch function returns one already, with or without a loop. The 2.2 above is the loop
and its check alone. The processor's own counter gives, for `fib(38)` with 126 million calls:

| Linux arm64, release | Instructions | For each call |
| --- | --- | --- |
| Today | 9.68 billion | 76.6 |
| With the stack check | 9.18 billion | 72.6 |
| With a check in every call | 24.67 billion | 195.1 |
| With the stack check, `fib` changed to return its value without a status | 6.52 billion | 51.6 |

The question about the stack became four instructions shorter, because it now compares with one
number instead of two. The status costs 21 instructions, but we pay them today. A program grows
by about 4 KB for the runtime, and by 0.3 and 0.6% in all for the two largest programs in
`examples/`. The limits were: no program in `scripts/bench-finch.py` more than 2% slower, and
`fib` at most 10% slower.

**How the mark works.** Each task has one atomic number, its *floor*: the lowest address that a
frame may reach. A cancellation is recorded first and then sets the floor above every address.
The number belongs to the task and not to the thread. The other thread need not know where the
task runs, and a task that has finished or has not started is no special case. Three rules close
the races:

- The task replaces the floor when it moves to another piece of stack, in one atomic step that
  leaves a mark alone. Go may [lose a mark here](https://github.com/golang/go/blob/go1.23.0/src/runtime/stack.go#L938),
  because it asks again. A deadline is reported once.
- The slow path removes the mark *before* it looks for the cancellation. A mark that arrives
  later stays for the next call.
- While the cancellation is active the mark goes back, so callers further up stop as well.
  During cleanup it stays away, and the end of the cleanup puts it back.

**Which functions stop.** Those from which a chain of calls leads back to themselves, also through
other functions, closures and traits. An indirect call counts as a call to every function of that
type. This includes some functions that never recurse. For them it only adds a place where a
cancellation can end them. All other functions ignore the mark and run on.

**Values.** The called function owns its arguments, so somebody has to release them if it never
starts. The compiler adds a small second function that does only this and reports the
cancellation. From there the usual path runs `onExit` and `Drop`. No native frame is skipped,
because each function returns.

**What still runs to its end:** a recursion inside a closure that Rust calls on its own stack, a
recursive `hash` or `equals` of a dictionary key until that one call returns, and any native call.

**Not built:** the same mark could ask a long recursion to let another task run. Today only loops
do that. It would cost nothing on the usual path, but it needs its own rules, because a task must
not switch while Rust code is on its stack.

### 9. An error that arrives late

**Recommendation:** do not keep it. `.expired` stays without a value.

After the deadline an error is usually a *consequence* of it. A socket reports that it was
closed, SQLite that it was interrupted. Finch cannot tell these from a real failure without
guessing. `.expired(late: error)` would show misleading errors most of the time, and each
`match` would have to handle a value that few callers want.

A block that wants its own error can record it, because it runs on the caller's task:

```finch,ignore
var failure: LoadError? = nil
let result = tasks.withTimeout(milliseconds: 250) {
    load(id).mapError { e in
        failure = .some(e)
        return e
    }
}
```

The contract should say that a late error is dropped, and the guide should show this.

### 10. Telling the database server

**Recommendation:** yes for PostgreSQL, by default. Not for MySQL, where the guide should
show the server's own limit.

Closing a connection does not end a query on the server. It can go on, hold locks and use a
core, although nobody reads its answer.

**PostgreSQL** has a message for this. The client opens a second connection and sends the
number of the first one with a secret that the server gave it. The driver reads past that
secret today and would have to keep it. The server never answers, and the message can arrive
after the query has ended. Drivers that keep the connection therefore risk that it stops the
*next* query. pgx sleeps 100 ms to avoid that. Finch closes the connection anyway, so there
is no next query. The rules would be:

- The cancelled task does not wait. It closes its connection and hands the message on.
- At most one message for each connection that a pool may open, with a time limit and the
  same TLS settings. If it fails, nothing more happens.
- `close()` on a pool waits for none of them.

**MySQL** has only `KILL`, with a number and no secret. It needs a second connection with a
full login. If a load balancer or a failover sends that login to another server, the same
number can belong to somebody else's query of the same user. That is a rare and very
confusing failure, so it should not happen by default. MySQL can limit a query itself:

```sql
SELECT /*+ MAX_EXECUTION_TIME(1000) */ name FROM birds
```

The limit applies to `SELECT` statements that only read. The guide should show it, and
`statement_timeout` for PostgreSQL, which also helps if the program itself is gone.

## Drawbacks

- A written contract limits later changes to the runtime.
- `flattened` lets callers hide that a call timed out.
- `Duration` touches more than 350 limits and makes most calls longer.
- If recursive functions can stop, a cancellation can end them at more places than today.
- A burst of cancelled queries opens as many short connections to PostgreSQL.
- HTTP, its server and process commands read 0 as *no limit*. Code that passes
  0 to them has to pass `nil`.

## Rationale and alternatives

**Only document and test.** This is the smallest useful step, and the others can
be refused without affecting it. Without it, no test fails if the promise breaks.

**Run the block on a child task.** The caller could then stop waiting early.
Every block would need shareable captures, so a `wisp` handler could not use an
open file from outside it.

## Prior art

### What a timeout does with its block

| System | What it does | What it teaches |
| --- | --- | --- |
| **Swift** | [SE-0526](https://github.com/swiftlang/swift-evolution/blob/main/proposals/0526-deadline.md), `withDeadline`, was returned twice and accepted in 2026. It says that many existing versions need a `@Sendable`, escaping closure, which is hard to use inside an actor. It rejected that and waits for the block after cancelling it. | The same choice as Finch, after a long debate. The block stays with its caller. |
| **Kotlin** | A timeout may happen "[even after the block finishes executing](https://github.com/Kotlin/kotlinx.coroutines/blob/master/kotlinx-coroutines-core/common/src/Timeout.kt) but before the caller gets resumed", so returning a resource needs care. A limit of 0 or less skips the block. | Finch releases a dropped value and runs its `Drop`. A negative limit should skip the block here too. |
| **Python** | `wait_for` waits for the cancelled work [since 3.7](https://docs.python.org/3/library/asyncio-task.html#timeouts). A race with completion could still swallow a cancellation. Version 3.12 rebuilt it on `asyncio.timeout`, which runs in the current task. | It moved step by step to what Finch does |
| **Trio** | Nested scopes, each with a deadline. Its author showed that [`timeout=` arguments do not combine](https://vorpus.org/blog/timeouts-and-cancellation-for-humans/). Cleanup can be shielded. | One block for several operations. Finch needs no shield, because cleanup may not wait. |
| **Go** | A [context](https://pkg.go.dev/context) carries a deadline, and an earlier parent wins. Cancelling "does not wait for the work to stop". | Nested limits behave the same. Work that goes on in the background is what we avoid. |
| **Rust**, Tokio | [`timeout`](https://docs.rs/tokio/latest/tokio/time/fn.timeout.html) drops the future. One that never yields can finish late without an error. | Finch checks in loops, so a busy loop does stop |
| **Java**, **.NET**, **Elixir** | [`orTimeout`](https://docs.oracle.com/en/java/javase/21/docs/api/java.base/java/util/concurrent/CompletableFuture.html), [`WaitAsync`](https://learn.microsoft.com/en-us/dotnet/api/system.threading.tasks.task.waitasync) and [`Task.yield`](https://hexdocs.pm/elixir/Task.html) return early and leave the work running. [Stephen Toub](https://devblogs.microsoft.com/pfxteam/how-do-i-cancel-non-cancelable-async-operations/): you can cancel the wait and not the work. | A hard timeout has a price, which its caller cannot see |

### Stopping a recursion

| System | What it does | What it teaches |
| --- | --- | --- |
| **Go** | For years it interrupted only at the [start of a function](https://go.googlesource.com/proposal/+/refs/heads/master/design/24543-non-cooperative-preemption.md). It marked the stack as full, and the check that was there anyway did the rest. Tight loops never stopped, and checks in loops cost 7.8% on average. Go 1.14 switched to signals. | The exact opposite of our gap. We have the loops and lack the functions, and the free half is missing. Signals need a map of every instruction. |
| **OCaml** | Its [checks](https://github.com/ocaml/ocaml/pull/10039) are in loops and at the start of functions that can end in a tail call to themselves. A first version covered more functions and made code 6–11% larger. The final one needs 2.2–3.6%. | It accepts our gap. The authors note that the time is then limited only by the depth of the stack. `fib` shows that this can still be long. |
| **Erlang** | Every function call counts against a budget, after which another process runs. *(From memory.)* | It always works, in a virtual machine where a call costs more anyway |
| **Swift**, **Kotlin** | The code has to ask, with `Task.isCancelled` or `ensureActive()`. *(From memory.)* | Easy to forget. A Finch loop does it without being asked. |

### Units

| System | What it does | What it teaches |
| --- | --- | --- |
| **Kotlin** | [`withTimeout`](https://github.com/Kotlin/kotlinx.coroutines/blob/master/kotlinx-coroutines-core/common/src/Timeout.kt) first took a number of milliseconds and later a `Duration`. Both still exist. The [design](https://github.com/Kotlin/KEEP/blob/master/proposals/stdlib/durations-and-time-measurement.md) calls units in parameter names "prone to mistakes". | Change it before 1.0. Later it means two spellings for good. |
| **Go** | [`time.Duration`](https://pkg.go.dev/time#Duration) is a number, so `Sleep(5)` compiles and means 5 nanoseconds. | The type must not accept a plain number |
| **Rust** | [`Duration`](https://doc.rust-lang.org/std/time/struct.Duration.html) cannot be negative and is written `Duration::from_secs(5)`. | Writing the type out is accepted in practice |
| **Swift** | `.seconds(5)` works, because Swift finds static functions this way. | Shorter, and it needs a language rule that Finch does not have |

### A late error

| System | What it does | What it teaches |
| --- | --- | --- |
| **Swift** | The first version wrapped errors, like `TimeoutError<E>`. Reviewers objected that a failure arriving late gets the wrong cause. Now the block's own error passes through, and `CancellationError` carries a reason. | Nothing gets lost, but the caller cannot be sure whether time ran out. We prefer the certain answer. |
| **Go** | The function returns its own error. [`context.Cause`](https://pkg.go.dev/context#Cause) says why the context ended. | Two places to look. The cause is one that the *caller* chose, not the late failure. |
| **Python** | `TimeoutError` replaces the cancellation, which stays attached as its cause. *(From memory.)* | Attaching costs little where every error has room for another. An enum case does not. |

### Telling the database server

| System | What it does | What it teaches |
| --- | --- | --- |
| **PostgreSQL** | A [cancel request](https://www.postgresql.org/docs/current/protocol-flow.html#PROTOCOL-FLOW-CANCELING-REQUESTS) goes over a new connection, with a secret. There is "no direct way to tell whether a cancel request has succeeded". | Send it and do not wait |
| **pgx** for Go | Closes the connection by default. A program can [choose to send the request](https://github.com/jackc/pgx/blob/master/pgconn/pgconn.go) and keep the connection. The source calls that "inherently racy" and sleeps 100 ms. | The danger comes from keeping the connection. We send the request and close it. |
| **tokio-postgres** for Rust | Hands out a [`CancelToken`](https://github.com/sfackler/rust-postgres/blob/master/tokio-postgres/src/cancel_token.rs). The program has to use it. | Easy to forget, so it should be the default |
| **asyncpg** for Python | Sends the request itself when a task is cancelled, and [waits for it](https://github.com/MagicStack/asyncpg/blob/master/asyncpg/protocol/protocol.pyx) before the next use | An automatic request works in a widely used driver |
| **go-sql-driver** for MySQL | [Closes the connection](https://github.com/go-sql-driver/mysql#contextcontext-support). A request to [stop the query as well](https://github.com/go-sql-driver/mysql/issues/731) was answered: not done. | The best-known driver leaves it out too |
| **MySQL** | [`KILL QUERY`](https://dev.mysql.com/doc/refman/8.4/en/kill.html) needs a login, and a user may stop only their own. [`MAX_EXECUTION_TIME`](https://dev.mysql.com/doc/refman/8.4/en/optimizer-hints.html) limits a reading `SELECT`. | A limit on the server cannot hit the wrong query |

## Plan

Each step can land alone.

| Step | Work | Go on if |
| --- | --- | --- |
| 1 | Write the contract, add the missing tests, treat a negative limit as 0. In `http`, where 0 is *no limit*, a negative one is a timeout. *Done.* | The tests pass on both systems. They do, on macOS and Linux arm64. |
| 2 | `flattened`, used in the nine calls that need it. *Done here:* five in `http`, `dns` and `websocket`. The other four are in `finch-wisps`. The new pool in `connections` can use it too. | |
| 3 | SQLite and HTTP notice a cancelled token. *Done for HTTP.* SQLite is on `wip/faster-locks-and-deadlock-check`. | A server stops while a handler is in a query. It does while a handler is in an HTTP request: [`aServerStopsWhileAHandlerWaitsForARequest`](../../../stdlib/http/cancel_tests.finch). |
| 4 | `Duration` for every limit, wait, pause and delay, with `nil` for *no limit*. One cutover, without a time in which both forms exist. [A script](../../../scripts/migrate-durations.py) makes the mechanical edits. *Done.* | No call takes a plain number of milliseconds, and none reads 0 as *no limit* |
| 5 | PostgreSQL: keep the secret and send the request | A test sees the query disappear on a real server, and 1,000 cancelled queries at once stay within the limit |
| 6 | The stack check for recursion. *Done.* | It stays within the limits in [section 8](#8-a-recursion-without-a-loop) |

## Unresolved questions

None. Decided on 23 December 2026:

- Recursion without a loop [stops at a deadline](#8-a-recursion-without-a-loop) through the
  stack check. The limits were 2% in the benchmarks and 10% in `fib`, and it met both (question 9).
- Limits become a `Duration` before 1.0, [written out](#4-units) as `Duration.seconds(5)` (10).
- A late error is [not kept](#9-an-error-that-arrives-late) inside `.expired` (11).
- A cancelled query is [stopped on the server](#10-telling-the-database-server) for PostgreSQL,
  by default. For MySQL the guide shows the server's own limit (12).

Also answered: a large file read on Linux is as late as on macOS.

## Future possibilities

`CancellationError` has the same shape and could gain the same method. Large
file reads could check the deadline between blocks.

## What was checked

- **Run:** the examples, the tables of late returns and the cost of a check in every call.
- **Read:** the linked sources, the stack check in the compiler and the login of both
  drivers. For Swift, the proposal and its reviews.
- **Counted:** instructions, sizes and times of the stack check for recursion, on Linux arm64.
- **Not run:** a cancel request and `KILL`. The limits in the plan are our choice.
- **Not tested:** x64.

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
