//! Path expansion, canonicalization, output naming, and atomic output files.
//! Expansion and filename splitting retain pathlib semantics.

use std::collections::HashMap;
use std::ffi::OsString;
use std::fs;
use std::io::{self, Write};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use crate::ctx::Ctx;
use crate::error::GoatError;

/// `resolve(path)`: the absolute, symlink-free path of an existing file, or
/// `file not found: {path}` naming the argument as given.
pub fn resolve(path: &str) -> Result<PathBuf, GoatError> {
    let expanded = expanduser(path);
    if !exists(&expanded)? {
        return Err(GoatError::message(format!("file not found: {path}")));
    }
    resolve_lenient(&expanded)
}

/// pathlib `Path.exists()`: `false` for the errors Python treats as absence, the error for
/// any other failure to stat.
pub fn exists(path: &Path) -> Result<bool, GoatError> {
    // `ErrorKind::FilesystemLoop` is unstable, so ELOOP is matched by number.
    const EBADF: i32 = 9;
    const ELOOP: i32 = if cfg!(target_os = "linux") { 40 } else { 62 };
    match fs::metadata(path) {
        Ok(_) => Ok(true),
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) || matches!(error.raw_os_error(), Some(EBADF | ELOOP)) =>
        {
            Ok(false)
        }
        Err(error) => Err(GoatError::os(&error, path)),
    }
}

/// pathlib `Path(path).expanduser()`: a leading `~` or `~/` becomes the home directory.
///
/// `~user` stays as written; Python looks the user up instead.
pub fn expanduser(path: &str) -> PathBuf {
    let rest = match path.strip_prefix('~') {
        Some(rest) if rest.is_empty() || rest.starts_with('/') => rest,
        _ => return PathBuf::from(normalize(path)),
    };
    let Some(home) = std::env::home_dir() else {
        return PathBuf::from(normalize(path));
    };
    let home = home.to_string_lossy();
    let home = home.trim_end_matches('/');
    // `os.path.expanduser` falls back to the root when the home directory is empty.
    let joined = format!("{home}{rest}");
    PathBuf::from(normalize(if joined.is_empty() { "/" } else { &joined }))
}

/// pathlib `Path(path).resolve()`: absolute, with every symlink that exists resolved,
/// components that do not exist kept as written, and `..` applied after resolution.
pub fn resolve_lenient(path: &Path) -> Result<PathBuf, GoatError> {
    let mut seen = HashMap::new();
    let (resolved, _) = join_realpath(Vec::new(), path.as_os_str().as_bytes(), &mut seen)?;
    let absolute = if resolved.starts_with(b"/") {
        resolved
    } else {
        let cwd = std::env::current_dir().map_err(|error| GoatError::os_unnamed(&error))?;
        let mut joined = cwd.into_os_string().into_vec();
        if !resolved.is_empty() {
            if !joined.ends_with(b"/") {
                joined.push(b'/');
            }
            joined.extend_from_slice(&resolved);
        }
        joined
    };
    Ok(PathBuf::from(OsString::from_vec(normpath(&absolute))))
}

type Seen = HashMap<Vec<u8>, Option<Vec<u8>>>;

/// posixpath `_joinrealpath(path, rest, strict=False, seen)`.
fn join_realpath(
    mut path: Vec<u8>,
    rest: &[u8],
    seen: &mut Seen,
) -> Result<(Vec<u8>, bool), GoatError> {
    let mut rest = rest;
    if let Some(relative) = rest.strip_prefix(b"/") {
        rest = relative;
        path = b"/".to_vec();
    }
    while !rest.is_empty() {
        let (name, remainder) = match rest.iter().position(|byte| *byte == b'/') {
            Some(slash) => (&rest[..slash], &rest[slash + 1..]),
            None => (rest, &rest[rest.len()..]),
        };
        rest = remainder;
        if name.is_empty() || name == b"." {
            continue;
        }
        if name == b".." {
            if path.is_empty() {
                path = b"..".to_vec();
            } else {
                let (head, last) = posix_split(&path);
                path = if last == b".." {
                    join(&join(&head, b".."), b"..")
                } else {
                    head
                };
            }
            continue;
        }
        let candidate = join(&path, name);
        let candidate_path = Path::new(std::ffi::OsStr::from_bytes(&candidate));
        let is_link = fs::symlink_metadata(candidate_path)
            .is_ok_and(|metadata| metadata.file_type().is_symlink());
        if !is_link {
            path = candidate;
            continue;
        }
        match seen.get(&candidate) {
            Some(Some(resolved)) => {
                path = resolved.clone();
                continue;
            }
            // The link is being resolved further up: a loop, returned unresolved.
            Some(None) => return Ok((join(&candidate, rest), false)),
            None => {}
        }
        seen.insert(candidate.clone(), None);
        let target =
            fs::read_link(candidate_path).map_err(|error| GoatError::os(&error, candidate_path))?;
        let (resolved, complete) = join_realpath(path, target.as_os_str().as_bytes(), seen)?;
        if !complete {
            return Ok((join(&resolved, rest), false));
        }
        seen.insert(candidate, Some(resolved.clone()));
        path = resolved;
    }
    Ok((path, true))
}

/// posixpath `join(a, b)` for a relative `b`.
fn join(base: &[u8], name: &[u8]) -> Vec<u8> {
    if name.starts_with(b"/") {
        return name.to_vec();
    }
    let mut joined = base.to_vec();
    if !joined.is_empty() && !joined.ends_with(b"/") && !name.is_empty() {
        joined.push(b'/');
    }
    joined.extend_from_slice(name);
    joined
}

/// posixpath `split(p)`.
fn posix_split(path: &[u8]) -> (Vec<u8>, &[u8]) {
    let cut = path
        .iter()
        .rposition(|byte| *byte == b'/')
        .map_or(0, |slash| slash + 1);
    let (head, tail) = path.split_at(cut);
    let mut head = head.to_vec();
    if !head.is_empty() && head.iter().any(|byte| *byte != b'/') {
        while head.ends_with(b"/") {
            head.pop();
        }
    }
    (head, tail)
}

/// posixpath `normpath(p)`.
fn normpath(path: &[u8]) -> Vec<u8> {
    if path.is_empty() {
        return b".".to_vec();
    }
    let leading = if path.starts_with(b"//") && !path.starts_with(b"///") {
        2
    } else {
        usize::from(path.starts_with(b"/"))
    };
    let mut parts: Vec<&[u8]> = Vec::new();
    for part in path.split(|byte| *byte == b'/') {
        if part.is_empty() || part == b"." {
            continue;
        }
        let keep = part != b".."
            || (leading == 0 && parts.is_empty())
            || parts.last().is_some_and(|last| *last == b"..");
        if keep {
            parts.push(part);
        } else {
            parts.pop();
        }
    }
    let mut normal = vec![b'/'; leading];
    normal.extend_from_slice(&parts.join(&b'/'));
    if normal.is_empty() {
        normal.push(b'.');
    }
    normal
}

