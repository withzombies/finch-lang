# Questions waiting for an answer

Written on 22 December 2026. Each has a recommendation, so "yes" is enough, for example
"1 to 4 yes, 5 no". Remove a question here when it is answered and record the answer in
its RFC. The numbers do not change when others are removed.

## Secrets

[RFC](closed/log-privacy.md).

53. **What shall happen to a header marked as secret when a server redirects to another site?**
    Unmarked headers keep going along. Only a header set with `mem.Secret` is affected, and no
    released version has that mark, so no existing program changes. Dropping it without a word
    would show up as a puzzling 401 from the other site.
    Others use a fixed list of names: Go, reqwest, OkHttp, requests and curl drop `Authorization`,
    and most also cookies, but send an `X-API-Key` on. `follow-redirects` for Node has a list
    that the program fills, `sensitiveHeaders`, after that was reported as CVE-2026-40895.
    Proxies such as nginx and Envoy normally hand the redirect to the client and do not follow it.
    *Recommended: do not follow such a redirect. Return an error that names the header and the
    other site, and let a request say that the header may go along or be left out.*

The next free number is 57.
