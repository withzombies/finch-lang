//! Mach-O / ELF object emission and target platform C compiler linker driver (`cc`/`clang`).
//!
//! Guarantees atomic output installation (historical design archive: `book/cranelift.md` lines 21–24) and
//! clean diagnostics when `libfinch_rt.a`, wrapper archives, or symbols are missing
//! (historical design archive: `book/plan.md` line 39).

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use finch_abi::SupportedTarget;
use tempfile::Builder as TempBuilder;

use crate::error::LinkError;
use crate::lower::CompiledObject;

/// Options controlling native executable linking.
#[derive(Debug, Clone)]
pub struct LinkOptions {
    /// Target platform being linked.
    pub target: SupportedTarget,
    /// Destination path for the finished native executable.
    pub output_path: PathBuf,
    /// Path to `libfinch_rt.a` (validated upfront before invoking the linker).
    pub runtime_lib: Option<PathBuf>,
    /// Additional static archives (e.g. generated Rust FFI wrapper `lib<pkg>.a` files)
    /// or pre-compiled `.o` objects.
    pub extra_libs: Vec<PathBuf>,
    /// Optional path where the primary `.o` object file is kept for inspection
    /// (`guide/src/getting-started.md#running-single-file-scripts-with-finchc` line 57).
    pub keep_object: Option<PathBuf>,
    /// Linker driver command override (defaults to `cc` / `/usr/bin/cc`).
    pub driver: Option<String>,
    /// Link platform libraries in addition to the C compiler driver defaults.
    pub link_system_libs: bool,
}

impl LinkOptions {
    /// Creates default link options targeting `target` writing to `output_path`.
    pub fn new(target: SupportedTarget, output_path: impl Into<PathBuf>) -> Self {
        Self {
            target,
            output_path: output_path.into(),
            runtime_lib: None,
            extra_libs: Vec::new(),
            keep_object: None,
            driver: None,
            link_system_libs: true,
        }
    }

    /// Sets the required Finch runtime static archive (`libfinch_rt.a`).
    pub fn with_runtime_lib(mut self, path: impl Into<PathBuf>) -> Self {
        self.runtime_lib = Some(path.into());
        self
    }

    /// Appends an additional static archive (e.g. Rust wrapper `lib<pkg>.a`) or object file.
    pub fn with_extra_lib(mut self, path: impl Into<PathBuf>) -> Self {
        self.extra_libs.push(path.into());
        self
    }

    /// Saves a copy of the emitted `.o` object file to `path` for inspection.
    pub fn with_keep_object(mut self, path: impl Into<PathBuf>) -> Self {
        self.keep_object = Some(path.into());
        self
    }

    /// Overrides the C compiler / linker driver command (default `"cc"`).
    pub fn with_driver(mut self, driver: impl Into<String>) -> Self {
        self.driver = Some(driver.into());
        self
    }

    /// The package cache and the link step must agree on the C driver.
    /// Prefer a configured Linux target linker over the host's `CC`.
    pub fn resolved_driver(&self) -> String {
        self.driver
            .clone()
            .unwrap_or_else(|| environment_driver(self.target, |name| std::env::var(name).ok()))
    }

    /// Enables or disables default platform system library flags (`-lSystem`, etc.).
    pub const fn with_system_libs(mut self, enabled: bool) -> Self {
        self.link_system_libs = enabled;
        self
    }
}

fn environment_driver(
    target: SupportedTarget,
    mut read: impl FnMut(&str) -> Option<String>,
) -> String {
    let mut get = |name: &str| read(name).filter(|s| !s.trim().is_empty());
    if target != SupportedTarget::MacOsArm64 {
        let triple = target.canonical_triple();
        let underscored = triple.replace('-', "_");
        let linker = format!("CARGO_TARGET_{}_LINKER", underscored.to_ascii_uppercase());
        if let Some(driver) = get(&linker)
            .or_else(|| get(&format!("CC_{triple}")))
            .or_else(|| get(&format!("CC_{underscored}")))
        {
            return driver;
        }
    }
    get("CC").unwrap_or_else(|| "cc".to_owned())
}

/// Summary returned after successfully linking a native executable.
#[derive(Debug, Clone)]
pub struct LinkedExecutable {
    /// Installed executable path.
    pub output_path: PathBuf,
    /// Optional preserved `.o` inspection file path.
    pub kept_object_path: Option<PathBuf>,
    /// Linker driver invoked (e.g. `"cc"`).
    pub driver: String,
}

