//! The object file while its code is made on several threads.
//!
//! A [`CodeModule`] numbers functions and data as they are declared. It writes
//! nothing: each declaration and definition becomes a step. Function bodies
//! compile on [`Workers`]. The steps go to the object file in their order, each
//! as soon as those before it are done. So the file does not depend on the
//! number of threads.
//!
//! A checked entry adds functions to the file that nobody else refers to. Only
//! the machine code of the body tells whether it needs one, so the object file
//! has numbers of its own for functions. Data has the same in both.

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;

use cranelift_codegen::Context;
use cranelift_codegen::control::ControlPlane;
use cranelift_codegen::ir::Signature;
use cranelift_codegen::isa::{OwnedTargetIsa, TargetIsa};
use cranelift_module::{
    DataDescription, DataId, FuncId, Linkage, Module, ModuleDeclarations, ModuleError,
    ModuleRelocTarget, ModuleResult,
};
use cranelift_object::ObjectModule;

use super::debug::DebugInfo;
use super::emit::CallSites;
use super::stack::{self, Body, Bound, Callee, Compiled, LEAVES, Part, Stop};
use super::traps::TrapTable;
use super::workers::{Ticket, Workers};
use crate::error::CodegenError;

/// Functions between the oldest unfinished one and the newest. Their machine
/// code waits in memory if the oldest takes long.
const UNWRITTEN: usize = 1024;

#[cfg(test)]
mod tests;

/// The namespace of functions in Cranelift modules.
pub(super) const FUNCTIONS: u32 = 0;

enum Step {
    Function(FuncId, String, Linkage, Signature),
    AnonymousFunction(Signature),
    Data(String, Linkage, bool, bool),
    AnonymousData(bool, bool),
    DefineData(DataId, DataDescription),
    DefineFunction(FuncId, Ticket<Result<Compiled, CodegenError>>),
}

pub(crate) struct CodeModule<'scope> {
    isa: OwnedTargetIsa,
    declarations: ModuleDeclarations,
    functions: u32,
    /// What functions that were defined before need for themselves and all that
    /// they call.
    bounds: HashMap<FuncId, Bound>,
    workers: Workers<'scope, stack::Job<'scope>>,
    steps: VecDeque<Step>,
    unwritten: usize,
    file: ObjectFile<'scope>,
}

impl<'scope> CodeModule<'scope> {
    pub(super) fn new(
        object: ObjectModule,
        isa: OwnedTargetIsa,
        workers: Workers<'scope, stack::Job<'scope>>,
        debug: Option<DebugInfo<'scope>>,
    ) -> Self {
        Self {
            isa,
            declarations: ModuleDeclarations::default(),
            functions: 0,
            bounds: HashMap::new(),
            workers,
            steps: VecDeque::new(),
            unwritten: 0,
            file: ObjectFile {
                object,
                functions: Vec::new(),
                debug,
                traps: TrapTable::default(),
                passed: Vec::new(),
            },
        }
    }

    /// Compile a body and add it to the file. An error can also be that of an
    /// earlier function.
    pub(super) fn define(&mut self, body: Body<'scope>) -> Result<(), CodegenError> {
        let id = body.id;
        let job = self.job(body);
        let ticket = self.workers.submit(job);
        self.steps.push_back(Step::DefineFunction(id, ticket));
        self.unwritten += 1;
        self.write(UNWRITTEN)
    }

