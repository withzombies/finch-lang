# Programs, pipes and command text (`process`, `shlex`)

[API reference](../api/index.md) · [`process`](../api/process.md) · [`shlex`](../api/shlex.md)

Use `process.runText` when you expect a successful exit and UTF-8 output.
It keeps the final newline. For a fixed command you can put the program
and its arguments in one string. For data, pass an array.

```finch
import process

func main() -> Result<Void, process.ProcessError> {
    let title = process.runText("printf '%s' 'Field notes'")?
    let name = "May's notes (100%); final.csv"
    let line = process.runText("printf", args: ["%s\n", name])?
    precondition(title == "Field notes")
    precondition(line == name + "\n")
    return .ok(())
}
```

The child receives the filename as a single argument. The fixed `"%s\n"`
also tells `printf` to treat the percent sign in the name as data.

| What you need | Call | Success value |
| --- | --- | --- |
| Inspect a nonzero exit | `run(line)` or `run(program, args: words)` | `ProcessOutput` with `status`, `stdout` and `stderr` |
| Require a successful exit | `runChecked` with the same arguments | `ProcessOutput` or a `.nonZeroExit(status, detail)` error |
| Read successful output as text | `runText` with the same arguments | `String` or `.invalidUtf8` after the status check |
| Configure a working directory, environment or input | `runCommand(cmd)` | `ProcessOutput` |
| Connect commands directly | `pipeline([first, second])` | `PipelineOutput` with every stage's status |
| Read output incrementally | `stream(cmd) { chunk in … }` | `ExitStatus` |
| Exchange messages | `withChild(cmd) { child in … }` | The body's result |
| Evaluate a trusted script | `shell(script, args: values)` or `shellChecked` | Unchecked or checked `ProcessOutput` |

All calls return a `Result` with `ProcessError`. A program that fails to
start has no exit status. On a single command, handle `.notFound` or
`.permissionDenied` separately from a failed exit. An executable text
file without a valid interpreter never gets a second attempt in a shell.

## One command by default

`Command.parse` uses `shlex.split` and requires a nonempty first word.
It never expands wildcards, variables, comments or home directories.
A space or tab between words separates arguments. Adjacent quoted
and unquoted fragments form one word. Empty quotes preserve an empty
argument. A backslash outside quotes takes the next character literally.
Single quotes preserve their contents. Inside double quotes, a backslash
can escape a double quote, backslash, dollar sign or backtick.

```finch
import process
import shlex

func main() {
    let words = ["echo", "", "May's notes", "$HOME", "$(date)", "&&"]
    guard let line = shlex.join(words).ok() else {
        precondition(false)
        return
    }
    precondition(shlex.split(line) == .ok(words))
    precondition(shlex.split("a' b'c ''") == .ok(["a bc", ""]))
    precondition(process.Command.parse("echo 'a;b'").isOk)
    precondition(process.Command.parse("echo a;b").isErr)
}
```

`shlex.quote` renders one word. `shlex.join` renders a list for display
or a round trip through `split`. Keep literal argument lists as arrays
when launching. Use `Command.new(path).arg(value)` or supply `args: []`
for a program whose own path contains spaces.

**Reject before launch.** Outside quotes the one-line parser rejects
`;`, `&`, `|`, `<`, `>` and parentheses, including `&&` and `||`. Backticks
and `$(...)` are also rejected inside double quotes. Single quotes
make those characters literal. Newlines, carriage returns and NUL are
errors everywhere in command text. A trailing escape or an unclosed
quote reports the byte offset of its opener. `.commandLine(problem)`
carries a zero-based UTF-8 offset and a reason. Its description omits
the input, which might contain sensitive values.

```finch
import process
import testing

func main() {
    let runner = process.MockProcessRunner(runs: testing.Answers.inTurn([]))
    for line in ["a; b", "a && b", "a || b", "a $(b)", "a | b"] {
        precondition(runner.runLine(line).isErr)
    }
    precondition(runner.runs.asked().isEmpty)
}
```

An interpolated value becomes part of the text **before** parsing.
Warning `W0001` points to interpolation at these calls. A filename with
spaces could turn into several arguments. Build the fixed part once
and use `.arg(value)` to preserve the boundary. The program still decides
how to interpret its arguments. Use an option terminator such as `--`
where that program supports it.

