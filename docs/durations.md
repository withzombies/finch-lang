# Moving from numbers to durations

Every time limit, pause and interval in the standard library is now a `time.Duration`. The
old forms with a number of milliseconds are gone, so an old call does not compile. This page
says what each one became and how to change a program.

```finch
import tasks
import time

func main() {
    tasks.sleep(time.Duration.milliseconds(250))
}
```

## Three rules

- **The type has the unit.** Write `time.Duration.milliseconds(250)`, `.seconds(5)`,
  `.minutes(1)` or `.hours(1)` with the type in front, and add `import time`. After that
  import, `Duration.seconds(5)` works too.
- **Zero means that no time is left.** The call expires at once, looks once or does not wait.
- **`nil` means no limit.** Only the arguments marked *optional* below accept it. A limit goes
  there as `.some(time.Duration.seconds(30))`.

A `Duration` cannot be negative. The factories turn a negative number into zero.

## Let the script do most of it

```sh
python3 scripts/migrate-durations.py --check path/to/project   # only list the changes
python3 scripts/migrate-durations.py path/to/project
```

It changes `.finch` files, Finch code in Markdown and Finch programs in Rust strings, and adds
the import. Commit your work first. Running it again changes nothing. It prints a line such as
`src/fetch.finch:12: 0 meant no limit` for each place that needs you. Read those first:

- A value that can be 0 where 0 meant *no limit*. Pass `nil` or leave the call out instead.
- A type of your own that implements `HostResolver` or `FileWatcher`. Its declaration changes,
  and its body needs your change.
- A function of your own with the name and label of a library function. The script leaves it.

Your own functions can keep their numbers. The script wraps the value at the library call.

## What each call became

| Before | Now | 0 before |
| --- | --- | --- |
| `tasks.sleep(milliseconds: 250)` | `tasks.sleep(limit)` | |
| `tasks.withTimeout(milliseconds: 250) { }` | `tasks.withTimeout(limit) { }` | |
| `tasks.remainingMilliseconds()`, an `Int?` | `tasks.remainingTime()`, a `Duration?` | |
| `tasks.retry(attempts:, delayMs:)` | `tasks.retry(attempts:, delay:)` | |
| `RetryPolicy(maxAttempts:, delayMs:)`, `.fixed(attempts:, delayMs:)` | `delay:` | |
| `gate.withPermit(waitingAtMost: 50)` | `waitingAtMost: limit` | |
| `stream.batched(size:, flushAfterMs:)` | `flushAfter:` | No limit. Leave the argument out. |
| `Socket.connect(host:, port:, timeoutMs:)` | `timeout:` | |
| `pool.waitingAtMost(milliseconds:)`, `openingAtMost`, `replacingAfter`, `pingingAfterIdle` | The same name, without a label | |
| `connections.checkDriver(..., withinMilliseconds:)` | `within:` | |
| `Command.timeoutMs(500)` | `Command.timeout(limit)` | No limit. Leave the call out. |
| `child.waitWithTimeout(timeoutMs:)` | `child.waitWithTimeout(limit)` | |
| `process.pipeline(..., timeoutMs:)` | `timeout:`, optional | No limit. Use `nil`. |
| `ProcessError.timedOut(ms)` | `timedOut(limit)` holds a `Duration` | |
| `Request.withTimeoutMs(5000)` | `Request.withTimeout(limit)` | No limit. Use `withoutTimeout()`. |
| `Request.timeoutMs` | `Request.timeout`, optional | No limit. Compare with `nil`. |
| `http.Server.bind(..., graceMs:, dropWithinMs:)` | `grace:` and `dropWithin:` | |
| `http.Server.bind(..., readTimeoutMs:, bodyTimeoutMs:, writeTimeoutMs:)` | `readTimeout:`, `bodyTimeout:` and `writeTimeout:`, all optional | No limit. Use `nil`. Zero is an error. |
| `withRetries(maxAttempts:, delayMs:)`, `resilientClient`, `RetryingTransport` | `delay:` | |
| `websocket.Options(timeoutMs:)` | `timeout:` | |
| `websocket.AcceptOptions(pingIntervalMs:)` | `pingInterval:`, optional | No pings. Use `nil`. Zero is an error. |
| `dns.lookup(_, timeoutMs:)`, `HostResolver.lookup`, `DnsClient.query` | `timeout:` | |
| `watch.watchOnce(_, timeoutMs:)`, `poll(timeoutMs:)` | `timeout:` | |
| `watch.batches`, `eventStream`, `watchPull` with `pollIntervalMs:` | `pollInterval:` | |
| `redis` `setEx(_, value:, seconds:)`, `advanceClock(seconds:)` | `expiringAfter:`, `advanceClock(by:)` | |
| `connections.relayWire(_, _, silenceMs:)` | `silence:` | |
| `Duration.zero()` | `Duration.zero`, a constant | |
| `fmt.durationMs(1850)` | `fmt.duration(value)` | |
| `elapsedMillis()` and `elapsedMillis(since:)` in `log` and `trace` | `elapsed()` and `elapsed(since:)`, a `Duration` | |
| `CompletedSpan.durationMillis()` | `CompletedSpan.duration()` | |

## What to check in texts, data and on the wire

- **A `Duration` in a text prints its unit.** `f"{limit}"` gives `50ms`, where a number gave `50`.
  So `f"{limit} ms"` still compiles and now prints `50ms ms`. The script lists the places it
  knows: the limit in `ProcessError.timedOut` and `waitLimit` of a pool.

- **JSON of a `RetryPolicy`** has the field `delay` in place of `delayMs`. The value is a
  `Duration` as the `time` module encodes it.
- **`setEx` sends `PSETEX`** with milliseconds in place of `SETEX`, so half a second is no longer
  rounded.

## What stays a number

Points in time and calendar steps in `datetime`, the modification time of a file, the
microseconds that `log` and `trace` record, and the `ttl` of a DNS record. A `Duration` counts
whole milliseconds, so it would round a microsecond. To use a number, call
`value.asMilliseconds()`.
