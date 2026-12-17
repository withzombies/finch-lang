# Time & Duration

```finch
import time
```

The `time` module provides `Duration`, an immutable, non-negative value type for representing elapsed time, timeouts, retry backoffs, and rate-limiter intervals without unit confusion.

> **Guide:** See [Green Threads, `par let`, and Scoped Tasks](../green-threads.md) for examples using timeouts and sleeps in concurrent code.

---

## `Duration`

```finch
pub struct Duration: Equatable, Hashable, Debug, Encode, Decode {
    pub let millis: Int
}
```

- **Value semantics**: Immutable `struct` (`Send`, `Equatable`, `Hashable`, `Comparable`, `Default`, `Display`, `Debug`, `Encode`, `Decode`).
- **`onExit` safety**: All arithmetic, conversion, and comparison methods are pure value operations and safe inside `onExit` and `Drop.drop()`.

### Constructors

| Member | Signature | Description |
| :--- | :--- | :--- |
| `zero` | `pub static func zero() -> Duration` | Zero-length duration (`0 ms`). |
| `milliseconds` | `pub static func milliseconds(_ ms: Int) -> Duration` | Creates a duration from milliseconds (clamped at `0` for negative values). |
| `seconds` | `pub static func seconds(_ secs: Int) -> Duration` | Creates a duration from whole seconds (`secs * 1_000 ms`). |
| `minutes` | `pub static func minutes(_ mins: Int) -> Duration` | Creates a duration from whole minutes (`mins * 60_000 ms`). |
| `hours` | `pub static func hours(_ hrs: Int) -> Duration` | Creates a duration from whole hours (`hrs * 3_600_000 ms`). |

### Inspection, Arithmetic & Conversions

| Method | Signature | Description |
| :--- | :--- | :--- |
| `isZero` | `pub func isZero() -> Bool` | `true` when the duration is zero. |
| `asMilliseconds` | `pub func asMilliseconds() -> Int` | Total duration in whole milliseconds (ready to pass to [`tasks.sleep(milliseconds:)`](tasks.md#taskssleep) or [`tasks.withTimeout(milliseconds:_:)`](tasks.md#taskswithtimeout)). |
| `asSeconds` | `pub func asSeconds() -> Int` | Whole seconds component (truncated toward zero). |
| `adding` | `pub func adding(_ other: Duration) -> Duration` | Sum of two durations. |
| `subtractingClamped` | `pub func subtractingClamped(_ other: Duration) -> Duration` | Difference clamped at `Duration.zero()` (never negative). |
| `scaled` | `pub func scaled(by factor: Int) -> Duration` | Multiplies the duration by a non-negative integer factor (`Duration.zero()` if `factor <= 0`). |
| `compare` | `func compare(to other: Duration) -> Ordering` | `Comparable` conformance ordering shorter durations before longer ones. |

---

## Usage with `tasks` and Codecs

```finch,no_run
import time
import tasks
import Json

# func demo() -> Result<Void, JsonError> {
let base = Duration.milliseconds(250)
let backoff = base.scaled(by: 4)          // 1 second
let budget = Duration.seconds(5)
let remaining = budget.subtractingClamped(backoff)

assert(backoff == Duration.seconds(1))
assert(remaining == Duration.seconds(4))

// Use directly with tasks timers:
tasks.sleep(milliseconds: backoff.asMilliseconds())

// Serialize cleanly with Json:
let encoded = Json.encode(budget)?
let decoded: Duration = Json.decode(encoded)?
assert(decoded == budget)
# return .ok(())
# }
```
