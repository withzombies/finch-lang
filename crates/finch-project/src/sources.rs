//! Packages from git repositories: the `[sources]` table, `finch.lock`, the
//! store under `~/.finch/sources` and finding a package in a stored copy.
//!
//! The build tool and the editor share this module. Nothing here uses the
//! network or runs a program. Downloading is in `finch-pkg`.

use core::fmt;
use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::manifest::is_valid_package_name;
use crate::version::Version;

/// The file beside the project's `finch.toml` that holds the hashes.
pub const LOCK_FILE_NAME: &str = "finch.lock";

/// The file beside it that puts a folder in place of a repository, on one machine.
pub const LOCAL_FILE_NAME: &str = "finch.local.toml";

/// What a project asks of a repository. `finch.lock` holds the commit that
/// it became, and the hash of the files.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Asked {
    /// A release: the tag `v` plus this version.
    Version(String),
    /// A tag that is not a release.
    Tag(String),
    /// The commit that the lock holds for this branch.
    Branch(String),
    /// The full hash of a commit.
    Rev(String),
    /// The files of an archive, whose address stands where that of a
    /// repository does. It is exact, like a commit.
    Archive,
}

impl Asked {
    /// The key in `finch.toml` and `finch.lock`.
    pub fn key(&self) -> &'static str {
        match self {
            Self::Version(_) => "version",
            Self::Tag(_) => "tag",
            Self::Branch(_) => "branch",
            Self::Rev(_) => "rev",
            Self::Archive => "url",
        }
    }

    /// The text behind the key.
    pub fn value(&self) -> &str {
        match self {
            Self::Version(text) | Self::Tag(text) | Self::Branch(text) | Self::Rev(text) => text,
            Self::Archive => "",
        }
    }

    /// The line to write into `finch.toml`, such as `version = "0.3.1"`.
    pub fn line(&self) -> String {
        format!("{} = \"{}\"", self.key(), self.value())
    }

    /// The release, if this names one.
    pub fn version(&self) -> Option<Version> {
        match self {
            Self::Version(text) => Version::parse(text).ok(),
            _ => None,
        }
    }

    /// The tag to look for in the repository, if this names one.
    pub fn tag(&self) -> Option<String> {
        match self {
            Self::Version(text) => Some(format!("v{text}")),
            Self::Tag(tag) => Some(tag.clone()),
            Self::Branch(_) | Self::Rev(_) | Self::Archive => None,
        }
    }

    fn validate(&self) -> Result<(), String> {
        match self {
            Self::Version(text) => Version::parse(text)
                .map(drop)
                .map_err(|reason| format!("`version`: {reason}")),
            Self::Tag(tag) => {
                validate_ref("tag", tag)?;
                match Version::of_tag(tag) {
                    Some(version) => Err(format!(
                        "`tag = {tag:?}` is a release. Write `version = \"{version}\"`"
                    )),
                    None => Ok(()),
                }
            }
            Self::Branch(branch) => validate_ref("branch", branch),
            Self::Rev(rev) => validate_rev(rev),
            Self::Archive => Ok(()),
        }
    }
}

/// For messages: `0.3.1`, `tag nightly`, `branch main` or the first digits of a commit.
impl fmt::Display for Asked {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Version(text) => f.write_str(text),
            Self::Tag(tag) => write!(f, "tag {tag}"),
            Self::Branch(branch) => write!(f, "branch {branch}"),
            Self::Rev(rev) => f.write_str(short_rev(rev)),
            Self::Archive => f.write_str("its archive"),
        }
    }
}

/// One repository: `[sources.<name>]`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "RawSource", into = "RawSource")]
pub struct SourceSpec {
    /// An `https`, `ssh` or `file` address of a repository. For
    /// [`Asked::Archive`] it is the `https` or `file` address of the archive,
    /// which `finch.toml` writes as `url`.
    pub git: String,
    /// The release, tag, branch or commit.
    pub asked: Asked,
    /// Packages in it that may build Rust code. Only the entry of the project
    /// being built counts.
    pub rust: Vec<String>,
    /// The address of a repository that this one stands for, wherever a
    /// library names it. Only the entry of the project being built counts.
    pub replaces: Option<String>,
}

