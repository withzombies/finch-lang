//! Packages from git repositories: the `[sources]` table, `finch.lock`, the
//! store under `~/.finch/sources` and finding a package in a stored copy.
//!
//! The build tool and the editor share this module. Nothing here uses the
//! network or runs a program. Downloading is in `finch-pkg`.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::manifest::is_valid_package_name;

/// The file beside the project's `finch.toml` that holds the hashes.
pub const LOCK_FILE_NAME: &str = "finch.lock";

/// The file beside it that puts a folder in place of a repository, on one machine.
pub const LOCAL_FILE_NAME: &str = "finch.local.toml";

/// One repository, by exact commit: `[sources.<name>]`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SourceSpec {
    /// An `https`, `ssh` or `file` address.
    pub git: String,
    /// The full hash of a commit.
    pub rev: String,
    /// Packages in it that may build Rust code. Only the entry of the project
    /// being built counts.
    #[serde(default)]
    pub rust: Vec<String>,
}

/// The `[sources]` table of one manifest, by the name that `from` uses.
pub type SourceTable = BTreeMap<String, SourceSpec>;

impl SourceSpec {
    /// The address without a final `/` or `.git`. It identifies a repository.
    pub fn address(&self) -> &str {
        let git = self.git.trim_end_matches('/');
        git.strip_suffix(".git").unwrap_or(git)
    }

    /// Checks the address and the commit.
    pub fn validate(&self) -> Result<(), String> {
        validate_address(&self.git)?;
        validate_rev(&self.rev)
    }
}

/// Checks each entry of a `[sources]` table. The error names the entry.
pub fn validate_sources(sources: &SourceTable) -> Result<(), String> {
    for (name, spec) in sources {
        if !is_valid_package_name(name) {
            return Err(format!(
                "`[sources.{name}]`: a name has only ASCII letters, digits, `_` and `-`, and does not start with a digit or `-`"
            ));
        }
        spec.validate()
            .map_err(|reason| format!("`[sources.{name}]`: {reason}"))?;
    }
    Ok(())
}

fn validate_address(git: &str) -> Result<(), String> {
    let known = ["https://", "ssh://", "file://"];
    let Some(rest) = known.iter().find_map(|scheme| git.strip_prefix(scheme)) else {
        return Err(format!(
            "`git = {git:?}` must begin with `https://`, `ssh://` or `file://`"
        ));
    };
    if git.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err("`git` must not contain spaces or control characters".to_owned());
    }
    let host = rest.split('/').next().unwrap_or_default();
    if let Some((user, _)) = host.rsplit_once('@')
        && (user.contains(':') || !git.starts_with("ssh://"))
    {
        // Do not repeat the address here: it may contain a password.
        return Err(
            "`git` must not contain a password or a token. `git` itself signs in, with the credentials that you gave it"
                .to_owned(),
        );
    }
    if host.starts_with('-') || (host.is_empty() && !git.starts_with("file://")) {
        return Err(format!("`git = {git:?}` names no host"));
    }
    Ok(())
}

fn is_lower_hex(text: &str, length: usize) -> bool {
    text.len() == length && text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn validate_rev(rev: &str) -> Result<(), String> {
    if is_lower_hex(rev, 40) {
        return Ok(());
    }
    Err(format!(
        "`rev = {rev:?}` must be the full hash of a commit, 40 digits from `0` to `f`. A branch, a tag or a short hash can mean something else tomorrow. `git rev-parse <name>` prints the hash"
    ))
}

/// The first digits of a commit, for messages.
pub fn short_rev(rev: &str) -> &str {
    rev.get(..12).unwrap_or(rev)
}

/// The contents of `finch.lock`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Lock {
    #[serde(default)]
    source: Vec<LockedSource>,
}

/// One repository that the project uses, with the hash of its files.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LockedSource {
    pub git: String,
    pub rev: String,
    pub sha256: String,
}

impl Lock {
    /// Sorts the entries by address, so that the file does not depend on the
    /// order in which packages were visited.
    pub fn new(mut source: Vec<LockedSource>) -> Self {
        source.sort_by(|a, b| a.git.cmp(&b.git));
        Self { source }
    }

