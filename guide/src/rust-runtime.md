# Using the `finch-runtime` crate

Suppose a Rust library knows how to parse a file, but needs a timer and
a way to read the file without holding up other tasks. The application
already has a scheduler. **`finch-runtime` lets the Rust library use it.**

A safe `pub async fn` that already has a way to wake its caller can use the
[ordinary binding](rust-futures.md). Add this crate when your own Rust
code needs one of the services below.

| Rust API | Result | Where the work happens |
| --- | --- | --- |
| `sleep(duration).await` | `io::Result<()>` | Finch registers a one-shot timer. Other tasks can use the worker. |
| `yield_now().await` | `()` | Request another poll on the same worker. |
| `is_cancelled()` | `bool` | Read the current Finch task’s cancellation or deadline state. |
| `TaskGroup::new()` or `TaskGroup::default()` | `TaskGroup<'a, T>` | Create an empty group of local futures. |
| `group.spawn(future)` | `()` | Store a child that will produce `T`. It can borrow for `'a`. |
| `group.join().await` | `Vec<T>` | Consume the group and poll its children locally. Preserve submission order. |
| `read(path).await` | `io::Result<Vec<u8>>` | Move an owned path to the blocking pool and read the whole file. |
| `blocking(work).await` | `io::Result<T>` | Run a synchronous Rust closure on the bounded blocking pool. |

## Connect a Rust library to Finch

Use the directory **containing** your `finch-lang` checkout for this
walkthrough. Create `batch` beside `finch-lang`. This keeps the example
out of the compiler’s Cargo workspace.

<div class="listing-label"><strong>Shell</strong></div>

```sh
finch new batch
cd batch
cargo new --lib --edition 2024 --vcs none adapter
```

Add this line under the existing `[dependencies]` in `adapter/Cargo.toml`.

<div class="listing-label"><strong>TOML</strong> <code>adapter/Cargo.toml</code></div>

```toml
finch-runtime = { path = "../../finch-lang/crates/finch-runtime" }
```

The path starts at `adapter/Cargo.toml`. Adjust it if your checkout is
elsewhere. Use the source that matches the installed Finch toolchain.
This crate ships in the source checkout. Its manifest sets `publish = false`.
Installing the command-line tools alone does not install the Rust crate.

| Name | Job |
| --- | --- |
| `finch-runtime` in Cargo | The small Rust library you depend on. |
| `finch_runtime` in Rust | The spelling used in `use` declarations and function calls. |
| `finch-rt` | The runtime linked into the final Finch executable. It supplies the scheduler, timers and pool. |

The Rust library needs no executor setup. `cargo check` can check the
adapter on its own. Use `finch run` or `finch test` to exercise it inside
a running Finch task. A standalone Rust executable lacks the Finch host
functions that these helpers call.

## Wait for several timers

Replace `adapter/src/lib.rs` with these functions. One Finch task will
call `timers` with a string and a count. Each child borrows the same
string, sleeps briefly and reports its byte length. The first timer is
longer than the next one, so completion order can differ from input order.

<div class="listing-label"><strong>Rust</strong> <code>adapter/src/lib.rs</code></div>

```rust
use finch_runtime::{TaskGroup, blocking, is_cancelled, sleep, yield_now};
use std::io;
use std::path::PathBuf;
use std::time::Duration;

pub async fn timers(text: &str, count: usize) -> Result<usize, String> {
    let mut group = TaskGroup::new();
    for i in 0..count {
        group.spawn(async move {
            let delay = if i == 0 { 4 } else { 1 };
            sleep(Duration::from_millis(delay)).await?;
            Ok::<_, io::Error>(text.len())
        });
    }

    let mut total = 0;
    for result in group.join().await {
        total += result.map_err(|err| err.to_string())?;
    }
    Ok(total)
}
```

`spawn` stores each child. The first poll of `join` starts them.
A single child is awaited directly. With several children, later passes
poll only those whose wakers have fired. Repeated wakes coalesce, and a
child that wakes itself waits for the next pass so its siblings get a
turn. The children can share a borrow or an `Rc` because they stay in
**one Finch task** on the owning worker.