    /// Add what a thread has to know about the functions that `body` calls.
    pub(super) fn job(&mut self, body: Body<'scope>) -> stack::Job<'scope> {
        let names = body.ctx.func.params.user_named_funcs().values();
        let functions = names.filter(|name| name.namespace == FUNCTIONS);
        let callee = |index| {
            let id = FuncId::from_u32(index);
            let name = self.declarations.get_function_decl(id).name.as_deref();
            if name.is_some_and(|name| LEAVES.contains(&name)) {
                Callee::Leaf
            } else {
                let bound = self.bounds.get(&id).filter(|_| body.measured);
                bound.map_or(Callee::Unknown, |bound| Callee::Defined(Arc::clone(bound)))
            }
        };
        let callees = functions.map(|name| (name.index, callee(name.index)));
        let callees = callees.collect();
        let bound = Bound::default();
        if body.measured {
            self.bounds.insert(body.id, Arc::clone(&bound));
        }
        stack::Job {
            isa: Arc::clone(&self.isa),
            body,
            callees,
            bound: stack::Promise(bound),
        }
    }

    pub(super) fn stop(&self, id: FuncId) -> Stop {
        let declaration = self.declarations.get_function_decl(id);
        Stop {
            index: id.as_u32(),
            signature: declaration.signature.clone(),
            colocated: declaration.linkage.is_final(),
        }
    }

    /// Write finished steps until at most `limit` functions are left.
    fn write(&mut self, limit: usize) -> Result<(), CodegenError> {
        let result = self.write_steps(limit);
        if result.is_err() {
            // Later errors depend on how far the threads are.
            self.steps.clear();
        }
        result
    }

    fn write_steps(&mut self, limit: usize) -> Result<(), CodegenError> {
        while let Some(step) = self.steps.pop_front() {
            let Step::DefineFunction(id, ticket) = step else {
                self.file.write(step)?;
                continue;
            };
            let result = if self.unwritten > limit {
                let lost = || CodegenError::Module("a thread lost a function".to_owned());
                self.workers.wait(&ticket).ok_or_else(lost)?
            } else if let Some(result) = self.workers.poll(&ticket) {
                result
            } else {
                self.steps.push_front(Step::DefineFunction(id, ticket));
                break;
            };
            self.unwritten -= 1;
            self.file.define(id, result?)?;
        }
        Ok(())
    }

    /// Write all steps. Reports the first error in their order.
    pub(super) fn write_all(&mut self) -> Result<(), CodegenError> {
        self.write(0)
    }

    pub(super) fn into_file(self) -> ObjectFile<'scope> {
        self.file
    }

    #[cfg(test)]
    pub(super) fn on_one_thread(
        target: crate::SupportedTarget,
        level: crate::OptLevel,
    ) -> CodeModule<'static> {
        let isa = crate::build_isa(target, level, false).expect("target");
        let object = crate::isa::object_module("test", Arc::clone(&isa)).expect("object file");
        CodeModule::new(object, isa, Workers::none(), None)
    }

    #[cfg(test)]
    pub(super) fn bound(&self, id: FuncId) -> Option<usize> {
        self.bounds.get(&id).and_then(|bound| *bound.wait())
    }
}

impl Module for CodeModule<'_> {
    fn isa(&self) -> &dyn TargetIsa {
        &*self.isa
    }

    fn declarations(&self) -> &ModuleDeclarations {
        &self.declarations
    }

    fn declare_function(
        &mut self,
        name: &str,
        linkage: Linkage,
        signature: &Signature,
    ) -> ModuleResult<FuncId> {
        let (id, _) = self
            .declarations
            .declare_function(name, linkage, signature)?;
        let is_new = id.as_u32() == self.functions;
        self.functions += u32::from(is_new);
        // To import a function again changes nothing.
        if is_new || linkage != Linkage::Import {
            let step = Step::Function(id, name.to_owned(), linkage, signature.clone());
            self.steps.push_back(step);
        }
        Ok(id)
    }

    fn declare_anonymous_function(&mut self, signature: &Signature) -> ModuleResult<FuncId> {
        self.steps
            .push_back(Step::AnonymousFunction(signature.clone()));
        self.functions += 1;
        self.declarations.declare_anonymous_function(signature)
    }

    fn declare_data(
        &mut self,
        name: &str,
        linkage: Linkage,
        writable: bool,
        tls: bool,
    ) -> ModuleResult<DataId> {
        let (id, _) = self
            .declarations
            .declare_data(name, linkage, writable, tls)?;
        let step = Step::Data(name.to_owned(), linkage, writable, tls);
        self.steps.push_back(step);
        Ok(id)
    }

    fn declare_anonymous_data(&mut self, writable: bool, tls: bool) -> ModuleResult<DataId> {
        self.steps.push_back(Step::AnonymousData(writable, tls));
        self.declarations.declare_anonymous_data(writable, tls)
    }

    fn define_function_with_control_plane(
        &mut self,
        id: FuncId,
        _: &mut Context,
        _: &mut ControlPlane,
    ) -> ModuleResult<()> {
        Err(self.not_checked(id))
    }

    fn define_function_bytes(
        &mut self,
        id: FuncId,
        _: u64,
        _: &[u8],
        _: &[cranelift_module::ModuleReloc],
    ) -> ModuleResult<()> {
        Err(self.not_checked(id))
    }

    fn define_data(&mut self, id: DataId, data: &DataDescription) -> ModuleResult<()> {
        self.steps.push_back(Step::DefineData(id, data.clone()));
        Ok(())
    }
}

