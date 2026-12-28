//! What `finchc dump-ast`, `dump-hir`, `dump-mir` and `dump-clif` print.

use core::fmt::Write as _;

use finch_codegen::compile_verified;
use finch_diagnostics::{DiagnosticBag, SourceMap};
use finch_mir::format_module;
use finch_sema::{SendCondition, TypeFacts, TypedPackage, target_env_for};
use finch_syntax::parse_with_target;

use crate::backend::{LoweredProgram, Product};
use crate::cli::{DumpArgs, DumpStage};
use crate::driver::{DriverError, check_path};
use crate::project::load_project;

/// Returns what `finchc dump-ast`, `dump-hir`, `dump-mir` or `dump-clif` prints.
pub fn dump(stage: DumpStage, args: &DumpArgs) -> Result<String, DriverError> {
    match stage {
        DumpStage::Ast => dump_ast(args),
        DumpStage::Hir => dump_hir(args),
        DumpStage::Mir => dump_mir(args),
        DumpStage::Clif => dump_clif(args),
    }
}

/// Parses all source files in `args.path` and returns a deterministic AST dump
/// (`finchc dump-ast <path>`).
pub fn dump_ast(args: &DumpArgs) -> Result<String, DriverError> {
    let project = load_project(Some(&args.path), args.target.as_deref())?;
    let target_env = target_env_for(project.target);
    let mut source_map = SourceMap::new();
    let mut bag = DiagnosticBag::new();
    let mut out = String::new();

    for module in &project.package_input.modules {
        let _ = writeln!(out, "// === module {} ===", module.name);
        for (file_name, source) in &module.files {
            let file_id = source_map.add_file(file_name.clone(), source.clone());
            let ast = parse_with_target(file_id, source, target_env, &mut bag);
            let _ = writeln!(out, "// file: {file_name}");
            let _ = writeln!(out, "{ast:#?}");
        }
    }

    if bag.has_errors() {
        bag.sort_deterministic();
        return Err(DriverError::Diagnostics {
            source_map,
            diagnostics: bag,
        });
    }

    Ok(out)
}

/// Runs semantic checking on `args.path` and returns a deterministic typed HIR
/// dump (`finchc dump-hir <path>`).
pub fn dump_hir(args: &DumpArgs) -> Result<String, DriverError> {
    let checked = check_path(Some(&args.path), args.target.as_deref())?;
    Ok(format_typed_package_hir(&checked.sema.package))
}

fn lower_for_dump(args: &DumpArgs) -> Result<LoweredProgram, DriverError> {
    let checked = check_path(Some(&args.path), args.target.as_deref())?;
    // Dumps also accept a library fragment without a main declaration.
    let package = &checked.sema.package;
    let product = if package
        .modules
        .get(&package.root_module)
        .is_some_and(|m| m.functions.iter().any(|f| f.name == "main"))
    {
        Product::Binary
    } else {
        Product::Library
    };
    Ok(product.lower(checked.sema, checked.target, args.release)?)
}

/// Pretty-print the same verified MIR used by native builds.
pub fn dump_mir(args: &DumpArgs) -> Result<String, DriverError> {
    Ok(format_module(lower_for_dump(args)?.mir.as_module()))
}

/// Emit verified Cranelift IR for `finchc dump-clif`.
pub fn dump_clif(args: &DumpArgs) -> Result<String, DriverError> {
    let program = lower_for_dump(args)?;
    let compiled = compile_verified(&program.mir, &program.options.with_capture_clif(true))?;
    Ok(compiled.clif_ir.unwrap_or_default())
}

