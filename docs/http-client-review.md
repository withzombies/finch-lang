# HTTP client review for Finch 1.0

The design test is a short program that sends a photo with a caption,
reports progress, checks what the server said and saves the response
without leaving a partial file. The [guide](../guide/src/stdlib/tls-and-http.md#sending-and-receiving-files)
shows how to do each step with a real client and a mock.

## What to borrow

| Reference | Useful idea | Finch choice |
| --- | --- | --- |
| [Alamofire uploads](https://github.com/Alamofire/Alamofire/blob/master/Documentation/Usage.md) and [MultipartFormData](https://alamofire.github.io/Alamofire/Classes/MultipartFormData.html) | Separate raw files from forms and expose progress. Large forms need a memory policy. | Use `uploadFile` for a single PUT or `withMultipart` for fields and files. Measure the parts, then write them directly in order. |
| [HTTPX](https://www.python-httpx.org/quickstart/#sending-multipart-file-uploads) | Combine text fields and files, with explicit filenames and media types when needed. | A form preserves repeated names. A path contributes only its final component unless the caller supplies a filename. |
| [reqwest](https://docs.rs/reqwest/latest/reqwest/multipart/struct.Part.html) | Distinguish a buffered part from a stream of known length. | `bytes` accepts existing bytes. `file` stores a path and streams a regular file. The writer supplies one exact length and checks the actual read. |
| [Ktor](https://ktor.io/docs/client-requests.html) | Report progress while a body is being transferred. | A closure receives cumulative bytes and total encoded length. Status and progress stay separate. |

A server may consume a request even if the response never arrives.
[RFC 9110](https://www.rfc-editor.org/rfc/rfc9110.html#section-9.2.2)
explains why method semantics matter when deciding to retry. Retry
middleware never repeats a POST, PATCH or streaming upload. A complete
response can still carry an unsuccessful status. Inspect it or call
`errorForStatus()`. Redirects have [their own rules](../guide/src/stdlib/tls-and-http.md#when-a-request-can-run-twice).

## What a release candidate must demonstrate

- [Multipart and raw file tests](../stdlib/http/upload_tests.finch) compare
  every wire byte, including UTF-8 fields, file bytes containing zeros,
  repeated names, boundaries and the length. They check size changes,
  progress, body ownership, a live 307 and a cancelled transfer. The
  format follows [RFC 7578](https://www.rfc-editor.org/rfc/rfc7578.html).
- [Limit tests](../stdlib/http/limits_tests.finch) cover fixed, chunked
  and EOF-delimited bodies, timeouts during backoff and the number of
  calls when no reply arrives.
- [Loopback servers](../stdlib/http/server_tests.finch) check the native
  and Finch HTTP/1.1 paths against the same redirects. The mock alone
  cannot exercise connection teardown, URL resolution or header forwarding.
- A download publishes a whole file only after a complete 2xx response.
  A partial response or decoded size failure must preserve the old file.

## Remaining limits

The upload writer uses HTTP/1.1, including over TLS. It requires stable
regular files and does not detect edits that keep the same size. The
mock caps recorded uploads at 16 MiB. An HTTP-date in `Retry-After`
returns control to the caller. Unknown-length upload streams, resumable
transfers, native HTTP/2 upload multiplexing and background transfers
that survive process exit would need separate contracts and tests.
