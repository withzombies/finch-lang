//! Project scaffolding for `finchc new <dir>` and `finchc init [<dir>]`.
//!
//! Creates a clean `finch.toml`, `src/main.finch`, and `.gitignore` that pass
//! `finchc check` out of the box.

use core::fmt;
use std::fs;
use std::path::{Path, PathBuf};

/// Summary of files created by `finchc new` or `finchc init`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScaffoldOutcome {
    pub root_dir: PathBuf,
    pub package_name: String,
    pub created_files: Vec<PathBuf>,
}

/// Errors returned while scaffolding a new Finch package.
#[derive(Debug)]
pub enum ScaffoldError {
    AlreadyExists {
        path: PathBuf,
        reason: &'static str,
    },
    InvalidPackageName {
        name: String,
    },
    Io {
        path: PathBuf,
        source: std::io::Error,
    },
}

impl fmt::Display for ScaffoldError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::AlreadyExists { path, reason } => {
                write!(f, "cannot create package at `{}`: {reason}", path.display())
            }
            Self::InvalidPackageName { name } => write!(
                f,
                "invalid package name `{name}`: must start with an ASCII letter or `_` and contain only ASCII letters, digits, `_`, or `-`"
            ),
            Self::Io { path, source } => {
                write!(f, "I/O error at `{}`: {source}", path.display())
            }
        }
    }
}

impl std::error::Error for ScaffoldError {}

/// Creates a brand new Finch package at `dir` (`finchc new <dir>`).
///
/// Refuses to overwrite an existing non-empty directory or an existing `finch.toml`.
pub fn create_new_package(
    dir: &Path,
    explicit_name: Option<&str>,
) -> Result<ScaffoldOutcome, ScaffoldError> {
    if dir.exists() {
        if !dir.is_dir() {
            return Err(ScaffoldError::AlreadyExists {
                path: dir.to_path_buf(),
                reason: "destination already exists and is not a directory",
            });
        }
        let mut entries = fs::read_dir(dir).map_err(|source| ScaffoldError::Io {
            path: dir.to_path_buf(),
            source,
        })?;
        if entries.next().is_some() {
            return Err(ScaffoldError::AlreadyExists {
                path: dir.to_path_buf(),
                reason: "destination directory already exists and is not empty (use `finchc init` instead)",
            });
        }
    }

    fs::create_dir_all(dir).map_err(|source| ScaffoldError::Io {
        path: dir.to_path_buf(),
        source,
    })?;

    scaffold_into_dir(dir, explicit_name, false)
}

/// Initializes a Finch package in an existing directory (`finchc init [<dir>]`).
///
/// Fails if `finch.toml` already exists; preserves any existing `src/main.finch`
/// or `.gitignore`.
pub fn init_existing_package(
    dir: &Path,
    explicit_name: Option<&str>,
) -> Result<ScaffoldOutcome, ScaffoldError> {
    fs::create_dir_all(dir).map_err(|source| ScaffoldError::Io {
        path: dir.to_path_buf(),
        source,
    })?;

    scaffold_into_dir(dir, explicit_name, true)
}

fn scaffold_into_dir(
    dir: &Path,
    explicit_name: Option<&str>,
    preserve_existing_sources: bool,
) -> Result<ScaffoldOutcome, ScaffoldError> {
    let manifest_path = dir.join("finch.toml");
    if manifest_path.exists() {
        return Err(ScaffoldError::AlreadyExists {
            path: manifest_path,
            reason: "`finch.toml` already exists in this directory",
        });
    }

    let package_name = derive_package_name(dir, explicit_name)?;
    let mut created_files = Vec::new();

    let src_dir = dir.join("src");
    fs::create_dir_all(&src_dir).map_err(|source| ScaffoldError::Io {
        path: src_dir.clone(),
        source,
    })?;

    let manifest_contents = format!("[package]\nname = \"{package_name}\"\nversion = \"0.1.0\"\n");
    fs::write(&manifest_path, manifest_contents).map_err(|source| ScaffoldError::Io {
        path: manifest_path.clone(),
        source,
    })?;
    created_files.push(manifest_path);

    let main_path = src_dir.join("main.finch");
    if !preserve_existing_sources || !main_path.exists() {
        let main_contents = "\
func main() {
    print(\"Hello from Finch!\")
}
";
        fs::write(&main_path, main_contents).map_err(|source| ScaffoldError::Io {
            path: main_path.clone(),
            source,
        })?;
        created_files.push(main_path);
    }

    let gitignore_path = dir.join(".gitignore");
    if !gitignore_path.exists() {
        let gitignore_contents = "/target\n/.finch-cache\n*.o\n";
        fs::write(&gitignore_path, gitignore_contents).map_err(|source| ScaffoldError::Io {
            path: gitignore_path.clone(),
            source,
        })?;
        created_files.push(gitignore_path);
    }

    Ok(ScaffoldOutcome {
        root_dir: dir.to_path_buf(),
        package_name,
        created_files,
    })
}

