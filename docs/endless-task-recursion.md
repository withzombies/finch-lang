# Bug — Recursion that starts tasks still uses all memory

**Status** — Partly fixed. Examples 1 and 2 now stop with a message and a
source line. Examples 3, 4 and 5 still use all memory. See
[what changed](#what-changed).

**Severity** — High. A small mistake can use all the memory on the machine.
In a server that starts tasks while following user data, a loop in that data
can do the same.

**Affected** — Measured on `main` at `38bf0b2`, in debug and release builds on macOS
arm64. Linux was not tested.

**Related** — [Endless recursion](endless-recursion.md) covers ordinary calls.
That fix is on `main` and does not cover this case.

## Summary

A function that starts a task which runs the same function again never stops.
Memory grows until something kills the process, and Finch prints nothing.

The 1 GiB stack limit does not help. It applies to each task separately, and
here every task makes one call and then waits.

**Expected:** the program stops quickly with a message and a source line.
**Actual:** memory passes 4 GiB in three to four seconds and keeps growing.

## What changed

No new limit was added. Recursive tasks now need fewer stacks:

- The last `par let` before a wait runs on its parent's stack.
- A queued task has no stack until a worker first runs it.
- A waiting parent can run a child that no worker has started.
- More ordinary calls that end a function become loops.

Release builds, one run each, on an 18-core machine that was also running
tests. A watchdog killed examples 3 and 4 at 4 GiB and example 5 at 20 GiB.

| Example | Result | Time | Peak memory |
| --- | --- | --- | --- |
| 1. `par let` | Stack overflow message | 0.8 s | 1.4 GiB |
| 2. Three functions | Stack overflow message | 0.6 s | 1.4 GiB |
| 3. `scope.spawn` | Killed | 5.9 s | over 4 GiB |
| 4. Loop in the data | Killed | 6.0 s | over 4 GiB |
| 5. Two tasks per call | Killed | 11.4 s | over 20 GiB |

In examples 3 and 4, other workers sometimes take the child before its
parent can. Each time the chain moves to a new stack, so no single stack
reaches its limit. Example 5 keeps one deep stack on each worker. With 18
workers that alone allows about 25 GiB, plus the queued tasks.

Programs that end use much less memory:

| Program | Before | After |
| --- | --- | --- |
| Two `par let` calls per level, 17 levels | 1,095 MiB | 75 to 83 MiB |
| 20,000 nested `scope.spawn` | about 360 MiB | 108 to 171 MiB |
| 20,000 nested `par let` | about 360 MiB | 17 to 25 MiB |

One case costs more. Starting 200,000 nearly empty children takes the
same time but about 50% more CPU (3.1 s to 4.6 s).

The sections below describe the original bug. The cause still applies to
examples 3 to 5.

## Examples

> These programs fill memory within seconds. Be ready to kill the process.

### 1. `par let`

```finch,ignore
func total(_ n: Int) -> Int {
    par let rest = total(n + 1)
    return rest + 1
}

func main() { print(total(0)) }
```

### 2. Three functions

The number of functions in the loop makes no difference.

```finch,ignore
func a(_ n: Int) -> Int {
    par let next = b(n + 1)
    return next + 1
}

func b(_ n: Int) -> Int {
    par let next = c(n + 1)
    return next + 1
}

func c(_ n: Int) -> Int {
    par let next = a(n + 1)
    return next + 1
}

func main() { print(a(0)) }
```

### 3. `scope.spawn`

```finch,ignore
func visit(_ n: Int) {
    withScope { scope in
        scope.spawn { visit(n + 1) }
    }
}

func main() { visit(0) }
```

### 4. A loop in the data

This code is fine for a real folder tree. Here two folders contain each other.
If users can create that data, they can take the server down.

```finch,ignore
struct Folder { let children: [Int] }

func visit(_ folders: [Folder], _ index: Int) {
    withScope { scope in
        for child in folders[index].children {
            scope.spawn { visit(folders, child) }
        }
    }
}

func main() {
    visit([Folder(children: [1]), Folder(children: [0])], 0)
}
```

### 5. Two tasks per call

This is the hardest case to stop. The number of tasks can double at each
level, so memory runs out while the recursion is still shallow.

```finch,ignore
func total(_ n: Int) -> Int {
    par let left = total(n + 1)
    par let right = total(n + 1)
    return left + right
}

func main() { print(total(0)) }
```

## Original results

A watchdog killed each program once it passed 4 GiB. The programs measured
here also counted the tasks they started. Each ran once per profile.

| Example | Debug | Release | Calls counted | Depth reached |
| --- | --- | --- | --- | --- |
| 1. `par let` | 3.9 s, killed | 4.1 s, killed | 225,000 | 225,000 |
| 2. Three functions | 3.0 s, killed | 3.1 s, killed | 225,000 | 225,000 |
| 3. `scope.spawn` | 3.9 s, killed | 4.3 s, killed | 225,000 | 225,000 |
| 4. Loop in the data | 3.7 s, killed | 3.1 s, killed | 225,000 | 225,000 |
| 5. Two tasks per call | 3.4 s, killed | 3.6 s, killed | 210,000 to 215,000 | 16 to 18 |

Counts are rounded, and example 2 was counted once per three calls. Each
waiting task costs about 19 KiB of memory.

### Programs that must keep working

A fix has to allow these. Both finished normally before the change.

| Program | Time | Peak memory |
| --- | --- | --- |
| `par let` recursion 10,000 levels deep that ends | 0.3 to 0.7 s | 0.18 GiB |
| 100,000 tasks sleeping in one scope | 3.0 to 3.3 s | 1.6 to 1.7 GiB |

```finch
func total(_ n: Int) -> Int {
    if n == 0 { return 0 }
    par let rest = total(n - 1)
    return rest + 1
}

func main() { precondition(total(10_000) == 10_000) }
```

## Cause

Each new task starts with its own stack and its own count of stack used.
[`segments.rs`](../crates/finch-rt/src/sched/segments.rs) checks that count
when a stack grows, but these stacks never need to grow.

The scheduler in [`worker.rs`](../crates/finch-rt/src/sched/worker.rs) starts a
task without checking how many are alive or how deeply they are nested. The
runtime already counts live tasks in `live_tasks`, but does not limit them.

The [guide](../guide/src/green-threads.md) says there is no limit on the
number of tasks, so this is a gap in the design and not a broken check.

### The tail call case is already safe

When a function only returns the answer of its own `par let` call, the
compiler keeps [one child task](../guide/src/green-threads.md#recursive-calls-and-task-count)
and turns the recursion into a loop:

```finch
func sum(_ n: Int, _ total: Int) -> Int {
    if n == 0 { return total }
    par let rest = sum(n - 1, total + n)
    return rest
}

func main() { precondition(sum(1_000_000, 0) == 500_000_500_000) }
```

This finishes in under 0.2 s and 8 MiB. Without a base case it runs forever
at the same size, like any endless loop.

The examples above do not qualify. Small changes also lose the optimization.
Each of these used to pass 4 GiB in about 2.5 s. Both now stop with the
stack overflow message at about 1.4 GiB, in both profiles:

- two functions that return each other's `par let` answer
- a tail call that also passes an array, since only scalar arguments qualify

Covering more tail calls would save memory in valid programs. It would not
fix this bug, because `rest + 1` still needs its parent to wait.

## Workaround

For two `par let` calls per level, run the work in a pool. A worker that already holds a slot runs nested
`par let` calls itself, so the stack limit applies again:

```finch,ignore
import tasks

func total(_ n: Int) -> Int {
    par let left = total(n + 1)
    par let right = total(n + 1)
    return left + right
}

func main() { print(tasks.withPool(limit: 4) { total(0) }) }
```

This stops with the stack overflow message in 1.6 s at 4.9 GiB, in both
profiles. Each of the four slots can fill its own stack, so a smaller limit
uses less memory. It was tested only with `par let`.

For user data, keep a set of visited items or limit the depth.

## Remaining fix

Limits were put off until the cheaper changes were in. Two are needed,
because neither covers every example.

1. **Nesting depth.** Give each task its parent's depth plus one, and stop
   the program past a limit. A task already copies its parent's deadline when
   it starts, so depth can travel the same way. This stops examples 3 and 4.
   A server with many connections is wide but shallow, so it is unaffected.
2. **Total live tasks or total task memory.** Example 5 passed 4 GiB at
   depth 18, where a depth limit would not notice. This limit must be well
   above 100,000 tasks.

The message should name the cause and the line that started the task:

```text
finch runtime trap: too many nested tasks, probably endless recursion, at main.finch:2:5
```

### Tests

- Each example above stops with the message and line, in both profiles.
- Both programs that must keep working still pass.
- A Kani proof covers the depth count, including the exact limit and one
  past it. A deliberately broken limit must fail the proof.
- `scripts/profile-runtime.py --no-trace` and `--suite bursts` still pass,
  since the change is in the path that starts every task.

## Open questions

1. What should the depth limit be? It must be above 10,000. At 100,000 a
   chain would use about 1.8 GiB before it stopped.
2. Should the second limit count tasks or memory? Tasks are already counted.
   Memory is closer to the real problem.
3. Should either limit be configurable? A server on a small machine may want
   a lower one.
4. Should passing a limit stop the program, or fail only the scope that
   started the task? Stopping matches the stack limit, but one bad request
   would still take a server down.

## Found in the same tests

These are separate problems and need their own fixes.

- **No location for some stack overflows.** With trait methods and `parMap`,
  the message ends at *in the function* and gives no file or line.
- **A silent wait.** A function that holds a `Semaphore` permit and calls
  itself waits forever once the permits run out. Memory stays low and nothing
  is printed. An actor in the same position reports a deadlock.
