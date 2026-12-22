//! Hash and equality callbacks for the key types that generated code and the
//! runtime both use. A key is hashed by its exact bytes, integers in
//! little-endian order.

use finch_abi::BufferHeader;

use super::string::{rt_string_eq, rt_string_hash, siphash_1_3};

/// Exported `KeyHashFn` for Finch `String` keys.
///
/// # Safety
/// `key_ptr` must point to a readable `*const BufferHeader` Finch `String` handle.
#[unsafe(no_mangle)]
// KANI: proof_dict_string_key_adapters
pub unsafe extern "C" fn rt_key_hash_string(key_ptr: *const u8, seed0: u64, seed1: u64) -> u64 {
    // SAFETY: The caller supplies a slot with a null or live string handle.
    // KANI: proof_dict_string_key_adapters
    unsafe { rt_string_hash(key_ptr.cast::<*const BufferHeader>().read(), seed0, seed1) }
}

/// Exported `KeyEqFn` for Finch `String` keys.
///
/// # Safety
/// `lhs` and `rhs` must each point to a readable `*const BufferHeader` Finch `String` handle.
#[unsafe(no_mangle)]
// KANI: proof_dict_string_key_adapters
pub unsafe extern "C" fn rt_key_eq_string(lhs: *const u8, rhs: *const u8) -> bool {
    // SAFETY: The caller supplies two slots with null or live string handles.
    // KANI: proof_dict_string_key_adapters
    unsafe {
        rt_string_eq(
            lhs.cast::<*const BufferHeader>().read(),
            rhs.cast::<*const BufferHeader>().read(),
        )
    }
}

/// Exported `KeyHashFn` for 64-bit integer keys (`Int`/`UInt`/`Int64`/`UInt64`).
///
/// # Safety
/// `key_ptr` must point to a readable `i64`.
#[unsafe(no_mangle)]
// KANI: proof_dict_scalar_key_adapters
pub unsafe extern "C" fn rt_key_hash_i64(key_ptr: *const u8, seed0: u64, seed1: u64) -> u64 {
    // SAFETY: Caller guarantees `key_ptr` points to a readable `i64`.
    // KANI: proof_dict_scalar_key_adapters
    let v = unsafe { core::ptr::read(key_ptr.cast::<i64>()) };
    siphash_1_3(&v.to_le_bytes(), seed0, seed1)
}

/// Exported `KeyEqFn` for 64-bit integer keys.
///
/// # Safety
/// `lhs` and `rhs` must each point to a readable `i64`.
#[unsafe(no_mangle)]
// KANI: proof_dict_scalar_key_adapters
pub unsafe extern "C" fn rt_key_eq_i64(lhs: *const u8, rhs: *const u8) -> bool {
    // SAFETY: Caller guarantees both pointers point to readable `i64`s.
    // KANI: proof_dict_scalar_key_adapters
    unsafe { core::ptr::read(lhs.cast::<i64>()) == core::ptr::read(rhs.cast::<i64>()) }
}

/// Exported `KeyHashFn` for 1-byte scalar keys (`Bool`, `Int8`, `UInt8`).
///
/// # Safety
/// `key_ptr` must point to a readable `u8`.
#[unsafe(no_mangle)]
// KANI: proof_dict_scalar_key_adapters
pub unsafe extern "C" fn rt_key_hash_u8(key_ptr: *const u8, seed0: u64, seed1: u64) -> u64 {
    // SAFETY: Caller guarantees `key_ptr` points to a readable `u8`.
    // KANI: proof_dict_scalar_key_adapters
    let b = unsafe { *key_ptr };
    siphash_1_3(&[b], seed0, seed1)
}

/// Exported `KeyEqFn` for 1-byte scalar keys (`Bool`, `Int8`, `UInt8`).
///
/// # Safety
/// `lhs` and `rhs` must each point to a readable `u8`.
#[unsafe(no_mangle)]
// KANI: proof_dict_scalar_key_adapters
pub unsafe extern "C" fn rt_key_eq_u8(lhs: *const u8, rhs: *const u8) -> bool {
    // SAFETY: Caller guarantees both pointers point to readable `u8`s.
    // KANI: proof_dict_scalar_key_adapters
    unsafe { *lhs == *rhs }
}

/// Exported `KeyHashFn` for 32-bit integer keys (`Int32`, `UInt32`).
///
/// # Safety
/// `key_ptr` must point to a readable `u32`.
#[unsafe(no_mangle)]
// KANI: proof_dict_scalar_key_adapters
pub unsafe extern "C" fn rt_key_hash_u32(key_ptr: *const u8, seed0: u64, seed1: u64) -> u64 {
    // SAFETY: Caller guarantees `key_ptr` points to a readable `u32`.
    // KANI: proof_dict_scalar_key_adapters
    let v = unsafe { core::ptr::read(key_ptr.cast::<u32>()) };
    siphash_1_3(&v.to_le_bytes(), seed0, seed1)
}

/// Exported `KeyEqFn` for 32-bit integer keys (`Int32`, `UInt32`).
///
/// # Safety
/// `lhs` and `rhs` must each point to a readable `u32`.
#[unsafe(no_mangle)]
// KANI: proof_dict_scalar_key_adapters
pub unsafe extern "C" fn rt_key_eq_u32(lhs: *const u8, rhs: *const u8) -> bool {
    // SAFETY: Caller guarantees both pointers point to readable `u32`s.
    // KANI: proof_dict_scalar_key_adapters
    unsafe { core::ptr::read(lhs.cast::<u32>()) == core::ptr::read(rhs.cast::<u32>()) }
}
