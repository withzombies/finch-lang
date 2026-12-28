//! Downloading one commit of a git repository into `~/.finch/sources`.
//!
//! The installed `git` does the transfer and the signing in. The files are
//! written from git's own objects, not from a checkout, so no filter, hook or
//! line-ending setting of the user or the repository applies.

use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, BufWriter, Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::{ChildStdin, ChildStdout, Command, Stdio};

use finch_project::sources::{Asked, SourceSpec, short_rev, store};
use finch_project::version::Version;
use sha2::{Digest, Sha256};

use crate::vendor::{HASH_START, Recorded, hash_head, record_path, record_text};

/// What `finch add` and `finch update` were told to take.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum Pick {
    /// The newest release that fits, or what the entry follows already.
    #[default]
    Newest,
    Tag(String),
    Branch(String),
    Rev(String),
}

/// What to write into `finch.toml`, and the commit that it is today.
#[derive(Debug, Clone)]
pub(crate) struct Chosen {
    pub(crate) asked: Asked,
    pub(crate) rev: String,
    /// A newer release that was not taken, because it may break the program.
    pub(crate) beyond: Option<Version>,
    /// Whether the authors took this release back, and nothing else fits.
    pub(crate) withdrawn: bool,
}

/// The branches and tags of a repository, as `git ls-remote` lists them.
pub(crate) struct Refs {
    git: String,
    lines: Vec<(String, String)>,
}

impl Refs {
    /// One request, and nothing is downloaded.
    pub(crate) fn ask(spec: &SourceSpec) -> Result<Self, String> {
        let nowhere = tempfile::tempdir().map_err(|e| format!("cannot make a folder: {e}"))?;
        let mut list = git(&nowhere.path().join("git"));
        list.args(["ls-remote", "--quiet", "--", &spec.git]);
        let answer = run(list).map_err(|error| format!("cannot ask {}\n{error}", spec.git))?;
        let answer = String::from_utf8_lossy(&answer);
        let line = |line: &str| {
            let (rev, name) = line.split_once('\t')?;
            Some((rev.to_owned(), name.to_owned()))
        };
        Ok(Self {
            git: spec.git.clone(),
            lines: answer.lines().filter_map(line).collect(),
        })
    }

    fn find(&self, name: &str) -> Option<String> {
        let mut lines = self.lines.iter();
        lines
            .find(|(_, its)| its == name)
            .map(|(rev, _)| rev.clone())
    }

    /// The commit of a tag. A tag can be an object of its own, and `^{}` is
    /// the commit behind it.
    fn tag(&self, tag: &str) -> Option<String> {
        self.find(&format!("refs/tags/{tag}^{{}}"))
            .or_else(|| self.find(&format!("refs/tags/{tag}")))
    }

    /// The releases, without those for testing.
    fn releases(&self) -> impl Iterator<Item = Version> {
        let tags = self.lines.iter();
        let tags = tags.filter_map(|(_, name)| name.strip_prefix("refs/tags/"));
        tags.filter_map(Version::of_tag)
            .filter(|version| !version.is_pre())
    }

    /// The newest release that is not for testing.
    pub(crate) fn newest_release(&self) -> Option<Version> {
        self.releases().max()
    }

    /// The commit that `asked` is today.
    pub(crate) fn commit(&self, asked: &Asked) -> Result<String, String> {
        let (found, what) = match asked {
            Asked::Version(version) => (
                self.tag(&format!("v{version}")),
                format!("release {version}, which would be the tag v{version}"),
            ),
            Asked::Tag(tag) => (self.tag(tag), format!("tag {tag}")),
            Asked::Branch(branch) => (
                self.find(&format!("refs/heads/{branch}")),
                format!("branch {branch}"),
            ),
            Asked::Rev(rev) => return Ok(rev.clone()),
            Asked::Archive => {
                return Err(format!("{} is an archive, which has no commits", self.git));
            }
        };
        found.ok_or_else(|| format!("{} has no {what}", self.git))
    }
}

