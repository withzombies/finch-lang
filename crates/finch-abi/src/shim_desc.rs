// The generated standalone Rust wrapper crate embeds this file verbatim when
// `finch-abi` is not linked as a path dependency. Use only C-compatible fields.

/// ABI-compatible layout matching `finch_abi::TypeDesc`.
#[repr(C, align(8))]
#[derive(Debug, Clone, Copy)]
pub struct FinchTypeDesc {
    pub type_id: u64,
    pub size: usize,
    pub align: usize,
    pub payload_offset: usize,
    pub flags: u32,
    pub drop_hook: ::core::option::Option<extern "C" fn(*mut u8)>,
    pub destroy_fields: ::core::option::Option<extern "C" fn(*mut u8)>,
    pub visit_strong:
        ::core::option::Option<extern "C" fn(*mut u8, extern "C" fn(*mut u8, *mut u8), *mut u8)>,
    pub promote_children: ::core::option::Option<extern "C" fn(*mut u8)>,
}

pub const OBJ_HEADER_SIZE: usize = 16;
pub const OBJ_HEADER_ALIGN: usize = 8;

pub const FLAG_SHAREABLE: u32 = 1 << 0;
pub const FLAG_IS_CLASS: u32 = 1 << 4;
pub const FLAG_HAS_DROP: u32 = 1 << 5;

pub const fn opaque_handle_flags(is_send: bool) -> u32 {
    FLAG_IS_CLASS | FLAG_HAS_DROP | if is_send { FLAG_SHAREABLE } else { 0 }
}
