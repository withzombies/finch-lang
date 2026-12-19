//! Read-only project discovery for editors. Reuse the package resolver and
//! build layout. Never ask Cargo to build a shim or execute project code.
use crate::cli::{CliError, Command, take_value};
use crate::{BuildConfig, PackageInfo, Workspace};
use serde::Serialize;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct MetadataArgs {
    pub manifest_path: Option<PathBuf>,
    pub release: bool,
}

pub(super) fn parse(args: &[String]) -> Result<Command, CliError> {
    let mut out = MetadataArgs::default();
    let mut i = 0;
    while let Some(arg) = args.get(i) {
        let (flag, inline) = arg
            .split_once('=')
            .map_or((arg.as_str(), None), |(k, v)| (k, Some(v)));
        let mut value = || match inline {
            Some(v) => Ok(v.to_owned()),
            None => {
                i += 1;
                take_value(args, i, "metadata", flag)
            }
        };
        match flag {
            "-h" | "--help" if inline.is_none() => {
                return Ok(Command::Help(Some("metadata".into())));
            }
            "--release" if inline.is_none() => out.release = true,
            "--manifest-path" => out.manifest_path = Some(value()?.into()),
            "--format" => {
                let format = value()?;
                if format != "json" {
                    return Err(CliError::InvalidMetadataFormat(format));
                }
            }
            _ if flag.starts_with('-') => {
                return Err(CliError::UnknownFlag {
                    subcommand: "metadata",
                    flag: arg.clone(),
                });
            }
            _ => {
                return Err(CliError::UnexpectedPositional {
                    subcommand: "metadata",
                    value: arg.clone(),
                });
            }
        }
        i += 1;
    }
    Ok(Command::Metadata(out))
}

#[derive(Serialize)]
struct Metadata<'a> {
    version: u32,
    workspace_root: &'a Path,
    target_directory: &'a Path,
    workspace_members: &'a [String],
    current_package: Option<&'a str>,
    profile: &'static str,
    packages: Vec<Package<'a>>,
}

#[derive(Serialize)]
struct Package<'a> {
    name: &'a str,
    version: &'a str,
    manifest_path: &'a Path,
    source_root: PathBuf,
    targets: Vec<Target<'a>>,
    dependencies: Vec<&'a str>,
    dev_dependencies: Vec<&'a str>,
    rust_imports: Vec<&'a str>,
}

#[derive(Serialize)]
struct Target<'a> {
    kind: &'static str,
    name: &'a str,
    src_path: &'a Path,
    executable: Option<PathBuf>,
}

fn describe<'a>(package: &'a PackageInfo, ws: &Workspace, config: &BuildConfig) -> Package<'a> {
    let mut targets = Vec::new();
    if let Some(lib) = &package.targets.lib {
        targets.push(Target {
            kind: "lib",
            name: &package.name,
            src_path: &lib.entry_path,
            executable: None,
        });
    }
    targets.extend(package.targets.bins.iter().map(|bin| Target {
        kind: "bin",
        name: &bin.name,
        src_path: &bin.path,
        executable: Some(config.executable(ws, bin)),
    }));
    targets.extend(package.targets.integration_tests.iter().map(|test| Target {
        kind: "test",
        name: &test.name,
        src_path: &test.path,
        executable: None,
    }));
    Package {
        name: &package.name,
        version: &package.version,
        manifest_path: &package.manifest_path,
        source_root: package.source_root(),
        targets,
        dependencies: package
            .dependencies
            .values()
            .map(|dep| dep.package_name.as_str())
            .collect(),
        dev_dependencies: package
            .dev_dependencies
            .values()
            .map(|dep| dep.package_name.as_str())
            .collect(),
        rust_imports: package.rust_deps.keys().map(String::as_str).collect(),
    }
}

/// Version 1 is a single JSON object with absolute workspace, source and
/// output paths. Libraries and test source files have no runnable binary.
pub fn write(ws: &Workspace, release: bool, mut output: impl Write) -> io::Result<()> {
    let config = BuildConfig {
        release,
        verbose: false,
        runtime_lib: None,
    };
    let metadata = Metadata {
        version: 1,
        workspace_root: &ws.root_dir,
        target_directory: &ws.target_dir,
        workspace_members: &ws.members,
        current_package: ws.current_package.as_deref(),
        profile: config.profile_dir_name(),
        packages: ws
            .packages
            .values()
            .map(|p| describe(p, ws, &config))
            .collect(),
    };
    // Finish serialization before writing any bytes, including on a path
    // that cannot be represented in JSON.
    let data = serde_json::to_vec(&metadata)?;
    output.write_all(&data)?;
    output.write_all(b"\n")
}