/// Finds what `add` or `update` should write. `current` is what the entry
/// asks for now. A commit that is named itself always belongs to a branch or
/// a tag: some hosts also hand out commits of anybody's fork under this address.
pub(crate) fn choose(
    spec: &SourceSpec,
    pick: &Pick,
    current: Option<&Asked>,
    breaking: bool,
) -> Result<Chosen, String> {
    if let Pick::Rev(rev) = pick {
        let asked = Asked::Rev(rev.clone());
        let chosen = SourceSpec {
            asked: asked.clone(),
            ..spec.clone()
        };
        chosen.validate()?;
        let nowhere = tempfile::tempdir().map_err(|e| format!("cannot make a folder: {e}"))?;
        let repository = nowhere.path().join("git");
        let context = |error: String| format!("cannot ask {}\n{error}", spec.git);
        prepare(&repository).map_err(context)?;
        // The commits without their files.
        fetch_history(&repository, spec, &["--filter=tree:0"]).map_err(context)?;
        let mut holders = git(&repository);
        holders.args([
            "for-each-ref",
            "--format=%(refname:short)",
            "--count=1",
            "--contains",
        ]);
        holders.arg(rev);
        let found = run(holders).unwrap_or_default();
        if found.is_empty() {
            return Err(format!(
                "no branch or tag of {} has the commit {rev}\n  = note: a host can show a commit of somebody else's fork under this address",
                spec.git
            ));
        }
        return Ok(Chosen {
            asked,
            rev: rev.clone(),
            beyond: None,
            withdrawn: false,
        });
    }
    let refs = Refs::ask(spec)?;
    // The newest release says which earlier ones its authors took back.
    let taken_back = match refs.newest_release() {
        Some(top) if *pick == Pick::Newest => {
            withdrawn(spec, &refs.commit(&Asked::Version(top.to_string()))?)?
        }
        _ => Vec::new(),
    };
    let newest = |fits: &dyn Fn(&Version) -> bool| {
        let left = refs.releases().filter(|v| !taken_back.contains(v));
        left.filter(|v| fits(v)).max()
    };
    let asked = match (pick, current) {
        (Pick::Tag(tag), _) => match Version::of_tag(tag) {
            Some(version) => Asked::Version(version.to_string()),
            None => Asked::Tag(tag.clone()),
        },
        (Pick::Branch(branch), _) => Asked::Branch(branch.clone()),
        // A new entry takes the newest release.
        (Pick::Newest, None) => match newest(&|_| true) {
            Some(version) => Asked::Version(version.to_string()),
            None => head(&refs)?,
        },
        // A release moves to the newest one that fits it.
        (Pick::Newest, Some(Asked::Version(text))) => {
            let now = Version::parse(text)?;
            let newer = newest(&|version| version.satisfies(&now) || (breaking && *version > now));
            Asked::Version(newer.map_or_else(|| text.clone(), |version| version.to_string()))
        }
        (Pick::Newest, Some(Asked::Rev(_))) => head(&refs)?,
        (Pick::Newest, Some(same @ (Asked::Tag(_) | Asked::Branch(_)))) => same.clone(),
        (Pick::Rev(rev), _) => Asked::Rev(rev.clone()),
        (Pick::Newest, Some(Asked::Archive)) => Asked::Archive,
    };
    let checked = SourceSpec {
        asked: asked.clone(),
        ..spec.clone()
    };
    checked.validate()?;
    let rev = refs.commit(&asked)?;
    let beyond = asked.version().and_then(|taken| {
        let newest = newest(&|_| true)?;
        (newest > taken).then_some(newest)
    });
    let withdrawn = asked.version().is_some_and(|v| taken_back.contains(&v));
    Ok(Chosen {
        asked,
        rev,
        beyond,
        withdrawn,
    })
}

/// The releases that `[release] withdrawn` names in the `finch.toml` at the
/// root of a commit. A commit without such a list takes nothing back.
fn withdrawn(spec: &SourceSpec, rev: &str) -> Result<Vec<Version>, String> {
    #[derive(serde::Deserialize)]
    struct Manifest {
        release: Option<Release>,
    }
    #[derive(serde::Deserialize)]
    struct Release {
        #[serde(default)]
        withdrawn: Vec<String>,
    }
    let nowhere = tempfile::tempdir().map_err(|e| format!("cannot make a folder: {e}"))?;
    let repository = nowhere.path().join("git");
    download(&repository, spec, rev)?;
    let mut show = git(&repository);
    show.args(["show", &format!("{rev}:finch.toml")]);
    let Ok(text) = run(show) else {
        return Ok(Vec::new());
    };
    let manifest = toml::from_str::<Manifest>(&String::from_utf8_lossy(&text)).ok();
    let listed = manifest.and_then(|m| m.release).map(|r| r.withdrawn);
    let versions = listed.unwrap_or_default();
    Ok(versions
        .iter()
        .filter_map(|v| Version::parse(v).ok())
        .collect())
}

