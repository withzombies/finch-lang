# RFC 0050: Tests that find what nobody thought of

**Status:** Being built. Step 4 is [implemented](../../guide/src/fuzzing.md). Accepted by Ryan on 27 December 2026, with every recommendation. *Changed on the same day:* the section on [mutation tests](#mutation-tests) has an interface for changes and a catalog of known ones, as Ryan asked. Questions 214 to 217 are answered too. Step 1 is implemented, and [the guide](../../guide/src/testing-formatting-and-editors.md#let-finch-choose-the-values) describes it. Step 2 is implemented too, and has [a chapter of its own](../../guide/src/mutation-tests.md). *Today* describes the compiler at `4b7df14e` (27 December 2026). Examples marked `ignore` show the proposal and do not compile. It builds on [RFC 0047 on tests](0047-test-support.md) and takes over its step 9.

## Summary

Ryan: "im also interested in first class fuzzing, property testing, and mutation testing support."

**Property tests:** a test asks for values, and Finch looks for values that make it fail.

```finch,ignore
@Test
func linksLeadThere(_ draw: testing.Draw) {
    let from = somePath(draw)
    let to = somePath(draw)
    let page = #require(uri.parse("http://x" + from))
    #expect(#require(page.resolve(uri.relativePath(from: from, to: to))).path == uri.normalizePath(to))
}
```

This finds a real bug in `uri` today, and reports `"//.."` and `"/"` as the smallest paths that show it.

**Fuzzing:** `finch fuzz linksLeadThere --for 10m` runs the same test, and keeps values that reach new code.

**Mutation tests:** `finch mutate` changes one operator at a time in the program and lists the changes that no test notices. In a prototype 683 changes in three library modules took **9 seconds, builds included**.

I recommend property tests first, `finch mutate` second and `finch fuzz` last. Fuzzing is the largest part to build, and in 3.6 million tries it found no crash in three of our parsers. If one part is to be left out, it is that one.

## Motivation

### A failure that says nothing

The library already tests with random values, from lists of seeds and a loop. 9 of its test files do. This one runs today:

```finch
import random
import uri

func somePath(_ dice: random.Rng) -> String {
    var path = "/"
    for _ in 0..<dice.int(through: 0...8).unwrapOr(0) {
        path += dice.choice(["a", "b", "/", ".", ".."]).unwrapOr("")
    }
    return path
}

@Test(arguments: [1, 2, 3])
func linksLeadThere(_ seed: Int) {
    let dice = random.Rng.seeded(UInt64(seed))
    for _ in 0..<1000 {
        let from = somePath(dice)
        let to = somePath(dice)
        let page = #require(uri.parse("http://x" + from))
        let there = #require(page.resolve(uri.relativePath(from: from, to: to)))
        #require(there.path == uri.normalizePath(to))
    }
}
```

```text
test linksLeadThere[0] 1
  today.finch:20: #require(there.path == uri.normalizePath(to))
    there.path was "/....a../a/"
    expected "/a/"
    to was "/a/"
```

It fails, but `from` is not shown, and each seed fails with another long path. The prototype of this RFC gave **the same smallest case for five seeds**: from `"//.."` to `"/"`. A person sees the cause at once: a page whose path ends in `..`. As a small program:

```finch
import uri

func main() {
    let link = uri.relativePath(from: "/a/b/..", to: "/a/c")
    let there = uri.parse("http://x/a/b/..").andThen { page in page.resolve(link) }
    print(f"{link} leads to {there.map { page in page.path }!r}, not to /a/c")
}
```

```text
c leads to ok("/a/b/c"), not to /a/c
```

### Tests that pass and check nothing

`uri` has 12 tests. All of them still pass if `parsed > 65535` in the check of a port becomes `parsed >= 65535`, or if a scheme such as `git+ssh` is refused. Nobody could see this. Coverage does not show the first one either, since 5 tests reach that line.

### Who needs it

Everyone who writes a parser, a codec, a collection or a calculation. For most application code, `#expect` with a few examples stays the better test.

## Guide-level explanation

### Ask for values

A test with a parameter of type `testing.Draw` runs 1,000 times with other values each time.

```finch,ignore
import testing

@Test
func csvComesBack(_ draw: testing.Draw) {
    let rows = draw.list(upTo: 4) { draw.list(upTo: 4) { draw.text(upTo: 5) } }
    let text = #require(encoding.formatCsv(rows))
    #expect(encoding.parseCsv(text) == .ok(rows))
}
```

| Call | Gives |
| --- | --- |
| `draw.int(in: 1...6)` | A number of the range, and more often its ends and zero |
| `draw.bool()`, `draw.float(in: 0.0...1.0)`, `draw.anyFloat()` | `anyFloat` also gives NaN and infinity |
| `draw.text(upTo: 20)`, `draw.text(upTo: 20, of: ["a", "/", ".."])` | Any Unicode, or only these pieces |
| `draw.bytes(upTo: 4096)` | Bytes for a decoder |
| `draw.pick(items)` | One of an array |
| `draw.list(upTo: 9) { ... }` | An array. The block makes one item |
| `draw.steps(upTo: 50)` | For a `for` loop with that many rounds at most |

### Your own types: a function

```finch,ignore
func someOrder(_ draw: testing.Draw) -> Order {
    let first = draw.int(in: 0...100)
    return Order(first: first, last: first + draw.int(in: 0...100), item: draw.pick(["tea", "milk"]))
}
```

There is nothing to register and nothing to derive. A rule such as "`last` is not before `first`" is ordinary code: **make values that fit, and do not throw away those that do not.** If that is impossible, `testing.skip("needs a prime")` ends one try. A test in which fewer than 1,000 of 10,000 tries remain fails and gives the numbers.

### A failure is made small

```text
test linksLeadThere ... FAILED at try 45 of 1000, made smaller in 21 tries
  links_tests.finch:9: #expect(... .path == uri.normalizePath(to))
    ....path was "//"
    expected "/"
  drawn:
    links_tests.finch:6: "//.."
    links_tests.finch:7: "/"
```

Nobody writes code for this. It never breaks the rule of `someOrder`, because Finch makes the *drawn* numbers smaller and runs the function again. `last` can never come before `first`.

### Many operations against a model

```finch,ignore
@Test
func aDequeIsLikeAnArray(_ draw: testing.Draw) {
    var birds = Deque<Int>()
    var model: [Int] = []
    for _ in draw.steps(upTo: 60) {
        match draw.int(in: 0...2) {
            case 0 => { let n = draw.int(in: 0...50); birds = birds.appending(n); model = model.appending(n) }
            case 1 => { let n = draw.int(in: 0...50); birds = birds.prepending(n); model = model.inserting(n, at: 0) }
            case _ => { birds = birds.removingFirst(); model = model.removingFirst() }
        }
        #require(birds.toArray() == model)
    }
}
```

Each round can be left out alone. With a planted fault the prototype turned a failure of 24 draws into four operations.

### Let it search longer

```sh
finch fuzz                              # all tests with a Draw, for one minute, on all cores
finch fuzz linksLeadThere --for 10m
```

```text
found: linksLeadThere, after 45 tries. Saved as tests/failures/lib/linksLeadThere-1.txt
```

`finch test` runs each saved failure first from now on, as an ordinary test. Commit the file with the repair. A program in CI that runs `finch fuzz --for 10m` each night finds new values, and `finch test` stays the same every time.

### Ask whether the tests notice

```sh
finch mutate                            # the whole package
finch mutate --changed main             # only lines that differ from a branch
finch mutate --also border              # with a kind that does not run by default
```

The last one shows:

```text
src/uri/parser.finch:100: `parsed > Int(UInt16.max)` could be `>=`
    5 tests come here, and none has both sides equal. Try the port 65535
src/uri/parser.finch:176: `code == 43` could be `!=`
    no test comes here
76 changes: 58 noticed, 18 not. 0.8 s
```

Each entry names a line and the test that is missing. If a change makes no difference to anybody, say so above the line: `// finch-mutate: allow(border)`.

### Mistakes

```text
error[E0237]: a test that draws values takes nothing else
  |
4 | func sorts(_ draw: testing.Draw, _ size: Int) {
  |                                  ^^^^^^^^^^^ use `draw.int(in:)`, or `@Test(arguments: [...])` without a `testing.Draw`
```

```text
this package has no test with a `testing.Draw`, so there is nothing to fuzz
```

## Reference-level explanation

### What the three share

| | Property test | `finch fuzz` | `finch mutate` |
| --- | --- | --- | --- |
| The test and `Draw` | yes | yes | Uses all tests, also these |
| Making a failure smaller | yes | yes | no |
| Saved failures | Runs them | Writes and runs them | Runs them |
| Coverage | no | Which block | Which operator, by which test |
| Processes, limits, `TMPDIR` | From RFC 0047, one runner | the same | the same |

Property tests and fuzzing are one system. Mutation tests share the runner and little else, and it would be wrong to sell them as more.

### Choices

A `Draw` notes each choice with its kind and limits: `int 0...4: 3`, `text: "wren"`, `bytes: 68656c`. This list **is** the test case. Running the test with the same list gives the same values.

To make a failure smaller, the runner changes the list and runs the test again:

1. Leave out an item of a `list` or a round of `steps`, the last first.
2. Replace a choice by the simplest: zero, or the end of the range nearest to it. Otherwise halve the distance. A text or bytes get shorter, then simpler.
3. Do 1 and 2 for two equal choices together.
4. Take from one number and give to the next one with the same limits, so that a sum stays.

A change stays if the test still fails and the list is shorter, or as long and simpler from the front. It ends when nothing helps, after 5,000 tries, or when the limit of the test is over once more. A choice outside of its new limits becomes the simplest one.

**A list always notes its end, even if it is full.** The first prototype did not, and then leaving out one item gave all later choices to the wrong calls. It left `aaa` where `a` was enough.

`Draw` belongs to one task, because the order of the choices is the test case. The test may start tasks after it has drawn.

### Running

- The runner starts processes, as for every test, and each runs a group of tries. Try *n* gets its numbers from the seed and *n* alone. If several fail, the lowest *n* counts, and of several smaller lists the first. So **one core and many give the same report.**
- A process notes the number of each try before it begins. After a failure or a trap, the runner starts a new process for this try alone. That one writes each choice to a file before the test uses it. To make the failure smaller, one process tries several lists and ends at the first that fails. On Linux, eight at a time, about 400 processes with a small test ran in a second.
- Before a failure is reported, it runs once in a fresh process. If it passes there, the report says `fails only after other tries`, which means that the program keeps something between them.
- The limit of 60 seconds holds for all 1,000 tries together. A try that takes a sixth of it hangs, and is made smaller too. With more `--tries` the limit grows. `@Test(tries: 200)` changes the number.
- `testing.skip` after a draw leaves out one try. If fewer are left than the test asked for after ten times as many, it fails with the numbers. Before the first draw, it skips the test.
- Memory: one list of choices for each process, at most 65,536 choices with 1 MiB of text and bytes. A test that draws more fails.

### New values, and the same values

`finch test` always uses seed 1, as RFC 0047 decided. A build never fails by chance. `finch test --seed 7 --tries 100000` tries others. **`finch test` never writes a file**, since the same command shows the failure again. `finch fuzz` takes a new seed each time and prints it.

### Saved failures

```text
finch failure 1
int 0...1: 1
int 0...4: 2
```

One text file for each, in `tests/failures/SUITE/TEST-N.txt`. `SUITE` is `lib`, `bin-NAME` or `test-NAME`. If the test draws something else now, the file no longer fits. Then the runner reports this case as **skipped**, with the line where it stopped fitting, and `--deny-skips` refuses it. It never runs other values under the old name. For a case that has to stay for years, write an ordinary test with the small values.

### Fuzzing

**Counters.** `finch fuzz` uses a 64 KiB table of byte counters indexed by the source locations marked by `finch test --coverage`. It includes the tests themselves, since a decision in a test can distinguish two inputs. It omits the generators in `testing`. These counters cannot distinguish specializations of a generic function or see every compiler-generated branch. An ordinary build needs no counters.

**The loop.** Take an old list that reached something new, change it (a choice, an item twice, an item less, the rest of another list), run it, keep it if a counter reaches a new place or a new class of count (1, 2, 3, 4 to 7, and so on, as AFL does). The runner gives each process a part of the lists and collects what is new. Each process runs its tasks on one OS thread, because many threads would lose counts.

**Constants.** The compiler writes a list of the texts and numbers that the program compares with. The loop puts them into texts, bytes and numbers. Nobody writes a dictionary.

**Limits.** One second for a try and 512 MiB for a process, `--limit` and `--memory` change them. Both count as a failure. Lists that were worth keeping stay in `target/fuzz/`, at most 64 MiB for a test, and the shortest list for each place wins. That folder is a cache and is not committed.

**An engine of our own.** It would be about 1,500 lines of Rust in the runner, which was a guess. Half of it, making failures smaller and starting processes, is needed for property tests anyway. See [the alternatives](#rationale-and-alternatives).

### Mutation tests

Ryan: "for mutate we probably want a first class finch code mutation api so it works well. id like to not drive it with an llm but instead a bunch of well known transforms".

So there are two parts. A small **interface** changes Finch code and is always right about types. A **catalog** of known transforms uses it. There is no model and no chance in it: the same source gives the same changes with the same names.

**The interface** is a crate of the compiler, `finch-mutate`. A transform looks at one place of the typed tree and says what else could stand there:

```rust
pub trait Transform: Sync {
    /// `border`, as the report and `// finch-mutate: allow(border)` name it.
    fn name(&self) -> &'static str;
    /// Every other form of `here`. None if the transform has nothing to say.
    fn forms(&self, here: Place<'_>, make: &mut Make<'_>);
}

impl Transform for Border {
    fn name(&self) -> &'static str { "border" }
    fn forms(&self, here: Place<'_>, make: &mut Make<'_>) {
        match here.binary() {
            Some((Lt, a, b)) => make.either(Le, a, b),
            Some((Gt, a, b)) => make.either(Ge, a, b),
            _ => {}
        }
    }
}
```

| A transform says | `finch-mutate` does |
| --- | --- |
| What could stand here | Gives it a number, a line and its text in Finch, such as `a < b` could be `<=` |
| Same operands, other operator | Computes both, and notes whether they ever differed |
| This may be left out, or be a fixed value | Runs one of the two, and notes whether a test came here |
| Nothing about types | Builds only forms with the type of the place, through the same resolver as written code |

- **`Place`** shows expressions, statements, conditions and arms that a person wrote. Code that the compiler added, such as a derived `copy`, is no place. It also hides how the tree stores them: `a + b` of numbers and `a + b` through a trait look the same to a transform.
- **The order matters.** Changes are made when the types are known and *before* the checks of ownership, tasks and exhaustive matches. So each form passes the same checks as written code. A form that fails one is dropped, and `--list` shows it with the reason. A mutant is always a program that you could have written.
- **Operands run once, in the order of the source.** `&&`, `||` and `??` keep running their right side only when needed.
- **A new transform** is one `impl` and one line in the catalog. The report, `allow`, `--only`, the guide's table and its test come from there.

**The catalog.** Every kind of the first five tables is known from at least one other engine. Ryan asked for more kinds twice, so this list comes from the documents or the source of more than 40 engines and studies, named in [prior art](#prior-art).

| Leave something out | Change | Known from | Runs |
| --- | --- | --- | --- |
| `call` | A call whose result nobody uses | PIT, Mull, Google | yes, 16 of 25 |
| `store` | `x = e` | Google, Major | yes, 16 of 31. It is close: 13 of the others are in one file that clears two fields everywhere |
| `branch` | The block of an `if` or `else` | Stryker, go-mutesting | not built: without the block of an `if` is the same as its condition always false |
| `arm` | A match arm, or one of its `\|` patterns, if `_` can take over | cargo-mutants, mutant | yes |
| `check` | A `precondition` | SuMo | not built: only a program that stops could show it, and the trial found none of these useful |
| `ignore` | The `?` of a call without a value: its error is dropped | MutPy, Lima | asked: 2 of 25. The rest say that a disk or a database never fails in a test |
| `cleanup` | The block of `onExit`, or of `drop` | Infection, zentinel, MuCPP | yes |
| `item` | One item of a written array, dictionary or set | Infection, similar in Stryker | yes |
| `field` | One change in `copy(...)` | K-Gene, cargo-mutants | yes |
| `default` | An argument that has a default | xcmutate (off) | asked |
| `receiver` | A call that keeps the type: `name.trimmed()` to `name`, also `mapError` | PIT (off), Infection, Arcmutate | asked |
| `method` | A method of a type whose trait has a default for it | muJava | asked |

| Decide otherwise | Change | Known from | Runs |
| --- | --- | --- | --- |
| `condition` | A condition or guard is always true, always false | PIT, Stryker, cargo-mutants, Google | yes, 13 of 25 |
| `negate` | A condition is reversed | go-mutesting, swift-mutation-testing, mutaml | yes, 7 of 14 |
| `missing` | `if let`, `guard let` and `?.` find `nil` | K-Gene | yes, 21 of 25 |
| `fallback` | `a ?? b` and `a.unwrapOr(b)` always give `b` | K-Gene, Stryker.NET | yes, 18 of 25 |
| `loop` | A `for` loop runs no round. `condition` does it for `while` | Infection, cosmic-ray | yes, 8 of 10 |
| `once` | A loop runs one round at most | MutPy (off) | asked |
| `reverse` | A loop over an array begins at the end | MutPy (off) | asked |
| `jump` | `continue` to `break`. The other way was useful 0 times of 2, and often never ends | Infection, cosmic-ray, Proteum | yes, 10 of 12 |

| Compare and calculate otherwise | Change | Known from | Runs |
| --- | --- | --- | --- |
| `border` | `<` and `<=`, `>` and `>=` | PIT, Stryker, Mull, Infection | asked: 6 of 25, and 11 of 24 in `uri` and `toml`. Most are limits of a size, and `if end > start` before a slice |
| `exact` | `<` and `>` to `!=`, `<=` and `>=` to `==` | Major, Dextool | asked: none of seven entries in the trial was useful, and 5 of 25 later |
| `equal` | `==` and `!=` | All | yes, 18 of 25 |
| `order` | `.less` and `.greater` as the result of a comparison | Infection | yes, tests noticed all 38 |
| `logic` | `&&` and `\|\|` | Stryker, cargo-mutants, Infection | yes, 12 of 20 without `precondition` |
| `side` | `a && b` to `a` or `b`, the same for `\|\|` | Google, go-mutesting | yes, 14 of 25 |
| `arithmetic` | `+` and `-`, `*` and `/`, `%` to `*`, also in `+=` and `&+` | All | yes, 20 of 25 |
| `plain` | `x += e` to `x = e` | mutmut, gremlins, muJava | yes, 9 of 15 |
| `bits` | `&` and `\|`, `^` to `&`, `<<` and `>>` | PIT, cargo-mutants, Mull, Infection | yes, 9 of 15. The other six only spread the bits of a hash |
| `sign` | `-a` to `a`, `!a` to `a` | PIT, Stryker, cargo-mutants | yes, 17 of 25 |
| `range` | `..<` and `...` | Muter, mutant | asked: 4 of 20. A slice that ends after the last item gives the same |

| Give another value | Change | Known from | Runs |
| --- | --- | --- | --- |
| `result` | A function or closure returns `nil`, `false`, `0`, `""`, `[]` or `.ok` of these at once | PIT, cargo-mutants, Descartes | yes |
| `answer` | A call runs, and its result is replaced by such a value | mutest-rs | asked |
| `flag` | `true` and `false`, where written | Stryker, Infection | yes, 16 of 25 |
| `case` | Another case of the enum with the same payload | SuMo, xcmutate (off) | asked |
| `sibling` | Another field of the same type: `order.first` to `order.last` | Proteum, muJava | asked |
| `variable` | Another parameter or local of the same type | Mothra, Proteum | asked |
| `argument` | A call becomes one of its arguments of the same type | PIT (off) | asked |
| `swap` | Two arguments of the same type change places | Arcmutate, Gambit (off) | asked |
| `start` | A field begins with the simplest value of its type | muJava, Major | asked |
| `number` | A written number plus one, minus one, or zero | PIT (off), Infection | asked: 5 of 25 |
| `text` | A written text becomes empty, an empty one `"?"` | Stryker, mutmut | asked |
| `regex` | In a written pattern: no anchor, another quantifier, a class reversed | weapon-regex | asked |

| Time and tasks | Change | Known from | Runs |
| --- | --- | --- | --- |
| `timeout` | A written limit is doubled, halved or gone | ConMAn | asked |
| `permit` | One permit more or less | ConMAn | asked |
| `reorder` | Two neighboring statements change places | universalmutator (off) | asked |

**Changes of the library.** Ryan: "we should consider some stdlib mutations also". Many mistakes are a call of the wrong neighbor, or a call that somebody forgot. Only the library knows its neighbors, so it lists them, and each row says **which test is missing**:

| Library | Change | Asks, for example | Runs |
| --- | --- | --- | --- |
| `strings` | `prefix` and `suffix`, `dropFirst` and `dropLast`, `splitOnce` and `splitLast`. Leave out `trimmed`, `lowercased`, `uppercased`, `normalized`, `replacing` | Try text with spaces around it | yes, 17 of 25 |
| `collections` | `last` to `first`, `min` and `max`, `prefix` and `suffix`, `allSatisfy` and `contains`, `union` and `intersection`, `isSubset` and `isSuperset`. Leave out `sorted`, `reversed`, `deduped`, `filter` | Try items in another order | yes, 21 of 25 |
| `numbers` | `min` and `max`, `floor` and `ceil`, another `RoundingMode`. Leave out `abs`, `clamped` | Try an amount that ends in half a cent | yes, 13 of 25 |
| `dates` | `addingMonths` and `addingDays`, `next` and `previous` weekday, the units of a `Span` | Try a date near the end of a month | yes, tests noticed all |
| `files` | `append` to `writeString` | Write twice | yes, tests noticed all |
| `database` | `withTransaction` runs its block without one | Let the second statement fail | yes, 4 of 4 |
| `web` | Leave out `errorForStatus`, a header or a query parameter | Let the server answer 500 | yes, 10 of 12 |
| `security` | `verifyPassword` and the check of a signature always succeed | Try a wrong password | yes, tests noticed all |
| `tasks` | `retry` tries once | Let the first try fail | yes, no call in our programs |

A trial with 20 packages removed some rows of the first plan. `first` as `last` and
`firstIndex` as `lastIndex` were useful about 5 times of 20, since most arrays have one item
that fits. `hasPrefix` as `hasSuffix` asks for a text such as `10x0` in place of `0x10`.
`.seconds` as `.minutes` was useful 2 times of 20: most times are limits that a good test
never meets. `withTimeout` without a limit has another result type and would hang. Two
parameters that change places belong to `swap`, and `followingRedirects` is done by `flag`.

```text
src/shop/orders.finch:41: `sql.withTransaction(db) { ... }` could be `body(db)`
    3 tests come here, and all of them pass with the change. Let the second statement fail and look at what the first one wrote
```

- **The list is a file beside the library**, `stdlib/mutations.tsv`, as `native-docs.tsv` is for documentation: the kind, the function, what stands there instead, and the question. It names declarations and never matches text. A new function comes with its row.
- **A test of the compiler checks every row:** both functions exist, and one can stand for the other with the same types. So `withZoneSameCivil`, which can fail, has no row with `withZoneSameInstant`, which cannot.
- **Only what a test can notice every time.** `constantTimeEquals` to `==` differs in time only, `atomicWrite` to `write` only when the power fails, and `withPermit` without a permit only if tasks meet. They have no row.
- All nine run by default. Later a package declares the same beside its own functions, with step 5.

This changes *calls* of the library in your program, and never the library itself. The library is a package like any other: `finch mutate stdlib/uri` changes it and runs its tests. That is our first use, and the table under [what was checked](#what-was-checked) comes from it.

**What runs by default follows from the counts.** A number in the last column says how many of the entries that no test noticed deserve a test: up to 25, read one by one, from `uri`, `toml` and packages of Wisps. A kind of which more than half ask for nothing runs only when asked for: `--also border,number` adds some, `--only border,call` picks some. A row without a number is not built yet, and shows the plan. These are explicit lists and nothing guesses.

**Three changes are enough for a comparison.** A comparison has three outcomes: less, equal, greater. `<=`, `!=` and *always false* each differ from `<` in exactly one of them. So tests that notice these three notice every other change of `<`, such as `>=`. The same holds for `<=`, `>` and `>=`. That is why there is no `<` to `>=` here, though most engines have it.

**What others measured.** Two engines for Swift publish how many surviving changes made no difference to anybody. We use this as a hint for the defaults, and not as numbers for Finch.

| Kind | No difference | Source |
| --- | --- | --- |
| Condition reversed, `&&` and `\|\|` | 7 to 9% | [swift-mutation-testing](https://github.com/ericodx/swift-mutation-testing/blob/main/Docs/OPERATORS.md) |
| Arithmetic, calls left out, `true` and `false`, comparisons | 27 to 33% | the same |
| Wrapping to checked arithmetic | 106 of 106 | [xcmutate](https://github.com/RyoHirota68/xcmutate/blob/main/docs/operators.md) |

**Left out on purpose:**

| Kind | Why |
| --- | --- |
| A lock, an actor turn or an atomic update split in two; `parMapOrdered` to `parMap` | Whether a test notices depends on which task runs first. It becomes useful when [Finch controls that order](#future-possibilities) |
| `+` to `&+` | A difference only where the program would stop. See the last row above |
| `==` to `<` | [Too many false alarms](https://mutants.rs/mutants.html), says cargo-mutants |
| Inserting `abs` or a minus | Google and others found it mostly useless |
| A call returns `.err` | Any test that expects success notices. That no test comes to the error path shows without it, and `ignore` asks the useful question |
| A statement that stops the program | Finds only what no test reaches, and the first run shows that already |
| Weaker cryptography, queries in text, configuration files | Lists of their own, for libraries of their own |
| Two changes at once | Costs the square of the runs |
| Overloads, inheritance, access, `goto` | Finch has none, or it is a compile error |

**Where nothing is changed.** Google got from 15% useful entries to 89%, mostly by [leaving out such code](https://arxiv.org/html/2102.11378v2): logging, time measurement and settings. Finch does it by a fixed list of declarations and not by names or patterns: calls of `log`, `print`, `precondition` and `assert`, `Display` and `Debug`, capacities given to a collection, and all tests. The guide shows this list.

**Fewer entries for one line.** All forms run. The report shows one entry for each line, the first in the order of the tables above that no test noticed, and `--all` shows the rest. The library's rows come first of all, because they name the missing test. If a whole call can go unnoticed, nobody needs to read that a number in it can change too. [Trail of Bits](https://blog.trailofbits.com/2026/04/01/mutation-testing-for-the-agentic-era/) reports in the same order.

**Where.** The **typed tree** has every operator that a person wrote, with its line and types. MIR has many more: checks of an index, of an overflow, of a loop. Changing those gives messages that nobody can act on. A generic function counts once and not for each type.

**From inside to outside.** Ryan prefers APIs that programs can use. The interface starts inside the compiler, because the tree is changing now and one user is too few to settle its shape. It is written so that it can move out:

- `Place` and `Make` speak of Finch, such as "a comparison", "an arm" or "the text of this expression". No type of the compiler appears in them.
- They read, change and print code. Nothing in them is about tests.
- When `finch mutate` has used them for the whole catalog, an RFC proposes the same interface as a module for Finch programs. Then packages can bring their own kinds, and tools such as code generators and repairs can use it as well. `lint --fix` is the second user to try it with.

**A second use.** Every form is a valid program by construction, so the catalog also tests the compiler: apply each form to each file of the library, and ask that it compiles and that debug, release and the interpreter agree. This replaces nothing in `test-compiler.py`, which breaks programs on purpose.

**Compile once.** For two operators on the same operands both results are computed, and a call picks one. Everything else asks first:

```finch,ignore
let small = a < b        // becomes: pick(17, a < b, a <= b)
cache.clear()            // becomes: if keeps(18) { cache.clear() }
```

`pick` gives the first result, unless the runner chose number 17 for this process.

**Few runs.** First each test runs once without a change. `pick` notes for each number whether the test came here, and **whether the two results ever differed**. If they never did, that test cannot notice the change and does not run again. This is exact for a test that does the same each time. Of 22,368 pairs of a test and a change, 933 ran.

**Loops without an end.** `i += 1` as `i -= 1` may run forever. This program counts the rounds of its loops, and ends at 10 times the number of the first run plus 1,000,000. That is the same on every machine. For a test that only waits there is a limit of time too. Both count as noticed.

**What is not noticed** is shown once for each line: no test comes here, no test has a value at the border, or all tests pass. Some of these changes make no difference to anybody, such as `i >= start` for `i > start` before a slice is appended, which is then empty. No tool can recognize all of them. So there is **no score**, and the command succeeds. `--deny-missed` makes it fail, for a package that has decided so.

### Command line

| Command | New options |
| --- | --- |
| `finch test` | `--seed`, `--tries` |
| `finch fuzz [name]` | `--for`, `--tries`, `--seed`, `--limit`, `--memory`, `--path` |
| `finch mutate [path]` | `--changed <branch>`, `--deny-missed`, `--only`, `--also`, `--all`, `--list` |

All take `-p`, `--workspace`, `--lib`, `--test` and `--jobs` as `finch test` does. `finchc test` runs property tests in a single file, and has no `fuzz` and no `mutate`.

### Design for the whole machine

All three use every core by default and give the same report with one. Only what `finch fuzz` finds depends on time and cores. Each process has its own memory and counters, and nothing meets at a global lock. Memory grows with the number of processes and not with the number of tries.

## Drawbacks

- **More to learn:** a type, two commands, a folder. Somebody who never draws a value sees none of it.
- **Thinking of a property is hard.** No tool helps with that. It is the main reason why few projects use property tests, see below.
- 1,000 tries take 1,000 times as long. A test of a database needs `tries: 20`.
- **A saved failure is lost when the test draws differently.** We say so aloud, and that is all.
- **`finch mutate` invites chasing a number.** We print none.
- The mutants need a place in the lowering of each operator, and new language features have to think of it.
- Fuzzing needs care for years: counters, limits and memory on three systems.

## Rationale and alternatives

| Alternative | Why not |
| --- | --- |
| **Do nothing** | Lists of seeds work, and 9 files have them. Failures stay long, and the second question, whether tests notice, has no answer at all |
| **Only a library**, `testing.forAll { draw in ... }`, as in RFC 0047 | Works, but a trap or a hang ends the process, so it cannot be made smaller. The runner cannot see from outside which tests can be fuzzed, and one test could hold two. The parameter is also shorter |
| **Parameters of any type**, `func f(_ rows: [[String]])` | Shorter for simple cases. But each type then needs a trait, and nobody sees how long the texts are. `[Int]` with a rule has no place for the rule |
| **A trait `Drawable`, derived** | `draw.value<Order>()` instead of `someOrder(draw)`. A type of the program would name a trait for tests, or tests would need `impl`s of their own. Derived values also ignore rules that the type has. It can come later without changing anything |
| **Smaller by type**, as in QuickCheck | Every type needs code, and `last` can come before `first` |
| **Seeds as saved failures**, as in proptest | Short, but after a change the seed gives other values, without a word |
| **libFuzzer** | Its authors [stopped active work](https://llvm.org/docs/LibFuzzer.html). It wants bytes, C++ and counters in the form of LLVM. It cannot see our choices, so it would change a length and shift the rest |
| **AFL++** | [AGPL](https://github.com/AFLplusplus/AFLplusplus), a program to install, and bytes again |
| **LibAFL** | The best of these: [Rust, MIT or Apache](https://github.com/AFLplusplus/LibAFL), parts to choose from. But we would need our own input, changes and processes, which is most of it. Look again if ours finds too little |
| **Counters in Cranelift's blocks** | It splits and joins blocks for each processor. The same program would have other blocks on x64 |
| **Changing the source text** and compiling again | Simple. One build for each change is about 670 s of compiling for the three modules, or 80 s with eight at a time, instead of 2.5 s |
| **Changing MIR** | Fast too, but see above. PIT changes bytecode and has [the same trouble](https://pitest.org/faq/) with languages it does not know |
| **Flags**: `finch test --fuzz`, `--mutate` | One command less. But `--repeat`, `--deny-skips` and the result mean nothing there, and `finch test` no longer always answers the same question. Go chose the flag, and it accepts only one test at a time |

## Prior art

| System | What it does | What it teaches |
| --- | --- | --- |
| **QuickCheck**, Haskell | [`Arbitrary`](https://hackage.haskell.org/package/QuickCheck) makes and shrinks values by type | It began all of this. Shrinking by type is work for each user, and forgets the rules of a value |
| **Hypothesis**, Python | ["Shrink outputs by shrinking inputs"](https://hypothesis.works/articles/compositional-shrinking/). Its list was made of bytes and now has [five types](https://hypothesis.readthedocs.io/en/latest/glossary.html). A new version or a changed test may [lose saved cases](https://hypothesis.readthedocs.io/en/latest/tutorial/replaying-failures.html), so it recommends `@example` | We take the typed list from the start, and the same advice for cases that must stay |
| **proptest**, Rust | [Saves the seed](https://proptest-rs.github.io/proptest/proptest/failure-persistence.html), which "may or may not produce the problematic value" later | Save the choices, and say when they no longer fit |
| **Go** | [`go test -fuzz`](https://go.dev/doc/security/fuzz/). Failures go to `testdata/fuzz` and run with `go test`. One target at a time, only basic types. [Dictionaries](https://github.com/golang/go/issues/46508) and [several targets](https://github.com/golang/go/issues/46780) are still open | The best idea to copy: a found failure is an ordinary test. The limits come from arguments instead of draws |
| **libFuzzer** | [In one process](https://llvm.org/docs/LibFuzzer.html), guided by coverage. Following comparisons costs up to twice the time | Our counters cost 9 to 18%. Following comparisons can wait |
| **AFL++** | [Builds with its own compiler](https://github.com/AFLplusplus/AFLplusplus), many ways to change bytes | Classes of counts. The rest is for programs without a source |
| **cargo-fuzz**, Rust | [Needs a nightly compiler and C++](https://github.com/rust-fuzz/cargo-fuzz), and a folder of its own | Each step before the first run loses users |
| **bolero**, Rust | [One test for property tests and fuzzing](https://github.com/camshaft/bolero) | The shared body works |
| **Jazzer**, Java | [`@FuzzTest`](https://github.com/CodeIntelligenceTesting/jazzer) runs saved inputs by default, and fuzzes with a variable. One at a time | The same split as ours |
| **FuzzTest**, Google | ["Bridges the gap between fuzzing and property-based testing"](https://github.com/google/fuzztest) for C++ | The same, from people who had both |
| **Swift** | Nothing in Swift Testing that we found. [SwiftCheck](https://github.com/typelift/SwiftCheck) follows QuickCheck. A newer [fuzzer](https://forums.swift.org/t/introducing-propertytestingkit-a-swift-testing-friendly-coverage-guided-fuzzer/86705) needs changed copies of the compiler and of Swift Testing | It has to be inside the tools |
| **PIT**, Java | [Changes bytecode, picks tests by coverage](https://pitest.org/faq/). A slow test can look like a loop without an end | Coverage picks the tests. Count rounds and not seconds |
| **cargo-mutants**, Rust | [Builds again for each change](https://mutants.rs/how-it-works.html). Its limit is [5 times the test, at least 20 s](https://mutants.rs/timeouts.html) | No setup is what people like. Building is what they wait for |
| **Stryker**, .NET | [All changes in one build](https://stryker-mutator.io/docs/stryker-net/technical-reference/research/). Says ["no coverage" apart from "survived"](https://stryker-mutator.io/docs/mutation-testing-elements/mutant-states-and-metrics/) | Both, taken over |
| **mutmut**, Python | [Version 3 also switches at run time](https://github.com/boxed/mutmut), and runs only tests that come to the line | Several tools moved to this |
| **Google** | [Only changed lines, in review, few for each](https://arxiv.org/abs/2102.11378), for 24,000 developers. [Those who see them write more tests](https://arxiv.org/abs/2103.07189), and the changes resemble real bugs | `--changed`, one entry for each line, no score |
| **More engines for kinds** | [muJava and its class operators](https://web.archive.org/web/2020id_/https://cs.gmu.edu/~offutt/mujava/mutopsClass.pdf), [Major](https://mutation-testing.org/doc/major.pdf), [Descartes](https://github.com/STAMP-project/pitest-descartes), [Arcmutate](https://docs.arcmutate.com/docs/extended-operators.html), [K-Gene](https://github.com/infinum/K-Gene), [Proteum's operators for C](https://www.cs.purdue.edu/homes/apm/mutop-design-harness.pdf), [Dextool](https://github.com/joakim-brannstrom/dextool), [MuCPP](https://ucase.uca.es/mucpp/mutationOperators.html), [mutant](https://github.com/mbj/mutant) for Ruby, [MutPy](https://github.com/mutpy/mutpy), [cosmic-ray](https://github.com/sixty-north/cosmic-ray), [go-mutesting](https://github.com/zimmski/go-mutesting), [gremlins](https://github.com/go-gremlins/gremlins), [Muter](https://github.com/muter-mutation-testing/muter), [mutaml](https://github.com/jmid/mutaml), [zentinel](https://github.com/oly-wan-kenobi/zentinel), [universalmutator](https://github.com/agroce/universalmutator), [mutest-rs](https://github.com/zalanlevai/mutest-rs) | Major has a small language to choose kinds for each place. Custom kinds are asked for everywhere and rarely offered |
| **Special fields** | [ConMAn](https://research.cs.queensu.ca/TechReports/Reports/2006-520.pdf) for threads, [Lima et al.](https://arxiv.org/pdf/2105.00500) for exceptions, [SuMo](https://github.com/MorenaBarboni/SuMo-SOlidity-MUtator), [Gambit](https://github.com/Certora/gambit) and [slither-mutate](https://github.com/crytic/slither) for contracts, [weapon-regex](https://github.com/stryker-mutator/weapon-regex), [SQLMutation](https://web.archive.org/web/2020id_/http://digibuo.uniovi.es/dspace/bitstream/10651/29255/2/ist-2006-sqlmutation.pdf) | Kinds for units, checks, limits and permits. For threads the authors [had to explore the order of tasks](https://users.ece.utexas.edu/~gligoric/papers/GligoricETAL13Comutation.pdf) |
| **Which kinds are worth it** | [Three of seven](https://homes.cs.washington.edu/~rjust/publ/non_redundant_mutants_jstvr_2014.pdf) suffice for a comparison. [No small set fits every program](https://dependability.iyte.edu.tr/wp-content/uploads/sites/252/2021/06/ppt05_P-Analyzing-the-Validity-of-Selective-Mutation-with-Dominator-Mutants.pdf), and about 98% add nothing to others | Many kinds, and one entry for each line |
| **Research on speed** | [AccMut](https://arxiv.org/abs/1702.06689) joins changes that give the same value at that moment, 2.56 times as fast as forking there | We take the cheap half: skip a test if the value never differed |

**Why few projects use them.** Property tests: experienced users find it hard to [write properties and generators](https://doi.org/10.1145/3597503.3639581), and to judge whether the tests are any good. The first stays hard. We can make generators ordinary functions, and `finch mutate` answers the last. Fuzzing: another toolchain, a separate folder, and a body of its own. Mutation tests: long waiting, and long lists that nobody can act on. The reasons for the last two are our reading of the tools and not a study.

The same test in Go and in Python, not run:

```go
func FuzzLinks(f *testing.F) {
    f.Fuzz(func(t *testing.T, from, to string) {
        if !strings.HasPrefix(from, "/") { t.Skip() }     // most values end here
        ...
```

```python
@given(st.text("ab/."), st.text("ab/."))
def test_links(a, b): ...
```

## Verification

- The bug above, and three planted faults, each with 100 seeds: the smallest case, or at most one item more.
- A failure by `#expect`, `#require`, a trap, a hang and too much memory. Each is made smaller, and the report is the same with `--jobs 1` and with all cores.
- A saved failure runs again, and a changed test makes it a skip with the right line.
- Counters: the same blocks on arm64 and x64, and an ordinary build without one byte of them.
- Fuzzing against tries by chance, for equal numbers of tries, on five parsers. **It stops the plan for `finch fuzz`** if it reaches no more, or finds nothing in all parsers of the library in a night on one machine.
- `finch mutate`: with number *none*, each test does what it did before. The tests that were left out because the value never differed run anyway, once, and must pass. **One that fails stops this design.**
- Two people act on the list for one package each. If more than half of the entries are useless to them, change the catalog first.

## Plan

| Step | Work | Go on when |
| --- | --- | --- |
| 1 | *Done.* `testing.Draw`, a test with a `Draw`, fixed seed, failures made smaller, also after a trap. `@Test(tries:)`, `--seed`, `--tries`. Ranges in `@Test(arguments: 1...24)` | The bug above is found and small, and three of the tests with seeds are rewritten and shorter |
| 2 | *Done.* The crate `finch-mutate` with its interface, and `finch mutate` for a package with the fourteen kinds for operators, conditions and written values (`condition`, `negate`, `border`, `exact`, `equal`, `logic`, `side`, `arithmetic`, `plain`, `bits`, `sign`, `range`, `flag`, `number`), limits and `allow` | Every form compiles for the whole library. Two people used the list, see above |
| 3 | *Done:* `finch mutate --changed`, the nine kinds of the library, and `call`, `store`, `ignore`, `missing`, `fallback`, `loop`, `jump` and `order`. *Not built:* `branch` and `check`, see the table. *Next:* the other 22 kinds, `result` first, each with its share of useful entries for three packages | A kind of which more than half is useless leaves the default |
| 3a | *Done.* `@Test(memory: .mib(64))`, an optional limit for a test and for each try alone (question 219). It reads the same number as `finch mutate` | Nothing waits for it |
| 4 | *Done.* Saved failures in `tests/failures/`, and `finch fuzz` with coverage, constants, limits and `target/fuzz/` | It finds something in the library in a night |
| 5 | An RFC for the interface as a module of Finch, and kinds of a package's own | The catalog is complete and `lint --fix` works through the same interface |

Step 1 is useful alone, and needs steps 4 and 5 of RFC 0047, a process for each test and the way to a failure. Step 2 needs only the processes. Without step 4, a failure of `--seed 7` is kept by writing a test.

**What this replaces in RFC 0047.** Step 9 had ranges and `testing.forAll`. The ranges move to step 1 here. `forAll` is **not** built: the parameter takes its place, with the same `draw`. Its decisions stay: a fixed seed, 1,000 tries, smaller by choices. Its "no files" changes, but only for `finch fuzz`.

**What stays as it is.** `scripts/test-compiler.py` and `kani_mutations.py`, with its 615 faults, test Rust code. Neither `finch fuzz` nor `finch mutate` sees that.

## Unresolved questions

- **205. Should a test with a `testing.Draw` parameter be a property test, instead of `testing.forAll { draw in ... }`?** **Answered** on 27 December 2026: yes. With `forAll` a trap could not be made smaller, and `finch fuzz` would not know what to run.
- **206. Should values of own types come from ordinary functions, without a trait and without deriving?** **Answered** on 27 December 2026: yes. The other answer gives `draw.value<Order>()`, a trait in every header, and values that break the rules of the type. It can still come later.
- **207. Should `finch test` keep one fixed seed and write no files, so that new values come only from `finch fuzz` or `--seed`?** **Answered** on 27 December 2026: yes. The other answer finds more by chance, and lets a build fail that nobody changed.
- **208. Should a saved failure be a text file of choices in `tests/failures/`, and count as skipped once the test no longer fits it?** **Answered** on 27 December 2026: yes. If it failed instead, every change of a test would need files deleted. If it ran with other values, nobody would know.
- **209. Should there be `finch fuzz` and `finch mutate`, and not flags of `finch test`?** **Answered** on 27 December 2026: yes. Flags save two commands, and mix options that do not go together.
- **210. Should `finch mutate` compile once and switch changes on in the running program, chosen where a person wrote an operator?** **Answered** on 27 December 2026: yes. The other answer, changing the text, needs no change in the compiler, and would take about ten times as long for our three modules, by an estimate.
- **211. Should `finch mutate` only report, without a score, and fail only with `--deny-missed`?** **Answered** on 27 December 2026: yes. A required score makes people write tests for lines that need none.
- **212. Should fuzzing come last, and only be built if steps 1 to 3 are used?** **Answered** on 27 December 2026: yes. If untrusted input is your main worry, take step 4 before step 2. Leaving it out for good loses the least of the three.
- **213. If we build it, should the engine be our own and not LibAFL or libFuzzer?** **Answered** on 27 December 2026: yes. The other answer brings better ways to change bytes, and loses the choices, or most of what we would save.

- **214. Should the interface be a crate of the compiler, and not a module that programs import?** **Answered** on 27 December 2026: inside for now, but Ryan prefers an interface that programs can use. So it is written to move out, and step 5 proposes the module.
- **215. Should packages be able to add transforms of their own at first?** **Answered** on 27 December 2026: not at first. They come with step 5. A pair of Finch expressions may be enough for many: `@Mutation func cents(_ a: Money, _ b: Money) -> Money { testing.either(a + b, a - b) }`.
- **216. Should most kinds run by default, and noisy ones only when asked for?** **Answered** on 27 December 2026: yes, and with more kinds. The catalog grew from 17 to 32, and to 55 after a search through other engines and through our own library.
- **217. Should code without effect on a result, such as logging, be left out by a fixed list of declarations?** **Answered** on 27 December 2026: yes. The other answer lists every log line that no test reads. A rule that recognizes such code by its name would be a guess.

Ryan answered these on 28 December 2026 after the first library runs.

- **230.** Reject high tag numbers starting with 0x80, universal tag zero as a member and characters outside the alphabets of the two ASN.1 time types. Reject an unterminated TZif abbreviation table and extra bytes after a version 1 file.
- **231.** Follow [RFC 9557](https://www.rfc-editor.org/rfc/rfc9557.html#section-4). A bracketed zone is a name in the time zone database or a numeric offset. The timestamp designator `Z` has no special meaning there. Reject `[Z]` and accept `Z[UTC]`.
- **232.** Preserve the sign of a negative zero when writing RESP3 doubles. Check the wire bytes as both zeros compare equal.
- **233.** Use coverage marks instead of a counter for every MIR block if guided search still beats chance. See the comparison below.

## Future possibilities

- **Schedules of green threads.** Which task runs next can be one more choice in the list, so a race would be found, made smaller and repeated like any failure. [Shuttle](https://github.com/awslabs/shuttle) does this for Rust, by chance and with replay, and scales further than trying every order. Finch owns its scheduler, so it could work without changing the program. It needs one worker, points to switch at every lock, actor and channel, and time and sockets under its control. That is an RFC of its own, and perhaps worth more to Finch than fuzzing bytes.
- `draw.value<T>()` with a derived trait.
- Following comparisons in fuzzing, for checksums and long keywords.
- `finch test --coverage`, from the same counters.
- `finch mutate` in a review, as comments on changed lines.

## What was checked

**Coverage marks on macOS arm64, 28 December 2026.** At `f87194207` on `wip/fuzz`, run each drawn test for 20,000 tries with one job and seeds 7, 71 and 701. Repeat with `is_guided` set to false in the runner. The counts sum the places reached per test and seed. A place reached by two tests counts twice.

| Module | By chance | Guided |
| --- | ---: | ---: |
| encoding | 1449 | 1449 |
| uri | 2250 | 2316 |
| datetime | 3631 | 3882 |
| json | 128 | 128 |
| ip | 213 | 216 |

Most of the gain came from `datetime` and `uri`. The separate TOML check
in `crates/finch-pkg/tests/fuzz_library.rs` reached 2083 places with guidance
and 1906 by chance across seeds 1, 2 and 3. Run it with the
matching release runtime.

```sh
FINCH_RUNTIME_LIB="$PWD/target/release/libfinch_rt.a" FINCH_FUZZ_SEEDS=3 cargo test --release --locked -p finch-pkg --test fuzz_library -- --nocapture
```

In a separate run with seed 71 the search found a failure in `ByteQueue.index` after 15 tries. Take one byte from `[0, 0]` and search for zero from −1 up to zero. The queue returned −1 for a byte already taken. After [the fix](../../stdlib/bytes/queue.finch), the saved case and 250,000 further tries passed.

**Run: smaller failures**, in plain Finch with the installed compiler, macOS arm64, about 180 lines.

| Property of the library, up to 20,000 tries | Result |
| --- | --- |
| Links of `uri.relativePath` lead to the target | **Fails**, a real bug. 5 of 5 seeds end at the same case |
| CSV, `shlex`, base64, Crockford base32, form queries, IP addresses, JSON with floats, URLs and `normalizePath` | Hold |
| TOML after `stringify` and `parse` | Failed, but **the property was wrong**: TOML cannot keep a value after a table. The smallest case showed it at once |
| `Deque` like an array, 3,000 tries | Holds |

| Planted fault, 12 seeds | Smallest case |
| --- | --- |
| A sort that loses equal items | `[0, 0]`, 12 of 12, after 23 to 48 tries. The prototype of RFC 0047 ended at `[221, 221]` |
| A sum above 1,500 | Two numbers in 4, three in 8. **Not the smallest.** It needs one more way: take from one number and give to the next |
| A deque with five items and the first above 20 | 13 to 16 choices in 11 of 12, and 31 in one |

**Run: coverage and mutation**, in a changed copy of the compiler that will not land, on Linux arm64 (10 cores, nearly idle), `4b7df14e`. Rough numbers.

| Counters in every block, optimized build, one core, 2 runs | Without | With |
| --- | --- | --- |
| TOML, 150 times 19 KB | 381 ms | 417 ms, 9% more |
| CSV, 150 times 72 KB | 267 ms | 315 ms, 18% more |

| Blocks reached after 200,000 tries, 3 seeds | By chance | Guided |
| --- | --- | --- |
| TOML | 796, 872, 829 | **1,243, 1,260, 1,297** |
| `uri.parse` | 196, 200, 201 | 243, 243, 237 |
| CSV | 135 | 135 |

A run took 1.3 to 2.5 s on one core. All 3.6 million tries ended without a trap. For CSV, 10,000 tries by chance were nearly enough, so small parsers do not need fuzzing. For `uri`, one guided run was worse than chance until 50,000.

| `finch mutate`, six kinds, debug build, 8 processes | `uri` | `encoding` | `toml` |
| --- | --- | --- | --- |
| Tests, changes | 12, 76 | 31, 230 | 38, 377 |
| Build without and with changes | 0.5 and 0.5 s | 0.8 and 0.8 s | 1.1 and 1.2 s |
| All runs after the build | 0.3 s | 1.7 s | 4.5 s |
| Runs of a test, of all pairs | 121 of 912 | 245 of 7,130 | 567 of 14,326 |
| Noticed, or ended by the limit | 58 | 211 | 304 |
| Value never differed | 6 | 12 | 26 |
| All tests pass | 6 | 6 | 33 |
| No test comes here | 6 | 1 | 14 |

I ran the tests that were left out because the value never differed. **None failed.** The limit was one of time here, and not of rounds. For `toml` the list says that no module test has a wrong time zone offset or a line end of `\r\n` in most places. I tried 21 dates by hand, and the code was right. The [conformance suite](../../stress/stdlib/conformance/README.md) also tests TOML, and was not counted. I did not count how many entries can never matter.

670 s for changing the text is the time of one build times the number of changes. 80 s is an eighth of that. Neither was run.

**Computed:** that three changes are enough for each comparison, over all outcomes and all sets of tests. NaN is a fourth outcome and was not part of it.

**Not measured:** the kinds without a number in the catalog. The numbers of Google are for other languages. One reader judged the entries, so a count can be off by two or three.

**Only read:** the runner, the lowering, and all other tools. Of the study on property tests we read the abstract, and of the papers on mutation too.

**Guessed:** 1,500 lines for the engine, 1,000,000 rounds, 512 MiB, 64 MiB, that constants help, and that people like the output.

**Not tried:** failures after a trap, `Draw` as a parameter, constants, saved files, several processes that share a search, x64, macOS for the compiler part, tests with tasks or sockets under `finch mutate`, and generic code of `core`, where the prototype found no file to change.

## References

- [RFC 0047 on tests](0047-test-support.md), [testing in the guide](../../guide/src/testing-formatting-and-editors.md), [`random`](../../stdlib/random/random.finch)
- [Mutants in one build, a study](https://arxiv.org/abs/2210.17215)
- [How Kani mutations work here](../verification-report.md#would-these-proofs-catch-a-mistake)
- The pages linked under *Prior art*
