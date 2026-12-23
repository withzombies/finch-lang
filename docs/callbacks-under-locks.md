# Callbacks under locks

**Status** — A review at `1ef212d0`, 2026-12-23, of every place in `stdlib` that runs a
caller's code or waits for I/O while it holds a mutex, an actor turn, a permit or a place in
a pool. The branch was later rebased, and the bugs that it found are repaired. Two points are
[still open](#open-points).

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
| `Mutex.withLock`, `update` | mutex | traps, names the line | users of the mutex | hangs, other work adds a check | no | no | — | Intended. Use `sync.withLocks` for two. Run |
| `sync.withLocks` | 2–10 mutexes | traps | users of them | no, fixed order | no | no | — | Intended. Read |
| `Semaphore.withPermit`, `tryWithPermit` | permit | needs a second permit, hangs without one | if no permit is free | hangs | no, permit returns | no | — | Intended. The guide says so now. Run |
| Actor methods | turn | allowed | callers of the actor | traps, names the cycle | no | no | — | Intended. Run |
| `Service.call` | owner task | own call gives `.unavailable`, A to B to A hangs | callers of the service | hangs | no | no | — | Intended, but see [the cycle](#open-points). Run |
| `tasks.withPool` with nested `parMap` | place | runs inline, finishes at `limit: 1` | shares the limit | no | no | — | — | Good. Run |
| `OnceFlag.callOnce` | nothing, a claim | gives `false` | no | — | claim stays | no | — | Intended. Documentation added. Run |
| `TokenBucket`, `BoundedQueue`, `ActorCell` | mutex or service | no callback | no | — | no | no | — | Good. Read |

## Collections and parallel work

| Operation | Holds | 1 Re-entry | 2 Others | 3 Order | 4 Left behind | 5 Two turns | 6 Parts | Verdict |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| `ConcurrentMap.getOrInsert`, `upsert` | the key, was: the shard | own key stops the program and names its line, other keys allowed | tasks that change this key | two keys in opposite order hang, like two mutexes | nothing, the next task runs its own callback | no | — | **Repaired** in `5240510b` and `de7a2dd0`. Run |
| `sync.Cache.get` | the key, during `load` | as above | callers for this key, unless an old value may be shown | as above | nothing, the next task runs its own `load` | no, a load that was forgotten is not kept | — | Good. Run |
| `sync.Cache`, `==` and `hash` of a key | a part of the cache | allowed, but a change can be lost | the part | traps | no | no | — | As for `ConcurrentMap`. Documentation added. Read |
| `sync.Cache.count`, `forgetAll` | one part at a time | — | — | — | — | — | not one moment. There is no `isEmpty` | Documentation added. Read |
| `ConcurrentSet` and `ConcurrentMap` one-key calls | shard actor, during `==` | allowed, but an insert can be lost | the shard, and all whole-map calls | traps | no | no | — | `==` and `hash` must not use the collection. The guide says so now. Run |
| `isEmpty` | shard, one at a time | — | — | — | — | — | was: could be true when never empty | **Fixed.** Run |
| `count` | as above | — | — | — | — | — | can count a moved item twice or not at all | Guide says so. Run |
| `clear`, `snapshot` | as above | — | — | — | — | — | not one moment | Guide says so. Read |
| `keys`, `values`, `toArray`, `toSet`, `insertAll` | as above | — | — | — | — | — | not one moment | Type comment says so. Read |
| `tasks.Combinable.record`, `recordAt` | stripe mutex | refused with a message, also from a child task | the stripe | refused, was: hangs | no | no | — | **Fixed.** Run |
| `Combinable.combine`, `values`, `reset` | stripe, not during `merge` | allowed | no | no | no | — | not one moment | Documentation added. Read |
| `streams.worklist(dedupBy:)` | nothing during `==` and `hash`, was an OS lock | allowed, was: could hang | no, was: could stop the program | no | no | no | — | **Fixed.** Run |
| `parMap`, `parReduce`, `streams.merge` | nothing during the callback | — | the limit only | no | no | — | — | Good. Read |

## Locks of the OS in the runtime

`finch-rt` uses `std::sync::Mutex` for its own tables. A task that waits while it holds one
blocks an OS thread, and can continue in another one. These places run or could run a
callback from Finch.

| Place in `crates/finch-rt/src` | Callback | Lock during the callback |
| --- | --- | --- |
| `stream/worklist.rs`, keys seen so far | `dedupBy`, `hash`, `==` | was: held during `==`. **Fixed** |
| `stream/worklist.rs`, the queue | the worker | none |
| `stream/mod.rs`, `pull_source.rs`, `pipe.rs`, `par_stage.rs` | stages, sources and reducers | none. The cursor is taken out first |
| `collections/array_par.rs`, `table.rs` | `map`, `sort`, `==`, `hash` | none |
| `sync/service.rs`, `service/typed.rs` | startup and `call` | none. The owner task runs them |
| `sync/mutex.rs`, `semaphore.rs`, `actor/` | `withLock`, `withPermit`, methods | none. The task holds the runtime's own lock |
| `sync/channel.rs`, `scope/` | none | — |
| `arc/` | `Drop` hooks and generated visitors | short. They cannot wait |
| `batteries_sys/` for SQLite, regex, TLS and `watch` | none | — |

All of these come from reading, except the first, which was run.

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
| `process` calls that a timeout interrupts | a thread watches the child | — | no | — | was: a timeout around other work could end a started child | — | — | **Fixed.** Run |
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
- **A slow `==` in a worklist.** `streams.worklist(dedupBy:)` compared keys under a lock of
  the OS. If `==` waited, the other workers blocked their threads, and even a time limit did
  not fire. Now a worker copies the keys with the same hash, compares them without the lock
  and looks again before it adds its own.
- **A time limit during `==` or `hash`.** These run to the end, because the collection needs
  an answer. `tasks.sleep` ignored that when a time limit passed, and the program died with
  an illegal instruction. This was so for a plain `Set` too. The block ends afterwards now. A `==` that opens a
  scope [still has the problem](#a-time-limit-during-a--that-opens-a-scope).
- **A started child and a timeout.** A `withTimeout` that expired in the task that started a
  child could end the child, in about 15 of 100 rounds of a test program. Only `run` and the
  other calls that wait for the whole job watch the calling task now. The
  [guide](../guide/src/stdlib/process.md) says when a child ends.
- **Nested updates of a `Combinable`.** They worked, trapped or hung, depending on the
  stripe. Now each one stops the program with a message that names the mistake.
- **`isEmpty` of `ConcurrentSet` and `ConcurrentMap`.** With one item that only moved, 2946
  of 200,000 calls returned `true`. Each shard counts its inserts now. The call looks at the
  shards twice, and an equal count shows that all were empty in between.

Writes to a child after a cut-off write, and to a temporary file after `cleanup()`, return an
error where the call used to succeed. No documentation promised the old behavior, but a
program can notice.

## Open points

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

The check on `wip/actor-search-pauses` stops two mutexes in opposite order, but it does not
follow a service. This program hangs there too. **Suggested fix:** record `Service.call` as a
wait for the task that owns the service. The runtime knows that task. A call that waits for a
place in a full queue needs the same record. A later `close` can still end such a wait, so a
cycle through a service should be a warning unless nobody else can close it.

### A time limit during a `==` that opens a scope

The compiler holds back a cancellation while the `==` or `hash` of a key runs, because the
collection needs an answer. A scope inside of it does not follow that. `withScope`, `par let`,
`withTimeout` and so also `http.Client.send` report the cancellation when they end, and the
program dies with an illegal instruction and no message.

```finch,no_run
import tasks

struct Key { let n: Int }

impl Equatable for Key {
    func equals(_ other: Key) -> Bool {
        withScope { scope in scope.spawn { tasks.sleep(milliseconds: 3) } }
        return self.n == other.n
    }
}

impl Hashable for Key {
    func hash(into hasher: Hasher) { hasher.combine(1) }
}

func main() {
    let cut = tasks.withTimeout(milliseconds: 40) { () -> Result<Int, String> in
        var seen: Set<Key> = Set()
        for n in 0..<200 { seen = seen.inserting(Key(n: n)) }
        return .ok(seen.count)
    }
    print(cut == .err(.expired))
}
```

Every scope also holds back cancellation while it ends, so the runtime cannot tell the two
apart. **Suggested fix:** give key callbacks a mark of their own. While it is set, a scope
neither passes the cancellation to its children nor reports it, and children get no deadline.
A smaller step is to refuse an `==` or `hash` that starts tasks when the program is compiled.
