//! `finch publish`: check a library the way its users will get it, and then
//! make the tag of the release. Nothing is uploaded: a release is a tag
//! `v0.3.1` of the repository.

use std::path::{Path, PathBuf};
use std::process::Command;

use finch_bindgen::sources::{Asked, LOCK_FILE_NAME, Lock, inside, repository_version};
use finch_bindgen::version::Version;

use crate::AppError;
use crate::api_check;
use crate::edit::failed;
use crate::fetch::{Refs, plain_git, run, write_files};
use crate::manifest::{MANIFEST_FILE_NAME, RawManifest, locate_manifest};
use crate::workspace::WorkspaceError;

/// `finch publish [--check] [--push]`
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PublishArgs {
    /// Only the checks. No tag is made.
    pub check: bool,
    /// Also push the tag to `origin`.
    pub push: bool,
    pub manifest_path: Option<PathBuf>,
}

fn git(root: &Path) -> Command {
    let mut command = plain_git();
    command.arg("-C").arg(root);
    command
}

/// What git printed, without the end of the line.
fn ask(root: &Path, args: &[&str]) -> Result<String, String> {
    let mut command = git(root);
    command.args(args);
    let answer = run(command)?;
    Ok(String::from_utf8_lossy(&answer).trim_end().to_owned())
}

/// The folders that the packages of a repository are made of, from its root:
/// sources, tests, the folders of `[files]` and the Rust parts.
fn package_folders(export: &Path, root: &RawManifest) -> Result<Vec<PathBuf>, AppError> {
    let mut folders = Vec::new();
    let whole = std::fs::canonicalize(export).unwrap_or_else(|_| export.to_path_buf());
    let members = root.workspace.iter().flat_map(|w| w.members.iter());
    let packages = members.map(PathBuf::from).chain([PathBuf::new()]);
    for package in packages {
        let path = export.join(&package).join(MANIFEST_FILE_NAME);
        // The build that follows explains a manifest that is missing or wrong.
        let Ok(manifest) = RawManifest::from_path(&path) else {
            continue;
        };
        if manifest.package.is_none() {
            continue;
        }
        let rust = manifest.rust.values();
        let rust = rust.flat_map(|part| [part.path.clone(), part.adapter.clone()]);
        let named = manifest.files.values().cloned().map(Some).chain(rust);
        let own = ["src", "tests", MANIFEST_FILE_NAME].map(|name| Some(PathBuf::from(name)));
        let named: Vec<PathBuf> = named.flatten().collect();
        // A user gets this repository and nothing beside it.
        for path in &named {
            inside(&whole, &whole.join(&package), path).map_err(|why| {
                failed(format!(
                    "{}: {why}\n  = help: the users of a release get this repository and nothing beside it",
                    package.join(MANIFEST_FILE_NAME).display()
                ))
            })?;
        }
        for folder in own.into_iter().flatten().chain(named) {
            folders.push(normal(&package.join(folder)));
        }
    }
    Ok(folders)
}

/// A path without `.` and `..`, as git writes the paths of its files.
fn normal(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for part in path.components() {
        match part {
            std::path::Component::ParentDir => {
                out.pop();
            }
            std::path::Component::CurDir => {}
            other => out.push(other),
        }
    }
    out
}

