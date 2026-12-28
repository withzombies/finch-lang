//! Fingerprint the same snapshot that will be passed to semantic analysis.
//! Reopening a file here can cache old machine code under the key for a new edit.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use finch_abi::{ABI_VERSION, SupportedTarget};
use finch_codegen::LinkOptions;
use finch_diagnostics::lines::FileLines;
use finch_mutate::Selection;
use finch_sema::{ImportGraph, PackageInput};
use finchc::DriverError;

use crate::packed::PackedFolder;

use super::{BuildConfig, BuildError, COMPILER_VERSION, ResolvedRustBinding};
use crate::workspace::{BinTarget, PackageInfo};

/// What is made from the sources. Two products of one package never share a key.
#[derive(Clone, Copy)]
pub(crate) enum Product<'a> {
    Library,
    Binary(&'a BinTarget),
    Tests(Suite<'a>),
}

#[derive(Clone, Copy)]
pub(crate) struct Suite<'a> {
    pub(crate) name: &'a str,
    pub(crate) graph: ImportGraph,
    /// A test that no name selects is not in the program.
    pub(crate) name_filters: &'a [String],
    pub(crate) extra: Extra<'a>,
}

/// What a test program holds besides the tests and what they test.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) enum Extra<'a> {
    #[default]
    Nothing,
    /// Changes of itself, for `finch mutate`.
    Mutants(&'a Mutants),
    /// A mark at each place, for `finch test --coverage`.
    Marks,
    /// A counter at each place, also in the library, for `finch fuzz`.
    Counters,
}

impl Extra<'_> {
    /// The end of the name of such a program.
    pub(crate) const fn suffix(self) -> &'static str {
        match self {
            Self::Nothing => "",
            Self::Mutants(_) => "--mutants",
            Self::Marks => "--coverage",
            Self::Counters => "--fuzz",
        }
    }
}

/// Which changes of itself a test program holds.
#[derive(Debug, Clone)]
pub(crate) struct Mutants {
    pub(crate) selection: Selection,
    /// Only the code in this file or folder changes.
    pub(crate) within: Option<PathBuf>,
    /// Only the code on these lines changes, for each package by its name.
    pub(crate) lines: Option<BTreeMap<String, FileLines>>,
}

impl Product<'_> {
    const fn graph(self) -> ImportGraph {
        match self {
            Self::Library | Self::Binary(_) => ImportGraph::Production,
            Self::Tests(suite) => suite.graph,
        }
    }
}

