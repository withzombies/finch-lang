# RFC — Passing shared objects without waiting for other cores

**Status** — Accepted and built. Step 2, [the divided counter](unreachable-actors.md), is on `main`.
Borrowing (step 3) brings 14.5% more requests in Wisp with 8 tasks, where 10% was required, and is on by
default. `FINCH_BORROW_ARGUMENTS=0` turns it off for one release. One program became slower alone, and not
together with
[cache lines of their own for captured objects](#one-program-became-slower-and-why-it-is-not-any-more).
[What was built](#what-was-built) has the rules as they are
now and the numbers. The rest of this text is the proposal. *Today* describes the source at `f7fac2d7` (December 2026), before the repair.
Measurements used the compiler installed on 22 December, which is a few commits older.
[What was checked](#what-was-checked) separates what we ran, what we read and what we guess.

## Summary

A Finch program that serves requests shares its routes, settings and pools between all
tasks. Today it does not get faster with more cores. In a test with the Wisp framework,
16 tasks answered as many requests per second as one task.

There are two causes, and they need different repairs:

1. **A gate that the whole program shares.** Each time a task takes another reference to a
   shared object with a `String`, an array or an object in it, Finch changes one counter
   that belongs to the entire process. Tasks meet there even when their objects have
   nothing to do with each other. This was most of the loss in the Wisp test. It has
   [its own report](../../global-retain-counter.md) with a program that shows it.
2. **The count of the object itself.** Each call adds one and subtracts one. Tasks that pass
   the *same* object meet there.

This RFC proposes three steps, each with a gate that decides whether to go on:

1. Measure shared objects in `scripts/test-scaling.py`, so that this cannot return.
2. Repair the gate. This changes only the runtime.
3. Then measure again. If the count still matters, let a call *borrow* an object that the
   called function does not keep. The compiler works this out. Values that can be changed
   in place, such as arrays, are still handed over.

Programs do not change. There is no new word in the language.

## Motivation

### A server that does not scale

We called a small Wisp application directly, without a network. It has six routes and two
layers of middleware. Every task sends requests to one application, as a server does:

| Tasks | Time for one request | All requests per second |
| --- | --- | --- |
| 1 | 14.0 to 14.1 µs | about 71,000 |
| 2 | 19.7 to 20.3 µs | about 100,000 |
| 4 | 39.9 to 41.4 µs | about 98,000 |
| 8 | 116 to 117 µs | about 69,000 |
| 16 | 228 to 229 µs | about 70,000 |

The Mac has 18 cores, 6 of them faster than the rest. We would not expect 16 times the
speed. We would expect more than none.

One request took about 1,040 references. About 290 were to shared objects, and 144 of
those went through the gate.

### What a reference costs

Finch frees an object when nothing refers to it, so each object has a count. While only
one task can reach the object, the count is an ordinary number. When the object is shared,
the count is changed with an atomic instruction.

Before a core can change a number, it needs the only valid copy of that piece of memory.
If eight cores change the same number, the copy travels between them, and seven wait.
Reading is different. All cores can read the same memory at the same time.

So the cost is not the counting. It is the *same number* being changed from many cores.

### Two numbers, not one

An earlier note measured a shared object and blamed its count. We repeated the test with
one more row: each task has its **own** object, which was shared once and is now used by
one task only. The table shows nanoseconds for one call of a small function:

| Argument | 1 task | 2 tasks | 4 tasks | 8 tasks |
| --- | --- | --- | --- | --- |
| A number | 15–16 | 16–19 | 16–21 | 17–19 |
| Own object that holds only numbers | 18–19 | 18–23 | 18–22 | 20–21 |
| Own object with a `String` | 19–22 | 60–83 | 599–649 | **1,300–1,368** |
| Same object, only numbers | 18–19 | 129–147 | 317–325 | **673–682** |
| Same object with a `String` | 19–22 | 213–219 | 541–576 | **1,435–1,451** |

The third row should look like the second. These tasks share nothing. The `String` makes
the difference, because it decides whether the runtime uses the gate:

```rust,ignore
// crates/finch-rt/src/arc/header.rs, in rt_rc_inc, for a shared object
let _retain = unsafe { hdr.desc() }
    .visit_strong                               // the object holds other references
    .map(|_| super::actors::retain_guard());    // change COLLECTOR.retains, twice
```

`COLLECTOR.retains` is one number for the process. The gate protects the search for
unreachable groups of actors, explained [below](#why-the-gate-exists). A program without
actors pays for it too.

### How much each cause matters

To separate the causes we changed a few machine instructions in copies of the test
programs. The first copy skips the gate. The second also stops changing the count of a
shared object after the first time. Its shared objects are never freed, so it is not a
solution. It shows roughly the **most** that any way of counting less could gain.

| Wisp, one application | As it is | Without the gate | Also without shared counts |
| --- | --- | --- | --- |
| 1 task, per request | 14.0–14.1 µs | 14.1–14.9 µs | 13.4–14.0 µs |
| 4 tasks | 39.9–41.4 µs | 22.8–24.2 µs | 18.9–20.0 µs |
| 8 tasks | 116–117 µs | **43.2–44.1 µs** | 35.6–36.7 µs |
| 16 tasks | 228–229 µs | **76.2–78.1 µs** | 70.9–72.2 µs |

With 8 tasks, the gate is about nine tenths of the loss that counting causes. Without it
the program answers 2.7 times as many requests. Everything else that this RFC discusses
adds at most another fifth.

Even the last column does not scale well. A profile shows those tasks waiting for a table
of mutexes that all share. `24d92803` changed how the runtime records a mutex's owner after
the installed compiler was built. We have not measured the result. Two consequences:

- The gain from the gate can be larger or smaller on `main` than here.
- When other waits disappear, the count of the object becomes a larger *share* of the rest.
  "At most a fifth" is true for this build only. Step 3 has to measure it again.

A request over a real network also spends time in the operating system. We did not measure
that, and it makes every gain here smaller in proportion.

### Which objects are hot

We read the standard library and the Wisp packages for objects that every request uses:

| Object | Holds | Used by |
| --- | --- | --- |
| `http.Router`, `wisp.Kernel` | Arrays of routes and middleware, closures | Every request, several times |
| A route's closure | Middleware, names, the application's handler | Every request to that route |
| `tasks.Scoped` | A default value | Every request in Wisp |
| `sqlite.SqlitePool`, `redis.RedisPool` | Path, permits, a list of connections | Every query |
| `log.Logger` | Sink, name, attributes | Every log line |
| Settings and loaded files in an application | Strings, arrays | Most requests |

All hold references, so all use the gate. Many are *structs*. Passing a struct takes a
reference for each object inside it, so passing one `Kernel` changes several counts.

Many hot calls go through a closure or a trait: `next.call(req)`, `handler(request)`,
`sink.write(...)`. One stored closure called by 8 tasks takes about 2,500 ns per call,
against 14 to 15 ns with one. Without the gate it still takes 1,200 to 1,350 ns. A solution
that covers only known functions misses these.

## Guide-level explanation

Nothing changes in the source. This program is correct today and stays as it is:

```finch
class Settings {
    let name: String
    let limit: Int
}

func allows(_ settings: Settings, _ size: Int) -> Bool { size <= settings.limit }

func main() {
    let settings = Settings(name: "birds", limit: 100)
    let allowed = Atomic(0)
    withScope { scope in
        for size in 0..<200 {
            scope.spawn { if allows(settings, size) { _ = allowed.add(1) } }
        }
    }
    precondition(allowed.read() == 101)
}
```

What a reader of the guide should know afterwards is short:

> Reading a shared object is cheap from any number of tasks, and so is passing it to a
> function. Storing it somewhere takes a reference. That is cheap too, unless many tasks
> store the *same* object at the same moment.

There are two kinds of calls underneath. A function that only looks **borrows**:

```finch,ignore
func allows(_ settings: Settings, _ size: Int) -> Bool { size <= settings.limit }
```

The caller has the object and will still have it when the call returns. Nobody needs to
count. A function that keeps or changes its argument **takes it over**:

```finch,ignore
func add(_ names: [String], _ name: String) -> [String] { names.appending(name) }

names = add(names, "Ada")     // changes the array in place, without a copy
```

The caller gives up its reference here, and `add` finds that it has the only one. This
already works today, and it has to keep working. If `add` only borrowed `names`, there
would be two owners and each call would copy the whole array. We measured that:

| 40,000 calls of `add` | Time |
| --- | --- |
| The array is handed over, as today | 0.4 to 0.7 ms |
| The caller keeps a reference too | 102 to 103 ms |

This is why the simple rule "the caller always keeps the object" is not the proposal.

## Reference-level explanation

### Why the gate exists

Actors can refer to each other in a circle. Their counts then never reach zero, so
Finch searches for such groups from time to time. The search compares each count with the
number of references that it found inside the group. If they agree, nobody outside can
reach the group.

While it compares, another task could take a reference to one member and let go of
another. Every single count would look right at the moment it is read, and the search
would free an object in use. The gate prevents that. A task passes through it to take a
reference, and the search closes it for the last comparison.

The search itself is rare, and `e9a8a04f` limits it to a hundredth of the time. The cost is
in the preparation for it, on every reference.

### Step 2: divide the gate

Replace the one counter with 64 parts. A task uses one of them, and the search closes all
before it compares. [The RFC on unreachable actors](unreachable-actors.md) has the design,
the alternatives, the measurements and the plan. It also explains why the gate comes before
any change to *which* actors a search checks.

### Step 3: borrow what the function does not keep

This is the larger change. It needs the measurement after step 2 first.

**Today.** Each argument is a reference that the called function owns and must release.
The pass [`arc_elaborate.rs`](../../../crates/finch-mir/src/passes/arc_elaborate.rs) hands
over the caller's reference if this is its last use, and otherwise adds `RcInc`. Two
exceptions exist: calls into Rust and most built-in functions borrow, and so does a
function that takes a mutex or an atomic. The last kind is listed in `borrowed_params`.

**The decision for each parameter.** Before ARC, one analysis over the whole program finds
the parameters that a function *keeps*. A parameter is kept if the function

- stores, returns or captures it, or hands it to a task, with its last use,
- gives it to a built-in that can change it in place, such as `appending`,
- gives it up with `move`, or
- passes it to a parameter that is kept.

All others are borrowed. Start with everything borrowed and repeat until nothing changes.
Recursive functions need no special case. The compiler already lowers a whole program
with concrete types into one module, so it sees every known function, in packages too.

A borrowed parameter that is stored on *some* path costs one `RcInc` there. The analysis
only decides who pays. It cannot make a program wrong.

**What the caller must guarantee.** The object stays alive until the call has returned, by
any of its three exits. One of these has to hold it:

| The argument is | Count it? |
| --- | --- |
| A local variable or a temporary value | No. The caller's frame owns it. |
| A borrowed parameter of the caller | No. The caller's caller holds it. |
| A `let` field, reached through `let` fields from one of these | No. It cannot be replaced. |
| A `var` field, or a captured variable that can change | **Yes.** The call could replace it. |
| An array element | Yes. Reading one already gives an owned value. |

The third row matters most here. A class can only be shared if all its fields are fixed. So
for ordinary objects shared by tasks, the third row always applies.

**Reading a field.** The same table applies to `let route = self.routes`. If the variable
is only read, it needs no reference of its own. In the code we counted, this is as common
as arguments. It also removes a reference for each `if let`:

```finch,ignore
if let left = node.left { total += sum(left) }
```

Today this adds three references: one for the field, one for the value in the optional
and one for the call. If `left` is a `let` field, none is needed. If it is a `var`, one is.

**Calls to unknown functions.** For a closure or a trait method the caller cannot see the
function, so the type of the parameter decides:

| Type of the argument | Rule | Reason |
| --- | --- | --- |
| Class, actor, closure, `any` value | Borrowed | Cannot be changed in place through its count |
| `String`, array, dictionary, set, and a struct, enum or tuple that holds one | Handed over, as today | The function may want to change it in place |

The second row protects `ranges.reduce(items, none) { all, x in all.appending(x) }`. It
takes 0.46 to 0.48 ms for 40,000 items because the closure receives the array for itself.
If closures always borrowed, it would copy the array for each item. The price is that a shared
struct with an array in it, given to a closure as an *argument*, is still counted.

A function whose own decision differs gets a second, small entry that adapts. The compiler
already makes such entries for actor methods.

A closure's captured values and the receiver behind an `any` value are borrowed for the
call. Today `lower/term.rs` takes a reference to the captures before each closure call,
and `descriptors/hooks.rs` takes one to a class behind a trait. They are outside the ARC
pass and have to change with it.

**What stays handed over:** everything that goes to another task, an actor's mailbox, a
`Service` or a callback from Rust. The receiver keeps it after the sender's frame may be
gone.

**The verifier.** `borrowed_params` means "raw storage" today, and
[`verify.rs`](../../../crates/finch-mir/src/verify.rs) refuses other types and any store.
Give each parameter a mode instead: *owned*, *borrowed* or *storage*. For *borrowed* the
verifier checks that the function never releases or moves it and that each store has its
own `RcInc`. At each call it checks that one of the holders in the table is alive on every
path. The interpreter checks the same while it runs.

### What can go wrong

*Real* means that this proposal needs a rule or a change for it.

| Danger | Real? | What decides it |
| --- | --- | --- |
| The function stores its argument | No | Storing copies the operand, and `elaborate_operand` adds `RcInc` for each copy |
| The caller's variable is assigned during the call, as in `x = f(x)` | No, handled | The result goes to a temporary first and the old value is released afterwards (`dest_replace`) |
| The same value is borrowed and handed over in one call | No, handled | `promote_last_use_copies` keeps the caller's reference in this case |
| The caller gives it up with `move` during the call | No | The caller is suspended in the call. For a child task the value is handed over. |
| A field is replaced during the call | **Yes** | The table above: count a `var` field. Another task cannot do this to a shared class, but the called function can to a private one. |
| The call waits, and the task moves to another worker | No | The caller's frame waits with it and keeps its reference |
| Cancellation or an error leaves the call | **Yes** | The caller has to release on all three exits. `call_edge_actions` does it for built-ins. |
| `Drop` runs at another time | **Yes** | Such an object is not lent. See [below](#when-drop-runs) |
| A buffer looks unique and is not | **Yes, one rule** | See [below](#changing-values-in-place) |
| Changes in place are lost | **Yes** | The *kept* analysis and the rule by type. Without them this is 250 times slower. |
| `weak` references | **Yes** | An upgrade is safe, but it still succeeds after a call that would have ended the object. So an object that a `weak` field watches is not lent either. |
| The cycle search of a task | No | It treats an object with more references than it found as alive. The caller's is such a reference. |
| The search for actors | **Yes, for step 2** | The caller's reference counts here too. The gate has to keep its meaning. |
| Actor methods | **Yes** | `emit_exit_cleanup` keeps the receiver until the next task is woken. If it is borrowed, the *caller* has to keep it that long. Leave it owned at first. |
| Stored closures and traits | **Yes** | The rule by type and the adapting entries. A wrong entry releases twice or never. |
| Packages compiled separately | Not today | Packages are lowered into one module. If that changes, the decision belongs in the metadata, next to the `move` obligations. |
| Rust functions | No | They borrow already. Callbacks from Rust stay as they are. |
| Tail calls | **Yes** | `tail_loop.rs` refuses a function with borrowed parameters. Keep a parameter owned if a self call in tail position changes it. Lean has the same rule. |
| Growing stacks | No | Frames do not move, and the argument is still a pointer. How struct arguments are copied needs a check. |

### When `Drop` runs

A named variable keeps its object until its scope ends. That stays. A temporary value is
different:

```finch,ignore
use(Ticket(n: 1))      // today: released at the end of `use`
print("after")         // released by now, today and with this proposal
```

With borrowing, the caller releases the ticket right after the call. We checked today's
order with a small program. The function's own variables are released first, then its
parameters from last to first. So the order that a program sees can stay the same, on two
conditions. The caller releases temporary arguments from last to first too, and nothing
runs between the return and the release.

**This was not enough.** A function can pass its argument on and then go on working. Today the
object ends in the second call. If it is lent, it ends when the first one returns, and a
program sees that. The guide promises when an object ends, so [the exact
rule](#the-exact-rule-for-drop) replaces the two conditions.

One thing would get worse. A function that hands a large temporary value on can free it early
today. A borrowed one lives until the outermost call returns:

```finch,ignore
func report(_ text: String) { send(summary(text)) }   // `text` stays until `report` returns
report(readAll(file)?)
```

This cannot leak, but it can raise the peak use of memory. If the function then waits, it does so for
each waiting task. [The rule for memory](#the-exact-rule-for-memory) prevents both.

### Changing values in place

A buffer may be changed in place if its count is one. With borrowing, a count of one no
longer means "I am the only one who can see it". The caller can see it too.

This is safe if every operation that may change a buffer *takes it over*. The borrowing
function then has to add a reference first, the count is two, and the buffer is copied.
That holds for the collection functions, whose built-ins are declared as `Owned`.

We found one built-in that borrows and still writes when the count is one:
`rt_mem_wipe_handle`, which overwrites a secret. `SecretBytes.wipe` calls it with a local
variable that it took out of a field, so it is safe now. If a helper passed on a borrowed
array, its caller's bytes would be erased. This built-in must take its argument over, and a
test should refuse any other built-in that checks for uniqueness and does not.

## Drawbacks

- Step 3 changes who releases an object, for every function. A mistake is a use after free,
  the worst kind of bug that Finch can have.
- The number of references depends on an analysis. A small edit can turn a borrowed
  parameter into a kept one, and a profile changes. The meaning does not.
- Two entries for some functions make programs larger. Fewer releases make them smaller.
  Swift saw the second effect win. We have not measured it.
- Temporary values can live longer.
- The divided gate makes the last step of the search slower, because it reads every part.
  A program that takes references all the time can delay the search, as today.
- Many tasks that *store* the same object still meet at its count.

## Rationale and alternatives

### Is step 2 enough?

Perhaps. It is small, it stays in the runtime, and it gave nine tenths of the gain in the
only realistic program that we measured. This is **the strongest argument against step 3**.
For step 3 speak the calls to one shared closure, 1,200 to 1,350 ns without the gate and 12
to 14 ns without counting, and that other waits are being removed. So the plan decides with
a measurement and not now.

### Other ways to count less

| Idea | For | Against | Verdict |
| --- | --- | --- | --- |
| **Borrow in every call**, the first idea | One rule, no analysis, also for closures | Helpers and closures that build a value copy it each time: 0.4 ms became 102 ms | No |
| **Borrow only for known functions** | No adapting entries | Misses closures and traits, where a server spends its calls | First half of step 3 |
| **Borrow receivers only** | Methods rarely keep `self` | `text.appending(x)` is a method too. The general analysis covers the good cases. | Part of step 3 |
| **Read `let` fields without counting** | As common as arguments. Safe by the type. | Needs the holder to be known | Part of step 3 |
| **Remove pairs in loops** | Works without a new convention | The release is inside the called function, so there is no pair in the caller to remove | Little is left after step 3 |
| **Borrow in `par let` and in tasks of a scope** | The parent does outlive the child | Saves one reference per *task*, not per call. Starting a task costs far more. The object must still become shared. | Not now |
| **Words in the source**, such as Swift's `borrowing` | Control and stable interfaces | Finch infers `move` obligations and sharing. This would be the only one to write. | No |

**Counting on the task.** Each task would keep a list of references that it has not yet
added to the objects. The object's count is then sometimes too low. A buffer would look
unique while a task still reads it, so arrays and strings could not use this. Objects would
be freed at a later check and not at a known point, which breaks the promise of `Drop`. The
list would also have to move with its task.

**Biased counts.** An object belongs to one thread, which counts without atomic
instructions. Others use a second counter. Finch has the main benefit already, since objects
that were never shared use ordinary numbers. For a shared object, seven of eight tasks would
still meet at the second counter. The owner would also have to be a task and not a
thread.

**Objects that live forever.** An object is marked and never counted again. This fits
settings exactly, and our second changed program shows the effect. But someone must mark
it, its `Drop` never runs, and every other object still needs an answer. If the
compiler guessed, a program that reloads its settings would leak. It can be added later for
values that are constant anyway, such as text in the source.

**A count in parts.** Every object would have a counter for each worker, and finding out that
the sum is zero is expensive. Linux does it for a few objects and requires a call that
announces the end. Fine for the gate, which never needs a sum. Too large for all objects.

**Tracing instead of counting.** Reading and passing objects costs nothing, and cycles are
no problem. But Finch promises that a file closes when its last reference goes away, and
arrays change in place because a count says that they may. Both depend on counts. This
would be another language.

**Doing nothing.** Programs can start one process for each core. That contradicts what
Finch promises about green threads.

### Another memory allocator

The system places small objects of different tasks on one cache line, so tasks that share nothing still
disturb each other. mimalloc gives each thread pages of its own. A study in December 2026 compared it with a rule in the
compiler that gives an object 128 bytes of its own if a new task captures it. Eight tasks against one on
Linux arm64, median and worst of 10 runs:

| | before | rule in the compiler | mimalloc |
| --- | --- | --- | --- |
| Objects | 8.3 (21) | 1.2 (1.4) | 1.1 (1.5) |
| Closures | 1.1 (2.5) | 1.4 (1.7) | 1.3 (1.6) |

mimalloc makes one task 20 to 35% faster where much is allocated. But a video call with 50 people needs 421 MB
instead of 245, and Miri and ASan cannot check a program that uses it. x64 was not measured.
Ryan decided on 24 December 2026 (question 58): no mimalloc. The runtime keeps the system's allocator, and the rule is built.

## Prior art

| Language | What it does | What we take |
| --- | --- | --- |
| **Swift** | Passed ownership in every call until 4.2, then changed ordinary parameters to borrowed. Initializers and setters still take over. Its team [reported in 2018](https://forums.swift.org/t/proposal-to-change-the-default-ownership-for-passing-parameters/10261) better benchmarks on average "although there are also some regressions" and code up to 5% smaller, from early data. | The change is possible late. It needs exceptions. |
| Swift, later | [SE-0377](https://github.com/swiftlang/swift-evolution/blob/main/proposals/0377-parameter-ownership-modifiers.md) added `borrowing` and `consuming`, because the convention of a public function is fixed and the optimizer does not change it for protocol methods | Finch compiles whole programs and can decide for each function. Unknown calls need a fixed rule. |
| Swift's compiler | [Ownership in SIL](https://github.com/swiftlang/swift/blob/main/docs/SIL/Ownership.md): a borrowed value has a scope inside the life of its owner, and the verifier checks it | The same check in the MIR verifier |
| **Lean 4** | [Infers borrowed parameters](https://arxiv.org/abs/1908.05647). One is never borrowed if the function could reuse its memory, because it "may be a shared value even when its reference counter is 1". Parameters stay owned where a tail call needs it. The authors report significant gains in two of their benchmarks. | The analysis, the rule about uniqueness and the one about tail calls |
| **Koka** | Every function owns its arguments and frees each as early as possible. The [Perceus paper](https://xnning.github.io/papers/perceus.pdf) says that borrowing would make some programs keep memory longer and could still be faster if "judiciously applied". Koka later added a [`^` for borrowed parameters](https://koka-lang.github.io/koka/doc/book.html). | The cost: temporary values live longer |
| **Objective-C** | [ARC](https://clang.llvm.org/docs/AutomaticReferenceCounting.html) retains an argument only for parameters marked `ns_consumed` | Borrowing is the usual choice |
| **C++** | The [Core Guidelines](https://isocpp.github.io/CppCoreGuidelines/CppCoreGuidelines#r37-do-not-pass-a-pointer-or-reference-obtained-from-an-aliased-smart-pointer) advise references over `shared_ptr` for parameters. R.37 warns: if a called function replaces the pointer that you borrowed from, you are left with nothing. | Our `var` field rule is R.37, checked by the compiler |
| **Rust** | [`Arc`](https://doc.rust-lang.org/std/sync/struct.Arc.html) counts when it is cloned. A function that only looks takes `&T`, and the borrow checker proves that the owner lives long enough. *(General knowledge. We opened only the page about `Arc`.)* | The same division, without the word |
| **Python** without the global lock | [PEP 703](https://peps.python.org/pep-0703/) uses biased counts for all objects, no counts for some constants, and delayed counts for functions and modules. The [current guide](https://docs.python.org/3/howto/free-threading-python.html) gives 1% to 8% as the cost for one thread, and adds counts per thread for classes and code. | Biased counts alone did not solve shared objects. Each further method covers a few chosen types and frees them later. |
| Biased counts in Swift, a research version | [Choi and others, 2018](http://iacoma.cs.uiuc.edu/iacoma-papers/pact18.pdf): 22.5% less time in client programs and 7.3% more throughput in servers | The gain is for objects that are *not* shared. Finch has it. |
| **Nim** | [ORC](https://nim-lang.org/docs/mm.html) does not count atomically and moves whole graphs between threads. `atomicArc` is an option. It also [avoids copies](https://nim-lang.org/docs/destructors.html) of values that come from a parameter and do not change. | Reading fields without counting |
| **Go, Java, OCaml** | Trace instead of counting. [Go](https://go.dev/doc/gc-guide) spends processor time and extra memory, [ZGC](https://openjdk.org/jeps/439) adds work to loads and stores, and [OCaml 5](https://ocaml.org/manual/5.3/parallelism.html) stops all domains to collect the young objects. | Shared reads are free, and there is no fixed time for `Drop` |
| **Linux** | [`percpu_ref`](https://github.com/torvalds/linux/blob/master/include/linux/percpu-refcount.h) counts per processor. It cannot notice zero until someone announces the end. | Parts are good for the gate, not for each object |

Swift, Lean and Koka reached the same place from different sides: *borrow what is only
read, hand over what is kept or changed*. None of them counts on a shared gate.

## What was built

An argument is lent if the called function does not keep it, as proposed. A method in a
trait table gets a small second entry if it decided otherwise. The verifier follows the holder of
each borrowed value along every path and refuses the program with `MIR017` if one is missing. The
interpreter runs the same checked code.

### The exact rule for memory

*A function owns a parameter if a call, an allocation or a loop can follow the place where the function
would end it.* An owned parameter ends where the function passes it on for the last time, or with the
variable that took it over. One path with such work is enough.

A lent value therefore stays only for a few instructions after that place, and never for a wait. The
rule knows nothing about sizes and makes no exception for small functions. The verifier searches forward from
each last use of a lent parameter and refuses the program if it finds work.

At a call through a closure or a trait the caller cannot know what follows. It lends only the captured
values and the receiver, which it holds for the whole call without borrowing too. It hands all arguments over.
The proposal lent objects there by their type. In Wisp that saved nothing more. This is decided for now, because
a value must not stay in memory for work that the caller cannot see. [One case](#unresolved-questions) stays open.

### The exact rule for `Drop`

The time and order of every `Drop` stay as they were. The last release of an object can be seen if

- it runs a `drop` method, or closes a native handle,
- a `weak` field watches a class of its type, or
- the value can hide such an object: a closure, an `any` value or a stream.

A struct, collection or class counts if it holds one of these. If a program contains no `drop` method and
no `weak` field at all, nothing can be seen and the rule does not apply.

A function owns a parameter of such a type if it passes it on or moves it anywhere before its end, even if
no work follows.

The rule has a price. In Wisp, borrowing removed 29% of all references before it, on an older
build, and removes 20% now. In a program that reaches any class with `drop`, a closure given as an
*argument* is still counted. A call of a stored closure is not.

A generator, [`test-drop-order.py`](../../../scripts/test-drop-order.py), found two faults that no written
test had: a parameter that moves into a variable, and one value given twice in a call. It
writes random programs that print which objects have ended after each step.

### Results

Wisp on Linux arm64 with 10 cores, 21 alternating rounds on 24 December 2026. Each number is the change of the
requests per second with its 95% interval. *Control* is the build without borrowing, measured a second time.
Two of the ten cores are slow, so the second half uses only the eight fast ones.

| | Control | With borrowing |
| --- | --- | --- |
| One application, 1 task | +2.2% (-0.8 to +5.3) | +10.1% (+7.2 to +13.0) |
| One application, 8 tasks | +1.8% (-0.9 to +4.6) | **+14.5%** (+11.9 to +17.2) |
| One application, 16 tasks | +1.1% (-6.6 to +9.5) | +24.4% (+16.2 to +33.1) |
| An application for each task, 8 tasks | +2.1% (-1.8 to +6.0) | +7.9% (+2.8 to +13.3) |
| One application, 1 task, fast cores | +1.1% (-0.9 to +3.2) | +5.8% (+1.9 to +9.9) |
| One application, 8 tasks, fast cores | +1.4% (-0.1 to +2.9) | **+15.3%** (+13.1 to +17.6) |

The first version, without the rule for memory, brought 16.4% with 8 tasks in an earlier round.

| 8 tasks against one, in `test-scaling.py`, fast cores | Off | On |
| --- | --- | --- |
| All pass one object | 89x | about 1.9x |
| All call one stored closure | 142x | about 1.1x |
| All call one trait object | 95x | about 1.0x |

### One program became slower, and why it is not any more

`actor_independent` has eight tasks that each call an actor of their own. On one core it is 1.0% faster (0.5 to
1.4). In parallel it takes about 30% longer. Two measurements gave 35% (27 to 43) and 30% (27 to 34). In the first,
the control was 9% slower too (5 to 13), so the second, which changes the order of the builds in each round, is the
better one. Borrowing at known functions only is not slower.

The environment of a closure is one word larger now, and we think that this moves the eight actors into shared cache
lines. A test supports it. We gave each actor that a task captures lines of its own. Without borrowing this alone
makes the program 5.1% faster (3.7 to 6.4), and with borrowing 6.2% (4.9 to 7.5). So the loss is gone, and the gain
comes from the lines, not from borrowing. The compiler now gives captured actors such lines, for 96 bytes each.

`sharedclosures` in `test-scaling.py` also became slower with 8 tasks. An allocator that keeps the tasks apart could
help both ([question 58](../questions.md)).

The same comparison with these cache lines in both builds, on the fast cores of the same machine, 200 to 400
alternating rounds. It is the change of the time, so less is better:

| | Control | With borrowing |
| --- | --- | --- |
| Wisp, one application, 1 task | +0.3% (-0.5 to +1.1) | -7.5% (-8.2 to -6.7) |
| Wisp, one application, 8 tasks | +0.2% (-0.3 to +0.6) | **-13.9%** (-14.2 to -13.6) |
| `sharedclosures`, 8 tasks | -1.8% (-4.2 to +0.7) | -36.3% (-38.0 to -34.6) |
| `actor_independent` | +0.5% (-1.2 to +2.2) | -1.1% (-2.9 to +0.8) |
| `stream_drain --wide`, one core | -0.1% (-0.7 to +0.5) | -3.5% (-3.9 to -3.1) |

So no loss is left in these programs. On all ten cores, eight tasks of `sharedclosures` are 20% faster (18 to 22) and
one task is 37% faster (34 to 41). There the ratio of the two rises from 2.2 to 2.9, below the limit of 4 in
`test-scaling.py`.

In the first comparison `stream_drain --wide` took 2.2% longer on one core (1.4 to 3.1), just over the
limit. No other workload of `bench-finch.py` was slower on one core. A presorted sort was 13% faster.

Counted on macOS arm64 with the rule for memory. These numbers do not depend on other work on the machine:

| | Off | Known functions only | On |
| --- | --- | --- | --- |
| References taken and released for one Wisp request | 1,876 | 1,540 | 1,508 |
| Instructions for one Wisp request | 293,000 | 281,000 (-3.9%) | 278,000 (-5.1%) |
| Machine code of 62 examples and stress programs, without the runtime | 7.83 MB | 7.42 MB (-5.2%) | 7.33 MB (-6.4%) |

No program became larger. In the 18 workloads of `scripts/bench-finch.py` that run a program, the
instructions with one task changed by -16.4% to +0.3%.

### Why a function that goes on working owns its parameter

The first version lent these parameters too. This program shows what that costs:

```finch,ignore
func serve(_ body: String) {
    deliver(body)                       // the last use of `body`
    tasks.sleep(milliseconds: 3_000)    // wait for the client
}
```

The body stayed for the whole wait, once for each client. The peak memory on macOS arm64:

| Program | Without borrowing | First version | Now |
| --- | --- | --- | --- |
| 1,000 tasks hand on 1 MB each and then wait | 45 MiB | **999 MiB** | 45 MiB |
| The same through a stored closure, with an object | 45 MiB | **1,003 MiB** | 45 MiB |
| 1,200 tasks: a generic function, a trait, a method and a captured value | 622 MiB | **1,198 MiB** | 620 MiB |
| One task hands on 200 MB and then builds as much | 384 MiB | **575 MiB** | 384 MiB |

The rule costs little. It keeps 98% of the saved references:

| | Off | First version | Now |
| --- | --- | --- | --- |
| References for one Wisp request | 1,876 | 1,502 | 1,508 |
| Instructions for one Wisp request | | -4.9% | -5.1% |
| Counted parameters in Wisp that are lent | 0 | 39% | 33% |
| Machine code of 62 programs | 7.83 MB | 7.29 MB (-6.9%) | 7.33 MB (-6.4%) |

## Verification

### Tests that must exist first

[`scripts/test-scaling.py`](../../../scripts/test-scaling.py) says that nothing is shared in
its program. That is why it did not find this. Add five workloads to
`stress/parallel_scaling.finch`, with the existing limit of 4 between one task and eight:

| Workload | Today | Must pass after |
| --- | --- | --- |
| Each task uses its own shared object with a `String` | about 65 times slower | Step 2 |
| Each task calls its own shared closure | about 115 times | Step 2 |
| All tasks pass one object | about 70 times | Step 3 |
| All tasks call one stored closure | about 170 times | Step 3 |
| All tasks call one trait object | about 140 times | Step 3 |

Report the last three from the beginning and enforce them after step 3.

### Step 2

The proofs, mutations and stress tests are in
[the RFC on unreachable actors](unreachable-actors.md#verification).

### Step 3

- **Compare two compilers.** Build the standard library, the stress programs and Wisp with
  the analysis on, and with every parameter owned. Results, `Drop` counts and the order of
  drops must be the same.
- **Count.** The interpreter runs both versions and checks that nothing is used after its
  last release and that nothing leaks.
- **Proofs** in `finch-mir` for the pure decisions: when a parameter is kept, and when a
  holder is enough.
- **Mutations:** borrow from a `var` field, forget the release on the cancel exit, call a
  parameter borrowed that is stored, use the wrong entry in a trait table, let
  `rt_mem_wipe_handle` borrow.
- **AddressSanitizer** over all tests, since a mistake is a use after free. Then Miri and
  `./scripts/verify-unsafe.sh`, complete, on all three platforms.
- **Accepted and rejected MIR** in `verifier_negative.rs` for each rule in the table.

## Plan

| Step | Work | Go on if |
| --- | --- | --- |
| 1 | The five workloads and the Wisp measurement, on the current `main` | The gate is still at least a quarter of the time with 8 tasks. Otherwise explain why and stop. |
| 2 | [The gate in parts](unreachable-actors.md#plan) | The first two workloads stay under 4. One task is not slower by more than 2%. |
| Decide | Repeat the experiment without shared counts on the new build | It answers **at least 10% more** requests with 8 tasks than the build after step 2. Otherwise close this RFC with step 2. |
| 3a | A prototype for known functions and `let` fields, behind a compiler switch | It reaches half of that gain, or removes a quarter of all references in Wisp. `fold`, `add` and the sort and append tests are not slower. |
| 3b | Closures and traits | The last three workloads stay under 4 |
| 4 | The full checks, then on by default. Keep the switch for one release. | One task: no program in `scripts/bench-finch.py` more than 2% slower. Peak memory at most 5% higher. Code no larger. |

Measure one task, eight tasks and one for each core, on macOS arm64, Linux arm64 and Linux
x64. Atomic instructions behave differently on each.

## Unresolved questions

- **One object that many tasks give to the same closure or trait method as an *argument*.** Such a call hands
  the argument over, so all tasks meet at the count of this object, as before step 3. Objects behind the
  closure or the receiver are not affected. Nobody has measured how common this is.

**Decided for now on 24 December 2026:** a call through a closure or a trait hands its arguments over. This
replaces decision 30 below.

**Decided on 23 December 2026:**

- Borrowing is built only if it brings at least 10% more requests in Wisp with 8 tasks,
  measured after the gate is repaired (question 29).
- At a call through a closure or a trait the type decides. Objects are borrowed, and values that
  can change in place are handed over (30).
- A temporary value may live until the call returns, with a limit of 5% on peak memory (31).
- A program cannot mark an object as never freed. We look again if one shared object is still
  slow after step 3 (32).
- The gate is repaired first, on its own, right after the shared connections (28). It
  [divides the counter](unreachable-actors.md#the-proposal-divide-the-counter).

## Future possibilities

- **Text in the source** is one object for the whole program. A routine that only reads it,
  as for `==`, `match`, `+`, `print` or a dictionary lookup, uses that object and does not
  count it. A use that keeps the text still makes a new string. With a mark that says "never
  count this" it would not, but each release of a shared object would have to look for it.
- **Smaller neighbors.** Objects of 24 bytes lie next to each other. Two tasks can wait
  because their *different* counts are in the same 128 bytes. In a single run this
  made 20 ns into 134 ns. Borrowing removes most of these changes.
- **One atomic instruction** for a reference to a shared object. Today it is a loop that
  tries again if another core was faster. This may help where many tasks store one object.
- **Entering an actor** uses one mutex for the whole process (`TURNS` in `sync/actor.rs`).
  We read this and did not measure it. It deserves the same question.

## What was checked

Everything ran on 23 December 2026 on an M5 Max with 18 cores and macOS 27, in release
mode. Other work was running, with a load between 3 and 10. Each cell is the range of five
runs in a fresh process, unless it says otherwise.

**Run**

- The table of own and shared objects, 1,000,000 calls per task, with objects larger than
  256 bytes so that neighbors do not disturb each other.
- The Wisp application, 10,000 requests per task, with a copy of `finch-wisps`. An
  application for each task gave 44.7 to 57.0 µs with 8 tasks, so sharing it is only part of
  the problem.
- The changed programs. The copy without the gate has one instruction replaced, in
  `rt_rc_inc`. The other has seven. Neither program has actors, so no search needed the gate.
- Profiles of the Wisp program. With 16 tasks, `rt_rc_inc` was the most frequent function
  at the top of the stack by far. In the copy without the gate it was a wait for a mutex.
- References per request, counted in a debugger over 4 requests of one task.
- `add`, `reduce`, stored closures, the trait object and the order of `Drop`.
- A count in the output of `finchc dump-mir --release`:

| Places that take a reference | Wisp test | Six programs | Library modules |
| --- | --- | --- | --- |
| All | 510 | 2,568 | 39,794 |
| Arguments of Finch calls | 105 | 612 | 11,986 |
| Of these, to a known function that never keeps it | 55 | 335 | 6,908 |
| Read into a variable that is only read | 114 | 526 | 8,929 |

The last two rows are what step 3 could remove. That is a third of the places in the Wisp
test and 40% in the library. It is an upper limit. The script does not check whether a
field is a `let`. These are places in the code, not executions. Library modules that others
import are counted more than once.

**Read, not run**

- The compiler and runtime files named above, the collectors and the task migration RFC.
- The papers and documents in [prior art](#prior-art). Their numbers come from other
  programs and machines.

**Guessed**

- That x64 shows the same picture. On Linux arm64 only the
  [small program for the gate](../../global-retain-counter.md#reproduction) ran, with the
  same result.
- How much of the gain remains with a real network and with `main` as it is now.
- That step 3 can reach half of its limit.