/// The newest commit of the main branch.
fn head(refs: &Refs) -> Result<Asked, String> {
    let rev = refs.find("HEAD");
    rev.map(Asked::Rev)
        .ok_or_else(|| format!("{} has no main branch", refs.git))
}

/// What a repository has and its stored copy leaves out, with its paths.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct LeftOut {
    pub(crate) links: Vec<String>,
    pub(crate) submodules: Vec<String>,
    pub(crate) large: Vec<String>,
    /// What the hash covers and no file has.
    pub(crate) recorded: Vec<Recorded>,
    /// Files of an archive that hold attributes of macOS for other files.
    pub(crate) attributes: Vec<String>,
}

impl LeftOut {
    /// Every path that is missing, with what it is.
    pub(crate) fn paths(&self) -> impl Iterator<Item = (&str, &'static str)> {
        let kinds = [
            (&self.links, "a symbolic link"),
            (&self.submodules, "a submodule"),
            (&self.large, "a file of Git LFS"),
        ];
        kinds
            .into_iter()
            .flat_map(|(paths, what)| paths.iter().map(move |path| (path.as_str(), what)))
    }

    /// One sentence about what is missing in one folder of the repository.
    pub(crate) fn sentence(&self, folder: &Path) -> Option<String> {
        self.parts_in(folder).map(|parts| {
            format!(
                "Finch does not copy these parts of the package: {parts}. If it needs them, it does not work"
            )
        })
    }

    fn parts_in(&self, folder: &Path) -> Option<String> {
        let parts: Vec<String> = [
            (&self.links, "symbolic links"),
            (&self.submodules, "submodules"),
            (&self.large, "contents of Git LFS files"),
        ]
        .into_iter()
        .filter_map(|(paths, what)| {
            let count = paths
                .iter()
                .filter(|path| Path::new(path).starts_with(folder))
                .count();
            (count > 0).then(|| format!("{what} ({count})"))
        })
        .collect();
        (!parts.is_empty()).then(|| parts.join(", "))
    }
}

/// A downloaded and stored commit.
#[derive(Debug)]
pub(crate) struct Fetched {
    pub(crate) folder: PathBuf,
    pub(crate) sha256: String,
    pub(crate) left_out: LeftOut,
}

/// Downloads a commit. If `expected` is given and the files have another hash,
/// nothing is stored.
pub(crate) fn fetch(
    spec: &SourceSpec,
    rev: &str,
    expected: Option<&str>,
) -> Result<Fetched, String> {
    if spec.asked == Asked::Archive {
        return crate::archive::fetch(&spec.git, expected);
    }
    let store = store().ok_or("cannot find the home folder, because `HOME` is not set")?;
    let problem = |what: &str| {
        let place = store.display().to_string();
        let what = what.to_owned();
        move |error: io::Error| format!("cannot {what} in `{place}`: {error}")
    };
    fs::create_dir_all(&store).map_err(problem("make a folder"))?;
    // Beside its final place, so that the rename at the end is one step. The
    // folder removes itself on every return.
    let work = tempfile::Builder::new()
        .prefix(".new-")
        .tempdir_in(&store)
        .map_err(problem("make a folder"))?;
    let repository = work.path().join("git");
    download(&repository, spec, rev)?;
    let files = work.path().join("files");
    let (sha256, left_out) = write_files(&repository, rev, &files)?;
    if let Some(expected) = expected
        && expected != sha256
    {
        return Err(format!(
            "the files of {} at {} are not those that finch.lock was written for\n  = note: finch.lock has the hash {expected}\n  = note: the downloaded files have {sha256}\n  = help: the repository or the lock was changed by somebody. Find out why before you trust either",
            spec.address(),
            short_rev(rev)
        ));
    }
    let folder = store.join(&sha256);
    // First what was left out, so that a stored copy can always be checked.
    if !left_out.recorded.is_empty() {
        let record = work.path().join("left-out");
        fs::write(&record, record_text(&left_out.recorded)).map_err(problem("write a file"))?;
        fs::rename(&record, record_path(&folder)).map_err(problem("store a file"))?;
    }
    if let Err(error) = fs::rename(&files, &folder)
        // Another build stored the same files first.
        && !folder.is_dir()
    {
        return Err(problem("store the files")(error));
    }
    Ok(Fetched {
        folder: fs::canonicalize(&folder).map_err(problem("find the files"))?,
        sha256,
        left_out,
    })
}

