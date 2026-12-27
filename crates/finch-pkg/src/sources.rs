//! Which repositories a build may use, and where their files are.
//!
//! The project being built names every repository, by address. A package only
//! says which address its `from` means, and which commit it was written with.

use core::fmt;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use finch_bindgen::rust_lock::RUST_LOCK_FILE_NAME;
use finch_project::sources::{
    Asked, LOCAL_FILE_NAME, LOCK_FILE_NAME, Lock, LockedSource, SourceSpec, SourceTable,
    find_package, read_local, repository_version, short_rev, stored,
};

use finch_project::version::Version;

use crate::fetch::{LeftOut, Refs, fetch};

/// What a command may do to get the files of a repository.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceAccess {
    /// Download what `finch.lock` names, and check it.
    Download,
    /// Use only what is stored on this machine.
    Offline,
    /// `finch fetch`: also download commits that `finch.lock` does not name yet.
    Update,
    /// The command looks only at the project's own files, so leave out every
    /// package from a repository.
    Ignore,
}

/// A package whose repository the project does not name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnnamedUse {
    pub(crate) package: String,
    pub(crate) manifest_dir: PathBuf,
    pub(crate) name: String,
    pub(crate) spec: SourceSpec,
}

/// A package that needs another release than the project names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Need {
    pub(crate) package: String,
    /// The project's name for the repository.
    pub(crate) name: String,
    pub(crate) wants: Version,
    pub(crate) has: Version,
}

/// Why a package from a repository cannot be used.
#[derive(Debug)]
pub enum SourceError {
    /// `from` names no entry of `[sources]`.
    UnknownName {
        package: String,
        dependency: String,
        name: String,
        manifest: PathBuf,
    },
    /// Two entries of the project have the same address.
    SameAddress {
        first: String,
        second: String,
        address: String,
    },
    /// A member of a workspace has its own `[sources]`.
    InMember { package: String, root: PathBuf },
    /// `finch.lock` has no entry for what `finch.toml` asks.
    NotLocked { name: String, asked: Asked },
    /// The files are not on this machine and the command may not download them.
    NotStored { name: String, asked: Asked },
    /// A tag names another commit than the one in `finch.lock`.
    MovedTag {
        name: String,
        tag: String,
        was: String,
        now: String,
    },
    /// Packages use repositories that the project does not name.
    Unnamed(Vec<UnnamedUse>),
    /// Packages need other releases than the project names.
    Needs(Vec<Need>),
    /// The repository has no package with this name.
    NoPackage { name: String, dependency: String },
    /// A package from a repository builds Rust code, and the project does not allow it.
    RustPart { package: String, source: String },
    /// There is no `finch-rust.lock` for the Rust code of a repository.
    RustNotLocked { package: String },
    /// A path in a package leads out of its repository.
    Outside { package: String, reason: String },
    /// Anything that needs no more than its text.
    Failed(String),
}

impl fmt::Display for SourceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownName {
                package,
                dependency,
                name,
                manifest,
            } => write!(
                f,
                "`{package}` takes `{dependency}` from `{name}`, but there is no `[sources.{name}]` in `{}`",
                manifest.display()
            ),
            Self::SameAddress {
                first,
                second,
                address,
            } => write!(
                f,
                "`[sources.{first}]` and `[sources.{second}]` are both {address}. A program has one commit of each repository\n  = help: keep one of them"
            ),
            Self::InMember { package, root } => write!(
                f,
                "`{package}` is a member of the workspace in `{}`, so its `[sources]` would have no effect\n  = help: move them to the `finch.toml` of the workspace",
                root.display()
            ),
            Self::NotLocked { name, asked } => write!(
                f,
                "{LOCK_FILE_NAME} has no entry for `{name}` at {asked}\n  = help: run `finch fetch`, then commit {LOCK_FILE_NAME}"
            ),
            Self::NotStored { name, asked } => write!(
                f,
                "`{name}` at {asked} is not on this machine, and this command does not download\n  = help: run `finch fetch` while there is a network"
            ),
            Self::MovedTag {
                name,
                tag,
                was,
                now,
            } => write!(
                f,
                "the tag {tag} of `{name}` was {} and is now {}\n  = help: somebody moved it. Ask the authors which one is right, and do not delete {LOCK_FILE_NAME} to get past this",
                short_rev(was),
                short_rev(now)
            ),
            Self::Unnamed(uses) => fmt_unnamed(uses, f),
            Self::Needs(needs) => fmt_needs(needs, f),
            Self::NoPackage { name, dependency } => write!(
                f,
                "`{name}` has no package `{dependency}`\n  = note: Finch looks at the package in the root of the repository and at the members of the workspace there"
            ),
            Self::RustPart { package, source } => write!(
                f,
                "`{package}` from `{source}` builds Rust code, which can do anything on this machine\n  = help: if you trust it, add \"{package}\" to the list `rust` in [sources.{source}], as in `rust = [\"{package}\"]`"
            ),
            Self::RustNotLocked { package } => write!(
                f,
                "`{package}` builds Rust code, and there is no {RUST_LOCK_FILE_NAME} for it\n  = help: run `finch fetch`, then commit {RUST_LOCK_FILE_NAME}"
            ),
            Self::Outside { package, reason } => write!(f, "cannot use `{package}`: {reason}"),
            Self::Failed(reason) => f.write_str(reason),
        }
    }
}

