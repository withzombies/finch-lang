//! The files that a build keeps for the next one. Each of them is whole or
//! absent, and one command at a time changes those of one product.

use std::fs::{self, File, TryLockError};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use finchc::DriverError;
use finchc::driver::unique_name;
use serde::{Serialize, de::DeserializeOwned};

use super::BuildError;

pub(super) fn write_json_atomic<T: Serialize>(path: &Path, value: &T) -> Result<(), BuildError> {
    write_bytes_atomic(path, &to_json(path, value)?)
}

pub(super) fn write_bytes_atomic(path: &Path, bytes: &[u8]) -> Result<(), BuildError> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)
        .map_err(DriverError::io("create output parent directory", parent))?;

    let staged_path = parent.join(unique_name(".finch-tmp"));
    fs::write(&staged_path, bytes)
        .map_err(DriverError::io("write temporary file", &staged_path))?;
    if let Err(source) = fs::rename(&staged_path, path) {
        let _ = fs::remove_file(&staged_path);
        return Err(DriverError::io("install output file", path)(source).into());
    }
    Ok(())
}

fn to_json<T: Serialize>(path: &Path, value: &T) -> Result<Vec<u8>, BuildError> {
    serde_json::to_vec_pretty(value).map_err(|err| BuildError::Serialize {
        path: path.to_path_buf(),
        message: err.to_string(),
    })
}

/// Write `value` below a line with its hash.
pub(super) fn write_record<T: Serialize>(path: &Path, value: &T) -> Result<(), BuildError> {
    let json = to_json(path, value)?;
    let hash = blake3::hash(&json).to_hex();
    write_bytes_atomic(path, &[hash.as_bytes(), b"\n", &json].concat())
}

/// What [`write_record`] wrote, or none if a byte of it differs.
pub(super) fn read_record<T: DeserializeOwned>(path: &Path) -> Option<T> {
    let bytes = fs::read(path).ok()?;
    let end = bytes.iter().position(|&byte| byte == b'\n')?;
    let (hash, json) = (&bytes[..end], &bytes[end + 1..]);
    if hash != blake3::hash(json).to_hex().as_bytes() {
        return None;
    }
    serde_json::from_slice(json).ok()
}

/// Wait until no other command builds `name`, and keep others away until the
/// result is dropped. The system lets go of it when a command ends in any way.
/// Hold at most one at a time, so that two commands never wait for each other.
pub(super) fn lock(deps_dir: &Path, name: &str) -> Result<File, BuildError> {
    let (path, file) = open_lock(deps_dir, name)?;
    if !is_locked(&path, file.try_lock())? {
        eprintln!("     Waiting for another command that builds `{name}`");
        file.lock().map_err(DriverError::io("lock", &path))?;
    }
    Ok(file)
}

/// Keep commands that build `name` away, or none if one of them is at work.
/// Several commands can hold this at the same time.
pub(super) fn lock_to_look(deps_dir: &Path, name: &str) -> Result<Option<File>, BuildError> {
    let (path, file) = open_lock(deps_dir, name)?;
    Ok(is_locked(&path, file.try_lock_shared())?.then_some(file))
}

fn open_lock(deps_dir: &Path, name: &str) -> Result<(PathBuf, File), BuildError> {
    let path = deps_dir.join(format!("{name}.lock"));
    fs::create_dir_all(deps_dir).map_err(DriverError::io("create deps directory", deps_dir))?;
    // The file stays. Without it, two commands could lock two files of this name.
    let mut options = File::options();
    let options = options.create(true).truncate(false).write(true);
    let file = options
        .open(&path)
        .map_err(DriverError::io("open", &path))?;
    Ok((path, file))
}

fn is_locked(path: &Path, tried: Result<(), TryLockError>) -> Result<bool, BuildError> {
    match tried {
        Ok(()) => Ok(true),
        Err(TryLockError::WouldBlock) => Ok(false),
        // Some network file systems have no locks.
        Err(TryLockError::Error(error)) if error.kind() == ErrorKind::Unsupported => Ok(true),
        Err(TryLockError::Error(error)) => Err(DriverError::io("lock", path)(error).into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_damaged_record_is_no_record() {
        let dir = tempfile::TempDir::new().expect("folder");
        let path = dir.path().join("deps/birds.json");
        assert_eq!(read_record::<Vec<String>>(&path), None);
        let value = vec!["wren".to_owned(), "robin".to_owned()];
        write_record(&path, &value).expect("write");
        assert_eq!(read_record(&path), Some(value));

        let whole = fs::read(&path).expect("read");
        for length in 0..whole.len() {
            fs::write(&path, &whole[..length]).expect("cut off");
            assert_eq!(read_record::<Vec<String>>(&path), None, "{length} bytes");
        }
        for index in 0..whole.len() {
            let mut other = whole.clone();
            other[index] ^= 1;
            fs::write(&path, &other).expect("damage");
            assert_eq!(read_record::<Vec<String>>(&path), None, "byte {index}");
        }
    }
}