pub(crate) fn compute(
    pkg: &PackageInfo,
    product: Product<'_>,
    input: &PackageInput,
    target: SupportedTarget,
    config: &BuildConfig,
    upstream: &BTreeMap<String, String>,
    bindings: &[ResolvedRustBinding],
) -> Result<String, BuildError> {
    let mut hash = Fingerprint::default();
    hash.update_str(if config.release {
        "finch-build-v5-checked-stack-production"
    } else {
        "finch-build-v5-checked-stack-dwarf"
    });
    hash.update_str(COMPILER_VERSION);
    // This program holds the code generator and the standard library. A build
    // from source replaces both and keeps the version.
    let tool =
        std::env::current_exe().map_err(DriverError::io("find this tool", Path::new("finch")))?;
    hash.replaceable(&tool)
        .map_err(DriverError::io("fingerprint this tool", &tool))?;
    hash.update_u64(u64::from(ABI_VERSION));
    hash.update_str(target.canonical_triple());
    hash.update_str(config.profile_dir_name());
    hash.update_str(&pkg.name);
    hash.update_str(&pkg.version);
    // Preserve native paths, even when two source labels display identically.
    hash.update_bytes(pkg.manifest_path.as_os_str().as_encoded_bytes());
    hash.update_str(&pkg.manifest_source);
    match product {
        Product::Library => hash.update_str("library"),
        Product::Binary(bin) => {
            hash.update_str("binary");
            hash.update_str(&bin.name);
            hash.update_bytes(bin.path.as_os_str().as_encoded_bytes());
        }
        Product::Tests(suite) => {
            hash.update_str("tests");
            hash.update_str(suite.name);
            hash.update_str(&format!("{:?}", suite.graph));
            hash.update_u64(suite.name_filters.len() as u64);
            for part in suite.name_filters {
                hash.update_str(part);
            }
            match suite.extra {
                Extra::Nothing => {}
                Extra::Marks => hash.update_str("marks"),
                Extra::Counters => hash.update_str("counters"),
                Extra::Mutants(mutants) => {
                    hash.update_str("mutants");
                    hash.update_u64(mutants.selection.iter().count() as u64);
                    for kind in mutants.selection.iter() {
                        hash.update_str(kind.name());
                    }
                    let within = mutants.within.as_deref().unwrap_or(Path::new(""));
                    hash.update_bytes(within.as_os_str().as_encoded_bytes());
                    let lines = mutants.lines.as_ref();
                    hash.update_u64(u64::from(lines.is_some()));
                    let lines = lines.and_then(|lines| lines.get(&pkg.name));
                    for (path, ranges) in lines.into_iter().flat_map(FileLines::iter) {
                        hash.update_bytes(path.as_os_str().as_encoded_bytes());
                        hash.update_u64(ranges.len() as u64);
                        for range in ranges {
                            hash.update_u64(u64::from(*range.start()));
                            hash.update_u64(u64::from(*range.end()));
                        }
                    }
                }
            }
        }
    }

    // Assembly orders directories and files deterministically. The dependency
    // code is still lowered into the consumer, so its implementation matters.
    hash.update_str(&input.root_module_name);
    hash.update_u64(input.modules.len() as u64);
    for module in &input.modules {
        hash.update_str(
            module
                .package_name
                .as_deref()
                .unwrap_or(&input.package_name),
        );
        hash.update_str(&module.name);
        // An edit of a test file leaves a build up to date, and the suites that
        // do not see it.
        let files = module.files.iter();
        let files: Vec<_> = files
            .filter(|(path, _)| input.is_read(module, path, product.graph()))
            .collect();
        hash.update_u64(files.len() as u64);
        for (path, source) in files {
            hash.update_str(path);
            hash.update_str(source);
        }
    }

    // Only which files a program can have. What is in them belongs to `binary`.
    hash.update_u64(input.packed_modules.len() as u64);
    for module in &input.packed_modules {
        hash.update_str(&module.name);
        hash.update_str(&module.symbol);
    }

    hash.update_u64(upstream.len() as u64);
    for (name, fingerprint) in upstream {
        hash.update_str(name);
        hash.update_str(fingerprint);
    }
    hash.update_u64(bindings.len() as u64);
    for binding in bindings {
        hash.update_str(&binding.package_name);
        hash.update_u64(binding.binding.summary.fingerprint);
    }
    Ok(hash.finish_hex())
}

/// Apart from the key of the sources, so that a cold build can defer resolving
/// archives until after type checking. A warm build must match all native inputs
/// in link order.
pub(super) fn binary(options: &LinkOptions, packed: &[PackedFolder]) -> Result<String, BuildError> {
    let mut hash = Fingerprint::default();
    // A different Linux sysroot or target toolchain can use the very
    // same object inputs. Re-link a warm package when its driver changes.
    if options.target != SupportedTarget::MacOsArm64 {
        hash.update_str(&options.resolved_driver());
    }
    if let Some(runtime) = &options.runtime_lib {
        hash.update_bytes(runtime.as_os_str().as_encoded_bytes());
        hash.replaceable(runtime)
            .map_err(DriverError::io("fingerprint runtime archive", runtime))?;
    }
    // Cargo may copy a fresh staticlib back to its output path even on a
    // cache hit. The file identity can change while the program stays identical.
    for archive in &options.extra_libs {
        hash.update_bytes(archive.as_os_str().as_encoded_bytes());
        hash.contents(archive)
            .map_err(DriverError::io("fingerprint native archive", archive))?;
    }
    // These bytes are the same for the same files.
    for folder in packed {
        hash.update_bytes(&folder.object);
    }
    Ok(hash.finish_hex())
}

/// A build that was stopped can leave the object of other sources behind.
pub(super) fn object(object: &[u8]) -> String {
    blake3::hash(object).to_hex().to_string()
}

/// Which file lies at `path`, or none. Two packages can have a program of the
/// same name, and then each build replaces that of the other one.
pub(super) fn installed(path: &Path) -> Option<String> {
    let mut hash = Fingerprint::default();
    hash.installed(path).ok()?;
    Some(hash.finish_hex())
}

