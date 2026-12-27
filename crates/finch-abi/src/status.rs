//! Calling-convention status tags, outcome record layout, and ABI constants.
//!
//! Finch functions use a 3-status cancellable calling convention
//! (historical design archive: `book/mir.md`, historical design archive: `book/cranelift.md`):
//! - `0` (`CallStatus::Ok`): normal return
//! - `1` (`CallStatus::Err`): propagated `Result` error
//! - `2` (`CallStatus::Cancel`): cancellation or targeted `par let ...?` interruption
//!
//! Rust panics never unwind across Finch frames (`panic = "abort"` at FFI boundaries).

use core::mem::{align_of, offset_of, size_of};

use crate::prelude_cases::{
    DecodeErrorCase, EncodeErrorCase, IOErrorCase, JsonErrorCase, NormalizationFormCase,
};

/// Keep cached metadata and the native entry symbol on one ABI version.
/// `export_name` needs a string literal, so expand the version at both sites.
#[macro_export]
macro_rules! runtime_abi {
    (version) => {
        5
    };
    (entry) => {
        concat!("rt_runtime_main_abi_", $crate::runtime_abi!(version))
    };
}

/// Current Finch compiler/runtime ABI version.
pub const ABI_VERSION: u32 = crate::runtime_abi!(version);

/// On a failed typed service startup, zero selects the factory error
/// payload. Nonzero codes are the one-based ServiceError cases.
pub const SERVICE_FACTORY_ERROR: u8 = 0;

/// Status returned in the first `Int` word of an `Effects::Suspend` builtin
/// when the parked task was cancelled before completion.
pub const BUILTIN_SUSPEND_CANCELLED: i64 = -1;

/// Return code of a checked runtime C-ABI call (`rt_finch_*`, `rt_codec_*`)
/// when the operation succeeded and wrote its `.ok` result slot.
pub const CHECKED_CALL_OK: i32 = -1;

/// Return code of a checked runtime I/O C-ABI call (`rt_finch_*`) when the
/// task was cancelled.
pub const CHECKED_CALL_CANCELLED: i32 = -2;

/// Return code of `rt_codec_parse_json` when an object repeats a key.
pub const CODEC_PARSE_DUPLICATE_KEY: i32 = 3;

/// How the code that a checked call returns for a failure becomes a case of
/// the error enum. The row of the function in [`crate::symbols`] names one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Failure {
    /// The code is the tag. [`CHECKED_CALL_CANCELLED`] stands for
    /// cancellation.
    Io,
    /// The code is the tag.
    Tag,
    /// The case for an unknown key of the `JsonError` or `DecodeError` that
    /// the call returns.
    UnknownKey,
    /// Its case for a repeated key after [`CODEC_PARSE_DUPLICATE_KEY`] and
    /// for bad syntax after any other code.
    Syntax,
}

/// Return code of `rt_codec_parse_json` for a text that is not JSON.
pub const CODEC_PARSE_SYNTAX: i32 = code(JsonErrorCase::InvalidSyntax.tag());

/// Return code of an encoder call (`rt_codec_enc_*`) that failed.
pub const CODEC_ENCODE_FAILED: i32 = code(EncodeErrorCase::Failed.tag());

/// Return codes of a decoder call (`rt_codec_dec_*`) that failed.
pub const CODEC_DECODE_UNKNOWN_KEY: i32 = code(DecodeErrorCase::UnknownKey.tag());
pub const CODEC_DECODE_INVALID_VALUE: i32 = code(DecodeErrorCase::InvalidValue.tag());

/// Return codes of a checked I/O call (`rt_finch_*`) that failed. Generated
/// code stores the code as the tag of the `IOError`.
pub const IO_ERROR_CLOSED: i32 = code(IOErrorCase::Closed.tag());
pub const IO_ERROR_UNSUPPORTED: i32 = code(IOErrorCase::Unsupported.tag());
pub const IO_ERROR_NOT_FOUND: i32 = code(IOErrorCase::NotFound.tag());
pub const IO_ERROR_OTHER: i32 = code(IOErrorCase::Other.tag());
pub const IO_ERROR_LIMIT_EXCEEDED: i32 = code(IOErrorCase::LimitExceeded.tag());

/// The form that `rt_string_normalize` receives: the tag of the
/// `NormalizationForm`.
pub const NORMALIZATION_NFC: u8 = NormalizationFormCase::Nfc.tag() as u8;
pub const NORMALIZATION_NFD: u8 = NormalizationFormCase::Nfd.tag() as u8;
pub const NORMALIZATION_NFKC: u8 = NormalizationFormCase::Nfkc.tag() as u8;
pub const NORMALIZATION_NFKD: u8 = NormalizationFormCase::Nfkd.tag() as u8;

/// The tag of an error case as the status of a checked call.
const fn code(tag: u32) -> i32 {
    tag as i32
}

