# Questions waiting for an answer

Written on 22 December 2026. Each has a recommendation, so "yes" is enough, for example
"1 to 4 yes, 5 no". Remove a question here when it is answered and record the answer in
its RFC. The numbers do not change when others are removed.

## Secrets

[RFC](closed/log-privacy.md).

53. **Shall a header that is marked as secret be dropped when a server redirects to another site?**
    Today only the headers for logins and cookies are dropped, so a marked API key goes along.
    *Recommended: yes, drop it.*

## The HTTP server

[RFC](open/http-bodies.md#time).

54. **May the limit for slow uploads work like the new one for replies,** with 60 seconds for each
    16 KiB? Today a client that quickly sends almost 16 MiB may then be silent for about 9 hours and
    keeps its place. *Recommended: yes.*
55. **Are 60 seconds for each 16 KiB of a reply right?** In a test, a client at 3,000 bytes a second
    needed 45 seconds for one step, and one at 1,000 bytes needed 115 seconds and would be cut off.
    The first answer was given for 500 bytes a second. About four minutes would keep such clients, but
    a client that is gone would hold its place that long. *Recommended: keep 60 seconds, as nginx and
    Apache do, and let a program change it.*

## Open files

No RFC yet.

56. **May a Finch program raise its own limit for open files when it starts,** as Go programs do since
    Go 1.19? On macOS the usual limit is 256, so only 32 HTTP requests run at once and the rest wait
    their turn. A child process would get the old limit back. *Recommended: yes, as its own small
    change with a test on both systems.*

The next free number is 57.
