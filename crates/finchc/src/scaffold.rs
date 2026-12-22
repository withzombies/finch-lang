//! Project scaffolding for `finchc new <dir>` and `finchc init [<dir>]`.
//!
//! Creates a clean `finch.toml`, `src/main.finch`, and `.gitignore` that pass
//! `finchc check` out of the box. `finch new` and `finch init` write their own
//! [`Layout`] through the same functions.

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
        action: &'static str,
        path: PathBuf,
        reason: String,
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
            Self::AlreadyExists {
                action,
                path,
                reason,
            } => {
                write!(
                    f,
                    "cannot {action} package at `{}`: {reason}",
                    path.display()
                )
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

/// What a driver writes into a package. `{name}` stands for the package name.
pub struct Layout {
    pub tool: &'static str,
    /// The verb in error messages.
    pub action: &'static str,
    pub manifest: &'static str,
    pub source_file: &'static str,
    pub source: &'static str,
    pub gitignore: &'static str,
    /// Choose a name for a package in this existing directory.
    pub default_name: fn(&Path) -> String,
}

const LAYOUT: Layout = Layout {
    tool: "finchc",
    action: "create",
    manifest: "[package]\nname = \"{name}\"\nversion = \"0.1.0\"\n",
    source_file: "main.finch",
    source: "func main() {\n    print(\"Hello from Finch!\")\n}\n",
    gitignore: "/target\n/.finch-cache\n*.o\n",
    default_name: |dir| {
        let path = std::env::current_dir().map_or_else(|_| dir.to_path_buf(), |cwd| cwd.join(dir));
        package_name_for(&path, true)
    },
};

/// Creates a brand new Finch package at `dir` (`finchc new <dir>`).
///
/// Refuses to overwrite an existing non-empty directory or an existing `finch.toml`.
pub fn create_new_package(
    dir: &Path,
    explicit_name: Option<&str>,
) -> Result<ScaffoldOutcome, ScaffoldError> {
    LAYOUT.create(dir, explicit_name)
}

/// Initializes a Finch package in an existing directory (`finchc init [<dir>]`).
///
/// Fails if `finch.toml` already exists; preserves any existing `src/main.finch`
/// or `.gitignore`.
pub fn init_existing_package(
    dir: &Path,
    explicit_name: Option<&str>,
) -> Result<ScaffoldOutcome, ScaffoldError> {
    LAYOUT.write(dir, explicit_name)
}

impl Layout {
    /// Write the package into a new or empty directory.
    pub fn create(&self, dir: &Path, name: Option<&str>) -> Result<ScaffoldOutcome, ScaffoldError> {
        if dir.exists() {
            if !dir.is_dir() {
                let reason = "destination already exists and is not a directory";
                return Err(self.already_exists(dir, reason.into()));
            }
            let mut entries = fs::read_dir(dir).map_err(at(dir))?;
            if entries.next().is_some() {
                return Err(self.already_exists(
                    dir,
                    format!(
                        "destination directory already exists and is not empty (use `{} init` instead)",
                        self.tool
                    ),
                ));
            }
        }
        self.write(dir, name)
    }

    /// Write the package without replacing any file in the directory.
    pub fn write(&self, dir: &Path, name: Option<&str>) -> Result<ScaffoldOutcome, ScaffoldError> {
        fs::create_dir_all(dir).map_err(at(dir))?;
        let manifest_path = dir.join("finch.toml");
        if manifest_path.exists() {
            let reason = "`finch.toml` already exists in this directory";
            return Err(self.already_exists(&manifest_path, reason.into()));
        }

        let package_name = match name {
            Some(name) if is_valid_package_name(name) => name.to_owned(),
            Some(name) => return Err(ScaffoldError::InvalidPackageName { name: name.into() }),
            None => (self.default_name)(dir),
        };
        let src_dir = dir.join("src");
        fs::create_dir_all(&src_dir).map_err(at(&src_dir))?;

        let mut created_files = Vec::new();
        for (path, contents) in [
            (manifest_path, self.manifest),
            (src_dir.join(self.source_file), self.source),
            (dir.join(".gitignore"), self.gitignore),
        ] {
            if !path.exists() {
                fs::write(&path, contents.replace("{name}", &package_name)).map_err(at(&path))?;
                created_files.push(path);
            }
        }
        Ok(ScaffoldOutcome {
            root_dir: dir.to_path_buf(),
            package_name,
            created_files,
        })
    }

    fn already_exists(&self, path: &Path, reason: String) -> ScaffoldError {
        ScaffoldError::AlreadyExists {
            action: self.action,
            path: path.to_path_buf(),
            reason,
        }
    }
}

fn at(path: &Path) -> impl FnOnce(std::io::Error) -> ScaffoldError {
    let path = path.to_path_buf();
    |source| ScaffoldError::Io { path, source }
}

/// Turn the last component of `path` into a valid package name.
pub fn package_name_for(path: &Path, keep_dashes: bool) -> String {
    let raw = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or_default();
    if raw.is_empty() {
        return "finch_app".into();
    }
    let mut name = raw.replace(
        |c: char| !(c.is_ascii_alphanumeric() || (c == '-' && keep_dashes)),
        "_",
    );
    if !is_valid_package_name(&name) {
        name.insert(0, '_');
    }
    name
}

/// Returns `true` if `name` is a valid Finch package identifier.
pub fn is_valid_package_name(name: &str) -> bool {
    let mut chars = name.chars();
    chars
        .next()
        .is_some_and(|first| first.is_ascii_alphabetic() || first == '_')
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
