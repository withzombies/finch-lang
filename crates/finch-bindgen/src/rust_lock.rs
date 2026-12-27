//! `finch-rust.lock`: the exact Rust crates behind the `[rust]` sections of a project.
//!
//! Finch builds each wrapper as a Cargo project of its own. All of them start
//! from this one lock, so they agree on versions. Cargo leaves out what a
//! wrapper does not need. Anything that it would add is an error.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::Arc;

use serde::Deserialize;

use crate::GeneratedPackageBinding;
use crate::error::BindgenError;
use crate::shim_gen::{GeneratedShimCrate, write_if_changed};
use finch_abi::SupportedTarget;

/// The file beside the project's `finch.toml`.
pub const RUST_LOCK_FILE_NAME: &str = "finch-rust.lock";

/// One crate of a lock that is not a folder on this machine.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Deserialize)]
struct LockedCrate {
    name: String,
    version: String,
    source: Option<String>,
    checksum: Option<String>,
}

#[derive(Debug, PartialEq, Eq)]
struct RustLock {
    text: String,
    crates: BTreeSet<LockedCrate>,
}

/// Which crates Cargo may use for a project, and whether it may download them.
/// The default is Cargo's own choice.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CargoPolicy {
    lock: Option<Arc<RustLock>>,
    /// `finch fetch` keeps the versions of the lock and may add to it.
    may_add: bool,
    offline: bool,
}

impl CargoPolicy {
    /// Reads the lock of the project in `root`, if it has one.
    pub fn read(root: &Path) -> Result<Self, String> {
        let path = root.join(RUST_LOCK_FILE_NAME);
        let text = match fs::read_to_string(&path) {
            Ok(text) => text,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(error) => return Err(format!("cannot read `{}`: {error}", path.display())),
        };
        let crates =
            crates_of(&text).map_err(|e| format!("cannot use `{}`: {e}", path.display()))?;
        Ok(Self {
            lock: Some(Arc::new(RustLock { text, crates })),
            ..Self::default()
        })
    }

    #[must_use]
    pub fn offline(self, offline: bool) -> Self {
        Self { offline, ..self }
    }

    #[must_use]
    pub fn may_add(self, may_add: bool) -> Self {
        Self { may_add, ..self }
    }

    pub fn has_lock(&self) -> bool {
        self.lock.is_some()
    }

    pub(crate) fn is_offline(&self) -> bool {
        self.offline
    }

    pub(crate) fn is_enforced(&self) -> bool {
        self.has_lock() && !self.may_add
    }

    /// Puts the lock beside a generated `Cargo.toml` before Cargo sees it.
    pub(crate) fn seed(&self, folder: &Path) -> Result<(), BindgenError> {
        match &self.lock {
            Some(lock) => write_if_changed(&folder.join("Cargo.lock"), &lock.text),
            None => Ok(()),
        }
    }

    /// Whether Cargo chose only crates that the lock has.
    pub(crate) fn check(&self, folder: &Path, alias: &str) -> Result<(), BindgenError> {
        let Some(lock) = self.lock.as_ref().filter(|_| !self.may_add) else {
            return Ok(());
        };
        let refuse = |message: String| BindgenError::ManifestValidation {
            package: Some(alias.to_owned()),
            message,
        };
        let path = folder.join("Cargo.lock");
        let text = fs::read_to_string(&path)
            .map_err(|e| refuse(format!("cannot read `{}`: {e}", path.display())))?;
        let used = crates_of(&text).map_err(refuse)?;
        match used.difference(&lock.crates).next() {
            None => Ok(()),
            Some(LockedCrate { name, version, .. }) => Err(refuse(format!(
                "{RUST_LOCK_FILE_NAME} has no entry for the crate `{name}` {version}. Run `finch fetch`, then commit {RUST_LOCK_FILE_NAME}"
            ))),
        }
    }

