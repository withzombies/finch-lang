//! Record the source line and meaning of every trap instruction, and the
//! line of each runtime call that can stop the program.
//!
//! Cranelift knows the final offset of each trap after it compiles a body.
//! The rows go in one named section, which the linker joins across objects.
//! `finch-rt` reads it when a program stops. No generated code refers to it, so
//! the linker needs a reason to keep it. On Linux that is the runtime's use of
//! `__start_finch_traps`. On macOS the section says that it
//! lives as long as the functions in it.

use cranelift_codegen::{Context, ir::TrapCode};
use cranelift_module::{FuncId, ModuleRelocTarget};
use cranelift_object::ObjectProduct;
use finch_abi::traps;
use finch_diagnostics::SourceMap;
use finch_mir::{MirCallee, MirFunction, MirModule, TerminatorKind};
use object::{
    BinaryFormat, RelocationEncoding, RelocationFlags, RelocationKind, SectionFlags, SectionKind,
    SymbolFlags, SymbolKind, SymbolScope, macho,
    write::{Relocation, StandardSection, Symbol, SymbolSection},
};

use super::code_module::FUNCTIONS;
use super::debug::Locations;
use super::emit::CallSites;
use super::stack::named as reloc_target;
use crate::CodegenError;

/// Which calls of a function get a row.
pub(super) struct NamedCalls<'a> {
    /// Runtime functions that name their caller's line.
    pub checked: &'a [FuncId],
    /// The function belongs to one of [`traps::NAMES_PROGRAM`], or calls one,
    /// or it is part of a test program.
    pub all: bool,
    /// What the source calls the function, in a test program.
    pub name: &'a str,
}

impl<'a> NamedCalls<'a> {
    /// Every call of `function` gets a row if its file is one that names
    /// the program, or if it calls a function of such a file directly. In a
    /// test program every call of every function gets one.
    pub(super) fn for_function(
        sources: &SourceMap,
        module: &'a MirModule,
        function: &MirFunction,
        checked: &'a [FuncId],
    ) -> Self {
        let is_named = |function: &MirFunction| {
            sources.get(function.span.file).is_some_and(|source| {
                let files = traps::NAMES_PROGRAM;
                files.iter().any(|file| source.name().starts_with(file))
            })
        };
        let calls_named = function.blocks.iter().any(|block| {
            let Some(TerminatorKind::Call {
                callee: MirCallee::Direct(callee),
                ..
            }) = block.terminator.as_ref().map(|end| &end.kind)
            else {
                return false;
            };
            module.functions.get(callee.index()).is_some_and(is_named)
        });
        Self {
            checked,
            all: calls_named || is_named(function) || !module.declared.is_empty(),
            name: module.declared.around(function.span).unwrap_or_default(),
        }
    }
}

/// The records of functions with names of type `F`.
pub(super) struct TrapTable<F> {
    /// Each function and the byte offset of its record in `data`.
    rows: Vec<(F, usize)>,
    data: Vec<u8>,
}

impl<F> Default for TrapTable<F> {
    fn default() -> Self {
        Self {
            rows: Vec::new(),
            data: Vec::new(),
        }
    }
}

/// A trap that only Finch raises carries its reason as its code.
fn trap_reason(code: TrapCode) -> Option<u32> {
    Some(match code {
        TrapCode::INTEGER_OVERFLOW => traps::OVERFLOW,
        TrapCode::INTEGER_DIVISION_BY_ZERO => traps::DIVISION_BY_ZERO,
        TrapCode::BAD_CONVERSION_TO_INTEGER => traps::CONVERSION,
        TrapCode::HEAP_OUT_OF_BOUNDS => traps::INDEX,
        code => {
            let raw = code.as_raw().get();
            TrapCode::user(raw).map(|_| u32::from(raw))?
        }
    })
}

fn call_reason(path: &str) -> u32 {
    if path.starts_with(traps::LIBRARY_DIR) {
        traps::LIBRARY_CALL
    } else {
        traps::CALL
    }
}

impl<F: Copy> TrapTable<F> {
    pub(super) fn record(
        &mut self,
        sources: &SourceMap,
        function: &MirFunction,
        id: F,
        ctx: &Context,
        locations: &Locations,
        named: &NamedCalls<'_>,
    ) {
        let Some(code) = ctx.compiled_code() else {
            return;
        };
        let Some(source) = sources.get(function.span.file) else {
            return;
        };
        let regions = code.buffer.get_srclocs_sorted();
        let traps = code.buffer.traps().iter();
        let traps =
            traps.filter_map(|trap| Some((trap.offset, trap.offset, trap_reason(trap.code)?)));
        // Imports are often called through a register, which hides the target
        // of each call. Keep every call in a function that names one of them.
        let stops = named.all
            || code.buffer.relocs().iter().any(|reloc| {
                let target = reloc_target(reloc, ctx).name;
                matches!(target, ModuleRelocTarget::User { namespace: FUNCTIONS, index }
                if named.checked.contains(&FuncId::from_u32(index)))
            });
        let calls = code.buffer.call_sites().filter(|_| stops);
        let reason = call_reason(source.name());
        let calls = calls.map(|call| (call.ret_addr - 1, call.ret_addr, reason));
        let mut sites = Vec::new();
        for (instruction, offset, reason) in traps.chain(calls) {
            let next = regions.partition_point(|region| region.start <= instruction);
            let position = next
                .checked_sub(1)
                .and_then(|index| regions.get(index))
                .filter(|region| instruction < region.end)
                .and_then(|region| locations.get(region.loc))
                .filter(|span| span.file == function.span.file)
                .map(|span| source.line_col(span.start));
            let (line, column) = position.map_or((0, 0), |p| (p.line as u32, p.col as u32));
            sites.push([offset, line, column, reason]);
        }
        if sites.is_empty() {
            return;
        }
        self.push(id, source.name(), named.name, &sites);
    }

