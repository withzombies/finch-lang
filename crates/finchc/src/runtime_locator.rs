//! Locator for the native Finch runtime static library (`libfinch_rt.a`).
//!
//! Search precedence:
//! 1. Explicit `--runtime-lib <path>` (fails immediately with a clean diagnostic
//!    if missing; never panics or silently falls back; historical design archive: `book/plan.md`).
//! 2. `FINCH_RT_LIB` environment variable (fails cleanly if set but missing).
//! 3. Sibling `libfinch_rt.a` next to the `finchc` executable (or `../lib/` /
//!    `../<profile>/`). For a Linux cross build, search the target-specific
//!    `../lib/<triple>/` or `../<triple>/<profile>/` instead.
//! 4. Inside a Finch compiler Cargo workspace (`crates/finch-rt/Cargo.toml`):
//!    reuses `target/<profile>/libfinch_rt.a` or builds it via `cargo build -p finch-rt`.
//!    Linux cross builds add `--target <triple>` and search `target/<triple>/<profile>/`.
//! 5. After `cargo install`, which copies executables only: the checkout that
//!    built this compiler. Reuses or builds its release archive as in step 4.

mod archive;

use core::fmt;
use finch_abi::SupportedTarget;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Environment variable overriding the default `libfinch_rt.a` search path.
pub const FINCH_RT_LIB_ENV: &str = "FINCH_RT_LIB";

/// Canonical static archive filename for `finch-rt`.
pub const RUNTIME_LIB_NAME: &str = "libfinch_rt.a";

/// Configuration for locating `libfinch_rt.a`.
#[derive(Debug, Clone, Default)]
pub struct RuntimeSearchConfig {
    /// Target selected by the compiler. Standalone lookups can leave this
    /// unspecified to search the host paths and check the export table only.
    pub target: Option<SupportedTarget>,
    /// Explicit path passed via `--runtime-lib <path>`.
    pub explicit_path: Option<PathBuf>,
    /// Override for `FINCH_RT_LIB` (when `None`, reads process env).
    pub env_override: Option<Option<PathBuf>>,
    /// Override for `current_exe()` (for deterministic unit testing).
    pub exe_path_override: Option<PathBuf>,
    /// Override for the Finch compiler workspace root search start directory.
    pub workspace_search_start: Option<PathBuf>,
    /// Override for the checkout that built this compiler (for unit testing).
    pub source_checkout_override: Option<PathBuf>,
    /// Prefer release profile (`target/release/libfinch_rt.a`).
    pub release: bool,
    /// Allow invoking `cargo build -p finch-rt` when inside the Finch workspace.
    pub allow_cargo_build: bool,
}

/// Errors produced while locating or building `libfinch_rt.a`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RuntimeLocateError {
    /// User passed `--runtime-lib <path>` pointing to a non-existent or non-file path.
    ExplicitMissing { path: PathBuf },
    /// `FINCH_RT_LIB` env var points to a non-existent or non-file path.
    EnvMissing { path: PathBuf },
    /// Auto-building `finch-rt` via `cargo build -p finch-rt` failed.
    CargoBuildFailed {
        workspace_root: PathBuf,
        status_code: Option<i32>,
        stderr: String,
    },
    /// The archive predates a required runtime helper or has no readable index.
    Incompatible { path: PathBuf, reason: String },
    /// Exhausted all search locations without finding `libfinch_rt.a`.
    NotFound { searched: Vec<PathBuf> },
}

