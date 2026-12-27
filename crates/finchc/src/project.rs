//! Single-file (`swiftc`-style) and `finch.toml` directory (`cargo`-style)
//! project resolution, local Finch path `[dependencies]`, and `[rust.<pkg>]`
//! binding integration.

use core::fmt;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use finch_abi::{SupportedTarget, TargetError};
use finch_bindgen::{BindgenError, CargoPolicy, ResolvedRustDep, RustImport};
use finch_project::{
    CACHE_DIR_NAME, DependencySpec, FinchManifest, MANIFEST_FILE_NAME, validate_target,
};
use finch_sema::{
    ExternalModuleSummary, ImportGraph, ModuleInput, PackageInput, load_directory_input,
    source_root_of,
};

use crate::scaffold::package_name_for;

/// Mode under which a Finch input was loaded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProjectKind {
    SingleFile,
    ManifestPackage,
    Directory,
}

/// A local Finch path `[dependencies]` entry. The entries of a project are in
/// bottom-up topological order, and their modules are in its `package_input`.
#[derive(Debug, Clone)]
pub struct ResolvedFinchDep {
    pub package_name: String,
    pub import_name: String,
    /// The summaries of the Rust bindings this package declares itself.
    pub rust_externals: Vec<ExternalModuleSummary>,
}

/// Complete loaded Finch project ready for parsing, semantic checking,
/// MIR lowering, and native linking.
#[derive(Debug, Clone)]
pub struct LoadedProject {
    pub kind: ProjectKind,
    pub target: SupportedTarget,
    pub default_binary_name: String,
    pub default_output_dir: PathBuf,
    pub cache_dir: Option<PathBuf>,
    pub package_input: PackageInput,
    pub finch_deps: Vec<ResolvedFinchDep>,
    pub rust_deps: Vec<ResolvedRustDep>,
}

impl LoadedProject {
    /// A project of one package: a single file or a directory without a manifest.
    fn without_dependencies(
        kind: ProjectKind,
        target: SupportedTarget,
        default_binary_name: String,
        default_output_dir: PathBuf,
        cache_dir: Option<PathBuf>,
        package_input: PackageInput,
    ) -> Self {
        Self {
            kind,
            target,
            default_binary_name,
            default_output_dir,
            cache_dir,
            package_input,
            finch_deps: Vec::new(),
            rust_deps: Vec::new(),
        }
    }

    /// Returns the default executable output path when `-o` is omitted.
    pub fn default_output_path(&self) -> PathBuf {
        self.default_output_dir.join(&self.default_binary_name)
    }

    /// Returns the directory in which Rust wrapper crates are built.
    /// Falls back to a subdirectory of the system temp dir for single-file builds.
    pub fn effective_cache_dir(&self) -> PathBuf {
        self.cache_dir
            .clone()
            .unwrap_or_else(|| std::env::temp_dir().join("finchc-cache"))
    }
}

/// Errors produced while resolving a single file or `finch.toml` project.
#[derive(Debug)]
pub enum ProjectError {
    Target(TargetError),
    Bindgen(BindgenError),
    PathNotFound {
        path: PathBuf,
    },
    UnsupportedFileExtension {
        path: PathBuf,
    },
    NoManifestInCwd {
        cwd: PathBuf,
    },
    NoSourceFiles {
        root: PathBuf,
    },
    UnsupportedRegistryDependency {
        package: String,
        dependency: String,
        version: String,
    },
    /// `finchc` compiles folders. Repositories and their lock are for `finch`.
    PackageFromRepository {
        dependency: String,
    },
    CyclicPathDependency {
        chain: Vec<PathBuf>,
    },
    Io {
        path: PathBuf,
        source: std::io::Error,
    },
}

crate::wrap_errors!(ProjectError {
    Target(TargetError),
    Bindgen(BindgenError),
    Bindgen(finch_project::Error),
});

impl ProjectError {
    fn io(path: &Path) -> impl FnOnce(std::io::Error) -> Self {
        move |source| Self::Io {
            path: path.to_path_buf(),
            source,
        }
    }
}

