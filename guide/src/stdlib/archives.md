# Tar and ZIP archives

[API reference](../api/index.md) · [`archive`](../api/archive.md) · [`tar`](../api/tar.md) · [`zip`](../api/zip.md)

Import `archive` for entry metadata, limits and extraction. Import `tar`
or `zip` for the format. Both writers accept any
[byte writer](io.md). A `use` block completes the archive on success,
including the final write. Return the error if any write fails.
If the archive spans several calls, hold on to the writer and call
`finish()` yourself once you have added every entry.
A failed write leaves the writer closed. A sink may already contain a
prefix, so stage the output file when writing to disk.

## Write and inspect a tar stream

This program writes a file, reads its first two bytes and advances to
the end. The second `next()` skips the unread byte and checks the
padding and both zero blocks.

```finch
import archive
import bytes
import tar

func main() -> Result<Void, ArchiveError> {
    let data = bytes.ByteWriter.empty()
    tar.writer(data).use { writer in
        writer.addFile("docs/note", data: "abc".utf8.toArray())?
        return .ok(())
    }?

    let input = tar.reader(bytes.ByteReader.fromBytes(data.toBytes()))
    let first = input.next()?
    precondition(first == .some(Entry(name: "docs/note", kind: .file, size: 3)))
    let prefix = input.read(2)?
    precondition(prefix == [97, 98])
    let end = input.next()?
    precondition(end == nil)
    return .ok(())
}
```

`tar.reader(_:)` accepts any `io.ByteReader`, including a pipe or a
reader that returns short chunks. It reads sequentially. The writer
uses the [POSIX ustar format](https://www.mankier.com/1p/pax).
UTF-8 names fit in 100 bytes, or split at a slash into a prefix of
at most 155 bytes and a final component of at most 100 bytes. Tar
checksums cover the header. The reader rejects missing body bytes,
nonzero padding and incomplete terminators. Reading stops after the
two required zero blocks. Additional record padding may remain.

## ZIP from a file or from memory

`zip.reader(_:)` locates the directory at the end of the file. It
checks the local headers, data descriptors and entry boundaries
before returning. `entries()` lists metadata in local file order
without moving the reader or inflating any data. Reading a body
checks its expanded length and CRC-32. Advancing past an unread body
also verifies it.

```finch
import archive
import bytes
import fs
import io
import zip

func main() -> Result<Void, ArchiveError> {
    let output = bytes.ByteWriter.empty()
    zip.writer(output).use { writer in
        writer.addDirectory("docs")?
        let text = "hello".utf8.toArray()
        let source = bytes.ByteReader.fromBytes(text)
        writer.addFile("docs/note", size: text.count, from: source, compression: .deflate)?
        return .ok(())
    }?

    let limits = Limits(maxEntries: 2, maxEntryBytes: 5, maxTotalBytes: 5)
    let input = zip.reader(io.MemoryFile(bytes: output.toBytes()), limits: limits)?
    precondition(input.entries().count == 2)
    let memory = MemFs.empty()
    let root = memory.openRoot("/").mapError { e in ArchiveError(entry: "/", issue: .file(e)) }?
    archive.extract(input, to: root, directory: "unpacked", limits: limits)?
    precondition(root.readString("unpacked/docs/note").unwrapOr("") == "hello")
    return .ok(())
}
```

Both writers support `addDirectory(_:)`, `addFile(_:data:)` and
`addFile(_:size:from:)`. The last overload consumes exactly `size` bytes
from an `io.ByteReader`, leaving subsequent bytes for the caller. ZIP
files default to `.stored`. Choose `compression: .deflate` for streaming
raw DEFLATE. Output can go to a nonseekable sink. The writer appends
the directory when it finishes.

`zip.reader` takes any [`io.RandomAccess`](io.md#iorandomaccess). For an archive on disk open an
`io.SharedFile`. Finch reads it in pieces and never loads it whole. Each task makes a
`zip.reader` of its own on the same file:

```finch
import archive
import io
import zip

func sizes(_ file: io.SharedFile) -> Result<Int, ArchiveError> {
    var total = 0
    for entry in (zip.reader(file)?).entries() { total += entry.size }
    return .ok(total)
}

func compare(_ path: String) -> Result<Bool, ArchiveError> {
    let failed = { (_: IOError) in ArchiveError(entry: path, issue: .io) }
    let file = io.SharedFile.open(path).mapError(failed)?
    par let first = sizes(file)
    par let second = sizes(file)
    return .ok(first? == second?)
}
```

The archive reader never closes the file. It has one reader on it while an entry is open,
and none after the end of the entry, an error or a cancellation. Do not change the file
until reading is complete.

**Reject** a sequential reader passed to `zip.reader`. The directory
is at the end, so the reader must know the size and start at any place.

```finch,compile_fail
import bytes
import io
import zip

let input = io.limitReader(bytes.ByteReader.fromBytes([]), maxBytes: 32)
let _ = zip.reader(input)
```

The [ZIP format](https://pkware.cachefly.net/webdocs/casestudies/APPNOTE.TXT)
supports many extensions. Finch accepts single-disk ZIP32 with UTF-8
names, stored and deflated entries, and common timestamps and owner
metadata. It rejects ZIP64, encryption, unrecognized extra fields,
prefixes, unindexed bytes and overlapping entries. Both formats
accept only regular files and directories. Neither restores ownership
or permissions.

## Extract into a new directory

`archive.extract(_:to:directory:)` consumes the remaining entries of
an `ArchiveReader`. Call it on a fresh reader to extract the whole
archive. It stages a private tree under an [open root](fs-and-process.md) and
publishes it only after the entire input verifies. The destination
must be unused and its parent must exist. A failure discards the
tree. On cancellation a cleanup worker removes it. Existing names
are never replaced.

An `ArchiveError` carries the failed `entry` and a typed `issue`.
Before a name can be read, the entry identifies a header or directory.
Paths are relative, slash-separated UTF-8. Empty components, `.`, `..`,
absolute paths, backslashes, colons, NUL bytes, links, duplicate
destinations and conflicting file and directory paths are errors.
A directory may have a trailing slash on disk. Its `Entry.name` omits
that slash. Extraction uses exclusive creation to catch filesystem
aliases even when case or Unicode normalization differs.

**Reject** a parent traversal before writing an entry.

```finch
import archive
import bytes
import tar

let output = bytes.ByteWriter.empty()
let status = tar.writer(output).addFile("../outside", data: [1])
precondition(status.err() == .some(ArchiveError(entry: "../outside", issue: .invalidName)))
precondition(output.count() == 0)
```

Pass `limits:` to a reader, writer or `archive.extract`. Reader limits
apply before inspecting or decoding a body. Extraction also checks
each advertised size and every chunk supplied by a custom reader.
For a custom policy, pass the same limits when opening and extracting.

| `Limits` field | Default |
| --- | ---: |
| `maxEntries` | 10,000 |
| `maxEntryBytes` | 64 MiB expanded |
| `maxTotalBytes` | 256 MiB expanded |
| `maxStoredBytes` | 65 MiB per ZIP entry |
| `maxNameBytes` | 4,096 |
| `maxTotalNameBytes` | 4 MiB |
| `maxDepth` | 64 components |

Archive readers and writers transfer payloads in chunks of at most
64 KiB and keep an index of entry names. The ZIP directory also
retains metadata per entry. A byte-array source or sink still holds
the array chosen by the caller. `read(_:)` takes a positive maximum.
An empty chunk ends the current body. `next()` returns `nil` at the end
of the archive.
