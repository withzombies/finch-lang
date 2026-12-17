//! Cargo-style ASCII dependency tree renderer (`finch tree`) marking shared
//! diamond Finch crates with `(*)` and displaying `[dev-dependencies]` and `[rust.*]` nodes.

use core::fmt::Write as _;
use std::collections::BTreeSet;

use crate::workspace::{PackageInfo, Workspace, WorkspaceError};

/// Renders the ASCII dependency tree for the selected package(s) in `ws`.
pub fn render_workspace_tree(
    ws: &Workspace,
    package_flag: Option<&str>,
) -> Result<String, WorkspaceError> {
    let roots = if let Some(pkg) = package_flag {
        let _ = ws.package(pkg)?;
        vec![pkg.to_string()]
    } else if let Some(cur) = &ws.current_package {
        vec![cur.clone()]
    } else {
        ws.members.clone()
    };

    let mut out = String::new();
    for (idx, root_name) in roots.iter().enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        let pkg = ws.package(root_name)?;
        let mut visited = BTreeSet::new();
        render_root_tree(ws, pkg, &mut visited, &mut out);
    }

    Ok(out)
}

enum TreeChild<'a> {
    FinchDep {
        alias: &'a str,
        pkg: &'a PackageInfo,
    },
    RustDep {
        alias: &'a str,
        crate_name: &'a str,
        source_label: String,
    },
}

fn render_root_tree(
    ws: &Workspace,
    pkg: &PackageInfo,
    visited: &mut BTreeSet<String>,
    out: &mut String,
) {
    let _ = writeln!(
        out,
        "{} v{} ({})",
        pkg.name,
        pkg.version,
        pkg.manifest_dir.display()
    );
    visited.insert(pkg.name.clone());

    let normal_children = collect_normal_children(ws, pkg);
    let has_dev = !pkg.dev_dependencies.is_empty();

    let total_normal = normal_children.len();
    for (idx, child) in normal_children.into_iter().enumerate() {
        let is_last = idx + 1 == total_normal && !has_dev;
        render_child(ws, child, "", is_last, visited, out);
    }

    if has_dev {
        let _ = writeln!(out, "[dev-dependencies]");
        let dev_list: Vec<_> = pkg.dev_dependencies.values().collect();
        let total_dev = dev_list.len();
        for (idx, edge) in dev_list.into_iter().enumerate() {
            if let Some(dep_pkg) = ws.packages.get(&edge.package_name) {
                let is_last = idx + 1 == total_dev;
                render_child(
                    ws,
                    TreeChild::FinchDep {
                        alias: &edge.alias,
                        pkg: dep_pkg,
                    },
                    "",
                    is_last,
                    visited,
                    out,
                );
            }
        }
    }
}

fn render_child(
    ws: &Workspace,
    child: TreeChild<'_>,
    prefix: &str,
    is_last: bool,
    visited: &mut BTreeSet<String>,
    out: &mut String,
) {
    let branch = if is_last { "└── " } else { "├── " };
    let next_prefix = if is_last {
        format!("{prefix}    ")
    } else {
        format!("{prefix}│   ")
    };

    match child {
        TreeChild::RustDep {
            alias,
            crate_name,
            source_label,
        } => {
            let _ = writeln!(
                out,
                "{prefix}{branch}{alias} [rust: {crate_name} ({source_label})]"
            );
        }
        TreeChild::FinchDep { alias, pkg } => {
            let alias_suffix = if alias != pkg.name {
                format!(" as {alias}")
            } else {
                String::new()
            };
            let already_seen = !visited.insert(pkg.name.clone());
            let dup_marker = if already_seen { " (*)" } else { "" };
            let _ = writeln!(
                out,
                "{prefix}{branch}{} v{} ({}){alias_suffix}{dup_marker}",
                pkg.name,
                pkg.version,
                pkg.manifest_dir.display()
            );

            if !already_seen {
                let children = collect_normal_children(ws, pkg);
                let total = children.len();
                for (idx, sub) in children.into_iter().enumerate() {
                    render_child(ws, sub, &next_prefix, idx + 1 == total, visited, out);
                }
            }
        }
    }
}

fn collect_normal_children<'a>(ws: &'a Workspace, pkg: &'a PackageInfo) -> Vec<TreeChild<'a>> {
    let mut children = Vec::new();
    for edge in pkg.dependencies.values() {
        if let Some(dep_pkg) = ws.packages.get(&edge.package_name) {
            children.push(TreeChild::FinchDep {
                alias: &edge.alias,
                pkg: dep_pkg,
            });
        }
    }
    for (alias, rust_cfg) in &pkg.rust_deps {
        let crate_name = rust_cfg.effective_crate_name(alias);
        let source_label = if let Some(path) = &rust_cfg.path {
            path.display().to_string()
        } else if let Some(ver) = &rust_cfg.version {
            format!("v{ver}")
        } else {
            "path".to_string()
        };
        children.push(TreeChild::RustDep {
            alias,
            crate_name,
            source_label,
        });
    }
    children
}
