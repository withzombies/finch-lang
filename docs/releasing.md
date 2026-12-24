# Releasing the Finch toolchain

A maintainer starts a release by pushing a stable **version tag** on the
tested commit. Use a single spelling for a release. `1.0`, `v1.0`, `1.0.0`
and `v1.0.0` all build tools reporting `1.0.0`. Later versions follow
the same rule. A branch push, pull request, manual workflow run or
prerelease tag cannot publish a stable release.

## Before tagging

1. Review the [1.0 readiness checks](release-readiness.md). Confirm that
   the commit is the one you intend to ship and its complete toolchain
   workflow passed on all three hosts.
2. Run `python3 -I scripts/test-release.py`. To rehearse the release on
   a single host, run the following from the repository root. The
   separate build directory keeps these binaries off your usual PATH.

```sh
(
    set -eu
    export FINCH_RELEASE_VERSION="$(python3 -I scripts/release.py version 1.0)"
    export CARGO_TARGET_DIR="$PWD/target/rehearsal"
    cargo build --release --locked -p finch-pkg -p finchc -p finch-lsp -p finch-rt
    ./scripts/package-finch.sh "$CARGO_TARGET_DIR/release" "$CARGO_TARGET_DIR/dist"
    for archive in "$CARGO_TARGET_DIR"/dist/*.tar.gz; do
        ./scripts/test-finch-package.sh "$archive"
    done
)
```

The version environment variable changes the CLI banners, language
server, compiler metadata and package cache identity together. Ordinary
local builds use the Cargo workspace version. A project created by
`finch new` has its own version.

Build the four packages with one command, as above. The tools accept only
a runtime from the same sources, and the package test compiles programs
with the packaged files. Local edits are fine, because the stamp comes from
the files and not from the commit. `finchc --version --verbose` prints it.

## What happens on GitHub

The [toolchain workflow](../.github/workflows/toolchains.yml) rebuilds
the tagged commit on macOS arm64, Linux arm64 and Linux x64. Each
runner checks the package in a clean environment, including the reported
versions of `finch`, `finchc` and `finch-lsp`. The release job waits for
every native job and all Miri and Kani jobs. Only the final job has
permission to write a release.

It downloads the artifacts from that run, verifies exactly three
archives and three SHA-256 files, and resolves the tag again to check
it still points to the tested commit. The GitHub CLI
[stages the files on a draft](https://cli.github.com/manual/gh_release_create)
and publishes the release with generated notes. Nothing is rebuilt during
publication. Check the six assets on the release and follow the
[installation instructions](../guide/src/getting-started.md#installing-a-tested-toolchain).

If a check fails, inspect the failed job and reproduce it on the matching
host. A failed upload may leave an unpublished draft. Inspect it before
retrying. The workflow never overwrites an existing release or moves a tag.
To check a directory of downloaded assets locally, run
`python3 -I scripts/release.py verify PATH_TO_FILES`.
