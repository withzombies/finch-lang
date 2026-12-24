# Running Rust futures on Finch

A terminal can sit for minutes waiting for the next key. In Finch Agent,
`terminal.nextInput()` looks like an ordinary call. Underneath, a Rust
`async fn` waits for a Crossterm event. While it waits, the same OS thread
can run a Finch task that finishes a background command.

The Finch caller gets the **answer**. The generated Rust wrapper keeps the
**future**, the object that remembers how to finish the operation. Use
[`par let`](green-threads.md#structured-parallelism-with-par-let) when two
calls can overlap. A single ordinary call waits for its answer.

**Finch is the executor for the imported future.** It calls Rust’s
[`Future::poll`](https://doc.rust-lang.org/std/future/trait.Future.html#tymethod.poll)
on the calling task’s worker. The default binding needs neither a second
executor nor a thread per call. A particular Rust library may use its own
threads to produce events. Only libraries that depend on Tokio’s services
need the [optional Tokio driver](#when-the-crate-needs-tokio).

## Try two calls

Here is a complete example using only the Rust standard library.
Create the two packages in an empty directory.

<div class="listing-label"><strong>Shell</strong></div>

```sh
finch new replies
cd replies
cargo new --lib --edition 2024 --vcs none callbacks
```

Replace `callbacks/src/lib.rs` with this small future. On the first
poll it schedules itself to be polled again. On the second poll it
completes. This deliberately exercises the case where a wake arrives
before the worker has even seen `Pending`.

<div class="listing-label"><strong>Rust</strong> <code>callbacks/src/lib.rs</code></div>

```rust
use std::future::poll_fn;
use std::task::Poll;

pub async fn reply(text: &str) -> String {
    let mut first_poll = true;
    poll_fn(|cx| {
        if first_poll {
            first_poll = false;
            cx.waker().wake_by_ref();
            Poll::Pending
        } else {
            Poll::Ready(())
        }
    })
    .await;
    format!("[{text}]")
}
```

Append this selection to `finch.toml`. There is no async setting to add.

<div class="listing-label"><strong>TOML</strong> <code>finch.toml</code></div>

```toml
[rust.callback]
crate = "callbacks"
path = "callbacks"
exports = ["reply"]
```

Bindgen recognizes `async fn` automatically. In `src/main.finch`,
two ordinary-looking calls can now overlap.

<div class="listing-label"><strong>Finch</strong> <code>src/main.finch</code></div>

```finch,ignore
import callback

func main() {
    par let a = callback.reply("🐦\u{0}é")
    par let b = callback.reply("second")
    precondition(a == "[🐦\u{0}é]" && b == "[second]")
}
```

Run `finch run`. Both checks should pass silently.
The arguments and results follow the usual
[Rust conversions](rust-values.md#values-that-cross-the-boundary).
Even the embedded zero survives. The wrapper borrows `text` across the
wait, then copies the answer into the Finch result.

## What wakes the caller?

A **poll** asks a future whether its result is ready. A **waker** gives the
library a way to request another poll. A real wait needs an event
source. For example, a terminal can wake the caller when a key arrives.

Try the longer example from the root of the Finch repository. Its version
of `reply` uses a helper thread to simulate an external event. The helper
signals readiness. Finch still runs the future. The program also checks
optional byte buffers and cancels a pending call. Expect `futures drained: 1`.

<div class="listing-label"><strong>Shell</strong> <code>finch-lang/</code></div>

```sh
(cd stress/rust_callbacks/futures && finch run)
```

Follow that version of `reply` through one wait.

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

| While the call waits | Finch task | Worker thread |
| --- | --- | --- |
| First poll | Enters `reply` | Polls the Rust future |
| `Pending` | Parks with its arguments still alive | Can run another green task |
| The helper calls `wake()` | Becomes eligible to run | Can finish its current work |
| Next poll returns `Ready` | Receives a Finch `String` | Drops the completed future |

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

<div class="listing-label"><strong>Finch</strong> <code>timeout.finch</code></div>

```finch
import tasks
import time

func readWithin(_ milliseconds: Int, _ read: () -> Result<Int, String>) -> Result<Int, TimeoutError<String>> {
    tasks.withTimeout(time.Duration.milliseconds(milliseconds)) { read() }
}

func main() {
    let slow = readWithin(20) {
        tasks.sleep(time.Duration.seconds(1))
        return .ok(42)
    }
    precondition(slow == .err(.expired))

    let failed = readWithin(1000) { .err("closed") }
    precondition(failed == .err(.operation("closed")))
}
```

The [SDK example](rust-runtime.md#what-happens-when-the-caller-leaves)
uses `tasks.withCancellation` to cancel `callback.suspend()` once Rust has
registered a timer. Whether a deadline or an explicit request cancels
the wait, Finch drops the pending future on its owning worker while
its borrowed inputs are still valid.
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

<a id="wait-for-several-timers"></a>
<a id="read-a-file-or-run-an-owned-job"></a>

For an adapter you control, [`finch-runtime`](rust-runtime.md)
lets you [group local futures](rust-runtime.md#wait-for-several-timers),
[read files](rust-runtime.md#read-a-file) and
[submit owned jobs](rust-runtime.md#move-a-blocking-operation-off-the-worker)
directly to Finch. The `reply` example above needs none of these helpers.

## When the crate needs Tokio

Some libraries expect a current Tokio runtime even when another executor
polls their futures. Opt in for that import in `finch.toml`.

<div class="listing-label"><strong>TOML</strong> <code>tokio_driver/finch.toml</code></div>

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

<div class="listing-label"><strong>Shell</strong> <code>finch-lang/</code></div>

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
callback in Rust and [pass owned data back to Finch](rust-closures.md#when-a-rust-library-calls-back-on-another-thread).

Next, [use `finch-runtime`](rust-runtime.md) to run timers and owned jobs from Rust.
