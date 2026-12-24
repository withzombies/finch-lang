//! Short encoder traces with byte-for-byte output checks. Use real Finch
//! strings at the input and output boundaries, including the empty handle.
use crate::codec::{
    RtCodecEncoder, encoder_buffer, rt_codec_enc_begin_record, rt_codec_enc_end_record,
    rt_codec_enc_field_key, rt_codec_enc_finish, rt_codec_enc_free, rt_codec_enc_integer,
    rt_codec_enc_new, rt_codec_enc_string, rt_codec_enc_unsigned, rt_codec_json_quote,
};
use crate::collections::string::string_from_str;
use core::ptr::{dangling_mut, null_mut};
use finch_abi::EMPTY_BUFFER_HANDLE;

fn quote(newline: bool) {
    let (input, expected) = if newline {
        ("\n", "\"\\n\"")
    } else {
        ("\"", "\"\\\"\"")
    };
    let text = string_from_str(input);
    // SAFETY: The input remains live until quoting returns. The output
    // must be a distinct owned string usable after releasing the input.
    unsafe {
        let quoted = rt_codec_json_quote(text);
        assert!(quoted != text && !quoted.is_null());
        super::check_text(text, input);
        super::check_text(quoted, expected);
    }
    #[cfg(kani)]
    {
        kani::cover!(newline, "escaped newline");
        kani::cover!(!newline, "escaped quotation mark");
    }
}

#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(5))]
fn proof_codec_quoted_string() {
    #[cfg(kani)]
    quote(kani::any());
    #[cfg(not(kani))]
    {
        quote(true);
        quote(false);
    }
}

#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(3))]
#[cfg_attr(
    kani,
    kani::stub(crate::collections::string::string_from_str, super::no_string)
)]
fn proof_codec_json_record() {
    let mut enc = RtCodecEncoder::with_capacity(false, 2);
    // SAFETY: The two calls borrow one live encoder in turn. Its stack
    // owner handles destruction without transferring it to finish or free.
    unsafe {
        assert_eq!(
            rt_codec_enc_begin_record(&raw mut enc, EMPTY_BUFFER_HANDLE, null_mut()),
            -1
        );
        assert_eq!(rt_codec_enc_end_record(&raw mut enc, null_mut()), -1);
    }
    let bytes = encoder_buffer(&enc).as_bytes();
    assert!(
        matches!(bytes, [b'{', b'}']),
        "an empty JSON record has both delimiters"
    );
    #[cfg(kani)]
    kani::cover!(bytes.len() == 2, "opened and closed one record");
}

#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(2))]
#[cfg_attr(
    kani,
    kani::stub(crate::collections::string::string_from_str, super::no_string)
)]
fn proof_codec_json_key() {
    let mut enc = RtCodecEncoder::with_capacity(false, 4);
    assert!(enc.begin_record(""));
    // SAFETY: The field writer borrows the open encoder and an empty key.
    let status = unsafe { rt_codec_enc_field_key(&raw mut enc, EMPTY_BUFFER_HANDLE, null_mut()) };
    let prefix = encoder_buffer(&enc).as_bytes();
    assert!(
        status == -1 && matches!(prefix, [b'{', b'"', b'"', b':']),
        "the first empty JSON key is quoted and has no leading comma"
    );
    #[cfg(kani)]
    kani::cover!(
        status == -1 && prefix.len() == 4,
        "accepted an empty field name"
    );
}

#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(3))]
fn proof_codec_encoder_finish() {
    let enc = rt_codec_enc_new(0, 1);
    // SAFETY: Finish consumes this encoder exactly once. The caller owns
    // the resulting pair of quote characters until check_text releases it.
    unsafe {
        assert_eq!(
            rt_codec_enc_string(enc, EMPTY_BUFFER_HANDLE, null_mut()),
            -1
        );
        let output = rt_codec_enc_finish(enc);
        #[cfg(kani)]
        kani::cover!(!output.is_null(), "finish transfers an owned JSON string");
        super::check_text(output, r#""""#);
    }
}

#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(3))]
fn proof_codec_tiny_rejection() {
    let mut enc = RtCodecEncoder::with_capacity(true, 0);
    let mut message = dangling_mut();
    // SAFETY: This stack encoder is exclusively borrowed. The sentinel
    // is compared only. A rejected empty name publishes the empty handle.
    let status =
        unsafe { rt_codec_enc_begin_record(&raw mut enc, EMPTY_BUFFER_HANDLE, &raw mut message) };
    assert!(
        status == 2 && message.is_null() && encoder_buffer(&enc).is_empty(),
        "a rejected Tiny record must leave the encoder empty"
    );
    #[cfg(kani)]
    kani::cover!(
        message.is_null(),
        "rejection publishes the offending empty name"
    );
}

#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(2))]
#[cfg_attr(
    kani,
    kani::stub(crate::collections::string::string_from_str, super::no_string)
)]
fn proof_codec_tiny_field_rejection() {
    let mut enc = RtCodecEncoder::with_capacity(true, 2);
    assert!(enc.begin_record("A"));
    // SAFETY: The caller exclusively lends the open record, declining text.
    let status = unsafe { rt_codec_enc_field_key(&raw mut enc, EMPTY_BUFFER_HANDLE, null_mut()) };
    let prefix = encoder_buffer(&enc).as_bytes();
    assert!(
        status == 2 && matches!(prefix, [b'A', b'{']),
        "a rejected Tiny field must preserve the valid prefix"
    );
    #[cfg(kani)]
    kani::cover!(
        status == 2 && prefix.len() == 2,
        "declined the empty field name"
    );
}

fn integer(signed: bool) {
    let enc = rt_codec_enc_new(0, 1);
    // SAFETY: The encoder is exclusively owned through one write and free.
    unsafe {
        let (status, expected) = if signed {
            (rt_codec_enc_integer(enc, -7, null_mut()), "-7")
        } else {
            (
                rt_codec_enc_unsigned(enc, u64::MAX, null_mut()),
                "18446744073709551615",
            )
        };
        assert!(
            status == -1 && super::same_bytes(encoder_buffer(&*enc), expected),
            "the decimal output must retain the sign and the unsigned high bit"
        );
        #[cfg(kani)]
        {
            kani::cover!(signed && status == -1, "negative signed word");
            kani::cover!(!signed && status == -1, "full width unsigned word");
        }
        rt_codec_enc_free(enc);
    }
}

#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(12))]
fn proof_codec_integer_text() {
    #[cfg(kani)]
    integer(kani::any());
    #[cfg(not(kani))]
    {
        integer(true);
        integer(false);
    }
}

#[cfg(not(kani))]
pub(super) fn smoke() {
    proof_codec_quoted_string();
    proof_codec_json_record();
    proof_codec_json_key();
    proof_codec_encoder_finish();
    proof_codec_tiny_rejection();
    proof_codec_tiny_field_rejection();
    proof_codec_integer_text();
}
