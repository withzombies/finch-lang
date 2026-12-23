//! Start a child on Linux. `posix_spawn` can't set a limit, so this does the same as
//! `posix_spawn` in glibc, with that one step more. The child shares the memory of
//! the parent, and the calling thread waits until the child runs its program. So a
//! start copies no page tables, and the child can leave its error in memory.

use std::io;
use std::mem::MaybeUninit;

use nix::unistd::Pid;

use super::launch::{DEFAULT_SIGNALS, Plan, SignalsBlocked, arrange_child, pointers, reap};

/// Far more than the few calls of the child need, also in a debug build. Only the
/// pages that it touches use memory.
const STACK: usize = 256 * 1024;

struct Child<'a> {
    plan: &'a Plan,
    args: Vec<*mut libc::c_char>,
    env: Vec<*mut libc::c_char>,
    error: i32,
}

pub(super) fn start(plan: &Plan) -> io::Result<Pid> {
    let mut child = Child {
        plan,
        args: pointers(&plan.args),
        env: pointers(&plan.env),
        error: 0,
    };
    let mut stack = Vec::<MaybeUninit<u128>>::with_capacity(STACK / size_of::<u128>());
    let top = stack.spare_capacity_mut().as_mut_ptr_range().end;
    let blocked = SignalsBlocked::new()?;
    // SAFETY: The stack grows down from its aligned end. CLONE_VFORK stops this thread
    // until the child has a new program or has ended, so the child alone uses the stack
    // and `child` until then, and both outlive it. No signal handler can run there.
    // KANI: proof_open_files_for_child
    let pid = unsafe {
        libc::clone(
            in_child,
            top.cast(),
            libc::CLONE_VM | libc::CLONE_VFORK | libc::SIGCHLD,
            std::ptr::from_mut(&mut child).cast(),
        )
    };
    if pid < 0 {
        return Err(io::Error::last_os_error());
    }
    drop(blocked);
    let pid = Pid::from_raw(pid);
    if child.error != 0 {
        reap(pid);
        return Err(io::Error::from_raw_os_error(child.error));
    }
    Ok(pid)
}

extern "C" fn in_child(child: *mut libc::c_void) -> libc::c_int {
    // SAFETY: `start` passes its own `Child` and waits, so this is the only reference.
    // KANI: proof_open_files_for_child
    let child = unsafe { &mut *child.cast::<Child<'_>>() };
    child.error = become_program(child).raw_os_error().unwrap_or(libc::EIO);
    // SAFETY: `_exit` runs none of the parent's cleanup.
    // KANI: proof_open_files_for_child
    unsafe { libc::_exit(127) }
}

/// Only system calls, no memory allocation and no lock: another thread of the parent
/// can hold any lock. Returns only after a failure.
fn become_program(child: &Child<'_>) -> io::Error {
    let plan = child.plan;
    reset_signals();
    // SAFETY: This is the child, which has its own descriptors and directory.
    // KANI: proof_open_files_for_child
    if let Err(error) = unsafe { arrange_child(plan) } {
        return error;
    }
    // SAFETY: The plan owns all strings, and both arrays end with null. The mask is
    // initialized before its use.
    // KANI: proof_open_files_for_child
    unsafe {
        if plan
            .cwd
            .as_ref()
            .is_some_and(|dir| libc::chdir(dir.as_ptr()) != 0)
        {
            return io::Error::last_os_error();
        }
        let mut none = MaybeUninit::uninit();
        libc::sigemptyset(none.as_mut_ptr());
        libc::sigprocmask(libc::SIG_SETMASK, none.as_ptr(), std::ptr::null_mut());
        libc::execve(
            plan.path.as_ptr(),
            child.args.as_ptr().cast(),
            child.env.as_ptr().cast(),
        );
    }
    io::Error::last_os_error()
}

/// A handler of the parent must not run in the child when it unblocks the signals.
/// A signal that the parent ignores stays ignored, except for the listed ones.
fn reset_signals() {
    for signal in 1..=libc::SIGRTMAX() {
        let mut action = MaybeUninit::<libc::sigaction>::zeroed();
        // SAFETY: Both calls get a live action or null. Zeros are a valid action, the
        // default one. The C library refuses a few numbers, and then nothing changes.
        // The child has its own table of handlers.
        // KANI: proof_open_files_for_child
        unsafe {
            if libc::sigaction(signal, std::ptr::null(), action.as_mut_ptr()) != 0 {
                continue;
            }
            let handler = action.assume_init_ref().sa_sigaction;
            let reset = DEFAULT_SIGNALS.iter().any(|&s| s as libc::c_int == signal);
            if reset || !matches!(handler, libc::SIG_DFL | libc::SIG_IGN) {
                let default = MaybeUninit::<libc::sigaction>::zeroed();
                libc::sigaction(signal, default.as_ptr(), std::ptr::null_mut());
            }
        }
    }
}
