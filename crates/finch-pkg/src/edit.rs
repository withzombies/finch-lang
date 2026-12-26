//! `finch add` and `finch update`: write releases, branches and commits into
//! `finch.toml`, so that nobody has to look one up. Then do what `finch fetch` does.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use finch_bindgen::sources::{
    Asked, LOCK_FILE_NAME, Lock, SourceSpec, SourceTable, short_rev, validate_sources,
};
use finchc::scaffold::package_name_for;
use toml_edit::{DocumentMut, InlineTable, Item, Table, value};

use crate::AppError;
use crate::fetch::{Chosen, Pick, choose};
use crate::manifest::{MANIFEST_FILE_NAME, RawManifest, locate_manifest};
use crate::sources::{Need, SourceError, UnnamedUse, raised, write_lock_file};
use crate::workspace::{WorkspaceError, owning_workspace};

/// `finch add <package>... --git <address> [--tag | --branch | --rev] [--name] [--dev]`
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct AddArgs {
    pub packages: Vec<String>,
    pub git: Option<String>,
    /// The address of an archive, in place of a repository.
    pub url: Option<String>,
    pub pick: Pick,
    pub name: Option<String>,
    pub dev: bool,
    pub manifest_path: Option<PathBuf>,
}

/// `finch update [<source>...] [--tag | --branch | --rev] [--breaking] [--check]`
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct UpdateArgs {
    /// Without a name, every repository.
    pub sources: Vec<String>,
    pub pick: Pick,
    /// Also take a release that may break the program.
    pub breaking: bool,
    /// Only say what would change.
    pub check: bool,
    pub manifest_path: Option<PathBuf>,
}

pub(crate) fn failed(reason: impl Into<String>) -> AppError {
    WorkspaceError::from(SourceError::Failed(reason.into())).into()
}

/// A `finch.toml` being changed. The original stays at hand.
struct Edited {
    path: PathBuf,
    original: String,
    document: DocumentMut,
}

impl Edited {
    fn open(path: PathBuf) -> Result<Self, AppError> {
        let original = fs::read_to_string(&path)
            .map_err(|e| failed(format!("cannot read `{}`: {e}", path.display())))?;
        let document = original
            .parse()
            .map_err(|e| failed(format!("cannot change `{}`: {e}", path.display())))?;
        Ok(Self {
            path,
            original,
            document,
        })
    }

    fn write(&self) -> Result<(), AppError> {
        self.replace(&self.document.to_string())
    }

    fn undo(&self) -> Result<(), AppError> {
        self.replace(&self.original)
    }

    fn replace(&self, text: &str) -> Result<(), AppError> {
        fs::write(&self.path, text)
            .map_err(|e: io::Error| failed(format!("cannot write `{}`: {e}", self.path.display())))
    }

    /// A table such as `[dependencies]`, made at the end if it is missing.
    fn table(&mut self, name: &str) -> Result<&mut dyn toml_edit::TableLike, AppError> {
        let path = self.path.display().to_string();
        let mut empty = Table::new();
        // Only its entries get a header, as in `[sources.wisps]`.
        empty.set_implicit(name == "sources");
        self.document
            .entry(name)
            .or_insert(Item::Table(empty))
            .as_table_like_mut()
            .ok_or_else(|| failed(format!("`{name}` in `{path}` is not a table")))
    }

    fn set_source(
        &mut self,
        name: &str,
        git: &str,
        asked: &Asked,
        about: &str,
    ) -> Result<(), AppError> {
        let mut entry = Table::new();
        if *asked == Asked::Archive {
            entry.insert("url", value(git));
            self.table("sources")?.insert(name, Item::Table(entry));
            return Ok(());
        }
        entry.insert("git", value(git));
        self.table("sources")?.insert(name, Item::Table(entry));
        self.set_asked(name, asked, about)
    }

    /// Changes only what is asked of a repository, and the comment behind it.
    fn set_asked(&mut self, name: &str, asked: &Asked, about: &str) -> Result<(), AppError> {
        let sources = self.table("sources")?;
        let entry = sources.get_mut(name).and_then(Item::as_table_like_mut);
        let entry = entry.ok_or_else(|| failed(format!("there is no `[sources.{name}]`")))?;
        let mut text = toml_edit::Value::from(asked.value());
        if !about.is_empty() {
            text.decor_mut().set_prefix(" ");
            text.decor_mut().set_suffix(format!(" # {about}"));
        }
        // The new line takes the place of the old one, which may have another key.
        let old = ["version", "tag", "branch", "rev"];
        let old = old.into_iter().find(|key| entry.contains_key(key));
        match old {
            Some(old) if old != asked.key() => {
                let rest: Vec<(String, Item)> = entry
                    .iter()
                    .map(|(key, item)| (key.to_owned(), item.clone()))
                    .collect();
                for (key, _) in &rest {
                    entry.remove(key);
                }
                for (key, item) in rest {
                    if key == old {
                        entry.insert(asked.key(), Item::Value(text.clone()));
                    } else {
                        entry.insert(&key, item);
                    }
                }
            }
            _ => {
                entry.insert(asked.key(), Item::Value(text));
            }
        }
        Ok(())
    }
}

