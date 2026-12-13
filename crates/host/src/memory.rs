//! Memory: what the system can give without swapping, shared by every thread of the process.
//!
//! A buffer whose size the input decides claims its bytes first. The claim succeeds when the
//! memory the system has available now, less what the process's other live claims hold, covers
//! it; otherwise it fails with a [`Shortfall`] naming both numbers. Live claims count against
//! each other, so threads claiming at the same moment cannot both spend the same free memory.

use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};

/// Bytes held by live [`Claim`]s, across the process's threads.
static CLAIMED: AtomicU64 = AtomicU64::new(0);

/// A request bigger than the memory available to it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Shortfall {
    /// Bytes the request needed.
    pub needed: u64,
    /// Bytes it could have had: what the system has available, less what other claims hold.
    pub available: u64,
}

impl fmt::Display for Shortfall {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "needs {} of memory and {} is available",
            Size(self.needed),
            Size(self.available)
        )
    }
}

impl std::error::Error for Shortfall {}

/// A byte count, written the way people read one: `512 bytes`, `1.5 GiB`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Size(pub u64);

impl fmt::Display for Size {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        const UNITS: [&str; 5] = ["KiB", "MiB", "GiB", "TiB", "PiB"];
        if self.0 < 1024 {
            return write!(f, "{} bytes", self.0);
        }
        let mut value = self.0 as f64 / 1024.0;
        let mut unit = 0;
        while value >= 1024.0 && unit + 1 < UNITS.len() {
            value /= 1024.0;
            unit += 1;
        }
        write!(f, "{value:.1} {}", UNITS[unit])
    }
}

/// Memory held for a buffer until this drops.
#[must_use]
#[derive(Debug)]
pub struct Claim {
    bytes: u64,
}

impl Drop for Claim {
    fn drop(&mut self) {
        CLAIMED.fetch_sub(self.bytes, Ordering::SeqCst);
    }
}

/// Claims `bytes` for a buffer that lives as long as the claim: granted when the memory the
/// system has available now, less what the process's other claims hold, covers them.
pub fn claim(bytes: u64) -> Result<Claim, Shortfall> {
    // The system hands memory out in pages: less than one cannot be told apart from none, so
    // asking how much is free, a system call, waits for a request of a page or more.
    if bytes < page() {
        CLAIMED.fetch_add(bytes, Ordering::SeqCst);
        return Ok(Claim { bytes });
    }
    let available = available();
    let mut held = CLAIMED.load(Ordering::SeqCst);
    loop {
        let left = available.saturating_sub(held);
        if bytes > left {
            let shortfall = Shortfall {
                needed: bytes,
                available: left,
            };
            crate::exhaustion::note(&shortfall);
            return Err(shortfall);
        }
        match CLAIMED.compare_exchange_weak(held, held + bytes, Ordering::SeqCst, Ordering::SeqCst)
        {
            Ok(_) => return Ok(Claim { bytes }),
            Err(now) => held = now,
        }
    }
}

/// Fails unless `bytes` could be claimed now: for a buffer about to grow by that much and be
/// filled at once, which the system then counts as used itself.
pub fn check(bytes: u64) -> Result<(), Shortfall> {
    claim(bytes).map(drop)
}

/// Fails unless `count` items of `size` bytes each could be claimed now, naming the product
/// even when it overflows.
pub fn check_items(count: u64, size: u64) -> Result<(), Shortfall> {
    match count.checked_mul(size) {
        Some(bytes) => check(bytes),
        None => {
            let shortfall = Shortfall {
                needed: u64::MAX,
                available: available().saturating_sub(CLAIMED.load(Ordering::SeqCst)),
            };
            crate::exhaustion::note(&shortfall);
            Err(shortfall)
        }
    }
}

/// Memory the system can give the process now without swapping: free memory and memory it
/// reclaims on demand, never more than is installed.
pub fn available() -> u64 {
    system::available().min(installed())
}

/// The size of a page of memory.
fn page() -> u64 {
    // SAFETY: sysconf has no preconditions.
    static PAGE: std::sync::LazyLock<u64> = std::sync::LazyLock::new(|| {
        u64::try_from(unsafe { libc::sysconf(libc::_SC_PAGESIZE) }).unwrap_or(4096)
    });
    *PAGE
}

/// Memory installed in the machine.
pub fn installed() -> u64 {
    static INSTALLED: std::sync::LazyLock<u64> = std::sync::LazyLock::new(system::installed);
    *INSTALLED
}

#[cfg(target_os = "macos")]
mod system {
    use std::sync::LazyLock;