    /// Reads the lock of the project in `root`. A project without one has an empty lock.
    pub fn read(root: &Path) -> Result<Self, String> {
        let path = root.join(LOCK_FILE_NAME);
        let text = match fs::read_to_string(&path) {
            Ok(text) => text,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(error) => return Err(format!("cannot read `{}`: {error}", path.display())),
        };
        Self::parse(&text).map_err(|reason| format!("cannot use `{}`: {reason}", path.display()))
    }

    fn parse(text: &str) -> Result<Self, String> {
        let lock: Self = toml::from_str(text).map_err(|error| error.to_string())?;
        for entry in &lock.source {
            validate_address(&entry.git)?;
            validate_rev(&entry.rev)?;
            // The hash becomes the name of a folder.
            if !is_lower_hex(&entry.sha256, 64) {
                return Err(format!("`sha256 = {:?}` is not a hash", entry.sha256));
            }
        }
        Ok(lock)
    }

    /// The text of the file.
    pub fn to_text(&self) -> String {
        let mut text = "# Written by `finch fetch`. Commit this file.\n".to_owned();
        for LockedSource { git, rev, sha256 } in &self.source {
            // `{:?}` would write escapes that TOML does not have. An address
            // that passed `validate_address` can still contain a quote.
            let git = toml::Value::from(git.as_str());
            text += &format!("\n[[source]]\ngit = {git}\nrev = \"{rev}\"\nsha256 = \"{sha256}\"\n");
        }
        text
    }

    /// The entry of a repository, if it is for this commit.
    pub fn entry(&self, spec: &SourceSpec) -> Option<&LockedSource> {
        let mut entries = self.source.iter();
        entries.find(|entry| entry.git == spec.address() && entry.rev == spec.rev)
    }
}

/// Where the copies of repositories are, each under the hash of its files.
pub fn store() -> Option<PathBuf> {
    let home = std::env::var_os("HOME").filter(|home| !home.is_empty())?;
    Some(PathBuf::from(home).join(".finch/sources"))
}

/// The stored copy with this hash, as a canonical path.
pub fn stored(sha256: &str) -> Option<PathBuf> {
    fs::canonicalize(store()?.join(sha256)).ok()
}

/// The stored copy that contains `path`, which must be canonical. Paths of
/// packages in it, and the search for their workspace, may not lead out of it.
pub fn repository_of(path: &Path) -> Option<PathBuf> {
    let store = fs::canonicalize(store()?).ok()?;
    let copy = path.strip_prefix(&store).ok()?.components().next()?;
    Some(store.join(copy))
}

/// Finds a package in a repository by its name: the package at the root, or a
/// member of the workspace there. Answers with a canonical folder.
pub fn find_package(repository: &Path, name: &str) -> Result<Option<PathBuf>, String> {
    #[derive(Deserialize)]
    struct Manifest {
        package: Option<Package>,
        workspace: Option<Members>,
    }
    #[derive(Deserialize)]
    struct Package {
        name: String,
    }
    #[derive(Deserialize)]
    struct Members {
        #[serde(default)]
        members: Vec<String>,
    }
    // Only names matter here. Whoever loads the package checks the rest.
    let read = |folder: &Path| -> Result<Manifest, String> {
        let path = folder.join("finch.toml");
        let text = fs::read_to_string(&path).map_err(|e| format!("`{}`: {e}", path.display()))?;
        toml::from_str(&text).map_err(|e| format!("`{}`: {e}", path.display()))
    };
    let is_it = |manifest: &Manifest| manifest.package.as_ref().is_some_and(|p| p.name == name);

    if !repository.join("finch.toml").exists() {
        return Err(
            "the repository has no finch.toml in its root, so it has no Finch packages".to_owned(),
        );
    }
    let root = read(repository)?;
    if is_it(&root) {
        return Ok(Some(repository.to_path_buf()));
    }
    for member in root.workspace.map(|w| w.members).unwrap_or_default() {
        let folder = inside(repository, repository, Path::new(&member))?;
        if is_it(&read(&folder)?) {
            return Ok(Some(folder));
        }
    }
    Ok(None)
}

