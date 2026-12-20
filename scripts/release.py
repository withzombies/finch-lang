"""Publish the same three native archives that passed the toolchain workflow."""

import hashlib
import os
from pathlib import Path
import re
import subprocess
import sys

PLATFORMS = ("macos-arm64", "linux-arm64", "linux-x64")


def version(tag):
    """Use one version for the three CLI banners, package metadata and caches."""
    match = re.fullmatch(r"v?(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)(?:\.(0|[1-9][0-9]*))?", tag)
    if not match:
        raise ValueError(f"Expected a stable Finch version tag, got {tag!r}")
    return ".".join(match.groups("0"))


def assets(path):
    """Refuse incomplete, unexpected or mismatched files before creating a release."""
    expected = []
    for host in PLATFORMS:
        archive = path / f"finch-{host}.tar.gz"
        checksum = path / f"{archive.name}.sha256"
        expected.extend((archive, checksum))
    if set(path.iterdir()) != set(expected):
        raise ValueError("Expected one archive and one checksum per Finch platform")
    for item in expected:
        if item.is_symlink() or not item.is_file() or item.stat().st_size == 0:
            raise ValueError(f"Missing or invalid asset {item.name}")
    for archive, checksum in zip(expected[::2], expected[1::2]):
        digest = hashlib.sha256(archive.read_bytes()).hexdigest()
        if checksum.read_bytes() != f"{digest}  {archive.name}\n".encode("ascii"):
            raise ValueError(f"Checksum mismatch for {archive.name}")
    return expected


def publish(path):
    ref = os.environ["GITHUB_REF"]
    if os.environ["GITHUB_EVENT_NAME"] != "push" or not ref.startswith("refs/tags/"):
        raise ValueError("Only a tag push may publish a release")
    tag = ref.removeprefix("refs/tags/")
    release_version = version(tag)
    files = assets(path)
    repo = os.environ["GITHUB_REPOSITORY"]
    # Resolve both annotated and lightweight tags back to a commit. A tag
    # could have moved while the native and safety suites were running.
    commit = subprocess.check_output(
        ["gh", "api", f"repos/{repo}/commits/tags/{tag}", "--jq", ".sha"], text=True
    ).strip()
    if commit != os.environ["GITHUB_SHA"]:
        raise ValueError(f"Tag {tag} no longer names the tested commit")
    # gh stages the files on a draft before publishing. Never create a tag
    # on the default branch or replace an existing release on a rerun.
    subprocess.run([
        "gh", "release", "create", tag, "--repo", repo, "--verify-tag",
        "--title", f"Finch {release_version}", "--generate-notes",
        "--notes", "Download the archive for your platform and its matching SHA-256 file. "
        f"[Installation instructions](https://github.com/{repo}/blob/{tag}/guide/src/getting-started.md#installing-a-tested-toolchain)",
        *map(str, files),
    ], check=True)


if __name__ == "__main__":
    try:
        if len(sys.argv) == 3 and sys.argv[1] == "version":
            print(version(sys.argv[2]))
        elif len(sys.argv) == 3 and sys.argv[1] == "verify":
            for asset in assets(Path(sys.argv[2])):
                print(asset.name)
        elif len(sys.argv) == 3 and sys.argv[1] == "publish":
            publish(Path(sys.argv[2]))
        else:
            sys.exit("Usage: release.py version TAG | verify DIRECTORY | publish DIRECTORY")
    except (KeyError, ValueError, OSError, subprocess.CalledProcessError) as error:
        sys.exit(f"Finch release stopped: {error}")
