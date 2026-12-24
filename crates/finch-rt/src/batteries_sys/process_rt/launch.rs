//! Prepare everything that a child needs in the parent. The system takes the
//! selected path literally, so ENOEXEC cannot trigger an execvp-style shell fallback.

use std::collections::BTreeMap;
use std::ffi::{CString, OsStr, OsString};
use std::fs::{File, OpenOptions};
use std::io;
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use nix::sys::signal::{SigSet, SigmaskHow, Signal};
use nix::unistd::Pid;
use rustix::fs::{Access, OFlags, access, fcntl_getfl, fcntl_setfl};
use rustix::process::{Resource, Rlimit, setrlimit};

use super::owner::{Job, Pipe, Target};
use super::*;

fn executable(name: &Path) -> Result<(), io::ErrorKind> {
    if !name.is_file() {
        return Err(io::ErrorKind::NotFound);
    }
    access(name, Access::EXEC_OK).map_err(|_| io::ErrorKind::PermissionDenied)
}

fn resolve(name: &str, cwd: &Path, path: Option<&OsStr>) -> io::Result<PathBuf> {
    if name.is_empty() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    if name.contains('/') {
        return Ok(cwd.join(name));
    }
    let search = path.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            "no PATH in child environment, use an explicit program path",
        )
    })?;
    let mut denied = false;
    for part in std::env::split_paths(search) {
        let candidate = cwd.join(&part).join(name);
        if let Err(reason) = executable(&candidate) {
            denied |= reason == io::ErrorKind::PermissionDenied;
            continue;
        }
        if !part.is_absolute() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "relative PATH match refused, select ./tool explicitly",
            ));
        }
        return Ok(candidate);
    }
    Err(if denied {
        io::ErrorKind::PermissionDenied
    } else {
        io::ErrorKind::NotFound
    }
    .into())
}

pub(super) fn which(name: &str) -> Option<String> {
    let cwd = std::env::current_dir().ok()?;
    let found = resolve(name, &cwd, std::env::var_os("PATH").as_deref()).ok()?;
    // PATH matches have already been checked. Explicit paths pass through
    // resolve unchanged so the launch itself can report the actual error.
    if name.contains('/') {
        executable(&found).ok()?;
    }
    found.to_str().map(str::to_owned)
}

fn cstring(value: &[u8]) -> io::Result<CString> {
    CString::new(value).map_err(|_| io::ErrorKind::InvalidInput.into())
}

fn environment(stage: &ParsedStageSpec) -> BTreeMap<OsString, OsString> {
    let mut env = if stage.clear_env {
        BTreeMap::new()
    } else {
        std::env::vars_os().collect()
    };
    for key in &stage.env_remove {
        env.remove(OsStr::new(key));
    }
    for (key, value) in &stage.env_set {
        env.insert(key.into(), value.into());
    }
    env
}

/// A child process, ready to start. After a fork, the child must not allocate.
pub(super) struct Plan {
    pub(super) path: CString,
    pub(super) args: Vec<CString>,
    pub(super) env: Vec<CString>,
    /// `None` keeps the directory of the parent.
    pub(super) cwd: Option<CString>,
    /// The sources of the standard streams, copied in this order. Each is above 2,
    /// or 1 if the errors go where the output goes. `None` changes nothing.
    pub(super) streams: [Option<RawFd>; 3],
    /// The limit for open files that this program had before it raised its own.
    pub(super) open_files: Option<Rlimit>,
    #[cfg(test)]
    pub(super) stop: Option<super::held_tests::Stop>,
}

/// The signals that the runtime handles or ignores, but a child must not.
pub(super) const DEFAULT_SIGNALS: [Signal; 3] = [Signal::SIGPIPE, Signal::SIGINT, Signal::SIGTERM];

fn plan(stage: &ParsedStageSpec, streams: [Option<RawFd>; 3]) -> io::Result<Plan> {
    let cwd = std::env::current_dir()?;
    let cwd = stage.cwd.as_ref().map_or(cwd.clone(), |dir| cwd.join(dir));
    let env = environment(stage);
    let path = resolve(
        &stage.program,
        &cwd,
        env.get(OsStr::new("PATH")).map(OsString::as_os_str),
    )?;
    let args = std::iter::once(&stage.program)
        .chain(stage.args.iter())
        .map(|s| cstring(s.as_bytes()))
        .collect::<io::Result<Vec<_>>>()?;
    let env = env
        .into_iter()
        .map(|(mut key, value)| {
            key.push("=");
            key.push(value);
            cstring(key.as_bytes())
        })
        .collect::<io::Result<Vec<_>>>()?;
    let cwd = stage
        .cwd
        .as_ref()
        .map(|_| cstring(cwd.as_os_str().as_bytes()));
    Ok(Plan {
        path: cstring(path.as_os_str().as_bytes())?,
        args,
        env,
        cwd: cwd.transpose()?,
        streams,
        open_files: crate::sched::open_files::limit_for_child(),
        #[cfg(test)]
        stop: super::held_tests::stop(),
    })
}