/// pathlib `str(PurePosixPath(path))`: repeated slashes and `.` components dropped, and a
/// lone `.` for an empty path.
pub fn normalize(path: &str) -> String {
    let (root, parts) = split_root(path);
    let joined = format!("{root}{}", parts.join("/"));
    if joined.is_empty() {
        ".".to_owned()
    } else {
        joined
    }
}

/// pathlib's anchor and parts of a POSIX path.
fn split_root(path: &str) -> (&str, Vec<&str>) {
    let root = if !path.starts_with('/') {
        ""
    } else if path.starts_with("//") && !path.starts_with("///") {
        "//"
    } else {
        "/"
    };
    let parts = path
        .split('/')
        .filter(|part| !part.is_empty() && *part != ".")
        .collect();
    (root, parts)
}

/// pathlib `PurePath(path).name`: the last component, or `""`.
pub fn name(path: &str) -> &str {
    path.split('/')
        .rev()
        .find(|part| !part.is_empty() && *part != ".")
        .unwrap_or("")
}

/// pathlib `PurePath(path).stem` (Python 3.12): the name without its last suffix.
pub fn stem(path: &str) -> &str {
    let name = name(path);
    match suffix_start(name) {
        Some(dot) => &name[..dot],
        None => name,
    }
}

/// pathlib `PurePath(path).suffix` (Python 3.12): the last `.ext` of the name, or `""`.
pub fn suffix(path: &str) -> &str {
    let name = name(path);
    suffix_start(name).map_or("", |dot| &name[dot..])
}

fn suffix_start(name: &str) -> Option<usize> {
    name.rfind('.')
        .filter(|dot| *dot > 0 && *dot + 1 < name.len())
}

/// `default_out(src, suffix, ext)`: `{parent}/{stem}.{suffix}.{ext}` beside the source.
pub fn default_out(source: &str, suffix: &str, ext: &str) -> Result<String, GoatError> {
    let (root, mut parts) = split_root(source);
    let Some(last) = parts.last_mut() else {
        return Err(GoatError::value_error(format!(
            "PosixPath({}) has an empty name",
            crate::py::repr_str(&normalize(source))
        )));
    };
    let renamed = format!("{}.{suffix}.{ext}", stem(last));
    *last = &renamed;
    Ok(format!("{root}{}", parts.join("/")))
}

/// The path every command's output gets, for an [`Output`] to publish: the parent directory
/// resolved and created, and the last component kept as given. A symlink there, dangling or
/// not, is then refused by the publish instead of followed to wherever it points.
pub fn new_output(path: &str) -> Result<PathBuf, GoatError> {
    let (parent, name) = output_parts(path)?;
    mkdir_parents(&parent)?;
    Ok(parent.join(name))
}

/// What [`new_output`] and an [`Output`] would do with `path`, creating nothing: the path, or
/// the error the publish gives when something already has its name.
pub fn check_new_output(path: &str) -> Result<PathBuf, GoatError> {
    let (parent, name) = output_parts(path)?;
    let target = parent.join(name);
    if fs::symlink_metadata(&target).is_ok() {
        return Err(GoatError::os(
            &io::Error::from_raw_os_error(libc::EEXIST),
            &target,
        ));
    }
    Ok(target)
}

/// `path`'s parent directory, resolved, and its last component as given.
fn output_parts(path: &str) -> Result<(PathBuf, OsString), GoatError> {
    let expanded = expanduser(path);
    let Some(name) = expanded.file_name() else {
        return Err(GoatError::message(format!(
            "output path names no file: {path}"
        )));
    };
    let parent = expanded
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    Ok((resolve_lenient(parent)?, name.to_owned()))
}

/// `out_dir(a, src, suffix)`: the requested directory, or `{stem}_{suffix}` in the working
/// directory, resolved and created.
pub fn out_dir(requested: Option<&str>, source: &str, suffix: &str) -> Result<PathBuf, GoatError> {
    let directory = match requested.filter(|requested| !requested.is_empty()) {
        Some(requested) => requested.to_owned(),
        None => format!("{}_{suffix}", stem(source)),
    };
    let resolved = resolve_lenient(&expanduser(&directory))?;
    mkdir_parents(&resolved)?;
    Ok(resolved)
}

/// pathlib `Path(path).mkdir(parents=True, exist_ok=True)`, naming the directory whose
/// creation failed. An empty path is pathlib's `.`.
pub fn mkdir_parents(path: &Path) -> Result<(), GoatError> {
    let path = if path.as_os_str().is_empty() {
        Path::new(".")
    } else {
        path
    };
    match fs::create_dir(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            match path.parent() {
                Some(parent) if parent != path && !parent.as_os_str().is_empty() => {
                    mkdir_parents(parent)?;
                }
                _ => return Err(GoatError::os(&error, path)),
            }
            match fs::create_dir(path) {
                Ok(()) => Ok(()),
                Err(_) if path.is_dir() => Ok(()),
                Err(error) => Err(GoatError::os(&error, path)),
            }
        }
        Err(_) if path.is_dir() => Ok(()),
        Err(error) => Err(GoatError::os(&error, path)),
    }
}

/// How [`Output::publish`] put a file in place.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Published {
    /// Renamed or linked into place complete: a write cut short leaves nothing at the
    /// destination.
    Whole,
    /// Renamed complete over an empty file of its own that held the name first, on a volume
    /// that can neither rename without replacing nor link (exFAT).
    Reserved,
    /// Written at its name directly, on a volume that cannot rename files at all.
    InPlace,
}

impl Published {
    /// The warning a receipt carries when the output did not arrive whole in one step.
    fn warning(self) -> Option<&'static str> {
        match self {
            Published::Whole => None,
            Published::Reserved => Some(
                "This volume cannot rename a file without replacing another, so an empty file held the output's name until the finished file replaced it: a run killed outright in between leaves that empty file, and the next pdf-goat command removes it.",
            ),
            Published::InPlace => Some(
                "This volume cannot rename files, so the output was written at its name directly: a write cut short there would leave a partial file.",
            ),
        }
    }
}

/// The directory under the state directory where each write records the files it makes.
const JOURNALS: &str = "writes";