impl fmt::Display for RuntimeLocateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ExplicitMissing { path } => write!(
                f,
                "runtime library `{}` specified by `--runtime-lib` does not exist; build `finch-rt` (`cargo build -p finch-rt`) or pass a valid path to `libfinch_rt.a`",
                path.display()
            ),
            Self::EnvMissing { path } => write!(
                f,
                "runtime library `{}` specified by `{FINCH_RT_LIB_ENV}` does not exist",
                path.display()
            ),
            Self::CargoBuildFailed {
                workspace_root,
                status_code,
                stderr,
            } => write!(
                f,
                "failed to build `finch-rt` in workspace `{}` (status: {:?}): {}",
                workspace_root.display(),
                status_code,
                stderr.trim()
            ),
            Self::Incompatible { path, reason } => write!(
                f,
                "incompatible Finch runtime `{}` ({reason}). Rebuild `finch-rt` with this compiler's sources and update `FINCH_RT_LIB` or reinstall the toolchain",
                path.display()
            ),
            Self::NotFound { searched } => {
                writeln!(
                    f,
                    "could not locate Finch runtime static library `{RUNTIME_LIB_NAME}`"
                )?;
                if !searched.is_empty() {
                    writeln!(f, "searched:")?;
                    for p in searched {
                        writeln!(f, "  - {}", p.display())?;
                    }
                }
                write!(
                    f,
                    "hint: pass `--runtime-lib <path>`, set `{FINCH_RT_LIB_ENV}`, or run `cargo build -p finch-rt`"
                )
            }
        }
    }
}

impl std::error::Error for RuntimeLocateError {}

fn checked(path: &Path, target: Option<SupportedTarget>) -> Result<PathBuf, RuntimeLocateError> {
    archive::check(path, target).map_err(|reason| RuntimeLocateError::Incompatible {
        path: path.to_owned(),
        reason,
    })?;
    Ok(path.to_owned())
}

