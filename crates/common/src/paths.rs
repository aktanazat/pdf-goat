//! Path expansion, canonicalization, output naming, and atomic output files.
//! Expansion and filename splitting retain pathlib semantics.

use std::collections::HashMap;
use std::ffi::OsString;
use std::fs;
use std::io::{self, Write};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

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
    /// Written at its final name, on a volume that can neither rename without replacing nor
    /// link (exFAT, FAT): a write cut short there can leave a partial file.
    InPlace,
}

impl Published {
    /// The warning a receipt carries when the output was written in place.
    pub fn warning(self) -> Option<&'static str> {
        match self {
            Published::Whole => None,
            Published::InPlace => Some(
                "This volume cannot put a finished file in place under a new name, so the output was written at its name directly: a write cut short there would leave a partial file.",
            ),
        }
    }
}

/// Publish a complete candidate as a new file at `path`, readable only by its owner, without
/// replacing anything already there: a source, a hard link, a symlink (dangling or not), or an
/// older output. The caller has already validated the bytes.
///
/// They reach disk in a private temporary file beside `path` first, and the final name appears
/// only through a rename that refuses an existing one, or a hard link where the volume has no
/// such rename. A volume with neither gets the file written at its name with `O_EXCL`, which
/// still refuses an existing name; [`Published::InPlace`] says so. The temporary file goes on
/// every error, and when a signal ends the process; ones that earlier runs that were killed
/// outright left in the directory are removed first.
pub fn write_new(path: &Path, bytes: &[u8]) -> Result<Published, GoatError> {
    let directory = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    sweep_stale_temporaries(directory);
    let (temporary, mut file) = temporary_in(directory, path)?;
    let mut guard = cleanup::Guard::arm(&temporary);
    let written = file.write_all(bytes).and_then(|()| file.sync_all());
    drop(file);
    let published = match written.and_then(|()| publish(&temporary, path)) {
        Ok(Some(published)) => return Ok(published),
        Ok(None) => {
            remove_temporary(&temporary, None)?;
            guard.point_at(path);
            match write_in_place(path, bytes) {
                Ok(()) => return Ok(Published::InPlace),
                Err(error) => return Err(GoatError::os(&error, path)),
            }
        }
        Err(error) => error,
    };
    remove_temporary(&temporary, Some(&published))?;
    Err(GoatError::os(&published, path))
}

fn remove_temporary(temporary: &Path, error: Option<&io::Error>) -> Result<(), GoatError> {
    match fs::remove_file(temporary) {
        Ok(()) => Ok(()),
        Err(cleanup) => Err(GoatError::message(match error {
            Some(error) => format!(
                "candidate write failed ({error}); temporary file cleanup failed at {} ({cleanup})",
                temporary.display()
            ),
            None => format!(
                "temporary file cleanup failed at {} ({cleanup})",
                temporary.display()
            ),
        })),
    }
}

/// Gives `temporary` the name `path` without replacing anything: `Some` once it is there,
/// `None` when the volume can neither rename without replacing nor link.
fn publish(temporary: &Path, path: &Path) -> io::Result<Option<Published>> {
    match rename_new(temporary, path) {
        Ok(()) => return Ok(Some(Published::Whole)),
        Err(error) if !unsupported(&error) => return Err(error),
        Err(_) => {}
    }
    match fs::hard_link(temporary, path) {
        // The output is in place; a temporary name left by a failed unlink is swept later.
        Ok(()) => {
            let _ = fs::remove_file(temporary);
            Ok(Some(Published::Whole))
        }
        Err(error) if unsupported(&error) || error.raw_os_error() == Some(libc::EPERM) => Ok(None),
        Err(error) => Err(error),
    }
}

/// An error a volume gives for an operation it does not implement.
fn unsupported(error: &io::Error) -> bool {
    matches!(
        error.raw_os_error(),
        Some(libc::ENOTSUP | libc::EOPNOTSUPP | libc::EINVAL | libc::ENOSYS)
    )
}

/// Writes `bytes` to a new file at `path`; `O_EXCL` refuses an existing name, a symlink
/// included. A failed write removes the file it created.
fn write_in_place(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?;
    if let Err(error) = file.write_all(bytes).and_then(|()| file.sync_all()) {
        drop(file);
        if let Err(cleanup) = fs::remove_file(path) {
            return Err(io::Error::other(format!(
                "{error}; incomplete output cleanup failed at {} ({cleanup})",
                path.display()
            )));
        }
        return Err(error);
    }
    Ok(())
}

/// A new private file `.pdf-goat.{pid}.{n}.part` in `directory`: short, so any name the
/// volume allows for the output can be published.
fn temporary_in(directory: &Path, path: &Path) -> Result<(PathBuf, fs::File), GoatError> {
    let mut attempt = 0_u64;
    loop {
        let temporary = directory.join(format!(".pdf-goat.{}.{attempt}.part", std::process::id()));
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&temporary)
        {
            Ok(file) => return Ok((temporary, file)),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => attempt += 1,
            Err(error) => return Err(GoatError::os(&error, path)),
        }
    }
}

