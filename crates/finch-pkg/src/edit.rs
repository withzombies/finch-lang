//! `finch add` and `finch update`: write exact commits into `finch.toml`, so
//! that nobody has to copy a hash. Then do what `finch fetch` does.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use finch_bindgen::sources::{SourceSpec, SourceTable, short_rev, validate_sources};
use finchc::scaffold::package_name_for;
use toml_edit::{DocumentMut, InlineTable, Item, Table, value};

use crate::AppError;
use crate::fetch::{Pick, choose_commit};
use crate::manifest::{MANIFEST_FILE_NAME, RawManifest, locate_manifest};
use crate::sources::{SourceError, UnnamedUse};
use crate::workspace::{WorkspaceError, owning_workspace};

/// `finch add <package>... --git <address> [--tag | --branch | --rev] [--name] [--dev]`
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct AddArgs {
    pub packages: Vec<String>,
    pub git: Option<String>,
    pub pick: Pick,
    pub name: Option<String>,
    pub dev: bool,
    pub manifest_path: Option<PathBuf>,
}

/// `finch update <source>... [--tag | --branch | --rev]`
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct UpdateArgs {
    pub sources: Vec<String>,
    pub pick: Pick,
    pub manifest_path: Option<PathBuf>,
}

fn failed(reason: impl Into<String>) -> AppError {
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
        rev: &str,
        about: &str,
    ) -> Result<(), AppError> {
        let mut entry = Table::new();
        entry.insert("git", value(git));
        entry.insert("rev", value(rev));
        self.table("sources")?.insert(name, Item::Table(entry));
        self.set_rev(name, rev, about)
    }

    /// Changes only the commit and the comment behind it.
    fn set_rev(&mut self, name: &str, rev: &str, about: &str) -> Result<(), AppError> {
        let sources = self.table("sources")?;
        let entry = sources.get_mut(name).and_then(Item::as_table_like_mut);
        let entry = entry.ok_or_else(|| failed(format!("there is no `[sources.{name}]`")))?;
        let mut rev = toml_edit::Value::from(rev);
        if !about.is_empty() {
            rev.decor_mut().set_prefix(" ");
            rev.decor_mut().set_suffix(format!(" # {about}"));
        }
        entry.insert("rev", Item::Value(rev));
        Ok(())
    }
}

/// The manifests of the package in the current folder and of its project,
/// which has the `[sources]`.
fn project(cwd: &Path, explicit: Option<&Path>) -> Result<(PathBuf, PathBuf), AppError> {
    let package = locate_manifest(cwd, explicit).map_err(WorkspaceError::from)?;
    let folder = package.parent().unwrap_or(cwd);
    let root = owning_workspace(folder)?.map_or_else(
        || package.clone(),
        |(root, _)| root.join(MANIFEST_FILE_NAME),
    );
    Ok((package, root))
}

fn sources_of(manifest: &Path) -> Result<SourceTable, AppError> {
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
    let (name, new) = match &args.git {
        Some(git) => pick_source(git, args, &named)?,
        None => (known_source(args, &named)?, None),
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
    if let Some((git, commit)) = &new {
        root_edit.set_source(&name, git, &commit.rev, &commit.about)?;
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

type NewSource = Option<(String, crate::fetch::Commit)>;

/// The name for a repository, and its commit if the project does not name it yet.
fn pick_source(
    git: &str,
    args: &AddArgs,
    named: &SourceTable,
) -> Result<(String, NewSource), AppError> {
    let mut spec = SourceSpec {
        git: git.to_owned(),
        // Any commit will do for checking the address.
        rev: "0".repeat(40),
        rust: Vec::new(),
    };
    let known = named.iter().find(|(_, s)| s.address() == spec.address());
    if let Some((name, _)) = known {
        if args.pick != Pick::Newest {
            return Err(failed(format!(
                "this project names {} already, as `{name}`, and has one commit of it\n  = help: use `finch update {name}` to change the commit",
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
    let commit = choose_commit(&spec, &args.pick).map_err(failed)?;
    spec.rev.clone_from(&commit.rev);
    Ok((name, Some((git.to_owned(), commit))))
}

/// Without `--git`: the only source, or the one that `--name` names.
fn known_source(args: &AddArgs, named: &SourceTable) -> Result<String, AppError> {
    let names: Vec<&str> = named.keys().map(String::as_str).collect();
    match (&args.name, names.as_slice()) {
        _ if args.pick != Pick::Newest => Err(failed(
            "`--tag`, `--branch` and `--rev` choose a commit of the repository in `--git`",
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

/// Changes the commit of repositories that the project names already.
pub(crate) fn update(
    cwd: &Path,
    args: &UpdateArgs,
    fetch: impl Fn() -> Result<(), AppError>,
) -> Result<(), AppError> {
    let (_, root) = project(cwd, args.manifest_path.as_deref())?;
    let named = sources_of(&root)?;
    let mut edit = Edited::open(root.clone())?;
    let mut changes = Vec::new();
    for name in &args.sources {
        let Some(spec) = named.get(name) else {
            let names: Vec<_> = named.keys().map(String::as_str).collect();
            return Err(failed(format!(
                "there is no `[sources.{name}]`. This project names: {}",
                names.join(", ")
            )));
        };
        let commit = choose_commit(spec, &args.pick).map_err(failed)?;
        if commit.rev == spec.rev {
            changes.push(format!("   Unchanged {name} at {}", short_rev(&spec.rev)));
        } else {
            let (old, new) = (short_rev(&spec.rev), short_rev(&commit.rev));
            changes.push(format!("     Updated {name} from {old} to {new}"));
            edit.set_rev(name, &commit.rev, &commit.about)?;
        }
    }
    edit.write()?;
    match fetch_with_others(&root, &fetch) {
        Err(error) if !needs_permission(&error) => {
            edit.undo()?;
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

/// Fetches, and names the repositories that the new packages need themselves,
/// at the commits that they were written with.
fn fetch_with_others(
    root: &Path,
    fetch: &impl Fn() -> Result<(), AppError>,
) -> Result<(), AppError> {
    loop {
        let uses = match fetch() {
            Err(AppError::Workspace(WorkspaceError::Source(SourceError::Unnamed(uses)))) => uses,
            result => return result,
        };
        let named = sources_of(root)?;
        let mut edit = Edited::open(root.to_path_buf())?;
        let mut added: SourceTable = SourceTable::new();
        for UnnamedUse {
            package,
            name,
            spec,
            ..
        } in &uses
        {
            let same = added.values().find(|s| s.address() == spec.address());
            match same {
                Some(same) if same.rev == spec.rev => continue,
                // Which commit is right is not for a tool to guess.
                Some(_) => {
                    return Err(WorkspaceError::from(SourceError::Unnamed(uses.clone())).into());
                }
                None => {}
            }
            let mut free = name.clone();
            while named.contains_key(&free) || added.contains_key(&free) {
                free.push('_');
            }
            edit.set_source(
                &free,
                spec.address(),
                &spec.rev,
                &format!("used by {package}"),
            )?;
            eprintln!(
                "       Added {free} ({}), which {package} uses",
                spec.address()
            );
            added.insert(free, spec.clone());
        }
        edit.write()?;
    }
}
