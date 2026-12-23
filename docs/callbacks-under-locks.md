# Callbacks under locks

**Status** — A review at `1ef212d0`, 2026-12-23, of every place in `stdlib` that runs a
caller's code or waits for I/O while it holds a mutex, an actor turn, a permit or a place in
a pool. Five bugs are fixed on this branch. The open points are in
[a list with programs](#open-points).

"Run" in the last column means that a program showed the result on Linux arm64. "Read" means
that it comes from the source only.

The columns answer these questions.

1. **Re-entry.** What happens if the callback uses the same object?
2. **Others.** Does a slow callback hold up unrelated work?
3. **Order.** Can two tasks that nest in opposite order wait for each other?
4. **Left behind.** Does a cancelled or failed callback leave something?
5. **Two turns.** Are a check and its change in separate turns?
6. **Parts.** Does an operation over several parts promise more than it does?

A dash means that the question does not apply.

## Primitives

These run a callback under a lock by design.

| Operation | Holds | 1 Re-entry | 2 Others | 3 Order | 4 Left behind | 5 Two turns | 6 Parts | Verdict |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| `Mutex.withLock`, `update` | mutex | traps, names the line | users of the mutex | hangs | no | no | — | Intended. Use `sync.withLocks` for two. Run |
| `sync.withLocks` | 2–10 mutexes | traps | users of them | no, fixed order | no | no | — | Intended. Read |
| `Semaphore.withPermit`, `tryWithPermit` | permit | needs a second permit, hangs without one | if no permit is free | hangs | no, permit returns | no | — | Intended. The guide says so now. Run |
| Actor methods | turn | allowed | callers of the actor | traps, names the cycle | no | no | — | Intended. Run |
| `Service.call` | owner task | own call gives `.unavailable`, A to B to A hangs | callers of the service | hangs | no | no | — | Intended, but see [the cycle](#services-that-call-each-other-hang). Run |
| `tasks.withPool` with nested `parMap` | place | runs inline, finishes at `limit: 1` | shares the limit | no | no | — | — | Good. Run |
| `OnceFlag.callOnce` | nothing, a claim | gives `false` | no | — | claim stays | no | — | Intended. Documentation added. Run |
| `TokenBucket`, `BoundedQueue`, `ActorCell` | mutex or service | no callback | no | — | no | no | — | Good. Read |

## Collections and parallel work

| Operation | Holds | 1 Re-entry | 2 Others | 3 Order | 4 Left behind | 5 Two turns | 6 Parts | Verdict |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| `ConcurrentMap.getOrInsert`, `upsert` | shard | — | — | — | — | — | — | Repaired in separate work, not reviewed here |
| `ConcurrentSet` and `ConcurrentMap` one-key calls | shard actor, during `==` | allowed, but [an insert can be lost](#an-insert-from--can-be-lost) | the shard, and all whole-map calls | traps | no | no | — | Open. Run |
| `isEmpty` | shard, one at a time | — | — | — | — | — | [can be true when never empty](#isempty-can-be-true-for-a-set-that-never-was) | Open. Run |
| `count` | as above | — | — | — | — | — | can count a moved item twice or not at all | Guide says so. Run |
| `clear`, `snapshot` | as above | — | — | — | — | — | not one moment | Guide says so. Read |
| `keys`, `values`, `toArray`, `toSet`, `insertAll` | as above | — | — | — | — | — | not one moment | Type comment says so. Read |
| `tasks.Combinable.record`, `recordAt` | stripe mutex | traps, but only on the same stripe | the stripe | [hangs](#combinable-can-hang) | no | no | — | Open. Run |
| `Combinable.combine`, `values`, `reset` | stripe, not during `merge` | allowed | no | no | no | — | not one moment, not documented | Open. Read |
| `streams.worklist(dedupBy:)` | OS lock of a key shard, during `==` | can hang | [can stop the program](#a-slow--stops-a-worklist) | can hang | no | no | — | Open bug in the runtime. Run |
| `parMap`, `parReduce`, `streams.merge` | nothing during the callback | — | the limit only | no | no | — | — | Good. Read |

## I/O, TLS, HTTP and WebSocket

| Operation | Holds | 1 Re-entry | 2 Others | 3 Order | 4 Left behind | 5 Two turns | 6 Parts | Verdict |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| `io.MemoryDuplexTransport` reads | was nothing, now a permit | no callback | other readers of this end | no | no | was: bytes changed order, a line never ended | — | **Fixed.** Run |
| `io.RecordingTransport` | was nothing, now one permit each way | a link that uses its recorder waits for itself | other calls in that direction | no | a cancelled write is in the log | was: log and link had another order | — | **Fixed.** Run |
| `io.ReadAhead.consume` | buffer mutex | traps | the buffer | — | no | no | — | Intended. Documentation added. Run |
| `ReadAhead` reads with `from` | nothing | allowed | no | no | no | yes, documented as one reader | — | Good. Read |
| `TlsConnection` reads and writes | one permit each way | a custom link that uses its own connection waits for itself | same direction only | no | a half record ends the connection | no | — | Intended. Read |
| WebSocket `send` | turn | no callback | was: `receive` waited to answer a ping | was: both ends stopped | a half frame ends the connection | no | — | **Fixed.** Run |
| `http.Server` handlers | place | a call to the same server needs a second place | if no place is free | two servers can | no | — | — | Intended. The guide says so now. Run |
| `MockHttpTransport` | mutex, no caller code | allowed | no | no | no | yes, record then route | — | Minor. With parallel requests, recorded order can differ from the order of one-shot routes. Read |

## Connections and databases

| Operation | Holds | 1 Re-entry | 2 Others | 3 Order | 4 Left behind | 5 Two turns | 6 Parts | Verdict |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| `connections.Pool.withConnection`, and the SQL and Redis pools | place, during open, ping and the block | `.misuse` | if no place is free | two pools end with `.busy` after the limit | no | no | — | Intended and documented. Run with a small driver |
| `Pool.idleCount`, `openedCount`, `evictedCount` | slot mutex, one at a time | no callback | no | — | — | — | not one moment, not documented | Report. Add one sentence. Read |
| `Turns.run`, `hold`, `lend` | turn | detected, gives an error | the connection | hangs without a limit | no | no | — | Intended. Read |
| `WireStream.consume` | buffer mutex | traps | the buffer | — | no | no | — | Report. Not documented. Read |
| `sql.withTransaction` | connection | the pool gives `.misuse` | the connection | as for pools | rolls back | no | — | Intended. Read |
| Row decoders in `sql.queryAll` | the caller's connection only | allowed | no | no | no | — | — | Good. Read |
| Redis `request`, `pipeline`, `hold` | turn | detected | the connection | as for `Turns` | no | no | — | Intended. Read |

## Files, processes and logs

| Operation | Holds | 1 Re-entry | 2 Others | 3 Order | 4 Left behind | 5 Two turns | 6 Parts | Verdict |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| `process.Child` writes | permit | no callback | other writers of the child | no | was: half a line, and the next write continued it | no | — | **Fixed.** Run |
| `tempfile.TempFile.persist`, `cleanup` | mutex during the rename | no callback | `path()` waits for the rename | no | was: a file that nobody removed | was: a write between rename and record | — | **Fixed.** Run |
| `TempDir.keep` during `cleanup` | nothing | no callback | no | — | no | returns a path that is gone | — | Minor. Read |
| `fs.MemFs`, `fs.PendingDirectory`, `fs.OutputFile` | mutex, no caller code | — | no | — | no | the check is repeated when publishing | — | Good. Read |
| `watch.Subscription.poll` | permit | no callback | other pollers, documented | no | no | no | — | Intended. Read |
| `log` sinks, `trace` exporters and samplers | nothing | allowed | no | no | a cancelled operation has no finish record | — | — | Good. Read |
| `log.MemorySink`, `trace.InMemoryExporter`, `JsonLinesExporter` | mutex for the append | no callback | no | — | no | — | — | Good. Read |
| `mem.withPooledBuffer`, `mem` slabs | one task | — | no | — | documented | — | — | Good. Read |

A `Drop` hook can also run while one of these is held. That is safe, because the compiler
does not let a hook wait, start work or call unknown code.

## What was fixed

- **Two readers of one in-memory end.** A line could wait for a newline that had arrived.
- **A recorder.** Two writers could leave a transcript in another order than the bytes.
- **A ping during a large message.** The receiver waited for the sender's turn. If both ends
  were sending large messages, neither read and the connection died. Now the task that is
  sending answers the ping afterwards. Only the last of several pings gets an answer, as
  RFC 6455 section 5.5.3 allows.
- **Input for a child.** Writes after one that was cut off return `.closed` now.
- **A temporary file.** `writeString` during `persist` could make a new file under the old
  name. This happened in 235 of 300 rounds of a test program. A write after `cleanup()` also
  brought the file back. It returns `.notFound` now.

The last two add an error where a call used to succeed. No documentation promised the old
behavior, but a program can notice.

## Open points

These are in files with other work in progress, or change a promise.

### A slow `==` stops a worklist

`streams.worklist(dedupBy:)` compares keys in `DedupSet::admit` in
`crates/finch-rt/src/stream/worklist.rs`. It holds a `std::sync::Mutex` there, which blocks
the whole OS thread. If the caller's `==` waits, the other workers block their threads on
that lock. This program did not finish in 90 seconds, and its own time limit did not fire.
Without the `sleep` it ends at once with 50 items.

```finch,no_run
import streams
import tasks

struct Key { let n: Int }

impl Equatable for Key {
    func equals(_ other: Key) -> Bool {
        tasks.sleep(milliseconds: 1)
        return self.n == other.n
    }
}

impl Hashable for Key {
    func hash(into hasher: Hasher) { hasher.combine(1) }
}

func main() {
    let found = streams.worklist(seeds: [0, 1, 2, 3], dedupBy: { (n: Int) in Key(n: n % 50) }, limit: 16) { n, feeder in
        if n < 200 { _ = feeder.push(n + 7) }
        return n
    }.toArray()
    print(found.count)
}
```

An `==` that takes a `Mutex` with contention hangs in the same way. **Suggested fix:** use
the runtime's own mutex, which parks the task, for each shard.

### Combinable can hang

`record` picks the next stripe, so a nested `record` normally works. It traps when it meets
the same stripe, and two tasks can wait for each other. This program hangs.

```finch,no_run
import tasks

func main() {
    let sum = tasks.Combinable<Int>.of(0)
    par let a = sum.recordAt(0) { n in
        tasks.sleep(milliseconds: 50)
        sum.recordAt(1) { m in m + 1 }
        return n + 1
    }
    par let b = sum.recordAt(1) { n in
        tasks.sleep(milliseconds: 50)
        sum.recordAt(0) { m in m + 1 }
        return n + 1
    }
    let _ = (a, b)
    print(sum.values().count)
}
```

The comment says to avoid it. **Suggested fix:** say what happens, or refuse every nested
call on the same accumulator with a trap. `combine`, `values` and `reset` should also say
that they visit one stripe at a time.

### An insert from `==` can be lost

An actor lets its own task in again. `SetPart.insert` reads the set, compares keys and then
stores the new set. An insert from inside that comparison returns `true`, and the outer one
then replaces the set without it.

```finch,no_run
import sync

class Box {
    let set: sync.ConcurrentSet<Item>
    let calls: Atomic<Int>
}

struct Item {
    let n: Int
    let box: Box?
}

impl Equatable for Item {
    func equals(_ other: Item) -> Bool {
        // The second comparison is the one in `inserting`.
        if let box = self.box {
            if box.calls.add(1) == 2 { print(box.set.insert(Item(n: 7, box: nil))) }
        }
        return self.n == other.n
    }
}

impl Hashable for Item {
    func hash(into hasher: Hasher) { hasher.combine(1) }
}

func main() {
    let set = sync.ConcurrentSet<Item>.new()
    let box = Box(set: set, calls: Atomic(0))
    _ = set.insert(Item(n: 1, box: .some(box)))
    _ = set.insert(Item(n: 2, box: .some(box)))
    print(set.contains(Item(n: 7, box: nil)))
}
```

It prints `true` and then `false`. No sensible `==` does this. **Suggested fix:** document
that `==` and `hash` must not use the collection.

### `isEmpty` can be true for a set that never was

The comment says "when every shard is currently empty". The call looks at one shard after
the other. Here a task always adds the next number before it removes the last one.

```finch,no_run
import sync

func main() {
    let set = sync.ConcurrentSet<Int>.new()
    _ = set.insert(0)
    let stop = Atomic(0)
    var empty = 0
    withScope { scope in
        scope.spawn {
            var n = 0
            while stop.read() == 0 {
                _ = set.insert(n + 1)
                _ = set.remove(n)
                n += 1
            }
        }
        for _ in 0..<200_000 { if set.isEmpty() { empty += 1 } }
        _ = stop.add(1)
    }
    print(empty)
}
```

It printed 2946. **Suggested fix:** say in both types that the answer is exact only while
nobody changes the collection, and name `isEmpty` in the guide next to `count`.

### Services that call each other hang

A mutex that a task already holds traps, and so does a cycle of actors. A service that calls
a second one, which calls the first, waits without an end or a message.

```finch,no_run
class Counter { var n: Int }

func start() -> Result<Counter, Never> { .ok(Counter(n: 0)) }

func main() {
    withScope { scope in
        let a = Service<Counter>()
        let b = Service<Counter>()
        _ = scope.serve(a, start)
        _ = scope.serve(b, start)
        _ = a.call { _ in b.call { _ in a.call { state in state.n }.isOk } }
    }
}
```

Two mutexes in opposite order hang silently as well. **Suggested fix:** let the check for
actor cycles in the runtime follow services and mutexes too.

### A timeout can end a child process

This is a bug of another kind, found by a test for this review. A thread watches each child.
`Job::check` in `crates/finch-rt/src/batteries_sys/process_rt/owner.rs` asks whether the task
that started the child is cancelled. A `withTimeout` that expires in that task looks the same
for a moment. If the thread looks then, it ends the child, and every later call on the child
returns `ProcessError.io("task cancelled")`.

```finch,no_run
import process
import tasks

func main() {
    let cat = process.Command.new("/bin/sh").arg("-c").arg("sleep 0.3; cat").stdinPiped().timeoutMs(10_000)
    var failed = 0
    for _ in 0..<100 {
        let _: Result<Void, process.ProcessError> = process.withChild(cat) { child in
            let text = "a".repeating(1_000_000)
            _ = tasks.withTimeout(milliseconds: 100) { child.writeStdinLine(text) }
            child.closeStdin()
            if child.readStdoutLine().isErr { failed += 1 }
            return .ok(())
        }
    }
    print(failed)
}
```

It printed 15 before this branch and 14 with it. A timeout inside `scope.spawn` can do the
same, because a scope may run its last child on its own task. **Suggested fix:** watch the
task only for calls that wait until the child ends, such as `run`. That is a condition on
`Mode::Capture` in `Job::check`. With it, a similar program had no failure in 120 rounds,
against 15 without it. For `spawn`, `withChild` and `Drop` already end the child when its
block is cancelled. The edit is not on this branch, because it changes when a child ends.