/// Checks the commit in the work tree and makes the tag of its version.
/// Nothing is written before the last step.
pub(crate) fn publish(cwd: &Path, args: &PublishArgs) -> Result<(), AppError> {
    let manifest =
        locate_manifest(cwd, args.manifest_path.as_deref()).map_err(WorkspaceError::from)?;
    let start = manifest.parent().unwrap_or(cwd);
    let root = ask(start, &["rev-parse", "--show-toplevel"]).map_err(|_| {
        failed(format!(
            "`{}` is not in a git repository. A release is a tag of one",
            start.display()
        ))
    })?;
    let root = PathBuf::from(root);
    let head = ask(&root, &["rev-parse", "HEAD"])
        .map_err(|_| failed("the repository has no commit yet. A release is a commit"))?;

    // 1. A release is a commit, so everything has to be in it.
    let changes = ask(&root, &["status", "--porcelain"]).map_err(failed)?;
    if !changes.is_empty() {
        let some: Vec<&str> = changes.lines().take(8).collect();
        return Err(failed(format!(
            "the work tree has changes that are not committed:\n{}\n  = help: commit them or put them away. A release is a commit",
            some.join("\n")
        )));
    }

    // 2. One version for the repository, higher than every release before it.
    let root_manifest = root.join(MANIFEST_FILE_NAME);
    if !root_manifest.is_file() {
        return Err(failed(format!(
            "there is no finch.toml in `{}`, the root of the repository\n  = help: users find a package in the root or among the members of the workspace there",
            root.display()
        )));
    }
    let version = repository_version(&root).map_err(failed)?.ok_or_else(|| {
        failed("the finch.toml in the root of the repository names no version\n  = help: write `version` in `[package]`, or in `[workspace]` if the root is a workspace")
    })?;
    let version = Version::parse(&version).map_err(failed)?;
    let tag = version.tag();
    let merged = ask(&root, &["tag", "--merged", "HEAD"]).map_err(failed)?;
    let before = merged.lines().filter_map(Version::of_tag).max();
    let all = ask(&root, &["tag", "--list"]).map_err(failed)?;
    let taken = |place: &str| {
        failed(format!(
            "the tag {tag} exists {place}. A release is never changed\n  = help: write the next version in finch.toml and commit"
        ))
    };
    if all.lines().any(|its| its == tag) {
        return Err(taken("in this repository"));
    }
    if let Some(before) = before.as_ref().filter(|before| **before >= version) {
        return Err(failed(format!(
            "{version} is not higher than {before}, a release that this commit comes after\n  = help: write the next version in finch.toml and commit"
        )));
    }
    let remotes = ask(&root, &["remote"]).map_err(failed)?;
    let has_origin = remotes.lines().any(|name| name == "origin");
    if has_origin {
        let name = format!("refs/tags/{tag}");
        match ask(&root, &["ls-remote", "--tags", "origin", &name]) {
            Ok(found) if !found.is_empty() => return Err(taken("at `origin`")),
            Ok(_) => {}
            Err(error) if args.push => {
                return Err(failed(format!("cannot ask `origin`\n{error}")));
            }
            Err(_) => eprintln!(
                "warning: cannot ask `origin` whether the tag {tag} exists there. Check before you push it"
            ),
        }
    } else if args.push {
        return Err(failed(
            "this repository has no remote `origin` to push the tag to",
        ));
    }

    // 3 and 4. What the library asks of others means the same for every user.
    let manifest = RawManifest::from_path(&root_manifest).map_err(WorkspaceError::from)?;
    let lock = Lock::read(&root).map_err(failed)?;
    for (name, spec) in &manifest.sources {
        if let Some(other) = &spec.replaces {
            return Err(failed(format!(
                "`[sources.{name}]` has `replaces`, which counts only in the project that is built\n  = note: the users of this library would get {other} itself\n  = help: name a release of {other} that has what this library needs, or publish the package of `{name}` under a name of its own"
            )));
        }
        let locked = lock.entry(spec);
        match &spec.asked {
            Asked::Branch(branch) => {
                let release = Refs::ask(spec).ok().and_then(|refs| refs.newest_release());
                let line = match (release, locked) {
                    (Some(release), _) => format!("version = \"{release}\""),
                    (None, Some(locked)) => format!("rev = \"{}\"", locked.rev),
                    (None, None) => "the `rev` of a commit".to_owned(),
                };
                return Err(failed(format!(
                    "`[sources.{name}]` names the branch {branch}, which is another commit for each user of this library\n  = note: the {LOCK_FILE_NAME} of a library does not count for its users\n  = help: a branch is for the time before a release. Write {line} in its place, and run `finch fetch`"
                )));
            }
            Asked::Rev(_) => eprintln!(
                "note: `[sources.{name}]` names a commit. A project that uses this library with a release of {name} is told so"
            ),
            Asked::Archive => eprintln!(
                "note: `[sources.{name}]` names an archive. A project that uses this library has to name the same archive, or one that `replaces` it"
            ),
            Asked::Version(_) | Asked::Tag(_) => {}
        }
        if locked.is_none() {
            return Err(failed(format!(
                "{LOCK_FILE_NAME} has no entry for `{name}` at {}\n  = help: run `finch fetch`, and commit {LOCK_FILE_NAME}",
                spec.asked
            )));
        }
    }

    // 5. The files as `finch fetch` writes them for a user, in an empty folder.
    let work = tempfile::tempdir().map_err(|e| failed(format!("cannot make a folder: {e}")))?;
    let export = work.path().join("release");
    let objects = ask(&root, &["rev-parse", "--absolute-git-dir"]).map_err(failed)?;
    let (_, left_out) = write_files(Path::new(&objects), &head, &export).map_err(failed)?;
    // Only what a package is made of matters. A linked README does not.
    let needed = package_folders(&export, &manifest)?;
    let is_needed = |path: &str| {
        needed
            .iter()
            .any(|folder| Path::new(path).starts_with(folder))
    };
    let list = |needed: bool| -> Vec<String> {
        let paths = left_out
            .paths()
            .filter(|(path, _)| is_needed(path) == needed);
        paths
            .map(|(path, what)| format!("{path} ({what})"))
            .collect()
    };
    let (missing, other) = (list(true), list(false));
    if !missing.is_empty() {
        return Err(failed(format!(
            "a package has parts that Finch does not copy for the users of a library: {}\n  = help: put the files themselves into the repository",
            missing.join(", ")
        )));
    }
    if !other.is_empty() {
        eprintln!(
            "note: users of this release do not get {}. No package has them among its sources",
            other.join(", ")
        );
    }
    eprintln!("    Checking {version} as its users get it");
    let finch = std::env::current_exe().map_err(|e| failed(format!("cannot find `finch`: {e}")))?;
    for command in ["build", "test", "lint"] {
        let mut check = Command::new(&finch);
        check.arg(command).arg("--offline").current_dir(&export);
        if manifest.workspace.is_some() {
            check.arg("--workspace");
        }
        let status = check
            .status()
            .map_err(|e| failed(format!("cannot start `finch {command}`: {e}")))?;
        if !status.success() {
            return Err(failed(format!(
                "`finch {command}` fails for the files of the commit, as a user gets them\n  = note: they were checked in an empty folder, without the files that git ignores and without {}",
                finch_bindgen::sources::LOCAL_FILE_NAME
            )));
        }
    }

    // 6. What the version says about the release before.
    if let Some(before) = &before {
        let was = work.path().join("before");
        let commit = format!("{}^{{commit}}", before.tag());
        let commit = ask(&root, &["rev-parse", &commit]).map_err(failed)?;
        match write_files(Path::new(&objects), &commit, &was) {
            Ok(_) => api_check::check(&finch, &was, &export, before, &version).map_err(failed)?,
            Err(why) => {
                eprintln!("note: the public declarations are not compared with {before}: {why}")
            }
        }
    }

    // 7. The tag.
    if args.check {
        eprintln!("     Checked {version}. `finch publish` makes the tag {tag}");
        return Ok(());
    }
    let message = format!("Release {version}");
    ask(
        &root,
        &["tag", "--annotate", &tag, "--message", &message, &head],
    )
    .map_err(|error| failed(format!("cannot make the tag {tag}\n{error}")))?;
    eprintln!("      Tagged {tag}");
    if args.push {
        let name = format!("refs/tags/{tag}");
        ask(&root, &["push", "origin", &name])
            .map_err(|error| failed(format!("cannot push the tag {tag}\n{error}")))?;
        eprintln!("      Pushed {tag} to `origin`");
    } else if has_origin {
        eprintln!(
            "        Next `git push origin {tag}` publishes it. A tag that is public is never changed"
        );
    } else {
        eprintln!("        Next whoever can read this repository can use {version}");
    }
    Ok(())
}
