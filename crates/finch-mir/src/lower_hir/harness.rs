//! The entry of a test program. It runs the selected cases one after the other.

use finch_abi::symbols;
use finch_abi::test_case::Verdict;
use finch_diagnostics::Span;
use finch_sema::hir::{FuncKind, HirTestCase};
use finch_sema::ty::Ty;

use super::LowerCtx;
use crate::builder::MirBuilder;
use crate::ir::module::DeclaredFunctions;
use crate::ir::{BinaryOp, BlockId, FuncId, LocalId, MirCallee, MirType, Operand, Rvalue};

/// The blocks that a case can continue in.
#[derive(Clone, Copy)]
struct Exits {
    /// The case passed.
    passed: BlockId,
    /// It said why it could not run.
    skipped: BlockId,
    /// It failed. The process ends, so that a later case starts in a new one.
    failed: BlockId,
}

impl LowerCtx<'_> {
    fn declared_functions(&self) -> DeclaredFunctions {
        let written = self
            .functions
            .values()
            .filter(|f| f.body.is_some() && f.kind != FuncKind::SynthesizedTraitMethod);
        let named = written.map(|f| {
            let owner = f.owner_ty.as_ref().and_then(Ty::nominal_def);
            // The compiler writes a function that calls a test with a row or one
            // that returns a `Result`. Only there the body is the whole.
            let is_generated = f.body.as_ref().is_some_and(|body| body.span == f.span);
            let name = match owner {
                _ if is_generated => String::new(),
                Some(owner) => format!("{}.{}", self.package.def_name(owner), f.name),
                None => f.name.clone(),
            };
            (f.span, name)
        });
        DeclaredFunctions::new(named.collect())
    }

    /// Generate `finch_main` for all `@Test` functions of the package.
    ///
    /// Its runner selects one case, by its number from one on. A program that
    /// somebody starts directly runs all of them and says so itself.
    pub(super) fn lower_test_harness(&mut self) {
        let span = Span::DUMMY;
        self.module.declared = self.declared_functions();
        let tests = self.package.test_cases();
        let count = tests.len();
        let harness = self.reserve_func("finch_main", Vec::new(), MirType::i64(), span);
        self.module.entry_fn = Some(harness);
        let mut b =
            MirBuilder::new_function(harness, "finch_main", Vec::new(), MirType::i64(), span);
        b.func_mut().is_cancellable = true;

        let passed = b.new_local(MirType::i64(), true, Some("passed".into()), span);
        b.set(passed, Operand::const_i64(0), span);
        let selected = b.runtime_value(
            symbols::RT_TEST_CASE_INDEX,
            vec![Operand::const_i64(count as i64)],
            MirType::i64(),
            span,
        );
        let [done, failed, finished] = [b.new_block(), b.new_block(), b.new_block()];
        let worked = b.new_block();
        let starts: Vec<_> = tests.iter().map(|_| b.new_block()).collect();
        let selectors = starts.iter().enumerate();
        let selectors = selectors.map(|(i, &start)| (i as i128 + 1, start));
        b.switch_int(
            Operand::copy_local(selected),
            selectors.collect(),
            starts.first().copied().unwrap_or(finished),
            span,
        );

        for (index, case) in tests.into_iter().enumerate() {
            b.switch_to_block(starts[index]);
            let span = case.span;
            let test = self.request_function(case.def_id, None, Vec::new());
            let [counted, ended] = [b.new_block(), b.new_block()];
            let exits = Exits {
                passed: counted,
                skipped: ended,
                failed,
            };
            run_case(&mut b, index, &case, test, selected, exits, done);

            b.switch_to_block(counted);
            let sum = Rvalue::binary(
                BinaryOp::Add,
                Operand::copy_local(passed),
                Operand::const_i64(1),
            );
            let sum = b.compute(MirType::i64(), sum, span);
            b.set(passed, Operand::move_local(sum), span);
            b.goto(ended, span);
            b.switch_to_block(ended);
            // Only a worker that has this exact case is done now.
            b.switch_int(
                Operand::copy_local(selected),
                vec![(index as i128 + 1, worked)],
                starts.get(index + 1).copied().unwrap_or(finished),
                span,
            );
        }

        // The number of a worker's case is also one past that case.
        b.switch_to_block(worked);
        record_progress(&mut b, Operand::copy_local(selected), span);
        b.goto(done, span);

        b.switch_to_block(finished);
        let summary = b.new_block();
        let written = record_progress(&mut b, Operand::const_i64(count as i64), span);
        b.branch(Operand::move_local(written), summary, done, span);
        b.switch_to_block(summary);
        print_line(&mut b, "tests passed:".into(), span);
        b.call_next(
            MirCallee::runtime(symbols::RT_PRINT_I64),
            vec![Operand::copy_local(passed)],
            None,
            span,
        );
        b.goto(done, span);

        for (block, status) in [(done, 0), (failed, 1)] {
            b.switch_to_block(block);
            b.return_value(Operand::const_i64(status), span);
        }
        self.module.functions[harness.index()] = b.finish();
    }
}

