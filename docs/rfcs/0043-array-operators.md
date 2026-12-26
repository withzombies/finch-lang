# RFC 0043: Join arrays with `+` and grow them with `+=`

**Status:** Proposed, not implemented. *Today* describes the compiler at `cd8e5eee` (December 2026). Examples marked `ignore` show the proposed syntax and do not compile. Ryan asked for this on 26 December 2026, and decided on the same day that sets and dictionaries get no operators and that a set is not written as a literal.

## Summary

Joining two texts is `a + b`. Joining two arrays is `a.appending(contentsOf: b)`, and growing one names the variable twice. This is one of the most common lines in Finch code, and `+` is what many people try first.

```finch,ignore
let packet = header + body              // today: header.appending(contentsOf: body)
items += more                           // today: items = items.appending(contentsOf: more)
items += [item]                         // today: items = items.appending(item)
```

**I recommend it, for two arrays of the same type and nothing else.** `a + b` is a new array. `a += b` is `a = a + b`, always. The proposal has one condition: `items += [item]` must cost the same as `appending(item)`. If the array for one element were really made, it would cost about 20 times as much, and the short form would be a trap.

The same problem exists for an entry of a dictionary that may be missing, so two small additions come with it: `rooms[name, default: []] += [guest]`, and a rule for `merging` when both sides have a key.

Joining without building an array stays `streams.chain(a, b)`, which exists. `+` never means that.

## Motivation

```finch
func packet(_ kind: UInt8, _ body: [UInt8]) -> [UInt8] {
    let start: [UInt8] = [0x01, kind]
    let end: [UInt8] = [0xff]
    return start.appending(contentsOf: body).appending(contentsOf: end)
}

func evens(_ limit: Int) -> [Int] {
    var found: [Int] = []
    for n in 0..<limit {
        if n % 2 == 0 { found = found.appending(n) }
    }
    return found
}

func main() {
    print(f"{packet(7, [0x41, 0x42])!r} {evens(8)!r}")
}
```

This prints `[1, 7, 65, 66, 255] [0, 2, 4, 6]`. Two things are wrong with it, and neither is the result:

- **The words hide the values.** In `start.appending(contentsOf: body).appending(contentsOf: end)` the three names that matter are a third of the line.
- **The variable stands twice.** In `connection.pending = connection.pending.appending(request)` a reader must compare two names to know that this only grows. If they differ, that is a bug or an intended copy, and it looks almost the same.

Finch already says that `s += part` is [the short form for text](../../guide/src/basics.md). Arrays are the exception, with an error of their own:

```finch,compile_fail
let header = [1, 2]
let body = [3, 4]
let packet = header + body
```

```text
error[E0356]: arrays do not support `+`
  = help: use `items.appending(contentsOf: more)` to combine two arrays
```

How often it is written, counted with a text search:

| Written | Standard library | `finch-wisps` | Examples |
| --- | --- | --- | --- |
| `x = x.appending(item)` | 526 | 403 | 38 |
| `x = x.appending(contentsOf: more)` | 83 | 42 | 2 |
| All uses of `appending(contentsOf:)` | 258 | 183 | 16 |
| Two or more of them on one line | 14 | 6 | 2 |

An entry of a dictionary is worse, because the place is longer and `+=` is refused there:

```finch
func main() {
    var rooms: [String: [Int]] = [:]
    rooms["a"] = (rooms["a"] ?? []).appending(1)
    print(f"{rooms!r}")                          // ["a": [1]]
}
```

That form stands in 17 places in `finch-wisps` and 2 in the standard library.

So the gain is mostly in `+=`, in about a thousand places. No program is wrong today because of this. The case rests on reading and writing alone.

## Guide-level explanation

`+` joins two arrays into a new one. Neither of the two changes:

```finch,ignore
let first = [1, 2]
let all = first + [3] + [4, 5]
print(f"{all!r} {first!r}")                      // [1, 2, 3, 4, 5] [1, 2]
```

`+=` grows a variable. It is short for `items = items + more`:

```finch,ignore
var items = [1, 2]
let before = items
items += [3]
print(f"{items!r} {before!r}")                   // [1, 2, 3] [1, 2]
```

`before` keeps its two numbers, because an array is a value. Finch grows the storage in place if nothing else holds it, as it does for `appending`.

**Both sides are arrays.** Put a single element in brackets. That keeps one meaning for an array of arrays:

