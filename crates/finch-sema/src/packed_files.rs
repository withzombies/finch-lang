//! The body of `root()` in a [`crate::PackedModule`].
//!
//! It opens the files with two functions that `fs` keeps private. The compiler finds
//! both by their declarations and writes the typed call itself, so name lookup has no
//! exception that a program could use.

use finch_abi::builtins::BuiltinId;

use crate::collect::{FuncSig, SemaContext};
use crate::hir::{CallTarget, HirBlock, HirExpr, HirExprKind};
use crate::ids::{DefId, ModuleId};
use crate::ty::Ty;

/// The function of `fs` that makes a `Root` from the index of its files.
const OPEN: &str = "packedRoot";

/// What `root` runs: `packedRoot(rt_fs_packed_table(symbol))`. `None` if `fs` lacks one
/// of the two.
pub(crate) fn root_body(ctx: &SemaContext, root: &FuncSig, symbol: &str) -> Option<HirBlock> {
    let string = HirExpr {
        kind: HirExprKind::StringLit(symbol.to_owned()),
        ty: Ty::String,
        span: root.span,
    };
    let (table, open) = functions(ctx)?;
    let call = |def_id, arg, ty| {
        let target = CallTarget::Direct {
            def_id,
            static_receiver: None,
            type_args: Vec::new(),
        };
        HirExpr::call(target, vec![arg], ty, root.span)
    };
    let index = call(table, string, Ty::int());
    Some(HirBlock {
        stmts: Vec::new(),
        tail_expr: Some(Box::new(call(open, index, root.ret_ty.clone()))),
        ty: root.ret_ty.clone(),
        span: root.span,
    })
}

/// `rt_fs_packed_table` and [`OPEN`].
fn functions(ctx: &SemaContext) -> Option<(DefId, DefId)> {
    let mut builtins = ctx.runtime_builtins.iter();
    let (&table, _) = builtins.find(|&(_, &id)| id == BuiltinId::rt_fs_packed_table)?;
    match ctx
        .modules
        .get(&ModuleId::STD_FS)?
        .funcs_by_base
        .get(OPEN)?[..]
    {
        [open] => Some((table, open)),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[cfg_attr(miri, ignore = "loading a package looks its paths up on disk")]
    fn fs_has_both_functions_and_neither_is_public() {
        let ctx = crate::toolchain_names::assert_public(ModuleId::STD_FS, &[]);
        let (table, open) = functions(&ctx).unwrap();
        for id in [table, open] {
            let sig = &ctx.funcs[&id];
            assert!(sig.module_id == ModuleId::STD_FS && !sig.vis.is_pub());
        }
        let open = &ctx.funcs[&open];
        assert!(open.params.len() == 1 && open.params[0].ty == Ty::int());
    }
}
