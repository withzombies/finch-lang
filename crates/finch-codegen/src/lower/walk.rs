//! A walk over the counted references in a value, which retains, releases
//! and the descriptor hooks share.

use cranelift_codegen::ir::{InstBuilder, Value, condcodes::IntCC, types};
use cranelift_frontend::{FunctionBuilder, Switch};
use finch_mir::{MirModule, MirType};

use crate::layout::{CLOSURE_ENV_OFFSET, FieldLayout, LayoutCache};
use crate::lower::emit::{field_addr, load, load_ptr};

/// Recursively walks all owned ARC heap handles inside a value located at `base_addr`
/// of type `ty`, invoking `on_handle(fb, handle_ptr_value, is_cyclic)` on each handle.
pub(crate) fn emit_walk_arc_value<F>(
    fb: &mut FunctionBuilder<'_>,
    mir_module: &MirModule,
    layouts: &mut LayoutCache,
    base_addr: Value,
    ty: &MirType,
    on_handle: &mut F,
) where
    F: FnMut(&mut FunctionBuilder<'_>, Value, bool),
{
    match ty {
        MirType::Void
        | MirType::Bool
        | MirType::Int { .. }
        | MirType::Float64
        | MirType::FnPtr { .. }
        | MirType::RawPtr => {}

        MirType::String
        | MirType::Array(_)
        | MirType::Dict(_, _)
        | MirType::Set(_)
        | MirType::Stream(_)
        | MirType::Class(_)
        | MirType::OpaqueHandle(_) => {
            if ty.needs_arc(mir_module) {
                let handle = load_ptr(fb, base_addr, 0);
                let cyclic = ty.reaches_cycle(mir_module);
                on_handle(fb, handle, cyclic);
            }
        }

        // Only the environment of a closure is an ARC handle.
        MirType::Closure { .. } => {
            let env_ptr = load_ptr(fb, base_addr, CLOSURE_ENV_OFFSET);
            on_handle(fb, env_ptr, true);
        }

        // Existential: `{ payload @ 0, witness @ 8 }`. `payload` is an ARC handle.
        MirType::Existential { .. } => {
            let payload_ptr = load_ptr(fb, base_addr, 0);
            on_handle(fb, payload_ptr, true);
        }

        MirType::Tuple(elems) => {
            let fields = layouts.tuple_layout(mir_module, elems).fields;
            walk_fields(fb, mir_module, layouts, base_addr, &fields, on_handle);
        }

        MirType::Struct(sid) => {
            let fields = layouts.struct_layout(mir_module, *sid).fields.clone();
            walk_fields(fb, mir_module, layouts, base_addr, &fields, on_handle);
        }

        MirType::Enum(eid) => {
            let el = layouts.enum_layout(mir_module, *eid).clone();
            if !el.has_tag {
                return;
            }
            let arc_variants: Vec<_> = el
                .variants
                .iter()
                .filter(|v| v.fields.iter().any(|f| f.ty.needs_arc(mir_module)))
                .cloned()
                .collect();
            if arc_variants.is_empty() {
                return;
            }
            let tag = load(fb, types::I32, base_addr, 0);
            let done_bb = fb.create_block();
            if arc_variants.len() > 2 {
                let mut switch = Switch::new();
                let arms: Vec<_> = arc_variants
                    .into_iter()
                    .map(|v| {
                        let bb = fb.create_block();
                        switch.set_entry(u128::from(v.tag), bb);
                        (bb, v.fields)
                    })
                    .collect();
                switch.emit(fb, tag, done_bb);
                for (bb, fields) in arms {
                    fb.switch_to_block(bb);
                    walk_fields(fb, mir_module, layouts, base_addr, &fields, on_handle);
                    fb.ins().jump(done_bb, &[]);
                }
            } else {
                for v in arc_variants {
                    let is_tag = fb.ins().icmp_imm_s(IntCC::Equal, tag, v.tag as i64);
                    let match_bb = fb.create_block();
                    let next_bb = fb.create_block();
                    fb.ins().brif(is_tag, match_bb, &[], next_bb, &[]);

                    fb.switch_to_block(match_bb);
                    walk_fields(fb, mir_module, layouts, base_addr, &v.fields, on_handle);
                    fb.ins().jump(done_bb, &[]);

                    fb.switch_to_block(next_bb);
                }
                fb.ins().jump(done_bb, &[]);
            }
            fb.switch_to_block(done_bb);
        }
    }
}

/// Walks the owned references in the fields of a value. A weak field owns
/// none.
pub(crate) fn walk_fields<F>(
    fb: &mut FunctionBuilder<'_>,
    mir_module: &MirModule,
    layouts: &mut LayoutCache,
    base: Value,
    fields: &[FieldLayout],
    on_handle: &mut F,
) where
    F: FnMut(&mut FunctionBuilder<'_>, Value, bool),
{
    for field in fields {
        if !field.is_weak && field.ty.needs_arc(mir_module) {
            let addr = field_addr(fb, base, field.offset);
            emit_walk_arc_value(fb, mir_module, layouts, addr, &field.ty, on_handle);
        }
    }
}
