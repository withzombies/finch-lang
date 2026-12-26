# RFC 0042: Libraries are published with a git tag and chosen by version

**Status:** Proposed, not implemented. *Today* describes the compiler at `b83b42d7` (26 December 2026), with the tools installed from `2917c3e1`; no commit between the two changes a tool. Programs were run on macOS arm64.

This builds on [RFC 0036](0036-packages-and-shipping.md), which gave Finch packages from a git repository by exact commit. It changes one answer that Ryan gave there on 24 December 2026: question 1, "exact commits only, no branches or tags in the manifest". Ryan asked for this on 26 December 2026: "it needs to be local and via git/https (with tags and branch names and hashes)", and no website like crates.io. Everything else in RFC 0036 stays.

## Summary

**A library is published by a git tag `v0.3.1`. There is nothing to upload.** `finch publish` checks the library the way a user will get it, and then makes the tag.

**A project names a release, a tag, a branch or a commit.** `finch.lock` holds the commit and the hash of the files, as it does today.

```toml
[sources.birds]
git = "https://example.org/birds"
version = "0.3.1"        # or tag = "…", branch = "…", rev = "…"

[dependencies]
sparrow = { from = "birds" }
```

**A library says the least it needs, and the project says what is built.** If two libraries need different releases of a third, Finch takes the higher one. It never takes a release that nobody named, so a build does not change because somebody published something.

No registry, no server and no account. A repository can be on a host, on a shared disk or in a folder beside the project.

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
error: feathers 0.2.1 removes `pub func plume() -> String`, which 0.2.0 had
  = help: a release that can break its users is 0.3.0. Write that in finch.toml, or keep the function
```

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
finch update feathers --breaking   # also across a breaking version
finch update --check        # only lists them
```

`add` writes `version = "1.1.0"`. A repository without a release tag gives `rev`, as today. `finch build` reads `finch.toml` and `finch.lock` and never changes either. Commit both.

The example of the motivation then goes like this (a draft):

```text
$ finch update wren
     Updated wren from 1.0.0 to 1.1.0
     Updated feathers from 0.1.0 to 0.2.0, which wren 1.1.0 needs
  = note: 0.2.0 may break sparrow 1.0.0, which was written with feathers 0.1.0
```

Before 1.0 the second number is the breaking one, so the last line is a warning. `sparrow` is still compiled, and the compiler finds a real break. After 1.0 the same case is an error that names both libraries, because Finch builds one copy of each package.

### The four ways to name a source

| In `[sources.x]` | Means | Changes when |
| --- | --- | --- |
| `version = "0.3.1"` | The release with the tag `v0.3.1` | You run `finch update` |
| `tag = "nightly-12-01"` | That tag. For tags that are not versions | Never |
| `branch = "main"` | The commit that `finch.lock` holds for that branch | You run `finch update` |
| `rev = "4a97…f77"` | That commit, in full | Never |

In each case the lock holds the commit and the hash of the files. If a tag points to another commit than the lock says, the build stops:

```text
error: the tag v0.3.1 of birds was 4a972b9bc5f3 and is now 90d5b11e02aa
  = help: somebody moved it. Ask the authors, and do not delete finch.lock to get past this
```

### Local repositories

