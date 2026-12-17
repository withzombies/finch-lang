# Filesystem, Tempfiles, Watching & Processes (`fs`, `tempfile`, `watch`, `process`)

```finch
import fs
import tempfile
import watch
import process
```

Finch models host OS interaction through **injectable `Send` traits** (`FileSystem`, `FileWatcher`, `ProcessRunner`) paired with real OS backends (`OsFs`, `KqueueWatcher`, `OsProcessRunner`) and deterministic in-memory test doubles (`MemFs`, `MockWatcher`, `MockProcessRunner`).

---

## Filesystem Operations (`import fs`)

| Type / Function | Description |
| :--- | :--- |
| `FileSystem: Send` | 22-method trait covering reads, writes, atomic writes, directories, metadata, symlinks, rename, copy, and removal. |
| `OsFs` & `MemFs` | Real POSIX filesystem backend (`OsFs`) and thread-safe `Mutex`-backed in-memory filesystem (`MemFs.empty()` / `MemFs.withFiles(...)`). |
| Top-level `fs.*` helpers | Delegate directly to `OsFs.default()`: `readString`, `readBytes`, `writeString`, `writeBytes`, `atomicWriteString`, `atomicWriteBytes`, `createDirAll`, `exists`, `removeAll`, `listDir`, `tempDir`, `walk`, `glob`. |
| `globMatch(pattern:path:)`, `globIn`, `walkIn` | O(P×S) DP glob matcher supporting `*`, `?`, `**`, and `[a-z]`/`[!abc]` classes, plus recursive directory traversal. |
| `FsError`, `EntryKind`, `Metadata`, `DirEntry` | Typed filesystem errors and entry metadata (`isFile()`, `isDir()`, `isSymlink()`, `isReadonly()`). |

```finch
import fs

func writeConfig<F: fs.FileSystem>(_ storage: F, path: String, body: String) -> Result<String, fs.FsError> {
    storage.writeString(path, body)?
    return storage.readString(path)
}
```

---

## Secure Temporary Files & Directories (`import tempfile`)

`TempFile` (mode `0o600`) and `TempDir` (mode `0o700`) create unique entries and automatically clean up via `Drop` or lexical `scoped ... onExit:` wrappers:

| API | Description |
| :--- | :--- |
| `TempFile.create(...)` / `withTempFile` | Creates a `0o600` temp file; `.persist(to:)` atomically moves and disarms cleanup. |
| `TempDir.create(...)` / `withTempDir` | Creates a `0o700` temp directory with `.childPath(_:)` and `.keep()` to disarm recursive removal. |

```finch,no_run
import fs
import tempfile

func scratchExample() -> Result<String, fs.FsError> {
    return tempfile.withTempDir(prefix: "finch-doc-", body: { dir in
        let path = dir.childPath("note.txt")
        fs.writeString(path, "hello")?
        return fs.readString(path)
    })
}
```

---

## File Watching (`import watch`)

`watch` wraps macOS `kqueue` (`EVFILT_VNODE`) behind the `FileWatcher: Send` trait (`KqueueWatcher` and `MockWatcher`) and exposes lazy `Stream<[WatchEvent]>` (`eventStream`) and pull cursors (`watchPull`):

```finch
import watch

func buildWatcher() -> watch.MockWatcher {
    return watch.MockWatcher.empty()
}
```

---

## Cross-Platform Child Processes & Shells (`import process`)

`process` provides an **argv-first** immutable `Command` builder (preventing shell injection by default), unified shell dialects for macOS, Linux, and Windows (`Shell`: `.systemDefault`, `.posixSh`, `.bash`, `.zsh`, `.powershell`, `.cmd`, `.custom`), native OS multi-stage pipelines without invoking a shell, interactive scoped children (`Child: Drop`, `withChild`), and swappable `ProcessRunner: Send` (`OsProcessRunner` & `MockProcessRunner`).

| API | Description |
| :--- | :--- |
| `Command.new(_ program: String)` / `Command.shell(_:)` | Immutable `Send` command builder (`.arg`, `.args`, `.cwd`, `.env`, `.clearEnv`, `.stdinText`, `.mergeStderrToStdout`, `.timeoutMs`). |
| `process.run`, `runChecked`, `shell`, `shellChecked`, `pipeline` | One-shot execution and native N-stage pipe chaining (`cmd1 \| cmd2 \| cmd3`). |
| `process.spawn` & `process.withChild` | Interactive piped child with `writeStdinText`, `readStdoutLine`, `waitWithTimeout`, `requestTerminate`, `kill`, and automatic reap on scope exit. |
| `ProcessRunner: Send` (`OsProcessRunner`, `MockProcessRunner`) | Dependency-injectable process execution for unit testing CLI tools. |
| `platform()`, `currentPid()`, `currentDir()`, `envVar(_:)`, `which(_:)`, `quoteForShell(_:shell:)` | Cross-platform host environment inspection and shell quoting (`quotePosix`, `quoteWindowsCmd`, `quotePowerShell`). |

```finch,no_run
import process

func uppercaseViaPipeline(_ input: String) -> Result<String, process.ProcessError> {
    let out = process.pipeline([
        process.Command.new("printf").arg(input),
        process.Command.new("tr").args(["a-z", "A-Z"]),
    ])?
    return out.stdoutTrimmed()
}
```
