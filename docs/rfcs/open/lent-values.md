# RFC — Values that a block must give back

**Status** — Proposed, not implemented. *Today* describes the compiler and library at
`e9a8a04f` (December 2026). Examples marked `ignore` show the proposed syntax and do not
compile. [What was checked](#what-was-checked) separates what we ran from what we read.

## Summary

Some functions open a thing, pass it to a block and close it when the block ends. The
block should not keep the thing. Finch already refuses to compile a block that keeps a
cursor or an HTTP response body. For a database transaction it does not.

This RFC proposes one word, `lent`, for the library function that passes the thing:

```finch,ignore
pub func withTransaction<DB: SqlExecutor, T>(
    _ db: DB,
    body: (lent DB) -> Result<T, SqlError>
) -> Result<T, SqlError>
```

It means: *the block may use this value and may not keep it*. Callers write nothing new,
and `tx` stays an ordinary `SqlitePool`.

The recommendation is to **build only a prototype now**. With today's analysis, the
compiler would refuse nearly every correct transaction.
[That is the main risk](#the-main-problem-false-refusals). If the prototype removes it, the
HTTP body moves to the new rule first, which deletes a special case, and transactions
follow.

## Background

### A thing with an end

`sql.withTransaction` borrows a connection, sends `BEGIN`, runs a block and sends `COMMIT`.
The block receives the connection as `tx`:

```finch,ignore
var saved: sqlite.SqlitePool? = nil

sql.withTransaction(pool) { tx in
    saved = .some(tx)                       // the mistake
    return sql.exec(tx, "INSERT INTO sales (item) VALUES (9)")
}

if let old = saved { sql.exec(old, "...") } // the transaction is over
```

After the block the connection belongs to someone else. Memory is not the problem,
because Finch keeps an object alive while anything refers to it. The object is there, but
it no longer means what the program thinks.

The [shared connections RFC](shared-connections.md) handles this while the program runs.
Each transaction has a number and `tx` carries it. A late statement returns an error. That
is safe, but the mistake shows only when the line runs. A rare path may first run in
production.

### What the compiler does for a cursor

A cursor reads a sequence step by step. `withCursor` lends one to a block, and this does
not compile:

```finch,compile_fail
func main() {
    let saved = [1, 2].withCursor { it in it }
    print(saved.next().unwrapOr(0))
}
```

```text
error[E0444]: a borrowed cursor cannot escape its traversal
```

The compiler labels the cursor as borrowed where the block receives it. It then follows
the label through variables, fields, closures and calls. If the label reaches a place that
outlives the block, that is an error.

For calls it uses *summaries*. While it checks a function, the compiler notes what happens
to each argument: is it returned, stored, or given to a task? Nobody writes this down. So a
helper needs no annotation, and a helper that stores a cursor is still caught.

This machinery is what we need. Only the starting point is missing. The compiler knows by
name that `withCursor` lends a cursor. It cannot know that `withTransaction` lends `tx`.

## Proposal

### One word, in the function that lends

`lent` stands before a parameter type inside a function type. The author of the library
writes it once. It is a promise that the *block* makes, and the compiler checks the block.

A caller reads and writes what they do today:

```finch,ignore
sql.withTransaction(pool) { tx in
    let repo = Orders(db: tx)               // a local struct may hold it
    par let stock = repo.reserve(item)      // a child task may use it
    par let price = priceOf(tx, item)       // so may a helper
    _ = stock?
    return repo.insert(item, price?)
}
```

### What is refused

| Inside the block | Why |
| --- | --- |
| `return tx`, also in a tuple, array, `Result` or enum payload | The caller would have it |
| `saved = .some(tx)`, where `saved` belongs to the code outside | It outlives the block |
| `outer.items = [tx]`, where `outer` is an object from outside | The same |
| Returning or storing a closure or a lazy stream that uses `tx` | It could run later |
| Calling a helper that does one of these | The helper's summary shows it |
| `outerScope.spawn { ... tx ... }`, for a scope opened outside the block | The task may still run after the block |
| `move tx` | The block does not own it |
| Passing `tx` to an actor or a channel | The compiler assumes that both keep what they get |

A global needs no rule. A module can hold only constants, atomics and service handles.

### What stays legal

| Inside the block | Why |
| --- | --- |
| Copies in locals, tuples, arrays and local structs | They end with the block |
| Helpers, generic functions and trait methods that do not keep it | Summaries |
| Closures that run before the block ends | They do not outlive it |
| `par let`, `parMap`, and `spawn` on a scope opened inside the block | Finch waits for these tasks before the block ends |
| `withPermit`, `withLock`, `withTimeout`, `withScope` | Their blocks run in place |
| `conn.withSavepoint("a") { inner in ... }` and other nested blocks | `inner` is lent for the shorter time |
| Changing a caller's variable, such as `total += 1` | Only `tx` is limited |
| Returning rows, counts and errors | Their types cannot hold a connection |

`lent` does not say whether tasks can share a value. That is still decided by `Send`. A
cursor is lent and stays on one task. A transaction is lent and can be shared.

### Helpers that take a `SqlitePool`

They keep working:

```finch,ignore
func rename(_ db: sqlite.SqlitePool, _ id: Int, _ name: String) -> Result<Void, sql.SqlError>
```

The same function accepts a pool and a `tx`. If a helper stores its argument, passing a
pool is still fine and passing `tx` is an error. The message could be:

```text
error[E0444]: `tx` is lent to this block and cannot be kept
  --> orders.finch:12:9
   |
11 |     sql.withTransaction(pool) { tx in
   |                                 -- lent to this block here
12 |         cache.remember(tx)
   |                        ^^ `remember` stores this value in `cache`
  --> cache.finch:8:9
 8 |         self.db = .some(db)
   |         ------------------- stored here
   |
   = help: store what you read, or store the pool
```

The last part is new. Summaries record *that* a value is stored, not *where*. Without the
place, the reader sees an error in their code and the cause in a file they may not know.

### Functions that pass the value on

Folio, an application in `finch-wisps`, wraps transactions in a method of its own:

```finch,ignore
pub func write<T>(_ body: (sqlite.SqlitePool) -> Result<T, sql.SqlError>) -> Result<T, StoreError> {
    ...
    sql.withTransaction(self.pool) { db in ... body(db) ... }
}
```

Today's checker refuses the same shape for an HTTP body: `body` is unknown, so it might
keep its argument. We propose that `write` *inherits* the promise. Its summary records
that it gives a lent value to `body`, and the check happens where someone calls `write`
with a block. Finch already treats tasks this way. A function that runs its closure in a
child task needs no mark, and its callers are checked.

The word is needed where no body is visible:

- in a method of a trait, such as `pinned` in `SqlExecutor`, and in its implementations,
- in the type of a stored closure, and
- in the function where the loan starts.

[Sendable closures](../closed/sendable-closures.md#results) ended with the same division.

A function that accepts less freedom fits where more is offered. A `(lent A) -> B` can be
used as an `(A) -> B`. The other way needs a check: a block written on the spot is
checked, a named function is checked by its summary, and any other value is refused.

## Where should the property live?

This is the main design choice. There are three candidates.

**On the type.** `class Transaction: Lent` would mean that nobody may keep any
`Transaction`. This is the simplest rule, and `Scope` works like this today. But `tx` *is* a
`SqlitePool`, and programs rightly store pools in structs. We would need a second type for
the handle. Every helper that serves both would then need a generic parameter or two
versions. Folio and the Wisps libraries have 24 functions outside tests that take a
`SqlitePool`. Some of them only ever get a pool, so 24 is an upper limit.

**On the value.** The compiler would work out by itself that `tx` ends with the block. It
cannot. `withTransaction` and a function that hands out a fresh object look the same. The
difference is what the author means.

**On the parameter of the block's type.** The author says it once, the type stays the same,
and the compiler follows the value. **This is the recommendation.** The weak point is that
a library author can forget the word. The compiler does not notice, and the program behaves
as it does today.

## How the compiler does it

The check would be part of the ownership pass, `finch-sema/src/ownership.rs`. The memory of
a kept value is safe anyway, so nothing changes in later stages or in the runtime.

| Part | Today | Needed |
| --- | --- | --- |
| Label at the start of a block | Three starting points, known by name or type | Read `lent` from the function type |
| Following the label | Works through locals, fields, closures, generics and calls | Nothing |
| Which results can carry it | Asks whether a type can hold a cursor or a body | Ask the same for the lent type |
| Tasks on an outer scope | Not compared | Know which scope opened first |
| Calls of an unknown block | Assumed to keep every argument | `lent` says that they do not |
| Functions that pass it on | Refused | One more fact in the summary |
| Where a helper stored it | Not recorded | Record it for the message |

**Tasks on an outer scope** are a real gap. This compiles today, and the task runs its
statement after the commit:

```finch,ignore
withScope { outer in
    sql.withTransaction(pool) { tx in
        outer.spawn { sql.exec(tx, "...") }
        return .ok(())
    }
}
```

No existing rule finds it. Cursors are not affected, because they cannot go to any task.

**Packages.** Summaries are stored with a compiled package. Path dependencies are checked
together with the program. For both, an imported function has the same facts as a local one.

**Generics.** One check covers all types. If `T` could be the lent value, the label stays.

**Traits.** A call through a trait may reach any implementation, so the compiler combines
the summaries of all it can see. This has an ugly effect, which we reproduced with the HTTP
body. A library lends a value to a trait method. An application adds an implementation that
keeps it. The error then points into the *library*. It appears even if that implementation
is never used. The message must name the implementation. An implementation that the compiler
did not see, because the library was compiled earlier, is a gap that only the number covers.

**Compile time.** The pass already visits every function, repeating until nothing changes.
Lent values add labels, and wrappers add one kind of fact. We expect little change and have
not measured it.

## The main problem: false refusals

The summaries are careful. If the compiler is not sure, it says "may be kept". This
hardly matters today, because few programs lend anything. For transactions it would matter
at once.

We tested this with an existing rule. `move db` is refused if an earlier call may have kept
`db`. So we called a method on a connection and then moved it:

| Call before `move db` | Only the mock driver | With SQLite, PostgreSQL or MySQL |
| --- | --- | --- |
| A helper that does nothing | Fine | Fine |
| `db.dialect()` | Fine | Fine |
| `db.execute(...)` | Fine | **May be kept** |
| `db.query(...)` | Fine | **May be kept** |
| `db.pinned { ... }` | **May be kept** | **May be kept** |

This is caution and not a bug found in a driver. The SQLite pool, which we read, keeps
nothing. But `lent` with today's summaries would refuse even a plain `sql.exec(tx, ...)`.

A small copy of the pattern shows one cause. A pool finds a connection in itself and gives
it to a block: `lend { conn in ... }`. The compiler assumes that an unknown block keeps its
argument, and the argument came from the pool, so the pool counts as kept. `pinned` calls
`body(self)`, with the same result. The word `lent` on these inner blocks would remove this
cause. **We do not know if it is the only one.** Finding out needs a prototype.

## Which special cases would go away?

An earlier study said that one rule could replace three special cases. We checked, and the
answer is one and a half.

| Today, in `finch-sema/src` | Could `lent` replace it? |
| --- | --- |
| **HTTP body.** `ownership.rs:1545`, `2056`, `2247` and `2531–2562`. It recognizes the class by the text `"BodyReader"` and the functions by `"withResponseBody"` and `"use"`. | **Yes, all of it.** Two declarations get the word. |
| **Cursor.** `ownership.rs:2055`, `2247` and `1616` for the block. `950`, `2057` and `2160` for factories and items. | **In part.** The block becomes ordinary. Opening a cursor on a scope, `for` loops and "an item is not a cursor" keep their own rules. |
| **`Scope`.** `ownership.rs:71`, `883`, `scope_loans.rs`, `closures.rs:867–880`. | **No.** Every `Scope` is borrowed wherever it appears. It also decides when *other* loans end. |
| **Mutex and atomic storage**, `E0440` to `E0443` | **No.** The rule there is one owner and no copies. A lent value can be copied inside its block. |
| **Values that stay on a task**, `Send` and `E0445` | **No.** A different question. |

So it is a simplification for the HTTP body and makes the cursor a little simpler. The new
rules for scopes, wrappers and messages are more code than what goes away. The reason to do
this is the mistakes it finds, not a smaller compiler.

## Who would use it

A search by name finds 58 public functions in the library that pass something to a block.
Not all should get the word.

| Group | Use `lent`? |
| --- | --- |
| `sql.withTransaction`, `pinned`, `withSavepoint`, `redis.RedisPool.withConnection`, `sql.poolWithConnection` | **Yes.** The connection goes to someone else afterwards. |
| `withRows` from the [streaming RFC](streaming-queries.md), and `hold` and the reader in `request` from the shared connections RFC | **Yes**, from the start |
| `http` response bodies, `withCursor` | **Yes**, in place of the special cases |
| `io.withFile`, `withReader`, `withConnection`, `withTempFile`, `withChild` | **Later.** A kept file is closed and says so. Finding it earlier is useful and less urgent. |
| `file.use`, `conn.use` and similar | **No.** The caller already has the object under another name. |
| `withPermit`, `withLock`, `sync.withLocks` | **No.** A permit passes nothing. A lock passes the current value, which may be kept. |
| `mem.withPooledBuffer` | **No.** The block must *return* the buffer, which `lent` forbids. |

### What a kept value does today

We kept a value from several blocks and used it afterwards. Only the first group is
dangerous, because the program goes on with wrong data and without an error.

| Kept from | Used later |
| --- | --- |
| `redis.RedisPool.withConnection` | **Works on somebody else's connection.** A late `SET` went into another borrower's `MULTI`, and both calls returned `.ok`. |
| `sql.WireStream.request` | **Reads the reply of another request.** Only authors of drivers meet this. |
| `sql.withTransaction` | An error, since `tx` has a number |
| `io.withFile`, `process.withChild` | `.err(.closed)` |
| `tempfile.withTempDir` | The path no longer exists |
| `mem.withPooledBuffer` | Its own correct copy. The value cannot be damaged. |

So outside transactions, `lent` finds a dangerous mistake only for connections that go back
to a pool. The [shared module](shared-connections.md) will give those a number too. For the
rest it reports earlier what is already an error. It also helps applications that write
such a block for their own resource and have no check at all.

## Would it make programs faster?

**Hardly by itself.** We looked for speed because a value that nobody keeps needs less
bookkeeping. There is a large cost of this kind, but the word is not what removes it.

Before a call, Finch adds one to the reference count of each object that it passes, and
the called function subtracts one at its end. With one task this costs little. When several
cores do it to the *same* object, they wait for each other. This program calls a small
function 1,000,000 times in each task, on a Mac with 6 fast cores out of 18:

| One shared object, only read | 1 task | 8 tasks |
| --- | --- | --- |
| Its field is read without passing the object | 9 ns | 10 to 14 ns |
| Its method is called | 15 ns | **1,420 ns** |
| It is a parameter | 18 ns | **1,430 ns** |
| A struct with the object is a parameter | 19 ns | **1,400 to 1,420 ns** |
| An array is a parameter | 19 ns | **1,370 to 1,430 ns** |
| It is a parameter of a trait method | 20 ns | **1,360 to 1,460 ns** |

Eight tasks together then finish fewer calls than one task alone. In a separate run, tasks
that each had their own object stayed at 12 to 19 ns.

The remedy is to let the caller keep the object alive during the call and to count only
when the called function stores it. Swift passes most parameters this way. It needs no word
in the source. If it is the rule for every call, it also covers traits and closures, where
the compiler cannot see the called function. The compiler has a `borrowed_params` set for
this, used today only for mutexes and atomics. **This should be its own piece of work, and
it does not depend on `lent`.**

What the word could add is small: a closure with captured variables could stay on the stack
when it goes to a trait method. That call took 31 ns, compared with 25 ns for a known
function and 14 ns for a closure without captures.

## What the number must still do

The compiler cannot replace the check while the program runs. These cases remain:

- **`pool` in place of `tx`** inside the block. Nothing is kept there. This is the more
  likely mistake, and only the run-time check finds it.
- **A part of the value.** The compiler follows the lent type. If a driver returns
  something from *inside* `tx`, that part is free. This is needed, since a row also comes
  from the connection. The author of the driver has to get it right.
- **A library that forgot the word**, and trait implementations that were not visible.
- **Rust code** that keeps a handle.
- **Taking turns.** Child tasks share `tx`, so each statement still has to wait for its
  turn and check that the block has the connection.

The number is the guarantee. `lent` is an earlier and clearer message for most mistakes.

## Drawbacks

- **The benefit is modest.** The number already makes the mistake safe, and
  [programs do not become faster](#would-it-make-programs-faster). We read the
  transactions in `finch-wisps`, and none keeps its connection.
- **Correct code can be refused.** The person who gets the error may not be able to change
  the helper that caused it. There is no way to say "trust me", and we do not propose one.
- **A new word in function types**, next to `& Send`. Finch removed one such word,
  `sending`, in favor of inference. Trait authors have to learn `lent`.
- **Changes in a helper can break callers.** If a library function starts to store its
  argument, blocks that pass a lent value stop compiling. That is the purpose, but the
  signature does not show it.
- **`lent` on a published function breaks code** that keeps the value, even if harmless.
- **Implementations of `SqlExecutor` must change.** `finch-wisps` has one, `Turns`.

## Alternatives

**Do nothing.** This is a serious option. The number turns silent damage into a clear error,
and tests that reach the line find it. What remains is a mistake on a rare path. If the
prototype cannot get rid of false refusals, this is the right choice.

**A lint.** The same analysis could warn and not refuse. It needs the same knowledge of who
lends and gives the same false reports. A good lint costs as much as the rule, and a noisy
one gets turned off. As a stage of the prototype it is useful.

**A separate handle type.** `sql.Transaction` in place of `SqlitePool` would make the wrong
variable easier to see. A function could demand a transaction. But a type alone does not stop
anyone from keeping the value, and helpers have to change.

**Use `Send`.** A handle that is tied to its task, passed to a block marked `& Send`,
cannot leave today. The block then cannot change a variable of its caller, and children
cannot use the transaction. Wisps needs the first and the shared connections RFC promises
the second.

**Lifetimes in signatures**, as in Rust. They can express much more, including which part
belongs to which owner. Every helper that returns such a part would have to say so. Finch
does not need them for memory safety.

## Prior art

| Language | How it stops a value from leaving | Lesson |
| --- | --- | --- |
| **OCaml at Jane Street** | [`with_file`](https://blog.janestreet.com/oxidizing-ocaml-locality/) takes `f:(File_descr.t @ local -> 'a)`. "...the callback must promise not to stash away the file descriptor." | Our design, on the same place in the type. [Inference stops at file borders](https://oxcaml.org/documentation/stack-allocation/intro/), so signatures there need marks. Finch exports summaries. |
| **Rust** | A block that must accept [every lifetime](https://doc.rust-lang.org/nomicon/hrtb.html) cannot return the reference | Exact, but visible. sqlx's [`transaction`](https://docs.rs/sqlx/latest/sqlx/trait.Connection.html#method.transaction) needs `for<'c>` and a boxed future. |
| **Swift** | [`~Escapable`](https://github.com/swiftlang/swift-evolution/blob/main/proposals/0446-non-escapable.md) belongs to the type. Closures for `addTask` cannot capture such a value. | Generic code has to opt in, and child tasks started that way are excluded. |
| **C#** | A [`ref struct`](https://learn.microsoft.com/en-us/dotnet/csharp/language-reference/builtin-types/ref-struct) is a kind of type. [`scoped`](https://learn.microsoft.com/en-us/dotnet/csharp/language-reference/statements/declarations#scoped-ref) limits one parameter. | It has both. The type rule is strict: no lambdas, no arrays, and limits around `await`. |
| **Scala** | [Capture checking](https://docs.scala-lang.org/scala3/reference/experimental/capture-checking/basics.html) records in a type what a value uses. Its first example is a log file that leaves its block. | The most general answer, and still experimental |
| **Effekt** | [Functions that use a capability](https://effekt-lang.org/tour/captures) cannot be returned unless they are boxed, and the box names what it uses | The strict rule comes first and the exception is visible |
| **Koka** | A [scoped handler](https://github.com/koka-lang/koka/blob/dev/samples/handlers/named/file-scoped.kk) gives each file a type of its own that the result cannot mention | The trick of Rust, with types |
| **Kotlin** | [`callsInPlace`](https://kotlinlang.org/api/core/kotlin-stdlib/kotlin.contracts/-contract-builder/calls-in-place.html) says that a block runs only during the call. [Kotlin 1.3 did not verify contracts](https://kotlinlang.org/docs/whatsnew13.html). | It is about the block, not its argument. An unchecked promise is not enough. |
| **Java** | A [`ScopedValue`](https://docs.oracle.com/en/java/javase/25/docs/api/java.base/java/lang/ScopedValue.html) loses its binding at the end. [`fork`](https://docs.oracle.com/en/java/javase/25/docs/api/java.base/java/util/concurrent/StructuredTaskScope.html) fails if the scope is older than the binding. | The rule for outer scopes, checked at run time |

For transactions, most libraries rely on a check or on advice. Go returns
[`ErrTxDone`](https://pkg.go.dev/database/sql#pkg-variables) after the commit, which is what
our number does. PostgresNIO for Swift [says in a comment](https://github.com/vapor/postgres-nio/blob/main/Sources/PostgresNIO/Pool/PostgresClient.swift)
that the closure of `withConnection` "**must not** capture" the connection. Of these
three libraries, only sqlx has the compiler refuse it.

## Plan

1. **Prototype, not merged.** Read `lent` from the type, use it for the HTTP body, and mark
   the inner blocks of the SQL drivers. Then check the standard library, the examples and
   `finch-wisps`.
   **Go on only if no correct block is refused**, and if compile time does not visibly grow.
2. **HTTP body.** Land the word with this one use and delete the special case. The existing
   rejection tests must still pass.
3. **Scopes, wrappers and messages.** Add the rule for outer scopes, inheritance through
   wrappers, and the place where a helper stores the value.
4. **Transactions and pools.** Mark the first group in the table. Add a rejected and an
   accepted test for each row of the two lists above. Update the guide.
5. **`withCursor`**, then files and the rest, if the first uses went well.

Stopping after step 2 still leaves the compiler simpler. Nothing in the
[shared connections plan](shared-connections.md#plan) waits for any step.

## Unresolved questions

1. **Is this worth building now?** *Recommended: only the prototype.* It answers the
   question that decides everything else, and the number already protects programs.
2. **Is `lent` the right word?** *Recommended: yes.* The library's documentation already
   says "lends". `borrowed` suggests Rust's rules, and `scoped` is a Finch function.
3. **Do wrappers inherit the promise, or must they write it?** *Recommended: inherit.*
   Writing it is simpler to build, but then an ordinary application has to know the word.
4. **Must an implementation of a trait repeat it?** *Recommended: yes.* Its signature then
   tells the truth, and the error for a missing word is easy to understand.
5. **May a lent value go to an actor?** *Recommended: no, at first.* An actor often stores
   what it gets. This can be relaxed later without breaking programs.
6. **What if one implementation of a trait keeps the value, and is never used?**
   *Recommended: refuse it and name that implementation.* Checking only those that are used
   would need an analysis of the whole program.

## What was checked

**Ran**, with the `finchc` installed on macOS arm64, built on 22 December 2026 *before* the
number in `tx` landed. The small programs are not part of the repository.

- A cursor or HTTP body is refused when it is returned, put in an array of an outer
  variable, an enum or a closure, stored through a helper, or used by a returned stream.
- Helpers, generic functions, local structs and closures, `withPermit`, `withLock`,
  `withTimeout` and `withScope` are accepted.
- A wrapper that passes the body to its own block is refused. A named function is accepted
  if it keeps nothing.
- A trait implementation in an application caused an error in the library, across two
  packages.
- A kept `tx`, a returned `tx`, and a task on an outer scope all ran their statement on a
  SQLite pool and got `.ok`. With the number they should get an error.
- The table of false refusals and the small copy of the pattern.
- The tables of kept values and of call times, with the same compiler, in release mode and
  on one Mac. The call times are from two runs that agreed. The generated code shows the
  count going up before the call and down in the called function.

**Read only:** the ownership pass, the number in `stdlib/sql/session.finch`, the drivers and
`finch-wisps`. For other languages we read the linked pages and ran nothing.

**A guess until the prototype runs:** that the word on the inner blocks removes the false
refusals, that the cost in compile time is small, and every rule for lent values that tasks
share. Today no value is both lent and `Send`, except `tx`, which the compiler does not
know about.