/// `git` without what a surrounding hook or script may have set for its own repository.
pub(crate) fn plain_git() -> Command {
    let mut command = Command::new("git");
    for name in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_INDEX_FILE",
        "GIT_OBJECT_DIRECTORY",
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
        "GIT_COMMON_DIR",
        "GIT_NAMESPACE",
    ] {
        command.env_remove(name);
    }
    command
}

/// `git` on a repository that Finch made for a download.
fn git(repository: &Path) -> Command {
    let mut command = plain_git();
    command
        .env("GIT_ALLOW_PROTOCOL", "https:ssh:file")
        // Without a credential a job fails at once, and waits for nobody.
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_NO_REPLACE_OBJECTS", "1")
        .arg("--git-dir")
        .arg(repository)
        .args(["-c", "core.hooksPath=/dev/null"]);
    command
}

/// Runs `git` to its end and answers with what it wrote.
pub(crate) fn run(mut command: Command) -> Result<Vec<u8>, String> {
    // Git asks for passwords on the terminal itself, not here.
    let output = command
        .stdin(Stdio::null())
        .output()
        .map_err(cannot_start)?;
    if output.status.success() {
        return Ok(output.stdout);
    }
    let text = String::from_utf8_lossy(&output.stderr);
    Err(text.trim().to_owned())
}

fn cannot_start(error: io::Error) -> String {
    if error.kind() == io::ErrorKind::NotFound {
        "cannot find the program `git`, which Finch uses to download packages and to compare branches".to_owned()
    } else {
        format!("cannot start `git`: {error}")
    }
}

fn prepare(repository: &Path) -> Result<(), String> {
    let mut init = git(repository);
    init.args(["init", "--quiet", "--bare"]);
    init.args(["--template=", "--object-format=sha1"]);
    run(init).map(drop)
}

fn fetch_from(
    repository: &Path,
    spec: &SourceSpec,
    options: &[&str],
    what: &[&str],
) -> Result<(), String> {
    let mut command = git(repository);
    command
        .args(["fetch", "--quiet", "--no-tags", "--no-recurse-submodules"])
        .args(options)
        .arg("--")
        .arg(&spec.git)
        .args(what);
    run(command).map(drop)
}

/// All commits of all branches and tags.
fn fetch_history(repository: &Path, spec: &SourceSpec, options: &[&str]) -> Result<(), String> {
    let all = ["+refs/heads/*:refs/heads/*", "+refs/tags/*:refs/tags/*"];
    fetch_from(repository, spec, options, &all)
}

/// Fetches the commit alone. Some servers give out only the ends of branches.
/// Then the history of all branches and tags has to come too.
fn download(repository: &Path, spec: &SourceSpec, rev: &str) -> Result<(), String> {
    let context = |error: String| format!("cannot download {}\n{error}", spec.git);
    prepare(repository).map_err(context)?;
    if fetch_from(repository, spec, &["--depth=1"], &[rev]).is_err() {
        fetch_history(repository, spec, &[]).map_err(context)?;
    }
    let mut kind = git(repository);
    kind.args(["cat-file", "-t", rev]);
    match run(kind).as_deref() {
        Ok(b"commit\n") => Ok(()),
        _ => Err(format!("{} has no commit {rev}", spec.git)),
    }
}

/// What git calls the mode of an entry.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    File,
    Program,
    Link,
    Submodule,
}

struct Entry {
    path: String,
    kind: Kind,
    object: String,
}

