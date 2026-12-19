//! Label user variables before register allocation. A variable exists only
//! where the backend gives us an actual register or spill location.

use cranelift_codegen::{
    LabelValueLoc, ValueLabelsRanges,
    ir::{Value, ValueLabel},
    isa::TargetIsa,
};
use cranelift_frontend::FunctionBuilder;
use finch_mir::{LocalId, LocalKind, MirFunction, MirType};
use gimli::{
    self as dw, DwAte,
    write::{
        Address, AttributeValue as Attr, Expression, Location, LocationList, Unit, UnitEntryId,
    },
};

pub(in crate::lower) fn label(
    fb: &mut FunctionBuilder<'_>,
    function: &MirFunction,
    local: LocalId,
    value: Value,
) {
    if fb.func.dfg.values_labels.is_some()
        && matches!(
            function.locals[local.index()].kind,
            LocalKind::Param | LocalKind::User
        )
    {
        fb.set_val_label(value, ValueLabel::from_u32(local.index() as u32));
    }
}

pub(super) struct Variable {
    name: String,
    parameter: bool,
    ty: Primitive,
    locations: Vec<(u32, u32, Expression)>,
}

struct Primitive {
    name: String,
    encoding: DwAte,
    bytes: u8,
}

fn primitive(ty: &MirType) -> Option<Primitive> {
    let (name, encoding, bytes) = match ty {
        MirType::Bool => ("Bool".to_string(), dw::DW_ATE_boolean, 1),
        MirType::Float64 => ("Float64".to_string(), dw::DW_ATE_float, 8),
        MirType::Int { bits, signed } => {
            let prefix = if *signed { "Int" } else { "UInt" };
            let name = if *bits == 64 {
                prefix.to_string()
            } else {
                format!("{prefix}{bits}")
            };
            let encoding = if *signed {
                dw::DW_ATE_signed
            } else {
                dw::DW_ATE_unsigned
            };
            (name, encoding, bits / 8)
        }
        _ => return None,
    };
    Some(Primitive {
        name,
        encoding,
        bytes,
    })
}

pub(super) fn collect(
    function: &MirFunction,
    labels: &ValueLabelsRanges,
    isa: &dyn TargetIsa,
) -> Vec<Variable> {
    let mut variables = Vec::new();
    for (idx, local) in function.locals.iter().enumerate() {
        let Some(name) = &local.name else { continue };
        let Some(ranges) = labels.get(&ValueLabel::from_u32(idx as u32)) else {
            continue;
        };
        let Some(ty) = primitive(&local.ty) else {
            continue;
        };
        let mut locations = Vec::new();
        for range in ranges {
            if range.start >= range.end {
                continue;
            }
            let mut expr = Expression::new();
            match range.loc {
                LabelValueLoc::Reg(reg) => {
                    let Ok(id) = isa.map_regalloc_reg_to_dwarf(reg) else {
                        continue;
                    };
                    expr.op_reg(dw::Register(id));
                }
                LabelValueLoc::CFAOffset(offset) => expr.op_fbreg(offset),
            }
            locations.push((range.start, range.end, expr));
        }
        if !locations.is_empty() {
            variables.push(Variable {
                name: name.clone(),
                parameter: local.kind == LocalKind::Param,
                ty,
                locations,
            });
        }
    }
    variables
}

pub(super) fn emit(unit: &mut Unit, function: UnitEntryId, locals: &[Variable], address: Address) {
    if locals.is_empty() {
        return;
    }
    let mut base = Expression::new();
    base.op(dw::DW_OP_call_frame_cfa);
    unit.get_mut(function)
        .set(dw::DW_AT_frame_base, Attr::Exprloc(base));
    for local in locals {
        let ty = unit.add(unit.root(), dw::DW_TAG_base_type);
        let entry = unit.get_mut(ty);
        entry.set(
            dw::DW_AT_name,
            Attr::String(local.ty.name.as_bytes().to_vec()),
        );
        entry.set(dw::DW_AT_byte_size, Attr::Data1(local.ty.bytes));
        entry.set(dw::DW_AT_encoding, Attr::Encoding(local.ty.encoding));
        let mut list = vec![Location::BaseAddress { address }];
        for (start, end, data) in &local.locations {
            list.push(Location::OffsetPair {
                begin: u64::from(*start),
                end: u64::from(*end),
                data: data.clone(),
            });
        }
        let loc = unit.locations.add(LocationList(list));
        let tag = if local.parameter {
            dw::DW_TAG_formal_parameter
        } else {
            dw::DW_TAG_variable
        };
        let var = unit.add(function, tag);
        let entry = unit.get_mut(var);
        entry.set(dw::DW_AT_name, Attr::String(local.name.as_bytes().to_vec()));
        entry.set(dw::DW_AT_type, Attr::UnitRef(ty));
        entry.set(dw::DW_AT_location, Attr::LocationListRef(loc));
    }
}
