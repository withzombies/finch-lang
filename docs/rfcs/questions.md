# Questions waiting for an answer

Written on 22 December 2026. Each has a recommendation, so "yes" is enough, for example
"1 to 4 yes, 5 no". Remove a question here when it is answered and record the answer in
its RFC. The numbers do not change when others are removed.

## Reading SQL rows one at a time

[RFC](open/streaming-queries.md#unresolved-questions).

7. **May a task that was started inside a transaction, but belongs to a scope around it, be refused
   when it uses the same pool?** Checked on 23 December: this still happens, and at once, with an
   error that says what to do. Waiting instead could hang, because the transaction may be waiting
   for that task. *Recommended: yes, keep refusing.*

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