/// Maximum payload size (in bytes) returned directly in registers alongside
/// `CallStatus` before spilling to a heap/caller outcome record.
pub const REGISTER_PAYLOAD_MAX_BYTES: usize = 16;

/// Required stack pointer alignment at native call boundaries on all supported
/// 64-bit targets (arm64 and x64 System V).
pub const STACK_ALIGNMENT_BYTES: usize = 16;

/// Usable virtual reservation for a default green thread, excluding the guard.
/// The OS backs pages on demand. See `guide/src/green-threads.md`.
pub const DEFAULT_TASK_STACK_BYTES: usize = 64 * 1024;

/// Space for a generated entry before it can check its own body.
/// The compiler verifies this bound against each final machine frame.
pub const STACK_ENTRY_RESERVE: usize = 8 * 1024;

/// Default guard-page size on macOS arm64 (Apple Silicon 16 KiB hardware page).
pub const GUARD_PAGE_BYTES_MACOS_ARM64: usize = 16 * 1024;

/// Default guard-page size on Linux arm64 and x64 (4 KiB page).
pub const GUARD_PAGE_BYTES_LINUX: usize = 4 * 1024;

/// Three-way return status for cancellable Finch functions.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CallStatus {
    /// Normal completion; success payload is initialized.
    Ok = 0,
    /// Propagated `Result` error; error payload is initialized.
    Err = 1,
    /// Task cancellation or targeted parent-scope interruption.
    Cancel = 2,
}

impl CallStatus {
    /// Decodes a raw `u8` ABI status byte, returning `None` for invalid values
    /// (which generated code traps on).
    pub const fn from_u8(raw: u8) -> Option<Self> {
        match raw {
            0 => Some(Self::Ok),
            1 => Some(Self::Err),
            2 => Some(Self::Cancel),
            _ => None,
        }
    }

    /// Returns the raw `u8` ABI discriminant.
    pub const fn as_u8(self) -> u8 {
        self as u8
    }

    /// Returns `true` when `self` is `CallStatus::Ok`.
    pub const fn is_ok(self) -> bool {
        matches!(self, Self::Ok)
    }

    /// Returns `true` when `self` is `CallStatus::Err`.
    pub const fn is_err(self) -> bool {
        matches!(self, Self::Err)
    }

    /// Returns `true` when `self` is `CallStatus::Cancel`.
    pub const fn is_cancel(self) -> bool {
        matches!(self, Self::Cancel)
    }
}

/// Flag bit in `OutcomeHeader::flags`: cancellation carries a targeted
/// `scope_id` from a failed `par let ...?` child (historical design archive: `book/mir.md`).
pub const OUTCOME_FLAG_TARGETED_CANCEL: u8 = 1 << 0;

/// Flag bit in `OutcomeHeader::flags`: the payload slot following this header
/// currently owns an initialized value awaiting caller consumption.
pub const OUTCOME_FLAG_PAYLOAD_INITIALIZED: u8 = 1 << 1;

/// Fixed 16-byte header preceding out-of-line return payloads in heap outcome
/// records (historical design archive: `book/cranelift.md#a-later-call-with-three-exits`).
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OutcomeHeader {
    /// Raw [`CallStatus`] discriminant (`0 = Ok`, `1 = Err`, `2 = Cancel`).
    pub status: u8,
    /// Bitflags (`OUTCOME_FLAG_*`).
    pub flags: u8,
    /// Reserved alignment padding (must be zero).
    pub reserved: u16,
    /// Capacity in bytes of this specific allocation. A callee forwarding
    /// an error or cancellation must leave the destination capacity intact.
    pub payload_size: u32,
    /// Target scope identity for targeted `par let ...?` cancellation
    /// interruptions (`0` when untargeted).
    pub scope_id: u64,
}

impl OutcomeHeader {
    /// Creates a fresh uninitialized outcome header sized for `payload_size` bytes.
    pub const fn new(payload_size: u32) -> Self {
        Self {
            status: CallStatus::Ok.as_u8(),
            flags: 0,
            reserved: 0,
            payload_size,
            scope_id: 0,
        }
    }

    /// Creates a targeted cancellation header directed at `scope_id`.
    pub const fn targeted_cancel(scope_id: u64) -> Self {
        Self {
            status: CallStatus::Cancel.as_u8(),
            flags: OUTCOME_FLAG_TARGETED_CANCEL,
            reserved: 0,
            payload_size: 0,
            scope_id,
        }
    }

    /// Decodes the [`CallStatus`] stored in this header.
    pub const fn call_status(&self) -> Option<CallStatus> {
        CallStatus::from_u8(self.status)
    }

    /// Returns `true` if this outcome represents a targeted scope interruption.
    pub const fn is_targeted_cancel(&self) -> bool {
        self.status == CallStatus::Cancel.as_u8()
            && (self.flags & OUTCOME_FLAG_TARGETED_CANCEL) != 0
    }

    /// Returns `true` if the payload slot holds an initialized value.
    pub const fn is_payload_initialized(&self) -> bool {
        (self.flags & OUTCOME_FLAG_PAYLOAD_INITIALIZED) != 0
    }
}

