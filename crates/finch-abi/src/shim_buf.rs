// The generated wrapper crate embeds this file verbatim, like `shim_desc.rs`.
// Use only C-compatible fields.

/// C-ABI transfer record for an owned Rust String or Vec<u8> buffer.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct FinchOwnedBuf {
    pub ptr: *mut u8,
    pub len: usize,
    pub cap: usize,
}