/// The process that made a temporary file of ours: `.pdf-goat.{pid}.{n}.part`, or the
/// `.{name}.{pid}-{nanoseconds}-{n}.part` earlier versions wrote.
fn temporary_owner(name: &[u8]) -> Option<libc::pid_t> {
    let stem = name.strip_prefix(b".")?.strip_suffix(b".part")?;
    let digits = |part: &[u8]| !part.is_empty() && part.iter().all(u8::is_ascii_digit);
    let pid = if let Some(rest) = stem.strip_prefix(b"pdf-goat.") {
        let (pid, attempt) = rest.split_at(rest.iter().position(|&b| b == b'.')?);
        (digits(pid) && digits(&attempt[1..])).then_some(pid)?
    } else {
        let tail = &stem[stem.iter().rposition(|&b| b == b'.')? + 1..];
        let mut parts = tail.split(|&b| b == b'-');
        let (pid, nanos, attempt) = (parts.next()?, parts.next()?, parts.next()?);
        (parts.next().is_none() && digits(pid) && digits(nanos) && digits(attempt))
            .then_some(pid)?
    };
    std::str::from_utf8(pid).ok()?.parse().ok()
}

/// Removes the temporary files of ours in `directory` whose process is gone: what a run
/// killed outright (`SIGKILL`, power loss) left, possibly plaintext. Only regular files this
/// user owns are touched; a file that cannot be removed is left for the next run.
fn sweep_stale_temporaries(directory: &Path) {
    use std::os::unix::fs::MetadataExt;

    let Ok(entries) = fs::read_dir(directory) else {
        return;
    };
    // SAFETY: geteuid has no preconditions.
    let user = unsafe { libc::geteuid() };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(pid) = temporary_owner(name.as_bytes()) else {
            continue;
        };
        if pid == std::process::id() as libc::pid_t || process_alive(pid) {
            continue;
        }
        let path = entry.path();
        if fs::symlink_metadata(&path)
            .is_ok_and(|meta| meta.file_type().is_file() && meta.uid() == user)
        {
            let _ = fs::remove_file(&path);
        }
    }
}

fn process_alive(pid: libc::pid_t) -> bool {
    // SAFETY: signal 0 only checks that the process exists and may be signalled.
    let signalled = unsafe { libc::kill(pid, 0) };
    signalled == 0 || io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
}

/// While a temporary file exists, the signals that end a process remove it first.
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
    static PATH: [AtomicU8; CAPACITY] = [const { AtomicU8::new(0) }; CAPACITY];
    static ARMED: AtomicBool = AtomicBool::new(false);

    extern "C" fn remove_and_end(signal: libc::c_int) {
        if ARMED.swap(false, Ordering::SeqCst) {
            let mut path = [0u8; CAPACITY];
            for (byte, slot) in path.iter_mut().zip(&PATH) {
                *byte = slot.load(Ordering::Relaxed);
            }
            // SAFETY: `path` is NUL-terminated (`point_at` writes the terminator), and unlink
            // is async-signal-safe.
            unsafe { libc::unlink(path.as_ptr().cast()) };
        }
        // SAFETY: restoring the default action and raising again are async-signal-safe; the
        // process then ends the way the signal would have ended it.
        unsafe {
            libc::signal(signal, libc::SIG_DFL);
            libc::raise(signal);
        }
    }

    /// The handlers it replaced, restored when it drops. One write at a time: a second
    /// guard would point the handlers at its own file.
    pub(super) struct Guard {
        previous: Vec<(libc::c_int, libc::sigaction)>,
    }

    impl Guard {
        pub(super) fn arm(path: &Path) -> Guard {
            let mut guard = Guard {
                previous: Vec::new(),
            };
            guard.point_at(path);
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

        /// Makes `path` the file a signal removes.
        pub(super) fn point_at(&mut self, path: &Path) {
            ARMED.store(false, Ordering::SeqCst);
            let bytes = path.as_os_str().as_bytes();
            // Longer paths, or ones with a NUL, cannot reach unlink at all.
            if bytes.len() >= CAPACITY || bytes.contains(&0) {
                return;
            }
            for (slot, byte) in PATH.iter().zip(bytes.iter().chain([&0])) {
                slot.store(*byte, Ordering::Relaxed);
            }
            ARMED.store(true, Ordering::SeqCst);
        }
    }

    impl Drop for Guard {
        fn drop(&mut self) {
            ARMED.store(false, Ordering::SeqCst);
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

/// `AtomicOutput`: write the sibling `{path}.part`, then [`commit`](Self::commit) renames it
/// over `path`. The partial file is removed whether or not the write succeeded.
#[derive(Debug)]
pub struct AtomicOutput {
    path: PathBuf,
    partial: PathBuf,
}

impl AtomicOutput {
    /// Plans a write of `path` through `{path}.part`.
    pub fn new(path: impl Into<PathBuf>) -> Self {
        let path = path.into();
        let mut partial = path.clone().into_os_string();
        partial.push(".part");
        Self {
            path,
            partial: PathBuf::from(partial),
        }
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
        // `unlink(missing_ok=True)`: after a commit there is nothing left to remove, and a
        // failed cleanup must not hide the verb's own result.
        let _ = fs::remove_file(&self.partial);
    }
}
