//! Explicit call stack, including calls made by final release. The parent
//! stays at its call instruction until the child chooses a continuation.
use finch_mir::{
    FuncId, LocalId, MirCallee, MirModule, MirType, TerminatorKind, TrapReason, format_type,
};
use std::collections::VecDeque;

use crate::frame::{Frame, Position};
use crate::heap::{Data, Heap, Lookup, LookupStep, MAX_VALUES, Probe};
use crate::runtime::Runtime;
use crate::value::{Id, Value};
use crate::{
    Eval, Execution, Failure, FailureKind, Fault, Options, Stats, invalid, limit, trap, unsupported,
};

pub(crate) struct Machine<'m> {
    heap: Heap<'m>,
    runtime: Runtime<'m>,
    callers: Vec<(Frame<'m>, Continuation)>,
    slots: usize,
    stats: Stats,
    trace: VecDeque<(u64, Position<'m>)>,
    options: &'m Options,
}

enum Continuation {
    Call,
    Drop(Id),
    Lookup(Box<Probe>),
}

enum Outcome {
    Returned(Value),
    Error(Value),
    Cancelled,
}

impl<'m> Machine<'m> {
    pub fn new(module: &'m MirModule, options: &'m Options) -> Self {
        Self {
            heap: Heap::new(module),
            runtime: Runtime::new(options),
            callers: Vec::new(),
            slots: 0,
            stats: Stats::default(),
            trace: VecDeque::new(),
            options,
        }
    }

    pub fn execute(mut self) -> Execution {
        let entry = self
            .heap
            .module
            .entry_fn
            .ok_or_else(|| invalid("no entry point, define func main()"))
            .and_then(|id| self.make_frame(id, vec![]));
        let status = match entry {
            Ok(mut frame) => self.drive(&mut frame).map_err(|Fault(kind, message)| {
                let stack = std::iter::once(&frame)
                    .chain(self.callers.iter().rev().map(|(frame, _)| frame))
                    .take(32)
                    .map(|f| f.position().site(self.heap.module))
                    .collect();
                Failure {
                    kind,
                    message,
                    stack,
                }
            }),
            Err(Fault(kind, message)) => Err(Failure {
                kind,
                message,
                stack: vec![],
            }),
        };
        self.stats.allocations = self.heap.allocations;
        self.stats.peak_live = self.heap.peak;
        self.stats.retains = self.heap.retains;
        self.stats.cursor_allocations = self.heap.cursors;
        Execution {
            status,
            stdout: self.runtime.stdout,
            stderr: self.runtime.stderr,
            stats: self.stats,
            trace: self
                .trace
                .into_iter()
                .map(|(step, position)| {
                    let site = position.site(self.heap.module);
                    format!(
                        "{step} {} {}: {}",
                        site.function, site.block, site.instruction
                    )
                })
                .collect(),
        }
    }

    fn make_frame(&mut self, id: FuncId, args: Vec<Value>) -> Eval<Frame<'m>> {
        let function = self
            .heap
            .module
            .function(id)
            .ok_or_else(|| invalid(format!("unknown function {id}")))?;
        let depth = self.callers.len() + 1 + usize::from(self.slots != 0);
        if depth > self.options.max_frames {
            return Err(limit(format!(
                "call depth limit of {} reached in {}",
                self.options.max_frames, function.symbol
            )));
        }
        self.slots = crate::heap::budget::charged(self.slots, function.locals.len(), MAX_VALUES)
            .ok_or_else(|| limit("local slot limit reached"))?;
        self.stats.max_depth = self.stats.max_depth.max(depth);
        self.stats.calls += 1;
        Frame::new(function, args, &self.heap)
    }

    fn drive(&mut self, frame: &mut Frame<'m>) -> Eval<i32> {
        // Keep the entry site for diagnostics while exit-time Drop hooks
        // run. The entry return may have moved a value, so never replay it.
        let mut exiting = None;
        loop {
            if let Some((hook, id)) = self.heap.next_drop()? {
                let child = self.make_frame(hook, vec![Value::Ref(id)])?;
                self.stats.drops += 1;
                self.suspend(frame, child, Continuation::Drop(id));
            } else if let Some(code) = exiting
                && self.callers.is_empty()
            {
                self.runtime.finish(&mut self.heap)?;
                self.heap.check_empty()?;
                return Ok(code);
            }
            if self.stats.steps >= self.options.max_steps {
                return Err(limit(format!(
                    "step limit of {} reached",
                    self.options.max_steps
                )));
            }
            self.stats.steps += 1;
            if self.options.trace_depth > 0 {
                if self.trace.len() >= self.options.trace_depth {
                    self.trace.pop_front();
                }
                self.trace.push_back((self.stats.steps, frame.position()));
            }

            let block = frame
                .function
                .block(frame.bb)
                .ok_or_else(|| invalid("missing basic block"))?;
            if let Some(stmt) = block.statements.get(frame.pc) {
                self.heap.statement(frame, &stmt.kind)?;
                frame.pc += 1;
                continue;
            }

            let outcome = match &frame.term()?.kind {
                TerminatorKind::Goto(target) => {
                    frame.jump(*target)?;
                    continue;
                }
                TerminatorKind::SwitchInt {
                    discr,
                    targets,
                    otherwise,
                } => {
                    let n = self.heap.operand(frame, discr)?.discriminant()?;
                    let target = targets
                        .iter()
                        .find(|(value, _)| *value == n)
                        .map_or(*otherwise, |(_, bb)| *bb);
                    frame.jump(target)?;
                    continue;
                }
                TerminatorKind::Call {
                    callee,
                    args,
                    dest,
                    handoff,
                    cancel,
                    ..
                } => {
                    if frame.grant && (cancel.is_some() || callee.may_block_or_suspend()) {
                        return Err(invalid("suspension before arming mandatory cleanup"));
                    }
                    if handoff.is_some() || callee.is_cross_task_publication() {
                        return Err(unsupported(format!("cross-task call {callee:?}")));
                    }
                    let values = self.heap.operands(frame, args)?;
                    let expected = dest.as_ref().map(|p| frame.ty(&self.heap, p)).transpose()?;
                    match callee {
                        MirCallee::Runtime(name) => {
                            if let Some(query) = Lookup::parse(name, &values, expected.as_ref())? {
                                let step = query.start(&mut self.heap)?;
                                self.lookup(frame, step)?;
                            } else {
                                let result = self.runtime.call(
                                    &mut self.heap,
                                    name,
                                    values,
                                    expected.as_ref(),
                                )?;
                                self.resume(frame, Outcome::Returned(result))?;
                            }
                        }
                        MirCallee::Foreign(name) => {
                            return Err(unsupported(format!("foreign call {name}")));
                        }
                        MirCallee::Builtin(id) => {
                            let result = self.runtime.builtin(
                                &mut self.heap,
                                *id,
                                &values,
                                expected.as_ref(),
                            )?;
                            self.resume(frame, Outcome::Returned(result))?;
                        }
                        _ => {
                            let child = self.invoke(frame, callee, values, expected.as_ref())?;
                            self.suspend(frame, child, Continuation::Call);
                        }
                    }
                    continue;
                }
                TerminatorKind::Return => {
                    let value = if frame.function.return_ty == MirType::Void {
                        Value::Void
                    } else {
                        frame.take(LocalId::RETURN_PLACE, false)?
                    };
                    self.heap.expect(&frame.function.return_ty, &value)?;
                    Outcome::Returned(value)
                }
                TerminatorKind::PropagateError { error } => {
                    let value = if let Some(op) = error {
                        self.heap.operand(frame, op)?
                    } else {
                        frame
                            .pending_error
                            .take()
                            .ok_or_else(|| invalid("no pending error to propagate"))?
                    };
                    if let Some(ty) = &frame.function.error_ty {
                        self.heap.expect(ty, &value)?;
                    }
                    Outcome::Error(value)
                }
                TerminatorKind::PropagateCancel => Outcome::Cancelled,
                TerminatorKind::Trap { reason } => return Err(trap_reason(reason)),
                TerminatorKind::Unreachable => return Err(invalid("entered an unreachable block")),
            };
            frame.check_exit(&self.heap)?;
            self.slots -= frame.function.locals.len();
            let Some((caller, continuation)) = self.callers.pop() else {
                let code = match outcome {
                    Outcome::Returned(Value::Void) => 0,
                    Outcome::Returned(Value::Int(i)) => i.value as i32,
                    Outcome::Returned(_) => {
                        return Err(invalid("entry point must return Void or Int"));
                    }
                    Outcome::Error(_) => {
                        return Err(Fault(FailureKind::Unhandled, "unhandled error".into()));
                    }
                    Outcome::Cancelled => {
                        return Err(Fault(
                            FailureKind::Unhandled,
                            "cancelled at entry point".into(),
                        ));
                    }
                };
                // Collect before releasing module constants. A resource
                // owned by a dead cycle may still refer to those constants.
                self.heap.collect()?;
                exiting = Some(code);
                continue;
            };
            *frame = caller;
            match (continuation, outcome) {
                (Continuation::Call, outcome) => self.resume(frame, outcome)?,
                (Continuation::Drop(id), Outcome::Returned(Value::Void)) => {
                    self.heap.finished_drop(id)?
                }
                (Continuation::Lookup(probe), Outcome::Returned(value)) => {
                    let step = probe.resume(&mut self.heap, value)?;
                    self.lookup(frame, step)?;
                }
                _ => return Err(invalid("cleanup or key callback failed to return normally")),
            }
        }
    }

    fn suspend(&mut self, frame: &mut Frame<'m>, child: Frame<'m>, next: Continuation) {
        self.callers.push((std::mem::replace(frame, child), next));
    }

    fn lookup(&mut self, frame: &mut Frame<'m>, step: LookupStep) -> Eval<()> {
        match step {
            LookupStep::Done(value) => self.resume(frame, Outcome::Returned(value)),
            LookupStep::Call(probe, id, args) => {
                let child = self.make_frame(id, args)?;
                self.suspend(frame, child, Continuation::Lookup(probe));
                Ok(())
            }
        }
    }

    fn invoke(
        &mut self,
        frame: &Frame<'m>,
        callee: &MirCallee,
        mut args: Vec<Value>,
        expected: Option<&MirType>,
    ) -> Eval<Frame<'m>> {
        let module = self.heap.module;
        let function = match callee {
            MirCallee::Direct(id) => *id,
            MirCallee::FnPtr(p) => match frame.read(&self.heap, p)? {
                Value::Function(id) => *id,
                _ => return Err(invalid("invalid function pointer")),
            },
            MirCallee::Closure(p) => {
                let Value::Closure(id, env) = frame.read(&self.heap, p)?.clone() else {
                    return Err(invalid("expected closure callee"));
                };
                // The hidden parameter can own one invocation's claim on the
                // environment. If it borrows, the caller holds the closure.
                let env = env.map_or(Value::Null, Value::Ref);
                if !lends_first(module, id) {
                    self.heap.retain(&env)?;
                }
                args.insert(0, env);
                id
            }
            MirCallee::Witness { table, slot } => module
                .witness_table(*table)
                .and_then(|t| t.methods.get(*slot))
                .copied()
                .ok_or_else(|| invalid("invalid witness slot"))?,
            MirCallee::DynamicWitness { slot, requirement } => {
                let receiver = args
                    .first_mut()
                    .ok_or_else(|| invalid("missing existential receiver"))?;
                let Data::Boxed(table, value) = self.heap.data(receiver.id()?)? else {
                    return Err(invalid("expected boxed receiver"));
                };
                let table = module
                    .witness_table(*table)
                    .ok_or_else(|| invalid("missing witness table"))?;
                let signature = table
                    .traits
                    .iter()
                    .filter_map(|id| module.witness_signatures.get(id))
                    .flatten()
                    .nth(*slot)
                    .ok_or_else(|| invalid("missing dynamic witness signature"))?;
                if signature.requirement != *requirement {
                    return Err(invalid(
                        "dynamic witness slot selects a different requirement",
                    ));
                }
                let id = *table
                    .methods
                    .get(*slot)
                    .ok_or_else(|| invalid("invalid dynamic witness slot"))?;
                *receiver = value.clone();
                if !lends_first(module, id) {
                    self.heap.retain(receiver)?;
                }
                id
            }
            _ => return Err(invalid("expected a Finch function")),
        };
        let target = module
            .function(function)
            .ok_or_else(|| invalid(format!("unknown function {function}")))?;
        // A missing destination deliberately discards the result. An
        // explicit Void slot is real storage and must match the signature.
        if let Some(ty) = expected
            && !compatible(ty, &target.return_ty)
        {
            return Err(invalid(format!(
                "{} returns {}, but the result slot expects {}",
                target.symbol,
                format_type(module, &target.return_ty),
                format_type(module, ty)
            )));
        }
        self.make_frame(function, args)
    }

    fn resume(&mut self, frame: &mut Frame<'m>, outcome: Outcome) -> Eval<()> {
        let TerminatorKind::Call {
            dest,
            ok,
            err,
            cancel,
            commits_grant,
            ..
        } = &frame.term()?.kind
        else {
            return Err(invalid("return to a non-call instruction"));
        };
        match outcome {
            Outcome::Returned(value) => {
                if let Some(dest) = dest {
                    frame.write(&mut self.heap, dest, value)?;
                } else {
                    self.heap.release(&value)?;
                }
                frame.grant |= *commits_grant;
                frame.jump(*ok)
            }
            Outcome::Error(value) => {
                frame.pending_error = Some(value);
                frame.jump(err.ok_or_else(|| invalid("missing error continuation"))?)
            }
            Outcome::Cancelled => {
                frame.jump(cancel.ok_or_else(|| invalid("missing cancellation continuation"))?)
            }
        }
    }
}

fn compatible(dest: &MirType, source: &MirType) -> bool {
    match (dest, source) {
        (
            MirType::Existential { traits, is_send },
            MirType::Existential {
                traits: actual,
                is_send: send,
            },
        ) => (!is_send || *send) && actual.starts_with(traits),
        _ => dest == source,
    }
}

fn trap_reason(reason: &TrapReason) -> Fault {
    trap(match reason {
        TrapReason::IntegerOverflow => "integer overflow",
        TrapReason::DivisionByZero => "division by zero",
        TrapReason::IndexOutOfBounds => "index out of bounds",
        TrapReason::InvalidCallStatus => "invalid call status",
        TrapReason::AssertionFailed => "assertion failed",
        TrapReason::PreconditionFailed => "precondition failed",
        TrapReason::Unreachable => "unreachable branch",
        TrapReason::ForceUnwrapNil => "force unwrap of nil",
        TrapReason::ConversionOutOfRange => "number does not fit the integer type",
        TrapReason::Custom(message) => message,
    })
}

/// Does a function borrow its receiver or its environment?
fn lends_first(module: &MirModule, id: FuncId) -> bool {
    module
        .function(id)
        .is_some_and(|func| func.params.first().is_some_and(|&p| func.is_borrowed(p)))
}
