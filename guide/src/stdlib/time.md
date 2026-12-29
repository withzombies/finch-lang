# Time, Duration & Calendar (`time` & `datetime`)

[API reference](../api/index.md) · [`time`](../api/time.md) · [`datetime`](../api/datetime.md)

Use `time.Duration` for elapsed time, such as a retry delay. Use
`datetime.Instant` to record when an event happened. For a recurring
meeting at the same local hour, choose a calendar date, a time and a
time zone. A calendar day can take 23 or 25 hours across a clock change.

---

## `Duration`

`Duration` is an immutable, shareable value. Its read-only `millis` field
counts whole milliseconds from zero through `Int.max`. A negative number of
units is a mistake, and the program stops and names the line that made it:

```text
finch runtime trap: a time.Duration cannot be negative, but received -5. Write n.max(0) for at least zero at main.finch:4:5
```

The time left until a deadline is negative once the deadline has passed. A
server must not stop then, so ask for at least zero:

```finch
import time

func left(until deadline: Int, now: Int) -> Duration {
    Duration.milliseconds((deadline - now).max(0))
}

func main() {
    precondition(left(until: 500, now: 200) == Duration.milliseconds(300))
    precondition(left(until: 500, now: 700).isZero())
}
```

**Reject** a constant that is negative. The error `E0405` is at the number.

```finch,compile_fail
import tasks
import time

let pause = time.Duration.seconds(-1)

func main() { tasks.sleep(pause) }
```

Multiplication and addition trap on overflow.
For a delay read from a file, check the product before constructing it.

```finch
import time

func delay(seconds: Int) -> Duration? {
    if seconds < 0 { return nil }
    guard let ms = seconds.checkedMultiply(1_000) else { return nil }
    return .some(Duration.milliseconds(ms))
}

func main() {
    precondition(delay(seconds: 3) == .some(Duration.seconds(3)))
    precondition(delay(seconds: Int.max) == nil)
}
```

`Duration` implements `Equatable`, `Hashable`, `Comparable`,
`Display`, `Debug`, `Encode` and `Decode`.

**Reject** direct construction. The initializer is private (`E0364`)
to keep negative values out of the stored representation.

```finch,compile_fail
import time
let delay = Duration(millis: -1)
```

### Limits, pauses and intervals

Every time limit, pause and interval in the library is a `Duration`, so a
call names its unit. Zero means that no time is left. It never means that
there is no limit. Where a limit is optional, its type is `Duration?` and
`nil` means no limit.

```finch
import tasks
import time

let longest = time.Duration.seconds(2)

func answer(within limit: time.Duration = time.Duration.milliseconds(500)) -> Int? {
    tasks.withTimeout(limit) { () -> Result<Int, Never> in
        tasks.sleep(time.Duration.milliseconds(5))
        return .ok(42)
    }.ok()
}

func main() {
    precondition(answer() == .some(42))
    precondition(answer(within: longest) == .some(42))
    precondition(answer(within: time.Duration.zero()) == nil)
}
```

`zero`, `milliseconds`, `seconds`, `minutes` and `hours` with constant
arguments are constants themselves. Use them for a module `let`, a field
default or a default argument, as above. A constant that does not fit in
`Int` milliseconds is an error there.

**Reject** a plain number. The error suggests a unit.

```finch,compile_fail
import tasks
func main() { tasks.sleep(250) }
```

