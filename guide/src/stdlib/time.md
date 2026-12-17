# Time, Duration & Calendar (`time` & `datetime`)

```finch
import time
import datetime
```

The `time` module provides `Duration`, an immutable, non-negative value type for representing elapsed time, timeouts, retry backoffs, and rate-limiter intervals without unit confusion.

The `datetime` module provides a Jiff-inspired, **misuse-proof** calendar and time-zone API that separates physical UTC instants (`Instant`) from zoneless civil wall-clock values (`CivilDate`, `CivilTime`, `CivilDateTime`), calendar spans (`Span`), and IANA time-zone-aware instants (`Zoned`, backed by a pure-Finch RFC 8536 `TZif` v1/v2/v3 parser and RFC 9557 IXDTF formatting).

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
import json

# func demo() -> Result<Void, JsonError> {
let base = Duration.milliseconds(250)
let backoff = base.scaled(by: 4)          // 1 second
let budget = Duration.seconds(5)
let remaining = budget.subtractingClamped(backoff)

assert(backoff == Duration.seconds(1))
assert(remaining == Duration.seconds(4))

// Use directly with tasks timers:
tasks.sleep(milliseconds: backoff.asMilliseconds())

// Serialize cleanly with json:
let encoded = json.encode(budget)?
let decoded: Duration = json.decode(encoded)?
assert(decoded == budget)
# return .ok(())
# }
```

---

## Misuse-Proof Date, Time & Time Zones (`import datetime`)

`datetime` prevents accidental mixing of physical timestamps and wall-clock dates by construction: `Instant` cannot be formatted or incremented by calendar months without first projecting into an explicit `TimeZone` via `.inZone(_:)`.

| Type / Trait | Role | Key APIs |
| :--- | :--- | :--- |
| `Clock: Send` | Injectable time source | `SystemClock` (OS UTC + local IANA zone), `FixedClock` (deterministic testing), `nowZoned(using:)` |
| `Instant` | Physical UTC timeline (`epochSeconds`, normalized `nanosecond: 0...999_999_999`) | `Instant.now()`, `fromEpochSeconds`, `fromEpochMillis`, `parseRfc3339`, `toRfc3339()`, `inZone(_:)` |
| `CivilDate` | Zoneless Gregorian date (`year`, `month`, `day`) | `CivilDate.of(year:month:day:)`, `parseIso`, `weekday()`, `isoWeek()`, `addingMonths(_:overflow:)` (`.constrain` / `.reject`), `atTime(_:)` |
| `CivilTime` / `CivilDateTime` | Zoneless wall-clock time / date+time | `CivilTime.of(hour:minute:second:nanosecond:)`, `CivilDateTime.parseIso`, `.inZone(_:disambiguation:)` |
| `Span` | Calendar + clock duration (`years`, `months`, `days`, `hours`, `minutes`, `seconds`, `nanoseconds`) | Fluent builders (`Span.days(2)`, `.withHours(3)`, `.negated()`) |
| `UtcOffset` & `TimeZone` | Fixed offsets and full IANA zones via pure-Finch RFC 8536 `TZif` + POSIX footer parser | `TimeZone.utc()`, `TimeZone.fixed(_:)`, `TimeZone.system()`, `TimeZone.iana("America/New_York")`, `Disambiguation` (`.compatible`, `.earlier`, `.later`, `.reject`) |
| `Zoned` | Time-zone-aware timestamp (`instant`, `zone`, `civil`, `offset`) | `Zoned.now()`, `Zoned.nowIn(_:)`, `withZoneSameInstant(_:)`, `addingSpan(_:)`, `toRfc3339()`, `toRfc9557()`, `Zoned.parseRfc9557(_:)` |

```finch
import datetime

func formatMeeting() -> Result<String, datetime.DateTimeError> {
    let date = datetime.CivilDate.of(year: 2026, month: 3, day: 8)?
    let time = datetime.CivilTime.of(hour: 2, minute: 30, second: 0)?
    let wall = date.atTime(time)
    let ny = datetime.TimeZone.iana("America/New_York")?

    // 2026-03-08T02:30:00 falls inside the US spring-forward DST gap:
    // `.reject` reports `.skippedLocalTime`, while `.compatible` shifts forward to 03:30-04:00.
    let shifted = wall.inZone(ny, disambiguation: .compatible)?
    return .ok(shifted.toRfc9557())
}
```
