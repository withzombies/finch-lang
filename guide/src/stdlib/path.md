# Working with paths (`import path`)

[API reference](../api/index.md) · [`path`](../api/path.md)

A path is a `String`. Use `path` to inspect or change its spelling. These
functions never open a file or read the working directory. Use
[`fs`](fs-and-process.md) when you need to know what exists and
[`uri`](uri.md) to resolve a link against a URL.

## Change a filename without changing the directory

The [website archiver](../projects/website-archiver.md) needs distinct
filenames for two versions of the same script. The dot in `v1.2` belongs
to a directory. The first dot in `app.min.js` belongs to the stem.

```finch
import path

func tagged(_ file: String, tag: String) -> String {
    let p = path.parse(file)
    return path.join(p.dir, "\(p.stem)_\(tag)\(p.ext)")
}

func main() {
    let file = path.join("archive", "v1.2", "assets", "app.min.js")
    let name = tagged(file, tag: "v2")
    precondition(name == "archive/v1.2/assets/app.min_v2.js")
    precondition(tagged("icons/.env", tag: "dev") == "icons/.env_dev")
    print(name)
}
```

`path.parse(_:)` returns a read-only `path.Parts`. Its `root` is `"/"` for
an absolute name and `""` otherwise. The `dir` field includes that root.
Repeated separators collapse in the parent. A final slash sets
`hasTrailingSlash` even when the entry does not exist.

| Input | `dir` | `name` | `stem` | `ext` | `hasTrailingSlash` |
| --- | --- | --- | --- | --- | --- |
| `""` | `""` | `""` | `""` | `""` | `false` |
| `"/"` | `"/"` | `""` | `""` | `""` | `true` |
| `"/a//b/"` | `"/a"` | `"b"` | `"b"` | `""` | `true` |
| `"archive.tar.gz"` | `""` | `"archive.tar.gz"` | `"archive.tar"` | `".gz"` | `false` |
| `".env"` | `""` | `".env"` | `".env"` | `""` | `false` |
| `".config.toml"` | `""` | `".config.toml"` | `".config"` | `".toml"` | `false` |
| `"a."` | `""` | `"a."` | `"a"` | `"."` | `false` |
| `"../.."` | `".."` | `".."` | `".."` | `""` | `false` |

The final dot starts an extension only if some earlier byte of the name
is not a dot. This keeps `...env` intact and guarantees `stem + ext == name`.
[`io.fileExtension`](io.md#posix-path-helpers) still returns an optional
extension without the leading dot.

## Join, split and normalize

`path.join` accepts individual strings or a list with the `parts:` label.
It skips empty arguments. **An absolute argument replaces everything
before it.** Inside a component the function preserves repeated slashes,
literal `.` and `..` segments, and any trailing slash.

```finch
import path

func main() {
    let parts = path.split("/a//./b/../")
    precondition(parts == ["/", "a", ".", "b", ".."])
    precondition(path.join(parts: parts) == "/a/./b/..")
    precondition(path.join() == "")
    precondition(path.join("site", "", "js", "app.js") == "site/js/app.js")
    precondition(path.join("site", "/other", "a") == "/other/a")
    precondition(path.isAbsolute("/other/a"))
    precondition(path.normalize("/a//./b/../") == "/a")
    precondition(path.normalize("../src/../file") == "../file")
}
```

**Reject** a list in the positional form. Each positional argument must
be a `String`. Use `path.join(parts: ["a", "b"])` for an array.

```finch,compile_fail
import path

func main() {
    print(path.join(["a", "b"]))
}
```

`path.split` drops empty segments, retains a leading root, and yields
`[]` on empty input. `path.normalize` also drops `.` and cancels ordinary
components against a following `..`. A relative path can keep unmatched
`..` segments. An absolute path stops at `/`. An empty relative result is
`"."`. Finch treats backslashes, `~`, `$HOME` and `*` as ordinary text.
All three platforms use the slash byte. Case and UTF-8 spelling are preserved.

## Find a route from one directory to another

`path.relative(from:to:)` takes a **directory** as its first argument. If
you have a filename, pass `path.parse(file).dir`. The function normalizes
both arguments, removes their common prefix and emits one `..` for each
remaining base directory.

```finch
import path

func main() {
    let page = "/site/docs/index.html"
    let image = "/site/img/a.png"
    let dir = path.parse(page).dir
    let link = path.relative(from: dir, to: image)
    precondition(link == .some("../img/a.png"))
    precondition(path.relative(from: "a/b", to: "a/b") == .some("."))
    precondition(path.relative(from: "/site", to: "img").isNone)
    precondition(path.relative(from: "../a", to: "b").isNone)
}
```

An absolute and a relative path have different roots. An unmatched `..`
in the base would require knowing the current directory’s actual name.
In either case the answer is `nil`.

## When a string is insufficient

If `/site/latest` is a symbolic link to `/releases/v2`, normalizing
`/site/latest/../logo` gives `/site/logo`. Opening the original spelling
may reach `/releases/logo`. Keep the original path for file operations.
A string prefix check cannot confine writes to a directory.
