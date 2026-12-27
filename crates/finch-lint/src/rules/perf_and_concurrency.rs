//! Performance and concurrency lints on typed HIR:
//! - `L0007` (`repeated-compile-in-loop`): compiling or building a regex inside `for`/`while`.
//! - `L0008` (`sequential-work-in-loop`): blocking I/O, network, or compression calls inside a
//!   sequential `for`/`while` loop (outside `par let`, `withScope`/`spawn`, or `parMap`).
//! - `L0009` (`manual-middleware-stack`): manual 3-layer nested
//!   `http.RetryingTransport(inner: http.DefaultHeadersTransport(inner: http.NativeHttpTransport()...))`.

use std::collections::{BTreeMap, HashMap, HashSet};

use finch_sema::{
    CallTarget, DefId, ExitEffectSummary, FuncKind, HirExpr, HirExprKind, ModuleId, PackageId,
    ParamSummary, Ty, WellKnown,
};

use crate::rules::LintContext;
use crate::{CheckedModules, LintCode};

struct MiddlewareDefs {
    retrying: DefId,
    default_headers: DefId,
    native_transport: DefId,
    native_ctors: HashSet<DefId>,
}

pub(crate) struct PerfTables {
    regex_methods: BTreeMap<DefId, &'static str>,
    sequential_work: BTreeMap<DefId, (&'static str, &'static str)>,
    builtin_task_scopes: HashSet<DefId>,
    std_spawning_calls: HashSet<DefId>,
    middleware: Option<MiddlewareDefs>,
}

impl PerfTables {
    pub(crate) fn new(
        modules: &CheckedModules,
        exit_summaries: &HashMap<DefId, ExitEffectSummary>,
        callback_summaries: &HashMap<DefId, Vec<ParamSummary>>,
        config: &crate::LintConfig,
    ) -> Option<Self> {
        let check_l7 = config.is_enabled(LintCode::L0007);
        let check_l8 = config.is_enabled(LintCode::L0008);
        let check_l9 = config.is_enabled(LintCode::L0009);
        if !check_l7 && !check_l8 && !check_l9 {
            return None;
        }

        let regex_methods = if check_l7 {
            collect_regex_methods(modules)
        } else {
            BTreeMap::new()
        };
        let sequential_work = if check_l8 {
            collect_sequential_work_defs(modules, exit_summaries)
        } else {
            BTreeMap::new()
        };
        let (builtin_task_scopes, std_spawning_calls) = if check_l8 {
            (
                builtin_task_scopes(callback_summaries),
                collect_std_spawning_defs(modules, exit_summaries),
            )
        } else {
            (HashSet::new(), HashSet::new())
        };
        let middleware = if check_l9 {
            collect_http_middleware_defs(modules)
        } else {
            None
        };

        if regex_methods.is_empty() && sequential_work.is_empty() && middleware.is_none() {
            return None;
        }

        Some(Self {
            regex_methods,
            sequential_work,
            builtin_task_scopes,
            std_spawning_calls,
            middleware,
        })
    }

    pub(crate) fn is_concurrency_scope_call(&self, target: &CallTarget) -> bool {
        let Some(def_id) = target.callee_def() else {
            return false;
        };
        if WellKnown::from_def_id(def_id).is_some() {
            return self.builtin_task_scopes.contains(&def_id);
        }
        self.std_spawning_calls.contains(&def_id)
    }

