# RFC — Running programs and pipelines in Finch

**Status** — Implemented. Read [Programs, pipes and command text](../../../guide/src/stdlib/process.md)
for current behavior and run [the pipeline example](../../../examples/command_pipeline.finch).
The comparison below records the problems at `1a4f209`. “Today” refers
to that original baseline.

The [Finch API](../../../stdlib/process/process.finch) uses a separate
[lexer](../../../stdlib/shlex/shlex.finch). The [runtime](../../../crates/finch-rt/src/batteries_sys/process_rt)
selects a literal executable path and keeps one owner for all child
descriptors and statuses. [Native regressions](../../../crates/finch-rt/src/batteries_sys/process_rt/tests.rs)
cover pipe pressure, descendant-held pipes, interpreter fallback and
single-permit cancellation. The [warning test](../../../crates/finch-sema/tests/process_text.rs)
checks source spans and the literal argv overload.

## What should be easy?

Run a program, get text back and pass a filename containing
spaces and a percent sign as a single argument.

```finch
import process

func main() -> Result<Void, process.ProcessError> {
    let name = "may report (100%).csv"
    let text = process.runText("printf", args: ["%s", name])?
    precondition(text == name)
    print(text)
    return .ok(())
}
```

`runText` means “I expect a successful exit and UTF-8 output.”
It preserves every space and newline. Use `run` when an exit code
is part of the answer. Use a [pipeline](#a-pipeline-can-hide-a-failure)
when the output of one command feeds another. Use
[streaming](#when-output-is-large) when the answer can be large.

Keep direct program arguments, the immutable `Command` builder,
`withChild` and the mock runner. Fix three surprises first. **A failed
stage can disappear, a deadline can expire unnoticed and a removed
environment variable can come back.**

## What works today

*Today.* The same print command, followed by a search with no matches.

```finch
import process

func main() -> Result<Void, process.ProcessError> {
    let name = "may report (100%).csv"
    let out = process.runChecked("printf", args: ["%s\n", name])?
    precondition(out.stdoutText()? == name + "\n")
    print(out.stdoutTrimmed()?)

    let find = process.Command.new("grep").arg("June").stdinText("May\n")
    let searched = process.runCommand(find)?
    precondition(searched.status.code() == .some(1))
    print(searched.status)
    return .ok(())
}
```

It prints `may report (100%).csv` and `exited(1)`. For `grep`,
exit 1 is a useful answer. We started the child successfully and it
found no matching line. A missing executable would have returned
`.err(.notFound(...))` before there was a child status to inspect.

| Intent | Current API |
| --- | --- |
| Pass arguments literally | `process.run("tool", args: ["first", "a b"])` |
| Require exit zero | `process.runChecked` or `output.checkOk()` |
| Capture bytes | `output.stdout` and `output.stderr` are `[UInt8]`. |
| Decode text | `stdoutText()` and `stderrText()` validate UTF-8. `stdoutTrimmed()` also removes surrounding whitespace. |
| Set a working directory, input or time limit | `process.runCommand(process.Command.new("tool").cwd("work").stdinText("hello").timeoutMs(2000))` |
| Connect commands | `process.pipeline([producer, consumer])` |
| Talk to a child | `process.withChild` or `process.spawn` |
| Inspect the parent | `process.args()`, `currentDir()`, `currentPid()`, `envVar`, `envMap`, `platform()` and `which` in [`process`](../../../stdlib/process/process.finch) |

[`Command.new`](../../../stdlib/process/process.finch) starts with
empty input, captured stdout and stderr and no timeout. `.arg` and
`.args` pass each value literally. The argument `"*.csv"` stays one
argument. Use `fs.glob` to enumerate files. Use `process.shell` only
when you want to run a shell script. A program can still interpret its
arguments as options or format strings. Give `printf` a fixed format
and put the user’s value in a separate argument. Use `--` before
filenames for tools that support it.

## One command by default

A single string is a **word list for one executable**.
Finch never promotes a line to a script. **Reject** `;`, `&&`, `||`
and `$(...)` used as shell syntax before starting even the first
program. Request shell evaluation explicitly with `process.shell`
or `process.shellChecked`.

Use familiar quotes for spaces. If a filename comes from a user, add
it as a separate value after splitting the fixed part of the command.
Each value occupies exactly one argument, even when it is empty or
contains shell punctuation.

```finch
import process

func main() -> Result<Void, process.ProcessError> {
    let title = process.runText("printf '%s' 'Field notes'")?
    precondition(title == "Field notes")

    let filename = "May's notes ; final.csv"
    let base = process.Command.parse("printf '%s'")?
    let out = process.runCommand(base.arg(filename))?
    precondition(out.stdoutText()? == filename)
    return .ok(())
}
```

These calls have distinct argument labels. There is no heuristic
that scans a string to decide whether to launch a shell.

| Call | Meaning |
| --- | --- |
| `process.run(line)`, `runChecked(line)`, `runText(line)` | Split once with `Command.parse`. Execute exactly one program directly. |
| `process.run(program, args: words)` and its checked and text variants | Literal program and argument list. Even an empty `args: []` selects this form. A program path containing spaces works unchanged. |
| `Command.new(program).arg(value)` | Append one literal value. No quoting, splitting or expansion. |
| `process.pipeline([producer, consumer])` | Explicit pipe connecting two independent argument lists. |
| `process.shell(script, args: values)` | Explicitly interpret trusted shell source. The shell receives the values as positional arguments. |

The simple string form is for a command the developer controls.
Interpolating a value into it **before** splitting can still turn a single
filename into multiple arguments. It can even change which program
is selected. Use the labeled argument list or `.arg` for data. Warn
on dynamic interpolation in command text, including the shell entry
points. Suggest `.arg(value)` and highlight the interpolation itself.
Keep the executable under the application’s control. A subprocess
that is itself an interpreter can evaluate its inputs.

### What gets rejected

Use a small lexer with a byte offset, a quote state, an escape flag and
a separate “word started” flag. The last flag preserves empty quoted
arguments. Parse and validate **every** word before spawning or opening
a redirected file. There is no shell retry on a parse or launch error.

For example, `process.run("build && package")` returns a command-line
error at byte 6. `build` never runs. `process.run("build", args: ["&&", "package"])`
hands two literal arguments to `build`. Only `process.shell("build && package")`
asks the shell to start `package` if `build` succeeds.

| Input to the one-line API | Behavior |
| --- | --- |
| `printf '%s' "a b"` | Three words. The last contains one space. |
| `printf '%s' ''` | Three words. The last is empty. |
| `printf '%s' 'a;b'` | Pass the literal three characters `a;b`. |
| Bare `;`, `&&`, `\|\|`, `&`, `\|`, `<`, `>`, `(` or `)` | Return `.shellSyntax` at the first such byte. Reject adjacent operators even without whitespace. |
| `$(...)` or backtick substitution, including inside double quotes | Return `.shellSyntax` at the introducer. Single quotes protect the whole expression. Escaping just the dollar leaves bare parentheses subject to the previous rule. |
| Physical CR or LF anywhere, including inside quotes or after a backslash | Return `.shellSyntax`. Pass multiline data as a literal argument or via stdin. |
| Unclosed quote, final backslash, embedded NUL or no program | Return the corresponding parse error. No child has started. |

Unquoted spaces and tabs separate words. Single quotes preserve
contents literally. Outside quotes a backslash quotes one character.
Inside double quotes it only escapes a double quote, backslash, dollar
sign or backtick. Preserve it before any other character. Join adjacent
quoted and unquoted fragments. Reject NUL everywhere, including
structured arguments and environment entries. Treat plain `$NAME`,
`~`, `#` and `*` literally. The lexer never expands variables, processes
comments, matches filenames, redirects streams, sets variables or
evaluates builtins.

Add a small `shlex` module with no process or I/O dependencies.

- `shlex.split(_ line: String) -> Result<[String], SplitError>` implements
  the rules above. Blank input yields `.ok([])`. `Command.parse` separately
  requires a nonempty first word and wraps lexical errors in
  `ProcessError.commandLine(SplitError)`. Each error carries the zero-based
  UTF-8 byte offset and a reason. Display a caret without echoing secrets.
- `shlex.quote(_ word: String) -> Result<String, SplitError>` and
  `shlex.join(_ words: [String]) -> Result<String, SplitError>`
  serialize representable words for inspection and round trips.
  Single-quote every unsafe word, escaping embedded apostrophes.
  Reject CR, LF and NUL for this line format. For all accepted inputs,
  `split(join(words)?)` must recover the original array, including `[]`
  and `[""]`. A rendered string is never the transport between processes.
- Reuse [the current POSIX quoting code](../../../stdlib/process/process.finch)
  internally where the formats agree. Never feed already quoted words
  to `.arg`. Keep diagnostic logs redacted before rendering them.

[Python’s shlex](https://docs.python.org/3/library/shlex.html) supplies
the split, quote and join model. Finch deliberately rejects active shell
syntax in the default form. Quoting is specific to a grammar.
[Python subprocess](https://docs.python.org/3/library/subprocess.html#security-considerations)
and [Go os/exec](https://pkg.go.dev/os/exec) also distinguish direct
execution from invoking a shell.

### Multiple commands in Finch today

Most command sequences already fit ordinary Finch control flow.
A launch error still travels through `?`. Once a child starts, the
caller decides which exit statuses are useful.

| What you mean | Shell spelling | Finch without a shell |
| --- | --- | --- |
| Run the next program after the first exits | `a; b` | Call `process.runCommand(a)?`, then `process.runCommand(b)?`. A nonzero exit is data. |
| Run the next program only on success | `a && b` | Get `let out = process.runCommand(a)?`. Use `if out.success()`, or `out.checkOk()?` to propagate the failure. |
| Recover from a failed exit | `a \|\| b` | Use `if !out.success()`. Match the original `Result` too if a launch error should trigger the fallback. |
| Pass output as one argument | `b "$(a)"` | Get `let text = out.stdoutText()?` and pass `b.arg(text)`. Use a fixed program and its documented argument positions. |
| Stream output into the next program | `a \| b` | Use `process.pipeline([a, b])`. See [the status caveat](#a-pipeline-can-hide-a-failure). |

A [shell substitution](https://man7.org/linux/man-pages/man1/bash.1.html#EXPANSION)
can remove trailing newlines. `stdoutText()` preserves them. Strip
a line ending only when the producing program’s format calls for it.
`stdoutTrimmed()` removes surrounding whitespace too, including spaces
that could be part of a filename.

### When a real shell is intentional

*Today.* Here are two ways to pass the same filename. Only the second
call runs a script. Its `&&` joins two fixed commands. The `&&` inside
the filename stays part of the filename.

```finch
import process

func main() -> Result<Void, process.ProcessError> {
    let name = "May's notes; draft && copy || $(date)"
    let direct = process.runChecked("printf", args: ["%s", name])?
    precondition(direct.stdoutText()? == name)

    let script = #"printf '%s' "$1" && printf '%s' ' done'"#
    let cmd = process.Command.shell(script).args(["finch", name])
    let result = process.runCommand(cmd)?
    precondition(result.success())
    precondition(result.stdoutText()? == name + " done")
    print(result.stdoutText()?)
    return .ok(())
}
```

This prints `May's notes; draft && copy || $(date) done` literally.
With `Command.shell` the first appended argument sets `$0`. The
filename goes in `$1`. Keep the double quotes around `"$1"` to preserve
the entire name, including whitespace and any wildcard characters.

`shell` and `shellChecked` supply that placeholder automatically when
the caller uses the `args:` label.

Pass the script as a fixed string and the data separately.

```finch
import process

func show(_ name: String) -> Result<String, process.ProcessError> {
    let script = #"printf '%s' "$1" && printf '%s' ' done'"#
    let out = process.shellChecked(script, args: [name])?
    return out.stdoutText()
}
```

For `"May; notes"` the result is `"May; notes done"`. On supported
targets, run `/bin/sh` with `["-c", script, "finch"]` followed by the
literal values. Under [POSIX `sh -c`](https://man7.org/linux/man-pages/man1/sh.1p.html),
the placeholder occupies `$0` and the first value is `$1`. Quote positional
expansions in the script. Keep the [script-only calls](../../../stdlib/process/process.finch)
and [explicit interpreter selection](../../../stdlib/process/process.finch). Passing a string
as shell source gives it the shell’s full semantics. No quoting
function can turn arbitrary source into a safe script.

Keep scripts fixed even for substitution. `process.run("report $(date)")`
is rejected, as is `process.run(#"report "$(date)""#)`. The caller
can fetch the date in Finch and pass it through `.arg`, or use
`process.shell(#"report "$(date)""#)` for a trusted script. With
`process.run("report", args: ["$(date)"])` the child sees the seven
literal characters `$(date)`.

### Acceptance tests for command text

Use a child that returns length-prefixed argument bytes so the test
can distinguish empty, missing and joined fields. Test every operator
above at the beginning, middle and end of a word, unquoted and in each
quote mode. Assert zero calls to the mock executor on rejection, with
the first bad byte located correctly after `é`. Run filenames containing
spaces, empty strings, quotes, Unicode and the same punctuation through
the literal path. Confirm exactly one launch and byte-for-byte argument
identity. Test the shell form separately with each operator inside
a positional argument. The data must reach the receiving program
unchanged even when the trusted script also contains operators.

For direct execution test a file with execute permission, plain text
and no interpreter header. Return a launch error for `ENOEXEC`.
Some [`execvp` implementations](https://man7.org/linux/man-pages/man3/exec.3.html)
retry such a file through `/bin/sh`. Select a launch path that cannot
silently do that on any Finch target. This guarantee concerns
Finch’s launcher. An explicitly chosen interpreter or a script with a
shebang runs as requested.

**Baseline checks.** On arm64 macOS, the direct and positional-argument
patterns above preserved all 28 test values in debug and release.
The inputs included an empty string, quotes, a tab, physical line
breaks, shell operators, a leading dash and Unicode. I also passed 680
values through Finch’s existing `quotePosix`. Python’s `shlex.split`
recovered every word both separately and joined with spaces. That
exercise covers representable words, including every printable ASCII
character. The [Finch parser](../../../stdlib/shlex/shlex.finch) also tests the rejection rules.

Keep [the proof plan](../../kani-regressions.md#processes) alongside the native tests.

## A pipeline can hide a failure

Count the bytes in a file that cannot exist. `/dev/null` is a device,
so opening `/dev/null/missing.csv` fails. The downstream `wc` command
still runs to completion and prints zero. The original implementation
reported only that success and discarded the first command's diagnostic.
A backup application could mistake a failed read for an empty file.

Finch now keeps each status and each stderr stream. `checkOk()` can
tell the caller exactly which command failed.

```finch
import process

func main() -> Result<Void, process.ProcessError> {
    let read = process.Command.new("cat").arg("/dev/null/missing.csv")
    let count = process.Command.new("wc").arg("-c")
    let out = process.pipeline([read, count])?
    precondition(!out.stages[0].status.success())
    precondition(!out.stages[0].stderr.isEmpty)
    precondition(out.stages[1].status.success())
    precondition(out.stdoutTrimmed()? == "0")
    precondition(!out.success())
    match out.checkOk() {
        case let .err(.stageFailed(index, _, _)) => precondition(index == 0)
        case _ => precondition(false)
    }
    return .ok(())
}
```

- `stages: [StageOutput]` is in launch order even if children exit in
  reverse order. Each item has `status: ExitStatus`, `stderr: [UInt8]`
  and `stderrText()`. Capture each stage’s diagnostics by default.
  Only the last stage’s stdout goes into `out.stdout`. Keep the usual
  text accessors there.
- `success()` requires every stage to exit normally with code zero.
  `checkOk()` returns the whole result or `.stageFailed(index, status, detail)`
  for the rightmost failing stage. Keep the other statuses available
  on the original value. `lastStatus` answers the old last-stage question.
- A successful consumer can deliberately stop early. For example,
  `head` may close its input after one line and the producer may get
  `SIGPIPE`. Inspect the two statuses when that outcome is expected.
  A blanket rule declaring broken pipes successful would hide mistakes.
- Only the first stage supplies stdin. An intermediate stdout must
  feed the next stage. **Reject** an empty pipeline, input redirection
  on later stages, or an intermediate output redirection or merge that
  would break that connection. Validate all stages before launch.
- A failure to launch stage *i* returns a start error with the index
  and underlying reason. Close the pipes and stop and reap every
  already-started child. There is no fabricated exit code.

## What other runtimes get right

| Precedent | Implication for Finch |
| --- | --- |
| [Python `subprocess.run`](https://docs.python.org/3/library/subprocess.html#subprocess.run) separates checking an exit code from collecting output. [Rust `Command::arg`](https://doc.rust-lang.org/std/process/struct.Command.html#method.arg) passes arguments literally. | Keep `run` and `runChecked`. Add a strict text shortcut. Leave shell evaluation explicit. |
| [Deno `Command`](https://docs.deno.com/api/deno/~/Deno.Command) separates collecting output from spawning a child with streams. [Node `execFile`](https://nodejs.org/api/child_process.html#child_processexecfilefile-args-options-callback) limits buffered output in bytes. | Bound captured bytes and offer incremental consumption. A UTF-8 character can cross a chunk boundary. |
| [Java `startPipeline`](https://docs.oracle.com/en/java/javase/25/docs/api/java.base/java/lang/ProcessBuilder.html#startPipeline(java.util.List)) exposes every process and cleans up if startup fails. | Preserve per-stage evidence without making the caller manage each child. |
| [Go `Cmd.WaitDelay`](https://pkg.go.dev/os/exec#Cmd) covers both a slow exit and leftover open pipes. [Rust `Child`](https://doc.rust-lang.org/std/process/struct.Child.html#warning) requires explicit reaping. | Budget time for the entire job and own cleanup inside the scope. |

## Everyday calls

Keep the [existing helpers](../../../stdlib/process/process.finch)
with the explicit `args:` label. The [one-argument forms](#one-command-by-default)
parse one command line. Add `process.runText(_ program: String, args: [String])` returning
`Result<String, process.ProcessError>`. It calls `runChecked` then
`stdoutText`. This order preserves a useful failure diagnostic even
if the failed program wrote binary output. It never trims output. Use [the shared UTF-8 decoder](string-conversions.md)
for both output streams, mapping a failure to `.invalidUtf8`.

| Outcome | `run` | `runChecked` | `runText` |
| --- | --- | --- | --- |
| Child exits 0, prints `"a\n"` | Bytes and status | Bytes and status | `"a\n"` |
| Exits 1 | Status with `code() == .some(1)` | `.nonZeroExit` | `.nonZeroExit` |
| Terminated by a signal | Status with `signal()` and raw number | `.nonZeroExit` with that status | Same error |
| Exits 0, emits invalid UTF-8 | Original bytes | Original bytes | `.invalidUtf8` |
| Program missing | `.notFound` | `.notFound` | `.notFound` |

Keep [`ExitStatus`](../../../stdlib/process/process.finch) as the
authority. A normal exit with code 143 and termination by signal 15
can have the same shell-style number. They are different events.

### Working directories and environment

Use `.cwd("project")` for just the child. Changing Finch’s current
working directory would affect unrelated tasks. Resolve a relative
`cwd` against the parent at launch. Resolve `./tool` against that
child directory, and use an absolute program name exactly as given.
Build relative names with [`path.join`](paths.md).

The last edit wins. The original launcher passed `temporary` to the
child even after `envRemove`. Both build profiles now print `true`.

```finch
import process

func main() -> Result<Void, process.ProcessError> {
    let key = "FINCH_RFC_TEST_LABEL"
    let cmd = process.Command.new("printenv").arg(key)
    let out = process.runCommand(cmd.env(key, "temporary").envRemove(key))?
    precondition(out.stdout.isEmpty)
    print(out.stdout.isEmpty)
    return .ok(())
}
```

The [builder](../../../stdlib/process/process.finch) removes superseded
settings and keeps only the last operation on
each key. `clearEnv()` discards inherited values and all earlier edits.
An empty value differs from removing the key. **Reject before launch**
an empty program, an empty key, `=` in a key or a NUL in any OS string.
Binary stdin can contain NUL.

Use the same search rules for `which` and spawning a bare program name.
`which` sees the parent environment. The launcher uses the child’s
effective `PATH`. Search absolute directories in order. If a relative
or empty search entry would supply the first match, report a lookup
error and suggest an explicit `./tool`. This follows [Go’s `ErrDot`
rule](https://pkg.go.dev/os/exec#ErrDot). A missing `PATH` requires an
explicit program path. Keep `which` optional for a simple availability
check. A lookup never guarantees that the later launch will succeed.

## When output is large

Collecting calls take a `maxOutputBytes: Int` argument. The default
is **8 MiB** across stdout and all captured stderr streams. Finch
counts bytes before text conversion.
An exact fit succeeds. The next byte stops the job with
`.outputLimitExceeded(limit)`. Reject negative limits. Zero permits
only empty captured output. Inherited, discarded and directly piped
bytes never enter the capture budget. Keep automatic error previews
short, at most 4 KiB of source bytes, with truncation indicated.

For larger jobs, send output directly to the terminal with
`stdoutInherit()` and `stderrInherit()`, or consume byte chunks.

Count output without retaining it. Drain diagnostics
even though this particular caller only wants a byte count.

```finch
import process

func main() -> Result<Void, process.ProcessError> {
    let cmd = process.Command.new("printf").args(["%s", "Finch"])
    var count = 0
    let status = process.stream(cmd) { chunk in
        match chunk {
            case let .stdout(data) => { count += data.count }
            case .stderr(_) => {}
        }
        return .ok(())
    }?
    precondition(status.success())
    print(count)
    return .ok(())
}
```

This prints `5`. `stream` takes a command and an unlabeled
`(process.OutputChunk) -> Result<Void, process.ProcessError>` closure.
It returns `Result<process.ExitStatus, process.ProcessError>`. Run
callbacks serially on the calling task. They may use a task-local
[file writer](files-and-directories.md#working-with-an-open-file).
A callback error stops the child and propagates after cleanup.

Drain both pipes concurrently with bounded per-pipe queues. Back up
the producer when its queue fills. Preserve order within a pipe.
Across pipes the caller sees whichever chunk becomes available first.
A chunk can split a line or a UTF-8 scalar. Feed bytes to an incremental
decoder for text. A request to merge stderr into stdout should connect
both to one OS pipe at launch. Two separate reader threads cannot
reconstruct the writer’s order.

### Measuring the streaming example

[`process_stream.finch`](../../../examples/process_stream.finch) counts the
output of `dd` without retaining the chunks. It leaves the block size
at 64 KiB and changes the number of blocks from 32 to 2,048. In five
alternating runs on macOS arm64 with an optimized Finch executable and
runtime, `/usr/bin/time -l` reported the following median peak resident
sizes for the Finch parent.

| Bytes read | Largest callback | Median peak resident bytes |
| ---: | ---: | ---: |
| 2,097,152 | 16,384 | 8,470,528 |
| 134,217,728 | 16,384 | 8,503,296 |

```sh
cargo build --release -p finchc -p finch-rt
target/release/finchc build examples/process_stream.finch --release \
    --runtime-lib target/release/libfinch_rt.a -o target/process-stream
/usr/bin/time -l target/process-stream
FINCH_LARGE_STREAM=1 /usr/bin/time -l target/process-stream
```

Each pipe can queue four 16 KiB chunks. Dequeuing a chunk wakes a
waiting reader. This limits the bytes held by the runtime while a
callback is slow. The callback can still allocate or retain its own data.
The measured peak varies with the platform and runtime build.

## Interactive children

*Today.* Write a line, signal the end of input and get a line back.

```finch
import process

func main() -> Result<Void, process.ProcessError> {
    let echo = process.Command.new("cat")
    let line = process.withChild(echo, body: { child in
        child.writeStdinLine("hello")?
        child.closeStdin()
        let reply = child.readStdoutLine()?
        let status = child.waitWithTimeout(timeoutMs: 2000)?
        precondition(status.success())
        return .ok(reply.unwrapOr("no reply"))
    })?
    print(line)
    return .ok(())
}
```

It prints `hello`. `closeStdin()` tells `cat` there will be no more
input. `waitWithTimeout` limits the wait for exit. It cannot interrupt
an earlier blocked read. [`withChild`](../../../stdlib/process/process.finch)
owns cleanup if the body exits early.

Keep one task in charge of `Child`. **Reject at compile time** sharing
that handle across child tasks. For a program that produces a lot of
both streams, use `stream`. An interactive caller reading only stdout
could otherwise wait forever on a child blocked writing stderr.

Start readers before feeding a configured input payload. The original
launcher could block writing input while both output pipes were full. Keep
`stdinText` and `stdinBytes` as finite input followed by EOF. Use an
explicit interactive pipe for `withChild` by default and preserve an
explicit `stdinNull()`. The runtime must be able to distinguish them.

Bound unread interactive output, including an unterminated line.
If the unread budget is exceeded, fail with the limit error and wake
all pending operations. This prevents the two-stream deadlock above
without unbounded allocation. Return `nil` only for clean line EOF.
Keep a final line without a newline. Empty lines return `.some("")`.

## Deadlines and cleanup

*Regression.* Run `sleep 1` with `.timeoutMs(50)` feeding a `printf`
that writes `done` and exits immediately. On macOS both native builds
return success after waiting for the sleeping child. Finch [chooses the
largest stage timeout](../../../stdlib/process/process.finch),
[checks only the last process](../../../crates/finch-rt/src/batteries_sys/process_rt.rs)
and then waits for the others without that deadline.

Start a monotonic timer before the first launch. The
earliest positive command limit, optional `pipeline(..., timeoutMs:)`
limit or [enclosing task deadline](standard-library-gaps.md#let-children-see-the-time-left)
wins. Command limits apply to the entire connected pipeline, including
input, every child and drain of captured output. Zero means no local
limit. Reject a negative duration. The example must return
`.timedOut(50)` even if the last child succeeded.

1. Register each child immediately. Start draining owned pipes and
   feeding input concurrently. Propagate pipe setup and read errors.
   A reader failure must never look like a successful EOF.
2. A timeout, task cancellation, consumer failure or capture overflow
   stops admission of new stages. Record the first cause once. Close
   owned stdin handles and request termination of running children.
3. Give the children a short grace period, initially 250 ms. Kill
   surviving direct children and collect each exit status exactly once.
   Bound the remaining wait for pipes held by descendants. Close local
   endpoints and report `.incompleteOutput` if a normal exit leaves pipes
   open beyond the drain grace. Distinguish a pipe held open without
   progress from a slow callback processing buffered bytes.
4. Join internal workers before completing the scope. Preserve Finch’s
   normal cancellation path. A timeout initiates cleanup, so the
   function can return later than the requested limit. No promise
   extends to independently launched grandchildren.

The [process owner](../../../crates/finch-rt/src/batteries_sys/process_rt/owner.rs)
waits for the child. `Drop` and `onExit` signal the owner and release
a handle. `withChild` waits for cleanup on the ordinary task path,
including when the body fails. The owner also reaps a standalone child
abandoned by its last owner.

Handling Control-C in the **parent** is a separate operation. Use
[`process.withSignalCancel`](standard-library-gaps.md#stop-on-control-c)
to turn a registered signal into task cancellation. Keep
`ProcessSignal` on the child’s status for reporting how a child died.

## Testing without launching anything

*Today.* Inject a runner to test an exact command, its arguments and
its working directory. This never calls Git.

```finch
import process

func head<R: process.ProcessRunner>(_ runner: R, inFolder folder: String) -> Result<String, process.ProcessError> {
    let cmd = process.Command.new("git").args(["rev-parse", "--short", "HEAD"]).cwd(folder)
    let out = runner.run(cmd)?
    let checked = out.checkOk()?
    return checked.stdoutTrimmed()
}

func main() -> Result<Void, process.ProcessError> {
    let runner = process.MockProcessRunner.create()
    runner.pushStdout("1a4f209\n")
    print(head(runner, inFolder: "my project")?)
    let calls = runner.recordedCommands()
    precondition(calls.count == 1)
    precondition(calls[0].arguments() == ["rev-parse", "--short", "HEAD"])
    precondition(calls[0].cwdPath() == .some("my project"))
    return .ok(())
}
```

It prints `1a4f209`, the reply supplied by the test.
Keep [`ProcessRunner`](../../../stdlib/process/process.finch).
Change its pipeline result with the OS implementation. Give the mock
a separate queue for complete pipeline replies, including per-stage
errors. A single-command fixture must never manufacture successful
upstream statuses.

## Implementation and acceptance

1. Implement `shlex` in Finch. Give `Command.parse` and all single-string
   calls one validation path. Have the direct forms pass the resulting
   words to the existing argument-list API. Keep `Command.new` literal.
   Validate a whole pipeline before launching its first stage.
2. Fix builder ordering and validation in [`stdlib/process`](../../../stdlib/process/process.finch).
   Exercise both edit orders, `clearEnv`, empty values, arguments
   containing spaces, a missing executable and conflicting redirections.
3. Change the [runtime message format](../../../crates/finch-rt/src/batteries_sys/process_rt.rs)
   and Finch decoder together. Encode a bounded stage count followed
   by ordered status and stderr records and final stdout. Check lengths,
   tags, indices, truncated records and trailing bytes. Keep the
   distinction between a startup error, a signal and a normal exit.
4. Build one runtime owner for launch, pipes, deadline and reaping.
   Test stage two failing to start after stage one has launched, a
   fast last stage, early consumer exit, split UTF-8, invalid bytes,
   an inherited open pipe and cancellation while both pipes are full.
   Run with one scheduler worker and verify unrelated tasks progress.
5. Exercise interactive reads, exact byte limits and the first byte
   beyond the limit. Measure memory under sustained output. Verify
   every direct child is reaped and every descriptor is released.
   Use real helper executables for these tests. A mock never fills a pipe.
6. Update the [process guide](../../../guide/src/stdlib/fs-and-process.md).
   Port the existing pipeline examples and mock tests. Keep `runText`
   as a library convenience, with no new language syntax.
