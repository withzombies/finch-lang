//! Start a child on macOS. `posix_spawn` can't set a limit. If the child needs its
//! own, a fork sets it and then becomes the program, also through `posix_spawn`.
//! That keeps the rule that a child inherits only the listed descriptors.
//!
//! In a call that replaces the process, the system closes the descriptors marked
//! close-on-exec before it runs the file actions. So the fork connects the streams.

use std::io::{self, Read};
use std::os::fd::{AsRawFd, RawFd};

use nix::spawn::{PosixSpawnAttr, PosixSpawnFileActions, PosixSpawnFlags};
use nix::sys::signal::SigSet;
use nix::unistd::Pid;

use super::directory_action;
use super::launch::{
    DEFAULT_SIGNALS, Plan, SignalsBlocked, above_stdio, arrange_child, pipe, pointers, reap,
};

// SAFETY: The declaration in `<spawn.h>`, which the libc crate lacks.
// KANI: proof_open_files_for_child
unsafe extern "C" {
    fn posix_spawn_file_actions_addinherit_np(
        actions: *mut libc::posix_spawn_file_actions_t,
        descriptor: libc::c_int,
    ) -> libc::c_int;
}

/// The lowest descriptor that is not a standard stream.
const LOWEST: RawFd = 3;

/// The arguments of `posix_spawn`, prepared by the parent.
struct Spawn {
    path: *const libc::c_char,
    actions: PosixSpawnFileActions,
    attributes: PosixSpawnAttr,
    args: Vec<*mut libc::c_char>,
    env: Vec<*mut libc::c_char>,
}

impl Spawn {
    /// Returns the error number, or zero.
    ///
    /// # Safety
    /// The strings of the plan behind this value must be live.
    // SAFETY: `start` keeps the plan until the call has returned.
    // KANI: proof_open_files_for_child
    unsafe fn run(&self, pid: *mut libc::pid_t) -> i32 {
        // SAFETY: nix declares both types repr(transparent) around the initialized C
        // objects. The arrays end with null, and their strings are live.
        // KANI: proof_open_files_for_child
        unsafe {
            libc::posix_spawn(
                pid,
                self.path,
                std::ptr::from_ref(&self.actions).cast(),
                std::ptr::from_ref(&self.attributes).cast(),
                self.args.as_ptr(),
                self.env.as_ptr(),
            )
        }
    }
}

/// Everything that the child does before its program, as actions of the system.
fn connect_streams(plan: &Plan) -> io::Result<PosixSpawnFileActions> {
    let mut actions = PosixSpawnFileActions::init()?;
    for (target, source) in (0..).zip(plan.streams) {
        if let Some(source) = source {
            actions.add_dup2(source, target)?;
        }
    }
    if let Some(cwd) = &plan.cwd {
        // SAFETY: nix::PosixSpawnFileActions is repr(transparent) around a
        // live posix_spawn_file_actions_t. The borrow is exclusive, the
        // path is NUL-terminated and both live through posix_spawn.
        // KANI: proof_spawn_directory_action
        unsafe {
            directory_action(
                std::ptr::from_mut(&mut actions).cast(),
                cwd,
                libc::posix_spawn_file_actions_addchdir_np,
            )
            .map_err(io::Error::from_raw_os_error)?;
        }
    }
    Ok(actions)
}

/// The child has connected these streams itself. Only they reach the program.
fn keep_streams(plan: &Plan) -> io::Result<PosixSpawnFileActions> {
    let mut actions = PosixSpawnFileActions::init()?;
    for (target, source) in (0..).zip(plan.streams) {
        if source.is_none() {
            continue;
        }
        // SAFETY: nix::PosixSpawnFileActions is repr(transparent) around a
        // live posix_spawn_file_actions_t, and the borrow is exclusive.
        // KANI: proof_open_files_for_child
        let error = unsafe {
            posix_spawn_file_actions_addinherit_np(std::ptr::from_mut(&mut actions).cast(), target)
        };
        if error != 0 {
            return Err(io::Error::from_raw_os_error(error));
        }
    }
    Ok(actions)
}