    pub(crate) fn check_call(
        &self,
        expr: &HirExpr,
        target: &CallTarget,
        args: &[HirExpr],
        loop_depth: usize,
        concurrent_depth: usize,
        ctx: &mut LintContext<'_>,
    ) {
        if loop_depth > 0
            && let CallTarget::Direct { def_id, .. } = target
            && let Some(name) = self.regex_methods.get(def_id)
        {
            ctx.emit_warning(
                LintCode::L0007,
                expr.span,
                format!("`Regex.{name}` called inside a loop"),
                "the loop constructs a regular expression on each iteration",
                "when the pattern is unchanged, build it before the loop and reuse it",
            );
        }

        if loop_depth > 0
            && concurrent_depth == 0
            && let Some(def_id) = target.callee_def()
            && let Some((owner, op)) = self.sequential_work.get(&def_id)
        {
            ctx.emit_warning(
                LintCode::L0008,
                expr.span,
                format!("sequential `{owner}.{op}` call inside a loop"),
                "executes one I/O or CPU-bound operation per iteration sequentially",
                "consider parallelizing across green threads with `withScope` (`scope.spawn`) or `streams.parMap`",
            );
        }

        if let Some(mw) = &self.middleware
            && is_manual_middleware_stack(mw, target, args)
        {
            ctx.emit_warning(
                LintCode::L0009,
                expr.span,
                "manual 3-layer HTTP middleware stack wrapping `NativeHttpTransport`",
                "verbose nested transport construction",
                "use `http.resilientClient(userAgent: ...)` or fluent `.withUserAgent(...).withRetries()` instead",
            );
        }
    }
}

pub(crate) fn is_closure_arg_expr(expr: &HirExpr) -> bool {
    is_closure_arg(expr)
}

fn collect_regex_methods(modules: &CheckedModules) -> BTreeMap<DefId, &'static str> {
    let Some(regex) = modules
        .get(&ModuleId::STD_REGEX)
        .filter(|m| m.package_id == PackageId::STD)
    else {
        return BTreeMap::new();
    };
    let Some(ty) = regex.structs.iter().find(|s| s.name == "Regex") else {
        return BTreeMap::new();
    };
    regex
        .callables()
        .filter(|f| matches!(&f.owner_ty, Some(Ty::Struct { def, .. }) if *def == ty.def_id))
        .filter_map(|f| {
            let name = match f.name.as_str() {
                "compile" => "compile",
                "compileWith" => "compileWith",
                "build" => "build",
                "buildWith" => "buildWith",
                _ => return None,
            };
            Some((f.def_id, name))
        })
        .collect()
}

fn collect_sequential_work_defs(
    modules: &CheckedModules,
    exit_summaries: &HashMap<DefId, ExitEffectSummary>,
) -> BTreeMap<DefId, (&'static str, &'static str)> {
    let mut out = BTreeMap::new();
    let parks_or_unknown = |def_id: DefId| {
        exit_summaries
            .get(&def_id)
            .is_none_or(|summary| summary.can_park)
    };

    if let Some(http) = modules
        .get(&ModuleId::STD_HTTP)
        .filter(|m| m.package_id == PackageId::STD)
    {
        let client_def = http
            .structs
            .iter()
            .find(|s| s.name == "Client")
            .map(|s| s.def_id);
        for f in http.callables() {
            let Some(op) = (match f.name.as_str() {
                "get" => Some("get"),
                "send" => Some("send"),
                _ => None,
            }) else {
                continue;
            };
            if !parks_or_unknown(f.def_id) {
                continue;
            }
            if f.kind == FuncKind::Free {
                out.insert(f.def_id, ("http", op));
            } else if client_def.is_some()
                && f.owner_ty.as_ref().and_then(Ty::nominal_def) == client_def
            {
                out.insert(f.def_id, ("http.Client", op));
            }
        }
    }

    if let Some(compress) = modules
        .get(&ModuleId::STD_COMPRESS)
        .filter(|m| m.package_id == PackageId::STD)
    {
        for f in compress.callables() {
            if f.kind == FuncKind::Free
                && let Some(op) = (match f.name.as_str() {
                    "gzip" => Some("gzip"),
                    "gzipWithLevel" => Some("gzipWithLevel"),
                    "gzipString" => Some("gzipString"),
                    _ => None,
                })
            {
                out.insert(f.def_id, ("compress", op));
            }
        }
    }

    if let Some(fs_mod) = modules
        .get(&ModuleId::STD_FS)
        .filter(|m| m.package_id == PackageId::STD)
    {
        let root_def = fs_mod
            .structs
            .iter()
            .find(|s| s.name == "Root")
            .map(|s| s.def_id);
        let fs_trait_def = fs_mod
            .traits
            .iter()
            .find(|t| t.name == "FileSystem")
            .map(|t| t.def_id);
        for f in fs_mod.callables() {
            if f.name != "atomicWriteBytes" {
                continue;
            }
            match f.kind {
                FuncKind::Free if parks_or_unknown(f.def_id) => {
                    out.insert(f.def_id, ("fs", "atomicWriteBytes"));
                }
                FuncKind::InherentMethod
                    if root_def.is_some()
                        && f.owner_ty.as_ref().and_then(Ty::nominal_def) == root_def
                        && parks_or_unknown(f.def_id) =>
                {
                    out.insert(f.def_id, ("fs.Root", "atomicWriteBytes"));
                }
                FuncKind::TraitRequirement | FuncKind::TraitDefault => {
                    out.insert(f.def_id, ("fs.FileSystem", "atomicWriteBytes"));
                }
                FuncKind::TraitImplMethod
                    if fs_trait_def.is_some()
                        && fs_mod.impls.iter().any(|imp| {
                            imp.trait_def == fs_trait_def
                                && imp.methods.iter().any(|m| m.def_id == f.def_id)
                        })
                        && parks_or_unknown(f.def_id) =>
                {
                    out.insert(f.def_id, ("fs.FileSystem", "atomicWriteBytes"));
                }
                _ => {}
            }
        }
    }

    out
}