```finch,ignore
var rows = [[1]]
rows += [[2, 3]]                                 // one more row: [[1], [2, 3]]
rows += [[4], [5]]                               // two more rows
```

**Reject** an element without brackets, another type of element, and something that is not an array:

```finch,ignore
items += 4                  // no: write items += [4]
items + ["four"]            // no: [Int] and [String]
items + (1...3)             // no: write items + (1...3).toArray()
```

```text
error[E0356]: `+` joins two arrays, and this is an `Int`
  = help: write `[4]` to add one element
```

This text is a draft.

**An entry that may be missing** needs a default, and the default is written where the entry is named:

```finch,ignore
var rooms: [String: [Int]] = [:]
rooms["a", default: []] += [7]                   // ["a": [7]]
var counts: [String: Int] = [:]
counts["owl", default: 0] += 1                   // ["owl": 1]
print(counts["wren", default: 0])                // 0, and nothing is stored
```

**Two dictionaries** are combined by name. Without a rule the argument wins, as today. With one, the rule decides for each key that both have:

```finch,ignore
let all = monday.merging(tuesday) { old, new in old + new }
```

**Reject** a default where it could never be used, and operators between dictionaries or sets:

```finch,ignore
counts["owl", default: 0] = 3    // no: this always stores 3. Write counts["owl"] = 3
monday + tuesday                 // no: use merging
seen + more                      // no: these are sets. Use union
```

To go through two arrays without building a third, use a stream. It copies nothing first and takes any two sources:

```finch
import streams

func main() {
    var sum = 0
    for n in streams.chain([1, 2], [3]) { sum += n }
    print(sum)                                   // 6
}
```

## Reference-level explanation

### Rules

1. **Types.** `a + b` needs `[T]` on both sides, with the same `T`, and gives `[T]`. Nothing is converted, as for numbers.
2. **An empty literal takes its type from the other side or from the context.** `[] + [1]` and `let a: [Int] = [] + []` are valid. `let a = [] + []` stays the error `E0353`, "cannot infer element type".
3. **Value.** The result has the elements of `a` and then those of `b`, in order. Each element is copied as `appending(contentsOf:)` copies it. So `T` must be a type that an array can copy today.
4. **Order.** `a` is evaluated before `b`, once each. `a + b + c` is `(a + b) + c`, with the precedence that `+` has now.
5. **`a += b` is `a = a + b`,** for a variable, a field and an element of an array. The place is evaluated once. This is rule 4 of [RFC 0041 on operators](0041-operators-for-library-types.md). A dictionary entry is optional, so `rooms["a"] += [2]` stays the error `E0331`, as it is for numbers. Its help should show the form with `default:`.
6. **Too large** stops the program, as `appending` does.
7. **An array is not `Additive`.** It has no `-`. So generic code for numbers does not accept one, and `String` is treated the same.

8. **`d[key, default: value]`** reads the entry, or gives `value` if the key is absent. It has the type of the values and is not optional. `value` is evaluated only if it is needed, as with `??`. Reading stores nothing.
9. **`d[key, default: value] += more`** evaluates `key` once, reads as in rule 8 and stores the result. It works for every compound assignment. The entry is changed in place if nothing else holds its value. Plain `=` with a default is refused.
10. **`a.merging(b) { old, new in … }`** calls the closure once for each key in both, on the task of the caller, with the value of `a` first. The order of the keys is not fixed. If the closure stops early with an error, there is no result and `a` and `b` are unchanged.

### What the compiler does

| Written | Becomes |
| --- | --- |
| `a + b` | The operation behind `appending(contentsOf:)` |
| `a += b` | The same with `a` as the target, which grows in place if `a` holds the storage alone |
| `a += [x]`, `a + [x]` | `appending(x)`, and `appending` for each element of a short literal. No array is made for the right side |
| `a + b + c` | Evaluate all, reserve the whole length once, then copy (stage 2) |

The third row is a promise and not only an optimization, because `items += [x]` becomes the usual way to add one element. The checker has both types when it reaches the sign, so there is no list of candidates to try. Today it already takes the type of the left side and looks at the right side with it.

### Cost

Instructions on macOS arm64 (laptop, release, Finch `cd8e5eee`, one run each, after subtracting an empty run. Other load changes such a count much less than it changes a time):