## An explicit shell

For sequencing or command substitution, write the script as fixed source
and pass data to the script separately. On Finch's macOS and Linux
targets, `shell` uses `/bin/sh -c` with `finch` in `$0`. The first supplied
value goes in `$1`. Double-quote the expansion in the script.

```finch
import process

func main() -> Result<Void, process.ProcessError> {
    let name = "notes; draft && copy || $(date)"
    let script = #"printf '%s' "$1" && printf '%s' ' done'"#
    let out = process.shellChecked(script, args: [name])?
    precondition(out.stdoutText()? == name + " done")
    return .ok(())
}
```

`Command.shell(script)` builds the raw interpreter invocation for more
configuration. Its first appended argument supplies `$0`, so use
`.args(["finch", name])` to put the name in `$1`. `Command.shellWith`
selects a specific interpreter. Keep command source under application
control, including when launching an interpreter as the program itself.

## Builders, input and environment

`Command` is an immutable value. Each change returns a new command.
For each key the last edit wins. `.clearEnv()` clears inherited values
and earlier edits. Setting an empty value keeps the key present.
Removing the key makes it absent.

```finch
import process

func main() -> Result<Void, process.ProcessError> {
    let base = process.Command.new("printenv").arg("FINCH_LABEL")
        .clearEnv().env("PATH", "/usr/bin:/bin").env("FINCH_LABEL", "ready")
    let first = process.runCommand(base)?
    let second = process.runCommand(base.envRemove("FINCH_LABEL"))?
    precondition(first.stdoutText()? == "ready\n")
    precondition(!second.success() && second.stdout.isEmpty)
    return .ok(())
}
```

`.cwd(dir)` changes only the child directory. Relative program paths
like `./tool` start there. Bare names use the child's effective `PATH`.
If a relative or empty search entry would supply the first match, choose
an explicit path. If `PATH` is missing, supply a path or set `PATH`.
`process.which` checks the caller's environment. Use `currentDir`,
`currentPid`, `platform`, `args`, `envMap` and `envVar` to inspect the host.

**Reject before launch.** A program or environment key cannot be empty.
Keys cannot contain `=`. OS strings cannot contain NUL. Binary stdin
can carry any bytes. `.stdinText` and `.stdinBytes` send finite input
and then EOF. `.stdinNull()` gives immediate EOF and `.stdinInherit()`
takes input from the parent. Use `.stdoutNull()`, `.stderrNull()`,
`.stdoutInherit()` and `.stderrInherit()` to discard or inherit a stream.
`.mergeStderrToStdout()` shares one captured pipe between both outputs.

If a Finch program starts with a standard stream closed, Finch reserves
that slot with `/dev/null` before it opens any internal files. Reads
from a missing input see EOF and writes to a missing output are discarded.

Finch keeps pipes for unrelated commands separate, even when two tasks
launch programs at once. A reader sees EOF only after the last writer
closes. A grandchild that inherits a command's output can keep that
pipe open after the command exits. On macOS, a Rust library that starts a
program itself while Finch creates a pipe can pass that pipe on in the same way.

## Check every stage

A failed reader can still give a counter a clean EOF. The counter then
prints zero and exits successfully. Inspect both stages before using
that count.

```finch
import process

func main() -> Result<Void, process.ProcessError> {
    let read = process.Command.new("cat").arg("/dev/null/missing.csv")
    let count = process.Command.new("wc").arg("-c")
    let result = process.pipeline([read, count])?
    precondition(!result.stages[0].status.success())
    precondition(!result.stages[0].stderr.isEmpty)
    precondition(result.lastStatus.success())
    precondition(result.stdoutTrimmed()? == "0")
    precondition(!result.success())
    match result.checkOk() {
        case let .err(.stageFailed(index, _, _)) => precondition(index == 0)
        case _ => precondition(false)
    }
    return .ok(())
}
```

`stages` is in launch order. Each entry has `status`, `stderr` and
`stderrText()`. Only the final stdout is captured. `checkOk()` reports the
rightmost failing stage, indexed from zero. A launch failure instead
returns `.stageStartFailed(index, reason)` after cleaning up earlier
children. A consumer can deliberately stop reading, so inspect the
producer's signal when expecting a broken pipe. `status.code()` and
`status.signal()` distinguish an exit code from termination by a signal.