    /// Reduces the lock to what the wrapper in `folder` needs, without building
    /// or running anything, and checks the result.
    pub(crate) fn prepare(
        &self,
        folder: &Path,
        alias: &str,
        target: SupportedTarget,
    ) -> Result<(), BindgenError> {
        self.seed(folder)?;
        let output = metadata(&folder.join("Cargo.toml"), target, self.offline)
            .map_err(|e| failed(alias, folder, None, format!("failed to spawn `cargo`: {e}")))?;
        if !output.status.success() {
            let text = String::from_utf8_lossy(&output.stderr).into_owned();
            return Err(failed(alias, folder, output.status.code(), text));
        }
        self.check(folder, alias)
    }
}

fn failed(alias: &str, folder: &Path, status_code: Option<i32>, stderr: String) -> BindgenError {
    BindgenError::WrapperBuildFailed {
        package: alias.to_owned(),
        manifest_path: folder.join("Cargo.toml"),
        status_code,
        stdout: String::new(),
        stderr,
    }
}

/// Lets Cargo choose the crates of a project. This also writes `Cargo.lock`.
pub(crate) fn metadata(
    manifest: &Path,
    target: SupportedTarget,
    offline: bool,
) -> io::Result<Output> {
    let mut cargo = Command::new("cargo");
    cargo
        .args(["metadata", "--format-version", "1", "--filter-platform"])
        .args([target.canonical_triple(), "--manifest-path"])
        .arg(manifest);
    if offline {
        cargo.arg("--offline");
    }
    cargo.output()
}

fn crates_of(lock: &str) -> Result<BTreeSet<LockedCrate>, String> {
    #[derive(Deserialize)]
    struct Lock {
        #[serde(default)]
        package: Vec<LockedCrate>,
    }
    let lock: Lock = toml::from_str(lock).map_err(|error| error.to_string())?;
    // A crate in a folder has no source. The folder says what it is.
    let crates = lock.package.into_iter().filter(|c| c.source.is_some());
    Ok(crates.collect())
}

/// Chooses the crates for all wrappers of a project, downloads them for each
/// platform of Finch and answers with the text of the new lock. It keeps the
/// versions that `policy` has already.
///
/// The wrappers are resolved one after the other and not as one Cargo
/// workspace, because two packages may each have a local crate with the same
/// name. The second round starts from what all of them chose in the first, so
/// that they share a version wherever one fits.
pub fn lock_wrappers(
    wrappers: &[&GeneratedShimCrate],
    policy: &CargoPolicy,
) -> Result<String, String> {
    let work = tempfile::Builder::new()
        .prefix("finch-rust-lock-")
        .tempdir()
        .map_err(|e| format!("cannot make a temporary folder: {e}"))?;
    let mut text = policy.lock.as_ref().map(|lock| lock.text.clone());
    for round in 0..2 {
        if round == 1 {
            text = text.map(|text| newest_only(&text)).transpose()?;
        }
        let mut entries = BTreeMap::new();
        for (index, wrapper) in wrappers.iter().enumerate() {
            let folder = work.path().join(index.to_string());
            // The wrapper without its code. Only its dependencies matter here.
            let empty = GeneratedShimCrate {
                lib_rs: String::new(),
                ..(*wrapper).clone()
            };
            empty.write_to_dir(&folder).map_err(|e| e.to_string())?;
            let lock = folder.join("Cargo.lock");
            if let Some(text) = &text {
                fs::write(&lock, text).map_err(|e| e.to_string())?;
            }
            fetch_crates(&folder.join("Cargo.toml"))?;
            let chosen = fs::read_to_string(&lock).map_err(|e| e.to_string())?;
            entries.extend(remote_entries(&chosen)?);
        }
        text = Some(render(&entries));
    }
    Ok(text.unwrap_or_default())
}

