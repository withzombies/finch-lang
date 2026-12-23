# Questions waiting for an answer

Written on 22 December 2026. Each has a recommendation, so "yes" is enough, for example
"1 to 4 yes, 5 no". Remove a question here when it is answered and record the answer in
its RFC. The numbers do not change when others are removed.

## Reading SQL rows one at a time

[RFC](open/streaming-queries.md#unresolved-questions).

7. **May a task from an outer scope get `.busy`, although it only had to wait?** This was
   written before each transaction got its own connection, which may make it unnecessary.
   *Recommended: do not answer yet. I will check it against the new rules first.*

## Timeouts

[RFC](open/timeouts.md#unresolved-questions), with what other languages and drivers do.

9. **Should recursion without a loop stop at a deadline?** *Recommended: yes, if a prototype
   costs at most 2% in the benchmarks.* It would use the stack check that recursive functions
   have anyway. A plain check in each call makes `fib` 2.2 times slower.
10. **Should limits be a `Duration` before 1.0?** *Recommended: yes,* written
    `Duration.seconds(5)`. `waitingAtMost:` on a permit and on a pool would take one too.
11. **Should a late error be kept inside `.expired`?** *Recommended: no.* It is usually a
    consequence of the deadline, and Finch cannot tell.
12. **Should a cancelled query be stopped on the server?** *Recommended: PostgreSQL yes, by
    default. MySQL no,* because its command can hit the wrong query behind a load balancer.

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