/// Byte size of `OutcomeHeader`.
pub const OUTCOME_HEADER_SIZE: usize = size_of::<OutcomeHeader>();
/// Byte offset of `OutcomeHeader::status`.
pub const OUTCOME_STATUS_OFFSET: usize = offset_of!(OutcomeHeader, status);
/// Byte offset of `OutcomeHeader::flags`.
pub const OUTCOME_FLAGS_OFFSET: usize = offset_of!(OutcomeHeader, flags);
/// Byte offset of `OutcomeHeader::payload_size`.
pub const OUTCOME_PAYLOAD_SIZE_OFFSET: usize = offset_of!(OutcomeHeader, payload_size);
/// Byte offset of `OutcomeHeader::scope_id`.
pub const OUTCOME_SCOPE_ID_OFFSET: usize = offset_of!(OutcomeHeader, scope_id);

const _: () = {
    assert!(size_of::<CallStatus>() == 1);
    assert!(OUTCOME_HEADER_SIZE == 16);
    assert!(align_of::<OutcomeHeader>() == 8);
    assert!(OUTCOME_STATUS_OFFSET == 0);
    assert!(OUTCOME_FLAGS_OFFSET == 1);
    assert!(OUTCOME_PAYLOAD_SIZE_OFFSET == 4);
    assert!(OUTCOME_SCOPE_ID_OFFSET == 8);
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn call_status_discriminants_and_decoding() {
        assert_eq!(CallStatus::Ok as u8, 0);
        assert_eq!(CallStatus::Err as u8, 1);
        assert_eq!(CallStatus::Cancel as u8, 2);

        assert_eq!(CallStatus::from_u8(0), Some(CallStatus::Ok));
        assert_eq!(CallStatus::from_u8(1), Some(CallStatus::Err));
        assert_eq!(CallStatus::from_u8(2), Some(CallStatus::Cancel));
        assert_eq!(CallStatus::from_u8(3), None);
        assert_eq!(CallStatus::from_u8(255), None);

        assert!(CallStatus::Ok.is_ok());
        assert!(CallStatus::Err.is_err());
        assert!(CallStatus::Cancel.is_cancel());
    }

    #[test]
    fn outcome_header_layout_and_helpers() {
        assert_eq!(OUTCOME_HEADER_SIZE, 16);
        assert_eq!(OUTCOME_STATUS_OFFSET, 0);
        assert_eq!(OUTCOME_SCOPE_ID_OFFSET, 8);

        let fresh = OutcomeHeader::new(24);
        assert_eq!(fresh.call_status(), Some(CallStatus::Ok));
        assert_eq!(fresh.payload_size, 24);
        assert!(!fresh.is_targeted_cancel());
        assert!(!fresh.is_payload_initialized());

        let cancel = OutcomeHeader::targeted_cancel(42);
        assert_eq!(cancel.call_status(), Some(CallStatus::Cancel));
        assert!(cancel.is_targeted_cancel());
        assert_eq!(cancel.scope_id, 42);
    }

    #[test]
    fn miri_outcome_header_trailing_16b_aligned_payload_pointers() {
        use std::alloc::{Layout, alloc_zeroed, dealloc};

        let payload_bytes = 32usize;
        let Ok(layout) =
            Layout::from_size_align(OUTCOME_HEADER_SIZE + payload_bytes, STACK_ALIGNMENT_BYTES)
        else {
            return;
        };

        // SAFETY: Allocates `OutcomeHeader` + 32B trailing payload with 16B alignment,
        // verifies pointer provenance and read/write, and frees cleanly.
        unsafe {
            let raw = alloc_zeroed(layout);
            assert!(!raw.is_null());
            let hdr = raw.cast::<OutcomeHeader>();
            hdr.write(OutcomeHeader {
                status: CallStatus::Ok.as_u8(),
                flags: OUTCOME_FLAG_PAYLOAD_INITIALIZED,
                reserved: 0,
                payload_size: payload_bytes as u32,
                scope_id: 0,
            });
            assert!((*hdr).is_payload_initialized());
            assert_eq!((*hdr).call_status(), Some(CallStatus::Ok));

            let payload = raw.add(OUTCOME_HEADER_SIZE);
            assert_eq!(payload.addr() % STACK_ALIGNMENT_BYTES, 0);
            let words = payload.cast::<u128>();
            words.write(0x0123_4567_89AB_CDEF_FEDC_BA98_7654_3210);
            words
                .add(1)
                .write(0xCAFE_BABE_DEAD_BEEF_1111_2222_3333_4444);
            assert_eq!(words.read(), 0x0123_4567_89AB_CDEF_FEDC_BA98_7654_3210);
            assert_eq!(
                words.add(1).read(),
                0xCAFE_BABE_DEAD_BEEF_1111_2222_3333_4444
            );

            dealloc(raw, layout);
        }
    }
}
