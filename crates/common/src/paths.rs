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

/// `ensure_parent(path)`: the resolved output path, with its parent directory created.
pub fn ensure_parent(path: &str) -> Result<PathBuf, GoatError> {
    let resolved = resolve_lenient(&expanduser(path))?;
    if let Some(parent) = resolved.parent() {
        mkdir_parents(parent)?;
    }
    Ok(resolved)
}

/// The path for a verb that publishes with [`write_new`]: the parent directory resolved and
/// created, and the last component kept as given. A symlink there, dangling or not, is then
/// refused by the publish instead of followed to wherever it points.
pub fn new_output(path: &str) -> Result<PathBuf, GoatError> {
    let (parent, name) = output_parts(path)?;
    mkdir_parents(&parent)?;
    Ok(parent.join(name))
}

/// What [`new_output`] and [`write_new`] would do with `path`, creating nothing: the path, or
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

/// How [`write_new`] put a file in place.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Published {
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
    pub fn warning(self) -> Option<&'static str> {
        match self {
            Published::Whole => None,
            Published::Reserved => Some(
                "This volume cannot rename a file without replacing another, so an empty file held the output's name until the finished file replaced it: a run killed outright in between leaves that empty file, and the next pdf-goat command that writes a file removes it.",
            ),
            Published::InPlace => Some(
                "This volume cannot rename files, so the output was written at its name directly: a write cut short there would leave a partial file.",
            ),
        }
    }
}

/// The directory under the state directory where each write records the files it makes.
const JOURNALS: &str = "writes";

/// Publish a complete candidate as a new file at `path`, readable only by its owner, without
/// replacing anything already there: a source, a hard link, a symlink (dangling or not), or an
/// older output. The caller has already validated the bytes.
///
/// They reach disk in a private temporary file beside `path` first. The final name appears
/// through a rename that refuses an existing one, a hard link where the volume has no such
/// rename, or, on a volume with neither (exFAT), a rename over an empty file of this write's
/// own that took the name with `O_EXCL` first ([`Published::Reserved`]). Only a volume that
/// cannot rename at all gets the bytes written at the name itself ([`Published::InPlace`]).
///
/// A write removes only files it made itself: on every error, and when a signal ends the
/// process. Each write records the files it makes, with their device and inode, in a journal
/// of its own under `ctx`'s state directory, locked while the write runs; a later write removes
/// the files a journal nobody holds names, when they are still those files, and then the
/// journal.
pub fn write_new(ctx: &Ctx, path: &Path, bytes: &[u8]) -> Result<Published, GoatError> {
    let directory = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let journals = ctx.home().join(JOURNALS);
    sweep(&journals);
    let mut guard = cleanup::Guard::arm();
    let mut journal = Journal::open(&journals);
    if let Some(journal) = &journal {
        guard.add(&journal.path);
    }
    let (temporary, mut file) = temporary_in(directory, path, 0o600)?;
    guard.add(&temporary);
    if let Some(journal) = &mut journal {
        journal.record(&temporary);
    }
    let fail = |error: io::Error, temporary: &Path| -> GoatError {
        match fs::remove_file(temporary) {
            Ok(()) => GoatError::os(&error, path),
            Err(cleanup) => GoatError::message(format!(
                "candidate write failed ({error}); temporary file cleanup failed at {} ({cleanup})",
                temporary.display()
            )),
        }
    };
    if let Err(error) = file.write_all(bytes).and_then(|()| file.sync_all()) {
        return Err(fail(error, &temporary));
    }
    drop(file);
    match rename_new(&temporary, path) {
        Ok(()) => {
            guard.clear();
            return Ok(Published::Whole);
        }
        Err(error) if !unsupported(&error) => return Err(fail(error, &temporary)),
        Err(_) => {}
    }
    match fs::hard_link(&temporary, path) {
        Ok(()) => {
            guard.clear();
            // The output is in place; a temporary name a failed unlink leaves is journaled.
            let _ = fs::remove_file(&temporary);
            return Ok(Published::Whole);
        }
        Err(error) if unsupported(&error) || error.raw_os_error() == Some(libc::EPERM) => {}
        Err(error) => return Err(fail(error, &temporary)),
    }
    // Take the name with an empty file of this write's own, which a signal may then remove:
    // nothing that was there before is ever pointed at.
    if let Err(error) = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
    {
        return Err(fail(error, &temporary));
    }
    guard.add(path);
    if let Some(journal) = &mut journal {
        journal.record(path);
    }
    let published = match fs::rename(&temporary, path) {
        Ok(()) => Published::Reserved,
        Err(error) if unsupported(&error) => {
            let written = fs::OpenOptions::new()
                .write(true)
                .open(path)
                .and_then(|mut file| file.write_all(bytes).and_then(|()| file.sync_all()));
            if let Err(error) = written {
                let _ = fs::remove_file(path);
                return Err(fail(error, &temporary));
            }
            let _ = fs::remove_file(&temporary);
            Published::InPlace
        }
        Err(error) => {
            let _ = fs::remove_file(path);
            return Err(fail(error, &temporary));
        }
    };
    guard.clear();
    Ok(published)
}

