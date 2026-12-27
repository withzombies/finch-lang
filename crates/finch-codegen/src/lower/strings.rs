//! The string literals of a module as static buffers, numbered in the
//! order of their first use.

use std::collections::HashSet;

use cranelift_module::{Linkage, Module};
use finch_abi::symbols;
use finch_mir::{MirConst, MirModule, Operand, StatementKind};

use super::ModuleCodegen;
use crate::error::CodegenError;
use crate::lower::emit::static_buffer;

impl ModuleCodegen<'_> {
    pub(super) fn declare_string_literals(&mut self) -> Result<(), CodegenError> {
        let literals = string_literals(self.mir);
        if literals.is_empty() {
            return Ok(());
        }
        let module = &mut self.object_module;
        let kind = symbols::STRING_DESCRIPTOR;
        let kind = module.declare_data(kind, Linkage::Import, false, false)?;
        for (idx, text) in literals.into_iter().enumerate() {
            let symbol = format!("__finch_str_{idx}");
            // Like every string, it ends with a zero byte behind its length.
            let bytes = [text.as_bytes(), &[0]].concat();
            let data_id = static_buffer(module, &symbol, kind, [text.len(), 1], &bytes)?;
            self.string_literals.insert(text.to_owned(), data_id);
        }
        Ok(())
    }
}

/// Assign data symbol numbers in first-use order. The set is only a
/// membership index and both collections borrow the original MIR bytes.
fn string_literals<'a>(mir: &'a MirModule) -> Vec<&'a str> {
    let mut seen = HashSet::new();
    let mut literals = Vec::new();
    let mut collect_op = |op: &'a Operand| {
        if let Operand::Const(MirConst::String(s)) = op
            && !s.is_empty()
            && seen.insert(s.as_str())
        {
            literals.push(s.as_str());
        }
    };

    for func in &mir.functions {
        for block in &func.blocks {
            for stmt in &block.statements {
                match &stmt.kind {
                    StatementKind::Assign { value, .. } => {
                        value.for_each_operand(&mut collect_op);
                    }
                    StatementKind::WeakStore { value, .. } => collect_op(value),
                    _ => {}
                }
            }
            if let Some(term) = &block.terminator {
                term.kind.for_each_operand(&mut collect_op);
            }
        }
    }

    literals
}

#[cfg(test)]
mod tests {
    use super::*;
    use finch_mir::{MirBuilder, MirCallee, MirType, Rvalue, Span};

    #[test]
    fn string_literals_keep_first_use_order_across_instructions_and_functions() {
        let mut mir = MirModule::new("literals");
        for (name, first, second) in [("one", "z", "α"), ("two", "α", "a")] {
            let mut b = MirBuilder::new_function(
                mir.next_func_id(),
                name,
                vec![],
                MirType::Void,
                Span::DUMMY,
            );
            for text in [first, "", first] {
                let temp = b.new_temp(MirType::String, None, Span::DUMMY);
                b.assign(temp, Rvalue::Use(Operand::const_str(text)), Span::DUMMY);
            }
            let done = b.new_block();
            b.call(
                MirCallee::runtime(symbols::RT_PRINT_STR),
                vec![Operand::const_str(second)],
                None,
                done,
                None,
                None,
                false,
                Span::DUMMY,
            );
            b.switch_to_block(done);
            b.ret(Span::DUMMY);
            mir.add_function(b.finish());
        }
        assert_eq!(string_literals(&mir), ["z", "α", "a"]);
    }
}
