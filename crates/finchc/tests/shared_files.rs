//! A program that shares open files between tasks closes each one with its last
//! owner, and does not wait for a pipe that nobody writes to.
#[allow(dead_code, clippy::expect_used, clippy::panic)]
mod common;

use std::process::Command;
use std::time::Duration;

const FILES: &str = r#"
import fs
import io
import process
import tasks
import tempfile
import time

// The runtime on Linux opens queues for the kernel when it needs them, and keeps them.
func isQueue(_ number: String) -> Bool {
    fs.readLink(f"/proc/self/fd/{number}").unwrapOr("").hasPrefix("anon_inode:")
}

func openFiles() -> Int {
    var count = 0
    for entry in fs.readDir("/dev/fd").unwrapOr([]) {
        if !isQueue(entry.name) { count += 1 }
    }
    return count
}

func readForever(_ film: io.SharedFile) -> Result<Void, IOError> {
    while true {
        let reader = film.reader(at: 0)?
        while !(reader.readBytes(maxBytes: 16_384)?).isEmpty {}
    }
}

// Sixteen tasks are in the middle of a read when they are cancelled.
func cancelled(_ path: String) -> Bool {
    guard let film = io.SharedFile.open(path).ok() else { return false }
    let stopped: Result<Void, TimeoutError<IOError>> = tasks.withTimeout(time.Duration.milliseconds(20)) {
        withScope { scope in
            for _ in 0..<16 { scope.spawn { _ = readForever(film) } }
        }
        return .ok(())
    }
    return stopped == .err(.expired) && film.size() == .ok(1_000_000)
}

func lastReader(_ path: String) -> Result<Reader, IOError> {
    let film = io.SharedFile.open(path)?
    let alias = film
    return alias.reader(at: 999_999)
}

func owners(_ path: String, _ before: Int) -> Result<Void, IOError> {
    let reader = lastReader(path)?
    print(f"a reader keeps {openFiles() - before}")
    precondition((reader.readBytes(maxBytes: 9)?).count == 1)
    return .ok(())
}

// The same names below an open directory. A pipe without a writer must not wait.
func belowRoot(_ folder: String) -> Result<Void, fs.FsError> {
    let root = fs.openRoot(folder)?
    for name in ["pipe", "folder", "none"] { print(f"{name} {root.openFile(name).isErr}") }
    let film = root.openFile("film")?
    print(f"film {film.size().ok()!r}")
    return .ok(())
}

func main() -> Result<Void, fs.FsError> {
    tempfile.withTempDir { dir in
        let path = dir.childPath("film")
        fs.writeBytes(path, "0123456789".repeating(100_000).utf8.toArray())?
        precondition(cancelled(path))
        let before = openFiles()
        for _ in 0..<20 { precondition(cancelled(path)) }
        // An abandoned read can end a moment later.
        for _ in 0..<500 {
            if openFiles() == before { break }
            tasks.sleep(time.Duration.milliseconds(10))
        }
        print(f"after cancelled reads {openFiles() - before}")
        precondition(owners(path, before).isOk)
        print(f"after the reader {openFiles() - before}")

        let pipe = dir.childPath("pipe")
        precondition(process.run("mkfifo", args: [pipe]).isOk)
        for other in [pipe, dir.path(), "/dev/null", dir.childPath("none")] {
            print(f"{io.SharedFile.open(other).err()!r}")
        }
        fs.createDir(dir.childPath("folder"))?
        belowRoot(dir.path())?
        print(f"after refusals {openFiles() - before}")
        return .ok(())
    }
}
"#;

#[test]
fn the_last_owner_closes_a_shared_file() {
    for release in [false, true] {
        let (_dir, binary) = common::build_finch_profile("shared_files", FILES, release);
        let run = common::run_bounded(&mut Command::new(&binary), Duration::from_secs(60));
        assert!(run.status.success(), "{run:?}");
        assert_eq!(
            String::from_utf8_lossy(&run.stdout),
            "after cancelled reads 0\na reader keeps 1\nafter the reader 0\n\
             some(IOError.unsupported)\nsome(IOError.unsupported)\n\
             some(IOError.unsupported)\nsome(IOError.notFound)\n\
             pipe true\nfolder true\nnone true\nfilm some(1000000)\n\
             after refusals 0\n"
        );
    }
}