If each child returns `Result<T, E>`, joining gives `Vec<Result<T, E>>`.
The group waits for all the children, including those that return errors.
Here `?` runs in the loop over the finished results. It cannot cancel a
sibling that already finished. Use [`par let` with `?`](green-threads.md#structured-parallelism-with-par-let)
in Finch when the first failing call should request cancellation of its
siblings. Dropping a group or its pending join drops unfinished futures.

A zero duration completes immediately. Dropping a pending `sleep`
disarms its timer. Converting a duration that cannot fit in a `u64`
number of nanoseconds returns `io::ErrorKind::InvalidInput`.

### How a timer wakes a Finch task

1. On the first poll, `sleep` registers a callback in the Rust adapter
   and gives `finch-rt` an integer key and a duration. The text borrowed
   by `timers` stays in the future on the caller’s worker.
2. The future returns `Pending`. The worker is free to run other tasks.
3. When the timer fires, the callback uses the key to find the waiting
   request and wakes the task. Finch polls `join` again. A timer that fired
   before the wait was registered already has a result ready to read.
4. Cancellation retires the key. A late callback that finds no entry
   has nothing to do. It never touches the caller’s borrowed text.

Each child has its own future and each pending timer has a registration.
For a long or unbounded list, submit a bounded batch at a time. A
`TaskGroup` does not impose a concurrency limit.

## Read a file

Append the rest of the Rust examples to the same file. This function
uses the pool already provided by Finch. It accepts a borrowed path
and returns owned bytes that the bridge converts to `[UInt8]`.

<div class="listing-label"><strong>Rust</strong> <code>adapter/src/lib.rs</code> <span>Append</span></div>

```rust
pub async fn read_manifest(path: &str) -> Result<Vec<u8>, String> {
    finch_runtime::read(path).await.map_err(|err| err.to_string())
}
```

`read` accepts an argument convertible into `PathBuf`. The pool owns the
path until the read finishes. The entire file ends up in memory. Prefer a
streaming API for unbounded input.

## Move a blocking operation off the worker

Sometimes the Rust library only offers a synchronous operation. For a
file size, we can ask the OS for metadata without reading the contents.

<div class="listing-label"><strong>Rust</strong> <code>adapter/src/lib.rs</code> <span>Append</span></div>

```rust
pub async fn file_size(path: &str) -> Result<u64, String> {
    let owned = PathBuf::from(path);
    blocking(move || std::fs::metadata(owned).map(|info| info.len()))
        .await
        .map_err(|err| err.to_string())
}
```

The closure has type `FnOnce() -> io::Result<T>`. Both the closure and
`T` must be `Send + 'static`. The path becomes owned **before** the
closure moves to the pool. The calling Finch task can go away while a
worker still needs that path.

The pool closure runs outside the calling Finch task. Capture only what
the operation needs. Check `is_cancelled()` in the calling future and
give a potentially long operation its own timeout. A Rust library that
invokes a callback on a separate worker needs a similar
[ownership plan](rust-closures.md#when-a-rust-library-calls-back-on-another-thread).

**Reject** `blocking(move || std::fs::metadata(path))` with the borrowed
`path: &str` above. Moving a reference copies the address and length.
It does not extend the lifetime of the bytes. Rust rejects the escaping
borrow when Cargo checks the adapter.

The pool has bounded capacity. When its queue is full, or Finch tasks already
wait in line for it, submission returns
`io::ErrorKind::WouldBlock` immediately. Handle that case before converting
the error to a string if callers need to retry. Bound demand at the
source, for example with a [Finch worker quota](stdlib/tasks.md).

## Give other tasks a turn

An async function can still occupy a worker for a long time between
polls. This example processes a large string in chunks and counts line
feeds. It checks cancellation and gives the scheduler a chance to run
other ready work between chunks.

<div class="listing-label"><strong>Rust</strong> <code>adapter/src/lib.rs</code> <span>Append</span></div>

```rust
pub async fn newlines(text: &str) -> Result<usize, String> {
    let mut count = 0;
    for chunk in text.as_bytes().chunks(4096) {
        if is_cancelled() {
            return Err("cancelled".to_owned());
        }
        count += chunk.iter().filter(|&&byte| byte == b'\n').count();
        yield_now().await;
    }
    Ok(count)
}
```

`yield_now` requests a later poll. It guarantees neither a change of worker
nor that a particular task runs next. `is_cancelled` observes the current
task. Cancellation may instead drop the future before another poll.
Use a bounded Rust `Drop` implementation for mandatory cleanup.

## Run the adapter from Finch

Append the import to `batch/finch.toml`. Select the Rust functions that
the application calls. The helper crate stays an implementation detail of
`adapter`.

<div class="listing-label"><strong>TOML</strong> <code>finch.toml</code></div>

```toml
[rust.batchOps]
crate = "adapter"
path = "adapter"
exports = ["timers", "read_manifest", "file_size", "newlines"]
```

Replace `batch/src/main.finch` with this caller.

<div class="listing-label"><strong>Finch</strong> <code>src/main.finch</code></div>

```finch,ignore
import batchOps

func main() {
    par let left = batchOps.timers("🐦", 3)
    par let right = batchOps.timers("hi", 2)
    precondition(left.unwrapOr(0) == 12)
    precondition(right.unwrapOr(0) == 4)

    let bytes = batchOps.readManifest("finch.toml").unwrapOr([])
    precondition(!bytes.isEmpty)
    let size = batchOps.fileSize("finch.toml").unwrapOr(0)
    precondition(Int(size) == bytes.count)
    precondition(batchOps.readManifest("no-such-manifest").isErr)
    precondition(batchOps.newlines("one\ntwo\n").unwrapOr(0) == 2)
    print("All checks passed")
}
```

Run these commands from `batch/` so the file operations can find
`finch.toml`.

<div class="listing-label"><strong>Shell</strong> <code>batch/</code></div>

```sh
cargo check --manifest-path adapter/Cargo.toml
finch run
```

Expect `All checks passed`. The two `par let` calls create **two Finch
tasks**. Inside those tasks the groups drive three and two local futures.
Rust counts four UTF-8 bytes for `"🐦"` and two for `"hi"`. The two totals
are therefore `12` and `4`. The file checks compare two ways of getting
the same length and exercise an ordinary I/O error.

## What happens when the caller leaves?

| Operation at cancellation | What can still happen |
| --- | --- |
| Pending `sleep` | Dropping the wait disarms the timer. A late notification cannot deliver to a later wait. |
| Pending `TaskGroup::join` | Unfinished local futures are dropped on the owning worker. Already performed effects remain. |
| Queued `blocking` closure | If cancellation wins before the pool claims it, the closure is revoked. |
| Running `blocking` closure or `read` | The caller can leave. The job can finish and its unused result is dropped. Writes already made remain visible. |
| Synchronous export listed in `blocking` in `finch.toml` | The call may still borrow Finch inputs. The caller waits until the Rust operation returns and releases its borrows. |

Try the larger example from the Finch repository root.

<div class="listing-label"><strong>Shell</strong> <code>finch-lang/</code></div>

```sh
(cd stress/rust_callbacks/sdk && finch run)
```

The program prints `SDK drained: 1`. It cancels a registered timer and
checks that Rust cleanup observed cancellation. It also waits until an
owned job has started, cancels its caller and only then lets the job
finish. A counter verifies that the late output was dropped once.
The example also checks worker identity, reads a file, tries a missing
file and runs two groups of 72 timers.

For the adapter’s Rust API reference, run `cargo doc --no-deps -p finch-runtime`
in the Finch checkout and open `target/doc/finch_runtime/index.html`.
For a library with a C interface, continue to [calling C through Rust](rust-ffi.md).
