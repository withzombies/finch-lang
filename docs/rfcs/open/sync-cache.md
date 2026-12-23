# RFC — A cache that loads each value once

**Status** — Accepted on 23 December 2026 and built on `wip/sync-cache`. It is not on `main` yet. It
follows the repair of `getOrInsert` on `wip/callbacks-under-locks`, which contains the flights that
the cache uses. No question is open. *Today* describes the compiler and library at `86aa7140`
(December 2026). Examples marked `ignore` need the new library. [What was
checked](#what-was-checked) separates what we ran, read and guess. No speed was measured yet.

## Summary

Keeping an answer for five minutes is easy to write and hard to write correctly. The obvious code
lets a hundred callers do the same work, and never forgets. This RFC proposes `sync.Cache`:

```finch,ignore
let weather = sync.Cache<String, Weather, WeatherError>.new(
    atMost: 10_000, lasting: time.Duration.minutes(5))

let today = weather.get(city) { fetchWeather(city) }?
```

It holds at most 10,000 values, each for at most five minutes. However many tasks ask for one city,
one of them loads it and the others wait. Loading one city never holds up another.

We recommend it for the standard library. The first step is a separate repair:
`ConcurrentMap.getOrInsert` holds up unrelated keys and can stop the program, depending on the hash
of a key.

The idea and the name come from the web framework Wisps. This RFC keeps its API and changes how it
works inside, because its prototype keeps a record of every cancelled load forever.

## Motivation

### The obvious code loads a hundred times

```finch
import sync
import tasks

func main() {
    let map = sync.ConcurrentMap<String, Int>.new()
    let loads = Atomic(0)
    withScope { scope in
        for _ in 0..<100 {
            scope.spawn {
                if map.get("oslo").isNone {
                    _ = loads.add(1)
                    tasks.sleep(milliseconds: 20)   // a slow service
                    _ = map.set("oslo", 12)
                }
            }
        }
    }
    print(f"{loads.read()} loads for one key")
}
```

It prints `100 loads for one key`. It should print 1. This happens whenever a popular value ends,
which is when the server is busiest. The map also never forgets. If visitors choose the keys, it
grows until memory is full.

### The function that looks right holds up others

`getOrInsert` calls its closure once. But a `ConcurrentMap` is divided into 32 parts, called
shards, each with a lock, and `getOrInsert` keeps the lock while the closure runs. We stored 1,000
other keys and loaded one slow key. 22 of the others could not be read until the load ended. Wisps
loaded 20 different keys of 20 ms each and waited 63 ms instead of 20.

It can be worse. This program needs one key to compute another:

```finch
import sync

func main() {
    let map = sync.ConcurrentMap<String, Int>.new()
    let sum = map.getOrInsert("total", default: { 1 + map.getOrInsert("part2", default: { 1 }) })
    print(sum)
}
```

With `"part0"` it prints `2`. With `"part2"` it stops:

```text
finch runtime trap: this task already holds the mutex it is locking at stdlib/sync/concurrent.finch:178:9
```

We tried 64 names, and one of them stopped the program. That key shares a shard with `"total"`. The
guide warns about it, but a test with other keys does not find it. Two tasks that nest two keys in
opposite order can also wait for each other forever.

### Everybody writes it again

Wisps has a map that forgets in three places, and a fourth cache in an application. Its request
lists them. We looked for what such code gets wrong and found an example in the request's own
prototype. It records each load that is running and removes the record when the load ends. A
cancelled load never gets there. After 1,000 loads that ran into a timeout, a cache for 8 values
still had 999 records. With keys from visitors, that is memory that never comes back.

## Guide-level explanation

### Load, change, forget

```finch,ignore
import sync
import time

typealias Birds = sync.Cache<Int, Bird, SqlError>

func bird(_ birds: Birds, _ id: Int) -> Result<Bird, SqlError> {
    birds.get(id) { loadBird(id) }
}

func rename(_ birds: Birds, _ id: Int, _ name: String) -> Result<Void, SqlError> {
    saveName(id, name)?
    birds.forget(id)
    return .ok(())
}

func main() {
    let birds = Birds.new(atMost: 1_000, lasting: time.Duration.minutes(1))
    // Give `birds` to every handler.
}
```

- The first caller runs its closure, on its own task. The closure can use everything around it, also
  what cannot be sent to another task.
- Whoever asks meanwhile waits and gets the same answer.
- An error goes to everyone who is waiting and is not kept. The next caller tries again.
- Call `forget` after the change is saved. Before that, another task could load the old row again.

A module cannot hold a cache itself, as it cannot hold a mutex. Create it in `main` and pass it on.

### Four things to know

**The key must contain everything that the answer depends on.** If two people see different
documents, the person is part of the key. Otherwise one of them sees what was meant for the other.
Any `Hashable` struct can be a key:

```finch
struct Seen: Hashable, Equatable { let person: Int; let document: String }
```

**Do not load inside a transaction that has changed something.** The closure would see your
unsaved rows, and the cache would show them to everyone, even after a rollback.

**Each server has its own cache.** `forget` reaches one of them. The others keep the old value until
its time is over, so choose a time that you can live with.

**A cache is for work that takes long.** A call to another service or a sum over many rows is worth
keeping. A row that is read by its key usually is not.

### A load must not ask for its own key

```finch,ignore
totals.get("all") { totals.get("all") { .ok(1) } }
```

The inner call would wait for the outer one, which waits for the inner one. The program stops and
names the line, as it does for a mutex that is locked twice:

```text
finch runtime trap: this closure needs the key that it is working on at report.finch:4:21
```

Asking for a *different* key is fine.

### An old value while a new one loads

```finch,ignore
sync.Cache<String, Weather, WeatherError>.new(
    atMost: 1_000, lasting: time.Duration.minutes(5), staleFor: time.Duration.minutes(1))
```

For one minute after a value ends, the first caller loads a new one and everybody else gets the old
one at once. Nobody else waits for the slow service.

### Tests that need no waiting

```finch,ignore
class Hand { let at: Atomic<Int> = Atomic(0) }

@Test
func weatherEndsAfterFiveMinutes() {
    let hand = Hand()
    let cache = sync.Cache<String, Int, Never>.new(
        atMost: 10, lasting: time.Duration.minutes(5),
        clock: { time.Duration.milliseconds(hand.at.read()) })
    _ = cache.get("oslo") { .ok(1) }
    _ = hand.at.add(300_000)
    #expect(cache.get("oslo") { .ok(2) } == .ok(2))
}
```

## Reference-level explanation

### The API

```finch,ignore
pub class Cache<K: Hashable & Send, V: Send, E: Send> { … }

impl<K: Hashable & Send, V: Send, E: Send> Cache<K, V, E> {
    pub static func new(atMost: Int) -> Cache<K, V, E>
    pub static func new(atMost: Int, lasting: time.Duration) -> Cache<K, V, E>
    // The second one, followed by `staleFor: time.Duration`,
    // by `clock: (() -> time.Duration) & Send`, or by both in this order.

    pub func get(_ key: K, _ load: () -> Result<V, E>) -> Result<V, E>
    pub func forget(_ key: K)
    pub func forgetAll()
    pub func count() -> Int
}
```

- `atMost` has no default. It must be at least 2, or the call stops the program.
- `staleFor` is zero and `clock` is `time.elapsed` if they are left out. Finch allows only
  constants as default arguments, so these are five functions with different labels.
- Without `lasting`, a value never ends by time. `forget` and a full cache still remove it. Then
  `staleFor` and `clock` would do nothing, and such a call does not compile.
- Zero for `lasting` means that nothing is kept, but callers at the same moment still share one
  load. This follows [the RFC about timeouts](timeouts.md#4-units).
- `E` is part of the type because those who wait get the same error. For a load that cannot fail,
  use `Never`.
- `time.elapsed` is new. It returns the time since the program started, from a clock that never goes
  back. The library has this clock already, but not in public. `datetime.Clock` does not fit,
  because the time of day can be set back.
- All operations can wait, so none is allowed in `onExit` or `drop`.

There is no `set` and no `peek`. Two tasks that save and then `set` can do so in different orders,
and the cache would keep the older value. `forget` cannot go wrong that way. `peek` can be added
when somebody needs it.

### One table, one rule

Each entry in the table has a value, a load that is running, or both. A load is an object with a
mutex of its own, called a *flight* below. The loader holds that mutex while its closure runs, and
the others wait for it.

> **A loaded value is kept only if its flight is still in the table.**

Almost everything follows from this rule:

| Event | What happens |
| --- | --- |
| Load succeeds | The value replaces the flight. Those who wait get it. |
| Load fails | The entry is removed. Those who wait get the error. An old value that may still be shown stays, with its old end. |
| `forget` during a load | The entry is removed, with the flight. Those who already wait get the value, but it is not kept. Whoever asks after `forget` returned starts a new load. |
| `forgetAll` | The same for all keys |
| The loader is cancelled | Its mutex becomes free, and the next one who waits runs *its own* closure. If its flight was forgotten, it looks at the table again and joins the newer load. |
| The loader is cancelled and nobody waits | The entry stays as one of the `atMost`. The next caller loads. |
| A waiting task is cancelled | It leaves. The loader goes on. |
| The closure traps | The program ends, as with every trap |
| The table is full and drops the flight | Those who wait get the value, but it is not kept |

So "one load for each key" has two exceptions. After `forget`, an old and a new load can overlap,
and they must. And if more new keys arrive during one load than half of a [part of the
table](#how-values-leave) holds, the flight can be dropped, and a later caller starts a second load.
The alternative is a table without a bound.

**Cancellation costs time.** Someone who waits for a loader with a limit of 50 ms may have to start
again after 50 ms. With several such loaders in a row this adds up, but never beyond what each
loader was allowed. Finch cannot pass the work on, because the closure may use values that belong to
the cancelled task.

### No lock is held while loading

Two things can make a caller wait. Each table part is an actor, like a shard of `ConcurrentMap`. Its
turn covers a lookup or a change, and never a closure of the caller. The mutex of a flight is held
during the load, and only those who want this key wait for it. Looking for a value and joining its
flight is one turn.

Because the flight uses an ordinary mutex and not a semaphore, three things need no new code. A
cancelled task leaves the queue. A mutex that is granted to a cancelled task is passed on. And the
runtime notices a task that locks it twice. The last one answers a question in the request: today
the same key in its own load waits forever there, and with a mutex it stops the program.

The message names the line of the user. The runtime walks up the stack to the first call outside the
directory `stdlib/sync`, and the compiler records the lines that this needs. A callback of
`ConcurrentMap` that needs its own key gets the same message. The walk is new `unsafe` code.

Two loads can also wait for each other: *a* needs *b*, and *b* needs *a*. Today two mutexes in that
position hang without a word. We ran it. The branch `wip/faster-locks-and-deadlock-check` reports
such circles, and the cache then profits without a change.

Nothing here depends on an OS thread. The load runs on the caller's task.

### How values leave

The table is divided into parts, each with its own turn. The number of parts is the largest power
of two that leaves at least 64 places in each. A cache for 10,000 values has 128 parts.

Each part keeps two halves. New entries go into the *newer* half. When it is full, it becomes the
*older* one, and the previous older half is dropped. A value that is found in the older half moves to
the newer one. So a key in constant use stays, and a key that nobody asks for leaves after one or
two rounds.

- **The bound is strict.** Loads that are running count too. In exchange a full cache holds between
  half of `atMost` and all of it. The prototype held about 7,500 of 10,000.
- **No operation walks everything.** One drop releases at most 63 entries, whatever the size of the
  cache. It happens after the turn. Only `count` and `forgetAll` visit all parts.
- **A value that has ended stays in memory** until its key is asked for or its half is dropped. If it
  must go, call `forget`.
- Only the bound is promised, and that recently used keys are preferred. The method can change.

The number of parts must grow with the cache. With 32 parts, as in `ConcurrentMap`, the work for one
load grows with the size. [The next section](#what-one-operation-costs) shows this.

### Time

The time of a value starts when its load *starts*. The request proposed the end. But the data was
read at some moment in between, so only the start allows a simple promise: **`get` never returns data
that was read longer ago than `lasting`**, plus `staleFor` if you asked for it. The one exception is
a caller who waited for the load itself. A load
that takes `lasting` plus `staleFor` or longer is shared and not kept. One that takes longer than
`lasting` alone is kept as a value that has already ended. The next caller loads anew, and the others
get the old value meanwhile. Without this rule a slow service would never have a value in the cache,
although `staleFor` is meant for it.

`staleFor` adds a second period. If a value has ended but is still within it:

1. If nobody loads, the caller loads. If that fails, this caller gets the error, and the old value
   stays for the others until the period is over. A failure is never hidden.
2. If somebody loads, the caller gets the old value at once.
3. If the loader was cancelled, nobody loads. Then rule 1 applies to the next caller.

A forgotten value is never shown as an old one.

### `getOrInsert` without holding the shard

`ConcurrentMap.getOrInsert` can use the same flights. Its promise stays: `make` runs once, however
many ask. The shard is locked to look, and again to store. If somebody stored a value for the key in
between, that one is returned, as with `insertIfAbsent`.

In the prototype, 100 callers led to one call of `make`. With *all* keys in one shard, none of 1,000
other keys had to wait. The nested program above printed `2`. A cancelled `make` was followed by the
next caller's.

This is a repair of its own and should come first. It helps every user of the map, breaks no
documented promise and contains the code that the cache needs. `upsert` keeps its lock, because
`update` has to see the value that it replaces. The guide should say so more clearly.

### What one operation costs

**A hit** takes one turn of its part and copies the reference. It meets other tasks at the same
places as `ConcurrentMap.get`. Wisps measured that on an Apple M5 Max, before
[the divided counter](unreachable-actors.md), in one run:

| Tasks at once | 1 | 2 | 4 | 8 |
| --- | --- | --- | --- | --- |
| `ConcurrentMap.get`, existing keys, ns | 140 | 1,180 | 2,960 | 7,780 |

These are *their* numbers. We have not repeated them, because our servers were busy. Reading the
compiler's output for one `get` shows where tasks still meet after the divided counter:

| Place | Each call | Who meets there |
| --- | --- | --- |
| The reference count of the *array of shards* | 3 increases, 3 decreases | **All tasks, whatever their key** |
| The shard, its mutex and its dictionary | 1 increase and 1 decrease each | Tasks with a key in the same shard |
| The short lock inside the mutex | Taken twice | The same |
| The mutex itself, if it is taken | The task goes to sleep and is woken | The same |

The first row is the reason why more shards cannot help. All tasks change one number six times for
each read. This is what [step 3 of passing shared objects](shared-object-calls.md#step-3-borrow-what-the-function-does-not-keep)
would remove: `get` and its helper only look at the array. The last row is what `Let a running task
take a mutex before a woken one` on `wip/faster-locks-and-deadlock-check` improves. We *expect* these
two to be the main causes. A measurement has to confirm it.

The cache inherits both and gets both repairs without a change. It needs neither before it is useful.
It replaces work that takes milliseconds.

**A load** changes a dictionary under a lock, and this has a cost that we did not expect. When a
mutex is released, the runtime prepares its value for other tasks. For a dictionary with strings or
objects, that visits *every* entry. We counted machine instructions, which do not depend on how busy
the computer is:

| Entries | One insertion into a `Mutex<[Int: String]>` |
| --- | --- |
| 1,000 | 771,000 |
| 4,000 | 3,053,000 |
| 16,000 | 12,141,000 |

`Publish only what an edit under a lock adds` on `wip/fast-mutex-collections` is meant to repair
this. The cache does not have to wait for it, because its parts stay small:

| Instructions for one load, values are strings | `atMost` 100 | 10,000 | 100,000 |
| --- | --- | --- | --- |
| Parts of at least 64 places | 124,000 | 108,000 | 116,000 |
| At most 32 parts | the same | not run | **1,190,000** |

### On all cores

- **Parallel use.** A `Cache` is `Send`. All tasks share one. Different keys load at the same time.
- **Tasks can move.** No thread is remembered.
- **Memory** is bounded by `atMost` entries, and by the callers that wait. The *size* of a value is
  not bounded, see [question 48](#unresolved-questions).
- **One worker or many:** the same rules. No rule depends on two tasks running at once.
- **A small cache has one part.** Below 128 places, all hits share one lock.

## Drawbacks

- The standard library gets one more type, and its promises are hard to change later.
- The three types must be written out. `E` appears nowhere else in the call that creates the cache.
- People will cache rows that change, and wonder about old values.
- Many new keys at once, such as a crawler, push out good values. Better methods exist, and the
  promise leaves room for them.
- Those who wait are woken one after another, because each takes the mutex of the flight. For
  thousands of waiting tasks a broadcast would be faster.
- A cache does not bound the number of *different* loads. A `Semaphore` in the closure does.

## Rationale and alternatives

### Standard library or package?

**Recommendation: the standard library.** The request argued that a cache needs private parts of
`sync`. That is not so. Our prototype uses only public operations, and a package would work. These
reasons are left, and they are enough:

- `getOrInsert` needs the same flights. The library has to contain and test this code anyway.
- What happens on cancellation, errors and `forget` is not a matter of taste. Even a careful
  prototype got one of them wrong.
- The library offers `getOrInsert`, which invites this use and is wrong for it. The better tool
  should be next to it.

Against it speaks that Go keeps [`singleflight`](https://pkg.go.dev/golang.org/x/sync/singleflight)
outside, and that Rust and Java leave caches to libraries. Their caches have many settings. This
one has four, and we should turn down most requests for a fifth.

### Other designs

| Idea | Why not |
| --- | --- |
| **Do nothing** | Everybody writes the first program of this RFC. `getOrInsert` still needs its repair. |
| **Only share the loads**, as `singleflight` does | Bound and time are left to each user, and `forget` during a load needs both halves to know each other |
| **Give the closure when the cache is created** | The compiler could infer all three types. But the closure would have to be `Send` and could not use the caller's connection or request. |
| **Run the load on a task of its own**, so that a cancelled caller does not stop it | Every task in Finch has a scope that waits for it. The closure would have to be `Send`. |
| **Do not give the error to those who wait** | They would call the broken service one after another, each waiting for its full time limit |
| **`getOrInsert` runs `make` without a lock, maybe several times** | Simple, and Kotlin does it. But the guide promises one call, and people rely on it to share work. |
| **Drop the value that was unused for the longest time** | Each hit would have to change a list under the lock |
| **Limit the bytes and not the number** | Finch does not know the size of a value, so the caller has to give a function. It can be added without breaking anything. |
| **Keep errors for a short time** | A mistake of a moment then lasts. Whoever wants it can make the `Result` the value. |
| **Spread the end of values at random** | It helps when many values were loaded at once. But the same program would behave differently each time. |

## Prior art

The same task in three libraries. In each, one caller loads:

```go
v, err, _ := group.Do(city, func() (any, error) { return fetchWeather(ctx, city) })
```

```rust
let v = cache.try_get_with(city, fetch_weather(&city)).await?;
```

```csharp
var v = await cache.GetOrCreateAsync(city, async cancel => await FetchWeather(city, cancel));
```

| System | What it does | What it teaches |
| --- | --- | --- |
| **Go** `singleflight` | [`Do`](https://pkg.go.dev/golang.org/x/sync/singleflight) makes sure that "only one execution is in-flight for a given key". `Forget` lets later calls start again. The [source](https://github.com/golang/sync/blob/master/singleflight/singleflight.go) removes a finished call only if it is still the one in the map. | The same check as our one rule. `Do` has no parameter for cancellation. If the function uses the first caller's context, its cancellation becomes everyone's error. |
| **Go** `groupcache` | [One process loads for all](https://github.com/golang/groupcache), and there are "neither cache expiration times, nor explicit cache evictions". A key always means the same value. | The cleanest answer to old values. It fits files and pictures, and a cache without `lasting` serves them. |
| **Java** `ConcurrentHashMap` | [`computeIfAbsent`](https://docs.oracle.com/en/java/javase/21/docs/api/java.base/java/util/concurrent/ConcurrentHashMap.html) may block other updates, "so the computation should be short and simple". A recursive update can throw an exception. | The problem of `getOrInsert`, solved with a warning. Finch can do better. |
| **Java** Caffeine | [Refresh](https://github.com/ben-manes/caffeine/wiki/Refresh) returns the old value while a new one loads, and only logs a failure. [Bounds](https://github.com/ben-manes/caffeine/wiki/Eviction) by number or weight. Tests pass a `Ticker`. | Two periods, and a clock as a parameter. We return the failure to the caller who loaded. |
| **Rust** moka | [`try_get_with`](https://docs.rs/moka/latest/moka/future/struct.Cache.html) shares a load among callers with the same error type. After a panic, another caller's future is used. | Without `E` in the type, sharing depends on something that the reader does not see. Another caller can take over. |
| **Rust** `quick_cache` | [The loader runs outside the lock](https://docs.rs/quick_cache/latest/quick_cache/sync/struct.Cache.html). After `remove`, its result can no longer be inserted. If a loader gives up, a waiting caller can take over. | The closest relative. It reached the same rules. |
| **Kotlin** | [`ConcurrentMap.getOrPut`](https://kotlinlang.org/api/core/kotlin-stdlib/kotlin.collections/get-or-put.html) may call the function "even if the key is already in the map" | The other way to avoid the lock. It repeats work. |
| **Python** `lru_cache` | [Safe for threads](https://docs.python.org/3/library/functools.html#functools.lru_cache), but the function can be "called more than once". `cached_property` lost its lock in 3.12, because the lock was shared by all instances and caused "unacceptably high lock contention". | **A regret.** One lock for many unrelated loads had to be removed. `getOrInsert` has the same fault. |
| **Python** `cachetools` | [`TTLCache`](https://cachetools.readthedocs.io/en/stable/) takes a `timer` function that "should never go backwards". Its classes are not safe for threads. Sharing loads needs an extra `condition`. | A clock can be a plain function. Safety must not be an option. |
| **.NET** `HybridCache` | [One caller loads](https://learn.microsoft.com/en-us/aspnet/core/performance/caching/hybrid). The load is cancelled when *all* callers have cancelled. It warns against keys from user input, which can flood the cache. | The better cancellation rule, if tasks may outlive their caller. Ours may not. A bound is a must. |
| **Rails** | [`race_condition_ttl`](https://guides.rubyonrails.org/caching_with_rails.html) briefly reuses a value that has ended while one process makes the new one | `staleFor`. It does not help the first time. |
| **Laravel** | [`Cache::remember`](https://laravel.com/docs/12.x/cache#retrieve-store) does not mention callers at the same moment, and has locks as a separate tool. `flexible` serves the old value and loads after the reply. | The short call should be the safe one. Finch has no place for work after the reply. |
| **Swift** | No cache in the standard library *(from memory)*. The known example is an actor that stores tasks. A [forum thread](https://forums.swift.org/t/updating-imagedownloader-actor-sample-to-support-cancellation/85126) asks how to add cancellation, and gets several different answers. | Everybody has to find the rules alone. That is the case for a library type. |

## Verification

The tests count and use the `clock` parameter, so that a busy machine does not change the result.

- 100 callers load once, with a value and with an error.
- Each row of [the table of events](#one-table-one-rule) and each rule for `staleFor` has a test.
- While one key loads, other keys of the same part can be read and loaded.
- 1,000 cancelled loads never pass the bound. Neither do random keys.
- A load that asks for its own key stops the program and names the line of the user, not of the library.
- Random operations of several tasks are compared with a simple model: no value is older than the
  last `forget` that returned before the question.
- The `getOrInsert` of two keys in one shard works. Today it stops the program.
- The instructions for one load with 100,000 places are at most 1.5 times those with 1,000.
- `scripts/test-scaling.py` gets reads of one map by eight tasks, reported and not enforced until
  shared objects are borrowed.

**Mutations.** We changed twelve rules of the finished library, one at a time. A test must fail for
each. Examples are keeping a value although its flight is gone, showing an old value although nobody
loads any more, and a full table that leaves a running load.

The walk to the line of the user has two Kani proofs and a mutation of its own. Three groups of
cases are adapted from Caffeine, moka and `quick_cache`.

**What would stop it:** a rule in the table that cannot be kept under random operations, or a hit
that is more than twice as slow as `ConcurrentMap.get` with one task.

## Plan

| Step | Work | Go on if |
| --- | --- | --- |
| 1 | `getOrInsert` with flights, and the clearer text about `upsert` | `get` and `set` are at most 5% slower with one task |
| 2 | `time.elapsed`, and `Cache` with `get`, `forget`, `forgetAll` and `count`. The guide chapter. | All tests above, except `staleFor` |
| 3 | `staleFor` | Its tests |

Wisps replaces none of its three maps with the cache. Two of them read a value, change it and write
it back in one step, and the third bounds bytes. The cache is for new code in applications.

Step 1 is useful if everything else is turned down. Measure before step 1, in a quiet moment: the
program of Wisps, before and after the divided counter.

## Unresolved questions

None. Ryan answered them on 23 December 2026, as recommended:

- **46.** The cache belongs in the standard library, with these four settings and no more.
- **47.** `getOrInsert` is repaired first, on its own.
- **48.** A bound by number is enough for now. Weights could follow.
- **49.** The time of a value starts when its load starts.
- **50.** If loading anew fails while an old value is still served, the caller that loaded gets the
  error. The others keep getting the old value until its period is over.
- **51.** The program stops if a load asks for its own key.
- **52.** A test may pass its own clock, with the new `time.elapsed`.

**Changed after the answers:** `lasting` was a `Duration?`. Finch does not wrap a value on its own,
so every usual call had to say `lasting: .some(time.Duration.minutes(5))`. Now `lasting` is a plain
`Duration`, and leaving it out replaces `nil`. The usual call is the short one.

## Future possibilities

- A weight for each value, such as its bytes, with `atMost` as the limit of the sum. Two halves work
  with weights as well.
- A better choice of what leaves, which protects good values from a crawler.
- A lock for many readers inside the runtime. `ConcurrentMap` and `Cache` would both use it.
- Counts of hits and loads, for metrics.
- A cache that several servers share needs encoding, a network and other promises. It should be a
  package of its own.

## What was checked

**Run with the finished library** on macOS arm64 and Linux arm64, in release and debug builds: the
73 tests of `stdlib/sync`. Those of the cache cover each row of the table of events, each rule for
`staleFor`, both borders of a slow load, a cache without `lasting`, and random operations against a
simple model. 16 tasks with random cancellations leave no flight in the table and take no place for
good. A trap in a load, a load that asks for its own key, one that does so through another key, and
`atMost: 1` each stop the program, and the message names the line of the user.

**Run on macOS arm64 only:** the examples in the guide, the API pages and the skill, the three
adapted groups of cases, the two Kani proofs of the walk to that line with its mutation, and Miri
for the trap table with both borrow models. **Run on Linux arm64 only:** the twelve mutations of the
cache. A test failed for eight of them. For the other four a test never ended, and we stopped it
after five minutes.

**Counted with the finished library.** Allocations and turns on Linux arm64, for `Int` keys and
values. Each number is the difference between two runs of different length, divided by the calls. A
turn that calls another method of the same part counts once. Two of the three allocations of a hit
come from the clock. A stored closure could lead back to the cache, so each release of the cache is
noted for the cycle collector. Without that field a hit has one allocation.

| One call | Allocations | Turns of the table part |
| --- | --- | --- |
| `get` that finds a value | 3 (`ConcurrentMap.get`: 1) | 1 |
| `get` that loads | 25 | 2 |
| `get` that waits for a load | 10 to 15, without its task | 1, and the mutex of the flight |

Machine instructions on macOS arm64, one run each, with the text of the key included:

| `atMost` | 100 | 1,000 | 10,000 | 100,000 |
| --- | --- | --- | --- | --- |
| A load that adds a key to a full cache | 61,000 | 60,000 | 60,000 | 60,000 |
| A hit | 12,700 | 12,800 | 11,900 | 12,700 |

So one load costs the same in a large cache.

**Run with the prototype**, before the library was built: both programs under *Motivation*, the 22 of
1,000 keys, the 64 names, the 999 records in the prototype of Wisps, and `getOrInsert` with flights.
The instruction counts under *What one operation costs* also come from it, at `8927bfe3`.

**Two loads that need each other's key** still wait forever. We ran it and stopped it after 10 s.

**Read:** the mutex and semaphore of the runtime, the compiler's output for one `get`, the commit
messages of the two branches, and the linked pages.

**Quoted from Wisps:** 63 ms for 20 keys, and all times of `ConcurrentMap.get`.

**Not measured, and needed:** the time of a hit, and whether `ConcurrentMap.get` and `Cache.get`
scale after the divided counter. The programs are ready. How much each of the two causes matters is a
guess until then. x64 was not tested. The whole `verify-unsafe.sh` was not run.

## References

- The request: `crates/wisp/rfcs/0004-cache.md` in `finch-wisps`
- [Passing shared objects without waiting for other cores](shared-object-calls.md)
- [Finding unreachable actors without slowing every task](unreachable-actors.md)
- [What a timeout promises](timeouts.md)
- [Working inside a map callback](../../../guide/src/stdlib/sync.md#working-inside-a-map-callback)