/// Writes the files of a commit into `folder` and hashes them.
///
/// The hash is SHA-256 over a first line, `finch sources 1`, and then for each
/// entry, sorted by the bytes of its path: one letter for its kind (`f` file,
/// `x` program, `l` link, `s` submodule), the length of the path and of the
/// contents, each as eight bytes with the lowest first, the path and the
/// contents. Those of a link are its target, those of a submodule its commit.
pub(crate) fn write_files(
    repository: &Path,
    rev: &str,
    folder: &Path,
) -> Result<(String, LeftOut), String> {
    let mut list = git(repository);
    list.args(["ls-tree", "-r", "-z", "--full-tree", rev]);
    let mut entries = parse_tree(&run(list)?)?;
    entries.sort_by(|a, b| a.path.as_bytes().cmp(b.path.as_bytes()));
    refuse_same_names(&entries)?;

    let mut objects = Objects::open(repository)?;
    let mut hash = Sha256::new();
    hash.update(HASH_START);
    let mut left_out = LeftOut::default();
    let failed = |path: &str| {
        let path = path.to_owned();
        move |error: io::Error| format!("cannot copy `{path}` out of the repository: {error}")
    };
    fs::create_dir(folder).map_err(failed("."))?;
    for Entry { path, kind, object } in &entries {
        let failed = failed(path);
        let record = |letter: u8, content: Vec<u8>| Recorded {
            letter,
            path: path.clone(),
            content,
        };
        let program = match kind {
            Kind::Submodule => {
                left_out.submodules.push(path.clone());
                hash_head(&mut hash, b's', path, object.len() as u64);
                hash.update(object.as_bytes());
                let content = object.as_bytes().to_vec();
                left_out.recorded.push(record(b's', content));
                continue;
            }
            Kind::Link => {
                left_out.links.push(path.clone());
                let size = objects.next(object).map_err(&failed)?;
                hash_head(&mut hash, b'l', path, size);
                let mut target = Vec::new();
                objects
                    .copy(size, &mut hash, &mut target)
                    .map_err(&failed)?;
                left_out.recorded.push(record(b'l', target));
                continue;
            }
            Kind::File => false,
            Kind::Program => true,
        };
        let target = folder.join(path);
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent).map_err(&failed)?;
        }
        let size = objects.next(object).map_err(&failed)?;
        hash_head(&mut hash, if program { b'x' } else { b'f' }, path, size);
        // `create_new` also refuses two names that this disk takes for one.
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(if program { 0o555 } else { 0o444 })
            .open(&target)
            .map_err(&failed)?;
        let mut file = Written::new(file);
        objects.copy(size, &mut hash, &mut file).map_err(&failed)?;
        if file.finish().map_err(&failed)? {
            left_out.large.push(path.clone());
        }
    }
    let digest = hash.finalize();
    let hex = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    Ok((hex, left_out))
}

fn parse_tree(list: &[u8]) -> Result<Vec<Entry>, String> {
    let mut entries = Vec::new();
    for line in list
        .split(|byte| *byte == 0)
        .filter(|line| !line.is_empty())
    {
        let line = std::str::from_utf8(line).map_err(|_| {
            let name = String::from_utf8_lossy(line);
            format!("the repository has a file whose name is not UTF-8: {name}")
        })?;
        let unknown = || format!("git listed something unknown: {line}");
        let (about, path) = line.split_once('\t').ok_or_else(unknown)?;
        let mut words = about.split(' ');
        let kind = match words.next() {
            Some("100644" | "100664") => Kind::File,
            Some("100755") => Kind::Program,
            Some("120000") => Kind::Link,
            Some("160000") => Kind::Submodule,
            _ => return Err(unknown()),
        };
        let object = words.nth(1).ok_or_else(unknown)?;
        // Git refuses most of these in its own checkout. There is none here.
        let safe = path
            .split('/')
            .all(|part| !matches!(part, "" | "." | "..") && !part.eq_ignore_ascii_case(".git"));
        if !safe {
            return Err(format!(
                "the repository has a file with a name that leads elsewhere: {path:?}"
            ));
        }
        entries.push(Entry {
            path: path.to_owned(),
            kind,
            object: object.to_owned(),
        });
    }
    Ok(entries)
}

/// Two names that differ only in case are one file on most Macs and two on
/// Linux. Refuse them everywhere, so that a package means the same on both.
fn refuse_same_names(entries: &[Entry]) -> Result<(), String> {
    let mut seen: BTreeMap<String, &str> = BTreeMap::new();
    for Entry { path, .. } in entries {
        let ends = path.match_indices('/').map(|(at, _)| at);
        for end in ends.chain([path.len()]) {
            let name = path.get(..end).unwrap_or(path);
            let first = *seen.entry(name.to_lowercase()).or_insert(name);
            if first != name {
                return Err(format!(
                    "the repository has `{first}` and `{name}`, which are the same file on many disks"
                ));
            }
        }
    }
    Ok(())
}