**Reject before launch.** Supply 1–64 commands. Only the first can set
stdin, and only the last can redirect stdout or merge stderr into it.
Each stage accepts up to 4,096 arguments, 4,096 environment settings
and 4,096 removals.

### Test a pipeline without starting a process

`MockProcessRunner` has the [answers](../testing-formatting-and-editors.md#stand-in-for-something-else)
to two questions: `runs` for `run` and `runLine`, and `pipelines` for `pipeline`, even with
just one stage. `ProcessOutput.succeeded(text)` is what a command returns that wrote `text`
and ended with 0. Construct a `PipelineOutput` with one `StageOutput` per command, in
command order. A command without an answer ends the test.

```finch
import process
import testing

func main() {
    let read = process.Command.new("read-data")
    let filter = process.Command.new("filter")
    let failed = process.StageOutput(
        status: process.ExitStatus.exited(2),
        stderr: "no data".utf8.toArray()
    )
    let done = process.StageOutput(status: process.ExitStatus.exited(0), stderr: [])
    let runner = process.MockProcessRunner(
        runs: testing.Answers.inTurn([.ok(process.ProcessOutput.succeeded("ready"))]),
        pipelines: testing.Answers.inTurn([.ok(process.PipelineOutput(stages: [failed, done], stdout: []))])
    )
    guard let result = runner.pipeline([read, filter]).ok() else {
        precondition(false)
        return
    }
    precondition(result.lastStatus.success())
    precondition(!result.success())
    precondition(result.checkOk() == .err(.stageFailed(0, failed.status, "no data")))
    precondition(runner.run(read).andThen { out in out.stdoutText() } == .ok("ready"))
}
```

## Memory and deadlines

Collecting calls default to `maxOutputBytes: 8_388_608` (8 MiB total for
captured stdout and all captured stderr). An exact fit succeeds. The
next byte returns `.outputLimitExceeded(limit)`. Zero permits empty
output. Negative budgets or timeouts are invalid. Status errors include
a preview of at most 4 KiB of source bytes. Use `stdoutText()` and
`stderrText()` for strict UTF-8 and `stdoutTrimmed()` only when whitespace
is insignificant.

Use `stream` for sustained output. It drains both pipes, queues up to four
16 KiB chunks per stream and calls the closure serially on your task.
A chunk can end midway through a UTF-8 scalar. Returning an error stops
the child and preserves your error.

```finch
import process

func main() -> Result<Void, process.ProcessError> {
    var count = 0
    let status = process.stream(process.Command.new("cat").stdinText("🐦")) { chunk in
        match chunk {
            case let .stdout(bytes) => { count += bytes.count }
            case .stderr(_) => {}
        }
        return .ok(())
    }?
    precondition(status.success() && count == 4)
    return .ok(())
}
```

The shortest `.timeout(limit)` among stages, `pipeline(..., timeout: .some(limit))`
or the [enclosing deadline](tasks.md) limits the whole job. `nil` sets
no local deadline. With zero, nothing starts and the result is
`.err(.timedOut(limit))`. Timeout or cancellation starts cleanup. Finch closes
its pipes, requests termination, gives direct children up to 250 ms to
exit, kills survivors and reaps each child. Cleanup may finish after the
deadline. Independently started grandchildren can outlive the job.

When all commands have ended, Finch reads everything that they wrote. This
has no limit of its own, so a busy program loses nothing. Then every pipe
must close within 250 ms. If a grandchild or another process still holds one
open, the call fails with `.incompleteOutput`, because more output could
still arrive. Send the output of a background program to a file or to
`/dev/null` when the command that starts it should end first.

A child can exit without reading its whole input. The parent still drains
the output and reports the child's exit status. A write through an
interactive child reports a closed pipe. Finch resets `SIGPIPE` to the
default for launched programs so an ordinary producer can stop when
the next stage closes its input.

An expired local command timeout returns a `ProcessError`. When the outer
task is cancelled during a wait, Finch cleans up and leaves that task's
body before the next statement. The process helpers arrange to reap the
child even on that path.

## Open files in a child

A Finch program [raises its limit for open files](../files-and-networking.md#how-many-files-a-program-can-have-open)
when it starts. Every program that you start with `process` gets the soft limit back that
your program was started with, because it can be an old one that can't handle more.
The hard limit is the same for both, so a child can raise its own.

```finch
import process

func main() -> Result<Void, process.ProcessError> {
    // The limit of the shell that started this program, such as 256.
    let limit = process.shellChecked("ulimit -Sn")?
    print(limit.stdoutTrimmed()?)
    return .ok(())
}
```

If a Rust or C library in your program changes the limit later, Finch leaves that
choice alone, and children inherit it.

## Interactive children

`withChild` opens a writable input pipe by default. `closeStdin` tells
the child that no more requests are coming. An empty line is `.some("")`,
a final line without a newline still counts, and clean EOF returns `nil`.

Finch parks the calling task while it waits for output, an exit status or
room in a full input pipe. A sibling on the same worker can still cancel
that wait. A `waitWithTimeout` that runs out of time leaves both pipes and
the child available for your next call.

**When a child ends.** `withChild` and `child.use` end it when their block
ends, also on an error or a cancellation. After a bare `spawn`, the final
release of the `Child` does that. The limit from `.timeout(limit)` ends it too,
and so does a [deadline](tasks.md) that was already around the call that
started it. A `withTimeout` around other work in the same task does not
touch the child. `run`, `runCommand` and `pipeline` wait for their children,
so there a cancellation of the waiting task ends them.

If the child stops reading, a write can wait indefinitely. Set a deadline
on the command. When you know the whole input in advance, prefer
`process.runCommand(cmd.stdinText(text))`. It drains the output while
feeding the input, even when the child writes before it reads.

```finch
import process
import time

func main() -> Result<Void, process.ProcessError> {
    let cmd = process.Command.new("cat").timeout(time.Duration.seconds(3))
    let reply: String? = process.withChild(cmd) { child in
        child.writeStdinLine("ping")?
        child.closeStdin()
        let line = child.readStdoutLine()?
        let status = child.wait()?
        precondition(status.success())
        return .ok(line)
    }?
    precondition(reply == .some("ping"))
    return .ok(())
}
```

Some programs talk while you are still sending. Tasks can share the child,
so one task can write while another reads. Each write stays whole, and each
line goes to one reader. If a write is cancelled halfway, later writes
return `.closed`, because they would continue the unfinished one.

```finch
import process
import time

func main() -> Result<Void, process.ProcessError> {
    let cmd = process.Command.new("cat").timeout(time.Duration.seconds(3))
    let seen: Int = process.withChild(cmd) { child in
        withScope { scope in
            scope.spawn {
                for n in 1..<101 { _ = child.writeStdinLine(f"job {n}") }
                child.closeStdin()
            }
            var lines = 0
            while let line = child.readStdoutLine()? {
                precondition(line.hasPrefix("job "))
                lines += 1
            }
            return .ok(lines)
        }
    }?
    precondition(seen == 100)
    return .ok(())
}
```

If you already called `spawn`, use
`child.use` to give it a fixed end point. It finishes reaping before
returning and preserves an error from the block. On cancellation it
requests termination and leaves reaping to the process owner. A retained
alias can no longer interact with that child.

```finch
import process

func main() -> Result<Void, process.ProcessError> {
    let child = process.spawn(process.Command.new("cat"))?
    let echo = child.use { running in
        running.writeStdinLine("hello")?
        running.closeStdin()
        return running.readStdoutLine()
    }?
    precondition(echo == .some("hello"))
    precondition(child.tryWait() == .err(.closed))
    return .ok(())
}
```

`closeStdin` is part of the conversation with the child. A program like
`cat` waits for end of input before exiting. Call `wait` when you need
the exit status. Otherwise the final release of an unclosed `Child`
also schedules cleanup. `tryWait` polls and
`waitWithTimeout(_:)` limits only that wait. The child can keep
running. Use `requestTerminate` for a graceful stop and `kill` for an
immediate stop. Unread interactive bytes share the same 8 MiB default
limit. Prefer `stream` when either pipe can produce a lot of data.
