# Modules, Packages, and Workspaces

Finch keeps project structure predictable: a directory defines a module, declarations are private by default, and `finch.toml` wires packages and multi-crate workspaces together.

## Directory as module and `pub` visibility

Every directory containing `.finch` files forms a **module**. Files in the same directory share one module namespace and can see each other's module-private declarations without extra imports.

A subdirectory is a module of its own, and so is a directory below it. Three
names are different:

- Finch does not enter a directory whose name starts with a dot, such as `.git`.
- Finch does not enter `target`, where `finch build` writes its output.
- `bin` directly in `src/` of a package holds [its other programs](#packages-binaries-and-libraries)
  and is no module of the library. A `bin` further down is a module.

Every other directory with `.finch` files is a module, `vendor` and
`node_modules` too. A file in `target` or in `.cache` belongs to no module, so
`import target` is the error `E0203`, "unknown module `target`". `finch`,
`finchc`, `finch fmt` and the editor take this rule from one place. Only
`finch` and the editor know the other programs of a package: `finchc` builds
one program, and for it `src/bin` is the module `bin`.

Declarations are **module-private by default**. Mark types, fields, functions, methods, traits, and type aliases with `pub` to export them to other modules or downstream packages.

Create a library to record measurements. Run the next two commands in
the directory where you want the project to live.

```sh
finch new --lib metrics
cd metrics
```

Replace `src/lib.finch` with the code below. Callers can read the
sample's name and value. Only this module can call `clampNonNegative`.

```finch
// src/lib.finch

pub struct Sample: Equatable, Debug {
    pub let name: String
    pub let value: Int
}

// Private helper visible only inside this module
func clampNonNegative(_ n: Int) -> Int {
    if n < 0 { return 0 }
    return n
}

pub func makeSample(name: String, value: Int) -> Sample {
    Sample(name: name, value: clampNonNegative(value))
}
```

### Importing modules

Add `src/main.finch` alongside the library. The executable is a client
of the public API, even though both files belong to the same package.
Use `import` to bring the library into scope. The same syntax works for
a standard library module, sibling submodule, local dependency or Rust
bridge.

```finch,ignore
// src/main.finch
import metrics

func main() {
    let sample = metrics.makeSample(name: "latency", value: -5)
    print(f"{sample.name} = {sample.value}")
}
```

Run `finch run` from `metrics/`. It prints `latency = 0`. The library
replaced the negative reading before returning the sample. You can
[test the same behavior](testing-formatting-and-editors.md#unit-tests-vs-integration-tests)
from a second client.

**Reject** `metrics.clampNonNegative(-5)` in `src/main.finch`. Finch
points to the private helper at the call site. Use `metrics.makeSample`
to apply the library's rule.

A method without `pub` is private in the same way, whether a client calls
it or takes it as a value. Its own module can do both.

```finch,ignore
// src/lib.finch
impl Sample {
    func doubled() -> Int { self.value * 2 }
    pub func twice() -> Int {
        let double = self.doubled
        return double()
    }
}
```

**Reject** `let double = sample.doubled` in `src/main.finch`. Finch reports
`E0234` at the name `doubled`, as it does for the call `sample.doubled()`.
The code for a private field, property or constant is `E0339`.

For a module used only in inline tests, write
[`@Test import`](testing-formatting-and-editors.md#test-only-imports). A file
whose name ends in `_tests.finch` is [for tests as a whole](testing-formatting-and-editors.md#test-files).
An import holds for all files of its module, whichever file declares it.
Consumers of the module declare their own imports.

Code calls a module by the last part of its name. After `import shop.pages`,
write `pages.title()`. That name can mean only one module in a folder. The
same rule covers a module of the standard library, as in `import shop.log` and
`import log`, and [imports for tests](testing-formatting-and-editors.md#test-only-imports).

**Reject** a second module with the same last name, in the same file or in
another file of the folder:

```text
error[E0283]: `shop.pages` and `admin.pages` are both imported as `pages`
 --> src/report.finch:1:1
  |
1 | import admin.pages
  | ^^^^^^^^^^^^^^^^^^ a second module named `pages`
  |
 ::: src/main.finch:1:1
  |
1 | import shop.pages
  | ----------------- `pages` already means `shop.pages`
  |
  = note: an import holds for every file in its folder
  = help: rename one of the two modules, or move the code that uses `admin.pages` to a folder of its own
```

Two folders can each import their own `pages`. If a dependency causes the
clash, let one folder use it and offer what the others need under a name of
your choice.

## Ownership across module boundaries

`finch build` writes a summary of each library package to
`target/<profile>/deps/<name>.meta`. A module’s summary records
[ownership requirements](isolation-and-sending.md) for public calls. It also records whether a method can save its receiver
or return an alias. If a library starts keeping a reference to an object,
a client that previously passed that object with `move` may need to change.
Version 4 also records which arguments a child borrows and
[which scope waits for that child](green-threads.md#which-scope-waits-for-a-child).
For example, a helper can return while a child still uses a counter.
The caller must wait for that scope to finish before moving the counter.
These facts are part of the module fingerprint, so a client is checked
again when one of them changes, even when the written signature stays the
same.

`finch` keeps a fingerprint of each package: its sources, its manifest and
the fingerprints of the packages it depends on. A package whose
fingerprint is unchanged is not compiled again. This is the only cache.
`finchc` checks every module on each run and stores no summaries.

## Packages: binaries and libraries

A Finch package has a `finch.toml` manifest at its root and source files under `src/`:

| Path | Role |
| --- | --- |
| `src/lib.finch` | Library root (makes the package importable by other packages and by its own binaries) |
| `src/main.finch` | Default executable entry point (`func main()`) |
| `src/bin/<name>.finch` | Additional named executable binaries in the same package |
| `tests/<name>.finch` | Integration test suites compiled against the package's public library API |

Scaffold a new library package with `--lib`:

```sh
finch new --lib core_stats
```

Or initialize a package inside an existing directory:

```sh
finch init --bin
```

The `version` in `[package]` has three numbers, as in `0.3.1`, and may end in a
part such as `-rc.1`. Anything else is an error.

A package can contain **both** `src/lib.finch` and `src/main.finch` (plus any number of `src/bin/*.finch` tools). Put reusable logic in `src/lib.finch` and keep `src/main.finch` thin.

## Local dependencies and dev-dependencies

In a package's `finch.toml`, declare local Finch library dependencies under `[dependencies]` and test-only dependencies under `[dev-dependencies]`:

```toml
[package]
name = "order_service"
version = "0.1.0"

[dependencies]
core_stats = { path = "../core_stats" }

[dev-dependencies]
test_fixtures = { path = "../test_fixtures" }
```

Packages listed under `[dev-dependencies]` are linked **only** during `finch test`, keeping production binaries lean.

A [test file](testing-formatting-and-editors.md#test-files) such as
`orders_tests.finch` imports it with `import test_fixtures`. An inline test
can use `@Test import test_fixtures` anywhere in the package's module. Put the declaration beside one of its uses so
[`finch lint`](testing-formatting-and-editors.md#checking-imports)
can identify both unused and misplaced imports. An integration suite in `tests/` has its own imports.
`finch check`, `finch build` and `finch run` skip development dependencies.
Testing a package never loads its dependencies’ private test suites.

A dependency is a folder (`path`), an entry of the workspace
(`workspace = true`) or a package from [a git repository](#packages-from-a-git-repository)
(`from`). Finch has no package registry yet and refuses a version such as
`wisp = "0.3"`. It uses each package as it is, so a dependency has no keys
`version` and `features`. For Rust crates, see [Rust interop](rust-interop.md).

## Packages from a git repository

`finch add` writes a dependency into `finch.toml` and downloads it:

```sh
finch add sparrow wren --git https://example.org/birds                # the newest release
finch add sparrow wren --git https://example.org/birds --tag v0.3.1   # or this one
finch add sparrow wren --git https://example.org/birds --branch main  # or a branch
```

The result names the repository once. Any number of packages come `from` it:

```toml
[dependencies]
sparrow = { from = "birds" }
wren = { from = "birds" }

[sources.birds]
git = "https://example.org/birds"
version = "0.3.1"
```

A **release** of a repository is a tag `v` plus a version, such as `v0.3.1`.
There are four ways to name what you want, and an entry has exactly one:

| In `[sources.birds]` | Means | Changes when |
| --- | --- | --- |
| `version = "0.3.1"` | The release with the tag `v0.3.1` | You run `finch update birds` |
| `tag = "nightly-12-01"` | That tag. For tags that are not releases | Never |
| `branch = "main"` | The commit that `finch.lock` holds for that branch | You run `finch update birds` |
| `rev = "4a97…6f77"` | That commit, with all 40 digits of its hash | Never |

`finch add` and `finch fetch` write the new file `finch.lock`. It holds the
commit that the line meant on that day, and a hash of the files. Commit
`finch.toml` and `finch.lock`. These commands do the rest:

```sh
finch build            # downloads only what finch.lock names, and never writes it
finch build --offline  # downloads nothing
finch update           # for every repository: the newest release with the same first number,
                       # or the newest commit of the branch
finch update birds     # for one
finch update birds --tag v1.0.0   # exactly this: --tag, --branch or --rev
finch update birds --breaking     # also a release with another first number
finch update --check   # only says what would change
finch fetch            # after editing finch.toml by hand: downloads and writes finch.lock
```

A colleague or a CI job runs `finch build`. A build uses the same files
everywhere or stops with an error. Nothing changes because somebody published
a release or pushed to a branch. Only `finch update` moves an entry.

- A version has three numbers, as in `0.3.1`, and may end in a part such as
  `-rc.1`. `finch update` never chooses a release with such a part, and never
  one with another first number. Name those with `--tag`.
- **A release never changes.** If the tag of a release or a `tag` names another
  commit than `finch.lock` says, `finch fetch` and `finch update` stop:

  ```text
  error: the tag v0.3.1 of `birds` was 4a972b9bc5f3 and is now 90d5b11e02aa
    = help: somebody moved it. Ask the authors which one is right, and do not delete finch.lock to get past this
  ```

- A release has the version of its tag. If the `finch.toml` in the root of
  the repository says another one, Finch refuses the release. Name the commit
  with `rev` to use it all the same.
- `finch add` without a choice takes the newest release. A repository without
  one gives `rev`, with the newest commit of its main branch. A commit that you
  name with `--rev` must belong to a branch or tag of that repository.
- `git` is an `https`, `ssh` or `file` address without a password. Finch runs
  the `git` on your machine, which signs in as it always does. A repository
  on a shared disk works too, as `file:///srv/git/birds`.
- The key of a dependency is the `name` in the `[package]` section of the
  library. Finch finds it in the root of the repository or among the `members`
  of the workspace there.
- In a workspace, `[sources]` belongs to the `finch.toml` at the root.
- `check`, `build`, `run`, `test`, `lint` and `tree` download what is missing and accept
  `--offline`. `metadata` and the editor never download. Run `finch fetch` if
  the editor does not find a package.

**Your project names every repository**, also those that only its libraries
use. A program therefore has one commit of each, and nothing comes from an
address that your `finch.toml` does not show. `finch add` writes these
entries too, with what the library was written with. If you edit the file by
hand and one is missing, the error has the lines to add:

```text
error: `sparrow` (…/crates/sparrow) uses `html` from https://example.org/html, which this project does not name
  = help: add what it was written with to finch.toml:
          [sources.html]
          git = "https://example.org/html"
          rev = "7c1f0e4b9a52d8836e0d4f7715c2ab90e36d1f48"
```

What your project names is what is built. A `version` in a library says the
least that it needs. A newer release with the same first number fits. If
yours is older, `finch add` and `finch update` raise it and say so:

```text
     Updated wren from 1.0.0 to 1.1.0
     Updated feathers from 0.1.0 to 0.2.0, which wren needs
```

Finch takes the highest release that somebody names, and never a newer one by
itself. `finch fetch` and `finch build` write no `finch.toml`. If you edit it
by hand and a release is too old, they stop with the line to write:

```text
error: `wren` needs feathers 0.2.0 or later, and this project names 0.1.0
  = help: write `version = "0.2.0"` in [sources.feathers], or run `finch update feathers`
```

A release with another first number may break its users, and a program has
one copy of each package. So this stops the build until the libraries agree:

```text
error: these packages need releases of feathers that may break each other, and a program has one copy of it
  = note: `wren` needs feathers 0.2.0
  = note: `sparrow` needs feathers 0.1.0
  = note: this project names feathers 1.0.0
```

Before `1.0.0` a release promises nothing about the ones before it, so every
`0.x` release counts as fitting an older one. The compiler finds a real break.

If your project names a repository by `branch`, `tag` or `rev`, that is used,
and Finch cannot check it against a version. `finch fetch` and `finch build -v`
then say what each library was written with.

The `finch.lock` of a library does not decide what you build. It is a witness:
if it holds another commit for a release than your project gets, somebody
moved the tag before you came, and the build stops.

Downloading and checking a package runs none of its code. A path in it cannot
lead out of its repository. Finch does not copy symbolic links, submodules
or files of Git LFS, and warns if a package that you use has any. It refuses names that
differ only in case, because they are one file on most Macs.

### Rust code in a package

[Rust code](rust-interop.md) can do anything on your machine while Cargo
builds it, because a crate can have a build script. So a package from a repository may have a
`[rust]` section only if your project allows it by name:

```toml
[sources.birds]
git = "https://example.org/birds"
version = "0.3.1"
rust = ["wren"]
```

This also holds if another library brought the package in, and for `finch check` and the editor.

`finch fetch` then writes a second file, `finch-rust.lock`, with the exact
version and hash of each Rust crate, for your own `[rust]` sections too. Commit
it. Builds use only what it lists. If a changed dependency needs something
else, the build stops and asks for `finch fetch`, which adds what is missing
and keeps the other versions where they still fit. To get newer versions of all crates,
delete the file and fetch again.

A project whose Rust code is all its own can do without the file. Cargo
then chooses the versions on each machine.

### Changing a library and a program together

Put a file `finch.local.toml` beside the `finch.toml` that has the `[sources]`:

```toml
[sources.birds]
path = "../birds"
```

Your builds and the editor then use that folder as it is, and each build says
so. `finch.toml` and `finch.lock` do not change. Do not commit this file. `finch new` adds it
to `.gitignore`.

### Where the copies are

The copies are in `~/.finch/sources`, one folder for each hash, and all
projects share them. You can delete that folder. The next build downloads what
it needs.

### A fork in place of a repository

A library names the repository that it needs. To build with another copy of
it, such as a fork with a fix that is not published yet, the project says
which repository its own stands for:

```toml
[sources.feathers]
git = "https://example.org/me/feathers"
branch = "fix-moult"
replaces = "https://example.org/birds/feathers"
```

Every library that names `https://example.org/birds/feathers` now gets the
fork. `finch fetch` notes which packages were written for another release.
Only the project that is built can say this: `replaces` in a library has no
effect, and `finch publish` refuses it.

A project has one entry for a repository. If `[sources.feathers]` names the
original already, change its `git` to the fork and add `replaces` there.

### An archive in place of a repository

A source can also be a `.tar.gz` archive at an `https` or `file` address,
for a host that offers no git, or for a release that is given out as a file:

```sh
finch add feathers --url https://example.org/feathers-0.3.1.tar.gz
```

```toml
[sources.feathers]
url = "https://example.org/feathers-0.3.1.tar.gz"
```

An archive is exact, like a commit: it has no releases to choose from, and
`finch update` leaves it alone. `finch.lock` holds the hash of its files, so
other bytes at the same address stop the build. The files are those in the
archive, without its one top folder if it has one. The hash is the one that
a commit with the same files has, and packing the archive again changes
nothing.

Finch downloads with the installed `curl`, which knows the proxy and the
certificates of the machine, and takes a credential from `~/.netrc`. It
follows a redirect only to `https`. Finch unpacks the archive itself and
checks every name first: a path that leads out, a path from the root of the
disk and two names that differ only in capital letters are refused. Links
are not made. An archive that unpacks to more than 500 MiB is refused.
The `tar` of macOS adds a file `._name` beside a file that has attributes.
Finch knows these by their first bytes and leaves them out, with a note.

Libraries usually name the git repository. A project that wants the archive
says which repository it stands for, and Finch checks the version in the
archive's `finch.toml` against what the libraries need:

```toml
[sources.feathers]
url = "https://example.org/feathers-0.3.1.tar.gz"
replaces = "https://example.org/birds/feathers"
```

### A copy in the project

`finch vendor` copies every repository in `finch.lock` into the project:

```text
$ finch vendor
    Vendored feathers in vendor/7f0c…e1 (14 files)
        Next commit `vendor`. A build reads these copies before `~/.finch/sources`, and checks them against finch.lock
```

A machine with the project then needs no network and no store. Each build
hashes the copies and compares them with `finch.lock`, so a changed, added or
missing file stops it:

```text
error: `vendor/7f0c…e1` does not have the files that finch.lock names for `feathers`
  = help: `finch vendor` writes the copy again. To change a library, use a fork or a folder in finch.local.toml
```

Run `finch vendor` again after `finch update`. It writes the new copies and
removes those that the lock names no more. Other files in `vendor` stay.
A file `<hash>.left-out` beside a copy records the symbolic links and
submodules of its repository, which the hash covers and no copy has.

## Publishing a library

A release is a tag of the repository, so there is nothing to upload and no
account. Write the version once, in the `finch.toml` at the root:

```toml
[package]
name = "feathers"
version = "0.2.0"
```

A workspace writes it as `version` in `[workspace]`. Commit, and then:

```sh
finch publish --check    # only the checks
finch publish            # the checks, then the tag v0.2.0 in this repository
git push origin v0.2.0   # or: finch publish --push
```

`finch publish` checks the commit the way a user will get it:

- The work tree has no changes, so the commit has everything.
- The version is higher than every release that the commit comes after, and
  its tag exists neither here nor at `origin`.
- No entry of `[sources]` names a `branch`. A branch is for the time before a
  release, when you change a library and what it needs together. The
  `finch.lock` of a library does not count for its users, so each of them
  would get another commit. The message has the line to write instead.
- `finch.lock` has an entry for everything that `finch.toml` names.
- The files of the commit are written into an empty folder, as `finch fetch`
  does it for a user: without what git ignores, without `finch.local.toml`,
  and without symbolic links, submodules and files of Git LFS. One of these
  among the sources, tests, `[files]` folders or Rust part of a package is an
  error. Elsewhere, such as a linked `AGENTS.md`, it is only said.
  `finch build`, `finch test` and `finch lint` run there with `--offline`.

```text
error: `finch build` fails for the files of the commit, as a user gets them
  = note: they were checked in an empty folder, without the files that git ignores and without finch.local.toml
```

Then it compares the public declarations with those of the release before,
and prints what was removed, changed and added:

```text
    Compared 1.0.1 with 1.0.0
     removed feathers.eggs()  func eggs() -> [Int]
     changed feathers.down(warm:)  func down(warm: Bool) -> String
         was func down(warm: Bool) -> Int
       added feathers.down(warm:) thick:  thick: Int = ...
warning: 1.0.1 removes `func eggs() -> [Int]`, which 1.0.0 had, and one more declaration is removed or changed
  = help: a release that can break its users is 2.0.0. Write that in finch.toml, or keep the declarations
  = note: the next release of Finch refuses to publish this
```

From 1.0 on, the version has to fit: a declaration that is gone or changed
needs a new first number, and a new declaration needs a new second number.
Before 1.0 a version promises nothing, so the list is all you get.

| This cannot break a user, and adds a line | This can, and removes or changes a line |
| --- | --- |
| A new function, type, constant or `impl` | Removing or renaming one, or one of its labels |
| A new parameter or field with a default | A new parameter or field without one |
| A new trait method with a body | A new trait method without one |
| A type that tasks can now share | A new case of an enum, since a `match` names them all |

The comparison sees declarations and not behaviour. A function that keeps
its type and returns something else is not in the list.

**A release is never changed.** Whoever has it in a `finch.lock` gets an
error if its tag moves. To take a release back, publish the next one and name
the bad one in its root `finch.toml`:

```toml
[release]
withdrawn = ["0.2.0"]   # it lost data when a file was empty
```

`finch add` and `finch update` then do not choose it again. A project that
uses it keeps building, and `finch update` tells its owner.

## Files in the program

A program can carry its styles, pictures, templates or SQL files, so that you copy one file to a
server and nothing else. Name the folder in `finch.toml`:

```toml
[files]
pages = "public"
```

This makes a module `birds.pages` in the package `birds`. It has one function, `root()`, which
returns an [`fs.Root`](stdlib/fs-and-process.md#writing-below-a-directory) for the files:

```finch,ignore
import birds.pages
import fs
import process

pub func files() -> Result<fs.Root, fs.FsError> {
    if let folder = process.envVar("APP_FILES") { return fs.openRoot(folder) }
    return .ok(pages.root())
}
```

`readBytes`, `readString`, `readChunks`, `readDir`, `metadata`, `fs.walkIn` and `fs.globIn` work as
they do for a folder on disk, from any number of tasks. The time of every file is 0.
Whatever would change a file answers `.unsupported`, and so does `openFile`, because
there is no file to open. Use [`io.MemoryFile`](stdlib/io.md#iorandomaccess) with the bytes of one instead. The system reads a file from the disk only when the program does, so a large one
that nobody asks for takes no memory.

The function above takes the files from the disk if `APP_FILES` names a folder. Start the program with
`APP_FILES=public` while you work on the pages, and a changed style is there without a build. Without
`APP_FILES` it uses what it carries, wherever it runs.

**Everybody who has the program can read these files.** The build cannot know what is secret, so it
lists each file that was not in the last program, and what it left out:

```text
     Packing birds.pages from public: 3 files, 1.0 MB
             new: config.json
             left out: .DS_Store
```

- Every regular file below the folder goes in. Names that begin with a dot do not, such as `.env`.
- The folder lies in the package and has at least one file. A link in it is an error.
- Empty folders, times and owners are not kept. The same files give the same program.
- A changed file only links the program again. Your code is not compiled.
- A library can have `[files]` too. They are in a program only if it uses them.
- A folder `src/pages` would be the same module, so it is an error to have both.
- `finch test` packs the files as well, so a test can ask for those that a page needs. A file that
  `finchc` builds alone has no `finch.toml` and so no `[files]`.

## Multi-package workspaces

When an application grows into multiple shared libraries and executables, group them in a **workspace** so they share one `target/` directory, build cache, and consistent dependency versions.

Create a root `finch.toml` with `[workspace]` and `[workspace.dependencies]`:

```toml
[workspace]
members = [
    "crates/finch_metrics",
    "crates/finch_wire",
    "apps/pulse_hub",
]

[workspace.dependencies]
finch_metrics = { path = "crates/finch_metrics" }
finch_wire = { path = "crates/finch_wire" }
```

Member packages opt into shared workspace dependencies with `{ workspace = true }`:

```toml
# apps/pulse_hub/finch.toml
[package]
name = "pulse_hub"
version = "0.1.0"

[dependencies]
finch_metrics = { workspace = true }
finch_wire = { workspace = true }
```

`workspace = true` always refers to the workspace that lists the package as a
member. A package from another workspace, used through `path`, therefore keeps
its own shared dependencies.

A workspace can have one version for all its packages. A member then leaves
its own `version` out:

```toml
[workspace]
members = ["crates/finch_metrics", "crates/finch_wire"]
version = "0.4.0"
```

A member that names a version must name the same one. A repository that
others use as a [release](#packages-from-a-git-repository) has one version,
because a project uses one commit of it.

Here `pulse_hub` depends on both `finch_metrics` and `finch_wire`, and `finch_wire` also depends on `finch_metrics`. Finch resolves the diamond dependency graph cleanly, compiles each shared library once into `target/debug/deps/`, and links the final executable.

### Everyday workspace commands

Run commands from the workspace root or any member directory (`finch` walks up parent directories to find the workspace automatically):

```sh
# Inspect the resolved dependency tree (diamond shared packages marked with `(*)`)
finch tree

# Type-check every package in the workspace
finch check --workspace

# Build all binaries in the workspace
finch build --workspace --bins

# Run a specific binary in a specific workspace member
finch run -p pulse_hub --bin pulse_hub

# Run unit and integration tests across the entire workspace
finch test --workspace

# Format all packages in the workspace
finch fmt --workspace
```

Use `-p <package>` to focus `check`, `build`, `run`, `test`, `fmt`, or `tree` on one member, and pass `-v` (`--verbose`) to `finch build` or `finch test` to see which packages and [test programs](testing-formatting-and-editors.md#running-and-filtering-tests) are rebuilt versus `Fresh`.

Several commands can work in one `target/` at the same time. A program that two of them need is
built once, while the second one waits and then uses it.

### Discovering projects from an editor

Run `finch metadata --format json` in a project or pass
`--manifest-path path/to/finch.toml`. Finch reads manifests and discovers
targets without compiling, running build scripts or writing build output.

The version 1 JSON object reports the absolute `workspace_root` and
`target_directory`, the selected `current_package` (null at a virtual root),
and the `workspace_members` by name. The `packages` array includes local
dependencies as well. Each package lists its manifest, source root, Finch
dependencies, Rust imports and targets. A target has a `kind` (`bin`, `lib`
or `test`), `name` and absolute `src_path`. Only binaries have a non-null
`executable` path. It is the expected path after a successful build.

For example, run these commands from `examples/workspace_demo`.

```sh
finch metadata --format json
finch build -p pulse_hub --bin pulse_probe
```

The `pulse_probe` target belongs to `pulse_hub` and points to
`target/debug/pulse_probe` under the workspace root. Pass `--release` to
both commands for the release executable.

You now have everything needed to structure multi-crate Finch projects. Move on to Part IV to harness Finch's concurrency model in [Green Threads, `par let`, and Scoped Tasks](green-threads.md).