/// Who may read a new output.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Access {
    /// Its owner alone (mode 0600): what redaction and encryption write.
    Owner,
    /// Its owner alone, and nowhere on disk under any name until it is complete, on a volume
    /// that clones files (APFS): decrypted pages. Its temporary file is unlinked as soon as it
    /// is made, so a run killed at any point leaves nothing behind, and the finished file is
    /// cloned to its name. Another volume has no way to name a file that has none (HFS+ and
    /// exFAT clone nothing, and macOS links no open file), so there it is an [`Access::Owner`]
    /// file, which the next command removes when a run is killed outright.
    Secret,
    /// Whoever the mode a new file gets (0666 less the umask) lets read it.
    Default,
}

/// A new file on its way to `path`. Every command's output goes through one: its bytes reach
/// disk in a private temporary file beside `path` first, which [`Output::publish`] then gives
/// `path`'s name without replacing anything there: a source, a hard link, a symlink (dangling
/// or not), or an older output. So no command writes over its input or another file, and a
/// write cut short leaves nothing at `path`.
///
/// The final name appears through a rename that refuses an existing one, a hard link where
/// the volume has no such rename, or, on a volume with neither (exFAT), a rename over an empty
/// file of this write's own that took the name with `O_EXCL` first. Only a volume that cannot
/// rename at all gets the bytes copied in at the name itself. The last two warn in the receipt.
///
/// A write removes only files it made itself: on every error, and when a signal ends the
/// process, every write running then. Each write records the name of each file it makes in a
/// journal of its own under the state directory, locked while the write runs, before it
/// creates the file with `O_EXCL`: a temporary file's name holds a random token, so no file of
/// anyone else's has it, and the empty file that takes an output's name on exFAT is recorded
/// as that. The next command removes what a journal nobody holds names, the empty file only
/// while it is still empty, and then the journal: what a write killed outright (SIGKILL) left.
/// Names, not inodes, identify the files, because exFAT gives a file a new inode when it is
/// written. An [`Access::Secret`] output on a volume that clones files has no name at all until
/// it is complete.
pub struct Output {
    path: PathBuf,
    temporary: PathBuf,
    file: fs::File,
    /// The temporary file was unlinked once made: its bytes are reached only through `file`,
    /// and a clone gives them the output's name.
    unlinked: bool,
    /// Whether the temporary file is gone: published or removed.
    done: bool,
    guard: cleanup::Guard,
    /// Held while the write lasts: dropping it ends the record.
    journal: Option<Journal>,
}

impl std::fmt::Debug for Output {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Output")
            .field("path", &self.path)
            .field("temporary", &self.temporary)
            .finish_non_exhaustive()
    }
}

impl Output {
    /// Plans a new file at `path`, refusing a `path` that already names anything.
    pub fn new(ctx: &Ctx, path: impl Into<PathBuf>, access: Access) -> Result<Self, GoatError> {
        Self::plan(ctx, path.into(), access, false)
    }

    /// [`Output::new`] for a writer that picks its format from the name it writes to: the
    /// temporary file ends in the extension `path` has.
    pub fn named_like(
        ctx: &Ctx,
        path: impl Into<PathBuf>,
        access: Access,
    ) -> Result<Self, GoatError> {
        Self::plan(ctx, path.into(), access, true)
    }

    fn plan(ctx: &Ctx, path: PathBuf, access: Access, extension: bool) -> Result<Self, GoatError> {
        // What a write killed outright left goes first: an empty file holding this very name
        // among it, so the same command can run again.
        let journals = ctx.home().join(JOURNALS);
        sweep(&journals);
        if fs::symlink_metadata(&path).is_ok() {
            return Err(GoatError::os(
                &io::Error::from_raw_os_error(libc::EEXIST),
                &path,
            ));
        }
        let directory = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or(Path::new("."))
            .to_path_buf();
        let mut guard = cleanup::Guard::arm();
        let mut journal = Journal::open(&journals);
        if let Some(journal) = &journal {
            guard.add(&journal.path);
        }
        let mode = match access {
            Access::Owner | Access::Secret => 0o600,
            Access::Default => 0o666,
        };
        let extension = path.extension().filter(|_| extension);
        let (temporary, file) = temporary_in(&directory, &path, mode, extension, journal.as_mut())?;
        guard.add(&temporary);
        let unlinked =
            access == Access::Secret && clones(&directory) && fs::remove_file(&temporary).is_ok();
        Ok(Self {
            path,
            temporary,
            file,
            unlinked,
            done: false,
            guard,
            journal,
        })
    }

    /// The temporary file, for a writer that takes a path. An [`Access::Secret`] output may
    /// have none: a writer that takes a path writes [`Access::Owner`] files.
    pub fn temporary(&self) -> &Path {
        &self.temporary
    }

    /// The name the file will have.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Appends `bytes` to the temporary file.
    pub fn write_all(&mut self, bytes: &[u8]) -> Result<(), GoatError> {
        self.file
            .write_all(bytes)
            .map_err(|error| GoatError::os(&error, &self.path))
    }

    /// Appends the contents of the file at `from`, read as it streams.
    pub fn copy_from(&mut self, from: &Path) -> Result<(), GoatError> {
        let mut source = fs::File::open(from).map_err(|error| GoatError::os(&error, from))?;
        io::copy(&mut source, &mut self.file)
            .map(drop)
            .map_err(|error| GoatError::os_pair(&error, from, &self.path))
    }

    /// Flushes the finished temporary file to disk and gives it its name, noting in `ctx` the
    /// warning a receipt carries when that took more than one step.
    pub fn publish(mut self, ctx: &Ctx) -> Result<(), GoatError> {
        // A writer that took the path may have replaced the file the handle names; a file with
        // no name has only the handle.
        let synced = if self.unlinked {
            self.file.sync_all()
        } else {
            fs::File::open(&self.temporary).and_then(|file| file.sync_all())
        };
        if let Err(error) = synced {
            return Err(self.fail(&error));
        }
        let published = self.place()?;
        if let Some(warning) = published.warning() {
            ctx.note(warning);
        }
        Ok(())
    }

