# RFC — Finding unreachable actors without slowing every task

**Status** — The repair of the counter is accepted and comes right after the shared
connections. This RFC proposes how to do it. The way is not decided yet
([question 33](#unresolved-questions)), and nothing is implemented. *Today* describes the
source at `6193d425` (December 2026).

## Summary

Actors that refer to each other in a circle are never freed by counting. Finch searches for
such groups. The search has two problems, and they have different answers:

1. **Comparing counts safely.** The search must not free a group while a task is taking a
   reference to it. Today every task changes one global counter for this, each time it takes
   a reference. This is [the bug](../../global-retain-counter.md) that keeps servers from
   using more cores.
   **Proposal:** divide the counter into parts, two for each core. A task uses one part. The
   search closes all of them, each with the operation that it uses today. In a copy of the two loops, 8
   tasks went from 304 to 7 ns.
2. **Choosing what to check.** Today a search reads everything that idle actors can reach.
   Since `e9a8a04f` it may use a hundredth of the time.
   **Proposal:** keep that. A list of suspects would cost something on every release and
   would not repair the first problem.

The first change stands alone, stays in one file of the runtime and can be built now. We
found one more problem with the second: a long search delays calls to *unrelated* actors. It
needs its own small design and must not hold up the repair.

## Background

### Why a search is needed

```finch
actor Room {
    var members: [Member] = []
}

actor Member {
    let room: Room
}

impl Room {
    func join(_ member: Member) { self.members = self.members.appending(member) }
}

func visit() {
    let room = Room()
    room.join(Member(room: room))
}   // nobody can reach the room now, and its count is still 1

func main() { visit() }
```

The room refers to the member and the member to the room. After `visit` returns, each count
is one because of the other. Nothing else in the program will ever lower them.

### How the search works today

1. It takes a temporary reference, a *pin*, to every actor whose type can be in a circle.
2. It stops new actor calls from starting and pauses the free mutexes. The fields of idle
   actors cannot change now.
3. It follows the fields and counts the references that it finds.
4. It compares. If the count of every object in a group equals the references found inside the
   group, plus the pin, nobody outside has one. The group is dead.

### What can go wrong in step 4

Stopping actor calls does not stop references. A task that holds the room can still copy or
release its reference. Suppose A and B refer to each other and a task holds A:

| The task | The search | It sees |
| --- | --- | --- |
| | reads the count of B | 1, explained by A |
| takes B through A, releases A | | |
| | reads the count of A | 1, explained by B |

Both counts look right, and the task is using B. So the last comparison needs protection.
Today it is one number, `COLLECTOR.retains`:

- `rt_rc_inc` adds one to it, changes the count of the object and subtracts one again. It does
  this for each shared object that can hold a reference. `rt_weak_load` does it too.
- The search changes it from 0 to a special value for the comparison. If it is not 0, the
  search gives up.

The protection is right. Its place is wrong. A task that takes a reference to its own object
waits for all other tasks that do the same with theirs.

## Guide-level explanation

Programs do not change. The [guide](../../../guide/src/actors-locks-and-cleanup.md) keeps its
promise: Finch frees unreachable groups of actors, at a time that is not fixed. After the
repair, this becomes true as well:

> Tasks that use different objects do not wait for each other.

For somebody who works on the runtime, the picture is a building with many doors. Today
everybody goes through one door, and the search locks it for a moment. In the proposal each
worker has a door of its own. The search is rare, so it can walk around and lock them all.

## Problem 1: comparing counts safely

### The proposal: divide the counter

```rust,ignore
// crates/finch-rt/src/arc/actors.rs
const MAX_PARTS: usize = 512;     // room for the largest machine we expect

#[repr(align(128))]               // no two parts share a cache line
struct Part(AtomicUsize);

struct Collector { scan: Mutex<()>, parts: [Part; MAX_PARTS] }

pub(crate) struct RetainGuard(&'static Part);     // remembers which part to leave
pub(crate) struct Validation { closed: usize }    // the parts from 0 to `closed` are closed
```

**A task takes a reference.** It enters its part, changes the count and leaves the part. The
loops and memory orders are those of today. Only the address differs.

**The search compares.** It closes the parts from first to last, each with today's
`compare_exchange(0, VALIDATING, Acquire, Relaxed)`. If a part is in use, it tries that part
again, at most 200 times, and then gives up. It reads the counts only when *all* parts are
closed at once. Dropping `Validation` opens the closed ones, also after giving up.

**Which part.** Each thread takes the next number, modulo the parts in use, when it first needs one, and
keeps it in a thread-local `Cell<usize>`. This covers workers, threads of Rust libraries and
blocked calls. Two threads may share a part. That costs time, not safety. `RetainGuard`
remembers its part, and a task cannot wait while it holds one. So this stays right if
[tasks move between workers](task-migration.md).

**Why it is right.** When all parts are closed, no task is between entering and leaving, and
none can enter. That is the state that the single counter creates today. A reference taken
earlier is visible: leaving a part is a `Release`, and closing it is an `Acquire`. The rest of
the argument is the same as now. After the comparison nobody outside has a reference to
the group, so nobody can take one when the parts open again.

An earlier draft said that a divided gate needs sequentially consistent operations. That was
for a design with a separate `closed` flag. Here the flag and the number are one word, as they
are today, so `Acquire` and `Release` are enough.

**How many parts.** Twice the number of cores, rounded up to a power of two and at most 512.
The runtime decides once, before the first task starts. The rule matters more than the number.
As long as each busy thread has a part of its own, more parts gain nothing. With too few, the
old problem comes back. Nanoseconds for one retain and one release:

| Parts | 8 threads | 18 threads | To close and open all parts, if none is in use |
| --- | --- | --- | --- |
| 1, as today | 285 | 631 | 4 |
| 8 | 6.4 | **124** | 7 |
| 16 | 6.4 | **82** | 14 |
| 18 | 6.0 | 6.0 | 16 |
| 32 | 6.2 | 6.1 | 28 |
| 64 | 7.4 | 6.3 | 57 |
| 128 | 6.5 | 6.1 | 113 |

A first draft had 64 parts on every machine. By this table, a server with 96 or 128 cores
would meet the old problem again. The
factor of two leaves room for threads besides the workers, such as those of blocked calls.

Others choose in the same way:

| System | Number of parts |
| --- | --- |
| Linux, [big reader lock of 2.4](https://github.com/mpe/linux-fullhistory/blob/v2.4.0/include/linux/brlock.h) and [`percpu_rwsem`](https://github.com/torvalds/linux/blob/master/kernel/locking/percpu-rwsem.c) | One for each processor |
| Folly, [`SharedMutex`](https://github.com/facebook/folly/blob/main/folly/SharedMutex.h) | Cores rounded up to a power of two, times two. Storage for 512. |
| Java, [`Striped64`](https://github.com/openjdk/jdk/blob/master/src/java.base/share/classes/java/util/concurrent/atomic/Striped64.java) under `LongAdder` | Grows when threads collide, up to the number of cores |
| Rust, [`dashmap`](https://github.com/xacrimon/dashmap/blob/master/src/lib.rs) | Four times the cores, rounded up to a power of two |
| Rust, [`ShardedLock`](https://github.com/crossbeam-rs/crossbeam/blob/master/crossbeam-utils/src/sync/sharded_lock.rs) of crossbeam | Always 8 |

**What it costs.** Up to 64 KiB of address space. Only the parts in use take memory, 128 bytes
each. The search closes all parts in use instead of one, only after it has found a group that
looks dead. Tasks that take a reference in that moment spin, as today.

### What we measured

A small Rust program has copies of the loops in `rt_rc_inc` and `rt_rc_dec`. Each number is
nanoseconds for one retain and one release, the median of seven runs. *Divided* has 64 parts:

| | 1 thread | 8 threads, own objects | 18 threads, own objects | 8 threads, one object |
| --- | --- | --- | --- | --- |
| Today | 6.3 | **304** | **664** | 1,240 |
| Divided | 5.5 | **7.4** | **6.0** | 248 |
| No gate at all | 3.1 | 3.4 | 3.5 | 348 |
| Versions, explained below | 3.1 | 3.3 | 3.5 | 100 |
| Versions and a mark for suspects | 4.1 | 4.4 | 5.0 | 229 |

Dividing removes almost the whole loss for tasks that share nothing. The gate still costs 2 to
4 ns. The
last column is about the count of the object itself. That is the subject of
[the RFC on shared objects](shared-object-calls.md).

The search gains too. While 8 threads did nothing but take references, it got through the
gate of today in 17 of 2,743 tries, and through the divided one in 70 of 71. It is allowed to
try a part again, and a closed part keeps its tasks out while it closes the next. In a real
Finch program, 8 busy tasks did *not* keep dead actors alive: 398 of 400 were freed, as many
as without load. There a search that gave up was soon repeated.

### Alternatives

| Idea | For | Against | Verdict |
| --- | --- | --- | --- |
| **Divide the counter** | One file. Same operations. Covers every type and `weak`. | Three atomic operations for each reference, as today | **Proposed** |
| **Use the gate only for types that can be in a circle** | Plain data skips the gate completely | The compiler must assume that closures and `any` values can be in one, and routes are made of them. The search has to treat other objects as a boundary, which needs a new proof. | Later, if 2 to 4 ns matter |
| **A version next to each count**, no gate | One atomic operation for each reference | Changes the most important word of the runtime. See below. | Not now |
| **Deferred counting**, as in the collector by Bacon and Rajan | Tasks write to buffers of their own | Decrements wait for a later epoch, so `Drop` would run late. Finch promises more. | No |
| **Stop all tasks** for the comparison | Nothing to do for a reference | Finch would need a safe point in every loop, and blocked calls must be counted as stopped | No |
| **Trace all objects** | No comparison of counts | Finch would have to find every reference on every stack | No |
| **Leave dead circles**, or require `stop` | No search | A leak that depends on the shape of the data. Finch promises the opposite. | No |

### Versions, and why not first

The search could *find* a moment at which all counts were right, without creating one. Each
release also raises a version, kept in the same word as the count. The search reads all words
twice. If nothing changed, all counts were right at one moment.

This is faster than any gate, and the model below found no mistake in it. But two equal reads
are **not enough on their own**, as an earlier text said. The design also needs all of this:

- The fields of the group must not change from the time they are read until the second read is
  complete. Holding the turns only while reading the fields is not enough.
- All first reads come before all second reads. First reads are `Acquire`, releases `Release`.
- A `weak` load takes a reference without having one. The search has to lock the state of each
  weak reference to the group, *between* the two reads. Before the first read is too early,
  because a task can still create one.
- A version of 30 bits repeats after about a billion releases of one object. The search has to
  give up if it was interrupted for a long time.
- A count would have 32 bits instead of 62. The proofs of every place that reads or writes a
  count have to be redone: retain, release, publication, copy-on-write, retirement, weak loads.

The gain over the divided gate is 2 to 4 ns for own objects. For one object used by 8 tasks it
is 248 to 100 ns. Much of that may come from one simpler change, a single atomic addition in
place of the loop in `rt_rc_inc`. That can be tried without versions. Come back to versions if
a profile still shows the gate after the repair.

## Problem 2: choosing what to check

This does not block the repair. No list makes the comparison safe, and the divided gate works
with any choice.

### What today's search costs

- **Time.** At most a hundredth, since `e9a8a04f`. The first 10 ms are free. One search over a
  million objects took 148 ms, so in such a program the next comes about 15 seconds later.
- **Each actor call.** `rt_actor_enter` notes the actor in a table with 64 locks, if its type
  can be in a circle. We did not measure this.
- **Pauses.** No actor call can start while a search reads. We measured the longest call to an
  actor that has nothing to do with the large one:

| Objects behind another, idle actor | Longest call in one second |
| --- | --- |
| 0 | 33 to 37 µs |
| 10,000 | 0.76 ms |
| 100,000 | **14 ms** |

The limit makes such pauses rare. It does not make them shorter. This is the real weakness.

### The options

**Keep the paced search.** It finds every dead group in the end, because it does not depend on
noticing the right moment. It costs nothing on a release. Memory can stay in use longer in a
program with much data.

**Suspects.** The collector for objects of a single task starts from objects whose count was
lowered and did not reach zero. Shared objects could do the same. A search would then read only
what changed. In detail it is harder than it looks:

- *Any* shared object of the circle can lose the last outside reference, also a closure or an
  array. So every release of such an object has to check a mark and perhaps make an entry.
- The mark must be in the same word as the count. If it is separate, a dead group can be lost:
  a task sees "already listed", the search clears the mark and reads the old count, and then
  the task lowers it. Nobody looks at this group again. The model finds this case.
- An object can be freed while it is listed. A table of entries by address, divided like the
  weak table, solves this. The last release removes the entry. A `weak` claim for each entry
  costs an allocation, and handing the reference to the list would delay `Drop`.
- If a search gives up, it has to list its suspects again.
- A popular object that is alive, such as a router, becomes a suspect after every search. Its
  graph is often the largest in the program. Then the search is as long as today, and so is
  the pause.

In our copy of the loops the mark alone raised a retain and a release from 3.3 to 4.4 ns with 8
threads. The locks for making entries come on top. In return, a program with many *quiet*
actors would have short searches. We know no Finch program that needs this today.

**Pause less.** A search could start from one actor, stop only the actors that it reaches, and
let them go before it starts from the next. A dead circle is always reached from each of its
members. Unrelated actors would never wait. This attacks the 14 ms directly and leaves releases
alone. It needs a rule for groups that overlap, so that shared data is not read many times,
and a way to stop one actor, as a mutex can be paused now. We have not designed it.

| | A release costs | Finds every group | Long pause for unrelated actors |
| --- | --- | --- | --- |
| Paced search, today | nothing extra | yes | yes, rarely |
| Suspects | a mark, sometimes a lock | only if no case is missed | yes, when a large live graph is listed |
| Paced, one actor at a time | nothing extra | yes | no |

### Recommendation

Keep the paced search. **Suspect lists are not worth their cost on every release now.** If the
pauses matter in a real program, design the third option first. Look at suspects again if a
program with very many quiet actors spends its hundredth without freeing what it should.

## Drawbacks

- **A reference to a shared object still needs three atomic operations.** They no longer meet,
  but they are not free.
- **Threads can still share a part**, if a program has many threads outside the workers or more
  than 256 cores. A few tasks then meet again, not all.
- **Closing takes longer.** If the system interrupts the search between closing and opening, all
  tasks that take references wait. This can happen today too. In the copies the longest
  time was 11 µs with 64 parts and 18 µs with one, so interruptions matter more than the number
  of parts.
- **The strongest argument against this proposal:** the word of the count has to change anyway
  if versions come later. Then the divided gate was work that is thrown away. We accept that,
  because it is little work, and most of its tests also serve the other design.

## How others do it

| System | What it does | What it teaches |
| --- | --- | --- |
| **Linux** | The [big reader lock](https://lwn.net/Articles/378911/) has one lock for each processor. A reader takes its own, a writer takes all of them. The article says that it fits "only in cases where read-only use predominates by a large margin". | The proposal is this lock. References are the readers, the search is the writer. |
| **Bacon and Rajan**, a collector for Java | Counts are changed in epochs, and decrements are applied one epoch later. Before freeing a circle, two tests check whether another task interfered: Σ and Δ. We read [their patent](https://patents.google.com/patent/US7216136B2/en). We could not open the paper of 2001. | Finding candidates and proving them dead are separate steps. As we understand it, versions would play the part of the Δ-test. The delay does not fit `Drop`. |
| **Pony** | One [cycle detector](https://github.com/ponylang/ponyc/blob/main/src/libponyrt/gc/cycle.c) for all actors. First every actor reported to it, which made it a bottleneck. Now only blocked actors do, and it runs at intervals. Its authors write that changes for speed "introduced race conditions" and warn: "Tread carefully." | Pacing worked. Reducing the candidates paid off there, and it cost correctness for a while. |
| **Python** without the global lock | [Pauses all threads](https://github.com/python/cpython/blob/main/InternalDocs/garbage_collector.md) and "always scans all container objects" | A complete scan is acceptable to a large project. The pause is its price. |
| **Nim** | [ORC](https://github.com/nim-lang/Nim/blob/devel/lib/system/orc.nim) keeps suspects for each thread. If a search frees less than half of what it touched, the next one waits longer. | A list needs pacing as well |
| **Swift** | Counts only. Circles leak unless a reference is `weak`. *(From memory.)* The word of an object has [30 bits for the strong count](https://github.com/swiftlang/swift/blob/main/stdlib/public/SwiftShims/swift/shims/RefCount.h) and moves to a side table if needed. | A smaller count is workable |
| **Erlang**, **Akka** and **Pekko** | An actor lives until it ends or is stopped. [Pekko](https://pekko.apache.org/docs/pekko/current/typed/actor-lifecycle.html): actors "do not stop automatically when no longer referenced". For Erlang and Akka this is from memory. | No search is needed if the program does the work. Finch chose otherwise. |

## Verification

### What a model showed

The checker tries **every** execution of a few small threads, including the stale values that
arm64 may return for relaxed reads. It covers relaxed, acquire and release operations. It is
kept outside the repository for now. Fifteen correct models passed:

- the gate of today and the gate in two parts, each with one task and with two,
- versions with two objects and up to five moves, with three objects, with two tasks, with a
  reference handed to another task, with a `weak` load and with an actor call that empties a field,
- suspects with a mark in the word of the count.

In each of them the search also freed the group in some executions. A model that never frees
anything would prove nothing. Twelve models that we broke on purpose all failed:

| Broken on purpose | What happens |
| --- | --- |
| Only one of two parts closed | An object is freed in use |
| Parts closed one after the other, never all at once | An object is freed in use |
| A part closed without `Acquire`, or left without `Release` | An object is freed in use |
| Counts read once without a gate, no version, a first read or a release that is relaxed | An object is freed in use |
| Weak state not locked, or looked up before the first read | An object is freed in use |
| Actor calls admitted after the fields were read | An object is freed in use |
| The mark for suspects outside the word of the count | A dead group is on no list |

**What it does not show.** It checks the design and not the code of the runtime. It knows two
parts and not more. It leaves out sequential consistency and one effect of arm64, a relaxed read
that sees a write which depends on it. The checker itself is new and has no proof. We first used
loom 0.7.3. It did not try all orders when a loop with compare and swap was involved: in a tiny
program it found one of three possible results. Do not use its silence as evidence here.

### What the change needs

- **Kani.** Give the functions a slice of parts, so that the harnesses can use two. Extend
  `proof_actor_edges_recheck`, `proof_actor_edges_identify` and `proof_actor_edges_singleton`
  with a retain in *any* part, and with giving up when only some parts are closed. The comment
  above `Collector` explains why its words share one allocation in Kani. Keep that.
- **Mutations.** Close only the first part. Open each part before closing the next. Leave a
  different part than the one entered. Forget to open the closed parts after giving up. Keep
  `actor-leak-validation` and `actor-ignore-refused-validation`.
- **Miri**, with many seeds, over the real functions with several threads. Kani does not show
  different orders of memory.
- **Stress.** `stress/actor_cycles.finch` and `stress/actor_mutex_values.finch` with tasks that
  take references during the searches, under the sanitizers, on arm64 and x64.
- `./scripts/verify-unsafe.sh`, complete, as for every change to ARC.

## Plan

**Step 1 is the repair. It needs none of the later steps.**

| Step | Work | Go on if |
| --- | --- | --- |
| 1a | Add two workloads to `stress/parallel_scaling.finch`: each task uses its own shared object with a `String`, and its own shared closure. | Both fail the limit of 4 between one task and eight. Otherwise find out why first. |
| 1b | Divide the counter in `arc/actors.rs`. `header.rs` and `weak.rs` keep calling `retain_guard()`. Add the proofs and mutations above. | Both workloads stay under 4. One task is at most 2% slower. All checks pass. Then land it and close the bug. |
| 1c | Repeat the Wisp test with 1, 8 and 16 tasks | This decides about the next steps in [the RFC on shared objects](shared-object-calls.md#plan), not about 1b |
| 2 | *Only if a profile still shows the gate:* first a single atomic addition in `rt_rc_inc`, then the filter by type, then versions | At least 5% more requests in Wisp with 8 tasks for each |
| 3 | *Only if pauses matter in a program:* a design for searching one actor at a time | A call to an unrelated actor stays under 1 ms with 100,000 objects elsewhere |

## Unresolved questions

33. **How should the counter leave the path of ordinary references?** *Recommended: divide it
    into two parts for each core and let the search close all of them.* A version next to each count is
    faster by a few nanoseconds and changes much more.
34. **Which objects should a search check?** *Recommended: keep today's paced search.* Work on
    its pauses if a program shows that they matter, before any list of suspects.
35. **Should the small checker join the repository** and run with the other checks? *Recommended:
    yes, with step 1b.* It takes two seconds. This also bears on
    [question 18](../questions.md).

## What was checked

Everything ran on 23 December 2026 on an M5 Max with 18 cores, macOS 27, with a load between 2
and 4.

**Run**

- The checker, with the results above.
- The copies of the loops. They are not the runtime: there is no scheduler, no destructor and
  no other work. The real gain has to come from step 1b.
- The two Finch programs, for freed actors and for pauses, with the compiler installed on 22
  December. That one does not have the limit of `e9a8a04f`, so its searches are more frequent.
  The length of a pause does not depend on the limit. Freeing actors was run once and pauses twice.

**Read, not run**

- The collector, the headers, weak references, actor turns and the existing proofs.
- The sources linked above.

**Taken from elsewhere**

- 148 ms for a million objects, from the message of `e9a8a04f`.

**Guessed**

- That x64 and Linux show the same gain. The bug itself was measured on Linux arm64.
- That 200 tries is a good number, and that two parts for each core are enough for the extra
  threads of a real program.
- That a program with much data and constant load could free actors late because its rare
  searches give up. We did not see it.
