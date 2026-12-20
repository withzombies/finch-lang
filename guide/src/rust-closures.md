# Closures and callbacks

Imagine a Rust library that calls a function once for each name in a
list. You want to use a Finch trailing closure to decide which names to
keep. Can you pass that closure straight to Rust?

**The bridge passes data between the two languages. Each language calls
its own closures.** You can still offer a Finch API such as
`firstName(text) { name in name.hasPrefix("w") }`. The Finch function
calls Rust for a name, then calls your closure with that name.

## Who owns the closure?

| What the Rust library needs | Example | How Finch participates |
| --- | --- | --- |
| A temporary borrow that must stay in Rust | Ratatui draws into a frame. | Pass text and settings. Rust draws the frame. |
| A callback during a call | A parser visits each name. | [Compute a result in Rust or expose a reader](#give-a-finch-caller-a-trailing-closure). |
| One answer from another thread | A worker asks how to transform a message. | [Move a ticket to the task that answers](#when-a-rust-library-calls-back-on-another-thread). |
| Many notifications | A producer delivers chunks of bytes. | [Pull events and run a Finch closure for each one](#receive-several-events). |

For a real example, look at `examples/finch_agent/terminal/src/lib.rs`.
When Finch calls `terminal.status("Fetching")`, the console forwards the
message to Rust. `Screen::draw` calls Ratatui with this Rust closure.

<div class="listing-label"><strong>Rust</strong> <code>finch_agent/terminal/src/lib.rs</code> <span>Excerpt</span></div>

```rust
if terminal.draw(|frame| self.view.draw(frame)).is_err() {
    self.close();
    return false;
}
```

Ratatui lends the frame to the closure for one draw. The frame never
leaves Rust. Finch decides what the message says and when to show it.

## Give a Finch caller a trailing closure

Here is a complete example you can build without an interactive terminal.

<div class="listing-label"><strong>Shell</strong></div>

```sh
finch new birds
cd birds
cargo new --lib --edition 2024 --vcs none names
```

### A callback with a fixed job

Put the following code in `names/src/lib.rs`. Think of `visit` as the
library you want to use. Its `FnMut` argument can be called several
times and can change what it captures.

<div class="listing-label"><strong>Rust</strong> <code>names/src/lib.rs</code></div>

```rust
pub fn visit(text: &str, body: impl FnMut(&str)) {
    text.split(',')
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .for_each(body);
}

pub fn count_matching(text: &str, prefix: &str) -> usize {
    let mut count = 0;
    visit(text, |name| {
        if name.starts_with(prefix) {
            count += 1;
        }
    });
    count
}
```

The Rust closure borrows `prefix` and updates `count`. It finishes
before `count_matching` returns. Finch only needs two strings and the
answer. This is a good choice when every caller wants a prefix count.

**Reject** `exports = ["visit"]`. Finch has no direct conversion from
`(String) -> Void` to `impl FnMut(&str)`, even for a synchronous library.
A raw Rust function pointer such as `fn(i64) -> i64` cannot hold a Finch
closure’s captured variables either.

### Let the caller choose the test

What if each app wants a different rule? Append this adapter to the
same Rust file. Its callback saves owned names while `visit` lends it
each substring.

<div class="listing-label"><strong>Rust</strong> <code>names/src/lib.rs</code> <span>Append</span></div>

```rust
pub struct Names {
    items: std::vec::IntoIter<String>,
}

impl Names {
    pub fn new(text: &str) -> Self {
        let mut items = Vec::new();
        visit(text, |name| items.push(name.to_owned()));
        Self { items: items.into_iter() }
    }

    pub fn next_name(&mut self) -> Option<String> {
        self.items.next()
    }
}
```

Append this selection to `finch.toml`.

<div class="listing-label"><strong>TOML</strong> <code>finch.toml</code></div>

```toml
[rust.parser]
crate = "names"
path = "names"
exports = ["count_matching", "Names::new", "Names::next_name"]
```

Replace `src/main.finch`. The Finch helper now takes an
[ordinary closure](functions-and-closures.md#closures). The caller
can capture a local counter and stop at the first match.

<div class="listing-label"><strong>Finch</strong> <code>src/main.finch</code></div>

```finch,ignore
import parser

func firstName(_ text: String, _ matches: (String) -> Bool) -> String? {
    let names = parser.Names.new(text)
    while let name = names.nextName() {
        if matches(name) { return .some(name) }
    }
    return nil
}

func main() {
    let text = "finch, , wren, woodpecker"
    precondition(parser.countMatching(text, "w") == 2)

    var visits = 0
    let found = firstName(text) { name in
        visits += 1
        return name.hasPrefix("w")
    }
    precondition(found == .some("wren"))
    precondition(visits == 2)
    precondition(firstName("") { _ in true } == nil)
    print(visits)
}
```

Run `finch run`. It prints `2`. Rust skips the blank field. The Finch
closure sees `"finch"`, then `"wren"`. It never sees `"woodpecker"`.
Both `visits` and the closure that updates it stay in one Finch task.

There is a cost to this particular adapter. Rust **already visited every
name** when it constructed `Names`. The early return saves work on the
Finch side only. For an unbounded source, use an incremental reader or
a bounded event queue. If the Rust library needs an answer before it can
continue, it needs a different design.

## When a Rust library calls back on another thread

Suppose a Rust library starts a worker and calls you later. A pointer
into the original Finch call would have expired. The worker might also
be an ordinary OS thread with no Finch task. Keep the callback in Rust.
Have it send owned data to a handle, then run the Finch code on the task
that owns the handle.

The example in `stress/rust_callbacks/tickets` uses a Rust `Ticket`.
The worker owns its input string. Its callback sends
a request through one channel and waits for a reply on another. Dropping
an unanswered ticket closes the reply channel so the worker can exit.

Here is the worker launcher from `tickets/callbacks/src/lib.rs`. Its
`FnOnce` callback consumes a message. The `Send + 'static` bound lets
the new thread own the callback after `start` returns.

<div class="listing-label"><strong>Rust</strong> <code>tickets/callbacks/src/lib.rs</code> <span>Excerpt</span></div>

```rust
fn run_callback(
    input: String,
    callback: impl FnOnce(String) -> String + Send + 'static,
) -> thread::JoinHandle<String> {
    let caller = thread::current().id();
    thread::spawn(move || {
        assert_ne!(caller, thread::current().id());
        callback(input)
    })
}
```

The ticket keeps the receiving end of the request channel and the
sending end of the reply channel. It also owns the worker’s join handle.
These are the binding settings for the example.

<div class="listing-label"><strong>TOML</strong> <code>tickets/finch.toml</code></div>

```toml
[rust.callback]
crate = "callbacks"
path = "callbacks"
send_types = ["Ticket"]
exports = [
    "Ticket::start", "Ticket::request", "Ticket::respond", "Ticket::completed",
    "abandoned",
]
blocking = ["Ticket::request", "Ticket::respond", "abandoned"]
```

There are two independent decisions here.

- `send_types` lets an instance cross a thread boundary. Rust checks
  `Send + Sync`. Because the selected `request` and `respond` methods
  take `&mut self`, Finch requires one owner at a time.
- `blocking` puts selected synchronous calls on the runtime’s bounded pool.
  Finch parks the calling task until the operation finishes. Other
  synchronous calls run on the current worker’s native stack. A blocking call
  borrows its inputs through the join, so cancellation can stay pending
  until Rust returns. Use a timeout or a way to close the operation
  when a worker could wait forever.

### Move one ticket and return it

Use the `callbacks` crate from `stress/rust_callbacks/tickets` with
the settings above. Here the parent gives the ticket to a child. The child calls the
ordinary Finch closure once, replies to the worker, then returns the
ticket alongside the reply. The worker wraps the reply in brackets.

<div class="listing-label"><strong>Finch</strong> <code>tickets/src/main.finch</code></div>

```finch,ignore
import callback

func service(_ ticket: callback.Ticket, _ transform: (String) -> String) -> String {
    guard let request = ticket.request() else { return "no request" }
    let reply = transform(request)
    return ticket.respond(reply).unwrapOr("failed")
}

func answer(_ ticket: callback.Ticket) -> (callback.Ticket, String) {
    var calls = 0
    let reply = service(ticket) { text in
        calls += 1
        return "reply " + text
    }
    precondition(calls == 1)
    return (ticket, reply)
}

func leaveEarly() {
    let pending = callback.Ticket.start("another question")
    precondition(pending.request() == .some("another question"))
}

func main() {
    let ticket = callback.Ticket.start("finch")
    par let response = answer(move ticket)
    let (back, text) = response
    precondition(back.completed())
    precondition(text == "[reply finch]")
    precondition(back.respond("again").isErr)

    leaveEarly()
    precondition(callback.abandoned())
}
```

Trace the successful call from left to right.

| Step | Finch owner | Rust worker |
| --- | --- | --- |
| Start | `Ticket.start("finch")` returns a handle. | The callback sends the owned string and waits. |
| Request | The child gets `"finch"` from `request()`. | It still needs an answer. |
| Decide | `transform(request)` increments `calls` and produces `"reply finch"`. | No Finch code runs on this thread. |
| Reply | `respond` sends the answer and joins the worker. | It wraps the answer in brackets and returns `"[reply finch]"`. |
| Return | The parent receives `back` and the text. A second reply fails. | The worker has exited. |

`leaveEarly` tries the other path. The last ticket reference disappears
before a reply. Rust drops the sender, so the waiting callback sees a
closed channel. `abandoned()` waits for that observation in the test.
The destructor itself never joins the worker.

**Reject** `answer(ticket)` in the child or a read through an old alias
after `move ticket`. The parent uses `back` once the child returns.
**Reject** a blocking call with a task-local Rust object anywhere in
its signature, even as the error in `Result<T, E>`. A handle created on
a pool thread must be able to leave it.

## Receive several events

Now a Rust library invokes a callback many times and needs no answer.
The example in `stress/rust_callbacks/feeds` uses a Rust closure that
sends each owned chunk to a queue. Here is the constructor from
`feeds/callbacks/src/lib.rs`.

<div class="listing-label"><strong>Rust</strong> <code>feeds/callbacks/src/lib.rs</code> <span>Excerpt</span></div>

```rust
pub fn start(input: Vec<u8>) -> Self {
    let (tx, rx) = mpsc::channel();
    produce(input, move |chunk| {
        let _ = tx.send(chunk);
    });
    Self(Mutex::new(rx))
}
```

`produce` runs the closure twice on a Rust thread, once with the given
bytes and once with `[9]`. The closure owns the sender. When the producer
finishes, dropping the sender lets the reader detect end of input.
In production, bound the queue or decide which events can be discarded
if the producer outpaces the reader.

<div class="listing-label"><strong>TOML</strong> <code>feeds/finch.toml</code></div>

```toml
[rust.callback]
crate = "callbacks"
path = "callbacks"
send_types = ["Feed"]
exports = ["Feed::start", "Feed::pull", "drops"]
blocking = ["Feed::pull"]
```

Use these bindings with the `callbacks` crate from the `feeds` package.
`pull` returns `Result<Option<Vec<u8>>, String>` in Rust. The Finch
helper uses `?` for an error, `nil` for end of input and a trailing
closure for every chunk, including an empty one.

<div class="listing-label"><strong>Finch</strong> <code>feeds/src/main.finch</code></div>

```finch,ignore
import callback

func forEachChunk(_ feed: callback.Feed, _ visit: ([UInt8]) -> Void) -> Result<Void, String> {
    while let chunk = feed.pull()? {
        visit(chunk)
    }
    return .ok(())
}

func main() -> Result<Void, String> {
    let feed = callback.Feed.start([])
    var sizes: [Int] = []
    forEachChunk(feed) { bytes in
        sizes = sizes.appending(bytes.count)
    }?
    precondition(sizes == [0, 1])
    print(sizes.count)
    return .ok(())
}
```

The example prints `2`. Both invocations of `visit` update `sizes` in the
same Finch task. An empty first array is a real event. Only the next
`pull` after both arrays returns `.ok(nil)`.

### Share a receiver between two tasks

A `Feed` protects its receiver with a Rust mutex. Its only exported
instance method, `pull(&self)`, borrows it for shared access. Two tasks
can use the same handle. Replace `src/main.finch` with this program.

<div class="listing-label"><strong>Finch</strong> <code>feeds/src/main.finch</code> <span>Two readers</span></div>

```finch,ignore
import callback

func main() -> Result<Void, String> {
    var original: [UInt8] = [0, 255, 1]
    let feed = callback.Feed.start(original)
    original[0] = 42

    par let left = feed.pull()?
    par let right = feed.pull()?
    let a = left ?? []
    let b = right ?? []
    let packet: [UInt8] = [0, 255, 1]
    precondition((a == packet && b == [9]) || (b == packet && a == [9]))
    precondition((feed.pull()?) == nil)
    precondition(original[0] == 42)
    return .ok(())
}
```

Either task can win the first read. Each chunk goes to exactly one task.
Changing the Finch array after `start` leaves the worker’s copy intact.
For a single ordered list, keep one reader and invoke the closure there.
If processing runs in parallel, give each task its own state or use
[shared state with isolation](actors-locks-and-cleanup.md).

## Run the complete worker examples

Each directory contains a Rust crate named `callbacks`, its own
`finch.toml` and a Finch caller. Run them from the repository root.

<div class="listing-label"><strong>Shell</strong> <code>finch-lang/</code></div>

```sh
finch run --manifest-path stress/rust_callbacks/tickets/finch.toml
finch run --manifest-path stress/rust_callbacks/feeds/finch.toml
```

The first prints `callbacks drained: 1`. The second prints
`feeds drained: 1`. Both also check that the handle is dropped just once.
The shorter callers above exercise the same Rust libraries. Use a copy
of the corresponding directory to try each one.

For a Rust library that already produces a future, Finch can [poll it
directly](rust-futures.md). For a synchronous operation with owned inputs,
see [`finch_runtime::blocking`](rust-runtime.md#move-a-blocking-operation-off-the-worker).
