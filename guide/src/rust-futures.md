# Calling Rust async functions from Finch

A terminal can sit for minutes waiting for the next key. In Finch Agent,
`terminal.nextInput()` looks like an ordinary call. Underneath, a Rust
`async fn` waits for a Crossterm event. While it waits, the same OS thread
can run a Finch task that finishes a background command.

The Finch caller gets the **answer**. The generated Rust wrapper keeps the
**future**, the object that remembers how to finish the operation. Use
[`par let`](green-threads.md#structured-parallelism-with-par-let) when two
calls can overlap. A single ordinary call waits for its answer.

## Try two calls

From the Finch checkout, run the package in `stress/rust_callbacks/futures`.
It includes the Rust library, its binding manifest and the Finch caller.

```sh
(cd stress/rust_callbacks/futures && finch run)
```

The library declares `pub async fn reply(text: &str) -> String`. It waits
for a signal from another thread, then puts brackets around the input.
Here is all the binding configuration needed for that one function.
The package selects several more functions for its cancellation checks.

```toml
[rust.callback]
crate = "callbacks"
path = "callbacks"
exports = ["reply"]
```

Bindgen recognizes `async fn` automatically. This shorter version of
`src/main.finch` uses the same package.

```finch,ignore
import callback

func main() {
    par let a = callback.reply("🐦\u{0}é")
    par let b = callback.reply("second")
    precondition(a == "[🐦\u{0}é]" && b == "[second]")
}
```

The arguments and results follow the usual
[Rust conversions](json-and-rust-interop.md#values-that-cross-the-boundary).
Even the embedded zero survives. The full program prints `futures drained: 1`
after it also checks optional byte buffers and cancels a pending call.

## What wakes the caller?

A **poll** asks a future whether its result is ready. A **waker** gives the
library a way to request another poll. Follow `reply` through one wait.

1. Finch registers a wait for the calling green task. Its worker enters Rust
   on the worker's native stack. The wrapper creates the future once and
   pins it at a stable address.
2. Rust checks a flag. On the first poll it gives a helper thread the flag
   and a copy of the waker, then returns `Poll::Pending`. The borrowed text
   stays on the caller's side.
3. The native call returns. Finch can now park the green task and use the
   worker's native stack for other tasks.
4. The helper sets the flag and calls `wake()`. The original worker polls
   the future again. It sees the flag, builds the string and returns
   `Poll::Ready`. The wrapper delivers the result and drops the future.

The wake only schedules another look. Rust still has to check the flag.
A wake can even arrive **before** step 3. Finch records it so the task
doesn't sleep through it. Each poll gets a fresh wait number. A waker
carries the task ID and that number, so a duplicate or a late wake can't
resume a later operation. When implementing `Future` by hand, keep the
latest waker whenever you return `Pending`.

The future stays on its original worker throughout the call. It can hold
an `Rc` or borrow `&mut self` across an `.await`. For example, Finch Agent's
`Screen::prompt` borrows the screen until input arrives. Only that task
reads the keyboard. A background task can hold a separate, shareable
`Notifier` that asks the screen to refresh.

## Where should a slow operation run?

| Rust operation | How to expose it | What the Finch worker does |
| --- | --- | --- |
| Quick calculation | Select a regular `pub fn` | Runs it directly until it returns. |
| Synchronous call that can block | List its Rust path in `blocking` in `finch.toml` | Parks the caller while the bounded pool runs the call. |
| Library future with a waker | Select a `pub async fn` | Polls on the caller's worker and parks between polls. |
| One blocking step inside an async function | Await `finch_runtime::blocking` with owned data | Polls the future locally while the pool handles that step. |
| Future that uses Tokio timers or sockets | Select the async function and set `runtime = "tokio"` | Polls locally with the Tokio drivers available. |

An `async fn` runs ordinary Rust code until it returns or reaches an
await that actually suspends. Calling `std::thread::sleep` or waiting for
a synchronous file read inside a poll ties up the worker. A loop can do
the same thing even if it repeatedly awaits already-ready values. Finch
can see the signature of an import. It cannot tell how long the code in
the library will take. Keep both polling and destruction short.

## Cancelling a pending call

Use the same [cancellation boundaries](green-threads.md#nested-cancellation-and-timeouts)
as for a Finch function. This standalone program uses a Finch timer to
stand in for a slow read. The first call hits its deadline. The second
returns the reader's own error.

```finch
import tasks

func readWithin(_ milliseconds: Int, _ read: () -> Result<Int, String>) -> Result<Int, TimeoutError<String>> {
    tasks.withTimeout(milliseconds: milliseconds) { read() }
}

func main() {
    let slow = readWithin(20) {
        tasks.sleep(milliseconds: 1000)
        return .ok(42)
    }
    precondition(slow == .err(.expired))

    let failed = readWithin(1000) { .err("closed") }
    precondition(failed == .err(.operation("closed")))
}
```

In the `sdk` package, `readWithin(20) { callback.suspend() }` does the
same thing with a pending Rust timer. If the deadline wins, Finch drops
the future on its owning worker while its borrowed inputs are still valid.
The function may never reach the line after `.await`. Put essential cleanup
in Rust `Drop`. Keep destructors bounded and return ordinary errors through
`Result`. A Rust panic must never unwind across the binding.

There are two different promises a blocking call can make.

- **A manifest `blocking` call can borrow its inputs.** Finch waits for
  that call to finish before it releases the inputs. Cancellation can
  therefore take longer than the deadline. Give the underlying operation
  its own timeout or a way to close it.
- **An SDK `blocking` job owns its inputs.** Cancellation can revoke a
  queued job. Once the pool starts it, the caller can leave and the job
  can still finish. Its unused result is dropped. Any file writes or
  other side effects may still happen.

## Using the optional Rust SDK

A future that already uses a waker needs no Finch dependency. To use the
Finch timer, blocking pool or local task groups, add the `finch-runtime`
crate to the adapter's `Cargo.toml`. This path is relative to
`stress/rust_callbacks/sdk/callbacks`. Adjust it for your checkout.
The final Finch executable provides the scheduler.

```toml
[dependencies]
finch-runtime = { path = "../../../../crates/finch-runtime" }
```

### Wait for several timers

Here is a small version of `sdk/callbacks/src/lib.rs`. Each child borrows
the same text. Its timer can run while the other timers are pending.

```rust
use finch_runtime::{TaskGroup, sleep, yield_now};
use std::time::Duration;

pub async fn timers(text: &str, count: usize) -> Result<usize, String> {
    let mut group = TaskGroup::new();
    for i in 0..count {
        group.spawn(async move {
            sleep(Duration::from_millis(1 + (i % 3) as u64)).await?;
            yield_now().await;
            Ok::<_, std::io::Error>(text.len())
        });
    }
    let mut total = 0;
    for result in group.join().await {
        total += result.map_err(|e| e.to_string())?;
    }
    Ok(total)
}
```

`spawn` adds a future. The first poll of `join()` starts the work. Each
pass polls every unfinished child at most once. The group returns all
results in submission order, including any errors. Dropping the group
or its pending join drops unfinished children. All of this happens in a
single Finch task, so children can share thread-local Rust state.

`sleep` registers a Finch timer. A zero duration finishes immediately.
Dropping the sleep disarms its timer. `yield_now().await` gives other ready
work a turn once the poll returns to Finch. It promises no particular
ordering. In a long calculation, check `finch_runtime::is_cancelled()`
between chunks and yield periodically. Cancellation can also take effect
without another poll.

The fixture uses two Finch tasks, each with 72 Rust children. Rust's
`str::len` counts UTF-8 bytes. The totals are 288 for `"🐦"` and 144 for
`"hi"`.

### Read a file or run an owned job

`read` copies a borrowed path into an owned path before submitting a
whole-file read to the pool. The bridge converts its `Vec<u8>` to
`[UInt8]`. For another synchronous API, move the data into a `blocking`
closure. Here the pool worker returns its thread ID to the adapter.

```rust
use finch_runtime::blocking;
use std::thread;

pub async fn read(path: &str) -> Result<Vec<u8>, String> {
    finch_runtime::read(path).await.map_err(|e| e.to_string())
}

pub async fn off_worker() -> Result<bool, String> {
    let owner = thread::current().id();
    let other = blocking(|| Ok(thread::current().id()))
        .await
        .map_err(|e| e.to_string())?;
    Ok(other != owner && thread::current().id() == owner)
}
```

Both the closure and its result must be `Send + 'static`. Copy a borrowed
`&str` to a `String` before capturing it. The pool has a bounded queue.
If it is full, submission returns `io::ErrorKind::WouldBlock` immediately.
Handle that error or limit concurrent submissions.

Run this example from its package directory so the test can read its
own `finch.toml`.

```sh
(cd stress/rust_callbacks/sdk && finch run)
```

Expect `SDK drained: 1`. The program also cancels a job that has already
started. It checks that the caller can return before the job finishes
and that the unused output is released exactly once.

## When the crate needs Tokio

Some libraries expect a current Tokio runtime even when another executor
polls their futures. Opt in for that import in `finch.toml`.

```toml
[rust.callback]
crate = "callbacks"
path = "callbacks"
runtime = "tokio"
exports = ["double", "entered", "waiting", "never", "drops"]
```

The adapter still declares its own Tokio 1.x dependency for any APIs it
calls. The generated wrapper creates a driver on first use, with one Tokio
worker for the import and the time and network drivers enabled. It enters
that context while polling or dropping each imported future. Ordinary
synchronous imports stay outside that context.

```sh
(cd stress/rust_callbacks/tokio_driver && finch run)
```

The example prints `42`. Its `double` future keeps an `Rc` on the Finch
worker and awaits a child created by `tokio::spawn`. The child sleeps
on a Tokio timer and runs on the Tokio worker. Finch resumes `double`
on its original worker. The example also cancels a pending timer and
checks that its destructor can still see the Tokio context.

Keep track of any tasks you spawn in Tokio. They have their own lifetime.
Dropping the outer future alone does not cancel a spawned Tokio task.
For children that should all end with the call, consider `TaskGroup`.

## Diagnosing a rejected binding

Run `finch check` or `finch lint` in the package. These checks catch
declaration and ownership problems before you run the application.

| Rejected code or setting | Why and how to fix it |
| --- | --- |
| `blocking = ["reply"]` when `reply` is async | Remove it from `blocking`. Finch already parks between polls. |
| `runtime = "tokio"` with only synchronous exports | Select an `async fn` that needs the driver or remove the setting. |
| `pub async fn keep(s: &'static str)` | Finch lends the input for one call. Accept `String` if the library must keep it. |
| `par let child = callback.Local.new("x")` in the futures package | A task-local handle cannot change tasks. Create and use it in the same child and return a value such as a string. |
| Using an alias after `local.wait(label, bytes)` | The Rust method takes `self` by value. It consumes the object even if the future is cancelled. |
| `callback.reply("exit")` in `onExit:` | An async call can suspend. Do the wait in the body and keep the exit action bounded. |

For a generic function, a function returning `impl Future`, or an unsafe
entry point, expose a small safe `pub async fn` with concrete arguments
and a supported result. If the library accepts a raw callback, keep that
callback in Rust and [pass owned data back to Finch](json-and-rust-interop.md#when-a-rust-library-calls-back-on-another-thread).

Next, see [Testing, Formatting, and Editor Setup](testing-formatting-and-editors.md).
