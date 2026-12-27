# RFC 0036: Packages from elsewhere, and programs that ship as one file

**Status:** Implemented. Accepted by Ryan on 24 December 2026, both parts with the recommended answers, in the session that works on `wisp`. Its authors wrote this RFC. The guide has the rules for [packages from a git repository](../../guide/src/modules-and-workspaces.md#packages-from-a-git-repository) and for [files in the program](../../guide/src/modules-and-workspaces.md#files-in-the-program). *Today* describes Finch at `925013a7` and Wisps at `4a972b9`.

**Different from the text:** a repository with names that differ only in case is refused, also where the disk could hold both. The wrappers did not become one Cargo workspace, because two packages may have local crates of the same name. Cargo resolves each wrapper from the common `finch-rust.lock`, and Finch refuses a crate that the file does not have. A project whose Rust code is all its own needs no such file, so existing projects still build. `finch fetch` warns about links, submodules and Git LFS files, and a package that needs one fails later with the message for a missing file.

**Changed since it was written:** the linker drops unused code now, on macOS and on Linux. A section that the code names by a symbol stays, so it needs no mark. A test looks for it in a program linked that way. Linux x64 programs run here in Colima with Rosetta, which is enough for step B.1.

**Different in Part B:** the build asks the compiled program which packed folders it names, so a folder of a library that the program does not use is not read, packed or listed. `finch test` packs files too and does not list them. A folder in `[files]` cannot be a link itself or be spelled differently on disk. `openFile` answers `.unsupported`, since there is no file to open.

The two parts do not need each other. **Part A** is about packages, **Part B** about files. Accept either alone.

## Summary

**A. A project can use packages from a git repository, by exact commit.** The repository is named once, and any number of packages come from it. `finch.lock` holds a hash of the contents. Building never changes either file.

```toml
[sources.wisps]
git = "https://example.org/wisps"
rev = "4a972b9bc5f3e2f77ebcda63b46ab100fb196f77"

[dependencies]
wisp = { from = "wisps" }
wisp_orm = { from = "wisps" }
```

**B. A package can name folders whose files go into the program.** Each becomes a module that hands out an `fs.Root`, the type that a folder on disk already has.

```toml
[files]
pages = "public"
```

```finch,ignore
delivery.StaticFiles.from(pages.root(), at: "/public")
```

Neither changes the language. Both build on what is there: Finch already resolves the packages of another workspace, and `fs.Root` already has two kinds of storage. No registry is proposed.

## Motivation

**Nobody else can build a project made by `wisp new`.** It writes the full path of a checkout into `finch.toml` (`starting.finch:38` (`crates/wisp_cli/src/starting.finch` in `finch-wisps`)), as in `wisp = { path = "/Users/me/src/wisps/crates/wisp" }`. A colleague, a container and CI all need that second checkout, at that place and at the right commit. Nothing notes which commit that was. The other spellings are refused:

```text
wisp = "0.1.0"
error: third-party registry dependencies are deferred: `wisp = "0.1.0"` in `today` (…) cannot be fetched from a registry yet; …

wisp = { git = "https://example.org/wisps", rev = "90d5b11" }
data did not match any variant of untagged enum PkgDependencySpec
```

And `{ path = "…/wisp", version = "99.0.0", features = ["none"] }` is accepted, although wisp is 0.1.0 and Finch has no features. Small programs for this and three more faults are in `finch-issues/rust-parts` (`finch-issues/rust-parts/README.md` in `finch-wisps`).

**A program alone does not start.** The starter reads `public` from the current folder. Copied elsewhere, the finished program says "cannot open the folder with public files: not found". Folio has `--assets` for this and roost `--files`, both with a default that is right only in the root of the repository (`apps/folio/src/main.finch:33`, `apps/roost/src/main.finch:17`). A new program with an old folder beside it starts, and is wrong.

**Finch wants the first part already.** Its [comparison of build tools](../language-and-build-comparison.md) recommends an immutable git revision, a `finch.lock`, stable locks for Rust wrappers, and a registry only later. Part A is that plan with the details decided. No RFC in the Finch repository, open or closed, covers either part.

# Part A: packages from elsewhere

## Guide-level explanation

```sh
finch add wisp wisp_orm --git https://example.org/wisps   # the newest commit of the main branch
finch add wisp --git https://example.org/wisps --tag v0.3 # or that of a tag
finch fetch            # download what finch.toml names, and write finch.lock
finch build            # downloads only what finch.lock names, and never writes it
finch build --offline  # downloads nothing
finch update wisps     # a newer commit
```

`add` and `update` write the full commit into `finch.toml`, with the tag as a comment. `add` also writes the repositories that the new packages need themselves. The tag means nothing afterwards, so moving it changes nothing.

`wisp new birds` writes the starter and then does what `finch add` does. Commit `finch.toml` and `finch.lock`. A colleague runs `finch build`, and CI does the same.

Drafts of three messages. The first is for whoever changes `rev` by hand and forgets the rest. The second is about [repositories that a package brings](#reference-level-explanation). The third is there because a Rust part runs foreign code while it is built, so the project has to allow it:

```text
error: finch.lock has no entry for `wisps` at 4a972b9bc5f3
  = help: run `finch fetch`, then commit finch.lock

error: `birdsong` (../birdsong) uses `html` from https://example.org/html, which this project does not name
  = help: birdsong itself was written with this commit. To use it here, add to finch.toml:
          [sources.html]
          git = "https://example.org/html"
          rev = "7c1f0e4b9a52d8836e0d4f7715c2ab90e36d1f48"

error: `wisp_rtc` from `wisps` builds Rust code, which can do anything on this machine
  = help: if you trust it, add `rust = ["wisp_rtc"]` to [sources.wisps]
```

**To change a library and a program together**, put `finch.local.toml` beside `finch.toml`, with `path = "../wisps"` under `[sources.wisps]`. `finch new` adds the file to `.gitignore`, so CI never has it. Every build says that it is used, and the lock does not change.

## Reference-level explanation

**Sources.** A `[sources.<name>]` has `git` and `rev`, and may have `rust`. `rev` is a full commit, never a branch, a tag or a short hash. `git` is an `https`, `ssh` or `file` address without a password; signing in is left to the user's `git`. `{ from = "<name>" }` works wherever `path` does, also in `[workspace.dependencies]`. `version` and `features` become errors on every Finch dependency until they mean something.

**Finding a package.** The key is the `[package] name`. Finch reads the `finch.toml` at the root of the repository: the package itself, or its `members`. It does not search the tree.

**Paths inside a fetched repository** mean what they mean there, and so does `workspace = true`. This needs nothing new: `GraphLoader` in [`workspace.rs`](../../crates/finch-pkg/src/workspace.rs) knows a package by its real folder and finds the workspace that owns it. So all of `wisp`'s crates that name each other by path come from the one fetched copy, once. Two rules are new:

- **No path may lead out of the repository.** This holds for `path` in dependencies, members, `[rust.*]`, `adapter` and `[files]`, and absolute paths are refused. Today a package can name any folder of the machine.
- **The search for a workspace stops at the root of the repository**, and does not go on into the folders of the user.

**The project being built names every repository**, so a program has one commit of each. In a workspace, that is the `[sources]` at its root. The `[sources]` of any other package say only which address its `from` means, and which commit it was written with. This holds for fetched packages and for a local one used by `path`: the lock, `rust` and `finch.local.toml` of such a package do not count either. If the project does not name an address, the build stops with the second message above, which lists all commits if packages disagree. If it names another commit than a package does, the project's is used, and `finch build -v` says so. A repository is known by its address, without a final `/` or `.git`. If a fork brings the same package twice, today's `duplicate package name` stops the build.

**The lock.** One entry for each repository that is used, sorted by address:

```toml
[[source]]
git = "https://example.org/wisps"
rev = "4a972b9bc5f3e2f77ebcda63b46ab100fb196f77"
sha256 = "c973e60c02a6fc0dfecfdd95fa3fb6bc2bc48813318009c06e298e88d05a8a8c"
```

The commits already fix what is built. The hash is there because git names commits by SHA-1, and so that a mirror or a copied folder can be checked without git. It covers path, executable bit and bytes of each file, as stored in git. An archive would not do: `export-subst` changes files while packing, and packing itself changes with the version of git.

**Fetching** uses the installed `git`, asks for that one commit without history, and falls back to a full fetch. Files are written from git's own objects, so no filter, hook or line-ending setting applies. Symbolic links count for the hash and are not created. Submodules and Git LFS are not followed; a package that needs them fails with that reason. The copy is written beside its final place, checked, and then renamed to `~/.finch/sources/<sha256>/`, read-only. Two builds may do this at once.

`add` and `update` also check that the commit belongs to a branch or tag of that repository. GitHub serves commits of any fork under the address of the original, so a commit alone does not say who wrote it.

**Rust parts.** The path in `[rust.rtc]` is inside the fetched copy, and Cargo builds it in the project's own `.finch-cache`. Three things have to change:

- **A lock.** Each wrapper is a Cargo project of its own without a lasting lock, and [the wrapper build](../../crates/finch-bindgen/src/rust_lock.rs) goes online if offline fails. Finch's comparison found two versions of one crate that way. The wrappers become one Cargo workspace, its lock is kept in the project as `finch-rust.lock`, `finch fetch` fills Cargo's cache, and `finch build` runs Cargo with `--locked`.
- **Names private to a package.** Two packages that both have `[rust.native]` do not link today: ``conflicting `[rust.native]` imports in one program. Use distinct aliases``. Nobody can do that in two fetched libraries. The name of a wrapper must contain that of its package.
- **Permission**, as shown above. It also holds for `finch check` and the editor. It is for one package, and also needed if another library brought it in.

**Trust.** Finch packages have no build scripts, so fetching and checking one runs none of its code. Running the program does, of course. A changed hash is always an error, never a question. Who may be trusted stays the decision of the user, and a review of `rev` is a diff between two commits.

## Drawbacks of Part A

- No version ranges. A fix deep down reaches a program only when somebody writes a new commit.
- A project lists repositories that it uses only through others, and settles their common commit. With many libraries this gets tiresome, and that is the time for a registry.
- One name for one package in the whole program. `html` is a likely clash. The error names both places, but only a rename helps.
- If the repository is gone and no copy is left, a new machine cannot build. It also needs `git`.

# Part B: programs that ship as one file

## Guide-level explanation

`[files]` in `finch.toml` names folders of the package. `pages = "public"` makes a module `birds.pages` in the package `birds`:

```finch,ignore
import birds.pages
import fs
import process

pub func files() -> Result<fs.Root, fs.FsError> {
    if let folder = process.envVar("APP_FILES") { return fs.openRoot(folder) }
    return .ok(pages.root())
}
```

Without `APP_FILES`, the program uses the files it was built with, wherever it runs. While working on the pages, start it with `APP_FILES=public`. Then a changed style is there at the next request, without a build. **The choice is a line in the program**, not a difference between debug and release.

All of `fs.Root` works: `readBytes`, `readString`, `readChunks`, `readDir`. So templates, migrations in SQL and texts of letters fit as well as styles. `StaticFiles` needs no change, since it takes any `fs.Root` through `from`. `wisp new` can carry the starter in this way and needs no checkout to copy from.

## Reference-level explanation

**The module.** The build tool makes it, with one function, `pub func root() -> fs.Root`. It cannot fail, since missing files would have stopped the build. It is below the package's own module, as a folder in `src` would be, so two packages can both have `pages`. A folder `src/pages` as well is an error. A file run by `finchc` has no manifest and so no `[files]`.

**What goes in.** Every regular file below the folder, by its path with `/`. The folder must exist, contain a file and be inside the package. A symbolic link in it is an error, as `fs.Root` follows none. Names that begin with a dot are left out, such as `.DS_Store` and `.env`. No times and no owners are kept, so the same files give the same program.

**Everything else goes in, also a `config.json` with a password.** The build cannot know what is secret, and whoever has the program can read its files. `StaticFiles` would send that one to anybody who asks. So keep in the folder only what everybody may see. To help somebody notice, a build that packs prints, without `-v`, each file that was not in the last one, and what it left out. In CI that is every file. A draft:

```text
     Packing birds.pages from public: 3 files, 1.0 MB
             new: config.json
             left out: .DS_Store
```

**`fs.Root`** gets a third storage beside `native` and `memory` in [`root.finch`](../../stdlib/fs/root.finch). It holds only where the sorted table of names is. Tasks share it without a lock. Writing answers `.unsupported`. The rules for names are those of `relativeName`, so `..` is refused here too. `readBytes` copies the file, as it does now from memory. `readChunks` needs no more than 16 KiB at a time.

**In the program.** Names and bytes are a read-only section of an object file of their own, which the system loads page by page when they are read. They are not Finch source. There is no size limit, since the build prints the size. The section has to be written for each of Finch's three platforms: Mach-O on macOS arm64, ELF on Linux arm64 and Linux x64.

**Changed files.** The names and contents become part of the key of the linked program, not of the source. [`fingerprint::binary`](../../crates/finch-pkg/src/linker/fingerprint.rs) already does that for native archives. But [`build_binary`](../../crates/finch-pkg/src/linker.rs) then compiles all Finch code again, so it also has to keep its object file and only link. A changed style costs a link.

What people can do today, on an Apple M5 Max in debug builds. The first four rows are one run each and include running the program:

| How | Time | Program |
| --- | ---: | --- |
| Small program, no file | 0.22 s | 11.4 MB |
| 1 MB of script as a text literal in generated Finch | 0.24 s | + 1.0 MB |
| The same as Base64 in a text literal | 0.29 s | + 1.4 MB |
| **100 KB** as a `[UInt8]` literal | 0.90 s | + 2.8 MB |
| The starter, after a changed style that a Rust crate carries (three runs) | 2.0 to 2.2 s | |

So generated text is cheap today, and generated bytes are not. Either way, somebody has to generate it again after each change. Putting the 1 MB into an object file and linking a tiny C program with it took 0.05 s, on macOS only.

## Drawbacks of Part B

- A secret that lies in the folder is in every copy of the program. The list in the build's output helps only if somebody reads it.
- The program grows by its files, and each running copy of an old version keeps the old ones.
- Finch runs no other tools. If `elm.js` is made by another program and was forgotten, the build puts in the folder without it. A test should ask for the files a page needs.

# Both parts

## Rationale and alternatives

- **Do nothing.** A git submodule and `path` pin a commit today, and generated text carries files. Both work, and each user has to invent them. `wisp` stays usable only in its own workspace.
- **A library instead.** `wisp` could write a script that clones. But two libraries with such scripts do not know of each other, and only the build can refuse a path that leads outside.
- **`git` and `rev` on each dependency**, as in Cargo. Seven lines with one commit in a new wisp project, and an update that forgets one gives two copies.
- **Fetch what a package names, without asking.** Shorter, but then two packages can disagree, and an address nobody here has seen comes into the build.
- **Branches and tags in `finch.toml`.** Then the lock decides what is built, and a library without one means something else each day.
- **A registry now.** It needs names that belong to somebody, versions that mean something, a rule to choose among them, and people who run it and remove malware. There are perhaps a dozen packages. `from` and the hash stay right when one comes; `wisp = "0.3"` stays refused until then.
- **`fs.embed("public")` in the source.** The checker would have to read files, and the build would have to check the source to know what it depends on. A manifest says it before anything is compiled, and shows it to whoever reviews a package.
- **From disk in debug builds, by itself.** Then tests in debug never see the packed files, and paths depend on where the program was started.

## Prior art

| System | What it does | What they regret, and what it teaches |
| --- | --- | --- |
| **Go modules** | Hashes of all dependencies in [`go.sum`](https://go.dev/ref/mod#go-sum-files). A commit [must belong to a branch or tag](https://go.dev/ref/mod#pseudo-versions), against "unapproved changes or pull requests" | Building changed `go.mod` until 1.15; [since 1.16 it is an error](https://go.dev/ref/mod#go-mod-file-updates). Local `replace` lines "ultimately shouldn't be checked in", hence [`go.work`](https://go.googlesource.com/proposal/+/master/design/45713-workspace.md). We begin where they arrived |
| **Go embed** | [`embed.FS`](https://pkg.go.dev/embed) is an `fs.FS`, like a folder. Nothing outside the module, no links | The model for Part B. Files with a dot or `_` were [left out silently](https://github.com/golang/go/issues/43854), so `all:` came in 1.18. Times [are zero](https://github.com/golang/go/issues/46935), so its file server sends no `Last-Modified`. `StaticFiles` uses a hash and has no such problem |
| **Cargo** | [Searches the whole tree](https://doc.rust-lang.org/cargo/reference/specifying-dependencies.html#specifying-dependencies-from-git-repositories) for a package; branch, tag or commit; follows submodules | [Whole histories and submodules](https://github.com/rust-lang/cargo/issues/7987) make it slow. We fetch one commit without them |
| **rust-embed, include_dir** | rust-embed reads the disk [in debug](https://docs.rs/crate/rust-embed/latest), from where the program runs, and packs in release, from where `Cargo.toml` is | Two behaviours, and a feature `debug-embed` to end them. `include_dir` [expands to code](https://docs.rs/include_dir/latest/include_dir/): 5 s and 730 MB of memory for a large folder. So: data, not source |
| **SwiftPM** | Exact commits are allowed, but a package with a version [cannot depend on one](https://forums.swift.org/t/swiftpm-must-relax-its-versioning-requirements-for-dependencies/63969) | Two classes of dependency block each other. We have one. Resources are [a folder beside the program](https://forums.swift.org/t/swiftpm-for-executable-binary-file-cant-find-any-resource-after-swift-build/49449), which people forget to copy. `embedInCode` makes [a Swift array](https://forums.swift.org/t/binary-inclusion-embed-in-swift/78804), hard on the compiler |
| **Zig** | An address and a [hash of the contents](https://github.com/ziglang/zig/blob/0.15.2/doc/build.zig.zon.md) in one file | The hash is what counts, the address only a place to look. But whoever changes the address must remember to delete the hash. A tool should write both |
| **Deno, JSR** | Began with addresses in the source, now has a registry | [Their own account](https://deno.com/blog/http-imports): copies of one library, and hosts that vanish. So each address stands once, and a registry can follow. `deno compile` [packs files](https://docs.deno.com/runtime/reference/cli/compile/) that are read by path |
| **Gradle, Maven** | Gradle checks hashes [if a file with them exists](https://developer.android.com/build/dependency-verification) | An extra that must be turned on and kept up. Ours is not optional. Files in a jar [are no `File`](https://docs.spring.io/spring-framework/reference/core/resources.html), so code works in the editor and fails in the jar. One type for both avoids that |
| **Mix, Hex** | Git with [`subdir`, `sparse` and `override`](https://mix.hexdocs.pm/Mix.Tasks.Deps.html) for each package | [Hex refuses packages](https://hex.pm/docs/publish) that depend on git. A later registry has to decide this early |
| **Bundler** | [`git "…" do gem … end`](https://guides.rubygems.org/git/): one repository, many gems. A local copy by a setting outside the `Gemfile` | The model for `[sources]` and `finch.local.toml`. Hashes came only [in 2.6](https://bundler.io/blog/2024/12/19/bundler-v2-6.html), by choice |
| **pnpm** | Since version 10, scripts of dependencies [run only if allowed](https://socket.dev/blog/pnpm-10-0-0-blocks-lifecycle-scripts-by-default) | The default was changed after years of attacks *(from memory)*. The model for `rust = […]` |

Two more facts shaped Part A. In January 2023 [the hashes of GitHub's archives changed](https://blog.bazel.build/2023/02/15/github-archive-checksum.html) with a new git, and builds stopped everywhere. And commits of a fork [can be fetched from the original](https://www.chainguard.dev/unchained/what-the-fork-imposter-commits-in-github-actions-and-ci-cd).

**Where the code goes.** All of it is in Finch: the build tool, and the third storage in `fs`. By the three questions (`crates/wisp/rfcs/README.md` in `finch-wisps`): programs of every kind want it, packing and hashing have one right behaviour, and only the toolchain can do it. `wisp` changes `wisp new`, and its starter takes an `fs.Root` instead of a folder's name. Which files a program has, how they are made and when it reads from disk stay in the application.

## Verification

- A machine with a filled `~/.finch` and Cargo cache, and no network, builds a wisp project with `wisp_rtc`. **If this fails, Part A is not done.**
- Hostile repositories: paths with `..`, absolute paths, links, two names that differ only in case, an address that begins with `-`, a commit from a fork.
- A local `path` package with `[sources]` of its own: the project names none, the same commit, and another one.
- **On macOS arm64, Linux arm64 and Linux x64**, each on such a machine and also built for from another: a program with packed files, one of them empty and one of 100 MB, runs from an empty folder. Every read test of `fs.Root` gives the same on all three storages. **Part B is not done while one of the three is missing.**
- A changed style links and does not compile. The same files in another folder give the same section. A new file and one with a dot appear in the build's output.

## Plan

**Part A**
1. *Done.* Refuse `version` and `features` on Finch dependencies. Make the names of Rust wrappers private to a package. Both are useful alone.
2. *Done.* `[sources]`, `from`, `finch fetch`, the lock and `--offline`, for packages without Rust. `wisp new` can use it. The [guide](../../guide/src/modules-and-workspaces.md#packages-from-a-git-repository) describes the result.
3. *Done.* Rust parts: permission, `finch-rust.lock` and `--locked`.
4. *Done.* `finch add` and `finch update`, then `finch.local.toml`.

**Part B**
1. *Done* on macOS arm64, Linux arm64 and Linux x64 (Rosetta). [`packed.rs`](../../crates/finch-codegen/src/packed.rs) writes the section for each platform from any host. The program has a constant list with the symbol of each section that its code uses, so the linker keeps them without a mark, and drops the others. `main` gives the runtime the list, and Finch has only an index into it. A program with a file of 100 MB takes no memory for it until it reads it. Not tried: linking for another platform, which needs a linker for it.
2. *Done.* `[files]`, the module, the third storage and the list of new files. One [test](../../crates/finch-pkg/tests/packed_files.rs) reads the same folder on disk, in memory and packed, and compares every answer.
3. *Done.* Keep the object file and only link, after a changed Rust part and after a changed file.

## Unresolved questions

1. **Exact commits only, no branches or tags in the manifest?** Recommended: yes.
2. **Must the project name every repository, also those that only its packages use?** Recommended: yes. It gives one commit of each, and nothing is fetched from an address that the project does not show.
3. **Must a project allow each package that builds Rust?** Recommended: yes, from the first version, since it cannot be added later without breaking builds.
4. **Does `finch build` download what the lock names?** Recommended: yes. The lock was reviewed, and `--offline` forbids it.
5. **Is a packed folder a module made from the manifest, and not a function with a path?** Recommended: yes.
6. **Are names with a leading dot left out, and everything else packed, with new files listed by the build?** Recommended: yes. `.well-known` then needs a route, as it does with `StaticFiles` today.

## Future possibilities

- A registry, with the same hashes in the lock. The compiler that a package needs, in its `[package]`.
- `finch vendor`, which puts the stored copies into the project, for repositories that may vanish.
- `finch install --git`, so that `wisp new` can be had without a checkout or a download page.
- The hash of each packed file, made at build time, so that `StaticFiles` need not hash on every request.
- Large constants that are never copied, as step 3 of [Finch's RFC on constants](0031-declaration-values.md) plans, would let `readBytes` hand out packed bytes without a copy.

## What was checked

- **Run, today's behaviour:** the messages above, except those called drafts. The duplicate package, and the four programs in `finch-issues/rust-parts`.
- **Run, imitating Part A by hand:** one commit of this repository fetched without history (3.8 MB), its 576 files written from git's objects twice with the same hash, and made read-only. The starter outside the workspace, with paths into that copy, builds and passes its four tests. So does a program that uses `roost` from it, with `workspace = true` and the Rust part of `wisp_rtc`, with Cargo offline and a full cache.
- **Run, imitating Part B:** a module `birds.pages` with `root()`, filled from a Rust crate into `fs.MemFs`. `StaticFiles` gives the same status, size and `ETag` for it and for the folder. The starter with it runs from an empty folder. The function `files` above compiles, with `return pages.root()`, since the imitation can fail.
- **Read:** Finch's build tool, `fs.Root` and the guide. The linked pages, several only as search results or summaries: Bazel, Chainguard, pnpm, Hex, Spring, Gradle, Bundler 2.6, `go.work`, both Go issues, the Cargo issue and two of the Swift threads.
- **Not tried on Linux, neither arm64 nor x64:** anything here. The one section that was linked, in the C program, was Mach-O on macOS arm64. ELF was not tried, nor building for another platform.
- **Not tried anywhere:** any change to Finch itself, the lock, a `path` package with `[sources]`, fetching from GitHub or another host, the third storage, a packed section in a real Finch program, and linking without compiling. Maven, and how Zig packs files, were not looked up.
- **Run, the finished Part B** (Apple M5 Max, one run each): a small program builds in 0.12 s and links again in 0.04 s after a changed style. One with a file of 100 MB builds in 0.22 s, uses 7.5 MB of memory if it does not read the file, and reads it in 16 KiB pieces in 0.06 s.
- **Not tried in Part B:** building for another platform than the one at hand, which needs a linker for it.