    fn place(&mut self) -> Result<Published, GoatError> {
        if self.unlinked {
            return match clone_new(&self.file, &self.path) {
                Ok(()) => Ok(self.placed(Published::Whole)),
                Err(error) => Err(self.fail(&error)),
            };
        }
        match rename_new(&self.temporary, &self.path) {
            Ok(()) => return Ok(self.placed(Published::Whole)),
            Err(error) if !unsupported(&error) => return Err(self.fail(&error)),
            Err(_) => {}
        }
        match fs::hard_link(&self.temporary, &self.path) {
            Ok(()) => {
                // The output is in place; a temporary name a failed unlink leaves is journaled.
                let _ = fs::remove_file(&self.temporary);
                return Ok(self.placed(Published::Whole));
            }
            Err(error) if unsupported(&error) || error.raw_os_error() == Some(libc::EPERM) => {}
            Err(error) => return Err(self.fail(&error)),
        }
        // Take the name with an empty file of this write's own, which a signal may then remove:
        // nothing that was there before is ever pointed at. It is recorded first, so a write
        // killed between the two leaves a record of a name it may not have taken, and a sweep
        // removes the file there only while it is empty.
        if let Some(journal) = &mut self.journal {
            journal.record(Record::Reserve, &self.path);
        }
        if let Err(error) = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&self.path)
        {
            if let Some(journal) = &mut self.journal {
                journal.record(Record::Taken, &self.path);
            }
            return Err(self.fail(&error));
        }
        self.guard.add(&self.path);
        match fs::rename(&self.temporary, &self.path) {
            Ok(()) => Ok(self.placed(Published::Reserved)),
            Err(error) if unsupported(&error) => {
                let copied = fs::File::open(&self.temporary).and_then(|mut from| {
                    let mut to = fs::OpenOptions::new().write(true).open(&self.path)?;
                    io::copy(&mut from, &mut to)?;
                    to.sync_all()
                });
                if let Err(error) = copied {
                    let _ = fs::remove_file(&self.path);
                    return Err(self.fail(&error));
                }
                let _ = fs::remove_file(&self.temporary);
                Ok(self.placed(Published::InPlace))
            }
            Err(error) => {
                let _ = fs::remove_file(&self.path);
                Err(self.fail(&error))
            }
        }
    }

    fn placed(&mut self, published: Published) -> Published {
        self.done = true;
        self.guard.clear();
        published
    }

    /// Removes the temporary file after `error`, saying so when that fails too.
    fn fail(&mut self, error: &io::Error) -> GoatError {
        self.done = true;
        if self.unlinked {
            return GoatError::os(error, &self.path);
        }
        match fs::remove_file(&self.temporary) {
            Ok(()) => GoatError::os(error, &self.path),
            Err(cleanup) => GoatError::message(format!(
                "candidate write failed ({error}); temporary file cleanup failed at {} ({cleanup})",
                self.temporary.display()
            )),
        }
    }
}

impl Drop for Output {
    fn drop(&mut self) {
        // A write that never reached `publish` failed: its temporary file goes, and a failed
        // cleanup must not hide the verb's own error.
        if !self.done {
            let _ = fs::remove_file(&self.temporary);
        }
    }
}

/// Publishes `bytes` as a new file at `path` through an [`Output`].
pub fn write_new(ctx: &Ctx, path: &Path, access: Access, bytes: &[u8]) -> Result<(), GoatError> {
    let mut output = Output::new(ctx, path, access)?;
    output.write_all(bytes)?;
    output.publish(ctx)
}

/// Gives the whole of `file`, which may have no name, a new name in `directory` (created,
/// owner-only, if missing): `{stem}.{token}.{extension}`, `token` sixteen random hex digits.
/// A clone where the volume clones files, else a copy made a piece at a time; owner-only
/// either way, and kept: no journal records it, so no later command removes it. Returns the
/// name.
pub fn keep_whole(
    file: &fs::File,
    directory: &Path,
    stem: &str,
    extension: &str,
) -> io::Result<PathBuf> {
    use std::hash::{BuildHasher, Hasher};
    use std::io::Seek;
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};

    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(directory)?;
    loop {
        let token = std::collections::hash_map::RandomState::new()
            .build_hasher()
            .finish();
        let path = directory.join(format!("{stem}.{token:016x}.{extension}"));
        match clone_new(file, &path) {
            Ok(()) => {
                fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
                return Ok(path);
            }
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) if !unsupported(&error) && error.raw_os_error() != Some(libc::EXDEV) => {
                return Err(error);
            }
            Err(_) => {}
        }
        let mut copy = match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
        {
            Ok(copy) => copy,
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        };
        let mut source = file;
        source.seek(io::SeekFrom::Start(0))?;
        let copied = io::copy(&mut source, &mut copy).and_then(|_| copy.sync_all());
        if let Err(error) = copied {
            let _ = fs::remove_file(&path);
            return Err(error);
        }
        return Ok(path);
    }
}

/// Whether the volume holding `directory` clones files, so a file with no name can be given
/// one whole: APFS.
#[cfg(target_os = "macos")]
fn clones(directory: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt;

    let Ok(name) = std::ffi::CString::new(directory.as_os_str().as_bytes()) else {
        return false;
    };
    // SAFETY: an all-zero statfs is valid: it holds integers and byte arrays only.
    let mut info: libc::statfs = unsafe { std::mem::zeroed() };
    // SAFETY: `name` is NUL-terminated and statfs writes one `libc::statfs` into `info`.
    if unsafe { libc::statfs(name.as_ptr(), &raw mut info) } != 0 {
        return false;
    }
    // SAFETY: the kernel NUL-terminates the type name within the array.
    let kind = unsafe { std::ffi::CStr::from_ptr(info.f_fstypename.as_ptr()) };
    kind.to_bytes() == b"apfs"
}

#[cfg(not(target_os = "macos"))]
fn clones(_directory: &Path) -> bool {
    false
}

/// Gives the file `file` holds the name `to` whole, as a clone, refusing a name that exists.
#[cfg(target_os = "macos")]
fn clone_new(file: &fs::File, to: &Path) -> io::Result<()> {
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::io::AsRawFd;

    let name = std::ffi::CString::new(to.as_os_str().as_bytes())
        .map_err(|_| io::Error::from_raw_os_error(libc::EINVAL))?;
    // SAFETY: the descriptor is open for the call and `name` is NUL-terminated.
    if unsafe { libc::fclonefileat(file.as_raw_fd(), libc::AT_FDCWD, name.as_ptr(), 0) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(not(target_os = "macos"))]
fn clone_new(_file: &fs::File, _to: &Path) -> io::Result<()> {
    Err(io::Error::from_raw_os_error(libc::ENOTSUP))
}

/// An error a volume gives for an operation it does not implement.
fn unsupported(error: &io::Error) -> bool {
    matches!(
        error.raw_os_error(),
        Some(libc::ENOTSUP | libc::EOPNOTSUPP | libc::EINVAL | libc::ENOSYS)
    )
}

/// A new file `.pdf-goat.{pid}.{token}.part` in `directory` with `mode` (before the umask),
/// `token` sixteen random hex digits: recorded in `journal` before it is created, and created
/// only if no file has the name, so the name is this write's alone. Short, so any name the
/// volume allows for the output can be published. With an `extension`, the name ends in it:
/// `.pdf-goat.{pid}.{token}.part.aiff`.
fn temporary_in(
    directory: &Path,
    path: &Path,
    mode: u32,
    extension: Option<&std::ffi::OsStr>,
    mut journal: Option<&mut Journal>,
) -> Result<(PathBuf, fs::File), GoatError> {
    use std::hash::{BuildHasher, Hasher};

    loop {
        // Each RandomState is seeded from the system's randomness.
        let token = std::collections::hash_map::RandomState::new()
            .build_hasher()
            .finish();
        let mut name = std::ffi::OsString::from(format!(
            ".pdf-goat.{}.{token:016x}.part",
            std::process::id()
        ));
        if let Some(extension) = extension {
            name.push(".");
            name.push(extension);
        }
        let temporary = directory.join(name);
        if let Some(journal) = journal.as_deref_mut() {
            journal.record(Record::Made, &temporary);
        }
        // Readable too: a clone reads the file it names.
        let created = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .mode(mode)
            .open(&temporary);
        if created.is_err()
            && let Some(journal) = journal.as_deref_mut()
        {
            journal.record(Record::Taken, &temporary);
        }
        match created {
            Ok(file) => return Ok((temporary, file)),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(GoatError::os(&error, path)),
        }
    }
}

/// What a journal line says about the file at a name.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Record {
    /// A temporary file the write is about to create, at a name no one else's file has.
    Made,
    /// The empty file the write is about to create at an output's own name.
    Reserve,
    /// A [`WorkDir`] about to be created, at a name no one else's directory has.
    Folder,
    /// A name the write's create found taken, or could not create: not the write's file.
    Taken,
}

