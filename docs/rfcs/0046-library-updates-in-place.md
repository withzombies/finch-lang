# RFC 0046: A method of a library type changes its value in place

**Status:** Accepted by Ryan on 26 December 2026. Steps 1 to 4 of the [plan](#plan) are built, steps 5 and 6 are not. *Today* describes the compiler at `2bedb3fa` (26 December 2026). Examples marked `ignore` show proposed syntax and do not compile. [RFC 0044 on collections](0044-collections.md) asked for this in answer 142.

## Summary

`xs = xs.appending(1)` changes an array in place. The same line for a type from a library usually copies all its items, because the method and the variable both hold them. Then a deque, a heap or an ordered dictionary written in Finch is correct and unusable.

The compiler should hand the old value over, in two steps that need no new syntax:

1. **Inside a method,** a field gives up its collection at the last read of that field.
2. **At `x = x.method(...)`,** `x` gives up its value once all arguments are evaluated.

A prototype does this. A deque, a heap, an ordered dictionary and a dictionary with a default, all in plain Finch, stop copying in nearly every form that we tried. For `x[key] = f(x[key])`, a type also needs one method that takes a function, `updating`. A copy stays possible, so a lint and a check in tests have to show it.

**Recommendation:** build steps 1 to 4 of the [plan](#plan) now, the other two with the traits of RFC 0044.

## Motivation

```finch
struct Bag<T> { let items: [T] = [] }
impl<T> Bag<T> {
    func adding(_ item: T) -> Bag<T> {
        let items = self.items.appending(item)
        return self.copy(items: items)
    }
}

func main() {
    var bag = Bag<Int>()
    for i in 0..<10_000 { bag = bag.adding(i) }
    print(bag.items.count)
}
```

This copies the whole array 10,000 times. With the body `self.copy(items: self.items.appending(item))` it copies nothing. Nobody would guess that, and the longer body is how real methods look.

We wrote four containers in plain Finch and measured one step on a container with 1,000 and with 8,000 items. Good code costs the same at both sizes. The numbers are **thousands of instructions for one step at 8,000 items**:

| Today, on a local variable | Numbers | Texts | Class instances | With `drop` |
| --- | --- | --- | --- | --- |
| One expression | 0.5 | 1.1 | 1.5 | 1.4 |
| Two statements | **15** | **885** | **886** | **886** |
| Through a `var` | **15** | **885** | **886** | **886** |
| An `if` with `return`, then one expression | 0.1 | 2.4 | **885** | **886** |
| A loop | **15** | **909** | **907** | **908** |
| An early return with `guard` | **15** | **888** | **886** | **886** |
| `x = x.method()?` | **15** | **889** | **887** | **886** |
| A wait in the middle | **16** | **909** | **908** | **909** |
| A method that calls two others | **31** | **1,816** | **1,815** | **1,817** |
| Deque: add and take | **28** | **940** | **1,873** | **1,871** |
| Heap: add and take | **44** | **1,744** | **1,749** | **1,749** |
| Ordered dictionary: new key | 1.1 | 3.3 | **953** | **953** |
| Dictionary with a default: new key | 1.3 | 1.7 | 2.1 | 2.6 |
| The same: a list under a key grows | **16** | **888** | **887** | **887** |

Bold means a copy. Numbers are cheap to copy, so a test with numbers hides the fault. At 8,000 items a copy of texts or objects costs 400 times as much as the change itself.

**The place matters too.** A field of a class or actor, an array element, a dictionary entry and a field of a struct behave like the local variable. The value in a `Mutex` is worse: 5,400 thousand for a method with two statements.

### Why it copies

An array may be changed in place if its count is one. There are four reasons why it is not:

| Cause | Where | Example |
| --- | --- | --- |
| **A. The receiver still holds the field.** Reading `self.items` makes a second owner, even if `self` is never used again | In the method | Two statements, `var`, loop |
| **B. The variable still holds the value.** A local with class instances keeps them until its block ends, because a program may see when an object ends | At the call | The `if` row, with instances |
| **C. The storage still holds the value.** A field or an entry is not a variable, and nothing empties it before the call | At the call | `shop.page = shop.page.adding(x)` |
| **D. The value was read out through a method.** `d.get(key)` gives a second owner of the list | In the design of the type | `d = d.inserting(d.get(k) + [i], forKey: k)` |

One expression works because the compiler [evaluates it at the place of the call](../../crates/finch-sema/src/updates/calls.rs) and then uses the rules for native types. That stops at the first `let`, `if`, `match` or loop. The [passes](../../crates/finch-mir/src/passes/last_use.rs) that remove counts follow whole variables, not fields. That is cause A, and it is by far the most common.

## Guide-level explanation

> **Assigning a method's result to the variable that it was called on hands the value over.** The method gets the only owner, and can change the collections inside in place.
>
> ```finch
> struct Deck { let cards: [Int] = []; let dealt: Int = 0 }
> impl Deck {
>     func dealing() -> Deck {
>         if self.cards.isEmpty { return self }
>         let cards = self.cards.removingLast()
>         return self.copy(cards: cards, dealt: self.dealt + 1)
>     }
> }
> func main() {
>     var deck = Deck(cards: [3, 1, 2])
>     deck = deck.dealing()
>     print(f"{deck.cards!r} {deck.dealt}")
> }
> ```
>
> Write methods as you like: with variables, branches, loops, early returns and `?`. Two things cost a copy, and both can be seen in the source.

**The old value is still needed.** Here the method reads `self.cards` after the change:

```finch,ignore
let cards = self.cards.removingLast()
log(f"{self.cards.count} before")        // needs the old array, so the line above copies
```

```text
warning[L0033]: `self.cards` is copied here
  --> deck.finch:5:21
   |
 5 |         let cards = self.cards.removingLast()
   |                     ^^^^^^^^^^ changing this array copies it
 6 |         log(f"{self.cards.count} before")
   |                ---------- the old array is read again here
   |
   = help: read `self.cards.count` into a variable before the change
```

**Somebody else has it.** After `let snapshot = deck`, the next change copies once. The changes after it do not.

**A value under a key** is changed with a function:

```finch,ignore
rooms["hall"] = (rooms["hall"] ?? []) + [7]              // works for every `Keyed` type
rooms = rooms.updating("hall") { old in (old ?? []) + [7] }   // what it stands for
```

Whoever writes a dictionary writes `updating` once. The other ways to change it come with the trait:

```finch,ignore
impl<K: Hashable, V> Keyed for MyPersonalOrderedDefaultingDict<K, V> {
    func updating(_ key: K, _ change: (V?) -> V) -> Self {
        let order = if self.map.containsKey(key) { self.order } else { self.order.appending(key) }
        var map = self.map
        map[key] = change(map[key])
        return self.copy(order: order, map: map)
    }
    func removing(_ key: K) -> Self { ... }
}
```

**To be sure,** a test can ask. This fails with the number of items copied:

```finch,ignore
@Test func addingDoesNotCopy() {
    var deck = fullDeck()
    testing.expectInPlace { deck = deck.dealing() }
}
```

## Reference-level explanation

### Step A: a field gives up its collection at its last read

For each read of a part of a local variable, such as `self.items` or `room.inner.names`, the compiler asks whether any path reads that part, or a value around it, again. If not, the part is emptied right after the read. The value moves, and what is left in `self` is an empty array that nobody reads.

1. **Parts are followed one by one.** In `self.copy(items: items)` the compiler reads the whole of `self` and then the other fields. That is not a use of `items`.
2. **Only plain local storage counts:** parameters, variables and temporary values, through struct fields and tuples. A path stops at an object, because others can reach it.
3. **It happens only if the value can reach a change:** an operation of a native type, an element that is assigned, an unknown function, or a parameter of a known function for which the same holds. A method also counts if it gives back its own type. Otherwise the caller lends the value as [today](0027-shared-object-calls.md), and `func count()` stays as cheap as it is.
4. **An optional** becomes `nil`. A struct gives up each collection inside. An object stays: it is never copied, so it need not be handed over.

### Step B: a variable gives up its value at the call

In `P = call(...)`, once every argument is evaluated, `P` gives up each collection that an argument holds too. The compiler compares the buffers, as it does [today](../../crates/finch-mir/src/lower_hir/owners.rs) for native updates. So an argument that changed `P` meanwhile does no harm.

| `P` is | It gives up its value |
| --- | --- |
| A plain local variable, or an element or entry in one | Always. No other code can read it |
| A field of an object, or something inside, also a captured variable that changes | If the function is **quiet**, see below |
| Under a lock, as the result of a closure | If the function surely comes back: it does not wait and calls no closure, trait object or native function that could. Then cancellation waits for it, as for a change in the mutex. Otherwise a cancelled task could leave the mutex empty for the next one |

**A function is quiet** if neither it nor anything it calls

- reads that field of any object of that class, since two names can mean one object,
- calls a closure, a trait object or a native function,
- waits, starts a task or leaves with an error of the runtime,
- can release a value whose end a program can see.

**As built, two of these are more exact.** A closure counts as known code if the compiler sees its body at that call, so `self.counts.updating(key) { n in n + 1 }` is quiet. And a value with a `drop` method can end if that method does not look at the field. `print` is quiet, since it writes its line without giving up the turn. The same rule holds under a lock. It covers everything from the call to the store, also the later calls of a chain.

The compiler knows all bodies, so it decides this for the finished program. While a quiet function runs, cancellation waits for it, as it does for a change under a lock. Otherwise a task that ends in the middle would leave an actor with an empty field. A loop in such a method cannot be interrupted before the method returns.

`shop.page = shop.page.failing(x)?` is never handed over: after an error the field must have its old value.

### Step C: `x[key] = f(x[key])` for library types

| Written | Stands for |
| --- | --- |
| `x[k] = v` | `x = x.updating(k) { _ in v }` |
| `x[k] = CHANGE(x[k])` | `x = x.updating(k) { old in CHANGE(old) }` |
| `x[i] = CHANGE(x[i])`, `x[i] += v` | `x = x.updating(at: i) { old in CHANGE(old) }` |

1. **Everything else on the right is evaluated first,** in source order, with `x` intact. Only the last steps, which take the old value, go into the function. This is how native updates work today.
2. **If something after the read can leave,** as in `x[k] = f(x[k])?`, the old value has to survive. It is then read with `get`, and copied if `f` changes it.
3. **`Keyed` asks for `updating` and `removing`,** and `inserting(_:forKey:)` is given. This changes RFC 0044, where `inserting` was asked for. An `updating` that is made from `get` and `inserting` can only copy, and would do it silently. `Indexed` does the same with `updating(at:_:)` and `replacing(at:with:)`.
4. **It nests:** in `x[a][b] = v` the inner update is the change of the outer one.

`map[key] = change(map[key])` on a native dictionary in a local variable is in place through step B. So `updating` can be written in plain Finch.

### What a program can see

| | Result |
| --- | --- |
| A second name for the same object | Sees the old value or the new one, never an empty one. Reading through it in the method makes the method not quiet |
| Another task | Has its own count for what it holds. The change then copies |
| `?`, early return, cancellation | A local variable that gave up its value is gone with its function. A cleanup in `onExit` reads a captured variable, which counts as a field of an object |
| A trap | Ends the process |
| **`drop` and `weak`** | **One change.** An object that a method removes ends in the method, not after the assignment |
| `count` of references | Not visible to programs |

The last but one row in a program:

```finch,ignore
func removingFirst(_ log: Log) -> Page {
    let tokens = self.tokens.removingFirst()
    log.add("still in the method")
    return self.copy(tokens: tokens)
}
page = page.removingFirst(log)
```

Today `page` keeps the token until the assignment, so the log says `still in the method` and then `end 10`. The prototype gives `end 10` first. A function that gets its argument from an expression, as in `makePage().removingFirst(log)`, can already do that. A `weak` field shows the same: it is `nil` already in the method. We found no other difference in our programs. Without a `drop` method or `weak` field on the type, nothing can be seen at all.

### What is promised

> `x = x.method(...)` copies no collection inside `x` if `x` is a local variable, nobody else holds the collection, no function on the way reads its old value after changing it, and `x` holds at most 16 collections directly.

An operator of a program's type, such as `x + y`, `x += y` and `-x`, is a call of its method and has the same promise. So has each call of a chain, and `map` and `andThen` of an optional, which hand the value inside to their closure. Two forms stay outside it. A collection inside another enum is not looked at, so `row = row.map { ... }` copies if `row` is a `Result`. Under a lock the closure of `map` can be cancelled, so the mutex keeps its value and the first change copies.

One exception was known from the prototype. A named variable in the method, such as `let room = self.withRoom()`, keeps a value with a visible end until its block ends, and the next change of it copies. The guide says so next to the promise.

This is a promise of the language and not an optimization that may come and go. The tests hold each form of the table to it, in debug and in release. For fields of objects the promise adds "and the method is quiet".

### How a copy is shown

1. **A lint, `L0033`,** in the method: a collection is changed while its old value is read later, or was read into a variable before a branch that does not need it. The compiler knows the later read and names it. It works for every type, and `L0029` and `L0030` can use the same facts.
2. **The same at a call:** the field is not handed over because the method reads it, waits or calls a closure. The message names that line.
3. **`testing.expectInPlace { ... }`** counts the items that the task copied because a buffer had a second owner. Growing an array does not count. This catches what no analysis can: a second owner that exists only at run time.

The lint warns only in loops, and in methods that return their own type, as every update of a container does. One copy of a small list is no fault. It looks at a part of a value and at `self`. A loop such as `for item in more { all += [prefix.appending(item)] }` makes several new values from one variable and needs its copies. We ran it on the standard library, the examples and an application of 466 files, and every report about a whole variable was of this kind. The second point is `L0034`. It warns outside of loops too, since the state of an actor lives longer than any loop, and points to the call in the helper.

### For the whole machine

- **Parallel use** is unchanged. A shared value has a second owner and is copied once by the task that changes it.
- **Tasks that move:** nothing belongs to a thread.
- **Memory** falls, since old and new do not exist together. A parameter that is now owned ends no later than before.
- **The short call is the good one.** That is the aim.
- **Counts:** a handed-over parameter costs the caller a count if it keeps the value. See the measurements.

## What the prototype showed

About 900 lines: a pass for step A, lowering for step B and the test for quiet functions. Step C is not built. We wrote `updating` as an ordinary method and called it by name instead. The type of Ryan above is one of the tests, with that method in a plain `impl`. macOS arm64 (M4), release, the least of 3 runs, 400 steps, thousands of instructions for one step at 8,000 items. The machine was also running tests. The values are uncertain by about 2.

| With the prototype | Numbers | Texts | Class instances | With `drop` |
| --- | --- | --- | --- | --- |
| Two statements | 0.5 | 3.8 | 0.9 | 1.6 |
| Through a `var` | 0.0 | 4.0 | 1.4 | 0.9 |
| An `if` with `return` | 0.1 | 1.9 | 1.3 | 1.5 |
| A loop | 0.7 | 1.6 | 1.6 | 1.6 |
| An early return with `guard` | 0.6 | 3.9 | 1.5 | 1.6 |
| `x = x.method()?` | 0.4 | 3.8 | 1.9 | 1.3 |
| A wait in the middle | 1.9 | 3.7 | 2.6 | 2.8 |
| A method that calls two others | 0.7 | 3.1 | 1.3 | 1.7 |
| Deque: add and take | 1.2 | 1.8 | 2.4 | **939** |
| Heap: add and take | 14 | 21 | 21 | 21 |
| Ordered dictionary: new key | 1.4 | 2.5 | 1.5 | 2.1 |
| Ordered dictionary: known key | 0.7 | 4.5 | 1.9 | 2.3 |
| Dictionary with a default: list grows, with `updating` | 2.3 | 4.5 | 4.5 | 3.8 |
| Ordered dictionary: list grows, with `updating` | 1.9 | 5.3 | 2.8 | 3.3 |
| `MyPersonalOrderedDefaultingDict` [above](#guide-level-explanation): new key | 4.4 | not measured | 4.1 | 3.8 |
| The same: a list grows, with `updating` | 2.6 | not measured | 4.7 | 6.2 |
| A list grows with `get` and `inserting` | **16** to **17** | **885** to **889** | **884** to **889** | **887** to **891** |

`collections.Queue` from the library, not changed, two added and one taken per round, millions of instructions for the whole run:

| Class instances | 2,000 | 4,000 | 8,000 |
| --- | --- | --- | --- |
| Today | 161 | 622 | 2,452 |
| Prototype | 7 | 13 | **26** |

**The same queue with numbers got slower,** from 9 to 12 million at 8,000. It did not copy before, and now pays for counts and comparisons that it does not need. Step 2 of the plan has to remove this cost for a field that is moved and emptied in one go.

**By place,** for methods with two statements, a variable, branches and a loop: fields of a class, fields of an actor, array elements, dictionary entries and fields of a struct no longer copy.

### What failed

- **A value in a `Mutex` still copies,** in every form but one expression. The closure returns `(v.adding(x), reply)`, and the prototype hands over only at an assignment.
- **The deque with `drop`** still copies when it adds. The method has `let room = self.withRoom()`, and a named variable keeps an object with `drop` until its block ends. The guide promises that. Without the name, as in `self.withRoom().placing(x)`, it is in place: 940 before, about 0 after.
- **Fields of a class or actor with `drop` items** copy. The `drop` method could read the field. This is the rule and not a fault.
- **A variable that is read too early:** `var entries = self.entries` before an `if`, where the other branch uses `self`. We made this mistake ourselves in the ordered dictionary, and saw it only in the numbers. This is why the lint matters.
- **`if case let .ok(y) = x.failing() { x = y }`** copies, and must: after a failure `x` is still used.
- **The code grew without limit at first.** An existing test has a struct of 4,096 arrays, and reading it as a whole wrote 4,096 empty values. Both steps now stop at 16 collections for one read or call. A larger struct is copied as before, and the promise has to say so.
- **The verifier does not check step A.** It sees an ordinary write of an empty array. We broke the prototype in three ways: it ignored every later read, only later reads of a value around the field, and reads of the field through another name. The verifier accepted all three, and the programs lost data without a message. This has to be repaired before anything lands, see [Verification](#verification).

### What it costs

| 64 examples and stress programs | Step A | Both |
| --- | --- | --- |
| Machine code | +0.51% | +0.53% |
| Instructions to compile | +4.2% | +4.2% |

The largest growth of the code of one program is 1.8%. The analysis goes over all functions until nothing changes, and we did not try to make it fast.

62 of the 64 programs (run before the limit of 16 was added) printed the same as before. The other two have output that depends on time or the network, and we did not look further. Most programs with several tasks differ more from run to run than between the compilers. `actor_withdraw`, `stream_drain` and `lent_recursion` look about 10% slower in the middle of seven runs. They look the same with steps A and B switched off. Step 1 of the plan cannot be switched off in the prototype, so it may be the cause, or it is noise. We did not find out. `deep_codecs` needs 11% fewer instructions and `iterator_resume` 19% fewer. Both gains come from [one line](#plan) that has nothing to do with fields, step 1 of the plan.

## Drawbacks

- **A mistake loses data,** where a mistake with counts today costs time or is found by the verifier.
- **`drop` can run earlier** than today, see above.
- **Whether a method of a field is quiet can change far away.** Someone adds a log line to a helper, and a field starts to copy. Only the lint tells.
- **Cancellation waits** for a quiet method, however long its loop is.
- **`Keyed` asks for a method with a function,** which is harder to write than `inserting`.
- **Compiling takes longer.**

## Rationale and alternatives

**Do nothing.** Then every type of a library needs one expression for each method, or native code. RFC 0044 would need three native buffers with their unsafe code. Ryan's own type could not be dropped in at all.

**Expand longer bodies at the call,** as one expression is today. It helps no field that is read before a branch, multiplies the code, and stops at recursion and closures. The two steps work on ordinary calls.

**Two compiled versions of a method,** one that borrows `self` and one that owns it, chosen by the call. A caller that keeps its value would then save a count. But such a caller gets a copy anyway if the method changes something, and the copy costs far more. If the method changes nothing, it already borrows. Swift and Lean also give each function one convention. It can be added later without a change for programs, if a measurement asks for it.

**A word in the source,** such as Swift's `consuming` or `mutating`. It makes the promise visible, and every author has to know it. Finch infers `move` and sharing, and struct receivers are immutable by design. A check in tests gives the same certainty where someone needs it.

**Write `self` back through a pointer,** as `mutating` does. It would be the fastest. But a second way to write methods would appear, and a failure in the middle would leave a half-changed value.

**Compare at run time and hand over every field, with no test for quiet functions.** Another reader could then find an empty field. [RFC 0033](0033-updates-through-a-variable.md) turned that down, and it stays turned down. This proposal differs in one point: only a single call lies between emptying and storing, and the compiler knows its whole body.

**Only the library writes an empty value first,** as in `var items = self.items` with `self = ...`. Not possible, since `self` cannot change.

**For `x[k] = f(x[k])`, store an empty value first** and call `inserting` twice. This needs no new method. But a type may count its insertions, drop empty lists or refuse them. It would see a value that nobody wrote.

**Keep the order of `drop`** by copying if a type has it. Then a container of files or tokens copies all its references at each step. Ryan decides, question 154.

## Prior art

| System | What it does | What it teaches |
| --- | --- | --- |
| **Swift**, functions | Its own guide [warns of this case](https://github.com/swiftlang/swift/blob/main/docs/OptimizationTips.rst): in `a = append_one(a)`, "`a` may be copied despite the version of `a` without one appended to it has no uses after `append_one` due to the assignment". The advice is `inout` | The same trap in a language with counts and copy-on-write. Swift has a second form to point to. Finch has not, so the first has to work. |
| **Swift**, parameters | [SE-0377](https://github.com/swiftlang/swift-evolution/blob/main/proposals/0377-parameter-ownership-modifiers.md): functions "default to borrowing their parameters, since we have found this to be more efficient in most situations". `consuming` changes it, and copies must then be written as `copy x` | Borrow unless there is a reason. Swift needs a word because a public function has a fixed convention. We compile whole programs. |
| **Swift**, accessors | [SE-0474](https://github.com/swiftlang/swift-evolution/blob/main/proposals/0474-yielding-accessors.md): with `get` and `set`, "because a copy is returned, the buffer backing the string is no longer uniquely referenced". `yielding mutate` lends the storage instead, and always finishes, also if the caller throws | Cause D exactly. A type has to offer a way to change a value where it lies. `updating` is that, with a function in place of a coroutine. |
| **Rust** | A move empties the variable. For a field behind a reference, [`mem::take`](https://doc.rust-lang.org/std/mem/fn.take.html) works "by replacing it with an 'empty' value". [`entry(k).and_modify(f)`](https://doc.rust-lang.org/std/collections/hash_map/enum.Entry.html) "provides in-place mutable access" | Step A is `mem::take` that the compiler writes. In Rust a copy is always visible as `clone()`. We have to make up for that with the lint. |
| **Lean 4** | Infers borrowed and owned parameters, and [changes a value with count one in place](https://arxiv.org/abs/1908.05647). `HashMap` says "users should make sure that the hash map is used linearly to avoid expensive copies". [`modify` and `alter`](https://github.com/leanprover/lean4/blob/master/src/Std/Data/DHashMap/Basic.lean) "ensure that the value is used linearly". Its array [puts a zero in the slot](https://github.com/leanprover/lean4/blob/master/src/Init/Data/Array/Basic.lean) first, so that the value "remains unshared" | The closest relative, with the same answer to cause D. |
| **Lean 4**, tools | [`dbgTraceIfShared`](https://lean-lang.org/doc/reference/latest/Run-Time-Code/Reference-Counting/) prints a message if a value has a second owner. `Array.markLinear` with `LEAN_ABORT_ON_NONLINEAR` causes "a panic instead of a silent copy" | A check at run time is needed even with a good analysis. Ours belongs in tests. |
| **Koka** | [Reuse analysis](https://koka-lang.github.io/koka/doc/book.html): "the reuse optimization is guaranteed and a programmer can see when the optimization applies". Later the words [`fip` and `fbip`](https://www.microsoft.com/en-us/research/publication/fp2-fully-in-place-functional-programming/) let a function state that it works in place, and the compiler checks it *(from the summary of the paper)* | Promise it, and offer a check. Such a word on a method is a [possible later step](#future-possibilities). |
| **Roc** | Lists change in place if they are unique: "if given a unique list, `List.keep_if` will mutate it in place", otherwise [it is copied](https://www.roc-lang.org/builtins/List). A user [asked for the editor to show copies](https://roc-lang.github.io/zulip-export/stream/304641-ideas/topic/Displaying.20loctations.20of.20memory.20clones.20in.20the.20editor.html): "the most confusing part of writing roc is knowing when some data is going do get very speedily in-place mutated and when it's going to have to be totally cloned" | The silent copy is what users complain about, not the speed. |
| **Hylo** | [Conventions for each parameter](https://docs.hylo-lang.org/language-tour/functions-and-methods): `let`, `inout`, `sink`. `sink` "indicates a transfer of ownership". A [subscript](https://docs.hylo-lang.org/language-tour/subscripts) "temporarily yields control for the caller to access the yielded value" | Four words where we want none, for a language without shared values. |

The same task, a list under a key grows:

```rust
rooms.entry("hall").or_default().push(7);
```

```swift
rooms["hall", default: []].append(7)
```

```finch,ignore
rooms["hall"] = (rooms["hall"] ?? []) + [7]
```

## Verification

- **The verifier learns to see an emptied field.** Step A gets a statement of its own in the intermediate code instead of a write of an empty value. The verifier then marks that part as empty and refuses any read of it, or of a value around it, before a new write. It must not use the analysis of the pass. A test breaks finished code in each way and expects a refusal. **Nothing lands without this.**
- **For fields of objects** the verifier follows the finished call: between emptying and storing there is one call, cancellation is delayed on every path, and the called functions contain no read of that field. If it cannot decide this alone, fields are left out.
- **Growth:** the table above goes into `check_growth` in [`expression_ownership.rs`](../../crates/finchc/tests/expression_ownership.rs), for each place, form and kind of item. Twice the size may not cost more than 1.5 times.
- **What a program sees:** random methods in random places, with second names and errors, against a build with both steps off. The branch has such a [test](#what-was-checked). It lacks `drop`, tasks and cancellation. The result must be equal, except for the order in question 154. Five such programs by hand gave equal results, apart from that order.
- **The interpreter** runs the same programs with the steps on and off.
- **Mutations:** ignore a later read, ignore a read through a second name, leave out the delay of a cancellation. Each must fail a named test. The random test finds two of these three already, in 30 of 30 and 4 of 30 programs.
- **Proofs:** no unsafe code or layout changes, so no new Kani proof is needed. Counting the copies for `expectInPlace` touches the runtime. A counter for each task must not add a step where nothing is copied.
- **Stop** if a program that shares objects between eight tasks gets slower by more than 2% in `test-scaling.py`, because parameters are now owned. We did not run it.

## Plan

Each step can land alone. The smallest useful one comes first.

1. *Done.* **Ask precisely whether an object's end can be seen.** A named variable is treated as if every class had a `drop` method. The precise answer [exists since RFC 0027](../../crates/finch-mir/src/ir/release.rs) and is not used here. One line, and it repairs cause B for all classes without `drop` or `weak`. Go on if all drop tests stay as they are, and if `actor_withdraw`, `stream_drain` and `lent_recursion` turn out not to be slower because of it. (They only lose counts, seen in their intermediate code. Two of them run until a deadline, so their instructions say nothing.)
2. *Done.* **The statement for an emptied field, its check in the verifier, and step A.** This repairs every form on a local variable, for items without `drop`, and `collections.Queue`.
3. *Done.* **Step B for local variables,** with their elements and entries. It adds items with `drop`, and makes `updating` in plain Finch possible. Needs question 154. Step 3 also covers a value under a lock.
4. *Done.* **The lint and `testing.expectInPlace`.** After this the promise goes into the guide, and the list of exceptions under *Strings and collections* gets shorter.
5. *Done.* **Step B for fields of objects,** with quiet functions. The same rule serves a value under a lock and a variable that a closure changes. The lint for it is `L0034`.
6. *Done* for the language, the containers follow. **Step C,** together with `Keyed` and `Indexed` of RFC 0044. Then `Deque`, `PriorityQueue`, `DefaultDict` and the ordered types can be plain Finch. Each has to pass the growth test. If one does not, it gets a native operation as RFC 0044 planned.

RFC 0044 can begin with its containers after step 3.

## Unresolved questions

- **154.** May an object that a method removes from its receiver end in the method, and no longer after the assignment? **Answered** on 26 December 2026: yes. The method owns the value then, and a container of files or tokens would copy at each step otherwise.
- **155.** May cancellation wait until a method on a field of an actor or class has returned, if that method does not wait itself? **Answered** on 26 December 2026: yes. A change under a lock works like this already. The alternative is a copy at each call.
- **156.** Should `Keyed` ask for `updating(_:_:)` and give `inserting`, and `Indexed` ask for `updating(at:_:)` and give `replacing`? **Answered** on 26 December 2026: yes. It is the only form that can be in place, and an author who writes `inserting` would not learn that his type copies.
- **157.** Should the compiler promise this, in the words [above](#what-is-promised), with tests for each form? **Answered** on 26 December 2026: yes. Without a promise nobody can build a container on it.
- **158.** Should fields of objects be handed over at all (step 5), although an edit in a helper can end it? **Answered** on 26 December 2026: yes, after the lint. Most state of a server is in actors.
- **159.** `testing.expectInPlace` as the name and place of the check? **Answered** on 26 December 2026: yes, only in tests, and no setting for whole programs.

## Future possibilities

- **A mark on a method** that states that it works in place, checked by the compiler, as `fip` in Koka. It would move the check from tests into the signature.
- **Two owners in one step:** `(a, b) = split(a)`.
- **Move the read down** to the branch that needs it, which would repair the variable that is read too early.
- **Reuse of an object** whose count is one, for trees made of classes. This is what Koka and Lean do with their nodes.

### What stays impossible

- **Two names, one value.** After `let old = x`, the next change copies once. That is what makes values safe.
- **Going on with `x` after a failure** of the method that got it. Give the value back with the error, or check before the change.
- **Unknown code and fields of objects.** A closure can read the field, so it must find the old value there.
- **A type whose `get` builds a new value** gains nothing from `updating`.

## What was checked

**Run,** on 26 December 2026 on macOS arm64: the four containers in 25 forms and 35 combinations of place and form, for four kinds of items and two sizes, before and after. Each step alone. `collections.Queue`. Code size, compile cost and output of 64 programs. Programs that look for differences through second names, captured variables, errors, `onExit`, `drop` order, `weak`, elements, entries and cancellation of an actor.

**Random programs:** 400 with the final prototype and 200 with an earlier one, with methods that replace their receiver, on locals, fields, elements, entries and actors. Each prints the same as with the unmodified compiler, in debug and release. The [drop order test](../../scripts/test-drop-order.py) agrees in 60 of 60 programs in the interpreter and 37 of 37 native ones. For the native ones we had to repair two calls of `tasks.sleep` in a copy of the script, since it no longer compiles its programs.

**Tests of the repository:** with the final prototype, all 260 tests of `finch-mir`, `finch-interp` and `finch-codegen` pass, and 520 tests in 66 of the 69 test files of `finchc`. The three slow files (the library's own tests, the guide's examples, and the network libraries) passed with the prototype before the limit of 16, and were not run again. A new test, `receiver_updates.rs`, fails with the steps switched off.

**Only read:** the sources linked above, and the implementation of native updates.

**Not checked:** Linux and x64. Programs with eight tasks on a shared object. Whether the verifier can decide the rules for fields alone.

**Guessed:** the work for each step, and that a quiet method seldom runs long enough for a delayed cancellation to matter.

## References

- [RFC 0027](0027-shared-object-calls.md), lending arguments, and the order of `drop`
- [RFC 0033](0033-updates-through-a-variable.md), the same problem through a variable, turned down
- [RFC 0044](0044-collections.md), the collections that need this
- [Strings and collections](../../guide/src/strings-and-collections.md), when an update copies today
- [Ullrich and de Moura, *Counting Immutable Beans*](https://arxiv.org/abs/1908.05647)
- [Reinking and others, *Perceus*](https://xnning.github.io/papers/perceus.pdf) *(known through RFC 0027, not read again)*