| Work | Instructions each |
| --- | --- |
| `items = items.appending(i)`, 20,000 times | 34 |
| `items = items.appending(contentsOf: [i])`, 20,000 times | 667 |
| Three arrays of 10 numbers, joined in two steps | 1,730 |
| The same length in one step | 970 |
| Three arrays of 100, in two steps, and in one | 2,220 and 1,230 |
| Three arrays of 10,000, in two steps, and in one | 37,700 and 37,300 |

So the array for one element costs about 20 times as much as the element, and one step for a chain saves almost half for short arrays and nothing for long ones. "In one step" was measured with two arrays of the same total length, because no compiler builds a chain at once yet.

A loop with `all = a + all` copies everything each time and takes quadratic time. `appending` has the same cost and the same remedy: grow the end.

### For the whole machine

Both forms work on values that the task holds. They share nothing, wait for nothing and may run in any task on any thread. Memory is that of the result, and of the right side if it is not a literal. With one worker and with many they do the same.

## Drawbacks

- **`+` also means addition.** In NumPy, `[1, 2] + [3, 4]` on its arrays is `[4, 6]`. Somebody who comes from there can expect that.
- **Order matters.** For numbers `a + b == b + a`, for arrays not. This is so for text already.
- **It hides a copy behind a short sign.** `a + b` costs time and memory with the length of both. `appending(contentsOf:)` does not say so either, but it looks like more work.
- **Two spellings,** if the method stays. See question 124.
- **RFC 0041 says that `+` is for arithmetic,** and its lint reports a struct whose `+` joins two lists. That lint stays. The language would then do for two of its own types what it advises against for others.

## Rationale and alternatives

**Do nothing.** It works, and it is honest about what happens. The price is about a thousand lines that say a name twice. This is the choice if Finch wants fewer meanings for `+` more than shorter code.

**Only `+=`.** Most of the gain is there. But `a += b` is `a = a + b` everywhere else in Finch, and here the right side of that sentence would not compile.

**`items += item` for one element.** Shorter by two brackets. With `[[Int]]` a reader must know the type to tell one row from many, and the compiler must choose by type. Kotlin has both forms *(from memory)*.

**Methods that change the array,** `items.append(item)`. This is what Swift does. In Finch methods never change a value, and a call that does would need a mark at the call and a rule for every struct. That is a much larger change.

**Another sign,** such as `++` in Erlang or `~` in D. It leaves `+` to numbers, and is the cleanest answer if text did not use `+`. Text does. Two signs for joining would be harder to learn than one sign with two meanings.

**Spreading inside a literal,** `[..start, ..body, 0xff]`, as in C#. It mixes elements and arrays, needs no new meaning for a sign and builds the array at once. For two arrays it is longer than `+`, and to grow one it names the variable twice again. It fits beside `+` and could come later.

**A lazy result,** so that `a + b` is a view or a stream. Then the type of `a + b` is not `[T]`, both arrays stay alive as long as the view, and going through it twice does the work twice. A reader could not tell when the copy happens. `streams.chain` says it by name.

**A library function,** `arrays.join(a, b, c)`. It can build the result at once. It needs an import and is not shorter than the method.

**Operators for sets and dictionaries,** `a | b` or `a + b`. Turned down by Ryan on 26 December 2026, who prefers the explicit names. For a dictionary the sign does not say which side wins, and a value is lost without a word. Both would be rare: the standard library and `finch-wisps` call `union` twice, `intersection` once and `merging` five times.

**A set written as a literal,** `let s: Set<Int> = [1, 2]`. Turned down with them. `Set.from([1, 2])` says what it makes.

**Leaving `get(key, default:)` as the way to read** and adding only the assignment. Then the same words stand in two places for one idea.

## Prior art