impl Record {
    const ALL: [Record; 4] = [Record::Made, Record::Reserve, Record::Folder, Record::Taken];

    fn word(self) -> &'static str {
        match self {
            Record::Made => "made",
            Record::Reserve => "reserve",
            Record::Folder => "folder",
            Record::Taken => "taken",
        }
    }
}

/// A directory a command works in, at `{prefix}{token}` in a parent directory, `token` sixteen
/// random hex digits: removed with what it holds when dropped, and recorded in a journal like
/// an [`Output`]'s temporary file, so a command killed outright (SIGKILL) leaves it to the
/// next command to remove.
#[derive(Debug)]
pub struct WorkDir {
    path: PathBuf,
    /// Held while the directory lasts; dropped after it is removed.
    _journal: Option<Journal>,
}

impl WorkDir {
    pub fn new(ctx: &Ctx, parent: &Path, prefix: &str) -> Result<WorkDir, GoatError> {
        use std::hash::{BuildHasher, Hasher};
        use std::os::unix::fs::DirBuilderExt;

        let journals = ctx.home().join(JOURNALS);
        sweep(&journals);
        let mut journal = Journal::open(&journals);
        loop {
            let token = std::collections::hash_map::RandomState::new()
                .build_hasher()
                .finish();
            let path = parent.join(format!("{prefix}{token:016x}"));
            if let Some(journal) = journal.as_mut() {
                journal.record(Record::Folder, &path);
            }
            match fs::DirBuilder::new().mode(0o700).create(&path) {
                Ok(()) => {
                    return Ok(WorkDir {
                        path,
                        _journal: journal,
                    });
                }
                Err(error) => {
                    if let Some(journal) = journal.as_mut() {
                        journal.record(Record::Taken, &path);
                    }
                    if error.kind() != io::ErrorKind::AlreadyExists {
                        return Err(GoatError::os(&error, parent));
                    }
                }
            }
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for WorkDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

/// The files one write made, recorded as it makes them, in a file it holds locked while it
/// runs; removed when the write ends.
#[derive(Debug)]
struct Journal {
    file: fs::File,
    path: PathBuf,
}

impl Journal {
    /// `None` when the state directory cannot hold a journal: a write killed outright then
    /// leaves its temporary file for the user to remove.
    fn open(directory: &Path) -> Option<Journal> {
        use std::os::unix::fs::DirBuilderExt;
        use std::os::unix::io::AsRawFd;

        let _ = fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(directory);
        let mut attempt = 0_u64;
        loop {
            let name = format!("{}.{attempt}", std::process::id());
            attempt += 1;
            // Locked under a name sweeps ignore, then renamed: a sweep never sees it unlocked.
            let staging = directory.join(format!("{name}.new"));
            let file = match fs::OpenOptions::new()
                .read(true)
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&staging)
            {
                Ok(file) => file,
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(_) => return None,
            };
            // SAFETY: flock on a descriptor this function owns.
            if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } != 0 {
                let _ = fs::remove_file(&staging);
                return None;
            }
            let path = directory.join(format!("{name}.journal"));
            match rename_new(&staging, &path) {
                Ok(()) => return Some(Journal { file, path }),
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                    let _ = fs::remove_file(&staging);
                }
                Err(_) => {
                    let _ = fs::remove_file(&staging);
                    return None;
                }
            }
        }
    }

    /// Records what the write is about to do or found at `path`, as an absolute path.
    fn record(&mut self, record: Record, path: &Path) {
        let path = if path.is_absolute() {
            path.to_path_buf()
        } else {
            match std::env::current_dir() {
                Ok(cwd) => cwd.join(path),
                Err(_) => return,
            }
        };
        let hex: String = path
            .as_os_str()
            .as_bytes()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        let _ = writeln!(self.file, "{} {hex}", record.word());
    }
}

impl Drop for Journal {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
        // The last journal out takes the directory with it; another write's keeps it.
        if let Some(directory) = self.path.parent() {
            let _ = fs::remove_dir(directory);
        }
    }
}

/// Removes what writes killed outright left, from the state directory `home`: what each
/// command does first.
pub(crate) fn sweep_writes(home: &Path) {
    sweep(&home.join(JOURNALS));
}

