//! Hashing a password frees no heap memory that still holds it: every copy
//! the handler makes, prepared, padded or repeated for a hash round, is wiped
//! before the allocator gets it back. Its own test binary, because the check
//! is a global allocator.

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use pdf_crypt::{NewEncryption, NewMethod, SecurityHandler};

const MARKER: &[u8] = b"ZqUniquePw-7731";
const ID0: &[u8] = b"0123456789abcdef";

static WATCHING: AtomicBool = AtomicBool::new(false);
static FREED_WITH_MARKER: AtomicUsize = AtomicUsize::new(0);

/// The system allocator, counting freed blocks that still contain [`MARKER`].
/// `realloc` keeps its default, which frees the old block through `dealloc`.
struct Scanning;

// SAFETY: allocation is `System`'s; `dealloc` only reads the block it is
// about to hand back.
unsafe impl GlobalAlloc for Scanning {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: the caller's contract passes on to `System`.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        if WATCHING.load(Ordering::SeqCst) {
            // SAFETY: `ptr` is a live block of `layout.size()` bytes until it is freed below.
            let block = unsafe { std::slice::from_raw_parts(ptr, layout.size()) };
            if block.windows(MARKER.len()).any(|part| part == MARKER) {
                FREED_WITH_MARKER.fetch_add(1, Ordering::SeqCst);
            }
        }
        // SAFETY: the caller's contract passes on to `System`.
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static ALLOCATOR: Scanning = Scanning;

#[test]
fn hashing_frees_no_heap_memory_that_still_holds_the_password() {
    let user = b"ZqUniquePw-7731-user".to_vec();
    let owner = b"ZqUniquePw-7731-owner".to_vec();
    for method in [NewMethod::Aes256, NewMethod::Aes128, NewMethod::Rc4_128] {
        let params = NewEncryption {
            method,
            user_password: user.clone(),
            owner_password: owner.clone(),
            permissions: -4,
            encrypt_metadata: true,
        };
        WATCHING.store(true, Ordering::SeqCst);
        let (created, dict) = SecurityHandler::for_new_document(&params, ID0).expect("encrypt");
        let as_user = SecurityHandler::authenticate(&dict, ID0, &user).expect("user password");
        let as_owner = SecurityHandler::authenticate(&dict, ID0, &owner).expect("owner password");
        assert!(as_owner.is_owner() && !as_user.is_owner());
        drop((created, as_user, as_owner, dict));
        WATCHING.store(false, Ordering::SeqCst);
        assert_eq!(FREED_WITH_MARKER.swap(0, Ordering::SeqCst), 0, "{method:?}");
    }
}