impl fmt::Display for ProjectError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Target(err) => write!(f, "{err}"),
            Self::Bindgen(err) => write!(f, "{err}"),
            Self::PathNotFound { path } => {
                write!(f, "input path `{}` does not exist", path.display())
            }
            Self::UnsupportedFileExtension { path } => write!(
                f,
                "expected a `.finch` source file, `finch.toml`, or directory, found `{}`",
                path.display()
            ),
            Self::NoManifestInCwd { cwd } => write!(
                f,
                "no `finch.toml` found in `{}`; pass a `.finch` file path or run `finchc init`",
                cwd.display()
            ),
            Self::NoSourceFiles { root } => write!(
                f,
                "no `.finch` source files found under `{}`",
                root.display()
            ),
            Self::UnsupportedRegistryDependency {
                package,
                dependency,
                version,
            } => write!(
                f,
                "dependency `{dependency} = \"{version}\"` in `{package}` has no `path`: registry Finch dependencies are not yet supported (use `{dependency} = {{ path = \"...\" }}`)"
            ),
            Self::PackageFromRepository { dependency } => write!(
                f,
                "`{dependency}` comes from a repository in `[sources]`, which `finchc` does not read. Use `finch` for this project"
            ),
            Self::CyclicPathDependency { chain } => {
                let rendered: Vec<String> = chain.iter().map(|p| p.display().to_string()).collect();
                write!(
                    f,
                    "cyclic Finch path dependency detected: {}",
                    rendered.join(" -> ")
                )
            }
            Self::Io { path, source } => {
                write!(f, "I/O error at `{}`: {source}", path.display())
            }
        }
    }
}

impl std::error::Error for ProjectError {}

/// Loads either a single `.finch` file, a `finch.toml` package, or a bare
/// directory of `.finch` files, validating the target triple upfront.
pub fn load_project(
    input_path: Option<&Path>,
    explicit_target: Option<&str>,
) -> Result<LoadedProject, ProjectError> {
    load_project_for(input_path, explicit_target, ImportGraph::Production)
}

/// Load the selected root package's development dependencies only for tests.
pub fn load_project_for(
    input_path: Option<&Path>,
    explicit_target: Option<&str>,
    graph: ImportGraph,
) -> Result<LoadedProject, ProjectError> {
    // Reject unsupported explicit targets upfront before touching any files.
    // The host is checked only where no manifest can name the target.
    let explicit = explicit_target
        .map(|triple| validate_target(Some(triple)))
        .transpose()?;
    let target = || explicit.map_or_else(|| validate_target(None), Ok);

    let resolved_path = match input_path {
        Some(p) => p.to_path_buf(),
        None => {
            let cwd = std::env::current_dir().map_err(ProjectError::io(&PathBuf::from(".")))?;
            let manifest = cwd.join(MANIFEST_FILE_NAME);
            if manifest.is_file() {
                cwd
            } else {
                return Err(ProjectError::NoManifestInCwd { cwd });
            }
        }
    };

    if !resolved_path.exists() {
        return Err(ProjectError::PathNotFound {
            path: resolved_path,
        });
    }

    if resolved_path.is_file() {
        if resolved_path.file_name().and_then(|s| s.to_str()) == Some(MANIFEST_FILE_NAME) {
            let manifest_dir = parent_or_dot(&resolved_path);
            return load_manifest_project(manifest_dir, &resolved_path, explicit_target, graph);
        }
        if resolved_path.extension().and_then(|s| s.to_str()) == Some("finch") {
            return load_single_file_project(&resolved_path, target()?);
        }
        return Err(ProjectError::UnsupportedFileExtension {
            path: resolved_path,
        });
    }

    // Directory input: check for `finch.toml`.
    let manifest_path = resolved_path.join(MANIFEST_FILE_NAME);
    if manifest_path.is_file() {
        load_manifest_project(&resolved_path, &manifest_path, explicit_target, graph)
    } else {
        load_bare_directory_project(&resolved_path, target()?)
    }
}