    unsafe extern "C" {
        /// libc declares it deprecated in favour of the `mach2` crate; the call is the same.
        fn mach_host_self() -> libc::mach_port_t;
    }

    /// The host port, taken once: each call adds a reference to the process's send right.
    fn host() -> libc::mach_port_t {
        // SAFETY: `mach_host_self` takes nothing and returns the host's name port.
        static HOST: LazyLock<libc::mach_port_t> = LazyLock::new(|| unsafe { mach_host_self() });
        *HOST
    }

    /// Free and inactive pages: inactive ones are the file cache and memory not used lately,
    /// which the system reclaims before it swaps.
    pub(super) fn available() -> u64 {
        let mut info = std::mem::MaybeUninit::<libc::vm_statistics64>::zeroed();
        let mut count = libc::HOST_VM_INFO64_COUNT;
        // SAFETY: `info` has room for the `count` integers the call writes.
        let status = unsafe {
            libc::host_statistics64(
                host(),
                libc::HOST_VM_INFO64,
                info.as_mut_ptr().cast(),
                &mut count,
            )
        };
        if status != libc::KERN_SUCCESS {
            // Nothing to size by: the installed memory still bounds every request.
            return u64::MAX;
        }
        // SAFETY: zeroed and then filled by the kernel, every field is initialized.
        let info = unsafe { info.assume_init() };
        (u64::from(info.free_count) + u64::from(info.inactive_count)).saturating_mul(super::page())
    }

    pub(super) fn installed() -> u64 {
        let mut bytes = 0_u64;
        let mut size = std::mem::size_of::<u64>();
        // SAFETY: the name is NUL-terminated and `bytes` has the `size` bytes hw.memsize takes.
        let status = unsafe {
            libc::sysctlbyname(
                c"hw.memsize".as_ptr(),
                (&raw mut bytes).cast(),
                &mut size,
                std::ptr::null_mut(),
                0,
            )
        };
        if status == 0 { bytes } else { u64::MAX }
    }
}

#[cfg(target_os = "linux")]
mod system {
    use std::fs;

    /// The kernel's `MemAvailable`, within what the process's cgroup (v2) still allows.
    pub(super) fn available() -> u64 {
        let available = fs::read_to_string("/proc/meminfo")
            .ok()
            .and_then(|info| {
                info.lines()
                    .find_map(|line| line.strip_prefix("MemAvailable:"))
                    .and_then(|rest| rest.trim().strip_suffix("kB"))
                    .and_then(|kib| kib.trim().parse::<u64>().ok())
            })
            .map_or(u64::MAX, |kib| kib.saturating_mul(1024));
        available.min(cgroup_room().unwrap_or(u64::MAX))
    }

    /// What the process's cgroup may still take: its `memory.max` less its `memory.current`.
    fn cgroup_room() -> Option<u64> {
        let groups = fs::read_to_string("/proc/self/cgroup").ok()?;
        let path = groups.lines().find_map(|line| line.strip_prefix("0::"))?;
        let directory = std::path::Path::new("/sys/fs/cgroup").join(path.trim_start_matches('/'));
        let max = fs::read_to_string(directory.join("memory.max")).ok()?;
        let max = max.trim().parse::<u64>().ok()?;
        let current = fs::read_to_string(directory.join("memory.current")).ok()?;
        Some(max.saturating_sub(current.trim().parse::<u64>().ok()?))
    }

    pub(super) fn installed() -> u64 {
        // SAFETY: sysconf has no preconditions.
        let (pages, size) = unsafe {
            (
                libc::sysconf(libc::_SC_PHYS_PAGES),
                libc::sysconf(libc::_SC_PAGESIZE),
            )
        };
        match (u64::try_from(pages), u64::try_from(size)) {
            (Ok(pages), Ok(size)) => pages.saturating_mul(size),
            _ => u64::MAX,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_request_past_what_the_machine_has_fails_naming_both_numbers() {
        let too_much = installed().saturating_add(1);
        let shortfall = claim(too_much).expect_err("more than is installed");
        assert_eq!(shortfall.needed, too_much);
        assert!(shortfall.available <= installed());
        let text = shortfall.to_string();
        assert!(
            text.contains("needs") && text.contains("available"),
            "{text}"
        );
    }

    #[test]
    fn live_claims_count_against_each_other() {
        let half = available() / 2 + 1;
        let first = claim(half).expect("half of what is available");
        assert!(claim(half).is_err(), "two halves fit only once");
        drop(first);
    }

    #[test]
    fn sizes_read_as_people_write_them() {
        assert_eq!(Size(512).to_string(), "512 bytes");
        assert_eq!(Size(3 << 29).to_string(), "1.5 GiB");
    }
}