`git` may be `file:///srv/git/birds`. The examples above were run that way. A team without a host can publish to a shared disk. To work on a library and a program together, [`finch.local.toml`](../../guide/src/modules-and-workspaces.md#changing-a-library-and-a-program-together) stays as it is.

## Reference-level explanation

### A release

A release is a tag `v<major>.<minor>.<patch>` of the repository, with an optional `-pre.release` part, as in [SemVer 2.0.0](https://semver.org/spec/v2.0.0.html). The repository has one version, and every package in it has that version. It stands in `[package] version` of the root `finch.toml`, or in `[workspace] version` if the root is a workspace. A member may leave `version` out. If it names one, it must be the same. This follows from RFC 0036: a project has one commit of a repository, so two packages of it cannot have different releases.

`version` becomes checked text everywhere. `banana` is an error.

### What a manifest may say

A `[sources.<name>]` has `git` and exactly one of `version`, `tag`, `branch` and `rev`. `version` is a full version without `v` and without an operator. `tag` is refused if the tag is a version tag, with the line to write instead. `rev` stays a full commit.

`[sources.<name>]` may also have `replaces = "<address>"`. The project then uses this repository wherever a library names the other address. Only the project being built may say this. It is how a fork is used until a fix is published.

`[release] withdrawn = [...]` in the root manifest lists releases that should not be chosen again.

### Which release is built

The rule is that of [Go](https://research.swtch.com/vgo-mvs): the least that satisfies everybody.

- A `version` in a library is a minimum. `0.3.1` means "0.3.1 or a later release that does not break it".
- A later release breaks an earlier one if the first number differs, or, when the first is 0, if the second differs.
- For each repository Finch takes the highest minimum that the project and its libraries name. It never looks for something newer than that.
- A release with `-pre` is used only if somebody names it exactly.

**The project being built still names every repository**, as RFC 0036 decided. So its `[sources]` is the whole list of what is built, with exact releases, and a reader needs no tool to see it. `add` and `update` do the arithmetic. They raise an entry when a library needs more, write new entries, and print each change. `fetch` and `build` do not write `finch.toml`. If an entry is lower than a library needs, they stop with the line to write, like today's message for a missing repository.

To choose, Finch needs the tags of a repository and the `finch.toml` of the releases that somebody names. `git ls-remote` gives the first in one request. The second is one commit without history for each. No other release is read, and nothing is solved.

If the project names a repository by `branch`, `tag` or `rev`, that is used, and libraries that need a version of it get today's note. A commit has no order, so Finch cannot check it.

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
3. No `[sources]` entry names a `branch`. A library's lock does not count for its users, so a branch would mean another commit for each of them. A `rev` is allowed and gets a note.
4. `finch.lock` fits `finch.toml`.
5. The commit is exported as `finch fetch` does it: files from git's objects, no links, no submodules, no Git LFS. What `fetch` would warn about is an error here. `finch build`, `finch test` and `finch lint` run in that folder with `--offline`.
6. The public API is compared with that of the release before. Something removed or changed needs a breaking version. Something added needs more than a patch.
7. The annotated tag `v<version>` is made. `--push` pushes the tag, and only the tag.

Step 6 uses the catalog of public declarations that `finchc` makes for the [API pages](../../guide/src/api/index.md) of the standard library. It compares names and signatures. It cannot see a function that keeps its type and changes what it does.

### Copies, mirrors and forks

- **A copy in the project.** `finch vendor` copies what the lock names into `vendor/<sha256>/`. A build looks there before `~/.finch/sources`, and checks the hash. This was a future possibility of RFC 0036.
- **A mirror.** Finch runs the installed `git`, so `url.<mirror>.insteadOf` in git's configuration works today. It was tried: a build fetched a moved copy of `feathers`, and the lock did not change. The address in `finch.toml` stays the name of the repository, and the hash says whether the mirror is honest.
- **A fork.** `replaces`, above.

Signing in stays with `git`. `fetch` should set `GIT_TERMINAL_PROMPT=0`, so that a CI job without a credential fails at once.

## Drawbacks

- **A commit was a fact, and a tag is a promise.** `finch.toml` alone no longer fixes the bytes. The lock does, and the two checks above report a moved tag. A project that deletes its lock trusts the host again.
- **One copy of each package.** If two libraries need `html` 1 and `html` 2, the build stops until one of them moves. Go avoids this with `/v2` in the name.
- **The version of a release is the author's word.** The API check sees types, not behaviour.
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
- **A registry that is a git repository**, as [Julia](https://pkgdocs.julialang.org/v1/registries/), [vcpkg](https://learn.microsoft.com/en-us/vcpkg/concepts/registries) and [Bazel](https://bazel.build/external/registry) have. It gives short names and one place to look. It also needs somebody who accepts entries. Nothing here stands in its way: such a list would map a name to an address, and the rest stays.
- **Archives over https with a hash**, as Zig has. An archive is not what git holds: `export-subst` changes files, and [GitHub's archives changed their bytes in 2023](https://blog.bazel.build/2023/02/15/github-archive-checksum.html). Finch would need a second way to fetch, and tags would mean nothing there.
- **`finch publish` pushes by default.** A tag that is public cannot be taken back. Making it here first leaves one step to think.

## Prior art

| System | What it does | What it teaches |
| --- | --- | --- |
| **Go modules** | A release is [a tag `vX.Y.Z` that is pushed](https://go.dev/doc/modules/publishing). [The highest minimum wins](https://go.dev/ref/mod#minimal-version-selection), and "the build list doesn't change when new versions of dependencies are released". A branch is [only a query](https://go.dev/ref/mod#version-queries) and is never stored. [`retract`](https://go.dev/ref/mod#go-mod-file-retract) in a later release | The model for selection and for `withdrawn`. Its guard against moved tags is [a public log](https://go.dev/ref/mod#checksum-database), which is a server. The locks of libraries are what we can have without one. A fork needs [`replace`, in the main module only](https://go.dev/ref/mod#go-mod-file-replace) |
| **SwiftPM** | [A tag is the release](https://docs.swift.org/package-manager/PackageDescription/PackageDescription.html). A package with a version cannot depend on a branch or a commit. Notes the commit of a tag [on each machine](https://forums.swift.org/t/swiftpm-needs-a-way-to-ignore-or-reset-its-recorded-commit-for-a-package/58945) | Users deleted `~/.swiftpm` to get past a moved tag. The record belongs in the project. It clones whole histories; shallow clones were [refused](https://github.com/swiftlang/swift-package-manager/issues/5159), and [registries](https://github.com/swiftlang/swift-evolution/blob/main/proposals/0292-package-registry-service.md) were the answer. We fetch one commit already |
| **Cargo** | [`branch`, `tag` or `rev`](https://doc.rust-lang.org/cargo/reference/specifying-dependencies.html) on a git dependency; the lock holds the commit and no hash of the files. `version` beside `git` is only checked | The same crate from two addresses is [two crates whose types do not fit](https://users.rust-lang.org/t/cargo-pulled-in-the-same-package-twice-as-two-copies/103375). One name, one package avoids that. [`cargo package`](https://doc.rust-lang.org/cargo/commands/cargo-package.html) builds from a clean copy, the model for step 5 |
| **Kotlin, Gradle** | Libraries come from Maven repositories by group, name and version *(from memory)* | Chose a server. The file layout of a Maven repository can be a folder on disk, which is why "local" is cheap there *(from memory)* |
| **Elm** | [`elm publish`](https://github.com/elm/compiler/blob/master/terminal/src/Publish.hs) compares the API with the last release and refuses a version that does not fit. It checks the tag, and builds what the host serves | The model for step 6. [Its limit](https://discourse.elm-lang.org/t/semver-enforcement/9263): the same type with other behaviour is a patch |
| **Zig** | An address and a hash of the files in each manifest. No selection: two pins give two copies. [Conflict resolution to the newest](https://codeberg.org/ziglang/zig/issues/36473) is planned | Began where Finch is and now adds versions. "`url` is just one of many possible mirrors" [(a review)](https://nesbitt.io/2026/07/09/unboxed-zig.html) is how `vendor` and mirrors work here |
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
- The guide's chapter on packages, and `finch new`, which should write nothing that the publish check refuses.

## Plan

1. **Versions that mean something.** Check `version`. `[workspace] version`. `version`, `tag` and `branch` in `[sources]`, the new line in the lock, and the check for a moved tag. `add` and `update` write releases. No selection yet: a library's `version` is checked against the project's and reported.
2. **Selection.** The highest minimum, `update` for all sources, `--check` and `--breaking`, and the locks of libraries as witnesses.
3. **`finch publish`**, steps 1 to 5 and 7, and `withdrawn`.
4. **The API check**, step 6. It reports for one release of Finch, and is an error after that.
5. **`replaces` and `finch vendor`.**

Each stage is useful alone, and each updates the [guide](../../guide/src/modules-and-workspaces.md#packages-from-a-git-repository).

## Unresolved questions

113. **May `finch.toml` name a release, a tag or a branch, and leave the commit to the lock?** Recommended: yes. This reverses question 1 of RFC 0036. A hash has no order, so two libraries cannot agree by hashes.
114. **Is a release a tag `vX.Y.Z` of the repository, with one version for all its packages?** Recommended: yes.
115. **Does Finch take the highest release that somebody names, and never a newer one by itself?** Recommended: yes. Builds then do not change with the date, and no solver is needed.
116. **Before 1.0, is the second number the breaking one?** Recommended: yes, as in Cargo. Every Finch library will be 0.x for some time, and they need a way to say "this breaks".
117. **Does the project still name every repository, with `add` and `update` writing and raising the entries?** Recommended: yes. One file then lists exactly what is built.
118. **One copy of each package in a program, also when two libraries need releases that break each other?** Recommended: yes, an error that names both. Two copies would give two types with one name.
119. **Does `finch publish` make the tag here and push only with `--push`?** Recommended: yes.
120. **May a published library name a commit, but not a branch?** Recommended: yes.
121. **Should `finch publish` refuse a version that does not fit the change in the public API?** Recommended: yes, after one release in which it only reports.
122. **Git only, and no archives over plain https?** Recommended: yes, for now.

## Future possibilities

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

**Read:** RFC 0036, the [guide chapter](../../guide/src/modules-and-workspaces.md#packages-from-a-git-repository), and [`fetch.rs`](../../crates/finch-pkg/src/fetch.rs), which asks for one commit with `--depth=1`, allows `https`, `ssh` and `file`, and does not set `GIT_TERMINAL_PROMPT`. The pages linked in *Prior art* were read on 26 December 2026 by two research passes; rows marked *(from memory)* were not.

**Guessed:** that the catalog of public declarations which `finchc` makes for the standard library can be made for any package without much work. That reading the `finch.toml` of each named release is fast enough with one shallow fetch each. How a prompt for a password behaves in CI today. None of the messages marked as drafts exist.

**Not checked:** Linux, and any host other than a local folder.

## References

- [RFC 0036, packages from elsewhere](0036-packages-and-shipping.md), and its [comparison of build tools](../language-and-build-comparison.md)
- Russ Cox, [Minimal Version Selection](https://research.swtch.com/vgo-mvs)
- [Go Modules Reference](https://go.dev/ref/mod)
- [Semantic Versioning 2.0.0](https://semver.org/spec/v2.0.0.html)
- [Cargo: specifying dependencies](https://doc.rust-lang.org/cargo/reference/specifying-dependencies.html) and [overriding dependencies](https://doc.rust-lang.org/cargo/reference/overriding-dependencies.html)
- [SwiftPM PackageDescription](https://docs.swift.org/package-manager/PackageDescription/PackageDescription.html)
- Ryan Dahl, [What we got wrong about HTTP imports](https://deno.com/blog/http-imports)