fn load_single_file_project(
    file_path: &Path,
    target: SupportedTarget,
) -> Result<LoadedProject, ProjectError> {
    let source = fs::read_to_string(file_path).map_err(ProjectError::io(file_path))?;

    let stem = file_path
        .file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("main")
        .to_string();

    let package_input = PackageInput::single_file(file_path.display().to_string(), source);
    let default_output_dir =
        std::env::current_dir().unwrap_or_else(|_| parent_or_dot(file_path).to_path_buf());

    Ok(LoadedProject::without_dependencies(
        ProjectKind::SingleFile,
        target,
        stem,
        default_output_dir,
        None,
        package_input,
    ))
}

fn load_bare_directory_project(
    root_dir: &Path,
    target: SupportedTarget,
) -> Result<LoadedProject, ProjectError> {
    let pkg_name = root_dir
        .file_name()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .map_or_else(|| "main".to_string(), |_| package_name_for(root_dir, false));

    let src_root = source_root_of(root_dir);

    let package_input =
        load_directory_input(&src_root, &pkg_name).map_err(ProjectError::io(&src_root))?;
    if package_input.modules.is_empty() {
        return Err(ProjectError::NoSourceFiles { root: src_root });
    }

    Ok(LoadedProject::without_dependencies(
        ProjectKind::Directory,
        target,
        pkg_name,
        root_dir.join("target"),
        Some(root_dir.join(CACHE_DIR_NAME)),
        package_input,
    ))
}

fn load_manifest_project(
    manifest_dir: &Path,
    manifest_path: &Path,
    explicit_target: Option<&str>,
    graph: ImportGraph,
) -> Result<LoadedProject, ProjectError> {
    let (mut manifest, target) = FinchManifest::from_path(manifest_path, explicit_target)?;
    if graph == ImportGraph::Tests {
        for (name, spec) in std::mem::take(&mut manifest.dev_dependencies) {
            manifest.dependencies.entry(name).or_insert(spec);
        }
    }

    let source_root = source_root_of(manifest_dir);

    let mut package_input = load_directory_input(&source_root, &manifest.package.name)
        .map_err(ProjectError::io(&source_root))?;
    if package_input.modules.is_empty() {
        return Err(ProjectError::NoSourceFiles { root: source_root });
    }

    let mut rust_deps = Vec::new();
    let cargo = CargoPolicy::read(manifest_dir).map_err(|message| BindgenError::Io {
        path: manifest_dir.to_path_buf(),
        message,
    })?;

    // 1. Resolve `[rust.<pkg>]` bindings declared on the root manifest.
    collect_rust_deps(
        manifest_dir,
        &manifest,
        (target, &cargo),
        &mut rust_deps,
        &mut package_input.external_modules,
    )?;

    // 2. Recursively resolve local path `[dependencies]` in bottom-up topological order.
    let canonical_root =
        fs::canonicalize(manifest_dir).unwrap_or_else(|_| manifest_dir.to_path_buf());
    let mut stack = vec![canonical_root.clone()];
    let mut visited = BTreeSet::new();
    visited.insert(canonical_root);
    let mut finch_deps = Vec::new();

    resolve_finch_dependencies(
        manifest_dir,
        &manifest,
        (target, &cargo),
        &mut stack,
        &mut visited,
        &mut finch_deps,
        &mut package_input.modules,
        &mut rust_deps,
        &mut package_input.external_modules,
    )?;

    Ok(LoadedProject {
        kind: ProjectKind::ManifestPackage,
        target,
        default_binary_name: manifest.package.name.clone(),
        default_output_dir: manifest_dir.join("target"),
        cache_dir: Some(manifest_dir.join(CACHE_DIR_NAME)),
        package_input,
        finch_deps,
        rust_deps,
    })
}

