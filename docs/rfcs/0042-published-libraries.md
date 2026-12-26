# RFC 0042: Libraries are published with a git tag and chosen by version

**Status:** Implemented on 26 December 2026, the day Ryan answered all ten questions, accepted the design for archives and said "go". The [guide](../../guide/src/modules-and-workspaces.md#packages-from-a-git-repository) has the rules. One part waits by design: `finch publish` warns about a version that does not fit the public declarations, and refuses it one release of Finch later. Some checks were not run, and [Verification](#verification) marks them open. *Today* in the motivation describes the compiler at `b83b42d7`, before any of this. Programs were run on macOS arm64, and the tests of the package tool also on Linux arm64.

This builds on [RFC 0036](0036-packages-and-shipping.md), which gave Finch packages from a git repository by exact commit. It changes one answer that Ryan gave there on 24 December 2026: question 1, "exact commits only, no branches or tags in the manifest". Ryan asked for this on 26 December 2026: "it needs to be local and via git/https (with tags and branch names and hashes)", and no website like crates.io. He confirmed the change on the same day. Everything else in RFC 0036 stays.

## Summary

**A library is published by a git tag `v0.3.1`. There is nothing to upload.** `finch publish` checks the library the way a user will get it, and then makes the tag.

**A project names a release, a tag, a branch or a commit of a git repository, or an archive on an https server.** `finch.lock` holds the commit and the hash of the files, as it does today.

```toml
[sources.birds]
git = "https://example.org/birds"
version = "0.3.1"        # or tag = "…", branch = "…", rev = "…"; or url = "…" in place of git

[dependencies]
sparrow = { from = "birds" }
```

**A library says the least it needs, and the project says what is built.** If two libraries need different releases of a third, Finch takes the higher one. It never takes a release that nobody named, so a build does not change because somebody published something.

No registry and no account. A repository can be on a host, on a shared disk or in a folder beside the project.

## Motivation

**Two libraries cannot agree on a third.** Three small repositories were made for this: `feathers` with the tags `v0.1.0` and `v0.2.0`, `sparrow` written with the first, and `wren` written with the second. An application adds both:

```text
$ finch add sparrow --git file://…/sparrow --tag v1.0.0
       Added feathers (file://…/feathers), which sparrow uses
$ finch add wren --git file://…/wren --tag v1.0.0
note: `wren` was written with feathers at 6a6baff7bce0, and this project uses 6eda44ffebe5
$ finch run
sparrow with plume 1
wren with plume 1
```

The first library that was added decides. Here that is the older `feathers`, and the only sign is a note with two hashes. Then `wren` publishes `v1.1.0`, which calls a function that only the newer `feathers` has:

```text
$ finch update wren --tag v1.1.0
note: `wren` was written with feathers at 6a6baff7bce0, and this project uses 6eda44ffebe5
$ finch run
error[E0233]: module `feathers` has no function `down`
 --> /Users/…/.finch/sources/521ad8f9…/src/lib.finch:2:42
```

The error is in a file that the user never wrote. Nothing can say "take `feathers` 0.2.0", because Finch knows only two hashes, and a hash has no order. A user must open three repositories and compare dates.

**A version means nothing.** `[package]` accepts `name`, `version` and `target`. `version = "banana"` passes `finch check`. The tag `v0.2.0` above is on a commit whose `finch.toml` says `0.1.0`, and `finch add --tag v0.2.0` takes it without a word. `finch tree` prints `feathers v0.1.0` for it.

**Nobody checks a library before others use it.** There is no `finch publish`. A library that builds only with the author's `finch.local.toml`, has a symbolic link that Finch will not copy, or lost a public function in a "patch" is found by its users.

**The manifest says nothing a person can read.** `rev = "4a972b9bc5f3…"` is exact. The tag beside it is a comment that no tool reads again. A reviewer of a change to `finch.toml` sees forty hex digits become forty others.

RFC 0036 said of itself: "No version ranges. A fix deep down reaches a program only when somebody writes a new commit." That was right for the first step, when one team owned every repository. Publishing libraries for others is the second step.

## Guide-level explanation

### Publishing a library

Write the version once, at the root of the repository:

```toml
[package]
name = "feathers"
version = "0.2.0"
```

Commit, and then:

```sh
finch publish            # checks, then makes the tag v0.2.0 here
git push origin v0.2.0   # or: finch publish --push
finch publish --check    # only the checks
```

`finch publish` exports the commit into an empty folder, the way `finch fetch` would for a user, and builds and tests it there. It stops if the work tree has changes, if a path leads out of the repository, if the tag exists, or if the public API lost something and the version does not say so. A draft of that message:

```text
error: feathers 1.2.1 removes `pub func plume() -> String`, which 1.2.0 had
  = help: a release that can break its users is 2.0.0. Write that in finch.toml, or keep the function
```

A release before 1.0 promises nothing, so there the same finding is only printed.

It also stops if a source is named by `branch`. A branch is for the time before a release, when a library and what it needs are changed together. The message has the line to write instead, with the newest release of that repository, or with the commit from the lock if it has none.

A release is never changed. To take one back, publish the next one and name the bad one in it:

```toml
[release]
withdrawn = ["0.2.0"]   # the reason goes in a comment or the changelog
```

### Using a library

```sh
finch add sparrow --git https://example.org/sparrow    # the newest release
finch add sparrow --git … --branch main                # or a branch, a tag, a commit
finch update                # the newest releases that fit, for every source
finch update feathers       # for one
finch update feathers --breaking   # also from 1.x to 2.x
finch update --check        # only lists them
```

`add` writes `version = "1.1.0"`. A repository without a release tag gives `rev`, as today. `finch build` reads `finch.toml` and `finch.lock` and never changes either. Commit both.

The example of the motivation then goes like this (a draft):

```text
$ finch update wren
     Updated wren from 1.0.0 to 1.1.0
     Updated feathers from 0.1.0 to 0.2.0, which wren 1.1.0 needs
```

`sparrow` was written with `feathers` 0.1.0 and is now built with 0.2.0. Before 1.0 a release may break anything, so Finch says nothing more, and the compiler finds a real break. From 1.0 on, the first number says it: if one library needs `feathers` 1 and another `feathers` 2, the build stops with an error that names both, because Finch builds one copy of each package.

### The five ways to name a source

| In `[sources.x]` | Means | Changes when |
| --- | --- | --- |
| `version = "0.3.1"` | The release with the tag `v0.3.1` | You run `finch update` |
| `tag = "nightly-12-01"` | That tag. For tags that are not versions | Never |
| `branch = "main"` | The commit that `finch.lock` holds for that branch | You run `finch update` |
| `rev = "4a97…f77"` | That commit, in full | Never |
| `url = "https://…/birds-0.3.1.tar.gz"` | That archive, in place of `git` | Never |

In each case the lock holds the hash of the files, and for git the commit. If a tag points to another commit than the lock says, the build stops:

```text
error: the tag v0.3.1 of birds was 4a972b9bc5f3 and is now 90d5b11e02aa
  = help: somebody moved it. Ask the authors, and do not delete finch.lock to get past this
```

### An archive in place of a repository

```toml
[sources.birds]
url = "https://example.org/dl/birds-0.3.1.tar.gz"
```

This is for a library whose author offers a download and no git, and for a machine that may reach a file server and nothing else. `finch add sparrow --url https://…` writes it. The lock holds the same hash of the files as for git, so the same files give the same hash by either way. An archive has no tags, so nothing is chosen: it is exact, like `rev`. Its version is the one in its `finch.toml`.

### Local repositories

`git` may be `file:///srv/git/birds`. The examples above were run that way. A team without a host can publish to a shared disk. `url` may be a `file://` address too. To work on a library and a program together, [`finch.local.toml`](../../guide/src/modules-and-workspaces.md#changing-a-library-and-a-program-together) stays as it is.

## Reference-level explanation

### A release

A release is a tag `v<major>.<minor>.<patch>` of the repository, with an optional `-pre.release` part, as in [SemVer 2.0.0](https://semver.org/spec/v2.0.0.html). The repository has one version, and every package in it has that version. It stands in `[package] version` of the root `finch.toml`, or in `[workspace] version` if the root is a workspace. A member may leave `version` out. If it names one, it must be the same. This follows from RFC 0036: a project has one commit of a repository, so two packages of it cannot have different releases.

`version` becomes checked text everywhere. `banana` is an error.

### What a manifest may say

A `[sources.<name>]` has `git` and exactly one of `version`, `tag`, `branch` and `rev`, or it has `url` and none of them. `version` is a full version without `v` and without an operator. `tag` is refused if the tag is a version tag, with the line to write instead. `rev` stays a full commit.

`[sources.<name>]` may also have `replaces = "<address>"`. The project then uses this repository wherever a library names the other address. Only the project being built may say this. It is how a fork is used until a fix is published.

`[release] withdrawn = [...]` in the root manifest lists releases that should not be chosen again.

### Which release is built

The rule is that of [Go](https://research.swtch.com/vgo-mvs): the least that satisfies everybody.

- A `version` in a library is a minimum. `0.3.1` means "0.3.1 or a later release that does not break it".
- A later release may break an earlier one if the first number differs. A release with the first number 0 promises nothing, as [SemVer says](https://semver.org/spec/v2.0.0.html#spec-item-4): every 0.x release counts as later and fitting, and Finch does not warn.
- For each repository Finch takes the highest minimum that the project and its libraries name. It never looks for something newer than that.
- A release with `-pre` is used only if somebody names it exactly.

**The project being built still names every repository**, as RFC 0036 decided. So its `[sources]` is the whole list of what is built, with exact releases, and a reader needs no tool to see it. `add` and `update` do the arithmetic. They raise an entry when a library needs more, write new entries, and print each change. `fetch` and `build` do not write `finch.toml`. If an entry is lower than a library needs, they stop with the line to write, like today's message for a missing repository.

To choose, Finch needs the tags of a repository and the `finch.toml` of the releases that somebody names. `git ls-remote` gives the first in one request. The second is one commit without history for each. No other release is read, and nothing is solved.

If the project names a repository by `branch`, `tag` or `rev`, that is used, and libraries that need a version of it get today's note. A commit has no order, so Finch cannot check it.

A library may name a `branch` while it is not published. The project that uses it names that repository too, as always, and the project's entry and lock decide the commit.

### The lock

```toml
[[source]]
git = "https://example.org/birds"
version = "0.3.1"
rev = "4a972b9bc5f3e2f77ebcda63b46ab100fb196f77"
sha256 = "c973e60c02a6fc0dfecfdd95fa3fb6bc2bc48813318009c06e298e88d05a8a8c"
```

It gains the line that says what was asked: `version`, `tag` or `branch`. A build stops if that line differs from `finch.toml`, and asks for `finch fetch`.

**A moved tag.** `fetch`, `add` and `update` compare the commit of a tag with the lock. Another commit is an error and never a question.

**The locks of libraries are witnesses.** The lock of a library does not decide what is built. But `sparrow`'s lock says which commit and hash `feathers 0.1.0` had when `sparrow` was published. If the project gets another commit for the same release, that is the same error. A new project has no lock of its own, and this is the only thing that can tell it that a tag moved before it came.

### `finch publish`

In this order, and nothing is written before the last step:

1. The work tree has no changes, and `finch.local.toml` is not used.
2. The version is valid, is higher than every release tag that the commit descends from, and its tag does not exist here or at `origin`.
3. No `[sources]` entry names a `branch`. A library's lock does not count for its users, so a branch would mean another commit for each of them. The message has the line with a release or the locked commit. A `rev` or a `url` is allowed and gets a note.
4. `finch.lock` fits `finch.toml`.
5. The commit is exported as `finch fetch` does it: files from git's objects, no links, no submodules, no Git LFS. What `fetch` would warn about is an error here. `finch build`, `finch test` and `finch lint` run in that folder with `--offline`.
6. The public API is compared with that of the release before. From 1.0 on, something removed or changed needs a new first number, and something added needs more than a patch. Before 1.0 the differences are printed and nothing is refused.
7. The annotated tag `v<version>` is made. `--push` pushes the tag, and only the tag.

Step 6 uses a list of the public declarations that every build writes for a library. It compares names and signatures. It cannot see a function that keeps its type and changes what it does.

### Archives

- `url` is an `https` or `file` address of a `.tar.gz` file. `http` is refused, and so is a redirect to it. GitHub, GitLab and Gitea all offer `.tar.gz` for a tag *(from memory)*, and one format is one reader to get right.
- The files are those of the archive, without its one top folder if it has one. The rules of a fetched repository hold: no path that leads out, no absolute path, no names that differ only in case, and links are not created.
- The lock entry has `url` and `sha256`. The hash is over path, executable bit and bytes of each file, as for git. The bytes of the archive itself do not count, so packing it again changes nothing.
- A source is known by its address, and the address of an archive changes with each release. So a library and the project agree on an archive only if they name the same one. If libraries name the git repository and the project wants the archive, the project adds `replaces = "<address of the repository>"`. The version in the archive's `finch.toml` is then checked against what the libraries need.
- `finch update` does nothing for a `url`. `finch publish` makes no archive. An author who offers one packs the tagged commit, for example with `git archive`.

**Downloading** uses the installed `curl`, for the reason that fetching uses the installed `git`: the proxy, the certificates and the sign-in of the machine are already right there, and `finch-pkg` gets no TLS code of its own. Finch calls it with `--proto =https`, `--proto-redir =https`, `--fail`, `--location` and `--netrc-optional`, so a private server takes the credential from `~/.netrc` and never asks. A machine without `curl` gets an error that says so. A `file` address is read directly.

**Unpacking** is done by Finch itself and never by the installed `tar`, because every name has to be checked before anything is written. `flate2` is already among the crates of the workspace. The entries are read one after the other, hashed while they are written, and placed beside the final folder, which is renamed at the end, as for git. Memory does not grow with the archive. An archive that unpacks to more than 500 MiB is refused with its size, which is [the limit Go has](https://go.dev/ref/mod#zip-path-size-constraints) for a module. Entries that are not files or folders are left out and reported, like links today.

**What an archive can differ in.** `git archive` leaves out files marked `export-ignore` and changes files marked `export-subst`. Such an archive is still a valid source. It only has another hash than the commit, so a project cannot change between the two without a new lock.

### Copies, mirrors and forks

- **A copy in the project.** `finch vendor` copies what the lock names into `vendor/<sha256>/`. A build looks there before `~/.finch/sources`, and checks the hash. This was a future possibility of RFC 0036.
- **A mirror.** Finch runs the installed `git`, so `url.<mirror>.insteadOf` in git's configuration works today. It was tried: a build fetched a moved copy of `feathers`, and the lock did not change. The address in `finch.toml` stays the name of the repository, and the hash says whether the mirror is honest.
- **A fork.** `replaces`, above.

Signing in stays with `git`. `fetch` should set `GIT_TERMINAL_PROMPT=0`, so that a CI job without a credential fails at once.

## Drawbacks

- **A commit was a fact, and a tag is a promise.** `finch.toml` alone no longer fixes the bytes. The lock does, and the two checks above report a moved tag. A project that deletes its lock trusts the host again.
- **One copy of each package.** If two libraries need `html` 1 and `html` 2, the build stops until one of them moves. Go avoids this with `/v2` in the name.
- **The version of a release is the author's word.** The API check sees types, not behaviour.
- **Before 1.0 a version says nothing about breaks**, and every Finch library is before 1.0. An update can break a build without a warning. The API report of `finch publish` is the only help, and it is not an error there.
- **Archives are a second way to fetch**, with its own code for unpacking and for https, and without versions to choose from.
- **One version for a repository.** A small fix in one of seven packages makes a release of all seven.
- **The lowest version is also the least tested combination** for a library that asks for an old minimum. Go lives with this.
- **Reversing an answer after two days** costs trust in the others. Existing `rev` entries keep working, and nothing has to be rewritten.

## Rationale and alternatives

- **Do nothing.** Commits work for one team. The example in the motivation shows where they stop: the first library added decides, and nothing can find the commit that suits two libraries. Each author of a library would invent a habit for tags, and no tool could read it.
- **Only write the tag into the comment, as today, and read it again.** Then the meaning of a build would hang on a comment.
- **Ranges and the newest release that fits**, as in Cargo and SwiftPM. That needs a solver, and a library without a lock means something else each day. This was the reason RFC 0036 gave against tags. Taking the highest minimum has neither fault. It is also what [Bazel](https://bazel.build/external/module) and [vcpkg](https://learn.microsoft.com/en-us/vcpkg/users/versioning.concepts) chose after Go.
- **Fetch what libraries name, without the project listing it.** Shorter. But RFC 0036 decided that nothing comes from an address the project does not show, and a list of exact releases in one file is worth its lines. Go came to the same in 1.17, with `// indirect` *(from memory)*.
- **A version on each dependency**, `sparrow = { from = "birds", version = "0.3" }`. Two packages of one repository could then ask for two releases of one commit.
- **Tags for each package**, `sparrow/v0.3.1`, as Go has for a module in a subfolder. Go's own guide [advises one module at the root](https://go.dev/doc/modules/managing-source) to avoid them.
- **Forbid `rev` in a published library**, as SwiftPM does. Its users [found two classes of dependency that block each other](https://forums.swift.org/t/swiftpm-must-relax-its-versioning-requirements-for-dependencies/63969). A commit is exact, so it is allowed.
- **Allow a branch in a published library too.** Each user would then get the commit of their own day. A branch is allowed up to the release, where it helps, and `finch publish` writes what replaces it.
- **The second number breaks before 1.0**, as in Cargo. It gives authors of 0.x libraries a way to say "this breaks". Ryan chose the plain rule of SemVer and Go: before 1.0 nothing is promised, and there is one rule less.
- **A registry that is a git repository**, as [Julia](https://pkgdocs.julialang.org/v1/registries/), [vcpkg](https://learn.microsoft.com/en-us/vcpkg/concepts/registries) and [Bazel](https://bazel.build/external/registry) have. It gives short names and one place to look. It also needs somebody who accepts entries. Nothing here stands in its way: such a list would map a name to an address, and the rest stays.
- **Git only, without archives.** This was the first design, because an archive is not what git holds: `export-subst` changes files while packing, and [GitHub's archives changed their bytes in 2023](https://blog.bazel.build/2023/02/15/github-archive-checksum.html). Ryan chose to have archives too. Hashing the files and not the archive answers the second fault. The first remains: an archive made with `export-subst` has another hash than the commit.
- **Archives as the only way**, as Zig has. Then there are no tags, and so no versions to choose from.
- **`finch publish` pushes by default.** A tag that is public cannot be taken back. Making it here first leaves one step to think.

## Prior art

| System | What it does | What it teaches |
| --- | --- | --- |
| **Go modules** | A release is [a tag `vX.Y.Z` that is pushed](https://go.dev/doc/modules/publishing). [The highest minimum wins](https://go.dev/ref/mod#minimal-version-selection), and "the build list doesn't change when new versions of dependencies are released". A branch is [only a query](https://go.dev/ref/mod#version-queries) and is never stored. [`retract`](https://go.dev/ref/mod#go-mod-file-retract) in a later release | The model for selection and for `withdrawn`. Its guard against moved tags is [a public log](https://go.dev/ref/mod#checksum-database), which is a server. The locks of libraries are what we can have without one. A fork needs [`replace`, in the main module only](https://go.dev/ref/mod#go-mod-file-replace) |
| **SwiftPM** | [A tag is the release](https://docs.swift.org/package-manager/PackageDescription/PackageDescription.html). A package with a version cannot depend on a branch or a commit. Notes the commit of a tag [on each machine](https://forums.swift.org/t/swiftpm-needs-a-way-to-ignore-or-reset-its-recorded-commit-for-a-package/58945) | Users deleted `~/.swiftpm` to get past a moved tag. The record belongs in the project. It clones whole histories; shallow clones were [refused](https://github.com/swiftlang/swift-package-manager/issues/5159), and [registries](https://github.com/swiftlang/swift-evolution/blob/main/proposals/0292-package-registry-service.md) were the answer. We fetch one commit already |
| **Cargo** | [`branch`, `tag` or `rev`](https://doc.rust-lang.org/cargo/reference/specifying-dependencies.html) on a git dependency; the lock holds the commit and no hash of the files. `version` beside `git` is only checked | The same crate from two addresses is [two crates whose types do not fit](https://users.rust-lang.org/t/cargo-pulled-in-the-same-package-twice-as-two-copies/103375). One name, one package avoids that. [`cargo package`](https://doc.rust-lang.org/cargo/commands/cargo-package.html) builds from a clean copy, the model for step 5 |
| **Kotlin, Gradle** | Libraries come from Maven repositories by group, name and version *(from memory)* | Chose a server. The file layout of a Maven repository can be a folder on disk, which is why "local" is cheap there *(from memory)* |
| **Elm** | [`elm publish`](https://github.com/elm/compiler/blob/master/terminal/src/Publish.hs) compares the API with the last release and refuses a version that does not fit. It checks the tag, and builds what the host serves | The model for step 6. [Its limit](https://discourse.elm-lang.org/t/semver-enforcement/9263): the same type with other behaviour is a patch |
| **Zig** | An address of an archive and a hash of the files in each manifest. No selection: two pins give two copies. [Conflict resolution to the newest](https://codeberg.org/ziglang/zig/issues/36473) is planned | Began where Finch is and now adds versions. "`url` is just one of many possible mirrors" [(a review)](https://nesbitt.io/2026/07/09/unboxed-zig.html) is how `vendor`, mirrors and `url` work here. Whoever changes the address by hand must remember the hash, so `finch add --url` writes both |
| **Dart pub** | Since 3.9, [`tag_pattern`](https://dart.dev/tools/pub/dependencies) lets the solver choose among git tags | The same wish, added late. pub.dev refuses git dependencies, so two worlds remain |
| **Nix flakes** | The lock holds what was asked and what it became, with [a hash of the unpacked tree](https://nix.dev/manual/nix/latest/command-ref/new-cli/nix3-flake.html). `follows` makes two inputs one | The lock format with both lines. Without `follows` each input [brings its own copies](https://discourse.nixos.org/t/flake-lock-duplicates-and-transitive-dependencies-why/71174); naming each repository once is the same cure, without asking |
| **Deno** | Addresses in the source first, then a registry | [Its account](https://deno.com/blog/http-imports): an exact address for each import gives many copies of one library. "Semantic versioning helps deduplicate dependencies" |
| **Nimble** | [The newest tag is the newest version](https://nim-lang.github.io/nimble/use-packages.html). Publishing is a tag, and once a line in a list of names | Tags are enough for versions. The list of names can come later |
| **Odin** | ["Will never officially support a package manager"](https://odin-lang.org/docs/faq/); copy the code | The other end. `finch vendor` gives that to those who want it |

## Verification

- The example of the motivation as a test: three repositories, two releases, the update, and the message that names what changed.
- A tag that is moved after `fetch`, and one that was moved before a new project came and that a library's lock knows. Both must stop the build.
- A project where two libraries need `1.x` and `2.x` of a third. The error names both.
- `finch publish --check` on a library with each fault alone: changed files, a link, a path outside, a `branch` source, a removed function with a patch version, a tag that exists. Each has its own message with a source location.
- `finch publish` on `wisps`, which has seven packages and Rust code, then a new project that adds it by version. **If this fails, the RFC is not done.**
- A machine without a network and with `vendor/` builds. A changed byte in `vendor/` stops it.
- A repository with 1,000 tags: `finch update --check` makes one request for each source.
- A private address without a credential fails at once, and does not ask.
- An archive and the git commit it was packed from give the same hash, with and without a top folder. One made with `export-subst` gives another, and the message says that the files differ.
- A machine without `curl`, a redirect to `http`, and a server that wants a credential, with and without `~/.netrc`. Hostile archives: `..`, absolute paths, links, a file of 10 GB behind a small download, two top folders.

What was run on 26 December 2026, on macOS arm64:

| Check | State |
| --- | --- |
| The example of the motivation, a moved tag in both forms, two first numbers, each fault of `finch publish` alone | Run. They are tests in `crates/finch-pkg/tests/sources.rs`. The messages name the file or the entry, and no line |
| `finch publish` on `wisps` | Run on a private clone of it, with 18 members and Rust code: 5 min 32 s, and it made the tag `v0.1.0` there. A new project then added `wisp` and `html` with `version = "0.1.0"`, built and ran. Its package with Rust code asked for permission first. On the way the check found a linked `AGENTS.md`, which Finch refused wrongly, tests of one application that needed a file which git ignores, and timing tests that fail when the machine is busy, which stopped two runs. The repository of `wisps` itself has no release yet: that is for Ryan to decide |
| A build with `vendor/` and without a store or a network, and a changed byte | Run, as a test |
| 1,000 tags | Run by hand with 999. `finch update --check` takes 0.16 s and makes two requests for each source, not one: `ls-remote`, and one small fetch for the list of withdrawn releases |
| A private address without a credential | Run by hand against a public host. It fails after 0.3 s with "terminal prompts disabled" |
| An archive and its commit give the same hash | Run as a test, for an archive with one top folder made by `git archive`. **Open:** one without a top folder, and `export-subst` |
| An archive over https | Run by hand against a public host: a download through a redirect, and an address that does not exist |
| Hostile archives | Run as tests of the reader: `..`, a path from the root, names that differ in capital letters, a file under a file, a link, a hard link, a damaged header, the size limit with a small number, two top folders. **Open:** a real file of 10 GB behind a small download |
| A machine without `curl`, a redirect to `http`, a server that wants a credential | **Open** |
| An archive made by the `tar` of macOS | Run by hand and as a test of the reader. It has a file `._name` beside each file with attributes. Finch knows them by their first four bytes, leaves them out and says so. Found by the `wisps` session |
| Linux arm64 | Run on 26 December 2026 at `e79c15fb`: the 20 unit tests and 38 source tests of `finch-pkg` pass |
| Linux x64 | **Open** |
- A library with a `branch` source: a project builds with it, and `finch publish` refuses it with the line to write.
- The guide's chapter on packages, and `finch new`, which should write nothing that the publish check refuses.

## Plan

1. *Done.* **Versions that mean something.** Check `version`. `[workspace] version`. `version`, `tag` and `branch` in `[sources]`, the new line in the lock, and the check for a moved tag. `add` and `update` write releases. No selection yet: a library's `version` is checked against the project's and reported. Two things were decided while building it. A release whose root `finch.toml` names another version than its tag is refused when it is first fetched. And `finch update` keeps the kind of an entry: a release moves to a release, a branch moves in the lock alone, a commit follows the main branch, and a tag that is not a release stays.
2. *Done.* **Selection.** The highest minimum, `update` for all sources, `--check` and `--breaking`, and the locks of libraries as witnesses. `add` and `update` raise a release that a library needs. `fetch` and `build` stop with the line to write. A release that libraries need and that may break another of them, or the project's own choice, is an error that names them all. A library that the project uses by `path` counts like one from a repository. Only the locks of fetched repositories are witnesses so far, not those of `path` libraries.
3. *Done.* **`finch publish`**, steps 1 to 5 and 7, and `withdrawn`. The [guide](../../guide/src/modules-and-workspaces.md#publishing-a-library) has it. `add` and `update` read the list of withdrawn releases from the `finch.toml` of the newest release, with one small fetch for each repository. If `origin` cannot be asked, `finch publish` warns, and only `--push` makes that an error. A link, a submodule or a file of Git LFS is an error only among the sources, tests, `[files]` folders and Rust part of a package, and is said otherwise: the first try on `wisps` stopped at a linked `AGENTS.md` in its root, which no user needs. A path of a `[rust]` part that leads out of the repository gets the sentence of `finch add`. A dependency by `path` that does so fails the build in the empty folder like any missing folder, without a message of its own.
4. *Done.* **The API check**, step 6. It reports for one release of Finch, and is an error after that for libraries from 1.0 on: the constant `REFUSES` in `finch-pkg/src/api_check.rs` turns it on. Every build and check now writes the public declarations of a library as text into its `.meta` file (`finch_sema::api`), and `finch publish` checks the files of the release before with the same Finch and compares the two lists. This is not the catalog of the API pages, as this RFC guessed: that one reads declarations from the sources of the standard library. A parameter or field with a default is a line of its own, an enum names its cases and a trait its required methods, so that only a change which can break a user removes or changes a line. Two known cases are stricter than needed: a required parameter that gets a default, and a required trait method that gets a body, both count as changed. If the release before does not pass `finch check` with this Finch, a note says that nothing was compared.
5. *Done.* **`replaces` and `finch vendor`.** `replaces` in a library has no effect and `finch publish` refuses it. The hash in `finch.lock` also covers the targets of links and the commits of submodules, which no copy has as files. A fetch now writes them to `<sha256>.left-out` beside the stored copy, and `finch vendor` copies that file, so that each build can compute the hash of a vendored copy from the disk. A copy that an older Finch stored for a repository with links cannot be vendored, and the message says to fetch it again. A folder `vendor/<sha256>` beside a `finch.toml` is a repository for the rule that no path leads out of one.
6. *Done.* **Archives:** `url`, `finch add --url`, and `replaces` for them. Three things differ from the text above. The files are hashed after they are written and not while, because the hash takes the paths in sorted order and an archive has its own order. A symbolic link is recorded with its target, as for git, so that an archive and its commit have the same hash. A hard link, a device or a pipe is refused, and not left out. Without `--name`, `finch add --url` names the source like the first package that is added. `fetch` now sets `GIT_TERMINAL_PROMPT=0`.

Each stage is useful alone, and each updates the [guide](../../guide/src/modules-and-workspaces.md#packages-from-a-git-repository).

## Unresolved questions

None is open. Ryan answered all ten on 26 December 2026.

113. **May `finch.toml` name a release, a tag or a branch, and leave the commit to the lock?** Answered: yes. This reverses question 1 of RFC 0036.
114. **Is a release a tag `vX.Y.Z` of the repository, with one version for all its packages?** Answered: yes.
115. **Does Finch take the highest release that somebody names, and never a newer one by itself?** Answered: yes.
116. **Before 1.0, is the second number the breaking one?** Answered: no, "0.x promises nothing". The recommendation was yes. Only the first number counts, and the API check refuses nothing before 1.0.
117. **Does the project still name every repository, with `add` and `update` writing and raising the entries?** Answered: yes.
118. **One copy of each package in a program, also when two libraries need releases that break each other?** Answered: yes, an error that names both.
119. **Does `finch publish` make the tag here and push only with `--push`?** Answered: yes.
120. **May a published library name a commit, but not a branch?** Answered: "i think a branch is nice if youre doing local dev in lock step before publishing". Read as: a library may name a branch until it is published, a project builds with such a library, and `finch publish` still refuses the branch and says what to write. Ryan confirmed this reading.
121. **Should `finch publish` refuse a version that does not fit the change in the public API?** Answered: yes, after one release in which it only reports. With answer 116 this holds from 1.0 on.
122. **Git only, and no archives over plain https?** Answered: no, "also https archives". The recommendation was git only. [Archives](#archives) is the design for it, and it is new: exact like `rev`, the hash of the files, and `replaces` to stand for a repository. Ryan accepted it: "yes good do the archive design". Downloading with `curl`, `.tar.gz` only and the limit of 500 MiB were settled after that.

## Future possibilities

- `finch publish --archive`, which packs the tagged commit the way `fetch` reads it.
- A list of names in a git repository, which maps `sparrow` to an address. `finch add sparrow` would then be enough.
- A file of hashes that several projects share, for those who want more witnesses than the locks of their libraries.
- `finch publish` for a program: `finch install --git`, from RFC 0036.
- The lowest version of the compiler that a library needs, in `[package]`.
- `description` and `license` in `[package]`, once something shows them.
- Signed tags, checked against keys that the project names.

## What was checked

**Run** on macOS arm64 (macOS 27.2.1), with Finch installed from `2917c3e1`:

- The example of the motivation, with three repositories under `file://`. The outputs above are copied from it, with paths shortened.
- `version = "banana"` passes `finch check`, and `license = "MIT"` is refused: ``unknown field `license`, expected one of `name`, `version`, `target` ``.
- `finch publish` and `finch package` are unknown subcommands.
- A build with `url.<copy>.insteadOf` in git's configuration fetched a copy of a repository whose address was gone. Without it, the same build failed with git's message.

**Read:** `Cargo.lock`, which has `flate2`, `sha2` and `rustls` and no crate for tar or zip. RFC 0036, the [guide chapter](../../guide/src/modules-and-workspaces.md#packages-from-a-git-repository), and [`fetch.rs`](../../crates/finch-pkg/src/fetch.rs), which asks for one commit with `--depth=1`, allows `https`, `ssh` and `file`, and does not set `GIT_TERMINAL_PROMPT`. The pages linked in *Prior art* were read on 26 December 2026 by two research passes; rows marked *(from memory)* were not.

**Guessed:** that reading tar entries with the rules of a fetched repository needs no more than a small crate or a short reader of our own, and that 500 MiB is a good limit. No archive was downloaded or unpacked for this RFC. That the catalog of public declarations which `finchc` makes for the standard library can be made for any package without much work: it could not, and stage 4 writes a list of its own. That reading the `finch.toml` of each named release is fast enough with one shallow fetch each. How a prompt for a password behaves in CI today. None of the messages marked as drafts exist.

**Not checked:** see the rows marked open under [Verification](#verification).

## References

- [RFC 0036, packages from elsewhere](0036-packages-and-shipping.md), and its [comparison of build tools](../language-and-build-comparison.md)
- Russ Cox, [Minimal Version Selection](https://research.swtch.com/vgo-mvs)
- [Go Modules Reference](https://go.dev/ref/mod)
- [Semantic Versioning 2.0.0](https://semver.org/spec/v2.0.0.html)
- [Cargo: specifying dependencies](https://doc.rust-lang.org/cargo/reference/specifying-dependencies.html) and [overriding dependencies](https://doc.rust-lang.org/cargo/reference/overriding-dependencies.html)
- [SwiftPM PackageDescription](https://docs.swift.org/package-manager/PackageDescription/PackageDescription.html)
- Ryan Dahl, [What we got wrong about HTTP imports](https://deno.com/blog/http-imports)