/// Joins a path from a manifest in `folder` and refuses one that leads out of `repository`.
pub fn inside(repository: &Path, folder: &Path, path: &Path) -> Result<PathBuf, String> {
    // Stored copies have no links, so `..` can be resolved without the disk.
    // That also gives a missing folder the right message later.
    let mut joined = PathBuf::new();
    for part in folder.join(path).components() {
        match part {
            Component::ParentDir => {
                joined.pop();
            }
            Component::CurDir => {}
            other => joined.push(other),
        }
    }
    let resolved = fs::canonicalize(&joined).unwrap_or(joined);
    if path.is_absolute() || !resolved.starts_with(repository) {
        return Err(format!(
            "the path `{}` leads out of its repository",
            path.display()
        ));
    }
    Ok(resolved)
}

/// Finds packages for `from` without downloading, for an editor.
#[derive(Debug, Clone, Default)]
pub struct StoredSources {
    folders: BTreeMap<String, PathBuf>,
    /// Which packages in each folder may build Rust code.
    rust: BTreeMap<PathBuf, Vec<String>>,
}

impl StoredSources {
    /// The repositories that the project in `root` names and that are in the store.
    pub fn of_project(root: &Path) -> Self {
        let sources = read_sources(&root.join("finch.toml"));
        let lock = Lock::read(root).unwrap_or_default();
        let mut local = read_local(root).unwrap_or_default();
        let mut found = Self::default();
        for (name, spec) in &sources {
            let copy = || stored(&lock.entry(spec)?.sha256);
            let copy = local.remove(name).or_else(copy);
            if let Some(copy) = copy {
                found.rust.insert(copy.clone(), spec.rust.clone());
                found.folders.insert(spec.address().to_owned(), copy);
            }
        }
        found
    }

    /// Whether the editor may ask Cargo about the Rust part of a package. One
    /// in an ordinary folder needs no permission.
    pub fn may_use_rust(&self, folder: &Path, package: &str) -> bool {
        repository_of(folder).is_none_or(|copy| {
            let allowed = self.rust.get(&copy);
            allowed.is_some_and(|names| names.iter().any(|name| name == package))
        })
    }

    /// The folder of a package from this repository.
    pub fn package(&self, spec: &SourceSpec, name: &str) -> Option<PathBuf> {
        find_package(self.folders.get(spec.address())?, name).ok()?
    }
}

/// The folders in `finch.local.toml`, by the name of their source.
pub fn read_local(root: &Path) -> Result<BTreeMap<String, PathBuf>, String> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Local {
        #[serde(default)]
        sources: BTreeMap<String, Folder>,
    }
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Folder {
        path: PathBuf,
    }
    let file = root.join(LOCAL_FILE_NAME);
    let text = match fs::read_to_string(&file) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
        Err(error) => return Err(format!("cannot read `{}`: {error}", file.display())),
    };
    let local: Local =
        toml::from_str(&text).map_err(|e| format!("cannot use `{}`: {e}", file.display()))?;
    let folder = |(name, Folder { path }): (String, Folder)| {
        let path = root.join(path);
        let found = fs::canonicalize(&path);
        let found = found
            .map_err(|e| format!("cannot use {LOCAL_FILE_NAME}: `{}`: {e}", path.display()))?;
        Ok((name, found))
    };
    local.sources.into_iter().map(folder).collect()
}

