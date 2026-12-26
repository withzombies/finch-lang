//! The entry of a test program. It runs the selected cases one after the other.

use finch_abi::symbols;
use finch_abi::test_case::Verdict;
use finch_diagnostics::Span;

use super::{LowerCtx, serial_test_selector};
use crate::builder::MirBuilder;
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
    /// Generate `finch_main` for all `@Test` functions of the package.
    ///
    /// A direct invocation prints its own banners and summary. A worker runs
    /// one case. The serial runner consumes private progress records and can
    /// resume a fresh process at the first untouched case.
    pub(super) fn lower_test_harness(&mut self) {
        let span = Span::DUMMY;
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
            vec![Operand::const_i64((count * 2) as i64)],
            MirType::i64(),
            span,
        );
        let [done, failed, finished] = [b.new_block(), b.new_block(), b.new_block()];
        let worked = b.new_block();
        let starts: Vec<_> = tests.iter().map(|_| b.new_block()).collect();
        let selectors = starts.iter().enumerate().flat_map(|(i, &start)| {
            [
                (i as i128 + 1, start),
                (serial_test_selector(count, i) as i128, start),
            ]
        });
        b.switch_int(
            Operand::copy_local(selected),
            selectors.collect(),
            starts.first().copied().unwrap_or(finished),
            span,
        );

        for (index, (def_id, name, span)) in tests.into_iter().enumerate() {
            b.switch_to_block(starts[index]);
            let test = self.request_function(def_id, None, Vec::new());
            let [counted, ended] = [b.new_block(), b.new_block()];
            let exits = Exits {
                passed: counted,
                skipped: ended,
                failed,
            };
            run_case(&mut b, index, &name, test, exits, done, span);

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
        let serial = Rvalue::binary(
            BinaryOp::Gt,
            Operand::copy_local(selected),
            Operand::const_i64(count as i64),
        );
        let serial = b.compute(MirType::Bool, serial, span);
        let direct = b.new_block();
        b.branch(Operand::move_local(serial), done, direct, span);
        b.switch_to_block(direct);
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
    name: &str,
    test: FuncId,
    exits: Exits,
    lost: BlockId,
    span: Span,
) {
    // No case can run after losing the progress log. The parent sees a
    // successful exit without a final record and stops the suite.
    let begin = b.new_block();
    let written = record_progress(b, Operand::const_i64(index as i64), span);
    b.branch(Operand::move_local(written), begin, lost, span);
    b.switch_to_block(begin);
    print_line(b, format!("test {name} ..."), span);
    b.call_next(
        MirCallee::runtime(symbols::RT_TEST_CASE_BEGIN),
        vec![Operand::const_i64(index as i64)],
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