[Moving from numbers to durations](https://github.com/withzombies/finch-lang/blob/main/docs/durations.md)
lists what each older call became.

### Constructors

| Member | Signature | Description |
| :--- | :--- | :--- |
| `zero` | `static func zero() -> Duration` | Zero-length duration (`0 ms`). |
| `milliseconds` | `pub static func milliseconds(_ ms: Int) -> Duration` | Creates a duration from milliseconds. A negative number stops the program, here and in the other units. |
| `seconds` | `pub static func seconds(_ secs: Int) -> Duration` | Creates a duration from whole seconds (`secs * 1_000 ms`). |
| `minutes` | `pub static func minutes(_ mins: Int) -> Duration` | Creates a duration from whole minutes (`mins * 60_000 ms`). |
| `hours` | `pub static func hours(_ hrs: Int) -> Duration` | Creates a duration from whole hours (`hrs * 3_600_000 ms`). |

### Inspection, Arithmetic & Conversions

| Method | Signature | Description |
| :--- | :--- | :--- |
| `isZero` | `pub func isZero() -> Bool` | `true` when the duration is zero. |
| `asMilliseconds` | `pub func asMilliseconds() -> Int` | Total duration in whole milliseconds for a protocol or a file format that counts them. |
| `asSeconds` | `pub func asSeconds() -> Int` | Whole seconds component (truncated toward zero). |
| `adding` | `func adding(_ other: Duration) -> Duration` | Sum of two durations. `a + b` calls it. |
| `subtracting` | `func subtracting(_ other: Duration) -> Duration` | Difference of two durations. `a - b` calls it. Stops the program if `other` is longer, as the subtraction of a `UInt` does. |
| `subtractingClamped` | `pub func subtractingClamped(_ other: Duration) -> Duration` | Difference clamped at `Duration.zero()` (never negative). |
| `scaled` | `pub func scaled(by factor: Int) -> Duration` | Multiplies the duration by `factor`. A negative factor stops the program. |
| `compare` | `func compare(to other: Duration) -> Ordering` | `Comparable` conformance ordering shorter durations before longer ones. |

`Duration` implements [`Additive`](../traits-and-generics.md#arithmetic-operators),
so `+`, `-`, `+=` and `-=` work on two durations. A duration is never
negative: `a - b` stops the program when `b` is longer, and
`subtractingClamped` gives `Duration.zero()` instead. It implements `Zero`
too, so `waits.sum()` adds an array of them. There is no unary `-`
and no `*`. Durations times durations are not a duration, so three times a
duration is `scaled(by: 3)`.

### Measuring elapsed time

`time.elapsed()` returns the time since the program first asked for it. It never
goes back, not even when somebody sets the clock of the computer. A single result
means nothing. The difference between two of them is the time in between.

```finch
import time

func main() {
    let start = time.elapsed()
    var sum = 0
    for n in 0..<1_000 { sum += n }
    let took = time.elapsed().subtractingClamped(start)
    precondition(sum == 499_500 && took.millis >= 0)
}
```

A type that depends on time can take a clock as a parameter of the type
`(() -> time.Duration) & Send`. A program passes `time.elapsed`. A test passes a
closure and [moves the time itself](sync.md#a-test-that-does-not-wait).
Use [`datetime`](#dates-times-and-time-zones-import-datetime) for the time of day.

---

## Usage with `tasks` and Codecs

Pass the millisecond count to a [task timer](tasks.md#taskssleep).
The JSON representation of `Duration.seconds(5)` is `{"millis":5000}`.
Decoding rejects a missing, negative or non-integer count so a bad
configuration cannot silently disable a delay.

```finch
import time
import tasks
import json

func main() {
    let budget = Duration.seconds(5)
    let backoff = Duration.milliseconds(2).scaled(by: 4)
    tasks.sleep(backoff)
    precondition((budget - backoff).millis == 4_992)
    precondition(backoff + backoff == backoff.scaled(by: 2))
    precondition(backoff.subtractingClamped(budget).isZero())

    let valid: Result<Duration, JsonError> = json.decode("{\"millis\":5000}")
    let invalid: Result<Duration, JsonError> = json.decode("{\"millis\":-1}")
    precondition(valid == .ok(budget))
    precondition(invalid.isErr)
}
```

---

## Dates, times and time zones (`import datetime`)

An `Instant` stores signed seconds from the Unix epoch and a nanosecond
fraction from 0 through 999,999,999. A millisecond before the epoch is
second −1 plus 999,000,000 nanoseconds. Use `toEpochMillis()` to recover
the millisecond count. It returns `.err(.outOfRange(...))` if the result
cannot fit in `Int`.

| Type / Trait | Role | Key APIs |
| :--- | :--- | :--- |
| `Clock: Send` | Injectable time source | `SystemClock` (the operating system), `ManualClock` (a test moves it), `FixedClock` (one time and zone), `nowZoned(using:in:)` |
| `Instant` | Physical UTC timeline | `Instant.now()`, `fromEpochSeconds`, `fromEpochMillis`, `parseRfc3339`, `checkedRfc3339()`, `checkedInZone(_:)`, [mail and HTTP dates](#dates-in-mail-and-http-headers) |
| `CivilDate` | Zoneless Gregorian date (`year`, `month`, `day`) | `CivilDate.of(year:month:day:)`, `parseIso`, `weekday()`, `monthOfYear()`, `isoWeek()`, `addingMonths(_:overflow:)` (`.constrain` / `.reject`), `atTime(_:)` |
| `Weekday` & `Month` | Named days and months, in English | `f"{month}"` prints `December`, `shortName()` returns `Dec` |
| `CivilTime` / `CivilDateTime` | Zoneless wall-clock time / date+time | `CivilTime.of(hour:minute:second:nanosecond:)`, `CivilDateTime.parseIso`, `.inZone(_:disambiguation:)` |
| `Span` | Calendar + clock duration (`years`, `months`, `days`, `hours`, `minutes`, `seconds`, `nanoseconds`) | Fluent builders (`Span.days(2)`, `.withHours(3)`), `+`, `-` and unary `-` by component |
| `UtcOffset` & `TimeZone` | Fixed offsets and full IANA zones via pure-Finch RFC 8536 `TZif` + POSIX footer parser | `TimeZone.utc()`, `TimeZone.fixed(_:)`, `TimeZone.system()`, `TimeZone.iana("America/New_York")`, `Disambiguation` (`.compatible`, `.earlier`, `.later`, `.reject`) |
| `Zoned` | Time-zone-aware timestamp (`instant`, `zone`, `civil`, `offset`) | `Zoned.now(in:)`, `withZoneSameInstant(_:)`, `addingSpan(_:)`, `toRfc3339()`, `toRfc9557()`, `Zoned.parseRfc9557(_:)` |

### Every local time names its zone

A clock gives an `Instant`, and the zone is an argument. The zone belongs
to a user or a setting, and one server can have many. So nothing takes the
zone of the machine without saying so.

```finch
import datetime
import time

func today<C: datetime.Clock>(using clock: C, in zone: datetime.TimeZone) -> String {
    datetime.nowZoned(using: clock, in: zone).civil.date.formatIso()
}

func main() -> Result<Void, datetime.DateTimeError> {
    let clock = datetime.ManualClock.at(datetime.Instant.fromEpochSeconds(86_399))
    let tokyo = datetime.TimeZone.iana("Asia/Tokyo")?
    assert(today(using: clock, in: datetime.TimeZone.utc()) == "1970-01-01")
    assert(today(using: clock, in: tokyo) == "1970-01-02")

    clock.advance(time.Duration.seconds(1))       // midnight in UTC
    assert(today(using: clock, in: datetime.TimeZone.utc()) == "1970-01-02")
    return .ok(())
}
```

`ManualClock` stands still until the test moves it, and all who hold it see
that. `clock.set(to: instant)` also goes back, as the clock of a machine does
when it is corrected. In the program itself pass a `SystemClock`.

A command line tool that shows local time asks for the zone of the machine
once, at the start:

```finch
import datetime

func main() -> Result<Void, datetime.DateTimeError> {
    let zone = datetime.TimeZone.system()?
    print(datetime.Zoned.now(in: zone).toRfc3339())
    return .ok(())
}
```

`TimeZone.system()` reads `TZ`, then `/etc/localtime`. A setting that names no
known zone, such as `TZ=America/New_Yrok`, is the error
`.unknownTimeZone("America/New_Yrok")`. An empty `TZ` and a machine without
`/etc/localtime`, as in many containers, mean UTC.

### Checking a timestamp from a file

The Gregorian calendar supports years `-9999...9999`. An `Instant` can
store a much wider range of seconds. Check the date in the zone you need.

| When the date is known to fit | When the timestamp comes from outside the program |
| --- | --- |
| `instant.toRfc3339()` requires a representable UTC year. | `instant.checkedRfc3339()` returns `Result<String, DateTimeError>`. |
| `instant.inZone(zone)` requires a representable local year. | `instant.checkedInZone(zone)` returns `Result<Zoned, DateTimeError>`. |
| `meeting.withZoneSameInstant(zone)` has the same local year requirement. | Use `meeting.instant.checkedInZone(zone)`. |
| `nowZoned(using: clock, in: zone)` requires a representable local date. | Use `clock.nowInstant().checkedInZone(zone)` for a supplied clock. |

The convenience methods trap when their preconditions fail. Their
checked counterparts return `.err(.outOfRange(...))`. For example, the
first second of year 10000 UTC is still in year 9999 an hour to the west.

```finch
import datetime
import json

func localStamp(_ seconds: Int, offset: String) -> Result<String, DateTimeError> {
    let zone = TimeZone.fixed(UtcOffset.parse(offset)?)
    let local = Instant.fromEpochSeconds(seconds).checkedInZone(zone)?
    return .ok(local.toRfc3339())
}

func main() {
    let seconds = 253_402_300_800
    let instant = Instant.fromEpochSeconds(seconds)
    precondition(instant.checkedRfc3339().isErr)
    precondition(json.encode(instant).isErr)
    precondition(localStamp(seconds, offset: "-01:00") == .ok("9999-12-31T23:00:00-01:00"))
}
```

`Instant.description()` can still display the raw seconds and nanoseconds
for diagnostics. Encoding an `Instant` requires a representable UTC date.
Encoding a `Zoned` requires an offset within ±23:59:59 and a fixed offset
or a zone loaded by name. A name supplied to `TimeZone.fromTzifBytes` is
only a label. Save the instant and the custom rules separately.

`UtcOffset.fromSeconds` accepts offsets through ±25:59:59 for time-zone
rules. The text parsers accept offsets only through ±23:59:59. For
example, `formatIso()` can display `+24:00`, but `UtcOffset.parse` rejects
it. The same limit applies when reading a timestamp written by
`Zoned.toRfc3339()` or `Zoned.toRfc9557()`. To preserve a wider fixed
offset, save its `totalSeconds` alongside the instant.

### Reading a timestamp

`Instant.parseRfc3339` reads the form of [RFC
3339](https://www.rfc-editor.org/rfc/rfc3339.html#section-5.6) and no other form of ISO 8601:

```finch
import datetime

func main() {
    precondition(Instant.parseRfc3339("2026-07-15T02:30:00.5+01:00").isOk)
    // `t` and `z` may be small, and a space may stand for `T`.
    precondition(Instant.parseRfc3339("2026-07-15 02:30:00z").isOk)
    for text in ["2026-07-15T02:30:00,5Z", "2026-07-15T02:30:00+0100", "+2026-07-15T02:30:00Z", "-0044-03-15T12:00:00Z"] {
        precondition(Instant.parseRfc3339(text).isErr)
    }
}
```

A leap second (`:60`) and a fraction with more than 9 digits are errors too, although the RFC
allows them. `toRfc3339` writes a year before 0 with its sign, which the RFC does not have. JSON
and other codecs read such an `Instant` back. In your own code, use `CivilDateTime.parseIso` for
the part before the offset, and `inZone`. It reads a year with a sign.

PostgreSQL writes an offset as `+00`. In a query, let it write the form of the RFC:
`to_char(at AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.US"Z"')`.

### Dates in mail and HTTP headers

Both headers have a fixed form with English names. `toRfc5322()` writes the date of a mail and
`toHttpDate()` the one for `Date`, `Last-Modified` and `Expires`. A header has whole seconds,
so round down before you compare a stored time with one that a browser sends back.

```finch
import datetime

// Whether the browser's copy is out of date. It ignores a header that it cannot read.
func isNewer(_ changed: Instant, than header: String) -> Bool {
    guard let seen = Instant.parseHttpDate(header).ok() else { return true }
    return changed.epochSeconds > seen.epochSeconds
}

func main() {
    let changed = Instant.fromEpochSeconds(1_798_000_084)
    precondition(changed.toRfc5322() == "Wed, 23 Dec 2026 04:28:04 +0000")
    precondition(changed.toHttpDate() == "Wed, 23 Dec 2026 04:28:04 GMT")
    precondition(!isNewer(changed, than: "Wed, 23 Dec 2026 04:28:04 GMT"))
    precondition(isNewer(changed, than: "yesterday"))
}
```

`parseHttpDate` reads the three forms of [RFC 9110](https://www.rfc-editor.org/rfc/rfc9110.html#section-5.6.7)
and nothing else. `parseRfc5322` also reads what old mail contains: comments, folded lines, years
of two digits and zone names such as `EST`. Both refuse a weekday that does not fit the date,
an unknown zone and a leap second (`:60`). Use `checkedRfc5322()` or `checkedHttpDate()` for a
time from outside the program, because a year must be in `0...9999`.

### Reading a timestamp with a zone

`TimeZone.fromTzifBytes` rejects a TZif abbreviation table without a final
NUL byte. Version 1 must end after the data block. Later versions can
include a footer with daylight saving rules.

In [RFC 9557](https://www.rfc-editor.org/rfc/rfc9557.html#section-3.4),
`Z` and `-00:00` give a UTC instant and leave the local offset open.
`Zoned.parseRfc9557` uses the bracketed zone to find the local clock
reading. An explicit local offset, including `+00:00`, must agree with
that zone. Use `[UTC]` or `[+00:00]` for UTC. The `Z` in a timestamp
does not name a zone inside brackets, so `[Z]` is rejected.
For example, New York was four hours behind UTC in July.

```finch
import datetime

func main() -> Result<Void, DateTimeError> {
    precondition(Zoned.parseRfc9557("2026-07-15T02:30:00Z[Z]").isErr)
    let local = Zoned.parseRfc9557("2026-07-15T02:30:00Z[America/New_York]")?
    precondition(local.toRfc3339() == "2026-07-14T22:30:00-04:00")
    precondition(Zoned.parseRfc9557("2026-07-15T02:30:00+00:00[America/New_York]").isErr)
    return .ok(())
}
```

Finch requires one zone. After it, the parser checks the syntax of
elective tags such as `[u-ca=iso8601]` and discards them. A second
zone, a malformed tag, or a critical extension Finch cannot interpret
returns an error. The part before the zone has [the form of RFC 3339](#reading-a-timestamp).
Decoding a `Zoned` value from JSON follows the same rules, and also reads a year before 0 and
an offset with seconds, because `Zoned` writes them. New York had `-04:56:02` in 1800.

### Constructing a local meeting

Use `CivilDate.of` and `CivilTime.of` to validate the fields. For example,
`CivilDate.of(year: 2025, month: 2, day: 29)` returns
`.err(.invalidCalendarDate(2025, 2, 29))`. `Instant`, `CivilDate`,
`CivilTime`, `UtcOffset` and `Zoned` expose their fields for reading and
keep construction inside `datetime`.

**Reject** attempts to bypass validation with `copy`. An explicit
initializer suppresses the [generated method](../structs-and-classes.md#memberwise-construction-and-synthesized-copy)
(`E0366`).

```finch,compile_fail
import datetime
let invalid = CivilTime.noon().copy(hour: 25)
```

In New York, the clock skips 02:30 at the spring transition.
`.reject` reports `.skippedLocalTime`. `.compatible` moves the meeting
forward by the length of the gap.

```finch
import datetime

func formatMeeting() -> Result<String, datetime.DateTimeError> {
    let date = datetime.CivilDate.of(year: 2026, month: 3, day: 8)?
    let time = datetime.CivilTime.of(hour: 2, minute: 30, second: 0)?
    let wall = date.atTime(time)
    let ny = datetime.TimeZone.iana("America/New_York")?

    precondition(wall.inZone(ny, disambiguation: .reject).isErr)
    let shifted = wall.inZone(ny, disambiguation: .compatible)?
    return .ok(shifted.toRfc9557())
}

func main() {
    precondition(formatMeeting() == .ok("2026-03-08T03:30:00-04:00[America/New_York]"))
}
```
