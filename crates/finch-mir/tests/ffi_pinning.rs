//! Foreign borrow pins must cover the call without spanning argument evaluation.

use finch_abi::symbols;
use finch_mir::{BlockId, LowerOptions, MirCallee, TerminatorKind, lower_typed_package};
use finch_sema::{
    ExternalFuncSummary, ExternalModuleSummary, ExternalParamSummary, PackageInput, SemaConfig, Ty,
    check_package,
};

#[test]
fn later_argument_can_propagate_or_cancel_before_buffers_are_pinned() {
    let mut input = PackageInput::single_file(
        "main.finch",
        r#"
import stats

func checked(_ n: Int) -> Result<Int, Int> {
    if n < 0 { return .err(n) }
    return .ok(n)
}

func measure(_ n: Int) -> Result<Int, Int> {
    let bytes: [UInt8] = [1, 2]
    return .ok(stats.measure("sample", bytes, checked(n)?))
}

func main() {
    _ = measure(-1)
    _ = measure(2)
}
"#,
    );
    let param = |name: &str, ty| ExternalParamSummary {
        external_label: None,
        internal_name: name.into(),
        ty,
        is_sending: false,
        has_default: false,
    };
    input.external_modules.push(ExternalModuleSummary {
        package_name: "stats".into(),
        module_name: "stats".into(),
        is_rust_binding: true,
        rust_abi: Default::default(),
        functions: vec![ExternalFuncSummary {
            name: "measure".into(),
            owner_type: None,
            is_static: false,
            params: vec![
                param("label", Ty::String),
                param("bytes", Ty::array(Ty::u8())),
                param("count", Ty::int()),
            ],
            ret_ty: Ty::int(),
            ret_sending: false,
            c_symbol: Some("stats_measure".into()),
            is_blocking: false,
            is_audited_exit_safe: false,
            callback_summaries: vec![],
            ownership_summary: None,
            exit_summary: None,
        }],
        ..Default::default()
    });

    let checked = check_package(&input, SemaConfig::default());
    assert!(checked.is_ok(), "{:?}", checked.diagnostics.diagnostics());
    let module = lower_typed_package(&checked.package, &LowerOptions::default())
        .expect("verified FFI call")
        .into_module();
    let caller = module
        .functions
        .iter()
        .find(|f| {
            f.blocks.iter().any(|block| {
                matches!(
                    block.terminator.as_ref().map(|t| &t.kind),
                    Some(TerminatorKind::Call {
                        callee: MirCallee::Foreign(_),
                        ..
                    })
                )
            })
        })
        .expect("caller of stats.measure");

    // Walk each path in this acyclic function. The final argument can cancel
    // at the call to checked, or return an error at the following switch.
    let mut paths = vec![(BlockId::ENTRY, Vec::new())];
    let mut calls = 0;
    while let Some((bb, mut pins)) = paths.pop() {
        let term = &caller.blocks[bb.index()]
            .terminator
            .as_ref()
            .expect("terminator")
            .kind;
        match term {
            TerminatorKind::Call {
                callee: MirCallee::Runtime(name),
                args,
                ..
            } if name == symbols::RT_BUFFER_BORROW_PIN => pins.push(&args[0]),
            TerminatorKind::Call {
                callee: MirCallee::Runtime(name),
                args,
                ..
            } if name == symbols::RT_BUFFER_BORROW_UNPIN => assert_eq!(pins.pop(), Some(&args[0])),
            TerminatorKind::Call {
                callee: MirCallee::Foreign(_),
                args,
                ..
            } => {
                assert_eq!(pins, [&args[0], &args[1]]);
                calls += 1;
            }
            _ => assert!(pins.is_empty(), "pin crosses {term:?}"),
        }
        for next in term.successors() {
            paths.push((next, pins.clone()));
        }
    }
    assert_eq!(calls, 1);
}