    /// Name the function for calls in its entry, which checks the stack.
    pub(super) fn record_entry(
        &mut self,
        sources: &SourceMap,
        function: &MirFunction,
        entry: F,
        calls: &[u32],
    ) {
        if calls.is_empty() {
            return;
        }
        if let Some((source, at)) = sources.lookup_span_start(function.span) {
            let reason = call_reason(source.name());
            let sites: Vec<_> = calls
                .iter()
                .map(|&offset| [offset, at.line as u32, at.col as u32, reason])
                .collect();
            self.push(entry, source.name(), "", &sites);
        }
    }

    /// Let a walk up the frames pass code that nobody wrote.
    pub(super) fn record_passage(&mut self, calls: &CallSites<F>) {
        let reason = if calls.on_new_stack {
            traps::NEW_STACK
        } else {
            traps::LIBRARY_CALL
        };
        let sites = calls.returns.iter().map(|&at| [at, 0, 0, reason]);
        self.push(calls.function, "", "", &sites.collect::<Vec<_>>());
    }

    fn push(&mut self, id: F, path: &str, name: &str, sites: &[[u32; 4]]) {
        self.rows.push((id, self.data.len()));
        let header = [sites.len(), path.len(), name.len()].map(|n| n as u32);
        for word in header.into_iter().chain(sites.iter().flatten().copied()) {
            // Every supported target is little endian.
            self.data.extend(word.to_le_bytes());
        }
        self.data.extend(path.as_bytes());
        self.data.extend(name.as_bytes());
        self.data.resize(self.data.len().next_multiple_of(4), 0);
    }

    /// Add the records of functions that have other names there.
    pub(super) fn append<G>(&mut self, other: TrapTable<G>, name: impl Fn(G) -> F) {
        let start = self.data.len();
        let rows = other.rows.into_iter();
        self.rows
            .extend(rows.map(|(id, record)| (name(id), start + record)));
        self.data.extend(other.data);
    }
}

impl TrapTable<FuncId> {
    pub(super) fn emit(self, product: &mut ObjectProduct) -> Result<(), CodegenError> {
        if self.rows.is_empty() {
            return Ok(());
        }
        let rows = self.rows.iter();
        let mut rows: Vec<_> = rows
            .map(|&(id, record)| (product.function_symbol(id), record))
            .collect();
        let object = &mut product.object;
        // The runtime searches the table by address. All functions are in one
        // section, and the linker keeps that in one piece.
        rows.sort_by_key(|&(function, _)| object.symbol(function).value);
        let read_only = object.section_id(StandardSection::ReadOnlyData);
        let start = object.append_section_data(read_only, &self.data, 4);
        let records = object.add_symbol(Symbol {
            name: b"__finch_trap_sites".to_vec(),
            value: start,
            size: self.data.len() as u64,
            kind: SymbolKind::Data,
            scope: SymbolScope::Compilation,
            weak: false,
            section: SymbolSection::Section(read_only),
            flags: SymbolFlags::None,
        });
        let is_macho = object.format() == BinaryFormat::MachO;
        let (segment, name) = if is_macho {
            ("__DATA", traps::MACHO_SECTION)
        } else {
            ("", traps::ELF_SECTION)
        };
        let table = object.add_section(segment.into(), name.into(), SectionKind::Data);
        object.append_section_data(table, &vec![0; rows.len() * 16], 8);
        if is_macho {
            *object.section_flags_mut(table) = SectionFlags::MachO {
                flags: macho::S_REGULAR | macho::S_ATTR_LIVE_SUPPORT,
            };
        }
        for (index, (function, record)) in rows.into_iter().enumerate() {
            let row = index as u64 * 16;
            for (offset, symbol, addend) in [(row, function, 0), (row + 8, records, record as i64)]
            {
                object
                    .add_relocation(
                        table,
                        Relocation {
                            offset,
                            symbol,
                            addend,
                            flags: RelocationFlags::Generic {
                                kind: RelocationKind::Absolute,
                                encoding: RelocationEncoding::Generic,
                                size: 64,
                            },
                        },
                    )
                    .map_err(|e| CodegenError::Module(e.to_string()))?;
            }
        }
        Ok(())
    }
}