/// Leaves out a crate if the lock has a newer version that Cargo takes to be
/// compatible. Given both, Cargo would keep the older one. A wrapper that
/// needs exactly the older one still finds it.
fn newest_only(lock: &str) -> Result<String, String> {
    let mut entries = remote_entries(lock)?;
    let mut newest: BTreeMap<_, [u64; 3]> = BTreeMap::new();
    for this in entries.keys() {
        let best = newest.entry(series(this)).or_default();
        *best = (*best).max(numbers(&this.version));
    }
    let is_newest = |this: &LockedCrate| newest.get(&series(this)) == Some(&numbers(&this.version));
    let kept: BTreeSet<String> = entries
        .keys()
        .filter(|this| is_newest(this))
        .map(full_name)
        .collect();
    entries.retain(|this, _| kept.contains(&full_name(this)));
    for needs in entries.values_mut() {
        needs.retain(|need| kept.contains(need));
    }
    Ok(render(&entries))
}

/// Versions of one crate that Cargo takes to be compatible: those with the
/// same first number that is not zero.
fn series(this: &LockedCrate) -> (String, Option<String>, [u64; 3]) {
    let series = match numbers(&this.version) {
        [0, 0, patch] => [0, 0, patch],
        [0, minor, _] => [0, minor, 0],
        [major, ..] => [major, 0, 0],
    };
    (this.name.clone(), this.source.clone(), series)
}

/// The three numbers of a version, without `-beta.1` or `+build`.
fn numbers(version: &str) -> [u64; 3] {
    let plain = version.split(['-', '+']).next().unwrap_or_default();
    let mut parts = plain.split('.').map(|part| part.parse().unwrap_or(0));
    std::array::from_fn(|_| parts.next().unwrap_or(0))
}

/// How a lock names a crate among several versions and sources.
fn full_name(this: &LockedCrate) -> String {
    let source = this.source.as_deref().unwrap_or_default();
    format!("{} {} ({source})", this.name, this.version)
}

fn fetch_crates(manifest: &Path) -> Result<(), String> {
    let mut cargo = Command::new("cargo");
    cargo.args(["fetch", "--manifest-path"]).arg(manifest);
    for target in SupportedTarget::ALL {
        cargo.args(["--target", target.canonical_triple()]);
    }
    let output = cargo
        .output()
        .map_err(|e| format!("cannot run `cargo`: {e}"))?;
    if output.status.success() {
        return Ok(());
    }
    let text = String::from_utf8_lossy(&output.stderr);
    Err(format!(
        "cargo cannot fetch the Rust crates of this project\n{}",
        text.trim()
    ))
}

/// The crates of a `Cargo.lock` that have a source, each with its dependencies.
/// Cargo writes `rand` if a lock has one version of it. The merged lock can
/// have two, so write the version and the source of each.
fn remote_entries(lock: &str) -> Result<BTreeMap<LockedCrate, BTreeSet<String>>, String> {
    #[derive(Deserialize)]
    struct Lock {
        #[serde(default)]
        package: Vec<Entry>,
    }
    #[derive(Deserialize)]
    struct Entry {
        #[serde(flatten)]
        this: LockedCrate,
        #[serde(default)]
        dependencies: Vec<String>,
    }
    let lock: Lock = toml::from_str(lock).map_err(|error| error.to_string())?;
    let full = |wanted: &String| {
        let mut words = wanted.splitn(3, ' ');
        let (name, version, source) = (words.next(), words.next(), words.next());
        let found = lock.package.iter().map(|entry| &entry.this).find(|this| {
            let its_source = this.source.as_ref().map(|source| format!("({source})"));
            Some(this.name.as_str()) == name
                && version.is_none_or(|version| this.version == version)
                && source.is_none_or(|source| its_source.as_deref() == Some(source))
        });
        found
            .map(full_name)
            .ok_or_else(|| format!("Cargo.lock has no entry for `{wanted}`"))
    };
    let remote = lock.package.iter().filter(|e| e.this.source.is_some());
    let entry = |entry: &Entry| {
        let needs: Result<_, String> = entry.dependencies.iter().map(full).collect();
        Ok((entry.this.clone(), needs?))
    };
    remote.map(entry).collect()
}