/// Give the child its limit, streams and directory. Only system calls, no memory
/// allocation and no lock: another thread of the parent can hold any lock.
///
/// # Safety
/// Call this only in a new child process, because it replaces the standard streams.
// SAFETY: Both callers have just started such a child.
// KANI: proof_open_files_for_child
pub(super) unsafe fn arrange_child(plan: &Plan) -> io::Result<()> {
    #[cfg(test)]
    if let Some(stop) = &plan.stop {
        stop.wait();
    }
    if let Some(limit) = plan.open_files {
        // Going down to a limit that this program had before can't fail.
        let _ = setrlimit(Resource::Nofile, limit);
    }
    for (target, source) in (0..).zip(plan.streams) {
        // SAFETY: `dup2` takes any numbers, and the caller allows new streams.
        // KANI: proof_open_files_for_child
        if source.is_some_and(|source| unsafe { libc::dup2(source, target) } < 0) {
            return Err(io::Error::last_os_error());
        }
    }
    match &plan.cwd {
        Some(directory) => Ok(rustix::process::chdir(directory.as_c_str())?),
        None => Ok(()),
    }
}

/// The array of pointers that `execve` expects. It is valid as long as `strings`.
pub(super) fn pointers(strings: &[CString]) -> Vec<*mut libc::c_char> {
    let each = strings.iter().map(|s| s.as_ptr().cast_mut());
    each.chain([std::ptr::null_mut()]).collect()
}

/// Until the child has a new program, a signal must not run a handler of this one
/// there. The child inherits the blocked signals of the thread that starts it.
pub(super) struct SignalsBlocked(SigSet);

impl SignalsBlocked {
    pub(super) fn new() -> io::Result<Self> {
        let before = SigSet::all().thread_swap_mask(SigmaskHow::SIG_SETMASK)?;
        Ok(Self(before))
    }
}

impl Drop for SignalsBlocked {
    fn drop(&mut self) {
        // This can fail only for an invalid argument.
        let _ = self.0.thread_set_mask();
    }
}

/// Collect a child that could not run its program.
pub(super) fn reap(pid: Pid) {
    use rustix::process::{WaitOptions, waitpid};
    let pid = rustix::process::Pid::from_raw(pid.as_raw());
    while matches!(
        waitpid(pid, WaitOptions::empty()),
        Err(rustix::io::Errno::INTR)
    ) {}
}

fn nonblocking(file: &File) -> io::Result<()> {
    let flags = fcntl_getfl(file)?;
    fcntl_setfl(file, flags | OFlags::NONBLOCK)?;
    Ok(())
}

pub(super) fn pipe() -> io::Result<(File, File)> {
    let (r, w) = io::pipe()?;
    Ok((File::from(OwnedFd::from(r)), File::from(OwnedFd::from(w))))
}

/// Keep child source descriptors above 2, including when the parent closed
/// a standard stream. A dup onto itself would leave FD_CLOEXEC in force.
pub(super) fn above_stdio(file: File) -> io::Result<File> {
    if file.as_raw_fd() > 2 {
        return Ok(file);
    }
    Ok(rustix::io::fcntl_dupfd_cloexec(&file, 3)?.into())
}

/// Darwin's close-by-default spawn needs an explicit source even when
/// a standard stream is inherited. Keep the copy alive until the child runs,
/// just like a piped stream. A closed descriptor stays closed, including
/// when a temporary file in this pipeline has reused its number.
#[cfg(target_os = "macos")]
fn inherited(fd: impl std::os::fd::AsFd) -> io::Result<Option<File>> {
    use rustix::io::{Errno, FdFlags, fcntl_dupfd_cloexec, fcntl_getfd};
    match fcntl_getfd(&fd) {
        Err(Errno::BADF) => Ok(None),
        Err(e) => Err(e.into()),
        Ok(flags) if flags.contains(FdFlags::CLOEXEC) => Ok(None),
        Ok(_) => Ok(Some(fcntl_dupfd_cloexec(fd, 3)?.into())),
    }
}