pub(super) fn start(plan: &Plan) -> io::Result<Pid> {
    let replace = plan.open_files.is_some();
    let actions = if replace {
        keep_streams(plan)?
    } else {
        connect_streams(plan)?
    };
    let mut attributes = PosixSpawnAttr::init()?;
    attributes.set_sigdefault(&DEFAULT_SIGNALS.into_iter().collect())?;
    attributes.set_sigmask(&SigSet::empty())?;
    // Pipe creation and setting FD_CLOEXEC are separate calls here. A
    // concurrent launch must inherit only the file actions above. A
    // stray writer would keep another child's output open past its exit.
    let mut flags = PosixSpawnFlags::POSIX_SPAWN_SETSIGDEF
        | PosixSpawnFlags::POSIX_SPAWN_SETSIGMASK
        | PosixSpawnFlags::from_bits_retain(libc::POSIX_SPAWN_CLOEXEC_DEFAULT);
    if replace {
        // Replace the calling process, like `execve`.
        flags |= PosixSpawnFlags::from_bits_retain(libc::POSIX_SPAWN_SETEXEC);
    }
    attributes.set_flags(flags)?;
    let spawn = Spawn {
        path: plan.path.as_ptr(),
        actions,
        attributes,
        args: pointers(&plan.args),
        env: pointers(&plan.env),
    };
    if replace {
        return fork(&spawn, plan);
    }
    let mut pid = 0;
    // SAFETY: `plan` owns the strings and outlives this call.
    // KANI: proof_open_files_for_child
    match unsafe { spawn.run(&mut pid) } {
        0 => Ok(Pid::from_raw(pid)),
        error => Err(io::Error::from_raw_os_error(error)),
    }
}

fn fork(spawn: &Spawn, plan: &Plan) -> io::Result<Pid> {
    // The new program closes the writer. An error arrives through it before that.
    let (mut reader, writer) = pipe()?;
    let writer = above_stdio(writer)?;
    #[cfg(test)]
    super::held_tests::reached(super::held_tests::Moment::Report);
    let blocked = SignalsBlocked::new()?;
    // SAFETY: The child has only this thread, and another one can have held any lock.
    // It calls `in_child`, which allocates nothing and never returns.
    // KANI: proof_open_files_for_child
    let pid = match unsafe { libc::fork() } {
        -1 => return Err(io::Error::last_os_error()),
        // SAFETY: This is the child, with a copy of all live values.
        // KANI: proof_open_files_for_child
        0 => unsafe { in_child(spawn, plan, writer.as_raw_fd()) },
        pid => Pid::from_raw(pid),
    };
    drop(blocked);
    drop(writer);
    let mut error = [0; 4];
    match reader.read_exact(&mut error) {
        Ok(()) => {
            reap(pid);
            Err(io::Error::from_raw_os_error(i32::from_ne_bytes(error)))
        }
        Err(_) => Ok(pid),
    }
}

/// Only system calls, no memory allocation and no lock.
///
/// # Safety
/// Call this in a forked child, with the same promise as for [`Spawn::run`].
// SAFETY: `fork` is the only caller.
// KANI: proof_open_files_for_child
unsafe fn in_child(spawn: &Spawn, plan: &Plan, mut report: RawFd) -> ! {
    // SAFETY: This is the child. The caller keeps the strings. With SETEXEC the call
    // returns only after a failure and ignores the pointer for the process number.
    // `_exit` runs none of the parent's cleanup.
    // KANI: proof_open_files_for_child
    unsafe {
        let error = match arrange_child(plan) {
            Ok(()) => {
                // The system closes the descriptors one after another, from the highest
                // to the lowest. The parent takes the end of `report` as the sign that
                // the child has closed all, so `report` gets the lowest number. The
                // descriptor that had it would be closed in any case.
                if report > LOWEST && libc::dup2(report, LOWEST) == LOWEST {
                    libc::close(report);
                    report = LOWEST;
                }
                spawn.run(std::ptr::null_mut())
            }
            Err(error) => error.raw_os_error().unwrap_or(libc::EIO),
        };
        libc::write(
            report,
            std::ptr::from_ref(&error).cast(),
            size_of_val(&error),
        );
        libc::_exit(127)
    }
}