/// `withScope` and the compiler's declarations that run a callback on another
/// task, as sema records for each parameter.
fn builtin_task_scopes(callback_summaries: &HashMap<DefId, Vec<ParamSummary>>) -> HashSet<DefId> {
    let runs_apart = |(def, params): (&DefId, &Vec<ParamSummary>)| {
        let builtin = WellKnown::from_def_id(*def)?;
        // `Service.call` stays out, as before: the owner task runs its closure
        // in turn while the caller waits.
        (builtin != WellKnown::ServiceCallMethod && params.iter().any(|p| p.crosses_task))
            .then_some(*def)
    };
    let mut scopes: HashSet<_> = callback_summaries.iter().filter_map(runs_apart).collect();
    scopes.insert(WellKnown::WithScope.def_id());
    scopes
}

fn collect_std_spawning_defs(
    modules: &CheckedModules,
    exit_summaries: &HashMap<DefId, ExitEffectSummary>,
) -> HashSet<DefId> {
    let mut out = HashSet::new();
    for module in modules.values().filter(|m| m.package_id == PackageId::STD) {
        for f in module.callables() {
            if exit_summaries
                .get(&f.def_id)
                .is_some_and(|summary| summary.can_spawn)
            {
                out.insert(f.def_id);
            }
        }
    }
    out
}

fn collect_http_middleware_defs(modules: &CheckedModules) -> Option<MiddlewareDefs> {
    let http = modules
        .get(&ModuleId::STD_HTTP)
        .filter(|m| m.package_id == PackageId::STD)?;
    let retrying = http
        .structs
        .iter()
        .find(|s| s.name == "RetryingTransport")?
        .def_id;
    let default_headers = http
        .structs
        .iter()
        .find(|s| s.name == "DefaultHeadersTransport")?
        .def_id;
    let native_transport = http
        .structs
        .iter()
        .find(|s| s.name == "NativeHttpTransport")?
        .def_id;
    let native_ctors = http
        .callables()
        .filter(|f| {
            matches!(
                f.kind,
                FuncKind::Init
                    | FuncKind::SynthesizedInit
                    | FuncKind::StaticMethod
                    | FuncKind::TraitImplMethod
            ) && f.ret_ty.nominal_def() == Some(native_transport)
        })
        .map(|f| f.def_id)
        .collect();
    Some(MiddlewareDefs {
        retrying,
        default_headers,
        native_transport,
        native_ctors,
    })
}

fn is_closure_arg(mut expr: &HirExpr) -> bool {
    while let HirExprKind::ConvertFunction(inner) = &expr.kind {
        expr = inner;
    }
    matches!(expr.kind, HirExprKind::Closure { .. })
}

