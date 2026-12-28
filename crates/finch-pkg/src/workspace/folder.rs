//! A folder of sources without a manifest, such as a module of the library.

use std::collections::BTreeMap;
use std::path::Path;

use finch_bindgen::CargoPolicy;
use finch_project::validate_target;
use finchc::scaffold::package_name_for;

use super::{PackageInfo, Workspace, WorkspaceError, discover_package_targets};
use crate::sources::{ProjectSources, SourceAccess, SourceError};

impl Workspace {
    /// `folder` as a package alone, with the name that `finchc test` gives it.
    /// What is built goes to `output`, so that nothing stays beside the sources.
    pub(crate) fn of_folder(
        folder: &Path,
        output: &Path,
        target: Option<&str>,
    ) -> Result<Self, WorkspaceError> {
        let name = package_name_for(folder, false);
        let package = PackageInfo {
            name: name.clone(),
            version: String::new(),
            manifest_dir: folder.to_path_buf(),
            manifest_path: folder.to_path_buf(),
            manifest_source: String::new(),
            target_override: None,
            is_workspace_member: false,
            targets: discover_package_targets(folder, &name)?,
            dependencies: BTreeMap::new(),
            dev_dependencies: BTreeMap::new(),
            rust_deps: BTreeMap::new(),
            files: BTreeMap::new(),
        };
        Ok(Self {
            workspace_root: None,
            root_dir: folder.to_path_buf(),
            target_dir: output.join("target"),
            cache_dir: output.join("cache"),
            shared: None,
            sources: ProjectSources::new(folder, &BTreeMap::new(), SourceAccess::Offline)?,
            cargo: CargoPolicy::read(folder).map_err(SourceError::Failed)?,
            members: vec![name.clone()],
            current_package: Some(name.clone()),
            packages: BTreeMap::from([(name.clone(), package)]),
            dir_to_name: BTreeMap::from([(folder.to_path_buf(), name)]),
            target: validate_target(target)?,
        })
    }
}
