//! Identify the sources of a Finch runtime.
//!
//! The build scripts of `finch-rt` and `finchc` compute the same stamp. The
//! archive exports it as a symbol name and the compiler compares the two.

use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};

/// The archive exports one symbol with this prefix, followed by the stamp.
pub const SYMBOL_PREFIX: &str = "finch_runtime_sources_";

/// Workspace crates that `libfinch_rt.a` is built from.
const CRATES: [&str; 4] = ["finch-abi", "finch-exports", "finch-rt", "finch-text"];

/// Pinned dependencies, their features and the build profiles.
const WORKSPACE_FILES: [&str; 2] = ["Cargo.lock", "Cargo.toml"];

/// Computes the stamp of the runtime sources in the checkout at `root`.
pub fn of(root: &Path) -> io::Result<String> {
    let mut hash = Fnv1a64(0xcbf2_9ce4_8422_2325);
    for (name, path) in sources(root)? {
        hash.field(name.as_bytes());
        hash.field(&read(&path)?);
    }
    Ok(format!("{:016x}", hash.0))
}

/// For a build script of a crate in `crates/`. Sets `FINCH_RUNTIME_SOURCES`
/// to the stamp and `FINCH_RUNTIME_SOURCES_SYMBOL` to the exported name.
pub fn emit_for_build_script() -> io::Result<()> {
    // Cargo starts a build script in its package's directory. Relative paths
    // keep a cached build valid after the checkout moves.
    let root = Path::new("../..");
    for path in inputs() {
        // Cargo looks at everything below a directory, including new files.
        if root.join(&path).exists() {
            println!("cargo::rerun-if-changed=../../{path}");
        }
    }
    let stamp = of(root)?;
    println!("cargo::rustc-env=FINCH_RUNTIME_SOURCES={stamp}");
    println!("cargo::rustc-env=FINCH_RUNTIME_SOURCES_SYMBOL={SYMBOL_PREFIX}{stamp}");
    Ok(())
}

/// Files and directories to read, relative to the checkout.
fn inputs() -> Vec<String> {
    let mut inputs: Vec<_> = WORKSPACE_FILES.map(String::from).into();
    for name in CRATES {
        for part in ["Cargo.toml", "build.rs", "src"] {
            inputs.push(format!("crates/{name}/{part}"));
        }
    }
    inputs
}

/// All files in the order of their names, whatever order the disk returns.
fn sources(root: &Path) -> io::Result<BTreeMap<String, PathBuf>> {
    let mut files = BTreeMap::new();
    for name in inputs() {
        let path = root.join(&name);
        if path.is_dir() {
            collect(&name, &path, &mut files)?;
        } else if path.exists() || !name.ends_with("/build.rs") {
            files.insert(name, path);
        }
    }
    Ok(files)
}

fn collect(prefix: &str, dir: &Path, files: &mut BTreeMap<String, PathBuf>) -> io::Result<()> {
    for entry in std::fs::read_dir(dir).map_err(|error| named(dir, &error))? {
        let path = entry?.path();
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| named(&path, &"the name is not UTF-8"))?;
        // Editors keep lock files here and Finder keeps .DS_Store.
        // Kani proof harnesses emit zero bytes into `libfinch_rt.a`.
        let is_dir = path.is_dir();
        if name.starts_with('.')
            || (is_dir && name == "kani_proofs")
            || (!is_dir && name == "kani_proofs.rs")
        {
            continue;
        }
        let name = format!("{prefix}/{name}");
        if is_dir {
            collect(&name, &path, files)?;
        } else {
            files.insert(name, path);
        }
    }
    Ok(())
}

fn read(path: &Path) -> io::Result<Vec<u8>> {
    std::fs::read(path).map_err(|error| named(path, &error))
}

fn named(path: &Path, error: &dyn std::fmt::Display) -> io::Error {
    io::Error::other(format!("{}: {error}", path.display()))
}

/// A hash that every Rust version computes in the same way. The sanitizers
/// build the runtime with a different Rust than the compiler.
struct Fnv1a64(u64);

impl Fnv1a64 {
    /// The length keeps the end of one field apart from the start of the next.
    fn field(&mut self, bytes: &[u8]) {
        for byte in (bytes.len() as u64).to_le_bytes().iter().chain(bytes) {
            self.0 = (self.0 ^ u64::from(*byte)).wrapping_mul(0x0100_0000_01b3);
        }
    }
}

#[cfg(test)]
mod tests;
