//! Finch source locations for native debug builds. Cranelift propagates
//! opaque location IDs through instruction selection and register allocation.
//! Only its final machine-code offsets are meaningful to a debugger.

mod sections;
mod variables;
pub(super) use variables::label;

use crate::CodegenError;
use cranelift_codegen::{Context, ir::SourceLoc};
use cranelift_frontend::FunctionBuilder;
use cranelift_module::FuncId;
use cranelift_object::ObjectProduct;
use finch_diagnostics::{FileId, LineCol, SourceMap, Span};
use finch_mir::MirFunction;
use gimli::write::{
    Address, AttributeValue as Attr, Dwarf, LineProgram, LineString, Range, RangeList, Unit,
};
use gimli::{self as dw, Encoding, Format, LineEncoding};
use std::collections::BTreeMap;
use std::path::Path;

const ENCODING: Encoding = Encoding {
    format: Format::Dwarf32,
    version: 4,
    address_size: 8,
};

#[derive(Default)]
pub(super) struct Locations(Vec<Span>);

impl Locations {
    pub(super) fn mark(&mut self, builder: &mut FunctionBuilder<'_>, span: Span) {
        let id = if span.is_dummy() {
            SourceLoc::default()
        } else {
            let id = SourceLoc::new(self.0.len() as u32);
            self.0.push(span);
            id
        };
        builder.set_srcloc(id);
    }

    pub(super) fn get(&self, id: SourceLoc) -> Option<&Span> {
        self.0.get(id.bits() as usize)
    }
}

struct Function {
    id: FuncId,
    symbol: String,
    decl: LineCol,
    size: u64,
    rows: Vec<(u64, LineCol)>,
    locals: Vec<variables::Variable>,
}

pub(super) struct DebugInfo<'a> {
    sources: &'a SourceMap,
    files: BTreeMap<FileId, Vec<Function>>,
}

impl<'a> DebugInfo<'a> {
    pub(super) fn new(sources: &'a SourceMap) -> Self {
        Self {
            sources,
            files: BTreeMap::new(),
        }
    }

    pub(super) fn record(
        &mut self,
        function: &MirFunction,
        id: FuncId,
        ctx: &Context,
        locations: &Locations,
        isa: &dyn cranelift_codegen::isa::TargetIsa,
    ) {
        let Some(code) = ctx.compiled_code() else {
            return;
        };
        let Some((source, decl)) = self.sources.lookup_span_start(function.span) else {
            return;
        };
        if !source.name().ends_with(".finch") || source.name().contains('\0') {
            return;
        }
        let mut rows = Vec::new();
        for region in code.buffer.get_srclocs_sorted() {
            let Some(span) = locations.get(region.loc) else {
                continue;
            };
            if span.file != function.span.file || region.start == region.end {
                continue;
            }
            let pos = source.line_col(span.start);
            if rows.last().is_none_or(|&(_, line)| line != pos) {
                rows.push((u64::from(region.start), pos));
            }
        }
        let size = u64::from(code.buffer.total_size());
        if size > 0 {
            self.files
                .entry(function.span.file)
                .or_default()
                .push(Function {
                    id,
                    symbol: function.symbol.clone(),
                    decl,
                    size,
                    rows,
                    locals: variables::collect(function, &code.value_labels_ranges, isa),
                });
        }
    }

    pub(super) fn emit(self, product: &mut ObjectProduct) -> Result<(), CodegenError> {
        if self.files.is_empty() {
            return Ok(());
        }
        let mut dwarf = Dwarf::new();
        let mut symbols = Vec::new();
        for (file, functions) in self.files {
            let Some(source) = self.sources.get(file) else {
                continue;
            };
            let path = Path::new(source.name());
            let absolute =
                std::path::absolute(path).map_err(|e| CodegenError::Module(e.to_string()))?;
            let Some(name) = absolute.file_name() else {
                continue;
            };
            let dir = absolute.parent().unwrap_or(Path::new("."));
            let mut unit = source_unit(dir, name.as_encoded_bytes());
            let primary = unit.line_program.add_file(
                LineString::String(name.as_encoded_bytes().to_vec()),
                unit.line_program.default_directory(),
                None,
            );
            let mut ranges = Vec::new();
            for function in functions {
                let address = Address::Symbol {
                    symbol: symbols.len(),
                    addend: 0,
                };
                symbols.push(product.function_symbol(function.id));
                ranges.push(Range::StartLength {
                    begin: address,
                    length: function.size,
                });
                function.emit(&mut unit, primary, address);
            }
            let ranges = unit.ranges.add(RangeList(ranges));
            unit.get_mut(unit.root())
                .set(dw::DW_AT_ranges, Attr::RangeListRef(ranges));
            dwarf.units.add(unit);
        }
        sections::emit(&mut dwarf, &mut product.object, &symbols)
    }
}

fn source_unit(dir: &Path, name: &[u8]) -> Unit {
    let dir = dir.as_os_str().as_encoded_bytes();
    let lines = LineProgram::new(
        ENCODING,
        LineEncoding::default(),
        LineString::String(dir.to_vec()),
        None,
        LineString::String(name.to_vec()),
        None,
    );
    let mut unit = Unit::new(ENCODING, lines);
    let root = unit.get_mut(unit.root());
    root.set(dw::DW_AT_producer, Attr::String(b"Finch".to_vec()));
    // DWARF has no Finch language identifier. Use the native C expression
    // evaluator for the primitive ABI types exposed to the debugger.
    root.set(dw::DW_AT_language, Attr::Language(dw::DW_LANG_C));
    root.set(dw::DW_AT_name, Attr::String(name.to_vec()));
    root.set(dw::DW_AT_comp_dir, Attr::String(dir.to_vec()));
    unit
}

impl Function {
    fn emit(&self, unit: &mut Unit, file: gimli::write::FileId, address: Address) {
        let subprogram = unit.add(unit.root(), dw::DW_TAG_subprogram);
        let entry = unit.get_mut(subprogram);
        let name = match self.symbol.as_str() {
            "finch_main" => "main",
            symbol => symbol.split_once("$d").map_or(symbol, |(name, _)| name),
        };
        entry.set(dw::DW_AT_name, Attr::String(name.as_bytes().to_vec()));
        entry.set(
            dw::DW_AT_linkage_name,
            Attr::String(self.symbol.as_bytes().to_vec()),
        );
        entry.set(dw::DW_AT_decl_file, Attr::FileIndex(Some(file)));
        entry.set(dw::DW_AT_decl_line, Attr::Udata(self.decl.line as u64));
        entry.set(dw::DW_AT_low_pc, Attr::Address(address));
        entry.set(dw::DW_AT_high_pc, Attr::Udata(self.size));

        variables::emit(unit, subprogram, &self.locals, address);
        let lines = &mut unit.line_program;
        lines.begin_sequence(Some(address));
        if self.rows.first().is_none_or(|&(offset, _)| offset > 0) {
            let row = lines.row();
            row.file = file;
            row.line = self.decl.line as u64;
            row.column = self.decl.col as u64;
            row.is_statement = false;
            lines.generate_row();
        }
        let mut previous = None;
        for &(offset, position) in &self.rows {
            let row = lines.row();
            row.file = file;
            row.address_offset = offset;
            row.line = position.line as u64;
            row.column = position.col as u64;
            row.is_statement = previous != Some(position.line);
            row.prologue_end = previous.is_none();
            lines.generate_row();
            previous = Some(position.line);
        }
        lines.end_sequence(self.size);
    }
}
