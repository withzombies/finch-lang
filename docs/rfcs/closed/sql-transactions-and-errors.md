# RFC — Transactions inside transactions, and the causes of SQL errors

**Status** — Accepted by Ryan on 24 December 2026 with the recommended answers, in the session that works on `wisp_orm`. Its authors wrote this RFC. **Implemented:** `.constraint(Violation)`, `.tryAgain`, `.lockTimeout`, blocks inside blocks with `outermost:`, `attempts:` and `withRollback`. The half for `wisp_orm` is in `finch-wisps`. The [guide](../../../guide/src/stdlib/sql-and-redis.md#transactions-inside-transactions) describes the result. *Today* describes Finch at `925013a7`. The two repairs that the text counts as given are on `main`: a block refuses to go on after the database has ended its transaction, and a savepoint has the connection to itself.

**Different from the text:** `beginTransaction` and `commitTransaction` have no default either, because a wrapper that forgot to forward the commit could report success for lost work. The block of `withRollback` receives a wrapper, `UndoneTransaction`, so the code under test has to accept any `SqlExecutor`. MariaDB's 1020 is `.tryAgain`, and MySQL's 3572 is `.lockTimeout`.

**Changed since it was written:** a second `beginTransaction()` returns `.transaction` on SQLite too. `wisp_orm` has its own part of this work, which is in `crates/wisp_orm/rfcs/0004-transactions-and-errors.md` of `finch-wisps`. Links to `finch-wisps` are given as paths there.

## Summary

1. **`withTransaction` inside `withTransaction` becomes a savepoint.** A function can ask for "all or nothing" without knowing its caller. `outermost: true` insists on a real commit.
2. **`SqlError.tryAgain`** means a conflict that a repeat resolves, such as a deadlock. `withTransaction(db, attempts: 3)` repeats the block, only if asked. A lock that did not become free in time is `.lockTimeout`, and is not repeated.
3. **`SqlError.constraint` holds a `Violation`**: which sort, and which index or columns, as far as the database tells.
4. **`wisp_orm` turns that into a message beside a field**, on insert and on update, and its functions of several statements stop asking callers to wrap them.

```finch,ignore
let saved = account.save(db).unlessTaken([Account.byName().taken()]).orAbort()?
// inside: .err(Refused.fields([FieldError(field: "name", code: "taken", message: "is taken")]))
```

No hooks after a commit, no isolation levels and no typed row locks. The reasons are below.

## Motivation

**A function that needs a transaction cannot start one.** The caller may have one, and then it fails: `BEGIN failed: … a transaction is already open on this connection`. So comments ask the caller to wrap `insertAll` (model.finch:97 (`crates/wisp_orm/src/model.finch` in `finch-wisps`)), `upsertAll` (upsert.finch:27 (`crates/wisp_orm/src/upsert.finch` in `finch-wisps`)) and `ManyToMany.set` (relations.finch:243 (`crates/wisp_orm/src/relations.finch` in `finch-wisps`)). Nothing checks it. Run today with 700 rows, of which number 651 breaks a key: `insertAll` answers with an error, and 500 rows stay. `Timetable.tick` does start a transaction (timetable.finch:73 (`crates/wisp_queue/src/timetable.finch` in `finch-wisps`)), so it cannot be called inside one.

**Savepoints exist only on SQLite.** `SqliteDb.withSavepoint(name)` works on one connection, not through a pool, and PostgreSQL and MySQL have nothing. As installed it also loses data, because other tasks can use the connection meanwhile (issue 19 (`finch-issues/README.md` in `finch-wisps`)). Two tasks of one transaction used a savepoint each. Task 1 failed and task 2 answered `.ok`. **The row reported as saved was gone in every run.** Whether the row of the failed task was left depends on which task begins first: in 10 of 12 runs of the program there the table was empty. That is being repaired. It shows what the rule for inner blocks must be on every database.

**"Try again" cannot be told from other errors.** A deadlock is `.transaction("deadlock detected (SQLSTATE 40P01)")`. A lock that was not free on SQLite is `.server("database is locked (SQLite error 5)")`, or `.transaction("BEGIN failed: server error: database is locked …")`. Whoever wants to repeat has to search English text.

**Nor which constraint it was.** So on an insert, programs use `insertUnlessTaken` and get a Boolean. For `save` and `update` there is nothing: somebody who changes a name to one that is taken gets a 409 without a field.

## Part 1: the standard library

### Blocks inside blocks

```finch,ignore
sql.withTransaction(db) { tx in
    order.insert(tx)?
    let invoiced = sql.withTransaction(tx) { inner in invoice(inner, order) }   // a savepoint
    if let why = invoiced.err() { note(tx, order, why)? }                       // the order stays
    return .ok(())
}
```

- `.ok` keeps the work of the inner block as part of the outer one. `.err` undoes only the inner block. What it returned is its answer, so nothing is undone in silence. `finch lint` already warns if a `Result` is dropped.
- **The rule is that of the repaired `withSavepoint`:** while the inner block runs, only its own argument reaches the database. The `tx` around it answers `.transaction` inside the block, as `db` does today. Other tasks that hold `tx` wait. So two tasks may each open a block on the same `tx`, and they take turns.
- **`outermost: true`** answers `.transaction`, and does not run the block, if there is a transaction already. Use it if something outside the database follows the commit, such as ringing a bell or sending mail.
- If the database ended the whole transaction, the inner block cannot save it. All later statements and the commit are refused then (`TransactionWatch`). The refusal should have the case of its cause: after a swallowed deadlock the commit is `.tryAgain`, not `.transaction`.

`SqliteDb.withSavepoint` goes once this exists, since this replaces it.

### What remains to be done

The repair changes `connections.Turns.hold`, which all drivers share, so the hard part is done with it. What remains is to number the blocks and to send the right words:

| Part of `SqlExecutor` | |
| --- | --- |
| `func transactionDepth() -> Int` | New, **without a default**. 0 outside a transaction. `pinned` in a transaction hands out a connection that is one deeper. It replaces the `needsTransaction` of the first repair |
| `beginTransaction`, `commitTransaction` | At depth 0 as today. Below it `SAVEPOINT finch_<depth>` and `RELEASE SAVEPOINT finch_<depth>` |
| `func rollbackTransaction()` | New. `ROLLBACK`, or `ROLLBACK TO SAVEPOINT` and then `RELEASE` |
| `sql.withTransaction` | Calls these three at any depth. Gets `outermost:` |

- The depth must be in the name. MySQL deletes an older savepoint of the same name, SQLite and PostgreSQL keep both. Run on MySQL.
- There is no default for the depth because a program can wrap an executor, as `Meter` and folio's `Turns` do. A wrapper with a wrong depth would send `BEGIN` inside a transaction. A missing method does not compile.
- `ROLLBACK TO` also has to work on PostgreSQL after a failed statement. That is what it is for, so the refusals must let it through.

### Errors that say "try again"

```finch,ignore
case tryAgain(String)       // new in SqlError: a conflict. The transaction must start again
case lockTimeout(String)    // new: somebody else kept a lock for the whole wait
```

| Database | `.tryAgain` | `.lockTimeout` |
| --- | --- | --- |
| PostgreSQL | 40001, 40P01, also when `COMMIT` reports it | 55P03 |
| MySQL | 1213, and 1020 in MariaDB: the row has changed since the transaction read it | 1205, and 3572 for `NOWAIT` |
| SQLite | 517, `BUSY_SNAPSHOT`: another connection wrote after this one had read | Every other `BUSY` (5) and `LOCKED` (6) |

**These are two promises.** After a deadlock the database has already chosen who goes first, so a repeat usually succeeds at once. After a lock timeout nothing has changed: the other one still has the lock. Each attempt could wait the full time again, by default 50 s on MySQL (from memory) and 5 s in a SQLite pool, and keep its own locks meanwhile. So `attempts:` never repeats `.lockTimeout`. Whoever knows better can match on it.

**Neither case says whether the transaction is still open.** That differs: MySQL [undoes all of it after 1213 and only the statement after 1205](https://dev.mysql.com/doc/refman/8.4/en/innodb-error-handling.html), unless the server is set otherwise. So nobody concludes it from the error. The driver asks the connection, as `TransactionWatch` does: SQLite's library, PostgreSQL's status after each reply, MySQL's flags. If a transaction is open, `withTransaction` sends the `ROLLBACK`. If not, it sends nothing, and later statements are refused.

`BEGIN failed:` and `COMMIT failed:` keep the case of their cause. In particular **a connection that breaks during `COMMIT` becomes `.connection`** with the text "the work may or may not be stored". It is never `.tryAgain`: repeating could do everything twice. `.busy`, no free connection in the pool, stays as it is and is not repeated either.

```finch,ignore
let left = sql.withTransaction(db, attempts: 3) { tx in take(tx, item) }?
```

It runs the block again from the start after `.tryAgain`, at most three times in all, with a short random pause.

- **It is always asked for.** The default is one attempt.
- **It is always the outermost.** PostgreSQL says to [retry the complete transaction](https://www.postgresql.org/docs/current/mvcc-serialization-failure-handling.html). Repeating an inner block under `REPEATABLE READ` gave the same error again. MySQL has thrown the outer work away.
- **The block is `& Send`,** so it cannot write to a `var` around it. A list that would be filled twice does not compile (run, with a function of the same type):

```text
error[E0422]: cannot write to captured `var ids` from a closure that runs on another task
```

- The compiler cannot stop a block from sending mail, calling an actor or changing an object. The documentation says so in its first sentence. Return what is needed, and act on it after the call.
- With `mapError:`, an error type of your own needs a second closure, `tryAgainAfter: (E) -> Bool`, because Finch cannot look into it.

### Which constraint

```finch,ignore
case constraint(Violation)      // was constraint(String)

pub struct Violation: Equatable, Debug {
    pub let sort: Sort          // unique, foreignKey, notNull, check, other
    pub let table: String?
    pub let name: String?       // of the constraint or index
    pub let columns: [String]   // empty if the database does not say
    pub let text: String        // for a log. It can hold values that somebody sent
}
```

What each database told, run on SQLite 3.54, PostgreSQL 17 and MySQL 8.4:

| | SQLite | PostgreSQL | MySQL |
| --- | --- | --- | --- |
| Sort | From the [extended code](https://sqlite.org/rescode.html), which the runtime cuts off today | SQLSTATE | Error number |
| Unique | **Columns**, no name. For an index on an expression the name, no columns | **Name** and table | **Name**, and table since 8.0 |
| Not null | Table and column | Table and column | Column |
| Check | Name | Name and table | Name |
| Foreign key | **Nothing**, only that it was one | Name and table | Name, table, columns |
| Where it stands | In the text | In [fields of their own](https://www.postgresql.org/docs/current/protocol-error-fields.html), which `parseErrorResponse` skips | In the text |

- **MySQL translates its messages** if the server is set so: `Doppelter Eintrag 'ada' für Schlüssel 'accounts.name_index'`. So take the sort from the number and the index from the last text in quotes, never from the words. The value comes before it in all four languages tried (English, German, French, Japanese).
- MySQL's 1364, "Field 'name' doesn't have a default value", is `.server` today and should be a `notNull`.
- PostgreSQL also has a detail, `Key (name)=(ada) already exists`. Do not take columns from it. It is translated too and holds the value.
- A deferred constraint that fails at `COMMIT` is a `Violation` as well.

### Tests that leave nothing behind

`sql.withRollback(db) { tx in … }` runs a block, always undoes it and returns its answer. The code under test may call `withTransaction`, which nests. Inside, `outermost: true` and `attempts:` count from this block, or nobody could test code that uses them. That is the only reason why it has to be in the library.

It suits tests of an application's queries on PostgreSQL or MySQL. It does not suit everything:

- All of it is one connection, so locks, deadlocks and parallel requests cannot be tested.
- Numbers that the database counts up go on counting. A deferred constraint is never checked. `CREATE TABLE` on MySQL commits.

**It does not remove the 35 lines that five test files copy.** Those files test migrations and four servers that start at once, so they need tables of their own and several connections. They need an empty database for each test. `CREATE DATABASE` took 4 to 8 ms on PostgreSQL and under 1 ms on MySQL, both in memory. That, and finding the servers, belongs in the RFC "Tests against real databases". For SQLite a new `:memory:` database is simpler than either.

## Part 2: `wisp_orm`

The other half is in `finch-wisps`. There `unlessTaken` turns a `Violation` into a message beside a field, and `insertAll`, `upsertAll`, `attach`, `detach` and `set` open a block of their own.

## What is left out, and why

- **Hooks after the commit.** `withTransaction` returns when the work is stored, so the next line is the hook. folio does that: `if result.isOk { journal.beacon.ring() }` (journal.finch:83 (`apps/folio/src/storage/journal.finch` in `finch-wisps`)). `outermost: true` makes it right. A function deeper inside returns what should happen, and jobs are rows that commit with the rest. In Django, hooks [never run in a `TestCase`](https://docs.djangoproject.com/en/stable/topics/db/transactions/), and a helper exists to work around that.
- **Isolation levels.** Nobody here has asked for one. On PostgreSQL, `SET TRANSACTION ISOLATION LEVEL …` works as the first statement of a block. MySQL refuses that and wants it before `BEGIN`, which works through `db.pinned`. Both were run. An export that must see one moment is the likely first user, and then `isolation:` can be added beside `outermost:`.
- **Typed row locks.** Most races need none: `update` with a filter answers with the number of rows, as `Timetable.tick` uses it. `Sql` can send `FOR UPDATE`. The one place found that needs a lock is inside the package.

## Drawbacks

- **`.constraint(Violation)` is a breaking change of its own.** Code that builds `.constraint("…")` or reads its text stops compiling, in every program with Finch's `sql` and not only here. `case .constraint(_)` goes on working. Here that means a few lines in upsert.finch (`crates/wisp_orm/src/upsert.finch` in `finch-wisps`) and one test of `wisp`.
- The new method of the trait breaks every executor that wraps another. A `match` that lists every `SqlError` needs two more cases.
- **An inner block costs two round trips.** An insert took about 0.4 ms in a transaction and 1.1 ms in a block of its own, on PostgreSQL and MySQL in containers. On SQLite it was 4 µs and 13 µs. Best of three runs with the prototype on a busy machine, so only the ratio counts.
- **Savepoints can hurt a large PostgreSQL.** GitLab [removed all of theirs](https://about.gitlab.com/blog/2021/09/29/why-we-spent-the-last-month-eliminating-postgresql-subtransactions): together with a long transaction they stalled its replicas. More than 64 in one transaction is slow as well. So there should be none that nobody asked for, and none in a loop.
- A function can forget `outermost:` and act before the work is stored.

## Rationale and alternatives

- **Do nothing.** Then every library function on top of `sql` needs a comment, and `ManyToMany.set` stays wrong.
- **The inner block joins the outer one**, as in Rails, Ecto and Spring. Then its error either undoes nothing, or spoils the outer block later. Both surprise people, see below.
- **A function `withSavepoint` beside `withTransaction`.** Whoever writes a library function does not know which one to call. That is the problem.
- **A second connection for the inner block**, Spring's `REQUIRES_NEW`. Its own page warns of deadlocks in the pool. Finch refuses the pool inside a block for that reason.
- **Repeat automatically.** A block may have sent something, and nobody would see why.
- **Look for the taken row after the error**, as `insertUnlessTaken` does on MySQL. PostgreSQL refuses the question in a spoiled transaction, and the row may be gone by then.

## Prior art

| System | What it does | What it teaches |
| --- | --- | --- |
| **Django** | [`atomic` nests by savepoints, `durable=True` insists on the outermost](https://docs.djangoproject.com/en/stable/topics/db/transactions/). "Avoid catching exceptions inside `atomic`!" | The same design. Exceptions make it easy to catch in the wrong place. Here the block returns its error |
| **Rails** | [An inner block joins](https://api.rubyonrails.org/classes/ActiveRecord/Transactions/ClassMethods.html). A `Rollback` raised in it "does not issue a ROLLBACK". `requires_new: true` nests | The safe one must be the default |
| **Laravel** | [`attempts: 5` repeats on a deadlock](https://laravel.com/docs/12.x/database). In a nested call it [passes the error up](https://raw.githubusercontent.com/laravel/framework/12.x/src/Illuminate/Database/Concerns/ManagesTransactions.php). Savepoints are named `trans2`, `trans3` | The same parameter. We refuse the nested one, so that nobody believes in it |
| **Ecto** | [An inner `transact` only runs its function, and its error aborts the outer one](https://ecto.hexdocs.pm/Ecto.Repo.html). [`unique_constraint`](https://ecto.hexdocs.pm/Ecto.Changeset.html) infers the name from table and field, or takes `:name` | The model for `taken`. As a value and not a step, it needs no changeset |
| **Ecto's sandbox** | [A transaction owned by each test](https://ecto-sql.hexdocs.pm/Ecto.Adapters.SQL.Sandbox.html). It warns of deadlocks with MySQL and of deferred constraints | Good for queries, not for everything |
| **Exposed** | [Joins, unless `useNestedTransactions`](https://www.jetbrains.com/help/exposed/transactions.html). `maxAttempts` with delays | A global setting changes what a function means |
| **Spring** | [Three of its propagation modes](https://docs.spring.io/spring-framework/reference/data-access/transaction/declarative/tx-propagation.html): join, a new connection, savepoint. An inner error becomes `UnexpectedRollbackException` later | An error should come where it happened |
| **SQLAlchemy** | [`begin_nested`](https://docs.sqlalchemy.org/en/20/orm/session_transaction.html), and `join_transaction_mode="create_savepoint"` for tests | Tests need the commits of the program to nest |
| **Go** | [Asked for since 2014, still open](https://github.com/golang/go/issues/7898). Packages add it | If the library lacks it, everybody builds it |
| **sqlx** | [`constraint()`, `table()` and `kind()`](https://docs.rs/sqlx/latest/sqlx/error/trait.DatabaseError.html), names "only populated by the Postgres driver" | A field that is often empty must say so. MySQL's name can be had |

## Verification

- After each error of the table, whether a transaction is open is what the connection says. `.lockTimeout` runs the block once.
- On all three databases: three levels, of which the middle one fails; a block after a failed statement; many tasks that open blocks on one `tx`; cancellation inside an inner block; the outer `tx` used inside.
- The test kit of `connections` with blocks in blocks. A result where a block says `.ok` and its work is missing stops the whole proposal.
- A connection cut during `COMMIT` is never repeated. A real deadlock with `attempts: 3`, and one inside an inner block that is swallowed. On MySQL nothing may be stored after that.
- Each sort of constraint, on insert, update and delete, and on MySQL in two languages. A value that contains `' for key 'x.y'` must not fool it.
- `set` from two tasks at once leaves the tags of one.

## Plan

1. *Library, a breaking change that lands alone:* `.constraint(String)` becomes `.constraint(Violation)`, filled by each driver. The runtime passes on SQLite's extended code. The release notes name it, and `Violation.text` holds what the text was.
2. *`wisp_orm`:* `Key.taken`, `Key.index` and `unlessTaken`. Useful without the rest.
3. *Library:* `.tryAgain` and `.lockTimeout`, and the cases of errors at `BEGIN` and `COMMIT`. *`wisp`:* 503.
4. *Library, after the two repairs:* depth, savepoints in every driver, `outermost:`, and `withSavepoint` goes.
5. *`wisp_orm`:* `insertAll` and the others wrap themselves, and `set` locks. The lock can come first.
6. *Library:* `attempts:`, then `withRollback`.

## Unresolved questions

1. **Does `withTransaction` nest unless told otherwise?** Recommended: yes. Only then can a library function use it.
2. **Is a lock timeout a case of its own, which `attempts:` never repeats?** Recommended: yes. A repeat resolves a conflict, but only adds another full wait to a lock that somebody keeps.
3. **Are repeated blocks limited to `& Send`?** Recommended: yes, although a block then cannot use an `Atomic` around it directly, only one inside an object.
4. **Does `withRollback` go into the library?** Recommended: yes, as the last step, and only for tests.

## Future possibilities

`isolation:` when a program needs it. A message for a foreign key, where the database names it. With `static let` constants, `Account.byName` could lose its parentheses.

## What was checked

- **Run today:** the 500 rows that stay, the lost row with `withSavepoint` (the caller ran the program of issue 19 twelve times), the error of a nested transaction, all errors in the table, two calls of `set` at once with the same SQL written by hand, isolation levels, and that a serialization failure can arrive at `COMMIT`.
- **Run as a prototype**, in a wrapper around the real pools: the rules for blocks on three databases, 20 tasks that each open a block on one `tx` while 20 others use it, `outermost:`, `attempts:` with real deadlocks, `mapError:`, `withRollback`, and `insertAll` in a block (SQLite). `taken` and `unlessTaken` in a copy of `wisp_orm`, for insert, `save`, `update` and the primary key on all three. The prototype reads the text of errors, which the real one should not.
- **Read:** the linked pages, through a tool that answers questions about them, so check a quote before using it elsewhere. The branch `wip/fix-sql` as it was that day, without the repair of `withSavepoint`, which is described here as the Finch team told it.
- **Not tried:** the repaired `withSavepoint`, cancellation inside an inner block, a connection cut during `COMMIT`, MariaDB, 55P03, 1205, `Key.index`, and SQLite's extended codes through the runtime. The prototype still repeated lock timeouts.
