# RFC — Change a stored collection through a variable without a copy

**Status** — Implemented as decided on 2026-12-24: a corrected guide and the lint `L0030`. See
[Strings and collections](../../../guide/src/strings-and-collections.md). The compiler change and
a `take` operation were turned down. *Today* describes the compiler before that.

## Summary

`self.members[room] = (self.members[room] ?? [:]).inserting(id, forKey: id)` changes the
dictionary in place. The same update through a variable copies the whole dictionary each
time, because the entry and the variable both hold it. The compiler should take the value
out of the storage at the first change, if nobody can look there before the new value
arrives. The guide also gives wrong advice, which can be corrected at once. I recommend the
guide change and a lint first, and the compiler change as a separate project.

## Motivation

```finch
actor Rooms { var members: [String: [Int: Int]] = [:] }
impl Rooms {
    func add(_ room: String, _ id: Int) {
        var known = self.members[room] ?? [:]
        known[id] = id
        self.members[room] = known
    }
}
let rooms = Rooms()
rooms.add("a", 1)
```

Instructions for a whole run that adds this many members, macOS arm64, release:

| Members | One expression | Through a variable | Variable, with the entry emptied first |
| --- | --- | --- | --- |
| 10,000 | 105 million | 424 million | 100 million |
| 20,000 | 164 million | 1,414 million | 156 million |
| 40,000 | 278 million | 5,220 million | 264 million |

The result is right in all three. Only the time grows with the square of the size. Wisp has
the form in `Ledger.noticed`, with a loop between the read and the store.
`MemorySessionStore.put` empties the field first to avoid the copy.

The guide lists this case under "Another variable or a closure still holds the old value". A
few lines later it says "Update a local variable and store it afterwards". Taken literally
for a field, that is the slow form.

## Guide-level explanation

The advice in *Strings and collections* becomes:

> The new value comes from a trait method, an actor method or a function with a longer body.
> Read the old value into a variable, store an empty collection in its place, change the
> variable and store it.

With the compiler change, the first example needs no such care. A copy remains if the old
value is still used, as here:

```finch,ignore
let known = self.visitors[node] ?? [:]
self.visitors[node] = known.removing(key)
return known[key]?.document ?? ""
```

Read `known[key]` before the update to avoid it.

## Reference-level explanation

`give_up` in `finch-mir/src/lower_hir/owners.rs` already does this inside one assignment. It
runs after all code of the user. It compares the buffer in the storage with the one that the
update holds, clears the storage if they are the same, applies the update and stores the
result. Nothing can run in between, so nobody sees the empty storage.

Here statements of the program are in between. So a new pass has to find a variable `x`, a
place `P` and three points: the read of `P` into `x`, the first change of `x`, and the store
of a value made from `x` into `P`. It calls `give_up` right before the first change if all
of these hold:

1. **The store always follows.** No path from the change to the store leaves the function,
   by `return`, `?`, `break` or a cancellation. A trap is allowed, since it ends the process.
2. **Nobody looks in between.** There is no wait, no lock, no spawn and no call of a function
   that could read the field. A field of the same name in *any* object of the class counts,
   because two variables can name one object.
3. **It is the same place.** The object and the key of the entry are locals that do not
   change between the read and the store.
4. **No `drop` can look.** The elements have no `drop` method, closure or trait object whose
   release a program can notice (`release_is_observable` answers this today).
5. **The old value is not read after the change.** Otherwise a copy is needed anyway.

A second owner, such as another task, still forces a copy. The runtime counts it. A wrong
answer to 5 therefore costs time. A wrong answer to 1 or 2 loses data, so the verifier has to
check both on its own, as it does for borrowed locals.

With a loop, `give_up` has to come before the loop. A loop polls, and a poll can report a
cancellation. In a function that can be cancelled, `Ledger.noticed` would therefore still
copy once for each call, as today. The answer would be to put the old value back on that
path, but it has already been changed. Workers do not matter here: a turn of an actor and a
class with `var` fields both belong to one task.

## Drawbacks

- The rule for when a copy happens gets longer, and a call added between the two lines can
  bring the copy back without a sign. A lint has to say so.
- A mistake in the analysis loses data instead of time.
- An entry of a dictionary needs one more lookup to clear it.

## Rationale and alternatives

- **Only the guide and a lint.** `L0029` reports a similar copy for fields in a loop, but
  no entries. This is small, safe and works for loops and calls too, because the program
  says what others may see.
- **Decide at run time.** The storage could be told that its value is lent out. Each read of
  every field would then have to look for that. Too expensive.
- **A `take` operation**, such as `var known = self.members.take(room) ?? [:]`. It names what
  happens and needs no analysis. It is one more operation to learn, and an early return
  loses the value, which the reader can see.
- **Do nothing.** The program stays correct, and a growing collection becomes slow without
  a message.

## Prior art

Swift copies in the same case. Its answer is to change the storage itself, through
`inout` and `_modify`. Rust makes the program take the value with `std::mem::take`. Koka and
Lean reuse a value whose count is one, as Finch does, and also need the last reference to go
away first.

## Verification

- The table above, with equal growth in all three columns.
- One program for each condition that prints what an observer sees, in both profiles and in
  the MIR interpreter: an early return, `?`, a cancellation, a second name for the object, a
  key that changes and a `drop` method.
- A verifier test for each condition that breaks finished MIR and expects a refusal.
- Stop if the verifier cannot decide condition 2 without the analysis of the pass.

## Plan

1. *Done.* Correct the guide and add a lint for this form, with fields, elements and entries.
   It is a rule of its own, `L0030`, because `L0029` reports only copies in a loop.
2. Fields, without branches or loops between the read and the store.
3. Entries of dictionaries, with `??`.
4. Branches. Loops only in functions that cannot be cancelled.

## Unresolved questions

- **73.** Is step 1 enough for now? **Yes** (2026-12-24). Steps 2 to 4 are not planned. They
  need a program that follows the lint and is still hard to write.
- **74.** Should dictionaries and fields get `take`? **No** (2026-12-24). The lint found one place
  in Wisps and none in the library, the examples and the stress programs. Storing an empty
  collection first does the same.
