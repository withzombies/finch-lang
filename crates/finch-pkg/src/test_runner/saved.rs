//! The files in `tests/failures/` of a package: `SUITE/TEST-N.txt`. `finch fuzz`
//! writes them, and each run of the suite has one more case for each of them.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use finch_abi::draws::Choice;
use finchc::DriverError;
use finchc::testing::TestCase;
use finchc::testing::saved::{SavedFailure, text};

use super::Suite;
use crate::linker::BuildError;

/// From the folder of the package.
const FOLDER: &str = "tests/failures";

/// The folder of a suite. An integration test can have the name of a program.
pub(super) fn folder(package: &Path, suite: &Suite<'_>) -> PathBuf {
    let name = match suite {
        Suite::Library => "lib".to_owned(),
        Suite::Binary(bin) => format!("bin-{}", bin.name),
        Suite::Integration(test) => format!("test-{}", test.name),
    };
    package.join(FOLDER).join(name)
}

/// A file of such a folder.
struct SavedFile {
    test: String,
    number: u64,
    path: PathBuf,
}

/// Every file with a name of this form, in the order of the numbers.
fn files(folder: &Path) -> Result<Vec<SavedFile>, BuildError> {
    let read = || -> io::Result<Vec<SavedFile>> {
        let entries = match fs::read_dir(folder) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            entries => entries?,
        };
        let mut files = Vec::new();
        for entry in entries {
            let path = entry?.path();
            let name = path.file_name().and_then(|name| name.to_str());
            let name = name.and_then(|name| name.strip_suffix(".txt"));
            if let Some((test, number)) = name.and_then(|name| name.rsplit_once('-'))
                && let Ok(number) = number.parse()
            {
                let test = test.to_owned();
                files.push(SavedFile { test, number, path });
            }
        }
        files.sort_by(|a, b| (&a.test, a.number).cmp(&(&b.test, b.number)));
        Ok(files)
    };
    Ok(read().map_err(DriverError::io("read", folder))?)
}

/// How a report names a file: from the folder of the package.
fn label(path: &Path) -> String {
    let parts: Vec<_> = path.iter().collect();
    let last = parts.len().saturating_sub(4);
    let short: PathBuf = parts[last..].iter().collect();
    short.display().to_string()
}

/// `tests` with a case before each test for each of its saved failures. A file of a
/// test that is gone comes at the end, unless `names` ask for some tests only.
pub(super) fn with_failures(
    tests: Vec<TestCase>,
    folder: &Path,
    names: &[String],
) -> Result<Vec<TestCase>, BuildError> {
    let mut files = files(folder)?;
    let mut cases = Vec::with_capacity(tests.len() + files.len());
    for test in tests {
        if test.options.tries.is_some() {
            for file in files.extract_if(.., |file| file.test == test.name) {
                cases.push(test.again(SavedFailure::read(&file.path, label(&file.path))));
            }
        }
        cases.push(test);
    }
    if names.is_empty() {
        let gone = files.into_iter().map(|file| TestCase {
            place: usize::MAX,
            name: format!("{} ({})", file.test, label(&file.path)),
            options: Default::default(),
            saved: Some(SavedFailure::without_test(label(&file.path), &file.test)),
        });
        cases.extend(gone);
    }
    Ok(cases)
}

/// Write a new failure of `test`, and return how a report names the file.
pub(super) fn write(folder: &Path, test: &str, choices: &[Choice]) -> Result<String, BuildError> {
    let known = files(folder)?.into_iter();
    let known = known.filter(|file| file.test == test);
    let number = known.map(|file| file.number).max().unwrap_or(0) + 1;
    let path = folder.join(format!("{test}-{number}.txt"));
    fs::create_dir_all(folder)
        .and_then(|()| fs::write(&path, text(choices)))
        .map_err(DriverError::io("write", &path))?;
    Ok(label(&path))
}
