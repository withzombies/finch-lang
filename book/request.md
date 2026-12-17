# One request, two tasks

A report endpoint needs a database lookup and a score computed from the
request. They can overlap. The lookup can fail or return no history,
so it uses [a result with an optional payload](errors.md).

For this example, the endpoint validates at most one million samples
before calling `report`. Each sample and each stored historical score
is between −1,000,000 and 1,000,000 inclusive. These are application
limits. Every partial sum has magnitude at most 1,000,000,000,000.
Adding history raises that bound to 1,000,001,000,000, well within
a signed 64-bit `Int`.

```finch
enum Report {
    case missing
    case ready(Int)
}

func report(for id: Int, samples: [Int], pool: Pool)
    -> Result<Report, DbError> {
    par let history = pool.previousScore(for: id)?
    par let score = sum(samples)

    guard let history else { return .ok(.missing) }
    return .ok(.ready(history + score))
}
```

The caller writes `report(for: 7, samples: [5, 7], pool: db)`.
Assume the [sequential sum](closures.md#same-task-same-variable)
and a shareable pool whose
`previousScore(for:)` returns `Result<Int?, DbError>`. The pool owns
the checkout inside this helper. The integer result keeps no alias.
Releasing the helper's last reference starts return or retirement
before publishing the result.

The first declaration starts a child. The second starts another without
waiting for the database. The guard is the first read of `history`.
It joins the lookup and shadows the optional binding with an `Int`.
If the database returns 30, reading `score` joins the computation and
the caller receives `.ok(.ready(42))`.

| Event | What the caller observes |
| --- | --- |
| No history | The scope cancels unfinished scoring, joins it, and returns `.ok(.missing)`. |
| Database error | The scope immediately requests cancellation of unfinished scoring. The handler returns `.err(reason)` after cleanup. |
| Client disconnect | Cancellation wakes the parked query. Releasing the last reference starts return or retirement. |
| A request parks | Its worker can serve another request. |

For unrestricted input, use [checked addition](everyday.md#recovering-from-overflow)
for each step and the final addition. A missing history can cancel
scoring too late to prevent an ordinary overflow trap. If missing
history takes priority over a range error, keep the scoring result
as data and inspect it after the guard.

A blocking foreign driver needs the [foreign call path](ffi.md). A
deadline requests cancellation. It cannot force an arbitrary driver to
return.

**Reject** sharing one checked-out connection between two children.

```finch
let connection = pool.checkout()?
par let a = connection.previousScore(for: first)?
par let b = connection.previousScore(for: second)?
return .ok((a, b))
```

A [checked-out connection](sync.md#checking-out-a-connection) is a
task-local class. Keeping aliases on the same task is legal. For
parallel requests, use a pool operation per child. For one transaction,
issue the queries sequentially through the same connection.