/// Removes what writes killed outright left: for each journal in `directory` that no live
/// write holds, the files it records making (a regular file at a temporary name of its own,
/// and an output's name while the file there is still empty) unless it found the name taken,
/// then the journal.
fn sweep(directory: &Path) {
    use std::io::Read;
    use std::os::unix::fs::MetadataExt;
    use std::os::unix::io::AsRawFd;

    let Ok(entries) = fs::read_dir(directory) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let journal = path.extension() == Some(std::ffi::OsStr::new("journal"));
        let staging = path.extension() == Some(std::ffi::OsStr::new("new"));
        if !journal && !staging {
            continue;
        }
        let Ok(mut file) = fs::OpenOptions::new().read(true).open(&path) else {
            continue;
        };
        // SAFETY: flock on a descriptor this function owns.
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            continue;
        }
        let mut text = String::new();
        if journal && file.read_to_string(&mut text).is_ok() {
            let records: Vec<(Record, PathBuf)> = text
                .lines()
                .filter_map(|line| {
                    let (word, hex) = line.split_once(' ')?;
                    let record = Record::ALL
                        .into_iter()
                        .find(|record| record.word() == word)?;
                    Some((record, unhex(hex)?))
                })
                .collect();
            for (record, recorded) in &records {
                let taken = records
                    .iter()
                    .any(|(other, name)| *other == Record::Taken && name == recorded);
                let ours = match record {
                    Record::Made => !taken,
                    Record::Reserve => {
                        !taken && fs::symlink_metadata(recorded).is_ok_and(|meta| meta.len() == 0)
                    }
                    Record::Folder => {
                        if !taken && fs::symlink_metadata(recorded).is_ok_and(|meta| meta.is_dir())
                        {
                            let _ = fs::remove_dir_all(recorded);
                        }
                        false
                    }
                    Record::Taken => false,
                };
                if ours
                    && fs::symlink_metadata(recorded).is_ok_and(|meta| meta.file_type().is_file())
                {
                    let _ = fs::remove_file(recorded);
                }
            }
            // Journals of earlier versions name each file by its device and inode, recorded
            // once it existed: the file at the name is that file only while both still match.
            for line in text.lines() {
                let mut fields = line.split(' ');
                let (Some(dev), Some(ino), Some(hex), None) =
                    (fields.next(), fields.next(), fields.next(), fields.next())
                else {
                    continue;
                };
                let (Ok(dev), Ok(ino), Some(recorded)) =
                    (dev.parse::<u64>(), ino.parse::<u64>(), unhex(hex))
                else {
                    continue;
                };
                if fs::symlink_metadata(&recorded).is_ok_and(|meta| {
                    meta.file_type().is_file() && meta.dev() == dev && meta.ino() == ino
                }) {
                    let _ = fs::remove_file(&recorded);
                }
            }
        }
        let _ = fs::remove_file(&path);
    }
}

/// The path a journal line spells in hex.
fn unhex(hex: &str) -> Option<PathBuf> {
    let bytes = (0..hex.len())
        .step_by(2)
        .map(|at| u8::from_str_radix(hex.get(at..at + 2)?, 16).ok())
        .collect::<Option<Vec<u8>>>()?;
    Some(PathBuf::from(OsString::from_vec(bytes)))
}

/// While writes run, the signals that end a process first remove the files they made.
mod cleanup {
    use std::os::unix::ffi::OsStrExt;
    use std::path::Path;
    use std::ptr;
    use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicU8, AtomicUsize, Ordering};
    use std::sync::{Mutex, PoisonError};

    const SIGNALS: [libc::c_int; 6] = [
        libc::SIGHUP,
        libc::SIGINT,
        libc::SIGQUIT,
        libc::SIGTERM,
        libc::SIGXCPU,
        libc::SIGXFSZ,
    ];
    /// The longest path the system calls accept, terminator included.
    const CAPACITY: usize = libc::PATH_MAX as usize;

    /// A file a running write made, which a signal removes while it is armed. A handler can
    /// read only memory that stays put, so slots are never freed: a write that ends hands
    /// its slots to later writes.
    struct Slot {
        taken: AtomicBool,
        armed: AtomicBool,
        /// Odd while the path is being written, so a handler reading it then skips it.
        version: AtomicUsize,
        path: [AtomicU8; CAPACITY],
        next: AtomicPtr<Slot>,
    }

    /// Every slot made so far, newest first.
    static SLOTS: AtomicPtr<Slot> = AtomicPtr::new(ptr::null_mut());

    /// How many writes run, and the handlers the first of them replaced.
    static HANDLERS: Mutex<(usize, Vec<(libc::c_int, libc::sigaction)>)> =
        Mutex::new((0, Vec::new()));

    extern "C" fn remove_and_end(signal: libc::c_int) {
        let mut slot = SLOTS.load(Ordering::SeqCst);
        while !slot.is_null() {
            // SAFETY: slots are leaked and never freed, so every pointer on the list stays
            // valid for the life of the process.
            let current = unsafe { &*slot };
            if current.armed.swap(false, Ordering::SeqCst) {
                let before = current.version.load(Ordering::SeqCst);
                let mut path = [0u8; CAPACITY];
                for (byte, stored) in path.iter_mut().zip(&current.path) {
                    *byte = stored.load(Ordering::Relaxed);
                }
                // A path rewritten while it was read belongs to no one whole.
                if before % 2 == 0 && current.version.load(Ordering::SeqCst) == before {
                    // SAFETY: `path` is NUL-terminated (`add` writes the terminator), and
                    // unlink is async-signal-safe.
                    unsafe { libc::unlink(path.as_ptr().cast()) };
                }
            }
            slot = current.next.load(Ordering::SeqCst);
        }
        // SAFETY: restoring the default action and raising again are async-signal-safe; the
        // process then ends the way the signal would have ended it.
        unsafe {
            libc::signal(signal, libc::SIG_DFL);
            libc::raise(signal);
        }
    }

    /// A free slot, or a new one put on the list.
    fn take() -> &'static Slot {
        let mut slot = SLOTS.load(Ordering::SeqCst);
        while !slot.is_null() {
            // SAFETY: as in `remove_and_end`, slots live as long as the process.
            let current: &'static Slot = unsafe { &*slot };
            if !current.taken.swap(true, Ordering::SeqCst) {
                return current;
            }
            slot = current.next.load(Ordering::SeqCst);
        }
        let new: &'static Slot = Box::leak(Box::new(Slot {
            taken: AtomicBool::new(true),
            armed: AtomicBool::new(false),
            version: AtomicUsize::new(0),
            path: [const { AtomicU8::new(0) }; CAPACITY],
            next: AtomicPtr::new(ptr::null_mut()),
        }));
        let mut head = SLOTS.load(Ordering::SeqCst);
        loop {
            new.next.store(head, Ordering::SeqCst);
            match SLOTS.compare_exchange_weak(
                head,
                ptr::from_ref(new).cast_mut(),
                Ordering::SeqCst,
                Ordering::SeqCst,
            ) {
                Ok(_) => return new,
                Err(now) => head = now,
            }
        }
    }

    /// The files one write made, removed if a signal ends the process before the write
    /// does. The handlers stay installed while any write runs.
    pub(super) struct Guard {
        slots: Vec<&'static Slot>,
    }

    impl Guard {
        pub(super) fn arm() -> Guard {
            let mut handlers = HANDLERS.lock().unwrap_or_else(PoisonError::into_inner);
            if handlers.0 == 0 {
                for signal in SIGNALS {
                    // SAFETY: zeroed is a valid sigaction; sigaction reads `action` and
                    // writes `old`.
                    unsafe {
                        let mut action: libc::sigaction = std::mem::zeroed();
                        action.sa_sigaction = remove_and_end as extern "C" fn(libc::c_int) as usize;
                        libc::sigemptyset(&mut action.sa_mask);
                        let mut old: libc::sigaction = std::mem::zeroed();
                        if libc::sigaction(signal, &action, &mut old) != 0 {
                            continue;
                        }
                        // A signal the process ignores (nohup) stays ignored.
                        if old.sa_sigaction == libc::SIG_IGN {
                            libc::sigaction(signal, &old, std::ptr::null_mut());
                            continue;
                        }
                        handlers.1.push((signal, old));
                    }
                }
            }
            handlers.0 += 1;
            Guard { slots: Vec::new() }
        }

        /// Adds `path`, a file this write made, to those a signal removes.
        pub(super) fn add(&mut self, path: &Path) {
            let bytes = path.as_os_str().as_bytes();
            // Longer paths, or ones with a NUL, cannot reach unlink at all.
            if bytes.len() >= CAPACITY || bytes.contains(&0) {
                return;
            }
            let slot = take();
            slot.version.fetch_add(1, Ordering::SeqCst);
            for (stored, byte) in slot.path.iter().zip(bytes.iter().chain([&0])) {
                stored.store(*byte, Ordering::Relaxed);
            }
            slot.version.fetch_add(1, Ordering::SeqCst);
            slot.armed.store(true, Ordering::SeqCst);
            self.slots.push(slot);
        }

        /// The output is in place: a signal now removes nothing of this write's.
        pub(super) fn clear(&mut self) {
            for slot in self.slots.drain(..) {
                slot.armed.store(false, Ordering::SeqCst);
                slot.taken.store(false, Ordering::SeqCst);
            }
        }
    }

    impl Drop for Guard {
        fn drop(&mut self) {
            self.clear();
            let mut handlers = HANDLERS.lock().unwrap_or_else(PoisonError::into_inner);
            handlers.0 -= 1;
            if handlers.0 == 0 {
                for (signal, old) in handlers.1.drain(..) {
                    // SAFETY: `old` is the action sigaction returned for this signal.
                    unsafe { libc::sigaction(signal, &old, std::ptr::null_mut()) };
                }
            }
        }
    }
}