fn collect_rust_deps(
    manifest_dir: &Path,
    manifest: &FinchManifest,
    (target, cargo): (SupportedTarget, &CargoPolicy),
    rust_deps: &mut Vec<ResolvedRustDep>,
    external_modules: &mut Vec<ExternalModuleSummary>,
) -> Result<BTreeMap<String, u64>, ProjectError> {
    let mut fingerprints = BTreeMap::new();
    for (alias, config) in &manifest.rust {
        let import = RustImport {
            manifest_dir,
            alias,
            config,
            target,
            cargo,
        };
        let dep = ResolvedRustDep::resolve(import)?;
        let fingerprint = dep.binding.summary.fingerprint;
        let name = dep.register(&manifest.package.name, import, rust_deps, external_modules)?;
        fingerprints.insert(format!("rust:{name}"), fingerprint);
    }
    Ok(fingerprints)
}

#[allow(clippy::too_many_arguments)]
fn resolve_finch_dependencies(
    manifest_dir: &Path,
    manifest: &FinchManifest,
    (target, cargo): (SupportedTarget, &CargoPolicy),
    stack: &mut Vec<PathBuf>,
    visited: &mut BTreeSet<PathBuf>,
    finch_deps_out: &mut Vec<ResolvedFinchDep>,
    modules_out: &mut Vec<ModuleInput>,
    rust_deps: &mut Vec<ResolvedRustDep>,
    external_modules: &mut Vec<ExternalModuleSummary>,
) -> Result<(), ProjectError> {
    for (dep_name, dep_spec) in &manifest.dependencies {
        let rel_path = match dep_spec {
            DependencySpec::Version(ver) => {
                return Err(ProjectError::UnsupportedRegistryDependency {
                    package: manifest.package.name.clone(),
                    dependency: dep_name.clone(),
                    version: ver.clone(),
                });
            }
            DependencySpec::Detailed(d) => match &d.path {
                Some(p) => p,
                None if d.from.is_some() => {
                    return Err(ProjectError::PackageFromRepository {
                        dependency: dep_name.clone(),
                    });
                }
                None => {
                    return Err(ProjectError::UnsupportedRegistryDependency {
                        package: manifest.package.name.clone(),
                        dependency: dep_name.clone(),
                        version: d.version.clone().unwrap_or_else(|| "*".to_string()),
                    });
                }
            },
        };

        let dep_dir = if rel_path.is_absolute() {
            rel_path.clone()
        } else {
            manifest_dir.join(rel_path)
        };
        if !dep_dir.is_dir() {
            return Err(ProjectError::PathNotFound { path: dep_dir });
        }

        let canonical_dep = fs::canonicalize(&dep_dir).unwrap_or_else(|_| dep_dir.clone());
        if let Some(pos) = stack.iter().position(|p| p == &canonical_dep) {
            let mut chain = stack.get(pos..).map_or_else(Vec::new, <[PathBuf]>::to_vec);
            chain.push(canonical_dep);
            return Err(ProjectError::CyclicPathDependency { chain });
        }
        if !visited.insert(canonical_dep.clone()) {
            continue;
        }
        stack.push(canonical_dep);

        let dep_manifest_path = dep_dir.join(MANIFEST_FILE_NAME);
        let dep_manifest = if dep_manifest_path.is_file() {
            let (dm, _) =
                FinchManifest::from_path(&dep_manifest_path, Some(target.canonical_triple()))?;
            Some(dm)
        } else {
            None
        };

        let dep_src = source_root_of(&dep_dir);

        let dep_pkg_name = dep_manifest
            .as_ref()
            .map(|m| m.package.name.clone())
            .unwrap_or_else(|| dep_name.clone());

        let dep_input =
            load_directory_input(&dep_src, dep_name).map_err(ProjectError::io(&dep_src))?;
        if dep_input.modules.is_empty() {
            return Err(ProjectError::NoSourceFiles { root: dep_src });
        }

        let mut dep_rust_externals = Vec::new();

        // Resolve transitive dependencies first so `finch_deps_out` is bottom-up topological.
        if let Some(dm) = &dep_manifest {
            let dep_rust_fingerprints =
                collect_rust_deps(&dep_dir, dm, (target, cargo), rust_deps, external_modules)?;
            // The program links each wrapper once. These are this package's own.
            let own = external_modules.iter().filter(|m| {
                let key = format!("rust:{}", m.package_name);
                matches!(m.origin, finch_sema::ExternalOrigin::Rust(_))
                    && dep_rust_fingerprints.contains_key(&key)
            });
            dep_rust_externals.extend(own.cloned());
            resolve_finch_dependencies(
                &dep_dir,
                dm,
                (target, cargo),
                stack,
                visited,
                finch_deps_out,
                modules_out,
                rust_deps,
                external_modules,
            )?;
        }

        for mut m in dep_input.modules {
            m.package_name = Some(dep_pkg_name.clone());
            modules_out.push(m);
        }

        finch_deps_out.push(ResolvedFinchDep {
            package_name: dep_pkg_name,
            import_name: dep_name.clone(),
            rust_externals: dep_rust_externals,
        });

        stack.pop();
    }

    Ok(())
}