impl std::error::Error for SourceError {}

/// Writes one part for each missing address, with every commit that a package
/// was written with.
fn fmt_unnamed(uses: &[UnnamedUse], f: &mut fmt::Formatter<'_>) -> fmt::Result {
    let mut by_address: BTreeMap<&str, Vec<&UnnamedUse>> = BTreeMap::new();
    for each in uses {
        by_address
            .entry(each.spec.address())
            .or_default()
            .push(each);
    }
    for (index, (address, uses)) in by_address.iter().enumerate() {
        if index > 0 {
            f.write_str("\nerror: ")?;
        }
        let Some(first) = uses.first() else { continue };
        write!(
            f,
            "`{}` ({}) uses `{}` from {address}, which this project does not name",
            first.package,
            first.manifest_dir.display(),
            first.name
        )?;
        let asked: BTreeSet<&str> = uses.iter().map(|each| each.spec.asked.value()).collect();
        if asked.len() > 1 {
            for each in uses {
                write!(
                    f,
                    "\n  = note: `{}` was written with {}",
                    each.package,
                    each.spec.asked.value()
                )?;
            }
            f.write_str("\n  = help: choose one of these and add it to finch.toml:")?;
        } else {
            f.write_str("\n  = help: add what it was written with to finch.toml:")?;
        }
        write!(
            f,
            "\n          [sources.{}]\n          git = \"{address}\"\n          {}",
            first.name,
            first.spec.asked.line()
        )?;
    }
    Ok(())
}

/// Writes one part for each repository: the release to write, or the packages
/// that cannot be built together.
fn fmt_needs(needs: &[Need], f: &mut fmt::Formatter<'_>) -> fmt::Result {
    let mut by_name: BTreeMap<&str, Vec<&Need>> = BTreeMap::new();
    for need in needs {
        by_name.entry(&need.name).or_default().push(need);
    }
    for (index, (name, needs)) in by_name.iter().enumerate() {
        if index > 0 {
            f.write_str("\nerror: ")?;
        }
        let Some(first) = needs.first() else { continue };
        match raised(needs) {
            Some(highest) => {
                let user = needs.iter().find(|need| need.wants == highest);
                let user = user.map_or(first.package.as_str(), |need| &need.package);
                write!(
                    f,
                    "`{user}` needs {name} {highest} or later, and this project names {}\n  = help: write `version = \"{highest}\"` in [sources.{name}], or run `finch update {name}`",
                    first.has
                )?;
            }
            None => {
                write!(
                    f,
                    "these packages need releases of {name} that may break each other, and a program has one copy of it"
                )?;
                for need in needs {
                    write!(
                        f,
                        "\n  = note: `{}` needs {name} {}",
                        need.package, need.wants
                    )?;
                }
                write!(
                    f,
                    "\n  = note: this project names {name} {}\n  = help: a release with another first number may break its users. Use releases of these packages that were written for the same one",
                    first.has
                )?;
            }
        }
    }
    Ok(())
}

