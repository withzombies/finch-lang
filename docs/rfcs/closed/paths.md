# RFC — Taking paths apart and putting them back together

**Status** — Implemented in [`path`](../../../stdlib/path/path.finch). The
[guide](../../../guide/src/stdlib/path.md) describes the shipped API. The
comparison below records the original problem at `1a4f209`.

## The short version

Use `path` for names, [`fs` for files and directories](files-and-directories.md)
and [`process` for the working directory](processes.md). Keep passing
ordinary strings between them. A program can plan ten thousand output
names without opening a directory or asking the OS a single question.

Build a path, crack it into named fields, change the filename
and get the individual directory components.

```finch
import path

func main() {
    let file = path.join("archive", "v1.2", "assets", "app.min.js")
    let p = path.parse(file)
    print(p.dir)      // archive/v1.2/assets
    print(p.name)     // app.min.js
    print(p.stem)     // app.min
    print(p.ext)      // .js

    let backup = path.join(p.dir, f"{p.stem}.old{p.ext}")
    print(backup)     // archive/v1.2/assets/app.min.old.js

    let parts = path.split(file)
    precondition(parts == ["archive", "v1.2", "assets", "app.min.js"])
    precondition(path.join(parts: parts) == file)
}
```

`parse` answers “what is the extension?” and `split` answers “which
directories do I pass through?” Neither needs the file to exist.
There is no mandatory `Path` conversion, operator or new keyword.

## What went wrong in the archiver

Two URLs can differ only in the query string. The web archiver
[turns the URL into a local filename](../../../examples/web_archiver/src/url_rewrite.finch)
and [inserts a short hash of the query](../../../examples/web_archiver/src/url_rewrite.finch)
to keep the files apart. Its search for the **first dot in the entire
path** can rename a directory. Here are actual results of running that
helper with `v=2`, alongside the proposed filenames.

| Local name | Today | Proposed |
| --- | --- | --- |
| `v1.2/assets/app.min.js` | `v1_q_269fc203.2/assets/app.min.js` | `v1.2/assets/app.min_q_269fc203.js` |
| `docs/archive.tar.gz` | `docs/archive_q_269fc203.tar.gz` | `docs/archive.tar_q_269fc203.gz` |
| `icons/.env` | `icons/_q_269fc203.env` | `icons/.env_q_269fc203` |
| `assets/logo.svg` | `assets/logo_q_269fc203.svg` | `assets/logo_q_269fc203.svg` |

Use the same hash. Only the last component changes.

```finch
import hash
import path

func appendQueryHash(_ rel: String, query: String?) -> String {
    guard let q = query else { return rel }
    if q.isEmpty { return rel }

    let tag = hash.sha256Hex(q.utf8.toArray()).prefix(8)
    let p = path.parse(rel)
    return path.join(p.dir, f"{p.stem}_q_{tag}{p.ext}")
}

func main() {
    print(appendQueryHash("v1.2/assets/app.min.js", query: .some("v=2")))
}
```

This helper takes a local file name after the archiver has chosen
`index.html` for a directory. Keep URL parsing, percent escaping and
[links relative to a source **file**](../../../stdlib/uri/uri.finch) in `uri`.
Regenerate local links alongside renamed files when rebuilding an archive.
Hash collisions and decisions about which URLs share a file belong to
the archiver.

## What already works

