# Questions waiting for an answer

Written on 22 December 2026. Each has a recommendation, so "yes" is enough, for example
"1 to 4 yes, 5 no". Remove a question here when it is answered and record the answer in
its RFC. The first group blocks work that is ready to start.

## Blocking work now

1. **How should a timed wait for a permit look?**
   *Recommended: `gate.withPermit(waitingAtMost: ...) { ... }`.* Today a timeout around
   `gate.acquire()` can lose the permit for good. In a test, 0 of 4 came back. The limit
   covers only the wait, and the permit always comes back.
2. **How long should a call wait for a pool connection by default?**
   *Recommended: 30 seconds, adjustable for each pool.* It needs question 1.

## Shared connections

[RFC](open/shared-connections.md#decisions). These are for part 2, the shared module.

3. **The name of the module?** *Recommended: `connections`.*
4. **How does a driver say "the server answered with an error"?**
   *Recommended: named cases, `.answer` and `.refused`.*

## Reading SQL rows one at a time

[RFC](open/streaming-queries.md#unresolved-questions).

5. **May `withRows` on a pool refuse writes?** *Recommended: yes.* The error is immediate
   and always the same.
6. **May a pool close a connection when the reader stops early and much is left?**
   *Recommended: yes.*
7. **May a task from an outer scope get `.busy`, although it only had to wait?** This was
   written before each transaction got its own connection, which may make it unnecessary.
   *Recommended: do not answer yet. I will check it against the new rules first.*
8. **Should `busy` be its own error?** *Recommended: yes*, before 1.0.

## Timeouts

[RFC](open/timeouts.md#unresolved-questions). The RFC gives no recommendation for these.

9. Should recursion without a loop check for a deadline? The cost is not measured.
10. Is a `Duration` type wanted before 1.0? If so, should `.seconds(5)` work first?
    This also decides how `waitingAtMost:` in question 1 is written.
11. Should a late error be kept, for example inside `.expired`?
12. Should Postgres and MySQL ask the server to stop a cancelled query?

## Tasks that move between threads

[RFC](open/task-migration.md#unresolved-questions). The test mode can be built and run
without these answers. They matter before moving becomes the default.

13. **Which slowdown is acceptable for a contended lock?** *Recommended: 10%.*
14. **May the default use a time threshold such as 100 µs?** Only a policy with one has
    kept up on a contended lock so far.
15. **Is a written rule enough for Rust libraries with hidden thread-local state?** The
    alternative is a key in `finch.toml` that makes such a binding stay on its thread.
16. **Should `finch check` mention a handle that keeps its task on one thread?**
17. **May a future that is `Send` move during a call?**
18. **May `finch-rt` use loom for tests?**
19. **Which computers may run the 72 hour tests?**

## Secrets in logs

20. **Should headers such as `X-API-Key` be marked as secret?** Only the headers that OkHttp
    hides are hidden today. *Recommended: no guessing, and a way for a program to mark its
    own headers.*
21. **Should `SecretBytes` overwrite its memory when it is released?**

## Values that a block must give back

[RFC](open/lent-values.md#unresolved-questions). Nothing waits for these. Questions 23 to 27
matter only if the prototype works.

22. **Build a prototype of `lent`?** *Recommended: yes, and nothing more for now.* The
    compiler would refuse a block that keeps its `tx`. The number in `tx` already makes that
    mistake safe while the program runs.
23. **Is `lent` the right word?** *Recommended: yes.*
24. **Do functions that pass a lent value on inherit the promise?** *Recommended: yes.*
25. **Must an implementation of a trait repeat the word?** *Recommended: yes.*
26. **May a lent value go to an actor?** *Recommended: not at first.*
27. **Refuse if a trait implementation that is never used keeps the value?** *Recommended:
    yes, and name that implementation in the error.*