/// The release that satisfies all these needs of one repository, if raising
/// the project's own to it breaks nothing.
pub(crate) fn raised(needs: &[&Need]) -> Option<Version> {
    let highest = needs.iter().map(|need| &need.wants).max()?;
    let fits = |need: &&Need| highest.satisfies(&need.wants) && highest.satisfies(&need.has);
    needs.iter().all(fits).then(|| highest.clone())
}

/// The repositories of the project being built.
#[derive(Debug, Clone)]
pub struct ProjectSources {
    root: PathBuf,
    named: BTreeMap<String, (String, SourceSpec)>,
    /// The address of the project's repository that stands for another one,
    /// by the address of the other (`replaces`).
    stands_for: BTreeMap<String, String>,
    access: SourceAccess,
    /// Folders to use instead, by address.
    local: BTreeMap<String, PathBuf>,
    /// Read at the first use, so that a project without repositories needs none.
    lock: Option<Lock>,
    /// The repositories used so far, by address.
    used: BTreeMap<String, (PathBuf, Option<LockedSource>)>,
    /// What the repositories downloaded just now are missing, by their folder.
    left_out: BTreeMap<PathBuf, LeftOut>,
    warned: BTreeSet<PathBuf>,
    unnamed: Vec<UnnamedUse>,
    needs: Vec<Need>,
    /// What the locks of the repositories say about releases and tags, with
    /// the project's name of the repository that says it.
    witnesses: Vec<(String, LockedSource)>,
    /// Packages that were written with another commit than the project's.
    other_commits: BTreeSet<String>,
}

impl ProjectSources {
    pub(crate) fn new(
        root: &Path,
        sources: &SourceTable,
        access: SourceAccess,
    ) -> Result<Self, SourceError> {
        let mut named: BTreeMap<String, (String, SourceSpec)> = BTreeMap::new();
        for (name, spec) in sources {
            let address = spec.address().to_owned();
            if let Some((first, _)) = named.get(&address) {
                return Err(SourceError::SameAddress {
                    first: first.clone(),
                    second: name.clone(),
                    address,
                });
            }
            named.insert(address, (name.clone(), spec.clone()));
        }
        let mut stands_for: BTreeMap<String, String> = BTreeMap::new();
        for (name, spec) in sources {
            let Some(other) = spec.replaced() else {
                continue;
            };
            // Both would be the repository that libraries mean.
            let taken = named.get(other).map(|(first, _)| first);
            let twice = stands_for.get(other).and_then(|own| named.get(own));
            if let Some(first) = taken.or(twice.map(|(first, _)| first)) {
                return Err(SourceError::Failed(format!(
                    "`[sources.{name}]` replaces {other}, and `[sources.{first}]` is that repository too. A program has one copy of each repository\n  = help: keep one entry. To use a fork, change `git` in `[sources.{first}]` to the fork and put `replaces = \"{other}\"` there"
                )));
            }
            stands_for.insert(other.to_owned(), spec.address().to_owned());
        }
        let mut local = BTreeMap::new();
        // The lock is for everybody, so `finch fetch` ignores the folders of one user.
        if matches!(access, SourceAccess::Download | SourceAccess::Offline) {
            for (name, folder) in read_local(root).map_err(SourceError::Failed)? {
                let Some(spec) = sources.get(&name) else {
                    return Err(SourceError::Failed(format!(
                        "{LOCAL_FILE_NAME} has `[sources.{name}]`, which finch.toml does not have"
                    )));
                };
                local.insert(spec.address().to_owned(), folder);
            }
        }
        Ok(Self {
            local,
            root: root.to_path_buf(),
            named,
            stands_for,
            access,
            lock: None,
            used: BTreeMap::new(),
            left_out: BTreeMap::new(),
            warned: BTreeSet::new(),
            unnamed: Vec::new(),
            needs: Vec::new(),
            witnesses: Vec::new(),
            other_commits: BTreeSet::new(),
        })
    }