fn output(job: &mut Job, mode: u8, target: Target) -> io::Result<Option<File>> {
    match mode {
        #[cfg(target_os = "macos")]
        STDOUT_MODE_INHERIT => match target {
            Target::Stdout => inherited(io::stdout()),
            Target::Stderr(_) => inherited(io::stderr()),
        },
        #[cfg(not(target_os = "macos"))]
        STDOUT_MODE_INHERIT => Ok(None),
        STDOUT_MODE_NULL => Ok(Some(above_stdio(
            OpenOptions::new().write(true).open("/dev/null")?,
        )?)),
        STDOUT_MODE_PIPED => {
            let (reader, writer) = pipe()?;
            nonblocking(&reader)?;
            job.pipes.push(Pipe { reader, target });
            Ok(Some(above_stdio(writer)?))
        }
        _ => Err(io::ErrorKind::InvalidInput.into()),
    }
}

pub(super) fn pipeline(job: &mut Job, spec: &ParsedProcessSpec) -> Result<(), Fault> {
    let mut next_input = match spec.stdin_mode {
        STDIN_MODE_NULL => Some(above_stdio(File::open("/dev/null")?)?),
        #[cfg(target_os = "macos")]
        STDIN_MODE_INHERIT => inherited(io::stdin())?,
        #[cfg(not(target_os = "macos"))]
        STDIN_MODE_INHERIT => None,
        STDIN_MODE_PIPED | STDIN_MODE_INTERACTIVE => {
            let (reader, writer) = pipe()?;
            nonblocking(&writer)?;
            job.input = Some(writer);
            Some(above_stdio(reader)?)
        }
        _ => return Err(io::ErrorKind::InvalidInput.into()),
    };
    for (index, stage) in spec.stages.iter().enumerate() {
        job.check()?;
        let mut launch = || -> io::Result<Pid> {
            let input = next_input.take();
            let out = if index + 1 == spec.stages.len() {
                output(job, spec.stdout_mode, Target::Stdout)?
            } else {
                let (reader, writer) = pipe()?;
                next_input = Some(above_stdio(reader)?);
                Some(above_stdio(writer)?)
            };
            let merge = stage.stderr_mode == STDERR_MODE_MERGE_TO_STDOUT;
            let err = if merge {
                None
            } else {
                output(job, stage.stderr_mode, Target::Stderr(index))?
            };
            let number = |file: &Option<File>| file.as_ref().map(AsRawFd::as_raw_fd);
            let errors = if merge { Some(1) } else { number(&err) };
            let plan = plan(stage, [number(&input), number(&out), errors])?;
            #[cfg(test)]
            super::held_tests::reached(super::held_tests::Moment::Pipes);
            let _starting = super::starting::Starting::new();
            super::start::start(&plan)
        };
        let pid = launch().map_err(|e| Fault::launch(index, e))?;
        // No intervening fallible operation can leave this child unowned.
        job.register(pid);
    }
    // This program has closed the children's ends of all pipes.
    job.launched = super::starting::next();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn path_search_distinguishes_missing_directories_and_nonexecutable_files() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let missing = root.join("missing");
        let folder = root.join("folder");
        let denied = root.join("denied");
        let valid = root.join("valid");
        std::fs::create_dir_all(folder.join("tool")).unwrap();
        std::fs::create_dir(&denied).unwrap();
        std::fs::write(denied.join("tool"), b"plain text").unwrap();
        std::fs::create_dir(&valid).unwrap();
        symlink("/bin/sh", valid.join("tool")).unwrap();
        let find = |dirs: &[&Path]| {
            let path = std::env::join_paths(dirs).unwrap();
            resolve("tool", root, Some(&path)).map_err(|e| e.kind())
        };
        assert_eq!(find(&[&missing, &folder]), Err(io::ErrorKind::NotFound));
        assert_eq!(
            find(&[&denied, &folder, &missing]),
            Err(io::ErrorKind::PermissionDenied)
        );
        assert_eq!(find(&[&denied, &valid]), Ok(valid.join("tool")));
        assert_eq!(which(denied.join("tool").to_str().unwrap()), None);
        let path = valid.join("tool");
        assert_eq!(which(path.to_str().unwrap()).as_deref(), path.to_str());
    }
}