/// The manifests of the package in the current folder and of its project,
/// which has the `[sources]`.
pub(crate) fn project(cwd: &Path, explicit: Option<&Path>) -> Result<(PathBuf, PathBuf), AppError> {
    let package = locate_manifest(cwd, explicit).map_err(WorkspaceError::from)?;
    let folder = package.parent().unwrap_or(cwd);
    let root = owning_workspace(folder)?.map_or_else(
        || package.clone(),
        |(root, _)| root.join(MANIFEST_FILE_NAME),
    );
    Ok((package, root))
}

pub(crate) fn sources_of(manifest: &Path) -> Result<SourceTable, AppError> {
    let manifest = RawManifest::from_path(manifest).map_err(WorkspaceError::from)?;
    Ok(manifest.sources)
}

/// Adds packages from a repository to the package in the current folder.
/// `fetch` downloads and locks everything that the manifests name.
pub(crate) fn add(
    cwd: &Path,
    args: &AddArgs,
    fetch: impl Fn() -> Result<(), AppError>,
) -> Result<(), AppError> {
    let (package, root) = project(cwd, args.manifest_path.as_deref())?;
    if RawManifest::from_path(&package)
        .map_err(WorkspaceError::from)?
        .package
        .is_none()
    {
        return Err(failed(format!(
            "`{}` is a workspace without a package of its own\n  = help: run `finch add` in the folder of the package that needs the dependency",
            package.display()
        )));
    }
    let named = sources_of(&root)?;
    let (name, new) = match (&args.git, &args.url) {
        (Some(_), Some(_)) => {
            return Err(failed(
                "`--git` and `--url` cannot both be given. A source is a repository or an archive",
            ));
        }
        (Some(git), None) => pick_source(git, args, &named)?,
        (None, Some(url)) => archive_source(url, args, &named)?,
        (None, None) => (known_source(args, &named)?, None),
    };

    let mut package_edit = Edited::open(package)?;
    let kind = if args.dev {
        "dev-dependencies"
    } else {
        "dependencies"
    };
    let table = package_edit.table(kind)?;
    if let Some(taken) = args.packages.iter().find(|name| table.contains_key(name)) {
        return Err(failed(format!("`{taken}` is in `[{kind}]` already")));
    }
    for package in &args.packages {
        let mut entry = InlineTable::new();
        entry.insert("from", name.as_str().into());
        table.insert(package, value(entry));
    }
    package_edit.write()?;
    // Both can be one file, so open the second after writing the first, and
    // undo them in the other order. `[sources]` then comes last in the file.
    let mut root_edit = Edited::open(root.clone())?;
    if let Some((git, chosen)) = &new {
        root_edit.set_source(&name, git, &chosen.asked, "")?;
        root_edit.write()?;
    }
    match fetch_with_others(&root, &fetch) {
        // The entry that is missing now is for the user to decide on.
        Err(error) if needs_permission(&error) => {
            eprintln!("       Added {} to finch.toml", args.packages.join(", "));
            Err(error)
        }
        Err(error) => {
            root_edit.undo()?;
            package_edit.undo()?;
            Err(error)
        }
        Ok(()) => {
            eprintln!("       Added {} from {name}", args.packages.join(", "));
            Ok(())
        }
    }
}

type NewSource = Option<(String, Chosen)>;

/// The name for a repository, and what to ask of it if the project does not name it yet.
fn pick_source(
    git: &str,
    args: &AddArgs,
    named: &SourceTable,
) -> Result<(String, NewSource), AppError> {
    let spec = SourceSpec {
        git: git.to_owned(),
        // Any commit will do for checking the address.
        asked: Asked::Rev("0".repeat(40)),
        rust: Vec::new(),
        replaces: None,
    };
    let known = named.iter().find(|(_, s)| s.address() == spec.address());
    if let Some((name, _)) = known {
        if args.pick != Pick::Newest {
            return Err(failed(format!(
                "this project names {} already, as `{name}`, and has one commit of it\n  = help: use `finch update {name}` to change what it uses",
                spec.address()
            )));
        }
        return Ok((name.clone(), None));
    }
    let last = Path::new(spec.address());
    let name = args
        .name
        .clone()
        .unwrap_or_else(|| package_name_for(last, true));
    validate_sources(&SourceTable::from([(name.clone(), spec.clone())])).map_err(failed)?;
    if let Some(other) = named.get(&name) {
        return Err(failed(format!(
            "`[sources.{name}]` is {} already\n  = help: choose another name with `--name`",
            other.address()
        )));
    }
    let chosen = choose(&spec, &args.pick, None, false).map_err(failed)?;
    Ok((name, Some((git.to_owned(), chosen))))
}

