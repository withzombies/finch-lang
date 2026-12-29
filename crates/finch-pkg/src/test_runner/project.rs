//! The packages that `finch mutate` and `finch fuzz` work on. Both also take a folder
//! of sources without a manifest.

use std::path::{Path, PathBuf};

use finchc::DriverError;
use finchc::live::ScopedDir;

use crate::linker::BuildError;
use crate::manifest::MANIFEST_FILE_NAME;
use crate::sources::SourceAccess;
use crate::workspace::Workspace;

/// How the arguments name the project.
pub(super) struct Named<'a> {
    /// A package, a file or folder in its `src`, or a folder without a manifest.
    pub path: Option<&'a Path>,
    pub manifest: Option<&'a Path>,
    pub package: Option<&'a str>,
    pub workspace: bool,
    pub target: Option<&'a str>,
    pub offline: bool,
}

pub(super) struct Project {
    pub ws: Workspace,
    pub packages: Vec<String>,
    /// The part of the package that the path names.
    pub within: Option<PathBuf>,
    /// Holds what is built for a folder without a manifest.
    output: Option<ScopedDir>,
}

impl Project {
    pub(super) fn find(named: &Named<'_>, cwd: &Path) -> Result<Self, BuildError> {
        let access = if named.offline {
            SourceAccess::Offline
        } else {
            SourceAccess::Download
        };
        let mut manifest = named.manifest.map(Path::to_path_buf);
        let mut within = None;
        if let Some(path) = named.path {
            let path = cwd.join(path);
            let path = path
                .canonicalize()
                .map_err(DriverError::io("open", &path))?;
            let is_manifest = path.ends_with(MANIFEST_FILE_NAME);
            if is_manifest || path.join(MANIFEST_FILE_NAME).is_file() {
                manifest = Some(path);
            } else if let Some(package) = package_of(&path) {
                manifest = Some(package);
                within = Some(path);
            } else {
                let output = ScopedDir::create()?;
                let ws = Workspace::of_folder(&path, output.path(), named.target)?;
                return Ok(Self {
                    packages: ws.members.clone(),
                    ws,
                    within: None,
                    output: Some(output),
                });
            }
        }
        let ws = Workspace::discover(cwd, manifest.as_deref(), named.target, access)?;
        let packages = ws.select_packages(named.package, named.workspace)?;
        Ok(Self {
            ws: ws.with_dev_dependencies(&packages)?,
            packages,
            within,
            output: None,
        })
    }

    /// What it builds stays after the command.
    pub(super) fn has_target(&self) -> bool {
        self.output.is_none()
    }
}

/// The manifest of the package that has `path` in its `src`.
fn package_of(path: &Path) -> Option<PathBuf> {
    let mut folders = path.ancestors();
    let package = folders.find(|folder| folder.join(MANIFEST_FILE_NAME).is_file())?;
    let is_source = path.starts_with(package.join("src"));
    is_source.then(|| package.join(MANIFEST_FILE_NAME))
}
