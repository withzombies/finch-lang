//! The entry of a test program. It runs the selected cases one after the other.

use finch_abi::symbols;
use finch_abi::test_case::Verdict;
use finch_diagnostics::Span;
use finch_sema::hir::{FuncKind, HirTestCase};
use finch_sema::ty::Ty;

use super::LowerCtx;
use crate::builder::MirBuilder;
use crate::ir::module::DeclaredFunctions;
use crate::ir::{BinaryOp, FuncId, LocalId, MirCallee, MirType, Operand, Place, Rvalue};

/// What the function of a case tells the entry. It leaves on the path of any
/// other cancellation if something outside of the case cancelled the program.
#[derive(Clone, Copy)]
enum Ended {
    Passed,
    /// It said why it could not run.
    Skipped,
    /// The process ends, so that a later case starts in a new one.
    Failed,
    /// It did not run, because the runner cannot follow the program any more.
    Lost,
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
            // that returns a `Result`. Only there the body is the whole. It also
            // writes one for each property that a trait asks for and the type
            // has already. Those of one type share a place, and have no text.
            let is_generated = f
                .body
                .as_ref()
                .is_some_and(|body| body.span == f.span || body.span.start == body.span.end);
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
    ///
    /// Each case has a function of its own. The passes and the verifier keep a
    /// state for each local in each block of a function, so one function for
    /// all cases would cost the square of their number. The entry has the same
    /// few locals for any number of cases.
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

        let selected = b.runtime_value(
            symbols::RT_TEST_CASE_INDEX,
            vec![Operand::const_i64(count as i64)],
            MirType::i64(),
            span,
        );
        let [passed, current, ended] = ["passed", "current", "ended"]
            .map(|name| b.new_local(MirType::i64(), true, Some(name.into()), span));
        b.set(passed, Operand::const_i64(0), span);
        b.set(current, Operand::copy_local(selected), span);
        let [next, choose, judge, counted, finished] = [(); 5].map(|()| b.new_block());
        let [returned, worked, done, failed] = [(); 4].map(|()| b.new_block());
        let all = vec![(0, next)];
        b.switch_int(Operand::copy_local(selected), all, choose, span);

        b.switch_to_block(choose);
        let starts: Vec<_> = tests.iter().map(|_| b.new_block()).collect();
        let numbers = starts.iter().enumerate();
        let numbers = numbers.map(|(index, &start)| (index as i128 + 1, start));
        b.switch_int(
            Operand::copy_local(current),
            numbers.collect(),
            finished,
            span,
        );
        let cancelled = b.propagate_cancel_block(span);
        for (index, (case, start)) in tests.iter().zip(starts).enumerate() {
            let run = self.lower_case(index, case);
            b.switch_to_block(start);
            b.call(
                MirCallee::Direct(run),
                vec![Operand::copy_local(selected)],
                Some(Place::local(ended)),
                judge,
                None,
                Some(cancelled),
                false,
                case.span,
            );
        }

        b.switch_to_block(judge);
        let ways = [
            (Ended::Passed, counted),
            (Ended::Skipped, returned),
            (Ended::Lost, done),
        ];
        let ways = ways.map(|(ended, block)| (ended as i128, block)).into();
        b.switch_int(Operand::copy_local(ended), ways, failed, span);
        b.switch_to_block(counted);
        increment(&mut b, passed, span);
        b.goto(returned, span);
        // A worker that has this exact case is done now.
        b.switch_to_block(returned);
        let all = vec![(0, next)];
        b.switch_int(Operand::copy_local(selected), all, worked, span);
        b.switch_to_block(next);
        increment(&mut b, current, span);
        b.goto(choose, span);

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

    /// The function that runs one case. It gets the number of the selected
    /// case, or zero, and returns how the case [`Ended`].
    fn lower_case(&mut self, index: usize, case: &HirTestCase) -> FuncId {
        let test = self.request_function(case.def_id, None, Vec::new());
        // No source file has this function, so a report never shows it.
        let span = Span::DUMMY;
        let symbol = format!("finch_main$case{index}");
        let params = vec![(Some("selected".into()), MirType::i64(), span)];
        let run = self.reserve_func(symbol, params, MirType::i64(), span);
        let mut b = self.take_builder(run);
        b.func_mut().is_cancellable = true;
        let selected = b.func().params[0];
        run_case(&mut b, index, case, test, selected);
        self.module.functions[run.index()] = b.finish();
        run
    }
}

/// Run one case in a boundary of its own. A cancelled case reaches the same
/// end as one that returns, and the runtime knows whether it failed.
fn run_case(b: &mut MirBuilder, index: usize, case: &HirTestCase, test: FuncId, selected: LocalId) {
    let span = case.span;
    let tries = case.options.tries.unwrap_or(0);
    let start = b.current_block();
    let ways = [Ended::Passed, Ended::Skipped, Ended::Failed, Ended::Lost];
    let [passed, skipped, failed, lost] = ways.map(|ended| {
        let block = b.new_block();
        b.switch_to_block(block);
        b.return_value(Operand::const_i64(ended as i64), span);
        block
    });
    b.switch_to_block(start);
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
    if let Some(memory) = case.options.memory {
        b.call_next(
            MirCallee::runtime(symbols::RT_TEST_MEMORY_LIMIT),
            vec![
                Operand::const_i64(i64::try_from(memory).unwrap_or(i64::MAX)),
                Operand::const_bool(tries > 0),
            ],
            None,
            span,
        );
    }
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
            (Verdict::Passed as i128, passed),
            (Verdict::Skipped as i128, skipped),
            (Verdict::Interrupted as i128, interrupted),
            // The next try of a test that draws values.
            (Verdict::Again as i128, ready),
        ],
        failed,
        span,
    );
}

fn increment(b: &mut MirBuilder, local: LocalId, span: Span) {
    let next = Rvalue::binary(
        BinaryOp::Add,
        Operand::copy_local(local),
        Operand::const_i64(1),
    );
    let next = b.compute(MirType::i64(), next, span);
    b.set(local, Operand::move_local(next), span);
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