    /// The folder of `dependency` in a repository. `None` means that the graph
    /// goes on without it: the command ignores repositories, or the project
    /// does not name this one, which `finish` reports.
    pub(crate) fn package(
        &mut self,
        (package, manifest_dir): (&str, &Path),
        dependency: &str,
        (name, spec): (&str, &SourceSpec),
    ) -> Result<Option<PathBuf>, SourceError> {
        if self.access == SourceAccess::Ignore {
            return Ok(None);
        }
        // The project may use its own repository in place of the one that a
        // library names, such as a fork with a fix.
        let address = spec.address();
        let address = self.stands_for.get(address).map_or(address, String::as_str);
        let Some((own_name, own)) = self.named.get(address).cloned() else {
            self.unnamed.push(UnnamedUse {
                package: package.to_owned(),
                manifest_dir: manifest_dir.to_path_buf(),
                name: name.to_owned(),
                spec: spec.clone(),
            });
            return Ok(None);
        };
        match (spec.asked.version(), own.asked.version()) {
            (Some(wants), Some(has)) if has.satisfies(&wants) => {}
            (Some(wants), Some(has)) => self.needs.push(Need {
                package: package.to_owned(),
                name: own_name.clone(),
                wants,
                has,
            }),
            // A commit has no order, so nothing can be checked.
            _ if own.asked == Asked::Archive && spec.asked.version().is_some() => {}
            _ if spec.asked != own.asked => {
                self.other_commits.insert(format!(
                    "`{package}` was written with {name} at {}, and this project uses {}",
                    spec.asked, own.asked
                ));
            }
            _ => {}
        }
        let repository = self.repository(&own_name, &own)?;
        // An archive names no release. Its `finch.toml` says which one it is.
        if own.asked == Asked::Archive
            && let Some(wants) = spec.asked.version()
        {
            let has = repository_version(&repository).map_err(SourceError::Failed)?;
            let has = has.and_then(|text| Version::parse(&text).ok());
            if let Some(has) = has.filter(|has| !has.satisfies(&wants)) {
                return Err(SourceError::Failed(format!(
                    "`{package}` needs {own_name} {wants} or a later release that fits it, and the archive that this project names has {has}\n  = help: write the address of another archive in `url` of [sources.{own_name}]"
                )));
            }
        }
        match find_package(&repository, dependency).map_err(SourceError::Failed)? {
            Some(folder) => Ok(Some(folder)),
            None => Err(SourceError::NoPackage {
                name: own_name,
                dependency: dependency.to_owned(),
            }),
        }
    }

    /// Says what a new copy of a package lacks. Other parts of its repository,
    /// such as a linked README, do not matter to the project.
    pub(crate) fn warn_left_out(&mut self, folder: &Path, package: &str) {
        for (repository, left_out) in &self.left_out {
            if let Ok(inside) = folder.strip_prefix(repository)
                && let Some(sentence) = left_out.sentence(inside)
                && self.warned.insert(folder.to_path_buf())
            {
                eprintln!("warning: {package}: {sentence}");
            }
        }
    }

