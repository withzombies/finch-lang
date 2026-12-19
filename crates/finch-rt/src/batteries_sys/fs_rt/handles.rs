//! File operations that must keep using the same open objects after validation.

use std::fs::File;
#[cfg(not(any(miri, kani)))]
use std::fs::OpenOptions;
use std::io::{self, Read, Write};
#[cfg(not(any(miri, kani)))]
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
#[cfg(not(any(miri, kani)))]
use std::path::Path;

#[cfg(not(any(miri, kani)))]
use super::distinct_files;

pub(super) fn check_cancel() -> io::Result<()> {
    if crate::scope::deadline::current().is_some_and(|limit| std::time::Instant::now() >= limit) {
        return Err(io::ErrorKind::TimedOut.into());
    }
    if crate::sched::worker::current_task().is_some_and(|task| task.park.is_cancel_active()) {
        return Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "operation cancelled",
        ));
    }
    Ok(())
}

pub(super) fn finish(file: File) -> io::Result<()> {
    // Consume the descriptor exactly once. A failed close must not be
    // retried, because the descriptor number may already have been reused.
    nix::unistd::close(file).map_err(io::Error::from)
}

/// Bounded transfers allow cancellation even for multi-gigabyte files.
/// The scratch buffer stays off the green thread's fixed stack.
pub(super) fn transfer(input: &mut impl Read, output: &mut impl Write) -> io::Result<u64> {
    let mut buffer = vec![0u8; 64 * 1024];
    let mut total = 0_u64;
    loop {
        check_cancel()?;
        let n = match input.read(&mut buffer) {
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            result => result?,
        };
        if n == 0 {
            output.flush()?;
            return Ok(total);
        }
        output.write_all(&buffer[..n])?;
        total = total
            .checked_add(n as u64)
            .ok_or_else(|| io::Error::other("copy byte count overflow"))?;
    }
}

#[cfg(not(any(miri, kani)))]
fn regular(file: &File) -> io::Result<std::fs::Metadata> {
    let meta = file.metadata()?;
    if meta.is_dir() {
        Err(io::Error::from(io::ErrorKind::IsADirectory))
    } else if !meta.is_file() {
        Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected a regular file",
        ))
    } else {
        Ok(meta)
    }
}

#[cfg(not(any(miri, kani)))]
pub(super) fn copy_file(
    source: impl AsRef<Path>,
    destination: impl AsRef<Path>,
) -> io::Result<u64> {
    check_cancel()?;
    let mut input = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(source)?;
    let src = regular(&input)?;
    check_cancel()?;
    let mut output = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NONBLOCK)
        .open(destination)?;
    let dst = regular(&output)?;
    if !distinct_files((src.dev(), src.ino()), (dst.dev(), dst.ino())) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "source and destination identify the same file",
        ));
    }
    check_cancel()?;
    output.set_len(0)?;
    let copied = transfer(&mut input, &mut output)?;
    output.set_permissions(src.permissions())?;
    finish(output)?;
    Ok(copied)
}
