# Calls that pass a shared object do not scale

**Status** — Measured on 23 December 2026 with a compiler from the day before. Not fixed.

Before a call, Finch adds one to the reference count of each object that it passes, and the
called function subtracts one at its end. With one task this costs little. When several
cores do it to the *same* object, they wait for each other. Eight tasks then finish fewer
calls together than one task does alone.

This program calls a small function 1,000,000 times in each task. The Mac has 18 cores, 6
of them fast.

| One shared object, only read | 1 task | 8 tasks |
| --- | --- | --- |
| Its field is read without passing the object | 9 ns | 10 to 14 ns |
| Its method is called | 15 ns | **1,420 ns** |
| It is a parameter | 18 ns | **1,430 ns** |
| A struct with the object is a parameter | 19 ns | **1,400 to 1,420 ns** |
| An array is a parameter | 19 ns | **1,370 to 1,430 ns** |
| It is a parameter of a trait method | 20 ns | **1,360 to 1,460 ns** |

The numbers are from two runs. In a separate run, tasks that each had their own object
stayed at 12 to 19 ns. A function that does more work loses less. Configuration, routes,
pools and other service objects are shared like this.

To see the cause, compare the two functions in the compiler's intermediate code:

```finch
class Config { let n: Int }

func read(_ c: Config, _ k: Int) -> Int { c.n &+ k }

func loop(_ c: Config, _ turns: Int) -> Int {
    var s = 0
    for i in 0..<turns { s = s &+ read(c, i) }
    return s
}
```

`finchc dump-mir` shows `RcInc` before the call in `loop` and `RcDec` in `read`.

## A possible fix

Let the caller keep the object alive during the call. The called function adds to the count
only if it stores the object. Swift passes most parameters this way. No program has to
change. If it is the rule for every call, it also covers traits and closures, where the
compiler cannot see the called function.

The compiler has a set of `borrowed_params` for each function, used today only for mutexes
and atomics. The change affects every call, so it needs the full proofs, sanitizer runs and
measurements on macOS and Linux. `scripts/test-scaling.py` should then cover a shared
object, which it does not measure today.