    fn repository(&mut self, name: &str, spec: &SourceSpec) -> Result<PathBuf, SourceError> {
        let address = spec.address();
        if let Some((folder, _)) = self.used.get(address) {
            return Ok(folder.clone());
        }
        if let Some(folder) = self.local.get(address).cloned() {
            eprintln!(
                "       Using {} for {name} ({LOCAL_FILE_NAME})",
                folder.display()
            );
            self.used.insert(address.to_owned(), (folder.clone(), None));
            return Ok(folder);
        }
        let lock = match &mut self.lock {
            Some(lock) => lock,
            none => none.insert(Lock::read(&self.root).map_err(SourceError::Failed)?),
        };
        let locked = lock.entry(spec).cloned();
        let update = self.access == SourceAccess::Update;
        let rev = match (&spec.asked, &locked) {
            (Asked::Rev(rev), _) => rev.clone(),
            // An archive is its files, and the lock has their hash.
            (Asked::Archive, _) => String::new(),
            (asked, Some(locked)) => {
                // A release never changes. If its tag names another commit
                // now, somebody has to find out why.
                if update && let Some(tag) = asked.tag() {
                    let now = ask(spec)?;
                    if now != locked.rev {
                        return Err(SourceError::MovedTag {
                            name: name.to_owned(),
                            tag,
                            was: locked.rev.clone(),
                            now,
                        });
                    }
                }
                locked.rev.clone()
            }
            (_, None) if update => ask(spec)?,
            (asked, None) => {
                return Err(SourceError::NotLocked {
                    name: name.to_owned(),
                    asked: asked.clone(),
                });
            }
        };
        if locked.is_none() && !update {
            return Err(SourceError::NotLocked {
                name: name.to_owned(),
                asked: spec.asked.clone(),
            });
        }
        let present = match &locked {
            Some(locked) => {
                let copy = crate::vendor::checked(&self.root, name, &locked.sha256);
                // `finch vendor` fetches first, and then writes a bad copy again.
                let copy = if update {
                    copy.unwrap_or(None)
                } else {
                    copy.map_err(SourceError::Failed)?
                };
                copy.or_else(|| stored(&locked.sha256))
            }
            None => None,
        };
        let (folder, sha256) = match (present, &locked) {
            (Some(folder), Some(locked)) => (folder, locked.sha256.clone()),
            _ if self.access == SourceAccess::Offline => {
                return Err(SourceError::NotStored {
                    name: name.to_owned(),
                    asked: spec.asked.clone(),
                });
            }
            (_, locked) => {
                if rev.is_empty() {
                    eprintln!("    Fetching {name} ({address})");
                } else {
                    eprintln!("    Fetching {name} ({address}) at {}", short_rev(&rev));
                }
                let expected = locked.as_ref().map(|locked| locked.sha256.as_str());
                let fetched = fetch(spec, &rev, expected).map_err(SourceError::Failed)?;
                self.left_out
                    .insert(fetched.folder.clone(), fetched.left_out);
                (fetched.folder, fetched.sha256)
            }
        };
        if locked.is_none() {
            same_version(name, &spec.asked, &folder)?;
        }
        let entry = LockedSource::new(spec, &rev, sha256);
        self.used
            .insert(address.to_owned(), (folder.clone(), Some(entry)));
        // The lock of a library does not decide what is built. It does say
        // which commit a tag named when the library was published.
        let its = Lock::read(&folder).unwrap_or_default();
        let tags = its
            .sources()
            .iter()
            .filter(|entry| matches!(entry.asked(), Ok(Asked::Version(_) | Asked::Tag(_))));
        self.witnesses
            .extend(tags.map(|entry| (name.to_owned(), entry.clone())));
        Ok(folder)
    }

    /// Refuses the Rust part of a package from a repository unless the project
    /// allows it. Nothing asks Cargo about it before that.
    pub(crate) fn check_rust(
        &self,
        folder: &Path,
        package: &str,
        has_lock: bool,
    ) -> Result<(), SourceError> {
        let copy = self
            .used
            .iter()
            .find(|(_, (copy, _))| folder.starts_with(copy));
        let Some((name, spec)) = copy.and_then(|(address, _)| self.named.get(address)) else {
            return Ok(());
        };
        if !spec.rust.iter().any(|allowed| allowed == package) {
            return Err(SourceError::RustPart {
                package: package.to_owned(),
                source: name.clone(),
            });
        }
        if !has_lock && self.access != SourceAccess::Update {
            return Err(SourceError::RustNotLocked {
                package: package.to_owned(),
            });
        }
        Ok(())
    }

    /// Which repository a folder belongs to, such as `wisps at 4a972b9bc5f3`.
    pub(crate) fn place(&self, folder: &Path) -> Option<String> {
        let (address, (_, entry)) = self
            .used
            .iter()
            .find(|(_, (copy, _))| folder.starts_with(copy))?;
        let (name, _) = self.named.get(address)?;
        Some(format!("{name} at {}", short_rev(&entry.as_ref()?.rev)))
    }

