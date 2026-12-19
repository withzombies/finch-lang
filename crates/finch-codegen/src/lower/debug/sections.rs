//! Convert gimli relocation targets to object-file symbols after all
//! debug sections have been created. Both supported platforms are little endian.
use crate::CodegenError;
use gimli::{
    LittleEndian,
    write::{Dwarf, EndianVec, RelocateWriter, Relocation, RelocationTarget, Sections, Writer},
};
use object::{
    BinaryFormat, RelocationEncoding, RelocationFlags, RelocationKind, SectionKind,
    write::{Object, Relocation as ObjectRelocation, SymbolId},
};
use std::collections::BTreeMap;

#[derive(Clone)]
struct Buffer {
    bytes: EndianVec<LittleEndian>,
    relocations: Vec<Relocation>,
}

impl RelocateWriter for Buffer {
    type Writer = EndianVec<LittleEndian>;
    fn writer(&self) -> &Self::Writer {
        &self.bytes
    }
    fn writer_mut(&mut self) -> &mut Self::Writer {
        &mut self.bytes
    }
    fn relocate(&mut self, reloc: Relocation) {
        self.relocations.push(reloc);
    }
}

fn error(e: impl std::fmt::Display) -> CodegenError {
    CodegenError::Module(format!("cannot emit Finch debug information: {e}"))
}

pub(super) fn emit(
    dwarf: &mut Dwarf,
    object: &mut Object<'_>,
    symbols: &[SymbolId],
) -> Result<(), CodegenError> {
    let mut sections = Sections::new(Buffer {
        bytes: EndianVec::new(LittleEndian),
        relocations: Vec::new(),
    });
    dwarf.write(&mut sections).map_err(error)?;
    let macho = object.format() == BinaryFormat::MachO;
    let mut ids = BTreeMap::new();
    sections.for_each_mut(|id, buffer| -> Result<(), CodegenError> {
        if buffer.bytes.slice().is_empty() {
            return Ok(());
        }
        let (segment, name) = if macho {
            // Mach-O stores offsets relative to this object's own debug
            // sections. ELF links debug sections together and relocates them.
            for reloc in &buffer.relocations {
                if matches!(reloc.target, RelocationTarget::Section(_)) {
                    buffer
                        .bytes
                        .write_udata_at(reloc.offset, reloc.addend as u64, reloc.size)
                        .map_err(error)?;
                }
            }
            (
                b"__DWARF".to_vec(),
                format!("__{}", id.name().trim_start_matches('.')).into_bytes(),
            )
        } else {
            (Vec::new(), id.name().as_bytes().to_vec())
        };
        let section = object.add_section(segment, name, SectionKind::Debug);
        object.append_section_data(section, buffer.bytes.slice(), 1);
        ids.insert(id, section);
        Ok(())
    })?;

    sections.for_each(|id, buffer| -> Result<(), CodegenError> {
        for reloc in &buffer.relocations {
            let symbol = match reloc.target {
                RelocationTarget::Symbol(index) => *symbols
                    .get(index)
                    .ok_or_else(|| error("missing function"))?,
                RelocationTarget::Section(_) if macho => continue,
                RelocationTarget::Section(target) => {
                    let section = ids.get(&target).ok_or_else(|| error(target.name()))?;
                    object.section_symbol(*section)
                }
            };
            // Mach-O debuggers read an unlinked object through its OSO map.
            // Clang emits local section relocations with the function's text
            // offset in the addend. External relocations make every function
            // appear to begin at address zero to these readers.
            let (symbol, addend) = if macho {
                let (section, offset) = object
                    .symbol_section_and_offset(symbol)
                    .ok_or_else(|| error("missing function section"))?;
                (section, reloc.addend + offset as i64)
            } else {
                (symbol, reloc.addend)
            };
            object
                .add_relocation(
                    ids[&id],
                    ObjectRelocation {
                        offset: reloc.offset as u64,
                        symbol,
                        addend,
                        flags: RelocationFlags::Generic {
                            kind: RelocationKind::Absolute,
                            encoding: RelocationEncoding::Generic,
                            size: 8 * reloc.size,
                        },
                    },
                )
                .map_err(error)?;
        }
        Ok(())
    })
}
