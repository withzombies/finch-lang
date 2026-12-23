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

## Passing shared objects

[RFC](open/shared-object-calls.md#unresolved-questions). Tasks that share an object, or only
use objects that were once shared, wait for each other. Numbers 22 to 27 are taken elsewhere.

29. **What decides whether calls borrow their arguments?** *Recommended: at least 10% more
    requests in Wisp with 8 tasks,* measured after the gate is repaired.
30. **At a call through a closure or a trait, may the type decide?** Objects are borrowed, and
    arrays, strings and values that hold them are handed over. *Recommended: yes.* Otherwise
    a closure that builds an array would copy it each time.
31. **May a temporary value live until the call returns?** Today a function can free it
    earlier. *Recommended: yes,* with a limit of 5% on peak memory.
32. **Should a program be able to mark an object as never freed?** *Recommended: no.* Look
    again if one shared object is still slow after that.

## Unreachable actors

[RFC](open/unreachable-actors.md#unresolved-questions). The counter that all shared objects meet
at is divided right after the shared connections. Then the search stops holding up actor calls.
None of these questions holds up the first change.

34. **Which objects should that search check?** *Recommended: keep today's search,* which reads
    everything that idle actors can reach and uses a hundredth of the time.
35. **Should the small checker for memory order join the repository?** *Recommended: yes,* with
    the first change. It takes half a minute, or three seconds without its largest case.
36. **May a dead group in a very large program stay for up to twice as long** in exchange for
    short pauses? With a million objects that is 29 seconds and not 15. *Recommended: yes.*
