//! Search a declared workspace only for an explicit Find Usages request.
//! Different analyses can assign the same DefId to unrelated declarations.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use finch_bindgen::{FinchManifest, WorkspaceSection, is_workspace_only_manifest};
use finch_sema::collect::DefKind;

use super::{
    AnalysisSnapshot, PackageRootKey, Workspace, apply_overlays_to_package,
    canonical_or_normalized, find_enclosing_workspace, load_bounded_directory_input,
    read_single_file_source, resolve_dep_dir,
};
use crate::analysis::goto::{self, SymbolTarget};
use crate::protocol::{Location, Position};

#[derive(PartialEq, Eq)]
enum Kind {
    Definition(DefKind),
    Field,
    Case,
}

#[derive(PartialEq, Eq)]
struct Declaration {
    location: Location,
    kind: Kind,
    name: String,
}

/// Only declarations in public source can have callers in another package.
/// Locals, builtins and Rust bindings stay on the single-snapshot path.
fn declaration(snap: &AnalysisSnapshot, target: &SymbolTarget) -> Option<Declaration> {
    let (owner, kind, name) = match target {
        SymbolTarget::Def(id) => {
            let info = snap.ctx.defs.get(id)?;
            (*id, Kind::Definition(info.kind), &info.name)
        }
        SymbolTarget::EnumCase {
            enum_def,
            case_name,
            ..
        } => (*enum_def, Kind::Case, case_name),
        SymbolTarget::Field {
            owner_def,
            field_index,
            field_name,
        } => {
            let fields = snap
                .ctx
                .structs
                .get(owner_def)
                .map(|s| &s.fields)
                .or_else(|| snap.ctx.classes.get(owner_def).map(|c| &c.fields))?;
            if !fields.get(*field_index)?.vis.is_pub() {
                return None;
            }
            (*owner_def, Kind::Field, field_name)
        }
        SymbolTarget::Local { .. } | SymbolTarget::Module(_) => return None,
    };
    let info = snap.ctx.defs.get(&owner)?;
    if !info.vis.is_pub()
        || info.span.is_dummy()
        || snap.embedded_stdlib_files.contains(&info.span.file)
        || snap.external_def_locations.contains_key(&owner)
    {
        return None;
    }
    Some(Declaration {
        location: goto::definition_location(snap, target)?,
        kind,
        name: name.clone(),
    })
}

fn manifest_dir(key: &PackageRootKey) -> Option<&Path> {
    match key {
        PackageRootKey::Manifest { manifest_dir, .. }
        | PackageRootKey::ManifestStandalone { manifest_dir, .. } => Some(manifest_dir),
        _ => None,
    }
}

/// A snapshot also contains the source of imported libraries, which may
/// live outside this workspace. Only report the member's own occurrences.
fn owns(snap: &AnalysisSnapshot, location: &Location) -> bool {
    snap.file_id_for_uri(&location.uri)
        .and_then(|fid| snap.module_for_file(fid))
        .and_then(|mid| snap.ctx.modules.get(&mid))
        .is_some_and(|module| module.package_id == snap.ctx.package_id)
}

impl Workspace {
    pub(crate) fn references(&mut self, uri: &str, pos: Position, include: bool) -> Vec<Location> {
        let Some(mut snap) = self.snapshot_for_uri(uri) else {
            return Vec::new();
        };
        let Some(key) = self.uri_to_package.get(uri) else {
            return goto::find_references(&snap, uri, pos, include);
        };
        let Some(dir) = manifest_dir(key) else {
            return goto::find_references(&snap, uri, pos, include);
        };

        // Edits refresh the defining package only. A dependency can introduce
        // a previously missing name or change the type returned to a caller.
        let resolve = |snap: &AnalysisSnapshot| {
            let (target, _) = goto::resolve_symbol_at_position(snap, uri, pos)?;
            let decl = declaration(snap, &target);
            Some((target, decl))
        };
        let mut resolved = resolve(&snap);
        let refresh = match &resolved {
            Some((_, Some(item))) => !owns(&snap, &item.location),
            None => self
                .open_docs
                .keys()
                .any(|u| self.uri_to_package.get(u) != Some(key)),
            _ => false,
        };
        if refresh {
            snap = self.read_snapshot(key, Some(uri));
            resolved = resolve(&snap);
        }
        let Some((target, decl)) = resolved else {
            return Vec::new();
        };
        let mut hits = goto::references_to(&snap, &target, include);
        if let Some(item) = decl
            && let Some(ws) = find_enclosing_workspace(dir)
            && let PackageRootKey::Manifest {
                manifest_dir: owner,
                ..
            } = self.discover_package_root(&item.location.uri)
        {
            let members = self.reference_members(dir, &owner, &ws);
            if members.contains(dir) {
                hits.retain(|loc| owns(&snap, loc) || loc == &item.location);
            }
            for member in members {
                for other in self.reference_targets(&member) {
                    if &other != key {
                        self.extend_references(&other, &item, &mut hits);
                    }
                }
            }
        }
        goto::dedup_and_sort_locations(&mut hits);
        hits
    }