/// The directory of `path`, or `.` for a bare file name.
pub fn parent_or_dot(path: &Path) -> &Path {
    path.parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
}

#[cfg(test)]
mod tests {
    use super::*;
    use finch_sema::{SemaConfig, check_package};
    use tempfile::TempDir;

    #[test]
    fn loads_single_file_project() {
        let tmp = TempDir::new().expect("tempdir");
        let file = tmp.path().join("answer.finch");
        fs::write(
            &file,
            "func add(_ a: Int, _ b: Int) -> Int { return a + b }\nfunc main() { print(add(19, 23)) }\n",
        )
        .unwrap();

        let proj = load_project(Some(&file), Some("aarch64-apple-darwin")).expect("load file");
        assert_eq!(proj.default_binary_name, "answer");
        assert_eq!(proj.target, SupportedTarget::MacOsArm64);
        assert_eq!(proj.package_input.modules.len(), 1);
        assert!(proj.rust_deps.is_empty());

        let out = check_package(
            &proj.package_input,
            SemaConfig {
                target: proj.target,
            },
        );
        assert!(out.is_ok(), "{:#?}", out.diagnostics.diagnostics());
    }

    #[test]
    fn names_a_bare_directory_package_after_its_folder() {
        let tmp = TempDir::new().expect("tempdir");
        for (folder, name) in [
            ("9-lives", "_9_lives"),
            ("my.app", "my_app"),
            ("tool", "tool"),
        ] {
            let dir = tmp.path().join(folder);
            fs::create_dir_all(dir.join("src")).unwrap();
            fs::write(dir.join("src/main.finch"), "func main() { print(1) }\n").unwrap();

            let proj = load_project(Some(&dir), Some("aarch64-apple-darwin")).expect("load dir");
            assert_eq!(proj.default_binary_name, name);
            assert_eq!(proj.package_input.package_name, name);
            assert_eq!(proj.default_output_dir, dir.join("target"));
            assert!(proj.finch_deps.is_empty() && proj.rust_deps.is_empty());
        }
    }

    #[test]
    fn loads_manifest_project_with_local_finch_dependency_and_rust_binding() {
        let tmp = TempDir::new().expect("tempdir");

        // Local Finch dependency `geometry`
        let geom_dir = tmp.path().join("geometry");
        fs::create_dir_all(geom_dir.join("src")).unwrap();
        fs::write(
            geom_dir.join("finch.toml"),
            "[package]\nname = \"geometry\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        fs::write(
            geom_dir.join("src/point.finch"),
            "pub struct Point {\n    pub let x: Int\n    pub let y: Int\n}\n",
        )
        .unwrap();

        // Local Rust crate `math_rs`
        let math_dir = tmp.path().join("math_rs");
        fs::create_dir_all(math_dir.join("src")).unwrap();
        fs::write(
            math_dir.join("Cargo.toml"),
            "[package]\nname = \"math_rs\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[workspace]\n",
        )
        .unwrap();
        fs::write(
            math_dir.join("src/lib.rs"),
            "pub fn add_ints(a: i64, b: i64) -> i64 { a + b }\npub fn multiply_ints(a: i64, b: i64) -> i64 { a * b }\n",
        )
        .unwrap();

        // Root Finch app importing both `geometry` and `math`
        let app_dir = tmp.path().join("app");
        fs::create_dir_all(app_dir.join("src")).unwrap();
        fs::write(
            app_dir.join("finch.toml"),
            r#"
[package]
name = "app"
version = "0.1.0"

[dependencies]
geometry = { path = "../geometry" }

[rust.math]
crate = "math_rs"
path = "../math_rs"
exports = ["add_ints"]
"#,
        )
        .unwrap();
        fs::write(
            app_dir.join("src/main.finch"),
            r#"
import geometry
import math

func main() {
    let p = geometry.Point(x: 19, y: 23)
    let total = math.addInts(p.x, p.y)
    print(total)
}
"#,
        )
        .unwrap();

        let proj = load_project(Some(&app_dir), Some("aarch64-apple-darwin")).expect("load app");
        assert_eq!(proj.default_binary_name, "app");
        assert_eq!(proj.rust_deps.len(), 1);
        assert_eq!(proj.package_input.external_modules.len(), 1);
        assert_eq!(proj.package_input.modules.len(), 2);

        let out = check_package(
            &proj.package_input,
            SemaConfig {
                target: proj.target,
            },
        );
        assert!(
            out.is_ok(),
            "app using local Finch dep + selected Rust dep should type-check cleanly: {:#?}",
            out.diagnostics.diagnostics()
        );
    }