/// Length-prefix variable-sized fields so two different sequences of
/// paths and file contents cannot encode the same input.
#[derive(Default)]
struct Fingerprint(blake3::Hasher);

impl Fingerprint {
    fn update_bytes(&mut self, bytes: &[u8]) {
        self.update_u64(bytes.len() as u64);
        self.0.update(bytes);
    }

    fn update_str(&mut self, s: &str) {
        self.update_bytes(s.as_bytes());
    }

    fn update_u64(&mut self, value: u64) {
        self.0.update(&value.to_le_bytes());
    }

    fn contents(&mut self, path: &Path) -> std::io::Result<()> {
        let mut contents = blake3::Hasher::new();
        contents.update_reader(std::fs::File::open(path)?)?;
        self.update_bytes(contents.finalize().as_bytes());
        Ok(())
    }

    /// Without the change time, which moves with every new link to the file.
    #[cfg(unix)]
    fn installed(&mut self, path: &Path) -> std::io::Result<()> {
        use std::os::unix::fs::MetadataExt;
        let meta = path.metadata()?;
        self.update_u64(meta.dev());
        self.update_u64(meta.ino());
        self.update_u64(meta.len());
        self.update_u64(meta.mtime() as u64);
        self.update_u64(meta.mtime_nsec() as u64);
        Ok(())
    }

    #[cfg(not(unix))]
    fn installed(&mut self, path: &Path) -> std::io::Result<()> {
        self.contents(path)
    }

    // Debug runtimes and tools can exceed 150 MiB. Track replacement by device and
    // inode, and in-place edits by change time even when mtime is preserved.
    #[cfg(unix)]
    fn replaceable(&mut self, path: &Path) -> std::io::Result<()> {
        use std::os::unix::fs::MetadataExt;
        self.installed(path)?;
        let meta = path.metadata()?;
        self.update_u64(meta.ctime() as u64);
        self.update_u64(meta.ctime_nsec() as u64);
        Ok(())
    }

    #[cfg(not(unix))]
    fn replaceable(&mut self, path: &Path) -> std::io::Result<()> {
        self.contents(path)
    }