    fn extend_references(
        &self,
        key: &PackageRootKey,
        item: &Declaration,
        hits: &mut Vec<Location>,
    ) {
        // Text can rule out an explicit use, never establish one. Constructors,
        // operators and implicit trait calls need not spell their declaration.
        if matches!(
            item.kind,
            Kind::Field
                | Kind::Case
                | Kind::Definition(
                    DefKind::FreeFunc
                        | DefKind::InherentMethod
                        | DefKind::StaticMethod
                        | DefKind::ModuleLet
                        | DefKind::ComputedProp
                )
        ) && !self.mentions(key, &item.name)
        {
            return;
        }
        let candidate = self.read_snapshot(key, None);
        let loc = &item.location;
        // Resolve this declaration in the candidate's own semantic context.
        // URI lookup also accepts the canonical path of a live buffer.
        let Some((symbol, _)) =
            goto::resolve_symbol_at_position(&candidate, &loc.uri, loc.range.start)
        else {
            return;
        };
        if declaration(&candidate, &symbol).as_ref() == Some(item) {
            hits.extend(
                goto::references_to(&candidate, &symbol, false)
                    .into_iter()
                    .filter(|loc| owns(&candidate, loc)),
            );
        }
    }

    /// Reuse the loader's boundaries and overlays without analyzing imports,
    /// binding Rust crates or compiling every dependent in a large workspace.
    fn mentions(&self, key: &PackageRootKey, name: &str) -> bool {
        match key {
            PackageRootKey::ManifestStandalone { canonical_file, .. } => {
                read_single_file_source(canonical_file, &self.open_docs, None)
                    .1
                    .contains(name)
            }
            PackageRootKey::Manifest {
                source_root,
                has_src_dir,
                ..
            } => {
                let mut input = load_bounded_directory_input(source_root, "main", *has_src_dir);
                apply_overlays_to_package(
                    source_root,
                    "main",
                    *has_src_dir,
                    &mut input,
                    &self.open_docs,
                );
                input
                    .modules
                    .iter()
                    .flat_map(|m| &m.files)
                    .any(|(_, text)| text.contains(name))
            }
            _ => true,
        }
    }

    /// Read the workspace's member list, never recursively search an editor
    /// folder for manifests. A package at the workspace root is also a member.
    fn reference_members(
        &self,
        origin: &Path,
        owner: &Path,
        ws: &(PathBuf, WorkspaceSection),
    ) -> BTreeSet<PathBuf> {
        let (root, section) = ws;
        let mut members: BTreeSet<_> = section
            .members
            .iter()
            .map(|path| canonical_or_normalized(&root.join(path)))
            .collect();
        if !is_workspace_only_manifest(&root.join("finch.toml")) {
            members.insert(root.clone());
        }
        if !members.contains(origin) || !members.contains(owner) {
            return BTreeSet::new();
        }
        // A caller can use a public method on a value returned through an
        // intermediate package without spelling an import of its owner.
        let mut users: BTreeMap<PathBuf, Vec<&PathBuf>> = BTreeMap::new();
        let mut tests = Vec::new();
        for dir in &members {
            let Ok((manifest, _)) = FinchManifest::from_path(
                &dir.join("finch.toml"),
                Some(self.target.canonical_triple()),
            ) else {
                continue;
            };
            let resolve = |(name, dep): (&String, _)| {
                resolve_dep_dir(dir, name, dep, Some(ws)).map(|p| canonical_or_normalized(&p))
            };
            for dep in manifest.dependencies.iter().filter_map(resolve) {
                users.entry(dep).or_default().push(dir);
            }
            for dep in manifest.dev_dependencies.iter().filter_map(resolve) {
                tests.push((dep, dir));
            }
        }
        let mut reachable = BTreeSet::from([owner.to_owned()]);
        let mut pending = vec![owner];
        while let Some(dep) = pending.pop() {
            for user in users.remove(dep).unwrap_or_default() {
                if reachable.insert(user.clone()) {
                    pending.push(user);
                }
            }
        }
        // The package loader follows dev dependencies only at the root.
        let mut result = reachable.clone();
        for (dep, user) in tests {
            if reachable.contains(&dep) {
                result.insert(user.clone());
            }
        }
        result
    }

    /// Secondary binaries and integration tests have their own root module.
    /// Include newly created, unsaved targets as well as files on disk.
    fn reference_targets(&self, dir: &Path) -> Vec<PackageRootKey> {
        let manifest_path = dir.join("finch.toml");
        let mut source_root = dir.join("src");
        let has_src_dir = source_root.is_dir();
        if !has_src_dir {
            source_root = dir.to_owned();
        }
        let mut targets = vec![PackageRootKey::Manifest {
            manifest_dir: dir.to_owned(),
            manifest_path: manifest_path.clone(),
            source_root: source_root.clone(),
            has_src_dir,
        }];
        if !has_src_dir {
            return targets;
        }
        for folder in [source_root.join("bin"), dir.join("tests")] {
            let mut files = BTreeSet::new();
            if let Ok(entries) = fs::read_dir(&folder) {
                for file in entries.flatten() {
                    if file.file_type().is_ok_and(|ty| ty.is_file()) {
                        files.insert(file.path());
                    }
                }
            }
            for doc in self.open_docs.values() {
                if let Some(path) = &doc.canonical_path
                    && path.parent() == Some(&folder)
                {
                    files.insert(path.clone());
                }
            }
            for file in files {
                if file.extension().is_some_and(|ext| ext == "finch") {
                    targets.push(PackageRootKey::ManifestStandalone {
                        manifest_dir: dir.to_owned(),
                        manifest_path: manifest_path.clone(),
                        source_root: source_root.clone(),
                        canonical_file: file,
                    });
                }
            }
        }
        targets
    }
}
