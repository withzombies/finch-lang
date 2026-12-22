# Bug — Endless recursion uses all memory instead of stopping

**Status** — Fixed on `main` for ordinary calls in "Stop endless recursion and
explain the remaining silent traps". Recursion that starts tasks still uses
all memory and has [its own report](endless-task-recursion.md). Other limits
are listed [below](#still-open).

**Severity** — High. A one-line mistake can make the whole machine
unresponsive. In a server, input that causes endless recursion could do
the same.

**Affected** — `main` at `91738a1`, in debug and release builds on macOS
arm64. Linux uses the same stack growth code but was not measured.
Segmented stacks arrived in `f2d1d9a`, the likely origin.

## Summary

A function that never stops calling itself keeps receiving more stack until
the machine runs out of memory. Finch prints no error. One program reached
54 GiB in about four seconds on a machine with 128 GiB.

**Expected:** the program stops quickly and names the function.
**Actual:** memory grows with no output until something kills the process.

## Examples

> On an affected build, the first four examples fill memory within seconds.
> Be ready to kill the process.

### A missing base case

```finch,ignore
func total(_ n: Int) -> Int {
    total(n + 1) + 1
}

func main() { print(total(0)) }
```

### Two functions that call each other

Each has a base case, but a negative number never reaches it.

```finch,ignore
func isEven(_ n: Int) -> Bool { if n == 0 { true } else { isOdd(n - 1) } }
func isOdd(_ n: Int) -> Bool { if n == 0 { false } else { !(!isEven(n - 1)) } }

func main() { print(isEven(-1)) }
```

### A loop in the data

The code is fine for valid data. Here two folders are each other's parent.
If the data comes from users, this is a way to attack a server.

```finch,ignore
struct Folder { let name: String  let parent: Int }

func path(_ folders: [Folder], _ index: Int) -> String {
    let folder = folders[index]
    return path(folders, folder.parent) + "/" + folder.name
}

func main() {
    let folders = [Folder(name: "a", parent: 1), Folder(name: "b", parent: 0)]
    print(path(folders, 0))
}
```

### Several tasks at once

Memory fills faster.

```finch,ignore
func total(_ n: Int) -> Int { total(n + 1) + 1 }

func main() {
    withScope { scope in
        for i in 0..<8 { scope.spawn { print(total(i)) } }
    }
}
```

### Deep recursion that ends

This is valid and must keep working.

```finch
func total(_ n: Int) -> Int { if n == 0 { 0 } else { total(n - 1) + 1 } }

func main() { precondition(total(1_000_000) == 1_000_000) }
```

## Results

The affected build was killed once it passed 8 GiB. These are debug builds,
one run each. Release builds behaved the same way.

| Example | Affected build | With the fix |
| --- | --- | --- |
| Missing base case | 8 GiB in 1.5 s, killed | Stops in 0.23 s, 0.71 GiB peak |
| Two functions | 8 GiB in 1.8 s, killed | Stops in 0.23 s, 0.74 GiB peak |
| Loop in the data | 8 GiB in 2.6 s, killed | Stops in 0.26 s, 0.74 GiB peak |
| Eight tasks | 8 GiB in 1.0 s, killed | Stops in 0.52 s, 5.64 GiB peak |
| One million calls | Works, 0.11 GiB peak | Works, 0.09 GiB peak |

## Cause

Each task starts with a 64 KiB stack. When a call will not fit,
`rt_stack_call` in [`segments.rs`](../crates/finch-rt/src/sched/segments.rs)
adds a segment, usually 128 KiB. Nothing counted how much a task already
had, so growth never stopped.

## Fix

Each task counts the stack it has added. Passing 1 GiB stops the program:

```text
finch runtime trap: stack overflow, probably endless recursion, in the function at direct.finch:1:1
```

A [native test](../crates/finchc/tests/trap_messages.rs) covers the message
and line in both profiles. A Kani proof covers the limit and fails when the
limit is deliberately broken.

## Still open

- **The limit is per task.** Many runaway tasks can still use a lot of
  memory together, as the eight tasks show. If each call starts another task,
  the limit never applies. See
  [recursion that starts tasks](endless-task-recursion.md).
- **It stops the whole program.** A request that triggers this still takes
  the server down, though no longer the machine. Code that follows user data
  should limit its depth or use a loop.
- **The limit cannot be changed.** Valid recursion that needs more than
  1 GiB of stack now stops too.