/// The entry as it is written.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawSource {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    git: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    tag: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    branch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    rev: Option<String>,
    #[serde(default)]
    rust: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    replaces: Option<String>,
}

/// Exactly one of the four, or `None`.
fn one_asked(
    version: Option<String>,
    tag: Option<String>,
    branch: Option<String>,
    rev: Option<String>,
) -> Result<Option<Asked>, String> {
    let all = [
        version.map(Asked::Version),
        tag.map(Asked::Tag),
        branch.map(Asked::Branch),
        rev.map(Asked::Rev),
    ];
    let mut given = all.into_iter().flatten();
    match (given.next(), given.next()) {
        (first, None) => Ok(first),
        (Some(first), Some(second)) => Err(format!(
            "`{}` and `{}` cannot both be given. A repository is named by one of `version`, `tag`, `branch` and `rev`",
            first.key(),
            second.key()
        )),
        (None, Some(_)) => Ok(None),
    }
}

impl TryFrom<RawSource> for SourceSpec {
    type Error = String;

    fn try_from(raw: RawSource) -> Result<Self, String> {
        let asked = one_asked(raw.version, raw.tag, raw.branch, raw.rev)?;
        let (git, asked) = match (raw.git, raw.url, asked) {
            (Some(git), None, Some(asked)) => (git, asked),
            (Some(_), None, None) => return Err(
                "a repository needs one of `version = \"0.3.1\"` for a release, `tag`, `branch` and `rev`".to_owned(),
            ),
            (None, Some(url), None) => (url, Asked::Archive),
            (None, Some(_), Some(asked)) => return Err(format!(
                "`url` and `{}` cannot both be given. An archive is one set of files",
                asked.key()
            )),
            (Some(_), Some(_), _) => return Err(
                "`git` and `url` cannot both be given. A source is a repository or an archive".to_owned(),
            ),
            (None, None, _) => return Err(
                "a source needs `git`, the address of a repository, or `url`, the address of a `.tar.gz` archive".to_owned(),
            ),
        };
        Ok(Self {
            git,
            asked,
            rust: raw.rust,
            replaces: raw.replaces,
        })
    }
}

impl From<SourceSpec> for RawSource {
    fn from(spec: SourceSpec) -> Self {
        let archive = spec.asked == Asked::Archive;
        let mut raw = Self {
            git: (!archive).then(|| spec.git.clone()),
            url: archive.then_some(spec.git),
            version: None,
            tag: None,
            branch: None,
            rev: None,
            rust: spec.rust,
            replaces: spec.replaces,
        };
        match spec.asked {
            Asked::Version(text) => raw.version = Some(text),
            Asked::Tag(text) => raw.tag = Some(text),
            Asked::Branch(text) => raw.branch = Some(text),
            Asked::Rev(text) => raw.rev = Some(text),
            Asked::Archive => {}
        }
        raw
    }
}

/// The `[sources]` table of one manifest, by the name that `from` uses.
pub type SourceTable = BTreeMap<String, SourceSpec>;

/// The address without a final `/` or `.git`. It identifies a repository.
pub fn address_of(git: &str) -> &str {
    let git = git.trim_end_matches('/');
    git.strip_suffix(".git").unwrap_or(git)
}

impl SourceSpec {
    /// The address without a final `/` or `.git`. It identifies a repository.
    pub fn address(&self) -> &str {
        address_of(&self.git)
    }

    /// Checks the address and what is asked of it.
    pub fn validate(&self) -> Result<(), String> {
        if self.asked == Asked::Archive {
            validate_archive(&self.git)?;
        } else {
            validate_address(&self.git)?;
        }
        if let Some(other) = &self.replaces {
            validate_address(other).map_err(|reason| reason.replace("`git", "`replaces"))?;
            if address_of(other) == self.address() {
                return Err("`replaces` names the repository itself".to_owned());
            }
        }
        self.asked.validate()
    }