fn is_manual_middleware_stack(mw: &MiddlewareDefs, target: &CallTarget, args: &[HirExpr]) -> bool {
    let CallTarget::StructInit { struct_def, .. } = target else {
        return false;
    };
    if *struct_def != mw.retrying {
        return false;
    }
    let Some(HirExprKind::Call {
        target: CallTarget::StructInit {
            struct_def: mid_def,
            ..
        },
        args: mid_args,
        ..
    }) = args.first().map(|e| &e.kind)
    else {
        return false;
    };
    if *mid_def != mw.default_headers {
        return false;
    }
    let Some(base_expr) = mid_args.first() else {
        return false;
    };
    let HirExprKind::Call {
        target: base_target,
        ..
    } = &base_expr.kind
    else {
        return false;
    };
    match base_target {
        CallTarget::StructInit { struct_def, .. } => *struct_def == mw.native_transport,
        CallTarget::Direct { def_id, .. } => mw.native_ctors.contains(def_id),
        CallTarget::TraitConformance {
            method_def,
            static_receiver,
            ..
        } => {
            mw.native_ctors.contains(method_def)
                || static_receiver
                    .as_deref()
                    .and_then(Ty::nominal_def)
                    .is_some_and(|d| d == mw.native_transport)
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use finch_sema::{PackageInput, SemaConfig, SemaOutput, WellKnown, check_package};

    use super::{PerfTables, builtin_task_scopes};
    use crate::LintConfig;

    fn checked(source: &str) -> SemaOutput {
        let input = PackageInput::single_file("main.finch", source);
        let sema = check_package(&input, SemaConfig::default());
        assert!(sema.is_ok());
        sema
    }

    /// The list that the rule kept by hand before it read the summaries.
    #[test]
    fn builtin_task_scopes_are_the_declarations_that_run_a_callback_apart() {
        let sema = checked("import tasks\nimport streams\nimport sync\nfunc main() {}");
        let mut expected = [
            WellKnown::WithScope,
            WellKnown::ScopeSpawnMethod,
            WellKnown::ScopeServeMethod,
            WellKnown::TasksParRace,
            WellKnown::StreamsWorklist,
            WellKnown::StreamsWorklistDedup,
            WellKnown::ArrayParMapMethod,
            WellKnown::ArrayParMapOrderedMethod,
            WellKnown::ArrayParEachMethod,
            WellKnown::ArrayParReduceMethod,
            WellKnown::StreamParMapMethod,
            WellKnown::StreamParMapOrderedMethod,
            WellKnown::StreamTryParMapMethod,
            WellKnown::StreamTryParMapOrderedMethod,
            WellKnown::StreamParEachMethod,
            WellKnown::StreamParReduceMethod,
        ]
        .map(|builtin| format!("{builtin:?}"));
        expected.sort();
        let scopes = builtin_task_scopes(&sema.package.callback_summaries);
        let mut found: Vec<_> = scopes
            .into_iter()
            .filter_map(WellKnown::from_def_id)
            .map(|builtin| format!("{builtin:?}"))
            .collect();
        found.sort();
        assert_eq!(found, expected);
    }

    /// The tables find their entries in the standard library by name. A
    /// rename there must fail here, not turn `L0007` to `L0009` off.
    #[test]
    fn every_table_entry_is_in_the_standard_library() {
        let sema = checked("import regex\nimport http\nimport compress\nimport fs\nfunc main() {}");
        let package = &sema.package;
        let tables = PerfTables::new(
            &package.modules,
            &package.exit_summaries,
            &package.callback_summaries,
            &LintConfig::new().with_extended(true),
        )
        .expect("the tables of an enabled rule");

        let regex: BTreeSet<_> = tables.regex_methods.values().copied().collect();
        assert_eq!(
            regex,
            BTreeSet::from(["build", "buildWith", "compile", "compileWith"])
        );

        // The free `fs.atomicWriteBytes` is absent although the table names
        // it: its summary says that it never parks, and the table asks for that.
        let work: BTreeSet<_> = tables.sequential_work.values().copied().collect();
        let expected = [
            ("compress", "gzip"),
            ("compress", "gzipString"),
            ("compress", "gzipWithLevel"),
            ("fs.FileSystem", "atomicWriteBytes"),
            ("fs.Root", "atomicWriteBytes"),
            ("http", "get"),
            ("http", "send"),
            ("http.Client", "get"),
            ("http.Client", "send"),
        ];
        assert_eq!(work, BTreeSet::from(expected));

        // All three transport structs, or no table.
        assert!(tables.middleware.is_some());
    }
}
