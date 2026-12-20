# Building a terminal agent with Finch and Rust

You ask Finch Agent to split a task between two helpers. The first is
still working. The second finishes while you're typing `/jobs`. Should
the parent see the second report first? Should the keyboard wait for
either one?

In [`examples/finch_agent`](https://github.com/withzombies/finch-lang/tree/main/examples/finch_agent), **only the terminal task edits the job list**.
Background workers send it reports. It can display a finished job right
away and still answer the parent in the order it asked.

## Watch the second helper finish first

Run this test from the repository root with Finch and Cargo installed.
The first build may download Rust crates. The test uses a local HTTP
fixture and a simulated terminal. It needs no model or API key.

```sh
finch test --manifest-path examples/finch_agent/finch.toml \
  twoAgentsFinishInReverseOrderAndTheParentKeepsCallIds
```

Open `src/jobs_tests.finch` in the example. The test starts the main
conversation, job #0, with the word `parent`. Its first scripted reply
asks for four tool calls. A **call ID** identifies a question in that
conversation. A **job ID** identifies work that may still be running.

| Call ID | What the model asks | What Finch does |
| --- | --- | --- |
| `a` | `spawn_agent` with task `first` | Ask for approval, then start job #1. |
| `b` | `spawn_agent` with task `second` | Ask for approval, then start job #2. |
| `ra` | `job_result` for #1 with `wait: true` | Record that #0 is waiting for #1 and return to the input loop. |
| `rb` | `job_result` for #2 with `wait: true` | When the parent reaches this call, return the stored report from #2. |

The fixture deliberately holds back #1. Meanwhile #2 asks to read
`hello.finch`. The simulated terminal approves sharing its contents,
and #2 replies `B ready`. Only when the test sees that result does it
release #1 to reply `A ready`.

Look at `Session.advance` in `src/dispatch.finch`. When a call needs
a result that hasn't arrived, the job keeps the ID in `waiting`.
`resumeWaiters` picks up that conversation later. If the terminal had
stopped to wait for #1, **nobody could have approved the read for #2**.

The parent receives `A ready` for `ra` and `B ready` for `rb`.
`Conversation.respond` in `src/conversation.finch` takes the ID from the
first outstanding call. The file contents belong to #2's conversation.
The parent gets its report.

How much of the app did the test exercise? In `src/openrouter.finch`,
`OpenRouter<T: HttpTransport>` builds a real request with the messages
and available tools. The test supplies `ParallelFixture` for `T`. Its
`send` method reads the request and returns scripted JSON. The app uses
the same [response decoder](../json-and-rust-interop.md#reading-part-of-an-api-response)
in both cases. The fixture even checks that #2 got the contents of
`hello.finch` under its own call ID, `a1`.

## Who can change a job?

Compare `src/session.finch` with `src/workers.finch`. To see why the
app uses [a struct, classes and an actor](../choosing-a-type.md), ask
which tasks need access to each piece of state.

- **On the terminal task**, `Session` keeps a dictionary of `Job` objects.
  Both are classes. When a lookup returns a job, setting its `waiting` or
  `result` field updates the same object the next lookup will find.
- **On a worker**, each request uses a `Ticket` struct. Copying
  the ticket copies its job number and keeps references to the same inbox
  and cancellation state. A worker never receives the mutable `Session`.
- **Where the workers meet**, an `Inbox` actor accepts updates. A call to
  `drain` takes the whole batch and empties the inbox in one turn. A new
  report can land in this batch or the next. It cannot slip between the
  copy and the reset.

Here is a runnable version of that handoff. For now each worker has
its answer ready and every job runs to completion.

```finch
struct Report {
    let id: Int
    let text: String
}

actor Inbox {
    var reports: [Report] = []
}

impl Inbox {
    func post(_ report: Report) {
        self.reports = self.reports.appending(report)
    }

    func drain() -> [Report] {
        let batch = self.reports
        self.reports = []
        return batch
    }
}

struct Ticket {
    let id: Int
    let inbox: Inbox
}

impl Ticket {
    func finish(_ text: String) {
        self.inbox.post(Report(id: self.id, text: text))
    }
}

class Job {
    var result: String? = nil
}

func main() {
    let first = Job()
    let second = Job()
    let jobs = [1: first, 2: second]
    let a = Ticket(id: 1, inbox: Inbox())
    let b = a.copy(id: 2)

    withScope { scope in
        scope.spawn { a.finish("A ready") }
        scope.spawn { b.finish("B ready") }
    }

    for report in a.inbox.drain() {
        guard let job = jobs[report.id] else { continue }
        job.result = .some(report.text)
    }
    precondition(first.result == .some("A ready"))
    precondition(second.result == .some("B ready"))
    precondition(b.inbox.drain().isEmpty)
}
```

Notice the last check. Draining `a.inbox` also emptied `b.inbox`.
The two tickets have different numbers and reach the same actor.
The checks on `first` and `second` work because the dictionary holds
references to those same jobs.

This example waits for both workers at the end of
[`withScope`](../green-threads.md#dynamic-child-tasks-with-withscope).
The real `chat` function in `src/main.finch` puts the **whole input loop**
inside that scope. Each `scope.spawn` starts a green thread and the loop
can handle more input while it runs. In `src/workers.finch`, `Ticket.ask`
makes the HTTP request before calling `Inbox.post`. If the actor made the
request itself, a slow response would hold its turn and delay every other
worker trying to post a result.

## Why job #0 needs a cancellation token

Suppose a reply is already in the inbox when you enter `/clear`. You
start a new conversation before the terminal drains that batch. The
new main job also has ID 0. A dictionary lookup alone would deliver
the old reply to the new conversation.

The real ticket includes a [`tasks.Cancellation` handle](../green-threads.md#cancellation-boundaries-with-taskscancellation).
Every update carries the handle from the job that produced it. Here
we can reproduce the race in a fixed order, without relying on a timer.

```finch
import tasks

struct Reply {
    let id: Int
    let stop: tasks.Cancellation
    let text: String
}

class Job {
    var result: String? = nil
}

func deliver(_ reply: Reply, to jobs: [Int: Job]) {
    guard !reply.stop.isCancelled(), let job = jobs[reply.id] else { return }
    job.result = .some(reply.text)
}

func main() {
    let old = tasks.Cancellation()
    let queued = Reply(id: 0, stop: old, text: "Old answer")
    old.cancel()

    let current = Job()
    let jobs = [0: current]
    deliver(queued, to: jobs)
    precondition(current.result == nil)

    let fresh = Reply(id: 0, stop: tasks.Cancellation(), text: "New answer")
    deliver(fresh, to: jobs)
    precondition(current.result == .some("New answer"))
}
```

Try removing `!reply.stop.isCancelled(),` from the guard. The first
check fails. The app makes the same check in `Session.drain`, even
though `Ticket.ask` already runs inside `tasks.withCancellation`.
Stopping work and discarding an answer it already produced are separate
steps.

## How a reply wakes the keyboard

The terminal can be waiting for a key when a worker posts a result.
The actor holds the result, but how does the input loop know to look?

1. `Inbox.post` appends the update, then calls `Notifier.notify()`.
   Several updates can share a single wake-up because `drain` takes a
   batch.
2. The [Rust bridge](../rust-futures.md#what-wakes-the-caller) exposes
   the asynchronous Rust method `Screen::prompt` as the ordinary Finch
   call `screen.readLine()`. The Finch wrapper in `console/src/lib.finch`
   turns an empty return on a wake-up into `Input.refresh`.
3. The terminal task drains the inbox, updates the jobs and asks for
   input again. Rust keeps the draft in the same `Screen`. Crossterm
   may still be waiting for the original key. `terminal/src/keyboard.rs`
   forwards that key to the current read, so pressing Enter still works.

Look at [the Rust imports](../rust-interop.md#importing-a-public-cargo-crate)
in `console/finch.toml`. The [console package](../rust-libraries.md) imports Crossterm’s color count function
directly. The local Rust adapter owns the Ratatui screen and the keyboard
event stream. Its `send_types` list contains only `Notifier`. A worker can
wake the screen, but cannot read a key or approve a request. During a
review, notifications wait until you finish answering.

## What did you approve?

A model can **request** a tool call. `src/dispatch.finch` checks who
asked, and the terminal shows the requester's name. Type `y` and press
Enter to approve. Esc or an empty Enter declines. Typing `/jobs` over
a review and pressing Enter declines the action and consumes the line.

For a command, there are two decisions. First, may the program run with
your permissions? Later, may its output go to OpenRouter? Declining
the second cannot undo a file change made by the first. A local `/bg`
command takes [literal arguments](../stdlib/process.md#one-command-by-default),
while the model's `shell` tool previews a script for `/bin/sh -c`.

Try predicting the result if the main model asks for `job_result` on a
job you started with `/bg`. Then find `backgroundJob` in `src/dispatch.finch`.
It checks the owner as well as the number. You can inspect that output
locally with `/result`. The model can collect only the background jobs
it started.
