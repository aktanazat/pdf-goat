//! The running thread's stack: recursion over nested input checks how much is left before it
//! goes a level deeper, and stops with [`Exhausted`] instead of overflowing.
//!
//! What a recursion follows that can lead back to itself (a reference, a form that draws
//! itself) is the caller's to detect; this only bounds what the stack itself can hold.

use std::cell::Cell;
use std::fmt;

/// Stack left free below the deepest recursion, for the work it calls that does not recurse
/// (decoding an image or a stream, reading a font program): an eighth of a default 8 MiB
/// stack, and many times what that work takes.
const RESERVE: usize = 1 << 20;

/// Input nested deeper than the running thread's stack holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Exhausted;

impl fmt::Display for Exhausted {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("nested deeper than the thread's stack holds")
    }
}

impl std::error::Error for Exhausted {}

/// Fails when the running thread has less stack left than one more level of recursion may need.
pub fn check() -> Result<(), Exhausted> {
    if remaining() < RESERVE {
        crate::exhaustion::note(&Exhausted);
        Err(Exhausted)
    } else {
        Ok(())
    }
}

/// Bytes of the running thread's stack below the caller.
pub fn remaining() -> usize {
    let marker = 0_u8;
    let here = std::ptr::from_ref(&marker) as usize;
    here.saturating_sub(bounds().0)
}

/// The running thread's stack size: threads that share a command's work get the size of the
/// thread that starts them, so a document nests as deep on any of them.
pub fn size() -> usize {
    let (bottom, top) = bounds();
    top - bottom
}

/// The running thread's stack, lowest address first; read once per thread.
fn bounds() -> (usize, usize) {
    thread_local! {
        static BOUNDS: Cell<Option<(usize, usize)>> = const { Cell::new(None) };
    }
    BOUNDS.with(|bounds| match bounds.get() {
        Some(known) => known,
        None => {
            let known = system::bounds();
            bounds.set(Some(known));
            known
        }
    })
}

#[cfg(target_os = "macos")]
mod system {
    pub(super) fn bounds() -> (usize, usize) {
        // SAFETY: both calls only read the calling thread's own attributes.
        let (top, size) = unsafe {
            let thread = libc::pthread_self();
            (
                libc::pthread_get_stackaddr_np(thread) as usize,
                libc::pthread_get_stacksize_np(thread),
            )
        };
        (top - size, top)
    }
}

#[cfg(target_os = "linux")]
mod system {
    pub(super) fn bounds() -> (usize, usize) {
        let mut attr = std::mem::MaybeUninit::<libc::pthread_attr_t>::uninit();
        let mut address = std::ptr::null_mut();
        let mut size = 0;
        // SAFETY: `pthread_getattr_np` initializes `attr`, which `pthread_attr_getstack` reads
        // and `pthread_attr_destroy` then releases.
        unsafe {
            if libc::pthread_getattr_np(libc::pthread_self(), attr.as_mut_ptr()) != 0 {
                return (0, usize::MAX);
            }
            libc::pthread_attr_getstack(attr.as_ptr(), &mut address, &mut size);
            libc::pthread_attr_destroy(attr.as_mut_ptr());
        }
        let bottom = address as usize;
        (bottom, bottom + size)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn deepest(level: usize) -> Result<usize, Exhausted> {
        check()?;
        // A frame of some size, so each level uses stack.
        let frame = std::hint::black_box([level as u8; 256]);
        deepest(level + 1).map(|deepest| deepest.max(usize::from(frame[0])))
    }

    #[test]
    fn recursion_stops_before_the_stack_ends() {
        let reached = std::thread::Builder::new()
            .stack_size(4 << 20)
            .spawn(|| {
                assert!(size() >= 4 << 20);
                deepest(0)
            })
            .expect("thread")
            .join()
            .expect("no overflow");
        assert_eq!(reached, Err(Exhausted));
    }
}
