//! Typed Finch services use the same owned slots and closure thunks as streams.
//! Only the owner ever sees the state. Replies and factory errors cross tasks
//! after promotion and retain their release hooks until a client takes them.

use super::{
    RawState, RtScope, RtService, ServiceCallError, ServiceError, StartupError,
    service_error_kind_code, service_ref, write_opt_u8,
};
use crate::collections::array::ElemOps;
use crate::stream::elem_box::{ElemBox, read_ops};
use crate::stream::thunk::{Cancelled, Closure};
use finch_abi::{CallStatus, RtNullaryThunk, RtUnaryThunk, status::SERVICE_FACTORY_ERROR};

/// Move the active field out of a fully initialized Finch `Result<State, E>`.
///
/// # Safety
/// The result owns a valid tagged enum. Its payload begins at `offset`, with
/// the compiler-provided layout for the active case. The tag is a u32 at 0.
// SAFETY: Only the factory entry point and its proof provide these layouts.
// KANI: proof_service_outcome_buffer_and_out_ptr_bounds
pub(crate) unsafe fn take_factory_payload(
    mut result: ElemBox,
    offset: usize,
    state: ElemOps,
    error: ElemOps,
) -> Result<ElemBox, ElemBox> {
    // SAFETY: Both variants have a u32 tag and the active payload is in bounds.
    // KANI: proof_service_outcome_buffer_and_out_ptr_bounds
    let (ok, value) = unsafe {
        let ptr = result.as_ptr();
        let ok = ptr.cast::<u32>().read_unaligned() == 0;
        let value = ElemBox::from_owned(ptr.add(offset), if ok { state } else { error });
        (ok, value)
    };
    result.forget_value();
    if ok { Ok(value) } else { Err(value) }
}

/// Start a scoped owner. Zero in `out_err_kind` selects an initialization
/// error. A nonzero code identifies a failure of the service itself.
///
/// # Safety
/// The caller borrows live handles for the entire call. The factory consumes
/// a shared environment claim per invocation and returns a valid tagged
/// result described by the three descriptors and payload offset. The caller
/// transfers one shared environment claim, possibly null. Non-null outputs
/// are writable for one code and one error payload respectively.
// SAFETY: Generated service startup calls supply matching descriptors.
// KANI: proof_service_outcome_buffer_and_out_ptr_bounds
#[runtime(parks)]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_service_serve_closure(
    service: *mut RtService,
    scope: *mut RtScope,
    factory: RtNullaryThunk,
    env: *mut u8,
    result_ops: *const ElemOps,
    payload_offset: usize,
    state_ops: *const ElemOps,
    error_ops: *const ElemOps,
    out_err_kind: *mut u8,
    out_err_buf: *mut u8,
) -> u8 {
    // SAFETY: Caller transfers the capture even if startup is rejected.
    // KANI: proof_service_raw_state_and_owned_env_lifecycle
    let factory = unsafe { Closure::from_owned(factory as *const (), env) };
    let outcome = if service.is_null() || scope.is_null() {
        Err(StartupError::Service(ServiceError::Unavailable))
    } else {
        // SAFETY: Both handles and the layout descriptors are live for this call.
        // KANI: proof_service_c_abi_null_and_lifecycle_guards
        let (owner, scope, result, state, error) = unsafe {
            (
                service_ref(service),
                &(*scope).scope,
                read_ops(result_ops, "service factory result"),
                read_ops(state_ops, "service state"),
                read_ops(error_ops, "service factory error"),
            )
        };
        owner.serve(scope, move || {
            let value = factory.call0(result).map_err(|Cancelled| None)?;
            // SAFETY: The thunk initialized the entire tagged result on success.
            // KANI: proof_service_outcome_buffer_and_out_ptr_bounds
            unsafe { take_factory_payload(value, payload_offset, state, error) }
                .map(RawState::Finch)
                .map_err(|mut failure| {
                    failure.promote();
                    Some(failure)
                })
        })
    };
    let code = match outcome {
        Ok(()) => return CallStatus::Ok.as_u8(),
        // A scope interruption closes admission too. Preserve cancellation
        // as control flow so the caller cannot run past the interrupted wait.
        Err(StartupError::Service(ServiceError::Closed))
            if super::scheduler_hooks().check_interruption().is_some() =>
        {
            return CallStatus::Cancel.as_u8();
        }
        Err(StartupError::Service(err)) => service_error_kind_code(err),
        Err(StartupError::Initialization(None)) => return CallStatus::Cancel.as_u8(),
        Err(StartupError::Initialization(Some(error))) => {
            if !out_err_buf.is_null() {
                // SAFETY: The client is still waiting and supplied one error slot.
                // KANI: proof_service_outcome_buffer_and_out_ptr_bounds
                unsafe { error.move_into(out_err_buf) };
            }
            SERVICE_FACTORY_ERROR
        }
    };
    // SAFETY: Output is null or a writable byte.
    // KANI: proof_service_outcome_buffer_and_out_ptr_bounds
    unsafe { write_opt_u8(out_err_kind, code) };
    CallStatus::Err.as_u8()
}

/// Submit one request. No caller-stack pointer is captured by the owner job.
///
/// # Safety
/// The caller borrows a live typed service (or null) and transfers a shared
/// environment claim or null. The thunk consumes an owned state slot and
/// returns a value described by `reply_ops`. Non-null outputs are writable
/// for one reply and one error code respectively.
// SAFETY: The compiler generates a slot thunk specialized to the service state.
// KANI: proof_service_outcome_buffer_and_out_ptr_bounds
#[runtime(parks)]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_service_call_closure(
    service: *mut RtService,
    work: RtUnaryThunk,
    env: *mut u8,
    reply_ops: *const ElemOps,
    reply_buf: *mut u8,
    out_err_kind: *mut u8,
) -> u8 {
    // SAFETY: Caller transfers the capture even for rejected calls.
    // KANI: proof_service_raw_state_and_owned_env_lifecycle
    let work = unsafe { Closure::from_owned(work as *const (), env) };
    let outcome = if service.is_null() {
        Err(ServiceCallError::Service(ServiceError::Unavailable))
    } else {
        // SAFETY: Caller keeps the service and reply descriptor alive.
        // KANI: proof_service_c_abi_null_and_lifecycle_guards
        let (owner, ops) = unsafe { (service_ref(service), read_ops(reply_ops, "service reply")) };
        owner.call(move |state| {
            let RawState::Finch(value) = state else {
                return Err(Cancelled);
            };
            let mut reply = work.call1(value.clone_value(), ops)?;
            reply.promote();
            Ok(reply)
        })
    };
    match outcome {
        Ok(Ok(reply)) => {
            if !reply_buf.is_null() {
                // SAFETY: Only the waiting client touches its own reply slot.
                // KANI: proof_service_outcome_buffer_and_out_ptr_bounds
                unsafe { reply.move_into(reply_buf) };
            }
            CallStatus::Ok.as_u8()
        }
        Err(ServiceCallError::Service(err)) => {
            // SAFETY: Output is null or a writable byte.
            // KANI: proof_service_outcome_buffer_and_out_ptr_bounds
            unsafe { write_opt_u8(out_err_kind, service_error_kind_code(err)) };
            CallStatus::Err.as_u8()
        }
        Ok(Err(Cancelled)) | Err(ServiceCallError::Interrupted(_)) => CallStatus::Cancel.as_u8(),
    }
}