    /// The address that `replaces` names, without a final `/` or `.git`.
    pub fn replaced(&self) -> Option<&str> {
        self.replaces.as_deref().map(address_of)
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

/// The ending of the one kind of archive that Finch reads.
pub const ARCHIVE_ENDING: &str = ".tar.gz";

fn validate_archive(url: &str) -> Result<(), String> {
    if !url.starts_with("https://") && !url.starts_with("file://") {
        return Err(format!(
            "`url = {url:?}` must begin with `https://` or `file://`"
        ));
    }
    validate_address(url).map_err(|reason| reason.replace("`git", "`url"))?;
    let path = url.split(['?', '#']).next().unwrap_or(url);
    if !path.ends_with(ARCHIVE_ENDING) {
        return Err(format!(
            "`url = {url:?}` must end with `{ARCHIVE_ENDING}`, the one kind of archive that Finch reads"
        ));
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
        "`rev = {rev:?}` must be the full hash of a commit, 40 digits from `0` to `f`. `git rev-parse <name>` prints the hash. For a release write `version`, for another tag `tag`, and for a branch `branch`"
    ))
}

/// A name that git takes for a tag or a branch, and nothing that it could
/// take for an option or a range.
fn validate_ref(key: &str, name: &str) -> Result<(), String> {
    let letters = name
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b"._-/+".contains(&b));
    let ends = name.starts_with(['-', '/', '.']) || name.ends_with(['/', '.']);
    let inside = name.contains("..") || name.contains("//") || name.ends_with(".lock");
    if name.is_empty() || name.len() > 200 || !letters || ends || inside {
        return Err(format!(
            "`{key} = {name:?}` is not the name of a {key}. It has ASCII letters, digits, `.`, `_`, `-`, `/` and `+`"
        ));
    }
    Ok(())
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
#[serde(try_from = "RawLocked", into = "RawLocked")]
pub struct LockedSource {
    /// The address of the repository, or of the archive.
    pub git: String,
    /// Whether the address is that of an archive, which has no commit.
    pub archive: bool,
    /// What `finch.toml` asked for when the commit was found. A commit that
    /// was named itself has none of the three.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tag: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    /// The commit. An archive has none, and this is empty.
    pub rev: String,
    pub sha256: String,
}

/// The entry as it is written.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawLocked {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    git: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    tag: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    branch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    rev: Option<String>,
    sha256: String,
}

impl TryFrom<RawLocked> for LockedSource {
    type Error = String;

    fn try_from(raw: RawLocked) -> Result<Self, String> {
        let asked = [&raw.version, &raw.tag, &raw.branch, &raw.rev];
        let (git, archive, rev) =
            match (raw.git, raw.url, raw.rev.clone()) {
                (Some(git), None, Some(rev)) => (git, false, rev),
                (None, Some(url), _) if asked.iter().all(|key| key.is_none()) => {
                    (url, true, String::new())
                }
                _ => return Err(
                    "an entry has `git` and `rev` for a repository, or `url` alone for an archive"
                        .to_owned(),
                ),
            };
        Ok(Self {
            git,
            archive,
            version: raw.version,
            tag: raw.tag,
            branch: raw.branch,
            rev,
            sha256: raw.sha256,
        })
    }
}

impl From<LockedSource> for RawLocked {
    fn from(entry: LockedSource) -> Self {
        let archive = entry.archive;
        Self {
            git: (!archive).then(|| entry.git.clone()),
            url: archive.then_some(entry.git),
            version: entry.version,
            tag: entry.tag,
            branch: entry.branch,
            rev: (!archive).then_some(entry.rev),
            sha256: entry.sha256,
        }
    }
}

impl LockedSource {
    /// The entry for what `spec` asks, at this commit.
    pub fn new(spec: &SourceSpec, rev: &str, sha256: String) -> Self {
        let text = |asked: &Asked| Some(asked.value().to_owned());
        let asked = &spec.asked;
        let archive = *asked == Asked::Archive;
        Self {
            git: spec.address().to_owned(),
            archive,
            version: matches!(asked, Asked::Version(_))
                .then(|| text(asked))
                .flatten(),
            tag: matches!(asked, Asked::Tag(_))
                .then(|| text(asked))
                .flatten(),
            branch: matches!(asked, Asked::Branch(_))
                .then(|| text(asked))
                .flatten(),
            rev: if archive {
                String::new()
            } else {
                rev.to_owned()
            },
            sha256,
        }
    }