    #[test]
    fn rejects_unsupported_target_upfront() {
        let tmp = TempDir::new().expect("tempdir");
        let file = tmp.path().join("x.finch");
        fs::write(&file, "func main() {}\n").unwrap();

        let err = load_project(Some(&file), Some("x86_64-pc-windows-msvc"))
            .expect_err("Windows must be rejected upfront");
        assert!(matches!(
            err,
            ProjectError::Bindgen(BindgenError::UnsupportedTarget(_))
        ));
    }

    #[test]
    fn loads_direct_finch_toml_path_and_rejects_cyclic_or_registry_deps() {
        let tmp = TempDir::new().expect("tempdir");

        // Direct `finch.toml` file input works identically to directory input.
        let direct = tmp.path().join("direct");
        fs::create_dir_all(direct.join("src")).unwrap();
        let direct_toml = direct.join("finch.toml");
        fs::write(
            &direct_toml,
            "[package]\nname = \"direct\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        fs::write(direct.join("src/main.finch"), "func main() { print(1) }\n").unwrap();
        let loaded =
            load_project(Some(&direct_toml), Some("aarch64-apple-darwin")).expect("direct toml");
        assert_eq!(loaded.default_binary_name, "direct");

        // Registry dependency without `path` returns UnsupportedRegistryDependency.
        let reg = tmp.path().join("reg");
        fs::create_dir_all(reg.join("src")).unwrap();
        fs::write(
            reg.join("finch.toml"),
            "[package]\nname = \"reg\"\nversion = \"0.1.0\"\n\n[dependencies]\nhttp = \"0.2\"\n",
        )
        .unwrap();
        fs::write(reg.join("src/main.finch"), "func main() {}\n").unwrap();
        assert!(matches!(
            load_project(Some(&reg), Some("aarch64-apple-darwin")),
            Err(ProjectError::UnsupportedRegistryDependency { .. })
        ));

        // Cyclic local path dependencies (`a -> b -> a`) return CyclicPathDependency.
        let a_dir = tmp.path().join("pkg_a");
        let b_dir = tmp.path().join("pkg_b");
        fs::create_dir_all(a_dir.join("src")).unwrap();
        fs::create_dir_all(b_dir.join("src")).unwrap();
        fs::write(
            a_dir.join("finch.toml"),
            "[package]\nname = \"pkg_a\"\nversion = \"0.1.0\"\n\n[dependencies]\npkg_b = { path = \"../pkg_b\" }\n",
        )
        .unwrap();
        fs::write(a_dir.join("src/main.finch"), "func main() {}\n").unwrap();
        fs::write(
            b_dir.join("finch.toml"),
            "[package]\nname = \"pkg_b\"\nversion = \"0.1.0\"\n\n[dependencies]\npkg_a = { path = \"../pkg_a\" }\n",
        )
        .unwrap();
        fs::write(b_dir.join("src/lib.finch"), "pub func f() -> Int { 1 }\n").unwrap();
        assert!(matches!(
            load_project(Some(&a_dir), Some("aarch64-apple-darwin")),
            Err(ProjectError::CyclicPathDependency { .. })
        ));
    }

    /// `finch` refuses these manifests. A list used to become a `version` here.
    #[test]
    fn refuses_the_dependency_entries_that_finch_refuses() {
        let expected =
            "expected a table such as `{ path = \"../name\" }` or `{ from = \"source\" }`";
        let cases = [
            ("[dependencies]\nx = [\"../x\"]\n", expected),
            (
                "[dependencies]\nx = { path = \"../x\", from = \"s\" }\n",
                "invalid dependency `x`: cannot specify both `path` and `from`",
            ),
            (
                "[dependencies]\nx = { workspace = false }\n",
                "invalid dependency `x`: `workspace = false` requires a local `path = \"...\"` or `from = \"...\"`",
            ),
            (
                "[workspace.dependencies]\nx = { path = \"x\", workspace = true }\n",
                expected,
            ),
        ];
        for (tables, reason) in cases {
            let tmp = TempDir::new().expect("tempdir");
            fs::create_dir_all(tmp.path().join("src")).unwrap();
            fs::write(tmp.path().join("src/main.finch"), "func main() {}\n").unwrap();
            let manifest = format!("[package]\nname = \"app\"\nversion = \"0.1.0\"\n{tables}");
            fs::write(tmp.path().join("finch.toml"), manifest).unwrap();

            let refused = load_project(Some(tmp.path()), Some("aarch64-apple-darwin"));
            let Err(ProjectError::Bindgen(error)) = refused else {
                panic!("`{tables}` must be refused as a manifest error");
            };
            assert!(error.to_string().contains(reason), "{tables}: {error}");
        }
    }

    /// Decision 191: `node_modules` is a module like any other directory. A
    /// dot-directory and `target` are no modules, and the program checks.
    #[test]
    #[cfg_attr(miri, ignore = "reads and writes files")]
    fn a_directory_named_node_modules_is_a_module() {
        let tmp = TempDir::new().expect("tempdir");
        let root = tmp.path().join("birds");
        for dir in ["node_modules", "target", ".cache"] {
            fs::create_dir_all(root.join(dir)).unwrap();
            fs::write(
                root.join(dir).join("count.finch"),
                "pub func count() -> Int { 3 }\n",
            )
            .unwrap();
        }
        fs::write(
            root.join("main.finch"),
            "import birds.node_modules\nfunc main() { print(node_modules.count()) }\n",
        )
        .unwrap();

        let project = load_project(Some(&root), Some("aarch64-apple-darwin")).expect("load");
        let names: Vec<&str> = project
            .package_input
            .modules
            .iter()
            .map(|module| module.name.as_str())
            .collect();
        assert_eq!(names, ["birds", "birds.node_modules"]);
        let target = project.target;
        let checked = check_package(&project.package_input, SemaConfig { target });
        assert!(checked.is_ok(), "{:#?}", checked.diagnostics.diagnostics());

        // Reject: `target` holds build output, so its file is no module.
        fs::write(
            root.join("main.finch"),
            "import birds.node_modules\nimport target\nfunc main() { print(node_modules.count()) }\n",
        )
        .unwrap();
        let project = load_project(Some(&root), Some("aarch64-apple-darwin")).expect("load");
        let refused = check_package(&project.package_input, SemaConfig { target });
        let errors = refused.diagnostics.diagnostics();
        assert_eq!(errors.len(), 1, "{errors:#?}");
        assert_eq!(errors[0].code.map(|code| code.as_str()), Some("E0203"));
        assert_eq!(errors[0].message, "unknown module `target`");
        let (file, place) = errors[0]
            .primary_span()
            .and_then(|span| refused.source_map.lookup_span_start(span))
            .expect("the place of the import");
        assert!(file.name().ends_with("birds/main.finch"), "{}", file.name());
        assert_eq!((place.line, place.col), (2, 1));
    }
}
