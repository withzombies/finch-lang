# URIs, Resolution & Paths (`uri`)

[API reference](../api/index.md) · [`uri`](../api/uri.md)

```finch
import uri

func main() {
    let name = "cedar waxwing"
    let path = "/birds/" + uri.percentEncode(name)
    precondition(path == "/birds/cedar%20waxwing")
    precondition(uri.percentDecode(uri.fileName(path)) == .ok(name))
}
```

The `uri` module provides RFC 3986 URI and URI-reference parsing, component inspection, relative resolution (§5.2), percent-encoding/decoding, query parsing, and slash-separated path helpers.

- **`Send`**: `Uri` and `UriError` are immutable value types and automatically `Send`.
- **`onExit` safety**: All functions and methods in `uri` are pure value operations (no I/O, spawning, or parking).
- **Synthesized traits**: `Uri` derives `Equatable`, `Hashable`, `Debug`, `Encode`, and `Decode` (plus `Display` via `toString()`). `UriError` derives `Equatable` and `Debug` (plus `Display` via `message()`).

---

## Core Types

### `Uri`

Parsed RFC 3986 URI with lowercased `scheme` (and lowercased `host` for `http`, `https`, `ws`, and `wss`):

```finch,ignore
pub struct Uri: Equatable, Hashable, Debug, Encode, Decode {
    pub let scheme: String
    pub let userinfo: String?
    pub let host: String
    pub let port: Int?
    pub let path: String
    pub let query: String?
    pub let fragment: String?
}
```

### `UriError`

| Case | Meaning |
| :--- | :--- |
| `.empty` | Input string was empty. |
| `.invalidScheme(String)` | Scheme was missing or violated `[A-Za-z][A-Za-z0-9+.-]*`. |
| `.invalidAuthority(String)` | The authority was malformed, for example an IPv6 bracket, or its host has a character that RFC 3986 does not allow, such as a second `@`, a space or `\`. |
| `.invalidPort(String)` | Port was non-numeric or outside `0...65535`. |
| `.invalidPercentEncoding(String)` | `%XX` escape was incomplete, non-hex, or invalid UTF-8. |
| `.relativeWithoutBase(String)` | A relative URI reference was passed where an absolute URI is required. |

Call `err.message()` (or write `f"{err}"`) for a human-readable diagnostic.

---

## Parsing & Resolution

### Top-Level Parsing Functions

| Function | Signature | Description |
| :--- | :--- | :--- |
| `parse` | `pub func parse(_ raw: String) -> Result<Uri, UriError>` | Parses an absolute RFC 3986 URI (requiring a valid scheme). Also exposed as `Uri.parse(_:)`. |
| `parseReference` | `pub func parseReference(_ raw: String) -> Result<Uri, UriError>` | Parses a URI or relative URI reference (`scheme` is `""` for relative references). |

### Methods on `Uri`

| Method | Signature | Description |
| :--- | :--- | :--- |
| `Uri.parse` | `pub static func parse(_ raw: String) -> Result<Uri, UriError>` | Parses an absolute RFC 3986 URI. |
| `effectivePort` | `pub func effectivePort() -> Int?` | Explicit `port`, or the standard default port (`http`/`ws`: 80, `https`/`wss`: 443, `ftp`: 21, `postgres`/`postgresql`: 5432, `mysql`: 3306, `redis`: 6379). |
| `authority` | `pub func authority() -> String` | Formats `[userinfo@]host[:port]`, or `""` when absent. |
| `origin` | `pub func origin() -> String` | Normalized `"scheme://host"` or `"scheme://host:port"`, omitting the default port. |
| `isSameOrigin` | `pub func isSameOrigin(_ other: Uri) -> Bool` | `true` when scheme, lowercased host, and `effectivePort()` match. |
| `isHttp` | `pub func isHttp() -> Bool` | `true` for `http` and `https` URIs. |
| `withoutFragment` | `pub func withoutFragment() -> Uri` | Returns a copy with `fragment` set to `nil`. |
| `withoutQueryAndFragment` | `pub func withoutQueryAndFragment() -> Uri` | Returns a copy with both `query` and `fragment` set to `nil`. |
| `withPath` | `pub func withPath(_ path: String) -> Uri` | Replaces the entire encoded path, adding a leading slash for a nonempty path after an authority. |
| `withQuery` | `pub func withQuery(_ query: String?) -> Uri` | Returns a copy with `query` replaced. |
| `toString` | `pub func toString() -> String` | Serializes the URI back to RFC 3986 text. |
| `resolve` | `pub func resolve(_ reference: String) -> Result<Uri, UriError>` | Resolves `reference` against `self` per RFC 3986 §5.2 (normalizing dot-segments). |
| `resolveHttp` | `pub func resolveHttp(_ reference: String) -> Uri?` | Trims whitespace, skips empty and fragment-only links and removes the fragment. Returns `nil` unless the resolved URI uses HTTP or HTTPS and has a host. |
| `queryPairs` | `pub func queryPairs() -> [(String, String)]` | Parses `query` into percent-decoded `(key, value)` pairs (`+` decoded as space). |
| `queryParam` | `pub func queryParam(_ key: String) -> String?` | Returns the first decoded value for `key`, or `nil`. |

```finch
import uri