*Today.* [`io` has seven path helpers](../../../guide/src/stdlib/io.md#posix-path-helpers).
Here is the complete equivalent of joining a list and reading four fields.

```finch
import io

func join(parts: [String]) -> String {
    var result = ""
    for part in parts {
        result = io.joinPath(result, part)
    }
    return result
}

func main() {
    let file = join(parts: ["archive", "2026", "05", "app.min.js"])
    print(file)
    print(io.parentDir(file).unwrapOr(""))
    print(io.fileName(file).unwrapOr(""))
    print(io.fileStem(file).unwrapOr(""))
    print(io.fileExtension(file).unwrapOr(""))
}
```

It prints `archive/2026/05/app.min.js`, `archive/2026/05`,
`app.min.js`, `app.min` and `js` on separate lines. The new `ext`
includes the dot, so adding it back works even for a name with no
extension. Keep [`io.fileExtension`](../../../stdlib/io/path_and_addr.finch)
returning `"js"` or `nil` for existing callers.

## What other languages taught us

I ran these four pairs through the native path libraries on macOS.
The sample uses forward slashes. Each column shows the result of one
join, with no separate cleanup step.

| Library | `"/out", "/img/a.png"` | `"a", "../b"` | `"a", ""` | `"a", "b/"` |
| --- | --- | --- | --- | --- |
| [Finch `io.joinPath`](../../../stdlib/io/path_and_addr.finch) | `/img/a.png` | `a/../b` | `a` | `a/b/` |
| [Python `os.path.join`](https://docs.python.org/3/library/os.path.html#os.path.join) | `/img/a.png` | `a/../b` | `a/` | `a/b/` |
| [Rust `Path::join`](https://doc.rust-lang.org/std/path/struct.Path.html#method.join) | `/img/a.png` | `a/../b` | `a/` | `a/b/` |
| [Go `filepath.Join`](https://pkg.go.dev/path/filepath#Join) | `/out/img/a.png` | `b` | `a` | `a/b` |
| [Node `path.join`](https://nodejs.org/api/path.html#pathjoinpaths) | `/out/img/a.png` | `b` | `a` | `a/b/` |
| [Elixir `Path.join`](https://hexdocs.pm/elixir/Path.html#join/2) | `/out/img/a.png` | `a/../b` | `a` | `a/b` |
| [Zig `std.fs.path.join`](https://ziglang.org/documentation/master/std/#std.fs.path) | `/out/img/a.png` | `a/../b` | `a` | `a/b/` |

Keep Finch’s row. A user who supplies an absolute output filename has
already specified where it goes. A user who passes `..` may be
traversing a symlink. Cleaning that up during a join can change which
file the OS opens. [Rust explains this with a link example](https://doc.rust-lang.org/std/path/struct.Path.html#method.components).

Three more ideas fit Finch well. [Node’s `parse`](https://nodejs.org/api/path.html#pathparsepath)
gives the pieces names. [Python’s `splitext`](https://docs.python.org/3/library/os.path.html#os.path.splitext)
makes the original filename recoverable by concatenation.
[Dart’s `split`](https://pub.dev/documentation/path/latest/path/split.html)
and [`joinAll`](https://pub.dev/documentation/path/latest/path/joinAll.html)
make it easy to transform an arbitrary number of components. Finch
can distinguish the list call with the `parts:` label.

## Module rules

| Public call | Result | Rule |
| --- | --- | --- |
| `path.parse(_ value: String)` | `path.Parts` | Read the last component and its parent in one pass. |
| `path.split(_ value: String)` | `[String]` | One element per component, with `"/"` first for an absolute path. |
| `path.join(_ parts: String...)` | `String` | Join literal arguments in order. |
| `path.join(parts: [String])` | `String` | The same operation on a list, including an empty list. |
| `path.isAbsolute(_ value: String)` | `Bool` | True if the first byte is `/`. |
| `path.normalize(_ value: String)` | `String` | Simplify the spelling using only the input. |
| `path.relative(from: String, to: String)` | `String?` | Express the destination relative to a **directory**. |

### Cracking a name

`Parts` is a value with five read-only strings and one flag. Only
`path` constructs it. `root` is `"/"` or `""`. `dir` contains the
root when present. Ignore trailing slashes to find `name` and remember
whether the original ended in a slash. A trailing slash expresses
a requirement at open time. It cannot tell us whether a directory exists.

| Input | `root` | `dir` | `name` | `stem` | `ext` | `hasTrailingSlash` |
| --- | --- | --- | --- | --- | --- | --- |
| `""` | `""` | `""` | `""` | `""` | `""` | false |
| `/` | `/` | `/` | `""` | `""` | `""` | true |
| `/a/b/` | `/` | `/a` | `b` | `b` | `""` | true |
| `a//b.tar.gz` | `""` | `a` | `b.tar.gz` | `b.tar` | `.gz` | false |
| `/readme` | `/` | `/` | `readme` | `readme` | `""` | false |
| `.env` | `""` | `""` | `.env` | `.env` | `""` | false |
| `.config.toml` | `""` | `""` | `.config.toml` | `.config` | `.toml` | false |
| `a.` | `""` | `""` | `a.` | `a` | `.` | false |
| `../..` | `""` | `..` | `..` | `..` | `""` | false |

Collapse repeated separators when reporting `dir`. Preserve `.` and `..`.
Split at the final dot in `name` only if some non-dot precedes it.
Thus `...env` has no extension and **`stem + ext == name` always**.
Code that recognizes `.tar.gz` as a unit can test `p.name.hasSuffix(".tar.gz")`.

### Joining and splitting

Read arguments left to right. Skip empty strings. An absolute part
replaces the accumulated prefix. Between two relative pieces insert
`/` if needed. Keep existing separators inside each argument and
at its end. Zero parts produce `""`. Splitting deliberately loses
redundant separators and the trailing slash. Keep the original string
if those are important.

These are edge cases worth testing together.

```finch
import path

func main() {
    precondition(path.join("out", "/img", "a.png") == "/img/a.png")
    precondition(path.join("a", "", "../b/") == "a/../b/")
    precondition(path.join(parts: []) == "")
    precondition(path.split("") == [])
    precondition(path.split("/") == ["/"])
    let parts = path.split("/a//./b/../")
    precondition(parts == ["/", "a", ".", "b", ".."])
    precondition(path.join(parts: parts) == "/a/./b/..")
    precondition(path.normalize("/a/./b/..") == "/a")
}
```

### Relative to what?

Reuse the [lexical rules in `io.normalizePath`](../../../stdlib/io/path_and_addr.finch).
Remove empty components and `.`, cancel a normal component against a
following `..` and keep excess `..` only for relative paths. An empty
relative result becomes `"."`. An empty absolute result becomes `"/"`.

Normalize both inputs to `relative`. Remove their common components,
emit one `..` per remaining base component, then append the remaining
destination components. Return `"."` for equal locations. Return `nil`
if the roots differ or the base has an unmatched leading `..`. In
that case we would need the actual name of a directory above the
working directory. This follows the idea behind [Go’s `Rel`](https://pkg.go.dev/path/filepath#Rel).

| From directory | To | Result |
| --- | --- | --- |
| `/site/docs` | `/site/img/a.png` | `../img/a.png` |
| `a/b` | `a/b` | `.` |
| `a` | `../b` | `../../b` |
| `../a` | `b` | `nil` |
| `/a` | `b` | `nil` |

For example, suppose `/site/latest` points to `/releases/v2`.
Normalizing `/site/latest/../logo` gives `/site/logo`. Opening the
original path follows the link and looks for `/releases/logo`.
Use `fs.canonicalize` for the OS view of an existing path. Avoid
normalizing names as an implicit step in file operations.

### Where a name stops being enough

**Reject at compile time** `path.join(["a", "b"])`. A positional
argument must be a string. Suggest `path.join(parts: ["a", "b"])`.

**Reject at the filesystem boundary** a name containing a NUL byte.
All three Finch targets use `/`. Backslash, `~`, `$HOME` and `*` are
literal text. Preserve exact UTF-8 spelling and case. An OS directory
entry that cannot be represented as a Finch string needs a
[filesystem error](files-and-directories.md), never a replacement
character that might identify another file.

The archiver’s [private join](../../../examples/web_archiver/src/crawler.finch)
strips a leading slash. Replacing it blindly with `path.join` would let
`"/img/a.png"` discard the output directory. Let [`fs.Root`](files-and-directories.md#writing-under-one-directory)
receive the original relative name at the write. Reject absolute
paths, `..` and symlink traversal there. Checking a string prefix
cannot enforce that rule.

## Implementation and acceptance

See the [path checks](../../kani-regressions.md#paths) for the extension rule
and the separate compiler regression for variadic arguments.

1. Add `stdlib/path` and its module registration. Scan `/` and `.` as
   ASCII bytes. Each cut is a valid UTF-8 boundary. Build the joined
   result once, starting at the last absolute argument. Avoid copying
   the entire prefix at every iteration. Share internal logic with
   `io` where the contracts agree. Keep the old optional results and
   extension spelling intact.
2. Ship the list form independently. The [parser accepts variadic parameters](../../../crates/finch-syntax/src/parser/decl.rs)
   and the [checker has a variadic test](../../../crates/finch-sema/tests/edge_cases_and_plan_suite.rs).
   In a native probe, `func join(_ parts: String...)` passed checking.
   The caller passed four strings where the callee expected one array.
   Cranelift rejected the call in both debug and release. Pack the
   arguments once in source order before lowering the call. Test zero,
   one and many arguments and array ownership through return. Avoid
   adding a compiler special case for `path`.
3. Test every row above, repeated leading slashes, two spellings of
   accented text and a slash adjacent to a combining mark. Check
   `normalize(normalize(p)) == normalize(p)`. For every successful
   relative result `r`, require `normalize(join(base, r)) == normalize(target)`.
4. Add archiver tests for a dotted parent, dotfiles, multiple suffixes,
   an empty query and a renamed target referenced from another page.
   Verify extraction under a restricted root separately. Document the
   module next to [I/O](../../../guide/src/stdlib/io.md) when it ships.