/// Run one case in a boundary of its own. A cancelled case reaches the same
/// end as one that returns, and the runtime knows whether it failed.
fn run_case(
    b: &mut MirBuilder,
    index: usize,
    case: &HirTestCase,
    test: FuncId,
    selected: LocalId,
    exits: Exits,
    lost: BlockId,
) {
    let span = case.span;
    let tries = case.options.tries.unwrap_or(0);
    // No case can run after losing the progress log. The parent sees a
    // successful exit without a final record and stops the suite.
    let begin = b.new_block();
    let written = record_progress(b, Operand::const_i64(index as i64), span);
    b.branch(Operand::move_local(written), begin, lost, span);
    b.switch_to_block(begin);
    let [announced, ready] = [b.new_block(), b.new_block()];
    b.switch_int(
        Operand::copy_local(selected),
        vec![(0, announced)],
        ready,
        span,
    );
    b.switch_to_block(announced);
    print_line(b, format!("test {} ...", case.name), span);
    b.goto(ready, span);
    b.switch_to_block(ready);
    b.call_next(
        MirCallee::runtime(symbols::RT_TEST_CASE_BEGIN),
        [case.options.limit_ms, tries]
            .map(|number| Operand::const_i64(number as i64))
            .into(),
        None,
        span,
    );

    let [returned, cancelled, end] = [b.new_block(), b.new_block(), b.new_block()];
    b.call(
        MirCallee::Direct(test),
        Vec::new(),
        None,
        returned,
        None,
        Some(cancelled),
        false,
        span,
    );
    let completed = b.new_local(MirType::Bool, true, Some("completed".into()), span);
    for (block, value) in [(returned, true), (cancelled, false)] {
        b.switch_to_block(block);
        b.set(completed, Operand::const_bool(value), span);
        b.goto(end, span);
    }

    b.switch_to_block(end);
    let verdict = b.runtime_value(
        symbols::RT_TEST_CASE_END,
        vec![Operand::copy_local(completed)],
        MirType::i64(),
        span,
    );
    let interrupted = b.propagate_cancel_block(span);
    b.switch_int(
        Operand::move_local(verdict),
        vec![
            (Verdict::Passed as i128, exits.passed),
            (Verdict::Skipped as i128, exits.skipped),
            (Verdict::Interrupted as i128, interrupted),
            // The next try of a test that draws values.
            (Verdict::Again as i128, ready),
        ],
        exits.failed,
        span,
    );
}

fn record_progress(b: &mut MirBuilder, index: Operand, span: Span) -> LocalId {
    b.runtime_value(
        symbols::RT_TEST_CASE_PROGRESS,
        vec![index],
        MirType::Bool,
        span,
    )
}

fn print_line(b: &mut MirBuilder, line: String, span: Span) {
    let line = b.save(Operand::const_str(line), MirType::String, span);
    let print = MirCallee::runtime(symbols::RT_PRINT_STR);
    b.call_next(print, vec![Operand::move_local(line)], None, span);
}