| System | What it does | What it teaches |
| --- | --- | --- |
| **Swift** | [`+`](https://developer.apple.com/documentation/swift/array/+(_:_:)-n33n) takes an array and any sequence and builds a new array. [`+=`](https://developer.apple.com/documentation/swift/array/+=(_:_:)-676ib) appends in place, in time that depends on the right side only. For lazy joining there is [`chain`](https://github.com/apple/swift-algorithms/blob/main/Guides/Chain.md) in a package | The same split: a sign for building, a name for going through. |
| **Swift**, the regret | [Seven one-element arrays joined with `+`](https://forums.swift.org/t/concating-literal-arrays-causes-compile-problems/10275) did not compile in a reasonable time in Swift 4.0.3. Whether that is still so was not tested. `+` has many meanings there, and the compiler tries combinations | One rule and equal types on both sides. Then nothing is tried. |
| **Rust** | `String + &str` exists, `Vec + Vec` does not. A [request for it](https://github.com/rust-lang/rust/pull/38573) was closed. [The reason](https://github.com/rust-lang/rust/pull/38573#issuecomment-270444499): `+` on vectors "has a couple of natural meanings", and `extend` is "already quite ergonomic". In that discussion a maintainer says that others regret `+` for text | The best case against this RFC. The second reason does not hold here: Finch has no `items.extend(more)` that stands alone. The first does, and Finch has no arrays that calculate. |
| **D** | Uses `~`, because with `+` [`"10" + 3 + 4`](https://dlang.org/spec/arrays.html#array-concatenation) could be `17`, `"1034"` or `"107"` | The dilemma needs automatic conversion. In Finch `"10" + 3` is an error. |
| **Go** | No `+` for slices. [`slices.Concat`](https://blog.carlana.net/post/2024/golang-slices-concat/) always returns a new slice, to avoid writing into one that somebody else still reads. The [first proposal](https://github.com/golang/go/issues/56353) could reuse a slice | A new value every time. Finch arrays are values, so sharing cannot show. |
| **Python** | `+` makes a new list and `+=` changes the old one, so other names for it see the change. The FAQ explains why [`a_tuple[0] += ['item']`](https://docs.python.org/3/faq/programming.html#faq-augmented-assignment-tuple-error) both works and fails. The manual warns that repeated `+` is [quadratic](https://docs.python.org/3/library/stdtypes.html#common-sequence-operations) | `a += b` must be `a = a + b` and nothing else. |
| **Kotlin** | `+=` on a changeable list in a `var` is [an error](https://discuss.kotlinlang.org/t/compiler-error-assignment-operators-ambiguity-all-these-functions-match/5069): it could change the list or replace it | One meaning for `+=`. |
| **C#** | [Spread elements](https://learn.microsoft.com/en-us/dotnet/csharp/language-reference/operators/collection-expressions#spread-element): `[.. vowels, .. consonants, "y"]` | A good form for mixed parts. See the alternatives. |
| **Erlang** | [`++`](https://www.erlang.org/doc/system/listhandling.html) copies the left list. The manual marks a loop that does this with "DO NOT" | The cost belongs in the guide, beside the sign. |

Sets and dictionaries:

| System | What it does | What it teaches |
| --- | --- | --- |
| **Swift** | [`cart[item, default: 0] += 1`](https://www.swift.org/blog/dictionary-and-set-improvements/). [`merging`](https://developer.apple.com/documentation/swift/dictionary/merging(_:uniquingkeyswith:)-6cztu) requires a rule for keys in both. Sets have named methods *(from memory)* | The form proposed here. Our `merging` keeps its default, which is used. |
| **Python** | `a \| b` for dictionaries, the right side wins. It [began as `+`](https://peps.python.org/pep-0584/), and "many people" had "serious objections". Adding the values was "too specialised" to be the default | Even there `+` was the wrong sign. |
| **Kotlin** | [`+` on maps](https://kotlinlang.org/docs/map-operations.html), the right side wins. `-` removes a key | A reader must know the rule. |
| **Rust** | `map.entry(key).or_insert(0)` for updates, `\|` and `&` for sets *(from memory)* | An update names the key once. |
| **Go** | [`maps.Copy`](https://pkg.go.dev/maps#Copy) overwrites, and there is no type for sets *(from memory)* | A name is enough. |

The same task, to join three parts:

```swift
var packet = start + body          // Swift
packet += end
```

```go
packet := slices.Concat(start, body, end) // Go
```

```rust
let mut packet = start.to_vec();   // Rust
packet.extend_from_slice(&body);
packet.extend_from_slice(&end);
```

```finch,ignore
let packet = start + body + end    // Finch, proposed
```

Swift and Python build a new array for `+`, and Go has a function that does. D and Rust decided against the sign. Their reasons about conversions and about `extend` do not hold for Finch. What remains is that a sign should have one meaning. Finch gave that up when text got `+`.

## Verification

- **Results:** random arrays against `appending(contentsOf:)`, in debug and release, natively and in the interpreter: numbers of every size, texts, structs, classes, optionals, arrays of arrays, empty sides, and `a + a`, `a += a`.
- **Values:** after `b = a` and `a += [x]`, `b` is unchanged. The same for a field, an element, a captured variable and an actor's state.
- **References:** each element is held as often as after `appending`. The leak and memory checks run with classes as elements.
- **Growing in place:** a loop of 40,000 `+=` on a variable, a field and an element of an array takes time in proportion to its length. The lint `L0030` still finds the slow form through a variable.
- **The promise:** the compiler's output for `items += [x]` has no array for the right side, checked on the intermediate code and not by time. Instructions for a loop within 5 % of `appending(x)`. **If this cannot be kept, the RFC should not land.**
- **Entries:** the key and the default are evaluated as often as the rules say, with counters. 40,000 additions to one array in a dictionary take time in proportion to their number. Reading with a default leaves the dictionary as it was.
- **Merging:** the closure runs once for each shared key, in debug and release, and an early `?` leaves both sides alone.
- **Refused:** each case of *Guide-level explanation*, with its text and place, and no second error after the first.
- **Compile time:** 200 arrays joined in one expression compile in time that grows with their number.

## Plan

1. **`+` and `+=` for two arrays,** with rows 1 to 3 of the table and the new messages. The guide, its **Reject** example, the editor and the skill for agents change with it. Go on if the promise above holds.
2. **Build a chain at once.** Separate, because it only saves time. Skip it if it makes the compiler harder to read than the numbers are worth.
3. **`[key, default:]` and the rule for `merging`,** if questions 127 and 128 are answered with yes. Separate from the arrays.
4. **One spelling.** Change the standard library, examples and guide. Then remove `appending(contentsOf:)`, if question 124 is answered with yes, with an error that shows the new form.

Stages 1 and 2 change the compiler and not the runtime. Whether stage 3 needs the runtime was not looked at.

## Unresolved questions

- **123. Should arrays have `+` and `+=`, for two arrays of the same type only?** I recommend yes.
- **124. Should `appending(contentsOf:)` go when they are there?** I recommend yes, in stage 4. Finch wants one spelling for each operation, there are no users yet, and the change can be made by a script. `appending(item)` stays for use inside an expression, such as `send(items.appending(last))`.
- **125. Should the guide teach `items += [item]` to grow a variable by one element?** I recommend yes, and `items = items.appending(item)` stays valid. Changing the thousand existing places can wait for other work on those files.
- **127. Should `d[key, default: value]` read and update an entry, and replace `get(key, default:)`?** I recommend yes.
- **128. Should `merging` take a closure that decides for keys in both?** I recommend yes, beside the form without one.

Answered: **126,** operators for sets, dictionaries, ranges or streams: no (Ryan, 26 December 2026).

## Future possibilities

- Spreading inside a literal, `[..a, x, ..b]`.
- `+` for constant texts and arrays of a module. `let greeting = "a" + "b"` is the error `E0405` there today.

## What was checked

**Run** on macOS arm64 with the installed Finch: the programs marked `finch`, the error messages quoted as those of today, `[] + []`, `rooms["a"] += [2]`, the constant above, and the table of costs. The counts of uses come from a text search that sees one line at a time, so they are close and not exact.

**Read:** the check of `+` in `crates/finch-sema/src/infer/expr.rs` and of `+=` in `infer/stmt.rs`, the joining of text in the runtime, and the linked pages.

**Guessed:** that an empty literal on the left can take its type from the right without new work in the checker, and that the existing code for growing in place fits `+=` on arrays as it fits text. Nothing was built. Linux was not measured.

## References

- [RFC 0041 on operators](0041-operators-for-library-types.md), [RFC 0033 on changing a stored collection](0033-updates-through-a-variable.md), [RFC 0012 on lazy operations](0012-ranges.md)
- [Strings and collections](../../guide/src/strings-and-collections.md) and [streams](../../guide/src/stdlib/streams.md) in the guide
- Swift: [`+`](https://developer.apple.com/documentation/swift/array/+(_:_:)-n33n), [`+=`](https://developer.apple.com/documentation/swift/array/+=(_:_:)-676ib), [a chain that did not compile](https://forums.swift.org/t/concating-literal-arrays-causes-compile-problems/10275)
- Rust: [the closed request](https://github.com/rust-lang/rust/pull/38573). Go: [the proposal for `Concat`](https://github.com/golang/go/issues/56353). D: [arrays](https://dlang.org/spec/arrays.html#array-concatenation)