/// The name for an archive, and its entry if the project does not name it yet.
/// Without `--name` it is called like the first package that is added.
fn archive_source(
    url: &str,
    args: &AddArgs,
    named: &SourceTable,
) -> Result<(String, NewSource), AppError> {
    if args.pick != Pick::Newest {
        return Err(failed(
            "`--tag`, `--branch` and `--rev` choose from a repository. An archive is one set of files",
        ));
    }
    let spec = SourceSpec {
        git: url.to_owned(),
        asked: Asked::Archive,
        rust: Vec::new(),
        replaces: None,
    };
    if let Some((name, _)) = named.iter().find(|(_, s)| s.address() == spec.address()) {
        return Ok((name.clone(), None));
    }
    let name = args.name.clone().or_else(|| args.packages.first().cloned());
    let name = name.ok_or_else(|| failed("name the package to add"))?;
    validate_sources(&SourceTable::from([(name.clone(), spec.clone())])).map_err(failed)?;
    if let Some(other) = named.get(&name) {
        return Err(failed(format!(
            "`[sources.{name}]` is {} already\n  = help: choose another name with `--name`, or change its `url` in finch.toml",
            other.address()
        )));
    }
    let chosen = Chosen {
        asked: Asked::Archive,
        rev: String::new(),
        beyond: None,
        withdrawn: false,
    };
    Ok((name, Some((url.to_owned(), chosen))))
}

/// Without `--git`: the only source, or the one that `--name` names.
fn known_source(args: &AddArgs, named: &SourceTable) -> Result<String, AppError> {
    let names: Vec<&str> = named.keys().map(String::as_str).collect();
    match (&args.name, names.as_slice()) {
        _ if args.pick != Pick::Newest => Err(failed(
            "`--tag`, `--branch` and `--rev` choose from the repository in `--git`",
        )),
        (Some(name), _) if named.contains_key(name) => Ok(name.clone()),
        (Some(name), _) => Err(failed(format!(
            "there is no `[sources.{name}]`\n  = help: name the repository with `--git`"
        ))),
        (None, [only]) => Ok((*only).to_owned()),
        (None, []) => Err(failed("name the repository with `--git <address>`")),
        (None, _) => Err(failed(format!(
            "this project has several repositories. Choose one with `--name`: {}",
            names.join(", ")
        ))),
    }
}

/// Changes what the project asks of repositories that it names already.
pub(crate) fn update(
    cwd: &Path,
    args: &UpdateArgs,
    fetch: impl Fn() -> Result<(), AppError>,
) -> Result<(), AppError> {
    let (_, root) = project(cwd, args.manifest_path.as_deref())?;
    let folder = root.parent().unwrap_or(cwd);
    let named = sources_of(&root)?;
    let mut edit = Edited::open(root.clone())?;
    let old_lock = Lock::read(folder).map_err(failed)?;
    let mut lock = old_lock.clone();
    let mut changes = Vec::new();
    let all: Vec<String> = named.keys().cloned().collect();
    let names = if args.sources.is_empty() {
        if args.pick != Pick::Newest {
            return Err(failed(
                "name the repository that `--tag`, `--branch` or `--rev` is for",
            ));
        }
        &all
    } else {
        &args.sources
    };
    for name in names {
        let Some(spec) = named.get(name) else {
            let names: Vec<_> = named.keys().map(String::as_str).collect();
            return Err(failed(format!(
                "there is no `[sources.{name}]`. This project names: {}",
                names.join(", ")
            )));
        };
        if spec.asked == Asked::Archive {
            if args.pick != Pick::Newest {
                return Err(failed(format!(
                    "`{name}` is an archive, which has no tags, branches or commits\n  = help: write the address of another archive in `url` of [sources.{name}]"
                )));
            }
            changes.push(format!(
                "   Unchanged {name}: an archive is exact. Another `url` in finch.toml changes it"
            ));
            continue;
        }
        let chosen = choose(spec, &args.pick, Some(&spec.asked), args.breaking).map_err(failed)?;
        let locked = old_lock.entry(spec).map(|entry| entry.rev.clone());
        let beyond = chosen.beyond.as_ref().map_or_else(String::new, |newer| {
            format!(". {newer} may break the program, and `--breaking` takes it")
        });
        if chosen.withdrawn {
            eprintln!(
                "warning: the authors of {name} have withdrawn {}, and there is no newer release that fits",
                chosen.asked
            );
        }
        if chosen.asked != spec.asked {
            let (old, new) = (&spec.asked, &chosen.asked);
            changes.push(format!("     Updated {name} from {old} to {new}{beyond}"));
            edit.set_asked(name, new, "")?;
        } else if let Some(locked) = locked.filter(|locked| *locked != chosen.rev)
            && matches!(chosen.asked, Asked::Branch(_))
        {
            // The line in finch.toml stays. Without its entry in the lock,
            // the fetch below asks the branch again.
            let (old, new) = (short_rev(&locked), short_rev(&chosen.rev));
            changes.push(format!("     Updated {name} from {old} to {new}"));
            lock = lock.without(spec.address());
        } else {
            changes.push(format!("   Unchanged {name} at {}{beyond}", spec.asked));
        }
    }
    if args.check {
        for line in changes {
            eprintln!("{}", line.replacen("Updated", "  Newer", 1));
        }
        return Ok(());
    }
    let lock_path = folder.join(LOCK_FILE_NAME);
    let write_lock = |lock: &Lock| {
        let text = (!lock.is_empty()).then(|| lock.to_text());
        write_lock_file(&lock_path, text.as_deref())
            .map_err(|e| failed(format!("cannot write `{}`: {e}", lock_path.display())))
    };
    edit.write()?;
    if lock != old_lock {
        write_lock(&lock)?;
    }
    match fetch_with_others(&root, &fetch) {
        Err(error) if !needs_permission(&error) => {
            edit.undo()?;
            write_lock(&old_lock)?;
            Err(error)
        }
        result => {
            for line in changes {
                eprintln!("{line}");
            }
            result
        }
    }
}