/// `rename` that fails with `EEXIST` instead of replacing whatever `to` names.
#[cfg(target_os = "macos")]
fn rename_new(from: &Path, to: &Path) -> io::Result<()> {
    let from = std::ffi::CString::new(from.as_os_str().as_bytes())?;
    let to = std::ffi::CString::new(to.as_os_str().as_bytes())?;
    // SAFETY: both pointers are NUL-terminated paths that outlive the call.
    match unsafe { libc::renamex_np(from.as_ptr(), to.as_ptr(), libc::RENAME_EXCL) } {
        0 => Ok(()),
        _ => Err(io::Error::last_os_error()),
    }
}

/// `rename` that fails with `EEXIST` instead of replacing whatever `to` names.
#[cfg(target_os = "linux")]
fn rename_new(from: &Path, to: &Path) -> io::Result<()> {
    let from = std::ffi::CString::new(from.as_os_str().as_bytes())?;
    let to = std::ffi::CString::new(to.as_os_str().as_bytes())?;
    // SAFETY: both pointers are NUL-terminated paths that outlive the call.
    match unsafe {
        libc::renameat2(
            libc::AT_FDCWD,
            from.as_ptr(),
            libc::AT_FDCWD,
            to.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    } {
        0 => Ok(()),
        _ => Err(io::Error::last_os_error()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Leaves `journal` as a write killed outright leaves it: on disk, unlocked.
    fn killed(journal: Journal, journals: &Path) {
        let record = fs::read(&journal.path).expect("journal bytes");
        let journal_path = journal.path.clone();
        drop(journal);
        fs::create_dir_all(journals).expect("journal directory");
        fs::write(&journal_path, record).expect("unlocked journal");
    }

    #[test]
    fn a_write_removes_only_the_files_a_write_killed_outright_recorded() {
        let home = tempfile::tempdir().expect("state directory");
        let out = tempfile::tempdir().expect("output directory");
        let ctx = Ctx::new(home.path());
        let journals = home.path().join(JOURNALS);
        let mut journal = Journal::open(&journals).expect("journal");
        // Its temporary file, written since: exFAT gives a file a new inode when it is written,
        // so only the name says it is the write's.
        let (left, _) = temporary_in(
            out.path(),
            &out.path().join("a.pdf"),
            0o600,
            None,
            Some(&mut journal),
        )
        .expect("temporary");
        fs::remove_file(&left).expect("remove");
        fs::write(&left, b"half a page").expect("rewritten");
        // A name the write found taken: the file there is someone else's and stays.
        let taken = out.path().join(".pdf-goat.1.00000000000000aa.part");
        fs::write(&taken, b"user data").expect("taken");
        journal.record(Record::Made, &taken);
        journal.record(Record::Taken, &taken);
        // An output's name it took with an empty file: the empty file goes, and a finished
        // output that replaced it stays.
        let reserved = out.path().join("reserved.pdf");
        journal.record(Record::Reserve, &reserved);
        fs::write(&reserved, b"").expect("reservation");
        let finished = out.path().join("finished.pdf");
        journal.record(Record::Reserve, &finished);
        fs::write(&finished, b"%PDF-1.7 finished").expect("finished");
        killed(journal, &journals);
        // Files that look like temporaries but no journal names: the user's.
        let lookalikes = [".notes.2024-01-02.part", ".pdf-goat.99999999.0.part"];
        for name in lookalikes {
            fs::write(out.path().join(name), b"user data").expect("lookalike");
        }
        write_new(
            &ctx,
            &out.path().join("candidate.pdf"),
            Access::Owner,
            b"complete",
        )
        .expect("publish");
        assert!(!left.exists(), "the killed write's temporary file stays");
        assert_eq!(fs::read(&taken).expect("kept"), b"user data");
        assert!(
            !reserved.exists(),
            "the killed write's empty reservation stays"
        );
        assert_eq!(fs::read(&finished).expect("kept"), b"%PDF-1.7 finished");
        for name in lookalikes {
            assert!(out.path().join(name).exists(), "{name} was removed");
        }
        assert!(!journals.exists(), "journals left behind");
    }

    #[test]
    fn a_work_directory_a_kill_left_goes_with_the_next_command() {
        let home = tempfile::tempdir().expect("state directory");
        let parent = tempfile::tempdir().expect("parent directory");
        let ctx = Ctx::new(home.path());
        let journals = home.path().join(JOURNALS);
        // Dropped, a work directory goes with what it holds.
        let done = WorkDir::new(&ctx, parent.path(), ".pdf-goat-office-").expect("work");
        fs::write(done.path().join("input.docx"), b"the user's document").expect("input");
        let done_path = done.path().to_path_buf();
        drop(done);
        assert!(!done_path.exists(), "a dropped work directory stays");
        // Killed outright, it stays until the next command; a directory of the user's that
        // looks like one stays for good.
        let work = WorkDir::new(&ctx, parent.path(), ".pdf-goat-office-").expect("work");
        fs::create_dir(work.path().join("profile")).expect("profile");
        fs::write(work.path().join("input.docx"), b"the user's document").expect("input");
        let left = work.path().to_path_buf();
        let lookalike = parent.path().join(".pdf-goat-office-0123456789abcdef");
        fs::create_dir(&lookalike).expect("lookalike");
        let mut work = std::mem::ManuallyDrop::new(work);
        killed(work._journal.take().expect("journal"), &journals);
        assert!(left.exists());
        write_new(
            &ctx,
            &parent.path().join("next.pdf"),
            Access::Owner,
            b"next",
        )
        .expect("the next command");
        assert!(!left.exists(), "the killed command's work directory stays");
        assert!(lookalike.exists(), "the user's directory was removed");
        assert!(!journals.exists(), "journals left behind");
    }

    #[test]
    fn a_journal_from_an_earlier_version_still_removes_the_files_it_recorded() {
        // Earlier versions recorded each file's device and inode; a run of one killed outright
        // left its temporary file, which the new sweep used to leave for good.
        use std::os::unix::fs::MetadataExt;

        let home = tempfile::tempdir().expect("state directory");
        let out = tempfile::tempdir().expect("output directory");
        let ctx = Ctx::new(home.path());
        let journals = home.path().join(JOURNALS);
        fs::create_dir_all(&journals).expect("journals");
        let line = |path: &Path| {
            let meta = fs::metadata(path).expect("recorded file");
            let hex: String = path
                .as_os_str()
                .as_bytes()
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect();
            format!("{} {} {hex}\n", meta.dev(), meta.ino())
        };
        let left = out.path().join(".pdf-goat.4242.0.part");
        fs::write(&left, b"decrypted pages").expect("left");
        // A recorded name that now holds another file: the user's, which stays.
        let replaced = out.path().join(".pdf-goat.4242.1.part");
        fs::write(&replaced, b"first").expect("recorded");
        let mut record = line(&left) + &line(&replaced);
        fs::remove_file(&replaced).expect("remove");
        fs::write(out.path().join("spacer"), b"takes the freed inode").expect("spacer");
        fs::write(&replaced, b"the user's own file").expect("another file");
        record.push_str("not a record\n");
        fs::write(journals.join("4242.0.journal"), record).expect("old journal");
        write_new(&ctx, &out.path().join("next.pdf"), Access::Default, b"next").expect("write");
        assert!(!left.exists(), "the old run's temporary file stays");
        assert_eq!(fs::read(&replaced).expect("kept"), b"the user's own file");
        assert!(!journals.exists(), "the old journal stays");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_secret_output_has_no_name_until_it_is_complete() {
        // Decrypted pages: on APFS nothing in the directory names them while they are written,
        // so no kill can leave them behind.
        use std::os::unix::fs::PermissionsExt;

        let home = tempfile::tempdir().expect("state directory");
        let out = tempfile::tempdir().expect("output directory");
        let ctx = Ctx::new(home.path());
        let path = out.path().join("plain.pdf");
        let mut output = Output::new(&ctx, &path, Access::Secret).expect("plan");
        output.write_all(b"decrypted pages").expect("write");
        let names: Vec<_> = fs::read_dir(out.path())
            .expect("list")
            .map(|entry| entry.expect("entry").file_name())
            .collect();
        assert!(names.is_empty(), "named while written: {names:?}");
        output.publish(&ctx).expect("publish");
        assert_eq!(fs::read(&path).expect("output"), b"decrypted pages");
        let mode = fs::metadata(&path).expect("output").permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        let refused = Output::new(&ctx, &path, Access::Secret).expect_err("the name is taken");
        assert!(refused.to_string().contains("File exists"), "{refused}");
    }

    #[test]
    fn the_same_write_runs_again_over_the_empty_file_a_killed_run_left_at_its_name() {
        // On exFAT a run killed between taking the output's name and filling it leaves an
        // empty file there; running the command again used to fail on it as an existing file.
        let home = tempfile::tempdir().expect("state directory");
        let out = tempfile::tempdir().expect("output directory");
        let ctx = Ctx::new(home.path());
        let journals = home.path().join(JOURNALS);
        let destination = out.path().join("redacted.pdf");
        let mut journal = Journal::open(&journals).expect("journal");
        journal.record(Record::Reserve, &destination);
        fs::write(&destination, b"").expect("reservation");
        killed(journal, &journals);
        write_new(&ctx, &destination, Access::Owner, b"complete").expect("runs again");
        assert_eq!(fs::read(&destination).expect("output"), b"complete");
    }

    #[test]
    fn a_signal_removes_the_files_of_every_write_running_then() {
        // Two writes run at once when the process is told to end: both temporary files and
        // both journals go, where only the first write's used to.
        if let Some(directory) = std::env::var_os("PDF_GOAT_SIGNALLED_WRITES") {
            let directory = PathBuf::from(directory);
            let ctx = Ctx::new(directory.join("home"));
            let mut first =
                Output::new(&ctx, directory.join("first.pdf"), Access::Default).expect("first");
            first.write_all(b"first").expect("write");
            let mut second =
                Output::new(&ctx, directory.join("second.pdf"), Access::Default).expect("second");
            second.write_all(b"second").expect("write");
            // SAFETY: raise has no preconditions.
            unsafe { libc::raise(libc::SIGTERM) };
            unreachable!("SIGTERM ends the process");
        }
        use std::os::unix::process::ExitStatusExt;
        let directory = tempfile::tempdir().expect("directory");
        let status = std::process::Command::new(std::env::current_exe().expect("test binary"))
            .args([
                "--exact",
                "paths::tests::a_signal_removes_the_files_of_every_write_running_then",
                "--nocapture",
            ])
            .env("PDF_GOAT_SIGNALLED_WRITES", directory.path())
            .status()
            .expect("child");
        assert_eq!(status.signal(), Some(libc::SIGTERM));
        let left: Vec<_> = fs::read_dir(directory.path())
            .expect("listing")
            .flatten()
            .map(|entry| entry.file_name())
            .filter(|name| name != "home")
            .collect();
        assert!(left.is_empty(), "{left:?}");
        let journals: Vec<_> = fs::read_dir(directory.path().join("home").join(JOURNALS))
            .map(|entries| entries.flatten().map(|entry| entry.file_name()).collect())
            .unwrap_or_default();
        assert!(journals.is_empty(), "{journals:?}");
    }
}
