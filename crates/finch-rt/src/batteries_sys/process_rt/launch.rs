//! Prepare file actions in the parent. posix_spawn takes the selected path
//! literally, so ENOEXEC cannot trigger an execvp-style shell fallback.

use std::collections::BTreeMap;
use std::ffi::{CString, OsStr, OsString};
use std::fs::{File, OpenOptions};
use std::io;
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use nix::spawn::{PosixSpawnAttr, PosixSpawnFileActions, PosixSpawnFlags, posix_spawn};
use nix::sys::signal::{SigSet, Signal};
use nix::unistd::Pid;
use rustix::fs::{Access, OFlags, access, fcntl_getfl, fcntl_setfl};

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
    // resolve unchanged so posix_spawn can report the actual launch error.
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

fn start(stage: &ParsedStageSpec, actions: &mut PosixSpawnFileActions) -> io::Result<Pid> {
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
    let envp = env
        .into_iter()
        .map(|(mut key, value)| {
            key.push("=");
            key.push(value);
            cstring(key.as_bytes())
        })
        .collect::<io::Result<Vec<_>>>()?;
    let mut attr = PosixSpawnAttr::init()?;
    let mut defaults = SigSet::empty();
    for signal in [Signal::SIGPIPE, Signal::SIGINT, Signal::SIGTERM] {
        defaults.add(signal);
    }
    attr.set_sigdefault(&defaults)?;
    attr.set_sigmask(&SigSet::empty())?;
    let flags = PosixSpawnFlags::POSIX_SPAWN_SETSIGDEF | PosixSpawnFlags::POSIX_SPAWN_SETSIGMASK;
    // On Darwin, pipe creation and setting FD_CLOEXEC are separate calls.
    // A concurrent launch must inherit only the file actions below. A
    // stray writer would keep another child's output open past its exit.
    #[cfg(target_os = "macos")]
    let flags = flags | PosixSpawnFlags::from_bits_retain(libc::POSIX_SPAWN_CLOEXEC_DEFAULT);
    attr.set_flags(flags)?;
    let cwd_c = cstring(cwd.as_os_str().as_bytes())?;
    if stage.cwd.is_some() {
        // SAFETY: nix::PosixSpawnFileActions is repr(transparent) around a
        // live posix_spawn_file_actions_t. The borrow is exclusive, the
        // path is NUL-terminated and both live through posix_spawn.
        // KANI: proof_spawn_directory_action
        unsafe {
            directory_action(
                std::ptr::from_mut(actions).cast(),
                &cwd_c,
                libc::posix_spawn_file_actions_addchdir_np,
            )
            .map_err(io::Error::from_raw_os_error)?;
        }
    }
    Ok(posix_spawn(path.as_path(), actions, &attr, &args, &envp)?)
}

fn nonblocking(file: &File) -> io::Result<()> {
    let flags = fcntl_getfl(file)?;
    fcntl_setfl(file, flags | OFlags::NONBLOCK)?;
    Ok(())
}

fn pipe() -> io::Result<(File, File)> {
    let (r, w) = io::pipe()?;
    Ok((File::from(OwnedFd::from(r)), File::from(OwnedFd::from(w))))
}

/// Keep child source descriptors above 2, including when the parent closed
/// a standard stream. A dup onto itself would leave FD_CLOEXEC in force.
fn above_stdio(file: File) -> io::Result<File> {
    if file.as_raw_fd() > 2 {
        return Ok(file);
    }
    Ok(rustix::io::fcntl_dupfd_cloexec(&file, 3)?.into())
}

/// Darwin's close-by-default spawn needs an explicit source even when
/// a standard stream is inherited. Keep the copy alive until posix_spawn,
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
            let mut actions = PosixSpawnFileActions::init()?;
            let input = next_input.take();
            if let Some(input) = &input {
                actions.add_dup2(input.as_raw_fd(), 0)?;
            }
            let out = if index + 1 == spec.stages.len() {
                output(job, spec.stdout_mode, Target::Stdout)?
            } else {
                let (reader, writer) = pipe()?;
                next_input = Some(above_stdio(reader)?);
                Some(above_stdio(writer)?)
            };
            if let Some(out) = &out {
                actions.add_dup2(out.as_raw_fd(), 1)?;
            }
            let _err = if stage.stderr_mode == STDERR_MODE_MERGE_TO_STDOUT {
                actions.add_dup2(1, 2)?;
                None
            } else {
                let err = output(job, stage.stderr_mode, Target::Stderr(index))?;
                if let Some(err) = &err {
                    actions.add_dup2(err.as_raw_fd(), 2)?;
                }
                err
            };
            start(stage, &mut actions)
        };
        let pid = launch().map_err(|e| Fault::launch(index, e))?;
        // No intervening fallible operation can leave this child unowned.
        job.register(pid);
    }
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
