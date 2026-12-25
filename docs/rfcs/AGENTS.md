# Writing a Finch RFC

An RFC explains a problem, proposes a change and compares it with the other choices. The
form follows [Rust's RFCs](https://github.com/rust-lang/rfcs/blob/master/0000-template.md).
The reader is somebody who knows Finch but not this problem. They should be able to decide
after reading it once.

## When to write one

Write an RFC for a change to the language, to the promises of a public API, to scheduling,
memory or safety, or when there are several good designs and somebody has to choose. A bug
fix or a small addition needs a test and a guide change, not an RFC. If a bug needs a design,
file the bug report in `docs/` and link the two.

## How to file one

1. **Look for an earlier one** in the [index](README.md), also under *Turned down*. Extend an
   open RFC if it covers the same problem.
2. **Reproduce the problem** on the current `main` with a small program. Note the commit, the
   machine and the numbers.
3. **Research how others solve it**, before you choose a design. See [Prior art](#prior-art).
4. **Write `docs/rfcs/NNNN-short-name.md`.** `NNNN` is the next free number in the
   [index](README.md), with four digits, and the name is the subject, such as
   `0025-timeouts.md`. A number is never used again, also not that of an RFC that was turned
   down. The file keeps its number and its place for good, so a link to it stays right.
   If two branches take the same number, the one that lands second takes the next.
   Use the [structure](#structure) below.
5. **Add a row to the table** in [README.md](README.md): number and title, state and what
   it needs. In a text, name another RFC by its number and subject, as in
   "RFC 0041 on operators", and link it.
6. **Add each open question to [questions.md](questions.md)** with the next free number and a
   recommendation. Numbers are never used again. Use the same number in the RFC.
7. **Do not start building** until Ryan has accepted the design. "Accepted in part" names
   the accepted steps, and only those may be built. A prototype to learn something is fine in
   a worktree of its own.

## Keep the status right

The line that begins with `**Status:**` comes first and says what is true today:

| Status | Meaning |
| --- | --- |
| Proposed | Waits for a decision. Nothing may be built on it. |
| Accepted, or accepted in part | Name the accepted steps and the date. |
| Being built | Name the finished steps, and the branch if they are not on `main` yet. |
| Paused | Say since when, what exists and where it is saved. Nobody works on it. Its questions stay in the RFC and not in `questions.md`. |
| Implemented | Link the guide chapter that now has the rules. |
| Turned down | Say why in one or two sentences, so nobody has to propose it again. |

Change the status in the same commit as the work. Mark finished steps in the plan with
*Done.* When a question is answered, record the answer in the RFC and remove the question
from `questions.md`. When everything is implemented or the proposal is turned down, move its
row in the index to *Closed*. The file stays where it is. The guide describes
Finch as it is. An RFC never replaces the guide change.

## Structure

Copy this. Keep the order, and leave out a section only if it would be empty.

````markdown
# RFC 0042: What changes, in plain words

**Status:** Proposed, not implemented. *Today* describes the compiler at `abc1234`
(December 2026). Examples marked `ignore` show the proposed syntax and do not compile.

## Summary
The problem, the proposal and the recommendation in at most ten lines, with one example.

## Motivation
What goes wrong today. A complete program, what it prints and what it should print. Who
meets this, how often and what it costs them.

## Guide-level explanation
Teach the change as if it existed, the way the guide would. Start with the shortest
useful program. Show a mistake and the error message that it gives.

## Reference-level explanation
The exact rules. Signatures, order, failure, cancellation, memory and what happens with one
worker and with many. How the compiler, runtime and library do it. Which rules interact.

## Drawbacks
Why we might not want this. Include cost, new concepts and code that stops compiling.

## Rationale and alternatives
Each serious alternative, with an example and the reason against it. Always include "do
nothing" and "a library instead of a language change".

## Prior art
How other languages and libraries do it, and what we learn from each.

## Verification
Tests, proofs and mutations that would show that it works, and which result would stop it.

## Plan
Steps that can land separately. For each: the work and what must be true to go on.

## Unresolved questions
Numbered as in questions.md. Each has a recommendation that "yes" can answer.

## Future possibilities
What this makes possible later and is not part of the proposal.

## What was checked
What we ran, what we only read, and what we guess.

## References
````

An RFC about an API must also answer the points under *Design for the whole machine* in the
[main instructions](../../AGENTS.md#design-for-the-whole-machine): parallel use, tasks that
move, bounded memory and a default that is safe and fast.

## Prior art

Always include this section. Look at least at these, as far as they fit the subject:

- **Languages close to Finch:** Swift, Go, Rust and Kotlin.
- **Languages that chose differently:** for example Java, Erlang, Python, C# or Zig. A
  different answer teaches more than a third copy of the same one.
- **The best-known libraries** for the subject, such as Tokio, OkHttp, pgx or SQLAlchemy.
- **What they regret.** Search their issues, proposals and changelogs for changes of mind.

Read the documentation or the source and link the page that supports the claim. Write
*(from memory)* after anything that you did not look up. A table works well. Its last column
matters most, because it says what the example means for Finch:

| System | What it does | What it teaches |
| --- | --- | --- |
| **Go** | [`Rows`](https://pkg.go.dev/database/sql#Rows) must be closed, and `rows.Err()` must be checked after the loop | Both are easy to forget. A block that closes by itself avoids both. |
| **Python** without the global lock | [Pauses all threads](https://github.com/python/cpython/blob/main/InternalDocs/garbage_collector.md) to look for circles | A pause is acceptable to a large project. We still pay for it in every server. |

Show the same small task in two or three of the languages if the API is the subject. Readers
compare code faster than descriptions:

```go
rows, err := db.Query("SELECT name FROM birds")
if err != nil { return err }
defer rows.Close()
for rows.Next() { /* rows.Scan(&name) */ }
return rows.Err()
```

Do not copy a design because it is popular. Say which of its reasons hold for Finch.

## Examples

- Every rule has an example, and every restriction has one that is refused, with its message.
- Compile what can compile today, and label the fence `finch`. Label proposed syntax
  `finch,ignore`. Never show output that you did not see.
- Prefer one example that grows through the RFC to ten unrelated ones.

## Style

- Tell one story from the problem to the plan. After several changes, rewrite the text as a
  whole. Do not leave a trail of additions and corrections.
- Give the background before the first special term. Use short sentences and plain words.
- Recommend one design. Do not leave the reader with a list of equal options.
- Prefer explicit rules to guesses about what a program means.
- Put numbers in a table with the machine, the commit and the number of runs. Say when a
  number comes from a prototype or a busy machine.
- Write what is not known. "We did not test x64" is useful. Silence is misleading.

## Before you ask for a review

- [ ] Somebody can decide after the summary, and check the reasons in the rest.
- [ ] The problem is shown by a program that was run on a named commit.
- [ ] The status, the index row and `questions.md` agree.
- [ ] Prior art has links, and says what each example means for Finch.
- [ ] Doing nothing is one of the alternatives.
- [ ] Every question has a recommendation.
- [ ] All links work, and *What was checked* separates run, read and guessed.

Good examples: [passing shared objects](0027-shared-object-calls.md) for a runtime change with
measurements, [reading rows one at a time](0023-streaming-queries.md) for an API, and
[values that a block must give back](0026-lent-values.md) for one that was turned down.