    /// What `finch.toml` asked for.
    pub fn asked(&self) -> Result<Asked, String> {
        if self.archive {
            return Ok(Asked::Archive);
        }
        let (version, tag, branch) = (self.version.clone(), self.tag.clone(), self.branch.clone());
        let asked = one_asked(version, tag, branch, None)?;
        Ok(asked.unwrap_or_else(|| Asked::Rev(self.rev.clone())))
    }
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
            if entry.archive {
                validate_archive(&entry.git)?;
            } else {
                validate_address(&entry.git)?;
                entry.asked()?.validate()?;
                validate_rev(&entry.rev)?;
            }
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
        for entry in &self.source {
            let LockedSource {
                git, rev, sha256, ..
            } = entry;
            // `{:?}` would write escapes that TOML does not have. An address
            // that passed `validate_address` can still contain a quote.
            let git = toml::Value::from(git.as_str());
            // A name that passed `validate_ref` needs no escape.
            let asked = match entry.asked() {
                Ok(Asked::Rev(_) | Asked::Archive) | Err(_) => String::new(),
                Ok(asked) => format!("{}\n", asked.line()),
            };
            text += &if entry.archive {
                format!("\n[[source]]\nurl = {git}\nsha256 = \"{sha256}\"\n")
            } else {
                format!(
                    "\n[[source]]\ngit = {git}\n{asked}rev = \"{rev}\"\nsha256 = \"{sha256}\"\n"
                )
            };
        }
        text
    }

    /// The entry of a repository, if it was written for what `spec` asks.
    pub fn entry(&self, spec: &SourceSpec) -> Option<&LockedSource> {
        let entry = self.of_address(spec.address())?;
        (entry.asked().ok()? == spec.asked).then_some(entry)
    }

    /// The entry of a repository, whatever it was written for.
    pub fn of_address(&self, address: &str) -> Option<&LockedSource> {
        self.source.iter().find(|entry| entry.git == address)
    }

    /// The lock without a repository, so that the next fetch asks again.
    pub fn without(mut self, address: &str) -> Self {
        self.source.retain(|entry| entry.git != address);
        self
    }

    /// Every entry, sorted by address.
    pub fn sources(&self) -> &[LockedSource] {
        &self.source
    }

    /// Whether nothing is locked.
    pub fn is_empty(&self) -> bool {
        self.source.is_empty()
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

/// The folder in a project for copies of repositories: `vendor/<sha256>`.
pub const VENDOR_DIR: &str = "vendor";

/// The copy with this hash in `vendor` of the project in `root`, as a
/// canonical path. Nothing is checked here: a build hashes it first.
pub fn vendored(root: &Path, sha256: &str) -> Option<PathBuf> {
    let copy = root.join(VENDOR_DIR).join(sha256);
    copy.is_dir().then(|| fs::canonicalize(copy).ok())?
}

/// The copy of a repository that contains `path`, which must be canonical:
/// one in the store, or one in `vendor/<sha256>` of a project. Paths of
/// packages in it, and the search for their workspace, may not lead out of it.
pub fn repository_of(path: &Path) -> Option<PathBuf> {
    let in_store = || {
        let store = fs::canonicalize(store()?).ok()?;
        let copy = path.strip_prefix(&store).ok()?.components().next()?;
        Some(store.join(copy))
    };
    let is_copy = |folder: &&Path| {
        let name = folder.file_name().and_then(|name| name.to_str());
        let vendor = folder.parent().filter(|v| v.ends_with(VENDOR_DIR));
        name.is_some_and(|name| is_lower_hex(name, 64))
            && vendor
                .and_then(Path::parent)
                .is_some_and(|p| p.join("finch.toml").is_file())
    };
    in_store().or_else(|| path.ancestors().find(is_copy).map(Path::to_path_buf))
}

/// The version of a repository: that of the workspace in its root, or of the
/// package there. `None` if the root names none.
pub fn repository_version(repository: &Path) -> Result<Option<String>, String> {
    // Reads the two versions alone and not the whole schema of
    // `crate::manifest::Manifest`: an old release may have a table that
    // today's schema refuses, and its version is still its version.
    #[derive(Deserialize)]
    struct Manifest {
        package: Option<Versioned>,
        workspace: Option<Versioned>,
    }
    #[derive(Deserialize)]
    struct Versioned {
        version: Option<String>,
    }
    let path = repository.join("finch.toml");
    let text = fs::read_to_string(&path).map_err(|e| format!("`{}`: {e}", path.display()))?;
    let manifest: Manifest =
        toml::from_str(&text).map_err(|e| format!("`{}`: {e}", path.display()))?;
    let version = |part: Option<Versioned>| part.and_then(|part| part.version);
    Ok(version(manifest.workspace).or_else(|| version(manifest.package)))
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
            let copy = || {
                let sha256 = &lock.entry(spec)?.sha256;
                vendored(root, sha256).or_else(|| stored(sha256))
            };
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
/// A mistake in another table, which `crate::manifest::Manifest` refuses,
/// leaves the editor its sources.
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
            asked: Asked::Rev(rev.to_owned()),
            rust: Vec::new(),
            replaces: None,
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
        let entry = |git: &str| LockedSource::new(&spec(git, REV), REV, "ab".repeat(32));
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

    fn asking(text: &str) -> Result<SourceSpec, String> {
        let source = format!("git = \"https://a.org/x\"\n{text}");
        let spec: SourceSpec = toml::from_str(&source).map_err(|e| e.to_string())?;
        spec.validate().map(|()| spec)
    }

    #[test]
    fn a_repository_is_named_in_one_of_four_ways() {
        let asked = |text: &str| asking(text).unwrap().asked;
        assert_eq!(asked("version = \"0.3.1\""), Asked::Version("0.3.1".into()));
        assert_eq!(
            asked("tag = \"nightly-12-01\""),
            Asked::Tag("nightly-12-01".into())
        );
        assert_eq!(
            asked("branch = \"fix/names\""),
            Asked::Branch("fix/names".into())
        );
        assert_eq!(asked(&format!("rev = \"{REV}\"")), Asked::Rev(REV.into()));
        for (text, part) in [
            ("", "needs one of"),
            (
                "version = \"0.3.1\"\nbranch = \"main\"",
                "cannot both be given",
            ),
            ("version = \"0.3\"", "is not a version"),
            ("version = \"v0.3.1\"", "is not a version"),
            ("tag = \"v0.3.1\"", "Write `version = \"0.3.1\"`"),
            ("tag = \"--upload-pack=x\"", "is not the name of a tag"),
            ("branch = \"a..b\"", "is not the name of a branch"),
            ("branch = \"\"", "is not the name of a branch"),
            ("branch = \"a b\"", "is not the name of a branch"),
        ] {
            let error = asking(text).unwrap_err();
            assert!(error.contains(part), "{text}: {error}");
        }
    }

    #[test]
    fn the_lock_says_what_was_asked() {
        let release = asking("version = \"0.3.1\"").unwrap();
        let lock = Lock::new(vec![LockedSource::new(&release, REV, "ab".repeat(32))]);
        let text = lock.to_text();
        assert!(
            text.contains("git = \"https://a.org/x\"\nversion = \"0.3.1\"\nrev = "),
            "{text}"
        );
        assert_eq!(Lock::parse(&text).unwrap(), lock);
        assert_eq!(lock.entry(&release).unwrap().rev, REV);
        // Asking for something else needs a new fetch, also at the same commit.
        for other in [
            "version = \"0.3.2\"",
            "branch = \"main\"",
            &format!("rev = \"{REV}\""),
        ] {
            assert!(lock.entry(&asking(other).unwrap()).is_none(), "{other}");
        }
        assert!(lock.of_address("https://a.org/x").is_some());
        assert!(lock.without("https://a.org/x").is_empty());
        let two = text.replace("version = ", "branch = \"main\"\nversion = ");
        assert!(
            Lock::parse(&two)
                .unwrap_err()
                .contains("cannot both be given")
        );
    }

    #[test]
    fn a_repository_has_the_version_of_its_root() {
        let dir = tempfile::tempdir().unwrap();
        let write = |text: &str| fs::write(dir.path().join("finch.toml"), text).unwrap();
        write("[package]\nname = \"a\"\nversion = \"0.2.0\"\n");
        assert_eq!(
            repository_version(dir.path()).unwrap().as_deref(),
            Some("0.2.0")
        );
        write("[workspace]\nmembers = []\nversion = \"0.4.0\"\n[package]\nname = \"a\"\n");
        assert_eq!(
            repository_version(dir.path()).unwrap().as_deref(),
            Some("0.4.0")
        );
        write("[workspace]\nmembers = []\n");
        assert_eq!(repository_version(dir.path()).unwrap(), None);
    }
}
