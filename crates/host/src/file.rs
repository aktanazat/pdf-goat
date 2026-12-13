//! Files a document or a command names: read only when they are regular files, and only as far
//! as their length. A device or a pipe has no length to read to: `/dev/zero` never ends, and a
//! pipe or terminal nobody writes to never answers, so neither is read.

use std::fs::{File, OpenOptions};
use std::io::{self, Read};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

/// Opens the regular file at `path` for reading, without waiting on a pipe or device there.
pub fn open(path: &Path) -> io::Result<File> {
    // A pipe opened for reading waits for a writer unless the open does not block; whether it
    // blocks changes nothing for a regular file.
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)?;
    if file.metadata()?.is_file() {
        Ok(file)
    } else {
        Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} is not a regular file", path.display()),
        ))
    }
}

/// The bytes of the regular file at `path`: as many as its length says, which the memory
/// available must hold. A file that grows while it is read fails.
pub fn read(path: &Path) -> io::Result<Vec<u8>> {
    let file = open(path)?;
    let length = file.metadata()?.len();
    crate::memory::check(length).map_err(|shortfall| {
        io::Error::new(
            io::ErrorKind::OutOfMemory,
            format!("{} {shortfall}", path.display()),
        )
    })?;
    let mut bytes = Vec::with_capacity(usize::try_from(length).unwrap_or(0));
    file.take(length.saturating_add(1))
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > length {
        return Err(io::Error::other(format!(
            "{} grew while it was read",
            path.display()
        )));
    }
    Ok(bytes)
}

/// [`read`] as UTF-8 text.
pub fn read_to_string(path: &Path) -> io::Result<String> {
    String::from_utf8(read(path)?)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_device_is_not_read() {
        let error = read(Path::new("/dev/zero")).expect_err("a device has no end");
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        assert!(error.to_string().contains("not a regular file"), "{error}");
    }

    #[test]
    fn a_pipe_nobody_writes_to_is_refused_at_once() {
        let dir = std::env::temp_dir().join(format!("pdf-host-fifo-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dir");
        let fifo = dir.join("pipe");
        let name = std::ffi::CString::new(fifo.to_string_lossy().as_bytes()).expect("path");
        // SAFETY: `name` is a NUL-terminated path.
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0, "mkfifo");
        let error = read(&fifo).expect_err("a pipe has no length");
        std::fs::remove_dir_all(&dir).expect("cleanup");
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
    }

    #[test]
    fn a_regular_file_reads_whole() {
        let path = std::env::temp_dir().join(format!("pdf-host-file-{}", std::process::id()));
        std::fs::write(&path, b"whole").expect("write");
        let bytes = read(&path).expect("regular file");
        std::fs::remove_file(&path).expect("cleanup");
        assert_eq!(bytes, b"whole");
    }
}