fn render(entries: &BTreeMap<LockedCrate, BTreeSet<String>>) -> String {
    let mut text = "# Written by `finch fetch`. Commit this file.\nversion = 4\n".to_owned();
    let line = |text: &mut String, key: &str, value: Option<&String>| {
        if let Some(value) = value {
            let value = toml::Value::from(value.as_str());
            text.push_str(&format!("{key} = {value}\n"));
        }
    };
    for (this, needs) in entries {
        text += "\n[[package]]\n";
        line(&mut text, "name", Some(&this.name));
        line(&mut text, "version", Some(&this.version));
        line(&mut text, "source", this.source.as_ref());
        line(&mut text, "checksum", this.checksum.as_ref());
        if !needs.is_empty() {
            text += "dependencies = [\n";
            for need in needs {
                text += &format!("  {},\n", toml::Value::from(need.as_str()));
            }
            text += "]\n";
        }
    }
    text
}

/// Builds the generated wrapper with Cargo's dependency tracking. A Finch
/// signature does not describe every Rust input, such as a sibling path
/// dependency, an included data file, or the output of a build script.
pub fn build_generated_wrapper_staticlib(
    binding: &GeneratedPackageBinding,
    target: SupportedTarget,
    cache_dir: &Path,
    release: bool,
) -> Result<PathBuf, BindgenError> {
    let rust_cache_root = cache_dir.join("rust");
    let shim_dir = rust_cache_root.join(&binding.shim_crate.shim_crate_name);
    let target_dir = rust_cache_root.join("target");

    let profile_dir = if release { "release" } else { "debug" };
    let is_host_target = SupportedTarget::host().is_ok_and(|host| host == target);
    let archive_name = format!("lib{}.a", binding.shim_crate.shim_crate_name);
    let archive_path = if is_host_target {
        target_dir.join(profile_dir).join(&archive_name)
    } else {
        target_dir
            .join(target.canonical_triple())
            .join(profile_dir)
            .join(&archive_name)
    };

    // Preserve file timestamps so Cargo can reuse an unchanged build.
    binding.shim_crate.write_to_dir(&shim_dir)?;

    let cargo_manifest = shim_dir.join("Cargo.toml");
    let alias = &binding.summary.package_name;
    let run = |mode: &[&str]| {
        let mut cargo = Command::new("cargo");
        cargo
            .arg("build")
            .arg("--manifest-path")
            .arg(&cargo_manifest);
        cargo.arg("--target-dir").arg(&target_dir).args(mode);
        if release {
            cargo.arg("--release");
        }
        if !is_host_target {
            cargo.arg("--target").arg(target.canonical_triple());
        }
        cargo
            .output()
            .map_err(|err| BindgenError::WrapperBuildFailed {
                package: alias.clone(),
                manifest_path: cargo_manifest.clone(),
                status_code: None,
                stdout: String::new(),
                stderr: format!("failed to spawn `cargo`: {err}"),
            })
    };
    let says = |output: &Output, words: &[&str]| {
        let stderr = String::from_utf8_lossy(&output.stderr);
        !output.status.success() && words.iter().any(|word| stderr.contains(word))
    };

    let policy = &binding.cargo;
    let output = if policy.is_enforced() {
        let mode: &[&str] = if policy.is_offline() {
            &["--locked", "--offline"]
        } else {
            &["--locked"]
        };
        // The wrapper's own lock from the last build usually still fits.
        let mut output = None;
        if policy.check(&shim_dir, alias).is_ok() {
            output = Some(run(mode)?).filter(|output| !says(output, &["--locked"]));
        }
        match output {
            Some(output) => output,
            None => {
                policy.prepare(&shim_dir, alias, target)?;
                run(mode)?
            }
        }
    } else if policy.is_offline() {
        run(&["--offline"])?
    } else if binding.prefer_offline {
        // Go online only for a crate that is not cached. A build that fails
        // to compile would fail again, so this is narrower than the retry
        // of `cargo metadata` in `registry::resolve`.
        match run(&["--offline"])? {
            output if says(&output, &["offline", "no matching package named"]) => run(&[])?,
            output => output,
        }
    } else {
        run(&[])?
    };

    if !output.status.success() {
        return Err(BindgenError::WrapperBuildFailed {
            package: binding.summary.package_name.clone(),
            manifest_path: cargo_manifest,
            status_code: output.status.code(),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        });
    }

    if !archive_path.is_file() {
        return Err(BindgenError::Io {
            path: archive_path,
            message: "cargo build succeeded but expected staticlib archive was not produced"
                .to_string(),
        });
    }

    Ok(archive_path)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    const INDEX: &str = "registry+https://github.com/rust-lang/crates.io-index";

    fn entry(name: &str, version: &str, more: &str) -> String {
        format!("[[package]]\nname = \"{name}\"\nversion = \"{version}\"\n{more}\n")
    }

    fn remote(name: &str, version: &str, more: &str) -> String {
        entry(
            name,
            version,
            &format!("source = \"{INDEX}\"\nchecksum = \"{version}\"\n{more}"),
        )
    }

    #[test]
    fn merged_locks_keep_two_versions_apart() {
        let first = entry("wrapper", "0.1.0", "dependencies = [\"a\"]")
            + &remote("a", "1.0.0", "dependencies = [\"rand\"]")
            + &remote("rand", "0.8.5", "");
        let second =
            entry("wrapper", "0.1.0", "dependencies = [\"rand\"]") + &remote("rand", "0.9.1", "");
        let mut all = remote_entries(&first).unwrap();
        all.extend(remote_entries(&second).unwrap());
        let text = render(&all);
        // The local wrapper is not in it, and `a` still names its own `rand`.
        assert_eq!(crates_of(&text).unwrap().len(), 3);
        assert!(!text.contains("wrapper"), "{text}");
        assert!(
            text.contains(&format!("\"rand 0.8.5 ({INDEX})\"")),
            "{text}"
        );
        // Reading its own text changes nothing.
        assert_eq!(render(&remote_entries(&text).unwrap()), text);
    }

    #[test]
    fn only_the_newest_compatible_version_is_kept() {
        let versions = [
            "0.0.1", "0.0.2", "0.2.9", "0.2.10", "0.3.0", "1.9.0", "1.10.0", "2.0.0",
        ];
        let lock: String = versions.iter().map(|v| remote("a", v, "")).collect();
        let user = remote("b", "1.0.0", "dependencies = [\"a 1.9.0\", \"a 2.0.0\"]");
        let text = newest_only(&(lock + &user)).unwrap();
        for version in versions {
            let kept = text.contains(&format!("version = \"{version}\""));
            assert_eq!(kept, !["0.2.9", "1.9.0"].contains(&version), "{version}");
        }
        assert!(
            text.contains("a 2.0.0 (") && !text.contains("a 1.9.0"),
            "{text}"
        );
    }

    #[test]
    fn a_crate_that_the_lock_does_not_have_is_refused() {
        let root = tempfile::tempdir().unwrap();
        let wrapper = root.path().join("wrapper");
        fs::create_dir(&wrapper).unwrap();
        let lock = remote("a", "1.0.0", "") + &remote("b", "1.0.0", "");
        fs::write(root.path().join(RUST_LOCK_FILE_NAME), &lock).unwrap();
        let policy = CargoPolicy::read(root.path()).unwrap();
        let check = |text: &str| {
            fs::write(wrapper.join("Cargo.lock"), text).unwrap();
            policy.check(&wrapper, "x").map_err(|e| e.to_string())
        };
        assert_eq!(
            check(&(entry("local", "0.1.0", "") + &remote("a", "1.0.0", ""))),
            Ok(())
        );
        let other_bytes =
            remote("a", "1.0.0", "").replace("checksum = \"1.0.0\"", "checksum = \"x\"");
        for text in [
            remote("a", "1.0.1", ""),
            remote("c", "1.0.0", ""),
            other_bytes,
        ] {
            assert!(
                check(&text).unwrap_err().contains("Run `finch fetch`"),
                "{text}"
            );
        }
        let policy = policy.may_add(true);
        assert_eq!(
            policy.check(&wrapper, "x").map_err(|e| e.to_string()),
            Ok(())
        );
    }
}
