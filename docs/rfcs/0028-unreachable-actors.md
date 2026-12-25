# RFC 0028: Finding unreachable actors without slowing every task

**Status:** Accepted on 23 December 2026, being built. **Step 1**, the divided counter, is on
`main`. **Step 2**, a search that does not hold others up, is being built on
`wip/actor-search-pauses`. [Mutexes as further roots](#mutexes-as-further-roots) are built.
No question is open. *Today* describes the source at `9f482c16`
(December 2026), before both.

## Summary

Actors that refer to each other in a circle are never freed by counting. Finch searches for
such groups. The search has two problems. Both are repaired, one after the other:

1. **Comparing counts safely.** The search must not free a group while a task is taking a
   reference to it. Today every task changes one global counter for this, each time it takes a
   reference. This is [the bug](../global-retain-counter.md) that keeps servers from using
   more cores. **Proposal:** divide the counter into parts, two for each core. A task uses one
   part. The search closes all of them, each with the operation that it uses today. In a copy
   of the two loops, 8 tasks went from 304 to 7 ns.
2. **Reading a large graph.** Today no actor call can start while a search reads. With 100,000
   objects behind one idle actor, a call to an *unrelated* actor waited 14 ms.
   **Proposal:** the search only *marks* the idle actors that it reads. A call takes the mark
   away and goes on. It loses nothing by that, because a call proves that the actor is
   still in use. The last comparison no longer closes the gate for everybody either.

In copies of both searches with a million objects, the longest call to an unrelated actor fell
from 34–47 ms to 6–30 µs. That is what it is without any search. No release of a reference costs
more, and no call takes a new global lock on its usual path.

*What* a search checks stays as it is: everything that idle actors can reach, in at most a
hundredth of the time.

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

Programs do not change. The [guide](../../guide/src/actors-locks-and-cleanup.md) keeps its
promise: Finch frees unreachable groups of actors, at a time that is not fixed. After the
repair, this becomes true as well:

> Tasks that use different objects do not wait for each other. A search for unreachable actors
> does not hold up a program, however much data it has.

For somebody who works on the runtime, the picture is a building with many doors. Today
everybody goes through one door, and the search locks it for a moment. In the proposal each
worker has a door of its own. The search is rare, so it can walk around and lock them all.

The second change is about the rooms. Today the search closes the whole building while it
looks. In the proposal it hangs a note on each empty room that it looks into. Whoever wants to
use a room takes the note down and walks in. The search sees that the room is in use, and that
is all it wanted to know.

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

**Which part.** Each thread takes the next number, modulo the parts in use, when it first needs
one, and keeps it in a thread-local `Cell<usize>`. This covers workers, threads of Rust
libraries and blocked calls. Two threads may share a part. That costs time, not safety.
`RetainGuard` remembers its part, and a task cannot wait while it holds one. So this stays
right if [tasks move between workers](0024-task-migration.md).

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
[the RFC on shared objects](0027-shared-object-calls.md).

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

## Problem 2: reading a large graph

### What today's search costs

- **Time.** At most a hundredth, since `e9a8a04f`. The first 10 ms are free. One search over a
  million objects took 148 ms, so in such a program the next comes about 15 seconds later.
- **The first pause.** `with_idle_actors` locks all 64 owner tables until the search is
  complete. No actor call can start. The free mutexes that it found stay locked too. We
  measured the longest call to an actor that has nothing to do with the large one:

| Objects behind another, idle actor | Longest call in one second |
| --- | --- |
| 0 | 33 to 37 µs |
| 10,000 | 0.76 ms |
| 100,000 | **14 ms** |

- **The second pause.** When a group looks dead, the gate closes. The search compares every
  count again and then retires every object: it changes the count and removes the weak
  references. Meanwhile no task in the process can take a reference. In a copy of these loops:

| Dead objects | Gate closed, today | Compare | Retire |
| --- | --- | --- | --- |
| 1,000 | 0.01 ms | 0.00 | 0.01 |
| 100,000 | 1.2 ms | 0.3 | 0.9 |
| 1,000,000 | **37 ms** | 5 | 31 |

The limit on time makes such pauses rare. It does not make them shorter.

### What to check

**Keep the paced search over everything.** It finds every dead group in the end, because it does
not depend on noticing the right moment. It costs nothing on a release.

The other choice is a list of **suspects**. The collector for objects of a single task starts
from objects whose count was lowered and did not reach zero. Shared objects could do the same.
A search would then read only what changed. In detail it is harder than it looks:

- *Any* shared object of the circle can lose the last outside reference, also a closure or an
  array. So every release of such an object has to check a mark and perhaps make an entry. In
  our copy of the loops the mark alone raised a retain and a release from 3.3 to 4.4 ns.
- The mark must be in the same word as the count. Otherwise a dead group can be lost: a task
  sees "already listed", the search clears the mark and reads the old count, and then the task
  lowers it. Nobody looks at this group again. The model finds this case.
- An object can be freed while it is listed, so the last release has to remove its entry.
- A popular object that is alive, such as a router, becomes a suspect after every search. Its
  graph is often the largest in the program. Suspects would not shorten the pause then.

They are not worth their cost on every release. Look at them again if a program with very many
quiet actors spends its hundredth without freeing what it should.

### How to read it without holding others up

**The idea.** Why may no call start today? Because it could change fields that the search has
read. But whoever calls an actor has a reference to it from outside the group. So the actor is
*alive*, and so is everything that it leads to. The search does not have to prevent the call. It
only has to hear about it, and stop reading there.

**Marks.** The search marks an idle actor as *being read* before it reads the fields. It does not
wait and it holds no lock afterwards. Three things take the mark away:

1. A call to the actor.
2. The end of the actor, when its last reference goes away in the ordinary way.
3. For a mutex, which gets the same kind of mark: a task that locks it.

Each of them *reports* the object. The search treats a reported object, and everything that it
found through it, as alive. It never looks at those objects again in this search, because
from now on they may change or be freed.

**The desk.** Reports go to one small list behind a lock, the *desk*. The search holds this
lock while it reads, but only for one *chunk*: 64 objects or 1,024 elements of an array. So a
task that has reported knows that the search is not reading its fields right now, and that it
will see the report before it reads on.

```text
a call to actor A                         the search, for each chunk
-----------------                         --------------------------
lock A's owner table (as today)           let waiting reports go first
begin the turn (as today)                 lock the desk
is A marked? clear the mark               reports? unlock, set those parts aside, start again
unlock the owner table                    read up to 64 objects that are not set aside
only if it was marked:                    unlock the desk
    lock the desk, report A, unlock       add what it read to its own records
run the method
```

Without a mark a call costs what it costs today, plus one look at a word in the header of
the actor that it uses anyway. It meets the desk once for each actor and search.

#### What keeps the objects alive while the search reads

This is the dangerous part. The search uses no pins. Each object is safe for one of these
reasons:

| Object | Safe because |
| --- | --- |
| An actor from the table of all actors | The search marks it while it holds the lock of that table. A dying actor leaves the table first and then looks for a mark. |
| Anything found through a marked actor | The actor's fields refer to it, and they cannot change before a report |
| Anything found through a shared object without a turn, such as a class with `let` fields | Those fields never change, and the object itself is safe |
| Something found through a *reported* object | **Not safe.** The search sets it aside, with all that its records lead to, before it reads on. For this it needs only its own records. |

If an object is found through two actors and one is reported, it is set aside too. That is
careful and not wrong.

No pins has a second advantage. Today an actor can lose its last reference during a search. Its
`Drop` work then waits for the search. In the proposal it runs at once.

A mark can stay on an actor after its search. That is harmless. The next call clears it. If no
search is running, the report is thrown away. If one is running, that actor counts as
alive until the next search.

#### The last comparison, without closing the gate

After reading, the search knows for each object how many references it found inside. Objects
whose count is higher are alive, with everything they lead to. The rest are *candidates*. Now
it must be certain that no task took a reference to one meanwhile. It asks the tasks to say so:

1. **Announce.** Set a bit, `CHECKING`, in each part of the divided counter, one part after the
   other. For each, close the part, wait until no task is inside, set the bit and open it. From
   now on, a task that takes a reference sees the bit in the word that it changes anyway. If
   the object is a candidate, it reports it at the desk.
2. **Compare.** Read each count once, in chunks, with `Acquire`.
3. **Decide.** Lock the desk. Without reports, and if all counts match, the group is
   dead. Note this at the desk. With reports, set those objects and all that they lead to aside,
   and decide again about the rest.
4. **Retire** the objects in chunks, with the parts open. Then take the bit away in the same
   way as it was set.

**Why it is right.** Suppose a task has a reference to a candidate at the moment of the
decision. Either it took it before the announcement. Then it still had it when the count was
read, and the count was too high. Or it took it afterwards. Then it reported it. The report
comes before the task can do anything else, such as release the reference that it came from. In
both cases the search does not decide that the group is dead. And if nobody has a reference at
that moment, nobody can get one, except through `weak`.

**`weak` references.** Loading one is taking a reference, so it reports too. It also has to ask:
while the bit is set it looks at the desk. If the target is already declared dead, it gives
`nil`, even if the search has not removed the weak reference yet.

**What it costs.** Taking a reference to *any* object needs a lookup while the bit is set. This
is only the case when a group looks dead, and lasts through comparison and retirement: about 37
ms for a million dead objects in our copy, when nothing interrupts it. We did not measure how
much slower a reference is then. So that it stays short, these slices do not wait for the limit
on time.

#### Slices

A search runs on a worker, in place of a task. Others can take the waiting tasks of this
worker, but a program with one worker would stand still. So a search stops after about 1 ms and
goes on at a later safe point, within its hundredth. Between slices nothing is locked. The
marks stay, and a report then does not wait at all.

As built, any thread goes on with the search at its next safe point. No single step may grow
with the program, so the graph is a list of chunks with a tree of addresses. A hash table that
grows had taken 14 ms with a million objects. The roots, the list of candidates, the objects
that a report leads to and the memory of the search are handled in pieces too. Three limits
remain:

- **A weak load during the last comparison is a use.** The comparison looks at the candidates
  only, so a small group is decided within one slice. For a million dead objects it takes many
  slices. A task that loads a weak reference into such a group all the time can keep it alive.
  The search in one go had the same weakness, but in a much shorter time.
- **The graph stays in memory between slices.** For a large program that is most of the time.
- **One long destructor is not divided.** That is a `Drop`, or the last reference to a large
  ordinary object outside of the group.

A dead group is freed in the rest of the slice in which the search ends. If that is not enough,
a new task goes on, and yields after each millisecond. The queue of the scheduler then does all
that we need. Other tasks get their turn, an idle program goes on at once, and a program ends
only after its last task, so each `Drop` still runs once. We need no thread and no share of the
time for this. An explicit search still frees all that it finds before it returns.

The longest call in `stress/actor_pauses.finch --times`:

| | 100,000 objects | A million objects |
| --- | --- | --- |
| One CPU of Linux arm64, two runs | 1.1 ms | 1.1 ms |
| All 10 cores of the same computer, one run | 1.1 ms | 1.1 ms |
| macOS arm64, five runs | 1.0 to 2.2 ms | 1.1 to 3.5 ms |
| macOS arm64 before the slices | 17 ms | Half a second |

**The system disturbs these times.** A task that takes references waits up to several
milliseconds now and then. We traced each wait of more than 0.1 ms. The thread did not compute
in that time, and it did not wait for the search, so the system had given its core to another
program. The program also measures without any search, and finds the same: up to 10 ms, on a
Mac with a load of 7 to 12.

### The bounds

| Who waits | For what | Bound | In our copies |
| --- | --- | --- | --- |
| A call to an unrelated actor | One entry in its owner table, or copying the addresses from one of 64 tables of actors | Does not depend on objects. 1/64 of the number of actors. | 6–30 µs, as without a search. 58 µs to copy with a million actors. |
| A call to an actor that is being read | One chunk, and other reports | 64 objects or 1,024 elements | 99.9% under 0.11 ms, longest 0.18 ms |
| A task that locks a mutex that is being read | The same | The same | Not measured |
| A task that takes a reference | The tasks in the same part, once at each announcement | One retain | At most 0.25 µs |
| Tasks behind the search on a single worker | One slice of the search or of a teardown | About 1 ms, or one long destructor | 1.0 ms with 100,000 dead objects, up to 2.2 ms with a million. 39 ms before the teardown was divided. |

The bounds count work and not time. If the system stops the thread of the search in the
middle of a chunk, a reporting task waits until it runs again. Every lock of the runtime has
this weakness. Freeing a dead group runs its destructors, on the thread of the search or in a
task of its own. It holds no lock.

### The difficult cases

- **One actor with a huge array.** The visitor of an array reads all elements at once today. It
  needs a start and an end, so that a chunk can stop inside. The same holds for tables behind
  dictionaries and sets. Both belong to the runtime. Classes and structs have few fields.
- **A live router that leads to everything.** It is read once in small chunks, or not at all if
  somebody calls it. Nobody waits for it.
- **An actor that is always busy.** It has a turn, so it is alive. The search stops there, as
  today.
- **Free mutexes.** Today the search keeps the lock of their queue. It sets a mark under
  this lock instead and lets go. Every way to lock a mutex takes that lock and sees the mark.
- **Overlapping groups.** There is one graph for the whole search. Each object is read once,
  however many actors lead to it.
- **Private objects of an actor** have ordinary counts, not atomic ones. The search reads them
  only under the actor's mark. The two locks, of the owner table and of the desk, order this
  with the turns before and after.
- **Two searches.** There is only one. A second thread finds it taken and goes on, as today.
- **Deadlocks.** The search never waits for a task, a turn or an owned mutex. Under the desk it
  only *tries* the locks of owner tables and mutex queues, and comes back later if one is
  taken. A task that reports a call holds none of these locks. A task that reports a reference
  may be inside a part, and the search never waits for a part while it holds the desk. The
  deadlock detector knows nothing of this wait and does not need to, because no task has to act
  to end it. `TURNS` is not involved. The branch `wip/faster-locks-and-deadlock-check` changes
  the owner tables and the mutex. Build this on top of it.
- **Does it end?** Yes. The search takes the list of actors once. Each object is read once at
  most. Each repeated decision has fewer candidates.
- **Is every dead group found?** Yes, by the first search that begins after its death. Nobody
  can call its members, so nobody reports them. A group that dies during a search may have to
  wait for the next. The exceptions of today remain, for example an object on the list of the
  local collector. One is new: an old mark or a reused address can make a search pass over a
  group. The next search finds it.

### Alternatives

| Idea | For | Against | Verdict |
| --- | --- | --- | --- |
| **Marks, reports and chunks** | All pauses small and bounded. No pins. Nothing on a release. | A new protocol between calls and the search | **Proposed** |
| **Start from one actor and stop only what it reaches** | Small change. Unrelated actors never wait. | A router reaches almost everything, so its users still wait for the whole graph. Shared data is read again for each start. | No. It misses the goal in the common case. |
| **Copy the references of one actor at a time**, then check turn numbers | No protocol while reading | A copied reference can point to a freed object as soon as the actor runs. Pins prevent that: two atomic operations for each reference, and `Drop` waits for the search. A turn number costs something on *every* call. | No. The marks give the same answer for less. |
| **Slices alone** | Short pauses for the worker | Something must keep the graph fixed or notice changes between slices | Part of the proposal |
| **Compare inside the gate, retire outside** | Small. Saves about six sevenths of the second pause. | 5 ms for a million objects remain, for *all* tasks. It also needs the list of the dead for `weak`. | No, but see step 2b |
| **A version next to each count** | No gate and no announcement | [As above](#versions-and-why-not-first), a new layout for each count | Not needed |

## Drawbacks

- **A reference to a shared object still needs three atomic operations.** They no longer meet,
  but they are not free.
- **Threads can still share a part**, if a program has many threads outside the workers or more
  than 256 cores. A few tasks then meet again, not all.
- **Until step 2, closing takes longer.** If the system interrupts the search between closing
  and opening, all tasks that take references wait. This can happen today too. In the copies
  the longest time was 11 µs with 64 parts and 18 µs with one, so interruptions matter more
  than the number of parts.
- **The first search of a large program takes longer to finish.** With a million objects, 148 ms
  of work in slices are spread over 14 seconds. A group can die just after the search has read
  its place. It is then freed after up to 29 seconds, where today it is 15.
- **Memory.** The records of a search live as long as the search. In our copy they took 47 MB for
  a million objects.
- **The strongest argument against step 2:** today's search is simple, because the world stands
  still. The new one runs next to the program, and its safety depends on every place where a
  field of an idle actor can change or its objects can be freed. A new kind of object, or a new
  way to enter an actor, that forgets to report is a use after free. Pony took a similar step,
  and it [cost them race conditions](#how-others-do-it). The answer is one function for marks
  and reports that all of these places call, with a mutation for each. If that does not
  convince in the review, *starting from one actor* is the safe, partial repair.

## How others do it

| System | What it does | What it teaches |
| --- | --- | --- |
| **Linux** | The [big reader lock](https://lwn.net/Articles/378911/) has one lock for each processor. A reader takes its own, a writer takes all of them. The article says that it fits "only in cases where read-only use predominates by a large margin". | The proposal is this lock. References are the readers, the search is the writer. |
| **Bacon and Rajan**, a collector for Java | Counts are changed in epochs, and decrements are applied one epoch later. Before freeing a circle, two tests check whether another task interfered: Σ and Δ. We read [their patent](https://patents.google.com/patent/US7216136B2/en). We could not open the paper of 2001. | Finding candidates and proving them dead are separate steps. As we understand it, versions would play the part of the Δ-test. The delay does not fit `Drop`. |
| **Pony** | One [cycle detector](https://github.com/ponylang/ponyc/blob/main/src/libponyrt/gc/cycle.c) for all actors. First every actor reported to it, which made it a bottleneck. Now only blocked actors do, and it runs at intervals. Its authors write that changes for speed "introduced race conditions" and warn: "Tread carefully." | Pacing worked. Reducing the candidates paid off there, and it cost correctness for a while. |
| **Go** and other concurrent collectors | The program tells the collector about changes while it marks, with a [write barrier](https://go.dev/blog/ismmkeynote). | A report is such a barrier. It is needed only at the start of a call and not at every write, because only the owner of a turn can write. |
| **Python** without the global lock | [Pauses all threads](https://github.com/python/cpython/blob/main/InternalDocs/garbage_collector.md) and "always scans all container objects" | A complete scan is acceptable to a large project. The pause is its price. |
| **Nim** | [ORC](https://github.com/nim-lang/Nim/blob/devel/lib/system/orc.nim) keeps suspects for each thread. If a search frees less than half of what it touched, the next one waits longer. | A list needs pacing as well |
| **Swift** | Counts only. Circles leak unless a reference is `weak`. *(From memory.)* The word of an object has [30 bits for the strong count](https://github.com/swiftlang/swift/blob/main/stdlib/public/SwiftShims/swift/shims/RefCount.h) and moves to a side table if needed. | A smaller count is workable |
| **Erlang**, **Akka** and **Pekko** | An actor lives until it ends or is stopped. [Pekko](https://pekko.apache.org/docs/pekko/current/typed/actor-lifecycle.html): actors "do not stop automatically when no longer referenced". For Erlang and Akka this is from memory. | No search is needed if the program does the work. Finch chose otherwise. |

## Verification

### What a model showed

The checker tries **every** execution of a few small threads, including the stale values that
arm64 may return for relaxed reads. It covers relaxed, acquire and release operations. It is
kept outside the repository for now. Twenty correct models passed:

- the gate of today and the gate in two parts, each with one task and with two,
- versions with two objects and up to five moves, with three objects, with two tasks, with a
  reference handed to another task, with a `weak` load and with an actor call that empties a
  field,
- suspects with a mark in the word of the count,
- reading in chunks, while a task calls the actor, changes its field, leaves and drops the actor,
- the comparison with announcement and reports: one task that moves three times, two tasks that
  move once and twice, and a `weak` load.

In each of them, except the one for reading, the search also freed the group in some
executions. A model that never frees anything would prove nothing. Twenty-four models that we
broke on purpose all failed. Twelve belong to the gate, versions and suspects:

| Broken on purpose | What happens |
| --- | --- |
| Only one of two parts closed | An object is freed in use |
| Parts closed one after the other, never all at once | An object is freed in use |
| A part closed without `Acquire`, or left without `Release` | An object is freed in use |
| Counts read once without a gate, no version, a first read or a release that is relaxed | An object is freed in use |
| Weak state not locked, or looked up before the first read | An object is freed in use |
| Actor calls admitted after the fields were read | An object is freed in use |
| The mark for suspects outside the word of the count | A dead group is on no list |

The other twelve belong to step 2. Each of them uses an object after it was freed, or frees it
while another task still uses it:

| Reading | Comparing |
| --- | --- |
| A call does not report | A part gets the bit while a task is still inside |
| A dying actor does not report | A task does not report its reference |
| The search looks for reports only once | The search ignores the reports |
| It sets aside the called actor, but not what it leads to | Counts are read before the announcement |
| It reads an actor that has a turn | Counts are not compared, or are read without `Acquire` |
| | A `weak` load does not ask whether the target is dead |

Reading without `Acquire` was our own mistake. The first version of the design did it, and the
checker refused it.

**What it does not show.** It checks the design and not the code of the runtime. It knows two
parts and not more, and groups of two and three objects. It does not cover deciding again after
a report, slices, arrays that are read in parts, or marks on mutexes. We argued these above. It
leaves out sequential consistency and one effect of arm64, a relaxed read that sees a write
which depends on it. The checker itself is new and has no proof. We first used loom 0.7.3. It
did not try all orders when a loop with compare and swap was involved: in a tiny program it
found one of three possible results. Do not use its silence as evidence here.

### What step 1 needs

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

### What step 2 needs

- **Kani.** The harnesses for pins and a closed gate are written again for marks and reports:
  `proof_actor_search_group`, `proof_actor_search_pair`, `proof_mutex_note` and
  `proof_search_roots`. New ones: a call, a death and a
  lock each clear the mark and report. A reported object and all it leads to are set aside. A
  chunk of an array covers each element once. A `weak` load of a dead target gives `nil`.
- **The graph test** in `arc/actors/graph.rs` compares all graphs of three objects with plain
  reachability. Add a report after every possible step of the search. The answer must never
  contain an object that is reachable, and without reports it must contain every dead one.
- **Mutations.** Each broken version in the table above, in the real source.
- **Miri**, with many seeds: calls, deaths, locks and weak loads against a search that reads one
  object for each chunk.
- **Stress.** The programs of step 1 with a graph that changes all the time, on arm64 and x64
  under the sanitizers, for hours.

## Mutexes as further roots

Ryan asked for this repair on 22 December 2026. A class that refers to itself through a mutex was
never freed. 20,000 such rings left 80,000 blocks and 9 MB at the end of a program. An older
collector for them, on `wip/mutex-leak-fix`, came before the search described here and marked the
counts of all suspects. We did not take it over. The search above already reads through a free
mutex, and a lock already reports. Only the start was missing: it began at actors alone.

**One table for both.** Nothing else that tasks share can change after it was built, so every
cycle of shared objects passes through a mutex or an actor. `arc/actors/roots.rs` lists those
whose type can be part of a cycle. Actors were in the table of weak references before, which
made each first call allocate a block.

These rules make it safe:

1. What is in the table is in memory. The last release takes the entry out before it changes or
   frees anything.
2. A root that the search has listed has a note. Its death is reported before a field changes.
3. The value of a mutex is read only if it is free, nobody waits for it, and it has the note.
   The next owner takes the note and reports before it uses the value.
4. A mutex enters after all that it leads to was published. So each reference that is taken later
   passes the gate.
5. A task that has a reference when the search decides either had it when the count was read, or
   has reported it.
6. What is reported is alive, with all that the search has *read* it to lead to. The fields of
   today would be wrong. A task can take `x` out of a mutex and even free the mutex, and no count
   changes. `proof_search_moved` checks this, and the mutation `root-present-fields` breaks it.
7. A dead group leaves the table before its teardown.

**No line for all tasks.** The table has 64 parts. The number of a mutex decides about its part.
A thread takes 1,024 numbers at a time, so a server that makes a mutex for each request stays in
one part. A part tells the others about its size only after a net change of 64.

**A limit.** A hundredth of the time is too little for a program that makes dead groups all the
time. Above a limit, the task that adds roots pays with steps of the search. The limit is what the
last search left alive, plus as many again, plus more if they lead to many objects, and at least
2,048 more. The paying task yields after each slice. It stops when it is cancelled and when its
deadline has passed. When another task waits for a mutex or an actor that it has, it pays later.

*How much does it pay?* The last search took so many steps for so many roots. For each 64 new
roots, a task pays twice their part of that, so a search ends when the roots are half as many
again at most. The payments of all tasks stand in a row (`arc/actors/pace.rs`). Each is paid when
the steps of all payments up to it are done, whoever does them. A payment in time does not work.
On a busy host the searching thread is often paused while the others pay, and memory grew without
end.

*How does it know that?* It does not count its mutexes, because that would cost something on every
lock. It writes its number to one word. Then it looks through the tasks that wait. A task that
begins to wait has entered itself there first, and then looks at the word. The locks of that table
order both, so one of them sees the other. Only a task that waits, and one that pays, do this.

With twice the limit or more, it pays although somebody waits. Otherwise a task that is nearly
always inside a lock would never pay.

*What counts for the limit?* A root counts until it is freed, not only until the search has found
it. The program would otherwise run at full speed while a large group is freed, and make a larger
one meanwhile. What dies with a group does not count as alive, also if the search leaves it to
its last claim because it has a `Drop`. A program that makes such garbage would otherwise raise
its own limit.

Eight tasks that make 1,600,000 rings inside a lock, while others wait for that lock, showed all
three. With a runtime without optimization there were 1,000,000 dead at once before, and at most
8,200 now. With the ordinary runtime there are at most 14,400.

*Lent objects.* A function can use an object that its caller lends, without a claim of its own.
The caller, or one above it, has a claim on the first object of the path that leads there, and
the fields of that path do not change before the call returns. No edge of the group explains that
claim, so the search keeps that object and all that it leads to.

**What stays out.** A stream that refers back to its owner is not freed, as before.

## Plan

Step 1 and step 2 are one piece of work in separate commits. Step 1 can land without step 2.

| Step | Work | Go on if |
| --- | --- | --- |
| 1a | *Done.* Add two workloads to `stress/parallel_scaling.finch`: each task uses its own shared object with a `String`, and its own shared closure. | Both fail the limit of 4 between one task and eight. Otherwise find out why first. |
| 1b | *Done.* Divide the counter in `arc/actors.rs`. `header.rs` and `weak.rs` keep calling `retain_guard()`. Add the proofs and mutations for step 1. | Both workloads stay under 4. One task is at most 2% slower. All checks pass. Then land it and close the bug. |
| 1c | Repeat the Wisp test with 1, 8 and 16 tasks | This decides about the next steps in [the RFC on shared objects](0027-shared-object-calls.md#plan), not about step 2 |
| 2a | *Done.* `stress/actor_pauses.finch --times` prints the times. A test in `arc/actors/tests.rs` calls an actor in the middle of a search. Add a test that measures the longest call during a search, with 100,000 and 1,000,000 objects elsewhere and in the called actor. Merge `wip/faster-locks-and-deadlock-check` first. | It fails today |
| 2b | *Built, the limit is not measured yet.* The announcement, reports of references, and retirement with open parts. Actor calls still stopped as before. | With a million dead objects, no task waits longer than 0.1 ms to take a reference |
| 2c | *Built, the limits are not measured yet.* Marks and the desk for actors, mutexes and dying actors. Reading in chunks, also inside arrays and tables. No pins. | The limits below |
| 2d | *Built.* Slices of 1 ms that go on at later safe points. A task frees a large dead group, also in slices. | With one worker, other tasks wait at most 5 ms for a search |
| 2f | *Built.* [Mutexes as further roots](#mutexes-as-further-roots), and the limit for programs that make dead groups all the time | Each shape of a group is freed. No new work on lock, unlock, retain or release. |
| 2e | The complete checks for step 2, on all three platforms | All pass, and every mutation fails where it should |

**Result of step 1.** Eight tasks, each with an object or a closure of its own, compared with one
task. 1 would be perfect, and 4 is the limit. Two runs on Linux arm64 with 10 cores, while a test
suite was finishing:

| Workload | Before | After |
| --- | --- | --- |
| Shared object with a `String` | 73 and 84 times as long | 2.3 and 2.2 |
| Shared closure | 125 and 124 | 1.4 and 1.4 |

One task took as long as before. The Wisp test of step 1c is still to come.

**Limits for step 2**, on a computer that is not overloaded:

| | Limit |
| --- | --- |
| Call to an unrelated actor, with 100,000 and with 1,000,000 objects elsewhere | Under 1 ms, and not above twice the longest call without a search |
| Call to the actor that is being read | Under 1 ms |
| A call without a search, and a retain and release | At most 2% slower than after step 1 |
| Processor time of one search over a million objects | At most 1.5 times today's |
| A dead group without other load | Freed as soon as today in a small program |

**Not planned.** If a profile still shows the gate after step 1: a single atomic addition in
`rt_rc_inc`, then the filter by type, each only for at least 5% more requests in Wisp with 8
tasks.

**Size.** Step 1 is one source file and three proofs. Step 2 is an estimate: about ten source
files, mostly in `arc/`, with small changes in `sync/actor.rs`, its registry, the mutex and the
array and table visitors. Perhaps 1,000 lines, and as many again for tests. Six proofs to write
again, about six new ones and a dozen mutations.

## Unresolved questions

Decided on 23 December 2026:

- Divide the counter, as [described above](#the-proposal-divide-the-counter).
- A dead group in a very large program may stay for up to twice as long in exchange for short
  pauses. With a million objects that is 29 seconds and not 15.

- The search checks what it checks today: everything that idle actors can reach, at intervals
  (question 34). Suspects would cost something on every release and would not shorten the pauses.
- The small checker for memory order joins the repository with step 1b and runs with the other
  checks (35). It takes half a minute, or three seconds without its largest case.

No question is open.

## What was checked

Everything ran on 23 December 2026 on an M5 Max with 18 cores, macOS 27, with a load between 2
and 4.

**Run**

- The checker, with the results above.
- The copies of the loops. They are not the runtime: there is no scheduler, no destructor and
  no other work. The real gain has to come from step 1b.
- Copies of both searches, with calls from another thread. Their objects are simpler than those
  of the runtime, which takes about five times as long for each. So a chunk takes longer there
  too.
- Copies of the comparison and the retirement, one thread, one run.
- The two Finch programs, for freed actors and for pauses, with the compiler installed on 22
  December. That one does not have the limit of `e9a8a04f`, so its searches are more frequent.
  The length of a pause does not depend on the limit. Freeing actors was run once and pauses
  twice.

**Read, not run**

- The collector, the headers, weak references, actor turns and the existing proofs, and the
  owner tables and the mutex on `wip/faster-locks-and-deadlock-check`.
- The sources linked above.

**Taken from elsewhere**

- 148 ms for a million objects, from the message of `e9a8a04f`.

**Guessed**

- That x64 and Linux show the same gain. The bug itself was measured on Linux arm64.
- The size of step 2, and that a chunk of 64 objects stays far below 1 ms in the runtime.
- That 200 tries is a good number, and that two parts for each core are enough for the extra
  threads of a real program.
- That a program with much data and constant load could free actors late because its rare
  searches give up. We did not see it.