/// Locates `libfinch_rt.a` using the given [`RuntimeSearchConfig`].
pub fn locate_runtime_lib(config: &RuntimeSearchConfig) -> Result<PathBuf, RuntimeLocateError> {
    let checked = |path: &Path| checked(path, config.target);
    // 1. Explicit `--runtime-lib <path>` takes absolute priority and NEVER silently falls back.
    if let Some(explicit) = &config.explicit_path {
        if explicit.is_file() {
            return checked(explicit);
        }
        return Err(RuntimeLocateError::ExplicitMissing {
            path: explicit.clone(),
        });
    }

    // 2. `FINCH_RT_LIB` environment variable.
    let env_val = match &config.env_override {
        Some(overridden) => overridden.clone(),
        None => std::env::var_os(FINCH_RT_LIB_ENV)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from),
    };
    if let Some(env_path) = env_val {
        if env_path.is_file() {
            return checked(&env_path);
        }
        return Err(RuntimeLocateError::EnvMissing { path: env_path });
    }

    let mut searched = Vec::new();
    let mut stale = None;
    let mut usable = |candidate: &Path| {
        if !candidate.is_file() {
            return false;
        }
        match checked(candidate) {
            Ok(_) => true,
            Err(error) => {
                stale.get_or_insert(error);
                false
            }
        }
    };
    let profile = if config.release { "release" } else { "debug" };
    let fallback_profile = if config.release { "debug" } else { "release" };

    // Host and target archives export identical C names. A Linux cross
    // build must never borrow an adjacent native archive or build one.
    let cross = config
        .target
        .filter(|&target| {
            target != SupportedTarget::MacOsArm64 && SupportedTarget::host().ok() != Some(target)
        })
        .map(SupportedTarget::canonical_triple);

    // 3. Sibling `libfinch_rt.a` next to `finchc` executable.
    let exe_path = config
        .exe_path_override
        .clone()
        .or_else(|| std::env::current_exe().ok());
    if let Some(exe) = &exe_path
        && let Some(exe_dir) = exe.parent()
    {
        let mut sibling_candidates = Vec::new();
        if let Some(triple) = cross {
            // Cargo builds under target/<triple>/<profile>. Installed
            // toolchains keep each target under prefix/lib/<triple>.
            let profile_dir = if exe_dir.ends_with("deps") {
                exe_dir.parent().unwrap_or(exe_dir)
            } else {
                exe_dir
            };
            if let Some(root) = profile_dir.parent() {
                sibling_candidates.push(root.join("lib").join(triple).join(RUNTIME_LIB_NAME));
                sibling_candidates.push(root.join(triple).join(profile).join(RUNTIME_LIB_NAME));
                sibling_candidates.push(
                    root.join(triple)
                        .join(fallback_profile)
                        .join(RUNTIME_LIB_NAME),
                );
            }
        } else {
            sibling_candidates.push(exe_dir.join(RUNTIME_LIB_NAME));
            if let Some(parent) = exe_dir.parent() {
                // Handles `target/debug/deps/finchc-*` -> `target/debug/libfinch_rt.a`,
                // `prefix/bin/finchc` -> `prefix/lib/libfinch_rt.a`, and profile siblings.
                sibling_candidates.push(parent.join(RUNTIME_LIB_NAME));
                sibling_candidates.push(parent.join("lib").join(RUNTIME_LIB_NAME));
                sibling_candidates.push(parent.join(profile).join(RUNTIME_LIB_NAME));
                sibling_candidates.push(parent.join(fallback_profile).join(RUNTIME_LIB_NAME));
            }
        }
        for candidate in sibling_candidates {
            if usable(&candidate) {
                return Ok(candidate);
            }
            searched.push(candidate);
        }
    }

    // 4. Inside the Finch compiler Cargo workspace.
    let ws_root = config
        .workspace_search_start
        .as_deref()
        .and_then(find_finch_workspace_root)
        .or_else(|| {
            exe_path
                .as_deref()
                .and_then(Path::parent)
                .and_then(find_finch_workspace_root)
        })
        .or_else(|| {
            if config.workspace_search_start.is_some() {
                return None;
            }
            std::env::current_dir()
                .ok()
                .as_deref()
                .and_then(find_finch_workspace_root)
        });

    if let Some(root) = &ws_root {
        let target_dir = workspace_target_dir(root, cross);
        let primary = target_dir.join(profile).join(RUNTIME_LIB_NAME);
        if usable(&primary) {
            return Ok(primary);
        }
        searched.push(primary.clone());

        let secondary = target_dir.join(fallback_profile).join(RUNTIME_LIB_NAME);
        if !config.release && usable(&secondary) {
            return Ok(secondary);
        }

        if config.allow_cargo_build {
            build_runtime(root, cross, config.release)?;
            if primary.is_file() {
                return checked(&primary);
            }
        }
    }

    // 5. `cargo install` cannot copy a static library. Go back to the checkout
    // it compiled. A packaged toolchain has no Cargo record, so it still
    // reports a missing file instead of depending on its build machine.
    if exe_path.as_deref().is_some_and(installed_by_cargo)
        && let Some(root) = source_checkout(config)
        && ws_root.as_ref() != Some(&root)
    {
        let archive = workspace_target_dir(&root, cross)
            .join("release")
            .join(RUNTIME_LIB_NAME);
        if usable(&archive) {
            return Ok(archive);
        }
        searched.push(archive.clone());
        if config.allow_cargo_build {
            eprintln!("    Building the Finch runtime in {}", root.display());
            build_runtime(&root, cross, true)?;
            if archive.is_file() {
                return checked(&archive);
            }
        }
    }

    Err(stale.unwrap_or(RuntimeLocateError::NotFound { searched }))
}

fn workspace_target_dir(root: &Path, cross: Option<&str>) -> PathBuf {
    let mut target_dir = root.join("target");
    if let Some(triple) = cross {
        target_dir.push(triple);
    }
    target_dir
}