fn needs_permission(error: &AppError) -> bool {
    matches!(
        error,
        AppError::Workspace(WorkspaceError::Source(SourceError::RustPart { .. }))
    )
}

/// Fetches, and writes what the packages need and the project does not say
/// yet: the repositories that they use themselves, and newer releases.
fn fetch_with_others(
    root: &Path,
    fetch: &impl Fn() -> Result<(), AppError>,
) -> Result<(), AppError> {
    loop {
        let error = match fetch() {
            Err(AppError::Workspace(WorkspaceError::Source(error))) => error,
            result => return result,
        };
        let mut edit = Edited::open(root.to_path_buf())?;
        match &error {
            SourceError::Unnamed(uses) => name_others(root, &mut edit, uses)?,
            SourceError::Needs(needs) => raise(&mut edit, needs)?,
            _ => return Err(WorkspaceError::from(error).into()),
        }
        edit.write()?;
    }
}

/// Names repositories with what the packages were written with. Of several
/// releases that fit each other it takes the highest.
fn name_others(root: &Path, edit: &mut Edited, uses: &[UnnamedUse]) -> Result<(), AppError> {
    let unsolved = || AppError::from(WorkspaceError::from(SourceError::Unnamed(uses.to_vec())));
    let named = sources_of(root)?;
    let mut added: Vec<(String, &UnnamedUse)> = Vec::new();
    for new in uses {
        let same = added
            .iter_mut()
            .find(|(_, old)| old.spec.address() == new.spec.address());
        let Some((_, old)) = same else {
            let mut free = new.name.clone();
            while named.contains_key(&free) || added.iter().any(|(name, _)| *name == free) {
                free.push('_');
            }
            added.push((free, new));
            continue;
        };
        if old.spec.asked == new.spec.asked {
            continue;
        }
        match (old.spec.asked.version(), new.spec.asked.version()) {
            (Some(has), Some(wants)) if wants.satisfies(&has) => *old = new,
            (Some(has), Some(wants)) if has.satisfies(&wants) => {}
            // Which one is right is not for a tool to guess.
            _ => return Err(unsolved()),
        }
    }
    for (name, UnnamedUse { package, spec, .. }) in added {
        let about = format!("used by {package}");
        edit.set_source(&name, spec.address(), &spec.asked, &about)?;
        eprintln!(
            "       Added {name} ({}), which {package} uses",
            spec.address()
        );
    }
    Ok(())
}

/// Raises releases to what the packages need, where that breaks nothing.
fn raise(edit: &mut Edited, needs: &[Need]) -> Result<(), AppError> {
    let unsolved = || AppError::from(WorkspaceError::from(SourceError::Needs(needs.to_vec())));
    let mut names: Vec<&str> = needs.iter().map(|need| need.name.as_str()).collect();
    names.sort_unstable();
    names.dedup();
    for name in names {
        let of_one: Vec<&Need> = needs.iter().filter(|need| need.name == name).collect();
        let highest = raised(&of_one).ok_or_else(unsolved)?;
        let user = of_one.iter().find(|need| need.wants == highest);
        let (Some(user), Some(first)) = (user, of_one.first()) else {
            return Err(unsolved());
        };
        edit.set_asked(name, &Asked::Version(highest.to_string()), "")?;
        eprintln!(
            "     Updated {name} from {} to {highest}, which {} needs",
            first.has, user.package
        );
    }
    Ok(())
}