/// An error a volume gives for an operation it does not implement.
fn unsupported(error: &io::Error) -> bool {
    matches!(
        error.raw_os_error(),
        Some(libc::ENOTSUP | libc::EOPNOTSUPP | libc::EINVAL | libc::ENOSYS)
    )
}

/// A new file `.pdf-goat.{pid}.{n}.part` in `directory` with `mode` (before the umask),
/// created only if no file has the name: short, so any name the volume allows for the output
/// can be published.
fn temporary_in(
    directory: &Path,
    path: &Path,
    mode: u32,
) -> Result<(PathBuf, fs::File), GoatError> {
    let mut attempt = 0_u64;
    loop {
        let temporary = directory.join(format!(".pdf-goat.{}.{attempt}.part", std::process::id()));
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(mode)
            .open(&temporary)
        {
            Ok(file) => return Ok((temporary, file)),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => attempt += 1,
            Err(error) => return Err(GoatError::os(&error, path)),
        }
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

    /// Records `path` with its device and inode, as an absolute path.
    fn record(&mut self, path: &Path) {
        use std::os::unix::fs::MetadataExt;

        let Ok(meta) = fs::symlink_metadata(path) else {
            return;
        };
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
        let _ = writeln!(self.file, "{} {} {hex}", meta.dev(), meta.ino());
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

/// Removes what writes killed outright left: for each journal in `directory` that no live
/// write holds, the files it records that are still the files that write made (a regular file
/// with the recorded device and inode), then the journal.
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
            for line in text.lines() {
                let mut fields = line.split(' ');
                let (Some(dev), Some(ino), Some(hex), None) =
                    (fields.next(), fields.next(), fields.next(), fields.next())
                else {
                    continue;
                };
                let (Ok(dev), Ok(ino)) = (dev.parse::<u64>(), ino.parse::<u64>()) else {
                    continue;
                };
                let Some(bytes) = (0..hex.len())
                    .step_by(2)
                    .map(|at| u8::from_str_radix(hex.get(at..at + 2)?, 16).ok())
                    .collect::<Option<Vec<u8>>>()
                else {
                    continue;
                };
                let recorded = PathBuf::from(OsString::from_vec(bytes));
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

/// While a write runs, the signals that end a process first remove the files it made.
mod cleanup {
    use std::os::unix::ffi::OsStrExt;
    use std::path::Path;
    use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};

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
    /// A write makes at most three files: its journal, its temporary file and an empty file
    /// holding the output's name.
    const SLOTS: usize = 3;
    static PATHS: [[AtomicU8; CAPACITY]; SLOTS] =
        [const { [const { AtomicU8::new(0) }; CAPACITY] }; SLOTS];
    static ARMED: [AtomicBool; SLOTS] = [const { AtomicBool::new(false) }; SLOTS];

    extern "C" fn remove_and_end(signal: libc::c_int) {
        for (armed, stored) in ARMED.iter().zip(&PATHS) {
            if armed.swap(false, Ordering::SeqCst) {
                let mut path = [0u8; CAPACITY];
                for (byte, slot) in path.iter_mut().zip(stored) {
                    *byte = slot.load(Ordering::Relaxed);
                }
                // SAFETY: `path` is NUL-terminated (`add` writes the terminator), and unlink
                // is async-signal-safe.
                unsafe { libc::unlink(path.as_ptr().cast()) };
            }
        }
        // SAFETY: restoring the default action and raising again are async-signal-safe; the
        // process then ends the way the signal would have ended it.
        unsafe {
            libc::signal(signal, libc::SIG_DFL);
            libc::raise(signal);
        }
    }

    /// The handlers it replaced, restored when it drops. One write at a time: a second
    /// guard would take over the slots.
    pub(super) struct Guard {
        previous: Vec<(libc::c_int, libc::sigaction)>,
        used: usize,
    }

    impl Guard {
        pub(super) fn arm() -> Guard {
            for armed in &ARMED {
                armed.store(false, Ordering::SeqCst);
            }
            let mut guard = Guard {
                previous: Vec::new(),
                used: 0,
            };
            for signal in SIGNALS {
                // SAFETY: zeroed is a valid sigaction; sigaction reads `action` and writes `old`.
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
                    guard.previous.push((signal, old));
                }
            }
            guard
        }

        /// Adds `path`, a file this write made, to those a signal removes.
        pub(super) fn add(&mut self, path: &Path) {
            let bytes = path.as_os_str().as_bytes();
            // Longer paths, or ones with a NUL, cannot reach unlink at all.
            if self.used == SLOTS || bytes.len() >= CAPACITY || bytes.contains(&0) {
                return;
            }
            for (slot, byte) in PATHS[self.used].iter().zip(bytes.iter().chain([&0])) {
                slot.store(*byte, Ordering::Relaxed);
            }
            ARMED[self.used].store(true, Ordering::SeqCst);
            self.used += 1;
        }

        /// The output is in place: a signal now removes nothing.
        pub(super) fn clear(&mut self) {
            for armed in &ARMED {
                armed.store(false, Ordering::SeqCst);
            }
        }
    }

    impl Drop for Guard {
        fn drop(&mut self) {
            self.clear();
            for (signal, old) in &self.previous {
                // SAFETY: `old` is the action sigaction returned for this signal.
                unsafe { libc::sigaction(*signal, old, std::ptr::null_mut()) };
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

/// `AtomicOutput`: write a new temporary file beside the output, then
/// [`commit`](Self::commit) renames it over `path`. The temporary file is created only if no
/// file has its name, so the one it removes, whether or not the write succeeded, is its own;
/// a journal in the state directory records it, so a later write removes it when this one is
/// killed before it can.
#[derive(Debug)]
pub struct AtomicOutput {
    path: PathBuf,
    partial: PathBuf,
    /// Held while the write lasts: dropping it ends the record.
    _journal: Option<Journal>,
}

impl AtomicOutput {
    /// Plans a write of `path` through a new temporary file beside it, with the permissions a
    /// newly created file gets.
    pub fn new(ctx: &Ctx, path: impl Into<PathBuf>) -> Result<Self, GoatError> {
        let path = path.into();
        let directory = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or(Path::new("."))
            .to_path_buf();
        let journals = ctx.home().join(JOURNALS);
        sweep(&journals);
        let mut journal = Journal::open(&journals);
        let (partial, _) = temporary_in(&directory, &path, 0o666)?;
        if let Some(journal) = &mut journal {
            journal.record(&partial);
        }
        Ok(Self {
            path,
            partial,
            _journal: journal,
        })
    }

    /// The file to write.
    pub fn partial(&self) -> &Path {
        &self.partial
    }

    /// The file the partial becomes.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Renames the finished partial over the output.
    pub fn commit(self) -> Result<(), GoatError> {
        fs::rename(&self.partial, &self.path)
            .map_err(|error| GoatError::os_pair(&error, &self.partial, &self.path))
    }
}

impl Drop for AtomicOutput {
    fn drop(&mut self) {
        // After a commit there is nothing left to remove, and a failed cleanup must not hide
        // the verb's own result.
        let _ = fs::remove_file(&self.partial);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_write_removes_only_the_files_a_write_killed_outright_recorded() {
        let home = tempfile::tempdir().expect("state directory");
        let out = tempfile::tempdir().expect("output directory");
        let ctx = Ctx::new(home.path());
        // What a write killed outright leaves: its temporary file, and its journal unlocked.
        let journals = home.path().join(JOURNALS);
        let mut journal = Journal::open(&journals).expect("journal");
        let (left, _) =
            temporary_in(out.path(), &out.path().join("a.pdf"), 0o600).expect("temporary");
        journal.record(&left);
        // A recorded name that now holds another file: the user's, which stays.
        let (replaced, _) =
            temporary_in(out.path(), &out.path().join("b.pdf"), 0o600).expect("temporary");
        journal.record(&replaced);
        let record = fs::read(&journal.path).expect("journal bytes");
        let journal_path = journal.path.clone();
        drop(journal);
        fs::create_dir_all(&journals).expect("journal directory");
        fs::write(&journal_path, record).expect("unlocked journal");
        fs::remove_file(&replaced).expect("remove");
        fs::write(&replaced, b"the user's own file").expect("another file");
        // Files that look like temporaries but no journal names: the user's.
        let lookalikes = [".notes.2024-01-02.part", ".pdf-goat.99999999.0.part"];
        for name in lookalikes {
            fs::write(out.path().join(name), b"user data").expect("lookalike");
        }
        write_new(&ctx, &out.path().join("candidate.pdf"), b"complete").expect("publish");
        assert!(!left.exists(), "the killed write's temporary file stays");
        assert_eq!(fs::read(&replaced).expect("kept"), b"the user's own file");
        for name in lookalikes {
            assert!(out.path().join(name).exists(), "{name} was removed");
        }
        assert!(!journals.exists(), "journals left behind");
    }
}