impl CodeModule<'_> {
    /// Every function goes through [`CodeModule::define`], which verifies it
    /// and checks its stack.
    fn not_checked(&self, id: FuncId) -> ModuleError {
        let name = self.declarations.get_function_decl(id).linkage_name(id);
        ModuleError::InvalidImportDefinition(name.into_owned())
    }
}

/// What has been written.
pub(super) struct ObjectFile<'a> {
    pub(super) object: ObjectModule,
    /// The number in the file of each function of a [`CodeModule`].
    functions: Vec<FuncId>,
    pub(super) debug: Option<DebugInfo<'a>>,
    pub(super) traps: TrapTable<FuncId>,
    /// The calls in functions between a Finch caller and a Finch method.
    pub(super) passed: Vec<CallSites<FuncId>>,
}

impl ObjectFile<'_> {
    fn write(&mut self, step: Step) -> Result<(), CodegenError> {
        let object = &mut self.object;
        match step {
            Step::Function(id, name, linkage, signature) => {
                let written = object.declare_function(&name, linkage, &signature)?;
                if id.as_u32() as usize == self.functions.len() {
                    self.functions.push(written);
                }
            }
            Step::AnonymousFunction(signature) => {
                let written = object.declare_anonymous_function(&signature)?;
                self.functions.push(written);
            }
            Step::Data(name, linkage, writable, tls) => {
                object.declare_data(&name, linkage, writable, tls)?;
            }
            Step::AnonymousData(writable, tls) => {
                object.declare_anonymous_data(writable, tls)?;
            }
            Step::DefineData(id, mut data) => {
                for target in data.function_decls.values_mut() {
                    if let ModuleRelocTarget::User { index, .. } = *target {
                        *target = self.functions[index as usize].into();
                    }
                }
                object.define_data(id, &data)?;
            }
            Step::DefineFunction(id, _) => {
                let id = self.functions[id.as_u32() as usize];
                return Err(CodegenError::Module(format!("{id} has no code")));
            }
        }
        Ok(())
    }

    fn define(&mut self, id: FuncId, compiled: Compiled) -> Result<(), CodegenError> {
        let entry = self.functions[id.as_u32() as usize];
        let mut parts = [entry; Part::ALL.len()];
        if let Some(checked) = &compiled.checked {
            for part in Part::ALL {
                parts[part as usize] = match part {
                    Part::Entry => entry,
                    Part::Body => self.object.declare_anonymous_function(&checked.body)?,
                    Part::Adapter => self.object.declare_anonymous_function(&checked.adapter)?,
                    Part::Stops if !checked.stops => entry,
                    Part::Room | Part::Grow | Part::Stops => {
                        let conv = checked.body.call_conv;
                        let (name, signature) = stack::runtime_function(part, conv)?;
                        let import = Linkage::Import;
                        self.object.declare_function(name, import, &signature)?
                    }
                };
            }
        }
        for (part, mut code) in compiled.code {
            let id = parts[part as usize];
            for reloc in &mut code.relocs {
                reloc.name = match reloc.name {
                    ModuleRelocTarget::User {
                        namespace: FUNCTIONS,
                        index,
                    } => self.functions[index as usize].into(),
                    ModuleRelocTarget::User {
                        namespace: Part::NAMESPACE,
                        index,
                    } => parts[index as usize].into(),
                    ModuleRelocTarget::FunctionOffset(_, offset) => {
                        ModuleRelocTarget::FunctionOffset(id, offset)
                    }
                    ref other => other.clone(),
                };
            }
            self.object
                .define_function_bytes(id, code.align, &code.bytes, &code.relocs)?;
        }
        let of = |part: Part| parts[part as usize];
        if let (Some(debug), Some((file, function))) = (&mut self.debug, compiled.debug) {
            // The debugger needs the function with the instructions of the body.
            debug.add(file, of(compiled.body), function);
        }
        self.traps.append(compiled.traps, of);
        let passed = compiled.passed.into_iter();
        self.passed.extend(passed.map(|calls| calls.with_ids(of)));
        Ok(())
    }
}