func main() {
    match uri.parse("HTTPS://Example.COM:443/docs/a/index.html?q=hello+world&lang=en#top") {
        case let .ok(base) => {
            assert(base.scheme == "https")
            assert(base.host == "example.com")
            assert(base.origin() == "https://example.com")
            assert(base.isHttp())
            assert(base.queryParam("q") == .some("hello world"))
            assert(base.queryPairs().count == 2)

            if let same = uri.parse("https://EXAMPLE.COM/other").ok() {
                assert(base.isSameOrigin(same))
            } else {
                assert(false)
            }

            if let next = base.resolve("../b/guide.html").ok() {
                assert(next.toString() == "https://example.com:443/docs/b/guide.html")
            } else {
                assert(false)
            }

            assert(base.resolveHttp("mailto:hi@example.com") == nil)
            assert(base.resolveHttp("  #section ") == nil)
            // Generic references can omit the host. A web link needs one.
            precondition(base.resolve("http:about").isOk)
            precondition(base.resolveHttp("http:about") == nil)
            if let link = base.resolveHttp("  ../page.html#intro ") {
                assert(link.path == "/docs/page.html")
                assert(link.fragment == nil)
            } else {
                assert(false)
            }
        }
        case .err(_) => assert(false)
    }

    assert(uri.parse("") == .err(.empty))
    assert(uri.parse("relative/path").isErr)
}
```

---

## Percent-Encoding & Query Encoding

| Function | Signature | Description |
| :--- | :--- | :--- |
| `percentEncode` | `pub func percentEncode(_ text: String) -> String` | Preserves RFC 3986 unreserved bytes (`A-Za-z0-9-._~`) and encodes all other UTF-8 bytes as uppercase `%XX`. |
| `percentDecode` | `pub func percentDecode(_ raw: String) -> Result<String, UriError>` | Decodes `%XX` escapes into UTF-8, returning `.err(.invalidPercentEncoding(_))` on malformed input. |
| `encodeQuery` | `pub func encodeQuery(_ pairs: [(String, String)]) -> String` | Encodes `(key, value)` pairs as `key=value&...` using `percentEncode`. |

### Putting a name in a path

`withPath` takes an already encoded path. When a name comes from your
program's data, encode that segment before joining it to the path.
Leave the slashes between segments in place. This keeps a slash in a name
from creating another directory, and keeps `?` and `#` inside the name.

```finch
import uri

func birdPage(_ base: uri.Uri, name: String) -> uri.Uri {
    base.withPath("/birds/" + uri.percentEncode(name))
}

func main() -> Result<Void, uri.UriError> {
    let base = uri.parse("https://example.com/?lang=en#photo")?
    let link = birdPage(base, name: "finch/siskin? #2")
    precondition(link.path == "/birds/finch%2Fsiskin%3F%20%232")
    let parsed = uri.parse(link.toString())?
    precondition(parsed.query == .some("lang=en") && parsed.fragment == .some("photo"))
    precondition(parsed == link)
    return .ok(())
}
```