/// Formats a deterministic, human-readable HIR dump of a [`TypedPackage`].
pub(crate) fn format_typed_package_hir(pkg: &TypedPackage) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "package {} ({})", pkg.package_name, pkg.package_id);

    for hmod in pkg.modules.values() {
        let _ = writeln!(out, "\nmodule {} ({}) {{", hmod.name, hmod.id);

        for s in &hmod.structs {
            let vis = if s.vis.is_pub() { "pub " } else { "" };
            let facts = pkg.type_facts.get(&s.def_id);
            let send_tag = match facts.map(TypeFacts::send_condition) {
                Some(SendCondition::Always) => " [Send]".to_string(),
                Some(SendCondition::IfArguments(stored)) => {
                    let params = stored.iter().filter_map(|&at| s.generics.get(at));
                    let names: Vec<_> = params.map(|param| param.name.as_str()).collect();
                    format!(" [Send if {} is]", names.join(" and "))
                }
                Some(SendCondition::Never) | None => String::new(),
            };
            let _ = writeln!(out, "  {vis}struct {} ({}){send_tag} {{", s.name, s.def_id);
            for f in &s.fields {
                let fvis = if f.vis.is_pub() { "pub " } else { "" };
                let kw = if f.is_var { "var" } else { "let" };
                let _ = writeln!(out, "    {fvis}{kw} {}: {}", f.name, pkg.display_ty(&f.ty));
            }
            let _ = writeln!(out, "  }}");
        }

        for c in &hmod.classes {
            let vis = if c.vis.is_pub() { "pub " } else { "" };
            let _ = writeln!(out, "  {vis}class {} ({}) {{", c.name, c.def_id);
            for f in &c.fields {
                let fvis = if f.vis.is_pub() { "pub " } else { "" };
                let kw = if f.is_weak {
                    "weak var"
                } else if f.is_var {
                    "var"
                } else {
                    "let"
                };
                let _ = writeln!(out, "    {fvis}{kw} {}: {}", f.name, pkg.display_ty(&f.ty));
            }
            let _ = writeln!(out, "  }}");
        }

        for e in &hmod.enums {
            let vis = if e.vis.is_pub() { "pub " } else { "" };
            let _ = writeln!(out, "  {vis}enum {} ({}) {{", e.name, e.def_id);
            for case in &e.cases {
                if case.payload.is_empty() {
                    let _ = writeln!(out, "    case {} // tag {}", case.name, case.tag);
                } else {
                    let values = case.payload.iter().enumerate();
                    let tys: Vec<String> = values
                        .map(|(i, ty)| {
                            let default = case.default_at(i).map_or("", |_| " = ...");
                            format!("{}{default}", pkg.display_ty(ty))
                        })
                        .collect();
                    let _ = writeln!(
                        out,
                        "    case {}({}) // tag {}",
                        case.name,
                        tys.join(", "),
                        case.tag
                    );
                }
            }
            let _ = writeln!(out, "  }}");
        }

        for tr in &hmod.traits {
            let vis = if tr.vis.is_pub() { "pub " } else { "" };
            let _ = writeln!(out, "  {vis}trait {} ({}) {{", tr.name, tr.def_id);
            for a in &tr.assoc_types {
                let _ = writeln!(out, "    associatedtype {}", a.name);
            }
            for m in &tr.methods {
                format_hir_func(&mut out, pkg, m, "    ");
            }
            let _ = writeln!(out, "  }}");
        }

        for imp in &hmod.impls {
            let syn_tag = if imp.is_synthesized {
                " /* synthesized */"
            } else {
                ""
            };
            match imp.trait_def {
                Some(tdef) => {
                    let _ = writeln!(
                        out,
                        "  impl {} for {}{syn_tag} {{",
                        pkg.def_name(tdef),
                        pkg.display_ty(&imp.target_ty)
                    );
                }
                None => {
                    let _ = writeln!(out, "  impl {}{syn_tag} {{", pkg.display_ty(&imp.target_ty));
                }
            }
            for m in &imp.methods {
                format_hir_func(&mut out, pkg, m, "    ");
            }
            let _ = writeln!(out, "  }}");
        }

        for f in &hmod.functions {
            format_hir_func(&mut out, pkg, f, "  ");
        }

        let _ = writeln!(out, "}}");
    }

    out
}

fn format_hir_func(
    out: &mut String,
    pkg: &TypedPackage,
    f: &finch_sema::HirFunction,
    indent: &str,
) {
    let vis = if f.vis.is_pub() { "pub " } else { "" };
    let test_attr = if f.is_test { "@Test " } else { "" };
    let static_kw = if f.is_static { "static " } else { "" };
    let params: Vec<String> = f
        .params
        .iter()
        .map(|p| {
            let label = match &p.ext_label {
                None => format!("_ {}", p.int_name),
                Some(l) if l == &p.int_name => l.clone(),
                Some(l) => format!("{l} {}", p.int_name),
            };
            let requirement = if p.is_sending {
                " /* caller moves */"
            } else {
                ""
            };
            format!("{label}: {}{requirement}", pkg.display_ty(&p.ty))
        })
        .collect();
    let _ = writeln!(
        out,
        "{indent}{test_attr}{vis}{static_kw}func {}({}) -> {} // {}",
        f.name,
        params.join(", "),
        pkg.display_ty(&f.ret_ty),
        f.def_id
    );
    if let Some(body) = &f.body {
        let _ = writeln!(
            out,
            "{indent}  // locals: {}, stmts: {}",
            f.locals.len(),
            body.stmts.len()
        );
    }
}