/// A file being written, which notices a pointer of Git LFS.
pub(crate) struct Written {
    file: BufWriter<File>,
    start: Vec<u8>,
}

const LFS_POINTER: &[u8] = b"version https://git-lfs.github.com/spec/";

impl Written {
    pub(crate) fn new(file: File) -> Self {
        Self {
            file: BufWriter::new(file),
            start: Vec::new(),
        }
    }

    pub(crate) fn finish(self) -> io::Result<bool> {
        self.file
            .into_inner()
            .map_err(io::IntoInnerError::into_error)?;
        Ok(self.start == LFS_POINTER)
    }
}

impl Write for Written {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let count = self.file.write(bytes)?;
        let missing = LFS_POINTER.len().saturating_sub(self.start.len());
        self.start.extend(bytes.iter().take(count.min(missing)));
        Ok(count)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

/// `git cat-file --batch`, which answers one question after the other.
struct Objects {
    child: std::process::Child,
    questions: ChildStdin,
    answers: BufReader<ChildStdout>,
}

impl Objects {
    fn open(repository: &Path) -> Result<Self, String> {
        let mut child = git(repository)
            .args(["cat-file", "--batch"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(cannot_start)?;
        match (child.stdin.take(), child.stdout.take()) {
            (Some(questions), Some(answers)) => Ok(Self {
                child,
                questions,
                answers: BufReader::new(answers),
            }),
            _ => Err("cannot talk to `git`".to_owned()),
        }
    }

    /// Asks for a blob and answers with its size. `copy` has to follow.
    fn next(&mut self, object: &str) -> io::Result<u64> {
        writeln!(self.questions, "{object}")?;
        self.questions.flush()?;
        let mut line = String::new();
        self.answers.read_line(&mut line)?;
        let size = line.trim_end().strip_prefix(object);
        let size = size.and_then(|rest| rest.strip_prefix(" blob "));
        size.and_then(|size| size.parse().ok())
            .ok_or_else(|| io::Error::other(format!("git answered {line:?}")))
    }

    fn copy(&mut self, size: u64, hash: &mut Sha256, file: &mut dyn Write) -> io::Result<()> {
        let mut rest = size;
        while rest > 0 {
            let bytes = self.answers.fill_buf()?;
            if bytes.is_empty() {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            let count = bytes.len().min(usize::try_from(rest).unwrap_or(usize::MAX));
            let part = bytes.get(..count).unwrap_or(bytes);
            hash.update(part);
            file.write_all(part)?;
            self.answers.consume(count);
            rest -= count as u64;
        }
        // The answer ends with an empty line.
        self.answers.read_exact(&mut [0])
    }
}

impl Drop for Objects {
    fn drop(&mut self) {
        // It holds no work. Killing it also ends it after an error in the middle.
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn tree(paths: &[&str]) -> Vec<u8> {
        let line = |path: &&str| format!("100644 blob {}\t{path}\0", "a".repeat(40));
        paths.iter().map(line).collect::<String>().into_bytes()
    }

    #[test]
    fn names_that_lead_elsewhere_are_refused() {
        assert_eq!(
            parse_tree(&tree(&["a/b.finch", "..a/.gitignore"]))
                .unwrap()
                .len(),
            2
        );
        for path in [
            "../a",
            "a/../b",
            "/a",
            "a//b",
            "./a",
            ".git/config",
            "a/.GIT/hooks/x",
        ] {
            assert!(parse_tree(&tree(&[path])).is_err(), "{path}");
        }
        assert!(parse_tree(b"100644 blob aaaa\t\xff\0").is_err());
    }

    #[test]
    fn names_that_differ_only_in_case_are_refused() {
        let check = |paths: &[&str]| refuse_same_names(&parse_tree(&tree(paths)).unwrap());
        assert!(check(&["a/x", "a/y", "b/x"]).is_ok());
        assert!(check(&["Readme", "readme"]).is_err());
        let error = check(&["Src/a", "src/b"]).unwrap_err();
        assert!(error.contains("`Src` and `src`"), "{error}");
    }
}
