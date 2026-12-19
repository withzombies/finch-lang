//! Mach-O / ELF object emission and host platform C compiler linker driver (`cc`/`clang`).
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
    /// Extra raw flags passed to the platform linker driver.
    pub extra_flags: Vec<String>,
    /// Optional path where the primary `.o` object file is kept for inspection
    /// (`guide/src/getting-started.md#running-single-file-scripts-with-finchc` line 57).
    pub keep_object: Option<PathBuf>,
    /// Linker driver command override (defaults to `cc` / `/usr/bin/cc`).
    pub driver: Option<String>,
    /// Link platform system libraries (`-lSystem` on macOS, `-lpthread -ldl -lm` on Linux).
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
            extra_flags: Vec::new(),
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

    /// Appends an extra raw flag passed to the linker driver.
    pub fn with_extra_flag(mut self, flag: impl Into<String>) -> Self {
        self.extra_flags.push(flag.into());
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

    /// Enables or disables default platform system library flags (`-lSystem`, etc.).
    pub const fn with_system_libs(mut self, enabled: bool) -> Self {
        self.link_system_libs = enabled;
        self
    }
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
        fs::write(keep_path, objects[0]).map_err(|source| LinkError::Io {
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
    struct StagedFileGuard(PathBuf);
    impl Drop for StagedFileGuard {
        fn drop(&mut self) {
            let _ = fs::remove_file(&self.0);
        }
    }
    let seq = STAGED_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let staged_guard =
        StagedFileGuard(dest_parent.join(format!(".finch-out-{}-{seq}.tmp", std::process::id())));
    let staged_path = staged_guard.0.as_path();

    // 4. Construct and invoke host C compiler driver (`cc` / `clang`).
    let driver = options
        .driver
        .clone()
        .or_else(|| std::env::var("CC").ok().filter(|v| !v.trim().is_empty()))
        .unwrap_or_else(|| "cc".to_owned());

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
                cmd.arg("-lSystem")
                    .arg("-lsqlite3")
                    .arg("-lcurl")
                    .arg("-lz");
            }
            SupportedTarget::LinuxArm64 | SupportedTarget::LinuxX86_64 => {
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
    for flag in &options.extra_flags {
        cmd.arg(flag);
    }
    cmd.arg("-o").arg(staged_path.as_os_str());

    let output = cmd.output().map_err(|source| LinkError::SpawnDriver {
        driver: driver.clone(),
        source,
    })?;

    if !output.status.success() {
        // `staged_path` is dropped automatically here, leaving `options.output_path` untouched.
        return Err(LinkError::LinkerFailed {
            driver,
            status_code: output.status.code(),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        });
    }

    // 5. Atomically install the linked executable into `options.output_path`.
    fs::rename(staged_path, &options.output_path).map_err(|source| LinkError::Io {
        action: "install linked executable",
        path: options.output_path.clone(),
        source,
    })?;
    std::mem::forget(staged_guard);

    Ok(LinkedExecutable {
        output_path: options.output_path.clone(),
        kept_object_path,
        driver,
    })
}