    /// Reports all repositories that the project has to name, at once, and
    /// then all releases that it has to raise.
    pub(crate) fn finish(&mut self) -> Result<(), SourceError> {
        if !self.unnamed.is_empty() {
            return Err(SourceError::Unnamed(std::mem::take(&mut self.unnamed)));
        }
        for (witness, was) in &self.witnesses {
            let Some((_, Some(now))) = self.used.get(&was.git) else {
                continue;
            };
            let same_tag = now.asked().ok() == was.asked().ok();
            if same_tag && (now.rev != was.rev || now.sha256 != was.sha256) {
                let name = self.named.get(&was.git).map(|(name, _)| name.as_str());
                let name = name.unwrap_or(&was.git);
                let tag = now.asked().ok().and_then(|asked| asked.tag());
                // A package was published when the tag named another commit.
                return Err(SourceError::Failed(format!(
                    "the tag {} of `{name}` is {} here, and was {} when `{witness}` was published\n  = note: the {LOCK_FILE_NAME} of `{witness}` says so\n  = help: somebody moved the tag. Ask the authors which one is right before you trust either",
                    tag.unwrap_or_default(),
                    short_rev(&now.rev),
                    short_rev(&was.rev)
                )));
            }
        }
        if !self.needs.is_empty() {
            return Err(SourceError::Needs(std::mem::take(&mut self.needs)));
        }
        Ok(())
    }

    /// Whether a folder of the user stands in for a repository.
    pub(crate) fn has_local(&self) -> bool {
        !self.local.is_empty()
    }

    /// Sentences for `finch build -v`.
    pub fn other_commits(&self) -> impl Iterator<Item = &str> {
        self.other_commits.iter().map(String::as_str)
    }

    /// Names of `[sources]` that no package uses.
    pub fn unused(&self) -> impl Iterator<Item = &str> {
        let unused = |(address, _): &(&String, _)| !self.used.contains_key(*address);
        let entries = self.named.iter().filter(unused);
        entries.map(|(_, (name, _))| name.as_str())
    }

    /// Writes `finch.lock` for the repositories used so far. Answers whether
    /// the file changed.
    pub(crate) fn write_lock(&self) -> io::Result<bool> {
        let entries: Vec<_> = self
            .used
            .values()
            .filter_map(|(_, entry)| entry.clone())
            .collect();
        let text = (!entries.is_empty()).then(|| Lock::new(entries).to_text());
        write_lock_file(&self.root.join(LOCK_FILE_NAME), text.as_deref())
    }
}

/// The commit that a release, a tag or a branch is today.
fn ask(spec: &SourceSpec) -> Result<String, SourceError> {
    let refs = Refs::ask(spec).map_err(SourceError::Failed)?;
    refs.commit(&spec.asked).map_err(SourceError::Failed)
}

/// A release has the version that its tag says. Only a new entry of the lock
/// is checked, because what is locked was checked then.
fn same_version(name: &str, asked: &Asked, folder: &Path) -> Result<(), SourceError> {
    let Asked::Version(version) = asked else {
        return Ok(());
    };
    let found = repository_version(folder).map_err(SourceError::Failed)?;
    if found.as_deref() == Some(version) {
        return Ok(());
    }
    let says = found.map_or_else(
        || "names no version in its root".to_owned(),
        |found| format!("says `version = \"{found}\"`"),
    );
    Err(SourceError::Failed(format!(
        "the tag v{version} of `{name}` is on a commit whose finch.toml {says}\n  = note: a release has one version, for the tag and for every package in it\n  = help: ask the authors for a release that agrees with itself, or name the commit with `rev`"
    )))
}

/// Makes a lock file have this text, or removes it if there is nothing to
/// lock. Answers whether that changed anything.
pub(crate) fn write_lock_file(path: &Path, text: Option<&str>) -> io::Result<bool> {
    let old = match fs::read_to_string(path) {
        Ok(text) => Some(text),
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => return Err(error),
    };
    if old.as_deref() == text {
        return Ok(false);
    }
    let Some(text) = text else {
        fs::remove_file(path)?;
        return Ok(true);
    };
    // Replace it in one step, so that a build at the same time reads the old
    // file or the new one.
    let mut file = tempfile::Builder::new()
        .prefix(".finch-lock-")
        .permissions(readable())
        .tempfile_in(path.parent().unwrap_or(Path::new(".")))?;
    io::Write::write_all(&mut file, text.as_bytes())?;
    file.persist(path).map_err(|error| error.error)?;
    Ok(true)
}

/// A temporary file is private by default. The lock is like any other source.
fn readable() -> fs::Permissions {
    std::os::unix::fs::PermissionsExt::from_mode(0o644)
}
