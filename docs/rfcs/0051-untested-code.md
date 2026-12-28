# RFC 0051: Show the code that no test runs

**Status:** Accepted by Ryan on 27 December 2026, with every recommendation. Steps 1, 2 and 4 of the plan are done, and `--lcov` of step 3. *Today* describes the compiler at `305a65c6` (27 December 2026). Examples marked `ignore` show the proposal and do not compile. It takes over `finch test --coverage` from the future possibilities of [RFC 0050 on generated tests](0050-generated-tests.md#future-possibilities).

## Summary

Ryan: "should we have some sort of code coverage metric for test coverage? something that points out untested code?"

`finch test --coverage` runs the tests and then lists the code that none of them reached:

```text
src/parser.finch
  171-173  func isAsciiDigit            no test calls it
  176      `isAsciiAlpha(code) || ...`  the left side is always true
  182      else of `guard let first`   never runs
  189      `if !isSchemeChar(Int(b))`  never runs
src/uri.finch
  251-252  else of `if let (key, value)`  never runs

uri: 5 places that no test reaches, of 214
```

It lists **places and not only a number**, because "nobody tests this error path" tells a person what to do and "98%" does not. It looks at **branches inside a line** too. It says **yes or no and never how often**, so tests stay parallel and nearly as fast as before. `--changed main` shows only the lines of a branch, which is the form that fits a review.

I recommend building it after the first version of `finch mutate`, which already has most of the parts, and before its other 41 kinds of changes. There should be no percentage to reach.

## Motivation

This is part of `stdlib/uri` today:

```finch,ignore
func isSchemeChar(_ code: Int) -> Bool {
    isAsciiAlpha(code) || isAsciiDigit(code) || code == 43 || code == 45 || code == 46
}
```

The numbers are `+`, `-` and `.`. I removed everything after `isAsciiAlpha(code)`, so that Finch refuses `git+ssh://host` and every scheme with a digit. Then I ran the tests of the module:

```text
tests passed:
14
```

No test has such a scheme, and nothing says so. The people who wrote these tests did not decide to leave this out. They did not know.

`finch mutate` finds this place, and four more in `uri` that no test reaches. It needs to change the code and run tests again for that, and it reports 97 entries for this module, of which 13 say `no test comes here`. The others ask a harder question. Somebody who only wants to know where tests are missing has to pick 13 lines out of 97.

The two commands answer different questions:

| | Finds | Does not find |
| --- | --- | --- |
| `finch test --coverage` | Code that no test runs | Code that runs while nobody checks its result |
| `finch mutate` | Both, where it has a change to make | Places without an operator or a condition, such as a call in an `else` |

## Guide-level explanation

### Find what is not tested

```sh
finch test --coverage                    # the whole package
finch test --coverage --changed main     # only lines that differ from a branch
finch test --coverage parsesPort         # only what this test reaches
```

The tests run as always, each in a process of its own, and their failures come first. After them comes the list. An entry is one of these:

| Entry | What to do |
| --- | --- |
| `no test calls it` | Write the first test of this function, or remove it |
| `never runs` | Add a test that takes this branch |
| `the left side is always true`, `is always false` | Add a test in which the right side decides |
| `the condition is always true`, for an `if` without `else` | Add a test in which it does not hold |
| `always has a value`, for `a ?? b` and `a?.b`. Since question 225 only with `-v` | Add a test with `nil` |
| `never fails`, for `call()?` | Add a test in which the call returns an error |

A function that no test calls is one entry. Its branches are not listed again.

An entry is a question and not a fault. An error path that needs a full disk may not be worth a test. Say so above the line, in the form that `finch lint` and `finch mutate` use:

```finch,ignore
// finch-coverage: allow(untested)
case .err(e) => return .err(.disk(e))
```

The last line counts those apart: `5 places that no test reaches, of 214, and 2 allowed`.

### In a review

```sh
finch test --coverage --changed main --deny-untested
```

This fails if the lines of the branch hold a place that no test reaches. Old code is not affected, so a project can begin on any day.

### In an editor or on a website

```sh
finch test --coverage --lcov target/coverage.info
```

LCOV is the format that most editors and services read. Finch writes the number of *tests* that reach a line in the field for how often it ran.

### What it does not tell

Code that runs is not code that is tested. This test reaches every place of `parse` and checks nothing:

```finch
@Test
func parses() {
    _ = Int.parse("12")
    _ = Int.parse("x")
}
```

`finch mutate` is the command for that. Use coverage to see where tests are missing, and mutation to see whether the tests notice anything.

## Reference-level explanation

### Places

The compiler divides each body into places. A place is where execution can take a way that it did not have to take:

- the start of a function, method, `init`, computed property, `drop` or closure;
- each branch of `if`, `guard` and `match`, and an `else` that is not written, which has the condition as its place;
- the body of a loop;
- the right side of `&&`, `||` and `??`, the rest of a chain after `?.`, and the early return of `?`;
- the code after a statement that can leave the block early, such as one with `?` or an `if` that returns.

A place belongs to the smallest written code that it covers. A line is reached if every place on it is reached, partly reached if only some are, and it does not count if it holds none, as for a comment, a type or a closing brace.

Only **written** code has places. Derived methods, defaults that the compiler fills in and the harness of the tests have none. The compiler knows this from the syntax tree, as `finch mutate` does, and no name or pattern decides.

Four rules follow from how Finch compiles:

- **A generic function counts once.** It is reached if any of its forms is.
- **A function without a caller is listed.** Such a function never becomes machine code, so the list of places comes from the checked program and not from the compiled one.
- **Test code has no places:** `*_tests.finch`, `tests/`, and functions with `@Test`.
- **Only the package itself counts**, and with `--workspace` each of its packages. The library and dependencies do not.

A trap is not a way out of a block, so code after a call that traps counts as reached. The test has then failed or expected the trap, and marking every call would cost much more.

### Marks, not counters

A program for coverage has one byte for each place. The code at a place reads its byte. If it is zero, the code sets it and appends the number of the place to the log of the test case. Afterwards the place costs one read and one jump.

- **Parallel tasks do not meet.** After the first time, all cores only read the byte, and a read keeps it in the cache of each. A shared counter would move between cores for every call, which is what [RFC 0027](0027-shared-object-calls.md) removed from the runtime.
- **Tasks may move.** Nothing is kept for a thread.
- **A crash loses nothing.** The log has an entry as soon as a place is reached, so a test that traps, runs out of time or is stopped still counts. It is the log that `finch test` already reads.
- **Memory is bounded** by one byte and one entry for each place and process. The runner keeps one number for each place.
- **The result does not depend on the number of workers**, except where the program itself does.

`finch mutate` has this mechanism for its changes: `note` in `crates/finch-rt/src/test_changes.rs`. Coverage uses the same function with another kind of record. The marks are in no other build, and `--coverage` can be used with `--release`, though inlining and other optimizations then have less to work with.

### Options

| Option | Meaning |
| --- | --- |
| `--coverage` | Print the list after the tests |
| `--changed <branch>` | Only lines that differ from the branch, with the rules of `finch mutate --changed` |
| `--deny-untested` | Exit 1 if the list has an entry |
| `--lcov <path>` | Also write an LCOV file |

`--changed`, `--deny-untested` and `--lcov` without `--coverage` are an error that names the missing option. If a test fails, the exit code is that of the failure, and the list says that it is incomplete.

The list is sorted by file and line, so two runs can be compared. With `-v` each file also gets its share, as `src/parser.finch: 61 of 64`.

The LCOV file has `SF`, `FN`, `FNDA`, `DA` and `BRDA` records with paths from the root of the package. LCOV 2.2 replaced `FN` by `FNL` and `FNA` and [still reads the old form](https://man.archlinux.org/man/geninfo.1.en), so the old one works everywhere.

## Drawbacks

- One more kind of build, with a cached program of its own.
- Some entries are not worth a test, and people may write empty tests to make them go away. This is why there is no percentage to reach.
- One list more to keep right: each new form in the language has to say which places it has.
- Tests run slower with it, a loop of small calls more than twice as slow. See [What was checked](#what-was-checked).

## Rationale and alternatives

**Do nothing.** `finch mutate` names most of these places. It is the better judge of tests, but it runs longer, and it has no entry for code without an operator, such as an `else` that only calls something.

**A filter of `finch mutate`**, such as `--untested`. It would be the smallest step. It misses the same places, and the name does not suggest it to somebody who looks for coverage.

**Lines only**, as in Bun and in Go's blocks. The example shows why not: the line `isAsciiAlpha(code) || isAsciiDigit(code) || ...` runs in most tests of `uri`, and its right side in none.

**Every outcome of every condition, or MC/DC.** Clang offers both. For `a && b` this also asks for a test where `b` is false. `finch mutate` asks the same with `condition` and `side`, and checks in addition that a test notices. One of the two is enough.

**Count how often each place runs.** Useful for a profile, and a profiler does it better. The count costs a write to shared memory at each place.

**Breakpoints or samples from outside**, as in kcov. They need no other build. They see lines of machine code, so generated and inlined code appears in the list, and branches inside a line do not.

**A library.** It could not see branches.

**A required percentage**, which Bun, Jest and many services offer. See below.

## Prior art

| System | What it does | What it teaches |
| --- | --- | --- |
| **Go** | [Adds counters to the source, one for each block](https://go.dev/blog/cover). `f() && g()` is one block. Yes-or-no costs about 3%, and counters that are safe for parallel tests "can be quite expensive". People [asked for branches in 2018](https://golang.org/issue/28888), and [separate](https://github.com/tourer-zc/gobco) tools offer them. Since 1.20 [a built program can record too](https://go.dev/doc/build-cover) | Yes or no is enough for most. Begin with branches. Programs that a test starts are a real wish |
| **Clang, Rust, Swift** | [Regions inside a line, both outcomes of a condition, MC/DC](https://clang.llvm.org/docs/SourceBasedCodeCoverage.html). A generic function is reached if one of its forms is. Counts are written at the end of the program, unless a special mode keeps them after a crash | Regions from the source are exact. Write each fact at once |
| **Rust** | [Region coverage is stable](https://doc.rust-lang.org/rustc/instrument-coverage.html) and lists functions without a caller. [Branches need a nightly compiler](https://github.com/taiki-e/cargo-llvm-cov), and so does the attribute that leaves code out | List what was never compiled. A way to leave code out is needed from the start |
| **Swift** | The same machinery, but [branches show as zero](https://developer.apple.com/forums/thread/723405) in its report | A shared tool does not know what each language wrote. Our report belongs into `finch` |
| **Kotlin and Java** | JaCoCo reads bytecode, so branches that the compiler made look like missing tests. It has [a filter for each such form](https://www.jacoco.org/jacoco/trunk/coverage/org.jacoco.core/org.jacoco.core.internal.analysis.filter/KotlinCoroutineFilter.java.html), and [inline functions still give wrong entries](https://www.github.com/jacoco/jacoco/issues/1351) | Take places from written code. Then there is nothing to filter |
| **Python** | coverage.py reports [branches as pairs of lines](https://coverage.readthedocs.io/en/latest/branch.html), leaves code out with a comment, and can say [which test ran a line](https://coverage.readthedocs.io/en/latest/contexts.html) | The comment works in practice. Finch knows the test for free, because each has a process |
| **SlipCover** | [Removes its probe once a place was reached](https://arxiv.org/abs/2305.02886): 5% instead of 180% for coverage.py | The first time is the only one that matters |
| **Bun** | [Prints a table with the missing lines](https://bun.com/docs/test/code-coverage), leaves test files out, and has a threshold. It "only tracks files that are loaded" | Good defaults. A file that nobody loads is the least tested of all, so it must be listed |
| **Google** | [Coverage of the changed lines, in each review](https://homes.cs.washington.edu/~rjust/publ/google_coverage_fse_2019.pdf). No threshold is enforced for everybody. Of the answers in free text, 60% were positive and 16% negative | Show it where somebody is already looking at the code |
| **Google, 2024** | In an experiment with about 30,000 reviews, [showing coverage made them shorter](https://homes.cs.washington.edu/~rjust/publ/productive_coverage_icse_2024.pdf) and did not raise coverage by itself. Pointing at uncovered code that resembles tested code did | The number does little. The right place does more |

Does more coverage mean better tests? [A study of large Java programs](https://cs.ubc.ca/~rtholmes/papers/icse_2014_inozemtseva.pdf) found only a low to moderate connection once the number of tests was the same. Its authors advise to use coverage to find what is not tested, and not as a goal. This RFC follows them.

## Verification

- For each form in the list of places, a program where a test reaches it and one where none does, in both profiles. A form of the syntax without an answer must not compile in `finch-syntax`, because the match over it has no `_`.
- Property: for random programs, the places that the interpreter passes are the marked ones.
- Property: the reached places are the same with one worker and with one for each core.
- A test that traps, one that is stopped by its limit and one that calls `process.exit` keep their places.
- Generic functions with two forms, a method from a trait default, a closure that never runs, a function without a caller and a file without a tested function.
- The LCOV file is read by `lcov` itself.
- Planted faults in the compiler: a missing mark after `?`, and a mark in derived code.
- Measured at the end: time of the library's tests with and without, and one busy loop on 1, 10 and 40 tasks. **If tests take more than 20% longer, or 10 cores gain less than without marks, the design is wrong.**

## Plan

| Step | Work | Go on if |
| --- | --- | --- |
| 1 | *Done.* Places, marks and the list, on the runner of `finch mutate`. The guide | It names the five places in `uri`, and the times above hold |
| 2 | *Done.* `--changed` and `--deny-untested`, shared with `finch mutate` | |
| 3 | *Done:* `--lcov`. *Open:* marks in `finch-lsp` beside the lines | An editor shows them |
| 4 | *Done* for the library, [below](#what-step-4-found). Read the list for the library and Wisps, and add the tests that are missing | More than half of the entries are worth a test. Otherwise change what is a place |

### What step 4 found

On 28 December 2026 the lists of 53 modules of the library were read, and tests were added:

| Modules | Not reached before | After | Faults found |
| --- | ---: | ---: | --- |
| `uri`, `encoding`, `regex`, `time`, `datetime` | 313 | 85 | 2 in `uri`, 3 in `datetime` |
| `toml`, `json`, `codec`, `asn1` | 256 | 49 | 2 in `asn1` |
| `compress`, `archive`, `tar`, `zip` | 127 | 62 | none |
| `crypto`, `tls`, `hash`, `uuid`, `random` | 172 | 100 | 3 in `tls` |
| `redis`, `mysql`, `postgres`, `sqlite`, `sql` | 556 | 246 | 4 in `postgres`, 1 each in `redis`, `mysql` and `sqlite` |
| `http`, `websocket`, `dns`, `connections`, `ip`, `pubsub` | 554 | 373 | 4 in `http` |
| `decimal`, `money`, `bignum`, `bytes`, `endian` | 156 | 80 | 1 each in `money` and `bignum` |
| `fs`, `io`, `process`, `path`, `tempfile`, `watch` | 432 | 224 | 2 each in `fs`, `io` and `process` |
| `core`, `ranges`, `iter`, `streams`, `sync`, `tasks`, `mem` | 164 | 54 | 1 in `core` |
| `term`, `cli`, `shlex`, `log`, `trace`, `testing` | 122 | 40 | none |
| **All 53** | **2,852** | **1,313** | **30** |

"Before" and "after" count the places that no test reaches. Some modules got a few more tests after the last count. The list of `math` is part of `core`.

- About 6 of 10 entries were worth a test in the first 15 modules, where they were counted: 247 of 398, and about 283 of 498. That is above the limit of one half. In the other modules nobody counted them.
- `a ?? b` was the exception. 2 of 19 such entries were useful in the first 11 modules, and none that was read after that. So since [question 225](questions.md) the list only counts them, in one line, and `-v` shows them. `--deny-untested` does not fail because of them.
- What is left is mostly an answer that the runtime never gives, a disk or a library that would have to fail, and an order of events that a test cannot force.
- The most serious faults: `fs.removeDirAll` deleted a file on Linux, an argument for `cmd.exe` or PowerShell could end its quotes, a proxy login could add a header, and MySQL could lose the first row.
- A reached place is not a checked one. `finch mutate` found more gaps on lines that the list no longer named.

## Unresolved questions

- **220. Should this be built after the first version of `finch mutate`, and before its other kinds?** **Answered** on 27 December 2026: yes. It is the smaller step, and more people know what it means.
- **221. Should it list only code that never ran, and leave the values of conditions to `finch mutate`?** **Answered** on 27 December 2026: yes. The other answer gives longer lists that say the same as `condition` and `side`.
- **222. Should there be no required percentage, only `--deny-untested`, best with `--changed`?** **Answered** on 27 December 2026: yes. A share per file is there with `-v` for those who want to follow it.
- **223. Should a comment leave a place out, as `// finch-coverage: allow(untested)`?** **Answered** on 27 December 2026: yes. Without it, `--deny-untested` forces somebody to write a test without use.
- **224. Should LCOV carry the number of tests that reach a line, in the field for how often it ran?** **Answered** on 27 December 2026: yes. The other answer is always 1, and we do not count runs.

## Future possibilities

- `finch test --reaching src/parser.finch:176` runs only the tests that reach a line. The data is there, because each test has a process.
- `finch test --changed main` runs only the tests that reach changed code. It needs care: a test can also depend on a file or a constant.
- Programs that a test starts write to the same log, as in Go.
- `finch doctest --coverage`.
- `finch fuzz` of RFC 0050 can use the same places to see whether a value reaches new code.

## What was checked

**Run**, macOS arm64, `305a65c6`:

- The change in `isSchemeChar`, in a copy of `stdlib/uri`: 14 tests pass before and after.
- `finch mutate --all` from its branch, which is not on `main` yet, one run each on a busy laptop. It names five lines in `uri` that no test reaches: 172, 176, 182 and 189 of `parser.finch` and 251 of `uri.finch`.

| Module | Changes | Not noticed | `no test comes here` | Time |
| --- | --- | --- | --- | --- |
| `uri` | 395 | 97 | 13 | 1.1 s |
| `encoding` | 683 | 93 | 1 | 1.3 s |
| `toml` | 1,310 | 351 | 32 | 5.7 s |
| `shlex` | 212 | 40 | 0 | 1.3 s |

**Measured before, for RFC 0050:** counters in every block made TOML 9% and CSV 18% slower, optimized, on one core. The marks here are different, and I have not measured them.

**Measured on 28 December 2026 with the marks of step 1**, on Linux arm64 with other work on the machine, best of 4 to 9 runs. The time of a loop includes the start of `finch`. I measured `uri` and `compress` in release again, because their first numbers, -24% and 9%, came from other work on the machine.

| Test | Without | With | More |
| --- | --- | --- | --- |
| 8 modules of the library, both profiles, one core | 0.07 to 4.5 s | 0.07 to 4.6 s | -1% to 4% |
| Loop that calls a function with two decisions, one task | 3.16 s | 7.78 s | 146% |
| Such a loop with the same decisions in its own body, one task | 2.18 s | 2.68 s | 23% |

**The limit of 20% holds for the library and not for the loops.** The read and the jump are the smaller part. A small function that calls nothing has no check of the stack. The first time at a place calls the runtime, so with a mark the function gets that check, and each call of it pays. On the 8 fast cores the first loop needs 7.7 s of processor time with 1, 10 and 40 tasks, so the tasks do not disturb each other. The machine was too busy to tell from the clock whether 10 cores gain as much as before.

**Read:** the linked pages. The claims on Google's papers come from the papers themselves. For SlipCover I read only the abstract. For the study of Java programs, for JaCoCo and for branches in Swift, Rust and Go I read summaries of the linked pages.

**Not run:** any part of the proposal. The list in the summary shows its form. Its 214 is invented.

## References

- [RFC 0050 on generated tests](0050-generated-tests.md) and [RFC 0047 on tests](0047-test-support.md)
- [The guide on tests](../../guide/src/testing-formatting-and-editors.md)
- [Practical mutation testing at Google](https://arxiv.org/abs/2102.11378), which makes changes only in lines that a test reaches
