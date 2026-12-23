# RFC — Mark secrets in logs and traces

**Status** — Implemented. See [Keep a value secret](../../../guide/src/stdlib/observability.md#keep-a-value-secret).
*Today* and the Motivation describe the library at `cc1fe49` (December 2026),
before the change.

## Summary

Log values print unless the caller marks them. Add two marks:

```finch,ignore
log.Attr.secret("token", token)       // this value, in this log call
let token = mem.Secret(rawToken)      // this value, wherever it goes
```

- `Attr.secret` drops the value when the attribute is created. Every sink
  receives `token=[REDACTED]`. No sink can recover the value.
- `mem.Secret<T>` has no text form, so `f"token {token}"` does not compile.
- `trace.TraceAttr.secret` does the same for spans.
- Remove the built-in list of sensitive key names. `RedactingSink` stays for
  callers who supply their own list.

Leave hashing out of the first version. A program can already log a keyed
hash in one line.

## Motivation

### The key list misses secrets and looks as if it does not

`makeRedactingSink(sink)` hides six names: `password`, `token`,
`authorization`, `secret`, `api_key` and `cookie`. It compares whole names,
so a close relative gets through:

```finch,ignore
import log

func main() {
    let memory = log.MemorySink.create()
    let sink = log.makeRedactingSink(memory)
    let logger = log.makeLogger(sink: sink, target: "auth")
    logger.info("refreshed", attrs: [
        log.Attr.str("token", "tok_1"),
        log.Attr.str("access_token", "tok_2"),
    ])
    let line = memory.formatAll(using: log.TextFormatter.compact())[0]
    precondition(line == "INFO [auth] refreshed token=[REDACTED] access_token=tok_2")
}
```

A longer list or a substring match only moves the problem. It would miss
other names and start hiding `token_count`. The person writing the log call
knows what the value is. The sink sees only a name.

### Redaction depends on which sink you chose

`consoleLogger` and `jsonLogger` have no redaction at all. `auditedLogger`
redacts the copy kept in memory and prints the original to the console. The
guide says so, but the copy most likely to be collected is the unprotected one.

## Guide-level explanation

### Mark a value in a log call

```finch,ignore
let logger = log.consoleLogger(target: "auth")
logger.info("signed in", attrs: [
    log.Attr.str("user", "wren"),
    log.Attr.secret("token", token),
])
```

```text
INFO [auth] signed in user=wren token=[REDACTED]
```

In JSON the attribute is `"token":"[REDACTED]"`. The line still says a token
was present. `secret` accepts any type and never formats it, so
`log.Attr.secret("pin", 1234)` works too.

### Mark a value once, where it enters the program

A mark in a log call protects one call. For a password or an API key, wrap
the value when you read it:

```finch,ignore
struct Login: Debug {
    let user: String
    let password: mem.Secret<String>
}

let login = Login(user: "wren", password: mem.Secret("hunter2"))
print(f"{login!r}")
```

```text
Login(user: "wren", password: [REDACTED])
```

Using it as text is an error, in a log message or anywhere else:

```text
error[E0398]: f-string expression of type `Secret<String>` requires `Display`
 --> main.finch:5:20
  |
5 |     print(f"token {token}")
  |                    ^^^^^ provide a `Display` implementation or use `!r` with a `Debug` value
```

`log.Attr.str("password", login.password)` is also an error, because `str`
takes a `String`. Call `login.password.expose()` to send the real value to a
server. A search for `expose()` finds each place that reads it.

### What is not covered

```finch,ignore
logger.info(f"token {token}")                     // token is a String: printed
logger.info("sent", attrs: [log.Attr.str("t", token)])  // no mark: printed
logger.info(f"token {secret.expose()}")           // asked for: printed
```

**If you forget the mark, the secret is written.** It reaches the terminal,
the log collector, its backups and everyone who can search them. Nothing
fails, so you may not notice for months. Removing it later means finding every
copy and replacing the credential.

Hiding everything by default fails the other way. A forgotten mark costs a
useful log line, and nobody can recover it later. That is still better than a
leaked key. Finch accepts the greater risk because most logged values are
harmless, and a log full of placeholders does not get used. `mem.Secret`
reduces the risk where it matters most. It needs one mark per secret instead
of one per log call.

## Reference-level explanation

### New names

```finch,ignore
// log
pub enum AttrValue: Equatable, Debug {
    // existing cases
    /// A value the caller marked secret. It carries no data.
    case redacted
}
impl Attr { pub static func secret<T>(_ key: String, _ value: T) -> Attr }

// trace
pub enum TraceAttrValue: Equatable, Debug { /* existing cases */ case redacted }
impl TraceAttr { pub static func secret<T>(_ key: String, _ value: T) -> TraceAttr }

// mem
pub let redactedText: String      // "[REDACTED]", used by log and trace
pub struct Secret<T> { let value: T }
impl<T> Secret<T> {
    pub init(_ value: T)
    pub func expose() -> T
}
impl<T> Debug for Secret<T> { /* redactedText */ }
impl<T: Decode> Decode for Secret<T> { /* reads a plain T */ }
```

`secret` is generic so that one function covers every type. It places no
bound on `T` and ignores the value. `AttrScalar` gets no new case. Mark the
whole list.

`Secret` has no `Display`, `Encode`, `Equatable` or `Hashable`. The compiler
then rejects printing it, writing it to JSON or comparing it in variable
time. Use `mem.constantTimeEq` on the exposed bytes. A `Secret` can cross
tasks when `T` is `Send`. `mem.SecretBytes` remains the type for bytes that
should be wiped.

### How the marks combine

- Either mark is enough. `Attr.secret("token", token)` gives `[REDACTED]`
  for a `String` and for a `Secret<String>`.
- No attribute function reveals a `Secret`. The caller must write `expose()`.
- A mark belongs to one value, not to its key. If a logger has
  `Attr.secret("token", old)` and an event adds `Attr.str("token", new)`,
  the text line shows both and JSON shows only `new`.

### Where the value goes

The value never enters the record. `LogRecord` holds `.redacted`:

| Reader | Sees |
| --- | --- |
| Text and JSON console sinks | `[REDACTED]` |
| `MemorySink`, filters and fanout | `AttrValue.redacted` |
| A custom sink or formatter | `AttrValue.redacted` |
| `LogRecord` debug output | `Attr(key: "token", value: AttrValue.redacted)` |
| Span exporters | `TraceAttrValue.redacted`, written as `[REDACTED]` |

- **Equality.** Two marked attributes with the same key are equal, whatever
  their values were. `.redacted` differs from `.text("[REDACTED]")`. A test
  can check that a value was marked, but not which value it was.
- **Memory.** A sink that keeps records does not keep the secret. The
  caller's own string is unaffected and is not wiped.
- **Custom formatters.** A `match` over every `AttrValue` case stops
  compiling until it handles `.redacted`. That is the right moment to decide.

A developer who needs the value locally can use a debugger or add a
temporary `expose()`. No setting reveals marked values.

### Inherited attributes, spans and errors

`with(attrs:)`, `withAttr` and `withContext` store finished attributes, so a
marked value is already gone when a child logger or task reads it.

`TraceAttr.secret` works in `withSpan(attrs:)`, `addAttr` and `addEvent`.
Span names, event names and status messages are plain text and are not
covered.

`withFallibleSpan` exports `error.description()` for every failure, so an
error that includes a token leaks it. Two things help:

1. Store the token in the error as `Secret<String>`. A `Display` body that
   prints it then fails to compile, and derived `Debug` shows
   `LoginError.rejected([REDACTED])`.
2. An explicit `setStatus(.error("login failed"))` now wins over the error's
   text. It used to be overwritten. A returned error still replaces `.ok`.

### RedactingSink and migration

| Today | After |
| --- | --- |
| `defaultSensitiveKeys()` | Removed |
| `makeRedactingSink(sink)` | Removed. This is a compile error, not a silent change. |
| `makeRedactingSink(sink, keys: [...])` | Kept |
| `RedactingSink.replacement` | Removed. A match becomes `.redacted`. |
| `auditedLogger`, `AuditedConsoleLogger` | Removed. Build a `FanoutSink`. |

`RedactingSink` still compares whole names without regard to case. It is
useful when a dependency writes attributes you cannot mark.

`auditedLogger` cannot simply lose its list. Its name would still promise
redaction, and existing programs would store secrets without warning. Use
`FanoutSink(first: log.textConsoleSink(), second: audit)` and mark the values.

In this repository the callers were the `web_archiver` example, its guide
chapter and the sink tests.

### Performance

A disabled `debug` call still builds its attributes, because Finch evaluates
arguments first. On an Apple M4 that took about 150 ns with one attribute,
marked or not, and 73 ns with none. An enabled call took about 300 ns either
way. Marking formats and copies nothing. An HMAC-SHA-256 attribute took about
1,400 ns even with the level disabled. These are rough figures from a shared
machine.

## Drawbacks

- A forgotten mark leaks, as described above.
- There are two marks to learn. The guide should teach `mem.Secret` for
  credentials and `Attr.secret` for everything else.
- Wrapping a string does not protect other copies of that string.
- `Secret` does not wipe memory, and its name may suggest that it does.
- Nobody can recover a marked value from a log during an incident.

## Rationale and alternatives

**Keep the value in the record and let each sink decide.** A local console
could then show it. Every custom sink, formatter and debug print would have
to handle it correctly, and `MemorySink` would hold live credentials. One
wrong sink undoes every mark. Dropping the value leaves one place to check.

**Only mark log calls.** This is smaller, but does nothing for message text,
debug output or errors. **Only mark types** makes a one-off value, such as an
email address, need a wrapper.

**A marker inside f-strings**, such as `f"token {token!secret}"`. The result
is still a `String`, so this only prints `[REDACTED]` in place. Someone who
remembers to write it could leave the token out. It adds syntax and does not
help the person who forgets. `Secret` catches that person for wrapped values.

**Give `Secret` a `Display` form.** Logging would be safe, but an HTTP header
could silently contain `[REDACTED]`. An error is easier to fix.

**Private by default.** This fails safe. It would also put a mark on most
attributes, and people would learn to add `public` without thinking.

### Why not hashing yet

A hash lets you match two lines about the same value. Each choice has a cost:

- A **plain hash** protects nothing with few possible values. Anyone can hash
  every phone number and compare.
- A **random key per process** stops that, but the hashes no longer match
  after a restart or across servers.
- A **configured key** matches everywhere, and must be stored, rotated and
  kept away from people who read the logs. Anyone holding it can guess again.
- Any stable hash links one person's activity across lines.

Often a request ID or a user ID already does the job. When it does not, use
the `hash` module with a key from your configuration:

```finch
import hash
import log

func fingerprint(_ value: String, key: [UInt8]) -> String {
    hash.hmacSha256Hex(key: key, data: value.utf8.toArray()).prefix(16)
}

func main() {
    let (logger, sink) = log.memoryLogger(target: "auth")
    let key = "read this from your configuration".utf8.toArray()
    logger.info("refreshed", attrs: [log.Attr.str("token_hash", fingerprint("tok_1", key: key))])
    precondition(sink.count() == 1)
}
```

If this becomes common, add `Attr.hashed(_:_:using:)` with a required key,
HMAC-SHA-256 and 16 hexadecimal digits (64 bits). Never offer a form without
a key.

## Prior art

| System | Unmarked values | How to mark | Hidden when |
| --- | --- | --- | --- |
| Apple `Logger` [1] | Strings and objects private, numbers public | At the value | Before storage |
| swift-log [2] | Left to the handler | At the value | By a handler that knows the attribute |
| .NET [3] | Public | On a parameter or property | In the logger, if enabled |
| Go `slog` [4] | Public | On the type, or by a callback | In the handler |
| Rust `secrecy` [5] | Not a logger | On the type | In `Debug`; no `Display` |
| Rust `http` [6] | Public | Flag on a header value | In `Debug` |
| pydantic [7] | Not a logger | On the type | In `str` and `repr` |
| Logback, pino, OkHttp [8] | Public | List of keys, paths or headers | In the logger |
| Rails, Phoenix [9] | Public | List of partial names | Before logging |
| **This proposal** | **Public** | **At the value or on the type** | **At creation** |

**Apple** hides dynamic strings by default. Its hash is unique to the current
process. One developer describes `<private>` hiding the most useful details,
with no way to recover them later [10]. A macOS profile records private data,
but for the whole system [11].

**swift-log** first proposed a `public` or `private` mark with `public` as
the default. Reviewers objected that the default made it a weak privacy
feature, and it was not accepted. The approved version attaches general
attributes and says they are "classifications, not enforcement". A handler
that does not know an attribute prints the value. This proposal shares the
rejected default, so that objection applies. It differs by enforcing the mark
before any sink runs.

**.NET** is the closest match. Attributes classify data and a redactor
chosen in configuration erases or hashes it. Unknown classes are erased. If
the program never enables redaction, the source uses a redactor that returns
its input [3]. Its HMAC redactor requires a key, keeps 128 bits and is marked
experimental.

**Types must work when nested.** Go's `LogValuer` hides a token passed
directly. In our test with Go 1.27.3, both built-in handlers printed a token
held in a plain struct. Finch's derived `Debug` calls each field's own `Debug`.

**Name lists have known gaps.** Phoenix documents that filtering `token`
still logs it in the path `/reset/:token`. Rails ships partial names such as
`passw` and `_key`. The swift-log proposal calls key rules fragile because
libraries rename keys.

**Forgetting happens to careful teams.** Facebook found passwords in internal
logs dating back to 2012 [12]. A Vault release lost the code that hashed
client tokens and wrote them to its audit log as plain text [13].

**Hashing and cost.** OpenTelemetry warns that hashes of small, predictable
inputs are reversible in practice [14], and the FTC says the same of Social
Security numbers [15]. Logback offers masking by key because pattern
replacement "comes at a computational cost". Pino reports about 2% overhead
for exact paths and 50% in one wildcard case. OWASP lists tokens and
passwords among the data to remove, mask, hash or encrypt [16].

## Decisions

1. `auditedLogger` is removed rather than given a required `keys:` list.
2. `mem.Secret` is in the first version. Without it, message text has no
   protection.
3. `Secret<T>` supports `Decode`, so a configuration file can load one. It
   never supports `Encode`.
4. An explicit error status on a span wins over the error's text.

Decided on 23 December 2026 and built the same day:

5. A caller can mark one HTTP header as secret. The library does not guess from a
   name such as `X-API-Key`. The debug form goes on hiding `Authorization`, `Cookie`,
   `Proxy-Authorization` and `Set-Cookie`, whose meaning HTTP fixes.
   *Done.* The mark is the value's type: `withHeader("X-API-Key", mem.Secret(key))`.
   Rust's `HeaderValue::set_sensitive` also marks the value, and OkHttp's
   `redactHeader` marks a name in the logger, which other output does not see.
   As in Rust, two headers that differ only in the mark are equal, and HPACK
   and QPACK send a marked header as never indexed.
6. `mem.SecretBytes` may overwrite its memory when it is released. Before this, only
   `wipe()` did, because the time depends on the length and `Drop` has to be bounded.
   *Done.* The buffer carries the rule, not a `Drop` hook. An array already releases
   each of its elements before its storage is freed, and for a secret array releasing
   a byte overwrites it. So no hook does unbounded work, an array from `expose()`
   stays intact until its own last release, and other arrays pay nothing. The cycle
   collector frees arrays without that step, so it now takes it for arrays whose
   elements hold no strong reference.
7. A redirect to another origin does not receive a header marked as secret. The
   request fails with `HttpError.secretHeaderRedirect`, which names the header and
   the origin but not the value, path or query. Before this, only `Authorization`,
   `Proxy-Authorization` and `Cookie` stayed behind, and a marked `X-API-Key` went
   along. follow-redirects for Node had the same gap (CVE-2026-40895). Dropping the
   header without a word was rejected, because it breaks a program that needs it and
   does not say why.
   *Done.* `followingRedirects(secretHeaders: .leaveOut)` or `.sendAlong` decides in
   advance. The choice belongs to the request and not to each header. It is about
   where the redirect may lead, it also covers headers that a client adds, and the
   mark keeps one meaning. A header left out does not return at a later hop, which
   was CVE-2024-45336 in Go.

## Future possibilities

- `Attr.hashed`, if the recipe above becomes common.
- A lint for `expose()` inside a log call or an f-string.
- Library fields such as database passwords and TLS keys could become
  `Secret<String>`.
- If f-strings can later produce a type other than `String`, a log message
  could keep its values separate and honor marks in the text.

## References

All opened in December 2026. GitHub files were read in raw form.

1. Apple, [Generating log messages from your code](https://developer.apple.com/documentation/os/generating-log-messages-from-your-code) and [OSLogPrivacy](https://developer.apple.com/documentation/os/oslogprivacy).
2. swift-log, [SLG-0004](https://github.com/apple/swift-log/blob/main/Sources/Logging/Docs.docc/Proposals/SLG-0004-metadata-value-attributes.md), approved, and the [first version's review](https://forums.swift.org/t/proposal-slg-0004-metadata-values-privacy-attribute/85249).
3. Microsoft, [Data redaction](https://learn.microsoft.com/en-us/dotnet/core/extensions/data-redaction), [ExtendedLoggerFactory.cs](https://github.com/dotnet/extensions/blob/main/src/Libraries/Microsoft.Extensions.Telemetry/Logging/ExtendedLoggerFactory.cs) and [HmacRedactor.cs](https://github.com/dotnet/extensions/blob/main/src/Libraries/Microsoft.Extensions.Compliance.Redaction/HmacRedactor.cs).
4. Go, [LogValuer secret example](https://github.com/golang/go/blob/master/src/log/slog/example_logvaluer_secret_test.go) and [`ReplaceAttr`](https://github.com/golang/go/blob/master/src/log/slog/handler.go).
5. [secrecy source](https://github.com/iqlusioninc/crates/blob/main/secrecy/src/lib.rs). The rustls key types also [hide keys in `Debug`](https://github.com/rustls/pki-types/blob/main/src/lib.rs).
6. [`HeaderValue::set_sensitive`](https://github.com/hyperium/http/blob/master/src/header/value.rs).
7. [pydantic `SecretStr`](https://github.com/pydantic/pydantic/blob/main/pydantic/types.py).
8. [Logback `maskedKvp`](https://logback.qos.ch/manual/layouts.html), [pino redaction](https://github.com/pinojs/pino/blob/main/docs/redaction.md) and [OkHttp logging interceptor](https://github.com/square/okhttp/blob/master/okhttp-logging-interceptor/src/main/kotlin/okhttp3/logging/HttpLoggingInterceptor.kt).
9. [Rails filter template](https://github.com/rails/rails/blob/main/railties/lib/rails/generators/rails/app/templates/config/initializers/filter_parameter_logging.rb.tt) and [Phoenix logger](https://github.com/phoenixframework/phoenix/blob/main/lib/phoenix/logger.ex).
10. P. Steinberger, [Logging privacy shenanigans](https://steipete.me/posts/2025/logging-privacy-shenanigans).
    A developer's account, not an Apple source.
11. Apple, [SystemLogging](https://developer.apple.com/documentation/devicemanagement/systemlogging).
12. B. Krebs, [Facebook stored passwords in plain text](https://krebsonsecurity.com/2019/03/facebook-stored-hundreds-of-millions-of-user-passwords-in-plain-text-for-years/).
13. [CVE-2024-8365](https://github.com/advisories/GHSA-jjxf-26c9-77gm), read
    through GitHub's advisory API.
14. OpenTelemetry, [Handling sensitive data](https://opentelemetry.io/docs/security/handling-sensitive-data/),
    read from its source file.
15. FTC, [Does hashing make data anonymous?](https://www.ftc.gov/policy/advocacy-research/tech-at-ftc/2012/04/does-hashing-make-data-anonymous)
16. OWASP, [Logging cheat sheet](https://github.com/OWASP/CheatSheetSeries/blob/master/cheatsheets/Logging_Cheat_Sheet.md).