fn build_runtime(
    root: &Path,
    cross: Option<&str>,
    release: bool,
) -> Result<(), RuntimeLocateError> {
    let failed = |status_code, stderr| RuntimeLocateError::CargoBuildFailed {
        workspace_root: root.to_path_buf(),
        status_code,
        stderr,
    };
    let mut cmd = Command::new("cargo");
    cmd.args(["build", "-p", "finch-rt", "--target-dir"])
        .arg(root.join("target"))
        .current_dir(root);
    if let Some(triple) = cross {
        cmd.arg("--target").arg(triple);
    }
    if release {
        cmd.arg("--release");
    }
    let output = cmd
        .output()
        .map_err(|err| failed(None, format!("failed to spawn `cargo`: {err}")))?;
    if output.status.success() {
        return Ok(());
    }
    Err(failed(
        output.status.code(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    ))
}

/// Cargo records every `cargo install` in `.crates.toml` next to `bin/`.
fn installed_by_cargo(exe: &Path) -> bool {
    exe.parent()
        .filter(|dir| dir.ends_with("bin"))
        .and_then(Path::parent)
        .is_some_and(|prefix| prefix.join(".crates.toml").is_file())
}

fn source_checkout(config: &RuntimeSearchConfig) -> Option<PathBuf> {
    let start = config
        .source_checkout_override
        .as_deref()
        .unwrap_or(Path::new(env!("CARGO_MANIFEST_DIR")));
    find_finch_workspace_root(start)
}

/// Walks ancestors from `start` looking for the Finch compiler Cargo workspace
/// containing `crates/finch-rt/Cargo.toml`.
pub fn find_finch_workspace_root(start: &Path) -> Option<PathBuf> {
    let mut cur = if start.is_file() {
        start.parent()?
    } else {
        start
    };
    loop {
        if cur.join("Cargo.toml").is_file()
            && cur
                .join("crates")
                .join("finch-rt")
                .join("Cargo.toml")
                .is_file()
        {
            return Some(cur.to_path_buf());
        }
        cur = cur.parent()?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    #[test]
    fn explicit_missing_runtime_lib_returns_clean_error_without_fallback() {
        let tmp = TempDir::new().expect("tempdir");
        let missing = tmp.path().join("does_not_exist/libfinch_rt.a");

        // Even if a valid sibling exists, explicit `--runtime-lib` MUST fail if missing!
        let sibling_dir = tmp.path().join("bin");
        fs::create_dir_all(&sibling_dir).unwrap();
        fs::write(sibling_dir.join(RUNTIME_LIB_NAME), b"fake archive").unwrap();

        let err = locate_runtime_lib(&RuntimeSearchConfig {
            target: None,
            explicit_path: Some(missing.clone()),
            env_override: Some(None),
            exe_path_override: Some(sibling_dir.join("finchc")),
            workspace_search_start: None,
            source_checkout_override: None,
            release: false,
            allow_cargo_build: false,
        })
        .expect_err("missing explicit --runtime-lib must return clean error");

        assert_eq!(err, RuntimeLocateError::ExplicitMissing { path: missing });
        assert!(err.to_string().contains("--runtime-lib"));
    }

    #[test]
    fn locates_explicit_env_and_sibling_runtime_lib() {
        let tmp = TempDir::new().expect("tempdir");
        let rt_file = tmp.path().join("custom").join(RUNTIME_LIB_NAME);
        fs::create_dir_all(rt_file.parent().unwrap()).unwrap();
        fs::write(&rt_file, archive::test_archive("", "")).unwrap();

        // 1. Explicit path
        let found = locate_runtime_lib(&RuntimeSearchConfig {
            explicit_path: Some(rt_file.clone()),
            env_override: Some(None),
            ..Default::default()
        })
        .expect("explicit runtime lib");
        assert_eq!(found, rt_file);

        // 2. Env var
        let found_env = locate_runtime_lib(&RuntimeSearchConfig {
            explicit_path: None,
            env_override: Some(Some(rt_file.clone())),
            ..Default::default()
        })
        .expect("env runtime lib");
        assert_eq!(found_env, rt_file);

        // 3. Env var missing -> clean error
        let missing_env = tmp.path().join("missing_env.a");
        let err = locate_runtime_lib(&RuntimeSearchConfig {
            explicit_path: None,
            env_override: Some(Some(missing_env.clone())),
            ..Default::default()
        })
        .expect_err("missing FINCH_RT_LIB must error");
        assert_eq!(err, RuntimeLocateError::EnvMissing { path: missing_env });

        // 4. Sibling next to finchc executable
        let bin_dir = tmp.path().join("install/bin");
        let lib_dir = tmp.path().join("install/lib");
        fs::create_dir_all(&bin_dir).unwrap();
        fs::create_dir_all(&lib_dir).unwrap();
        let lib_rt = lib_dir.join(RUNTIME_LIB_NAME);
        fs::write(&lib_rt, archive::test_archive("", "")).unwrap();

        let found_sibling = locate_runtime_lib(&RuntimeSearchConfig {
            target: None,
            explicit_path: None,
            env_override: Some(None),
            exe_path_override: Some(bin_dir.join("finchc")),
            workspace_search_start: Some(tmp.path().to_path_buf()),
            source_checkout_override: None,
            release: false,
            allow_cargo_build: false,
        })
        .expect("sibling ../lib/libfinch_rt.a");
        assert_eq!(found_sibling, lib_rt);
    }

    #[test]
    fn returns_not_found_with_searched_paths_when_unavailable() {
        let tmp = TempDir::new().expect("tempdir");
        let err = locate_runtime_lib(&RuntimeSearchConfig {
            target: None,
            explicit_path: None,
            env_override: Some(None),
            exe_path_override: Some(tmp.path().join("bin/finchc")),
            workspace_search_start: Some(tmp.path().to_path_buf()),
            source_checkout_override: None,
            release: false,
            allow_cargo_build: false,
        })
        .expect_err("must report NotFound when no archive exists");
        match err {
            RuntimeLocateError::NotFound { searched } => {
                assert!(!searched.is_empty());
            }
            other => panic!("expected NotFound, got {other:?}"),
        }
    }

    #[test]
    fn cargo_installed_compilers_use_the_runtime_from_their_checkout() {
        let tmp = TempDir::new().expect("tempdir");
        let checkout = tmp.path().join("finch");
        let manifest = checkout.join("crates/finch-rt/Cargo.toml");
        fs::create_dir_all(manifest.parent().unwrap()).unwrap();
        fs::write(&manifest, "").unwrap();
        fs::write(checkout.join("Cargo.toml"), "").unwrap();
        let built = checkout.join("target/release").join(RUNTIME_LIB_NAME);
        fs::create_dir_all(built.parent().unwrap()).unwrap();
        fs::write(&built, archive::test_archive("", "")).unwrap();

        // The library left by an older install lacks a symbol.
        let prefix = tmp.path().join("cargo");
        let old = prefix.join("lib").join(RUNTIME_LIB_NAME);
        fs::create_dir_all(old.parent().unwrap()).unwrap();
        fs::write(&old, b"!<arch>\n").unwrap();
        let config = RuntimeSearchConfig {
            env_override: Some(None),
            exe_path_override: Some(prefix.join("bin/finch")),
            workspace_search_start: Some(tmp.path().to_path_buf()),
            source_checkout_override: Some(checkout),
            ..Default::default()
        };

        // Without Cargo's record this is a packaged toolchain. Name its file.
        let error = locate_runtime_lib(&config).expect_err("packaged toolchain");
        assert!(matches!(&error, RuntimeLocateError::Incompatible { path, .. } if *path == old));

        fs::write(prefix.join(".crates.toml"), "[v1]\n").unwrap();
        assert_eq!(locate_runtime_lib(&config).as_ref(), Ok(&built));

        // A matching installed library still comes first.
        fs::write(&old, archive::test_archive("", "")).unwrap();
        assert_eq!(locate_runtime_lib(&config).as_ref(), Ok(&old));
    }

    #[test]
    fn linux_archives_must_match_the_requested_machine_even_with_all_exports() {
        use object::Architecture::{Aarch64, X86_64};
        for (target, matching, other) in [
            (SupportedTarget::LinuxX64, X86_64, Aarch64),
            (SupportedTarget::LinuxArm64, Aarch64, X86_64),
        ] {
            let tmp = TempDir::new().expect("tempdir");
            let correct = tmp.path().join("correct.a");
            let wrong = tmp.path().join("wrong.a");
            fs::write(&correct, archive::test_elf_archive(matching)).expect("target archive");
            fs::write(&wrong, archive::test_elf_archive(other)).expect("wrong archive");
            let mut config = RuntimeSearchConfig {
                target: Some(target),
                explicit_path: Some(wrong.clone()),
                env_override: Some(Some(correct.clone())),
                ..Default::default()
            };
            let error = locate_runtime_lib(&config).expect_err("invalid explicit override");
            assert!(
                matches!(&error, RuntimeLocateError::Incompatible { path, .. } if *path == wrong)
            );
            assert!(error.to_string().contains(target.canonical_triple()));
            config.explicit_path = None;
            assert_eq!(
                locate_runtime_lib(&config).expect("correct environment override"),
                correct
            );
            config.env_override = Some(Some(wrong));
            assert_eq!(locate_runtime_lib(&config), Err(error));
        }
    }

    #[test]
    fn linux_cross_builds_use_target_archives_only() {
        use object::Architecture::{Aarch64, X86_64};
        let (target, matching, other) = match SupportedTarget::host() {
            Ok(SupportedTarget::LinuxX64) => (SupportedTarget::LinuxArm64, Aarch64, X86_64),
            _ => (SupportedTarget::LinuxX64, X86_64, Aarch64),
        };
        let triple = target.canonical_triple();
        let tmp = TempDir::new().expect("tempdir");
        let root = tmp.path();
        let install = |dir: PathBuf, arch| {
            fs::create_dir_all(&dir).expect("runtime directory");
            let path = dir.join(RUNTIME_LIB_NAME);
            fs::write(&path, archive::test_elf_archive(arch)).expect("archive");
            path
        };
        // Even a valid library in a host location must not be picked up.
        install(root.join("target/debug"), matching);
        let mut config = RuntimeSearchConfig {
            target: Some(target),
            env_override: Some(None),
            exe_path_override: Some(root.join("target/debug/finchc")),
            workspace_search_start: Some(root.to_owned()),
            ..Default::default()
        };
        let err = locate_runtime_lib(&config).expect_err("host library");
        assert!(matches!(err, RuntimeLocateError::NotFound { .. }));
        assert!(err.to_string().contains(triple));

        let dir = root.join("target").join(triple);
        install(dir.join("debug"), other);
        let release = install(dir.join("release"), matching);
        assert_eq!(
            locate_runtime_lib(&config).expect("profile fallback"),
            release
        );

        config.exe_path_override = Some(root.join("install/bin/finch"));
        fs::create_dir_all(root.join("crates/finch-rt")).expect("workspace");
        fs::write(root.join("Cargo.toml"), "").expect("workspace manifest");
        fs::write(root.join("crates/finch-rt/Cargo.toml"), "").expect("runtime manifest");
        assert_eq!(
            locate_runtime_lib(&config).expect("workspace fallback"),
            release
        );
        let installed = install(root.join("install/lib").join(triple), matching);
        assert_eq!(
            locate_runtime_lib(&config).expect("installed archive"),
            installed
        );
    }

    #[test]
    fn missing_endian_export_never_reaches_the_linker() {
        let tmp = TempDir::new().expect("tempdir");
        let bin = tmp.path().join("bin");
        fs::create_dir(&bin).expect("bin directory");
        let outdated = bin.join(RUNTIME_LIB_NAME);
        let missing = "rt_endian_read_u16";
        fs::write(&outdated, archive::test_archive("_", missing)).expect("stale archive");
        let config = RuntimeSearchConfig {
            env_override: Some(None),
            exe_path_override: Some(bin.join("finch")),
            workspace_search_start: Some(tmp.path().to_owned()),
            ..Default::default()
        };
        let error = locate_runtime_lib(&config).expect_err("stale archive");
        let text = error.to_string();
        assert!(
            text.contains(missing) && text.contains("finch-rt"),
            "{text}"
        );

        // Automatic search can recover, explicit overrides must never be ignored.
        let current = tmp.path().join(RUNTIME_LIB_NAME);
        fs::write(&current, archive::test_archive("_", "")).expect("new archive");
        assert_eq!(
            locate_runtime_lib(&config).expect("current runtime"),
            current
        );
        let explicit = RuntimeSearchConfig {
            explicit_path: Some(outdated.clone()),
            ..config.clone()
        };
        assert_eq!(locate_runtime_lib(&explicit), Err(error.clone()));
        let environment = RuntimeSearchConfig {
            env_override: Some(Some(outdated)),
            ..config
        };
        assert_eq!(locate_runtime_lib(&environment), Err(error));
    }
}