/// Links one compiled [`CompiledObject`] into a standalone native executable.
pub fn link_executable(
    object: &CompiledObject,
    options: &LinkOptions,
) -> Result<LinkedExecutable, LinkError> {
    link_objects(&[object.object_bytes.as_slice()], options)
}

/// Links one or more raw `.o` object byte buffers into a standalone native executable.
///
/// The executable is first written to a temporary file in the destination directory
/// and atomically renamed into [`LinkOptions::output_path`] only after the linker
/// exits with status `0`.
pub fn link_objects(
    objects: &[&[u8]],
    options: &LinkOptions,
) -> Result<LinkedExecutable, LinkError> {
    if objects.is_empty() {
        return Err(LinkError::NoObjects);
    }

    // 1. Validate runtime archive and extra archives upfront so missing libraries
    //    surface clean diagnostics without leaking partial outputs.
    if let Some(rt_path) = &options.runtime_lib
        && !rt_path.is_file()
    {
        return Err(LinkError::MissingRuntimeLibrary {
            path: rt_path.clone(),
        });
    }
    for lib in &options.extra_libs {
        if !lib.is_file() {
            return Err(LinkError::MissingLibrary { path: lib.clone() });
        }
    }

    // 2. Materialize object bytes into temporary `.o` files (and optional `keep_object`).
    let work_dir = TempBuilder::new()
        .prefix("finch-link-")
        .tempdir()
        .map_err(|source| LinkError::Io {
            action: "create temporary link directory",
            path: std::env::temp_dir(),
            source,
        })?;

    let mut obj_paths = Vec::with_capacity(objects.len());
    for (idx, bytes) in objects.iter().enumerate() {
        let obj_path = work_dir.path().join(format!("unit_{idx}.o"));
        fs::write(&obj_path, bytes).map_err(|source| LinkError::Io {
            action: "write object file",
            path: obj_path.clone(),
            source,
        })?;
        obj_paths.push(obj_path);
    }

    let kept_object_path = if let Some(keep_path) = &options.keep_object {
        if let Some(parent) = keep_path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent).map_err(|source| LinkError::Io {
                action: "create parent directory for object file",
                path: parent.to_path_buf(),
                source,
            })?;
        }
        write_atomic(keep_path, objects[0]).map_err(|source| LinkError::Io {
            action: "write preserved object file",
            path: keep_path.clone(),
            source,
        })?;
        // Darwin records this exact path in the executable's OSO map.
        // Linking the temporary copy would break LLDB when work_dir drops.
        obj_paths[0] = keep_path.clone();
        Some(keep_path.clone())
    } else {
        None
    };

    // 3. Prepare atomic staged executable path in the destination directory without
    //    opening a writable FD in this process (avoids Linux `ETXTBSY` races when a
    //    sibling thread concurrently forks/execs while a `NamedTempFile` FD is open).
    let dest_parent = options
        .output_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(dest_parent).map_err(|source| LinkError::Io {
        action: "create output directory",
        path: dest_parent.to_path_buf(),
        source,
    })?;

    static STAGED_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    struct StagedFileGuard {
        path: PathBuf,
        installed: bool,
    }
    impl Drop for StagedFileGuard {
        fn drop(&mut self) {
            if !self.installed {
                let _ = fs::remove_file(&self.path);
            }
        }
    }
    let seq = STAGED_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let mut staged = StagedFileGuard {
        path: dest_parent.join(format!(".finch-out-{}-{seq}.tmp", std::process::id())),
        installed: false,
    };

    // 4. Construct and invoke the target C compiler driver.
    let driver = options.resolved_driver();

    let mut cmd = Command::new(&driver);
    if options.target == SupportedTarget::MacOsArm64 {
        cmd.arg("-arch").arg("arm64");
    }
    for obj_path in &obj_paths {
        cmd.arg(obj_path);
    }
    // A Rust adapter can call back into the scheduler through finch-runtime.
    // ELF linkers scan each archive once unless they belong to a group.
    let group_archives = options.target != SupportedTarget::MacOsArm64
        && options.runtime_lib.is_some()
        && !options.extra_libs.is_empty();
    if group_archives {
        cmd.arg("-Wl,--start-group");
    }
    if let Some(rt_path) = &options.runtime_lib {
        cmd.arg(rt_path);
    }
    for lib in &options.extra_libs {
        cmd.arg(lib);
    }
    if group_archives {
        cmd.arg("-Wl,--end-group");
    }
    if options.link_system_libs {
        match options.target {
            SupportedTarget::MacOsArm64 => {
                // The Darwin C driver already adds libSystem.
                cmd.arg("-lsqlite3").arg("-lcurl").arg("-lz");
            }
            SupportedTarget::LinuxArm64 | SupportedTarget::LinuxX64 => {
                cmd.arg("-Wl,--as-needed")
                    .arg("-lsqlite3")
                    .arg("-lcurl")
                    .arg("-lz")
                    .arg("-lpthread")
                    .arg("-ldl")
                    .arg("-lm");
            }
        }
    }
    // The runtime holds the whole standard library's native part. Keep only what
    // the program can reach, as Cargo does.
    cmd.arg(match options.target {
        SupportedTarget::MacOsArm64 => "-Wl,-dead_strip",
        SupportedTarget::LinuxArm64 | SupportedTarget::LinuxX64 => "-Wl,--gc-sections",
    });
    cmd.arg("-o").arg(&staged.path);
    if options.target == SupportedTarget::MacOsArm64 {
        // Two builds of one program should be the same file, as on Linux. Darwin
        // stores the name of the output, and the path and age of each object.
        if let Some(name) = options.output_path.file_name() {
            for argument in ["-final_output".as_ref(), name] {
                cmd.arg("-Xlinker").arg(argument);
            }
        }
        // LLDB finds an object that we keep by its path and age.
        if kept_object_path.is_none() {
            let mut folder = work_dir.path().as_os_str().to_owned();
            folder.push("/");
            for argument in ["-oso_prefix".as_ref(), folder.as_os_str()] {
                cmd.arg("-Xlinker").arg(argument);
            }
            cmd.env("ZERO_AR_DATE", "1");
        }
    }

    let output = cmd.output().map_err(|source| LinkError::SpawnDriver {
        driver: driver.clone(),
        source,
    })?;

    if !output.status.success() {
        // The guard removes partial output and preserves the installed binary.
        return Err(LinkError::LinkerFailed {
            driver,
            status_code: output.status.code(),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        });
    }

    // 5. Atomically install the linked executable into `options.output_path`.
    fs::rename(&staged.path, &options.output_path).map_err(|source| LinkError::Io {
        action: "install linked executable",
        path: options.output_path.clone(),
        source,
    })?;
    // Disarm file removal while still dropping the path allocation on every link.
    staged.installed = true;

    Ok(LinkedExecutable {
        output_path: options.output_path.clone(),
        kept_object_path,
        driver,
    })
}