/// Reads only the `[sources]` table. A manifest with a mistake in it has none.
pub fn read_sources(manifest: &Path) -> SourceTable {
    #[derive(Deserialize)]
    struct Manifest {
        #[serde(default)]
        sources: SourceTable,
    }
    let text = fs::read_to_string(manifest).unwrap_or_default();
    let sources =
        toml::from_str::<Manifest>(&text).map_or_else(|_| SourceTable::new(), |m| m.sources);
    if validate_sources(&sources).is_ok() {
        sources
    } else {
        SourceTable::new()
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    const REV: &str = "4a972b9bc5f3e2f77ebcda63b46ab100fb196f77";

    fn spec(git: &str, rev: &str) -> SourceSpec {
        SourceSpec {
            git: git.to_owned(),
            rev: rev.to_owned(),
            rust: Vec::new(),
        }
    }

    #[test]
    fn one_repository_has_one_address() {
        for git in [
            "https://a.org/x",
            "https://a.org/x/",
            "https://a.org/x.git",
            "https://a.org/x.git/",
        ] {
            assert_eq!(spec(git, REV).address(), "https://a.org/x");
        }
    }

    #[test]
    fn addresses_that_git_would_misread_are_refused() {
        for git in [
            "https://a.org/x",
            "ssh://git@a.org/x.git",
            "ssh://a.org:2222/x",
            "file:///srv/x",
        ] {
            assert_eq!(spec(git, REV).validate(), Ok(()), "{git}");
        }
        for git in [
            "",
            "-x",
            "--upload-pack=x",
            "../x",
            "/srv/x",
            "http://a.org/x",
            "git://a.org/x",
            "ext::sh -c x",
            "git@a.org:x",
            "https://",
            "https:///x",
            "ssh://-oProxyCommand=x/y",
            "https://a.org/x y",
            "https://a.org/x\n",
        ] {
            assert!(spec(git, REV).validate().is_err(), "{git}");
        }
    }

    #[test]
    fn a_refused_password_is_not_repeated() {
        for git in [
            "https://me:hunter2@a.org/x",
            "https://hunter2@a.org/x",
            "ssh://me:hunter2@a.org/x",
        ] {
            let error = spec(git, REV).validate().unwrap_err();
            assert!(!error.contains("hunter2"), "{error}");
        }
    }

    #[test]
    fn only_a_full_commit_is_a_rev() {
        for rev in [
            "main",
            "v0.3",
            "4a972b9bc5f3",
            &REV.to_uppercase(),
            &format!("{REV}0"),
            "",
        ] {
            assert!(spec("https://a.org/x", rev).validate().is_err(), "{rev}");
        }
    }

    #[test]
    fn a_lock_reads_back_and_is_sorted() {
        let entry = |git: &str| LockedSource {
            git: git.to_owned(),
            rev: REV.to_owned(),
            sha256: "ab".repeat(32),
        };
        let lock = Lock::new(vec![entry("https://b.org/\"x"), entry("https://a.org/x")]);
        assert_eq!(lock.source[0].git, "https://a.org/x");
        assert_eq!(Lock::parse(&lock.to_text()).unwrap(), lock);
        assert!(lock.entry(&spec("https://a.org/x.git", REV)).is_some());
        assert!(
            lock.entry(&spec("https://a.org/x", &"0".repeat(40)))
                .is_none()
        );
    }

    #[test]
    fn a_lock_cannot_name_another_folder() {
        let text = format!(
            "[[source]]\ngit = \"https://a.org/x\"\nrev = \"{REV}\"\nsha256 = \"../../x\"\n"
        );
        assert!(Lock::parse(&text).unwrap_err().contains("is not a hash"));
    }

    #[test]
    fn paths_stay_in_the_repository() {
        let dir = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(dir.path()).unwrap();
        fs::create_dir_all(root.join("repo/crates/a")).unwrap();
        fs::create_dir_all(root.join("other")).unwrap();
        let repo = root.join("repo");
        let from = repo.join("crates/a");
        assert_eq!(inside(&repo, &from, Path::new("../..")).unwrap(), repo);
        let missing = inside(&repo, &from, Path::new("../b")).unwrap();
        assert_eq!(missing, repo.join("crates/b"));
        for path in [
            "../../..",
            "../../../other",
            "../../missing/../../other",
            "/",
            "/etc",
        ] {
            assert!(inside(&repo, &from, Path::new(path)).is_err(), "{path}");
        }
        let own = from.to_str().unwrap();
        assert!(inside(&repo, &from, Path::new(own)).is_err(), "absolute");
    }
}