fn derive_package_name(dir: &Path, explicit_name: Option<&str>) -> Result<String, ScaffoldError> {
    if let Some(name) = explicit_name {
        if !is_valid_package_name(name) {
            return Err(ScaffoldError::InvalidPackageName {
                name: name.to_string(),
            });
        }
        return Ok(name.to_string());
    }

    let abs = if dir.is_absolute() {
        dir.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(dir))
            .unwrap_or_else(|_| dir.to_path_buf())
    };
    let raw_name = abs
        .file_name()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty() && *s != "." && *s != "..")
        .unwrap_or("finch_app");

    let sanitized = sanitize_package_name(raw_name);
    if !is_valid_package_name(&sanitized) {
        return Err(ScaffoldError::InvalidPackageName {
            name: raw_name.to_string(),
        });
    }
    Ok(sanitized)
}

fn sanitize_package_name(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for (idx, ch) in raw.chars().enumerate() {
        if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' {
            if idx == 0 && !(ch.is_ascii_alphabetic() || ch == '_') {
                out.push('_');
            }
            out.push(ch);
        } else {
            out.push('_');
        }
    }
    if out.is_empty() {
        "finch_app".to_string()
    } else {
        out
    }
}

fn is_valid_package_name(name: &str) -> bool {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

#[cfg(test)]
mod tests {
    use super::*;
    use finch_bindgen::FinchManifest;
    use tempfile::TempDir;

    #[test]
    fn new_creates_valid_manifest_main_and_gitignore() {
        let tmp = TempDir::new().expect("tempdir");
        let app_dir = tmp.path().join("hello_app");

        let outcome = create_new_package(&app_dir, None).expect("create new package");
        assert_eq!(outcome.package_name, "hello_app");
        assert!(app_dir.join("finch.toml").is_file());
        assert!(app_dir.join("src/main.finch").is_file());
        assert!(app_dir.join(".gitignore").is_file());

        let (manifest, _) =
            FinchManifest::from_path(&app_dir.join("finch.toml"), Some("aarch64-apple-darwin"))
                .expect("generated finch.toml must parse cleanly");
        assert_eq!(manifest.package.name, "hello_app");
        assert_eq!(manifest.package.version, "0.1.0");

        // Refuses to overwrite non-empty directory.
        let err = create_new_package(&app_dir, None).expect_err("must reject existing non-empty");
        assert!(matches!(err, ScaffoldError::AlreadyExists { .. }));
    }

    #[test]
    fn init_preserves_existing_main_finch_and_rejects_duplicate_manifest() {
        let tmp = TempDir::new().expect("tempdir");
        let existing_src = tmp.path().join("src");
        fs::create_dir_all(&existing_src).unwrap();
        let custom_main = "func main() {\n    print(42)\n}\n";
        fs::write(existing_src.join("main.finch"), custom_main).unwrap();

        let outcome = init_existing_package(tmp.path(), Some("custom_pkg")).expect("init");
        assert_eq!(outcome.package_name, "custom_pkg");
        assert!(tmp.path().join("finch.toml").is_file());
        assert_eq!(
            fs::read_to_string(existing_src.join("main.finch")).unwrap(),
            custom_main
        );

        let dup = init_existing_package(tmp.path(), None).expect_err("must reject duplicate init");
        assert!(matches!(dup, ScaffoldError::AlreadyExists { .. }));
    }
}