/// Write beside `path` and rename, so a reader never sees a partial object.
fn write_atomic(path: &std::path::Path, bytes: &[u8]) -> std::io::Result<()> {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(format!(".{}.tmp", std::process::id()));
    let temp = path.with_file_name(name);
    fs::write(&temp, bytes)?;
    fs::rename(&temp, path).inspect_err(|_| {
        let _ = fs::remove_file(&temp);
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn linux_linker_priority_uses_the_selected_target() {
        let env = [
            (
                "CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_LINKER",
                "/path with spaces/x86-gcc",
            ),
            ("CC_x86_64-unknown-linux-gnu", "x86-cc"),
            ("CC_x86_64_unknown_linux_gnu", "x86-cc-fallback"),
            ("CC_aarch64_unknown_linux_gnu", "arm-cc"),
            ("CC", "host-cc"),
        ];
        let driver = |target, start| {
            environment_driver(target, |name| {
                env.iter()
                    .skip(start)
                    .find_map(|&(key, value)| (name == key).then(|| value.to_owned()))
            })
        };
        for (start, expected) in [
            (0, "/path with spaces/x86-gcc"),
            (1, "x86-cc"),
            (2, "x86-cc-fallback"),
            (3, "host-cc"),
            (5, "cc"),
        ] {
            assert_eq!(driver(SupportedTarget::LinuxX64, start), expected);
        }
        assert_eq!(driver(SupportedTarget::LinuxArm64, 0), "arm-cc");
        assert_eq!(driver(SupportedTarget::MacOsArm64, 0), "host-cc");
        assert_eq!(
            environment_driver(SupportedTarget::LinuxX64, |_| Some("  ".to_owned())),
            "cc"
        );
        let forced = LinkOptions::new(SupportedTarget::LinuxX64, "out").with_driver("override");
        assert_eq!(forced.resolved_driver(), "override");
    }
}