---

## Slash-Separated Path Utilities

Use `withPath` to replace a URL's path and `resolve` to follow a link from
the current page. When the page lives in a subdirectory, the same text
can lead to two different destinations.

```finch
import uri

func main() -> Result<Void, uri.UriError> {
    let page = uri.parse("https://example.com/docs/v1/page")?
    let replacement = page.withPath("images/finch.png")
    let nearby = page.resolve("images/finch.png")?
    precondition(replacement.toString() == "https://example.com/images/finch.png")
    precondition(nearby.toString() == "https://example.com/docs/v1/images/finch.png")

    let dir = "/docs/index/"
    let link = uri.relativePath(from: page.path, to: dir)
    precondition(link == "../index/")
    precondition((page.resolve(link)?).path == dir)
    precondition(uri.normalizePath("../song") == "../song")
    precondition((page.resolve("tag:../song")?).toString() == "tag:song")
    precondition((page.resolve("tag:wing/../song")?).toString() == "tag:/song")
    return .ok(())
}
```

Keep `..` at the start of a relative path until you know its base.
A reference with its own scheme already supplies that context.
`resolve` applies the [RFC 3986 dot-segment rules](https://www.rfc-editor.org/rfc/rfc3986#section-5.2.4)
even to a path without a leading slash. In `wing/../song`, removing
`wing/..` leaves the slash before `song`. Query and fragment text
stay unchanged.

Adjacent slashes enclose an empty URI path segment.
`uri.normalizePath("/a//../b")` gives `"/a/b"` because `..`
removes the empty segment. `uri.normalizePath("/a///b")` preserves
all three slashes. `uri.normalizePath("a/..//b")` gives `".//b"`,
because a relative path stays relative. A trailing slash identifies a directory when
computing a relative link. For local file URLs, `toString()` writes
the empty authority explicitly, as in `file:///tmp/report`. Without an
authority, it writes `/.` before a path that starts with two slashes, as
in `tag:/.//a`, so that `a` is not read as the host.

| Function | Signature | Description |
| :--- | :--- | :--- |
| `normalizePath` | `pub func normalizePath(_ path: String) -> String` | Removes dot segments while preserving unresolved parent steps in relative paths. |
| `parentPath` | `pub func parentPath(_ path: String) -> String` | Returns the parent directory portion of `path` (`"/"` for top-level paths like `"/a"`, `""` if none). |
| `fileName` | `pub func fileName(_ path: String) -> String` | Returns the final path segment (excluding any trailing slash). |
| `fileExtension` | `pub func fileExtension(_ path: String) -> String?` | Returns the file extension (without `.`) of the final segment, or `nil`. |
| `relativePath` | `pub func relativePath(from fromFile: String, to toFile: String) -> String` | Computes a relative slash-separated path from `fromFile`'s directory to `toFile`. |

```finch
import uri

func main() {
    let encoded = uri.percentEncode("hello world/caf\u{E9}")
    assert(encoded == "hello%20world%2Fcaf%C3%A9")
    assert(uri.percentDecode(encoded) == .ok("hello world/caf\u{E9}"))
    assert(uri.percentDecode("%ZZ").isErr)
    assert(uri.encodeQuery([("a b", "1&2"), ("k", "v")]) == "a%20b=1%262&k=v")

    assert(uri.normalizePath("/a/b/../c/./d") == "/a/c/d")
    assert(uri.parentPath("/a/b/c.txt") == "/a/b")
    assert(uri.fileName("/a/b/c.txt") == "c.txt")
    assert(uri.fileExtension("/a/b/archive.tar.gz") == .some("gz"))
    assert(uri.relativePath(from: "/docs/a/index.html", to: "/docs/b/style.css") == "../b/style.css")
}
```