    fn finish_hex(&self) -> String {
        self.0.finalize().to_hex().to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::linker::{assemble_binary_package_input, assemble_library_package_input};
    use crate::workspace::Workspace;
    use finch_sema::ImportGraph;
    use std::fs;
    use tempfile::TempDir;

    const MANIFEST: &str = "[package]\nname = \"sample\"\nversion = \"0.1.0\"\n";

    fn write(root: &Path, path: &str, contents: &str) {
        let path = root.join(path);
        fs::create_dir_all(path.parent().expect("parent directory")).expect("create fixture");
        fs::write(path, contents).expect("write fixture");
    }

    fn snapshot(
        root: &Path,
        bin_name: Option<&str>,
    ) -> (PackageInfo, Option<BinTarget>, PackageInput) {
        let ws = Workspace::discover(root, None, None, crate::SourceAccess::Offline)
            .expect("load package");
        let pkg = ws.package("sample").expect("sample");
        let bin = bin_name.map(|name| {
            pkg.targets
                .bins
                .iter()
                .find(|bin| bin.name == name)
                .expect("binary")
        });
        let mut cache = BTreeMap::new();
        let (input, _) = match bin {
            Some(bin) => {
                assemble_binary_package_input(&ws, pkg, bin, &mut cache, ImportGraph::Production)
            }
            None => assemble_library_package_input(&ws, pkg, &mut cache, ImportGraph::Production),
        }
        .expect("assemble");
        (pkg.clone(), bin.cloned(), input)
    }

    fn key((pkg, bin, input): &(PackageInfo, Option<BinTarget>, PackageInput)) -> String {
        let config = BuildConfig {
            release: false,
            verbose: false,
            runtime_lib: None,
            color: finch_diagnostics::ColorMode::Plain,
        };
        compute(
            pkg,
            bin.as_ref().map_or(Product::Library, Product::Binary),
            input,
            SupportedTarget::MacOsArm64,
            &config,
            &BTreeMap::new(),
            &[],
        )
        .expect("fingerprint")
    }

    #[test]
    fn changing_linux_linker_invalidates_a_warm_binary() {
        let first =
            LinkOptions::new(SupportedTarget::LinuxX64, "output").with_driver("toolchain-a/cc");
        let second = first.clone().with_driver("toolchain-b/cc");
        assert_ne!(
            binary(&first, &[]).expect("initial link"),
            binary(&second, &[]).expect("changed linker"),
        );
    }

    #[test]
    fn fingerprint_follows_the_loaded_source_and_manifest_even_after_an_edit() {
        let dir = TempDir::new().expect("project");
        let root = dir.path();
        write(root, "finch.toml", MANIFEST);
        write(root, "src/main.finch", "func main() { print(answer()) }");
        write(root, "src/util.finch", "func answer() -> Int { 1 }");
        let first = snapshot(root, Some("sample"));
        let before = key(&first);
        assert_eq!(before, key(&snapshot(root, Some("sample"))));

        write(root, "src/util.finch", "func answer() -> Int { 2 }");
        let after = key(&snapshot(root, Some("sample")));
        assert_ne!(before, after);
        write(root, "finch.toml", &format!("{MANIFEST}# edit\n"));
        assert_ne!(after, key(&snapshot(root, Some("sample"))));
        dir.close().expect("remove fixture");
        assert_eq!(before, key(&first));
    }

    #[test]
    fn library_and_binary_targets_only_track_their_own_assembled_inputs() {
        let dir = TempDir::new().expect("project");
        let root = dir.path();
        write(root, "finch.toml", MANIFEST);
        write(root, "src/lib.finch", "pub func answer() -> Int { 1 }");
        write(root, "src/main.finch", "func main() {}");
        write(root, "src/bin/other.finch", "func main() {}");
        let lib = key(&snapshot(root, None));
        let main = key(&snapshot(root, Some("sample")));
        let other = key(&snapshot(root, Some("other")));
        assert_ne!(other, main);

        write(root, "src/bin/other.finch", "func main() { print(3) }");
        assert_eq!(lib, key(&snapshot(root, None)));
        assert_eq!(main, key(&snapshot(root, Some("sample"))));
        assert_ne!(other, key(&snapshot(root, Some("other"))));
        write(root, "src/lib.finch", "pub func answer() -> Int { 2 }");
        assert_ne!(lib, key(&snapshot(root, None)));
        assert_ne!(main, key(&snapshot(root, Some("sample"))));
    }

    #[test]
    fn dependency_sources_and_aliases_are_part_of_the_compiled_snapshot() {
        let dir = TempDir::new().expect("project");
        let root = dir.path();
        write(
            root,
            "finch.toml",
            &format!("{MANIFEST}[dependencies]\ncalc = {{ path = 'dep' }}\n"),
        );
        write(root, "src/main.finch", "func main() {}");
        write(
            root,
            "dep/finch.toml",
            "[package]\nname = 'maths'\nversion = '0.1.0'\n",
        );
        write(root, "dep/src/lib.finch", "pub func answer() -> Int { 1 }");
        let mut loaded = snapshot(root, Some("sample"));
        let original = key(&loaded);
        write(root, "dep/src/lib.finch", "pub func answer() -> Int { 2 }");
        assert_ne!(original, key(&snapshot(root, Some("sample"))));
        let dep = loaded
            .2
            .modules
            .iter_mut()
            .find(|m| m.name == "calc")
            .expect("alias");
        dep.name = "renamed".to_string();
        assert_ne!(original, key(&loaded));
    }

    #[cfg(unix)]
    #[test]
    fn non_utf8_roots_with_identical_display_names_have_distinct_keys() {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt;
        let dir = TempDir::new().expect("workspace");
        write(dir.path(), "finch.toml", MANIFEST);
        write(dir.path(), "src/bin/extra.finch", "func main() {}");
        // APFS rejects non-UTF-8 directory entries. Exercise the loaded
        // native paths without asking the host filesystem to create them.
        let load = |byte| {
            let root = dir.path().join(OsString::from_vec(vec![byte]));
            let (mut pkg, bin, mut input) = snapshot(dir.path(), Some("extra"));
            let mut bin = bin.expect("extra");
            pkg.manifest_path = root.join("finch.toml");
            bin.path = root.join("src/bin/extra.finch");
            input.modules[0].files[0].0 = bin.path.display().to_string();
            (pkg, Some(bin), input)
        };
        let a = load(0xfe);
        let b = load(0xff);
        assert_eq!(a.2.modules[0].files, b.2.modules[0].files);
        assert_ne!(key(&a), key(&b));
    }
}
