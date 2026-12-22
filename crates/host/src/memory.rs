//! Memory: what the system can give without swapping, shared by every thread of the process.
//!
//! A buffer whose size the input decides claims its bytes first. The claim succeeds when the
//! memory the system can give without swapping, less what the process's other live claims
//! hold, covers it, and the system is not short of memory because this process grew by more
//! than is left; otherwise it fails with a [`Shortfall`] naming both numbers. Live claims count against each other, so
//! threads claiming at the same moment cannot both spend the same free memory.

use std::fmt;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};

/// Bytes held by the process's live [`Claim`]s, across its threads.
static CLAIMED: Ledger = Ledger(AtomicU64::new(0));

/// The first reading the process took: the system's pressure and the process's footprint then
/// tell whether it is the process that pressed the system since.
static FIRST: OnceLock<Reading> = OnceLock::new();

/// A request bigger than the memory available to it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Shortfall {
    /// Bytes the request needed.
    pub needed: u64,
    /// Bytes it could have had: what the system can give without swapping, less what other
    /// claims hold.
    pub available: u64,
    /// Whether the system ran short of memory while this process grew, whatever was left.
    pub pressed: bool,
}

impl fmt::Display for Shortfall {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "needs {} of memory and {} is available",
            Size(self.needed),
            Size(self.available)
        )?;
        if self.pressed {
            f.write_str(", and the system ran short of memory as this process grew")?;
        }
        Ok(())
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
    ledger: &'static Ledger,
}

impl Drop for Claim {
    fn drop(&mut self) {
        self.ledger.0.fetch_sub(self.bytes, Ordering::SeqCst);
    }
}

/// How hard the system is pressed for memory, as it tells its processes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Pressure {
    Normal,
    /// The system has started to compress and swap, and asks processes to give memory back.
    Warning,
    Critical,
}

/// What the system says about memory at one moment.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Reading {
    /// Bytes the system can give without swapping, never more than is installed.
    available: u64,
    pressure: Pressure,
    /// The process's own memory footprint.
    footprint: u64,
}

/// The bytes live claims hold.
#[derive(Debug)]
struct Ledger(AtomicU64);

impl Ledger {
    /// Claims `bytes` against the reading `read` takes, now and when the process first looked.
    fn claim(
        &'static self,
        bytes: u64,
        read: impl FnOnce() -> (Reading, Reading),
    ) -> Result<Claim, Shortfall> {
        // The system hands memory out in pages: less than one cannot be told apart from none,
        // so asking about memory, a system call, waits for a request of a page or more.
        if bytes < page() {
            self.0.fetch_add(bytes, Ordering::SeqCst);
            return Ok(Claim {
                bytes,
                ledger: self,
            });
        }
        let (now, first) = read();
        // The system was not short of memory when the process first looked, it is now, and the
        // process has taken more since than is left: this process is the one pressing it. One
        // that took less is a bystander on a busy machine, and what it asks for is there.
        let pressed = now.pressure >= Pressure::Warning
            && first.pressure < Pressure::Warning
            && now.footprint.saturating_sub(first.footprint) > now.available;
        let mut held = self.0.load(Ordering::SeqCst);
        loop {
            let left = now.available.saturating_sub(held);
            if bytes > left || pressed {
                let shortfall = Shortfall {
                    needed: bytes,
                    available: left,
                    pressed,
                };
                crate::exhaustion::note(&shortfall);
                return Err(shortfall);
            }
            match self.0.compare_exchange_weak(
                held,
                held + bytes,
                Ordering::SeqCst,
                Ordering::SeqCst,
            ) {
                Ok(_) => {
                    return Ok(Claim {
                        bytes,
                        ledger: self,
                    });
                }
                Err(now) => held = now,
            }
        }
    }
}

/// The system's reading now, and the first one the process took.
fn reading() -> (Reading, Reading) {
    let now = Reading {
        available: system::available().min(installed()),
        pressure: system::pressure(),
        footprint: system::footprint(),
    };
    (now, *FIRST.get_or_init(|| now))
}

/// Claims `bytes` for a buffer that lives as long as the claim: granted when the memory the
/// system can give without swapping, less what the process's other claims hold, covers them,
/// and the system is not short of memory because this process grew by more than is left.
pub fn claim(bytes: u64) -> Result<Claim, Shortfall> {
    CLAIMED.claim(bytes, reading)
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
                available: available().saturating_sub(CLAIMED.0.load(Ordering::SeqCst)),
                pressed: false,
            };
            crate::exhaustion::note(&shortfall);
            Err(shortfall)
        }
    }
}

/// Memory the system can give the process now without swapping, never more than is installed.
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

    /// Free pages, and the pages the system drops or writes back to their files before it
    /// swaps: file-backed and purgeable ones. Inactive anonymous memory is not among them: the
    /// system frees it only by compressing or swapping it out.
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
        without_swapping(&info).saturating_mul(super::page())
    }

    /// Pages the system can give without swapping. Speculative pages are file-backed pages
    /// read ahead, counted among the free ones too.
    pub(super) fn without_swapping(info: &libc::vm_statistics64) -> u64 {
        u64::from(info.free_count.saturating_sub(info.speculative_count))
            + u64::from(info.external_page_count)
            + u64::from(info.purgeable_count)
    }

    /// The pressure the system reports to its processes (`kern.memorystatus_vm_pressure_level`:
    /// 1 normal, 2 warning, 4 critical); normal when it cannot be read.
    pub(super) fn pressure() -> super::Pressure {
        let mut level: libc::c_int = 0;
        let mut size = std::mem::size_of::<libc::c_int>();
        // SAFETY: the name is NUL-terminated and `level` has the `size` bytes the value takes.
        let status = unsafe {
            libc::sysctlbyname(
                c"kern.memorystatus_vm_pressure_level".as_ptr(),
                (&raw mut level).cast(),
                &mut size,
                std::ptr::null_mut(),
                0,
            )
        };
        match (status, level) {
            (0, 4) => super::Pressure::Critical,
            (0, 2) => super::Pressure::Warning,
            _ => super::Pressure::Normal,
        }
    }

    /// The process's physical footprint, the figure the system's memory accounting holds it to.
    pub(super) fn footprint() -> u64 {
        // SAFETY: an all-zero rusage_info_v2 is valid: it holds integers only.
        let mut info: libc::rusage_info_v2 = unsafe { std::mem::zeroed() };
        // SAFETY: proc_pid_rusage writes a rusage_info_v2 for flavor RUSAGE_INFO_V2 into `info`.
        let status = unsafe {
            libc::proc_pid_rusage(libc::getpid(), libc::RUSAGE_INFO_V2, (&raw mut info).cast())
        };
        if status == 0 {
            info.ri_phys_footprint
        } else {
            0
        }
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

    /// Linux tells no pressure level; `MemAvailable` already counts only what comes without
    /// swapping.
    pub(super) fn pressure() -> super::Pressure {
        super::Pressure::Normal
    }

    pub(super) fn footprint() -> u64 {
        0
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

    const GIB: u64 = 1 << 30;

    fn calm(available: u64) -> Reading {
        Reading {
            available,
            pressure: Pressure::Normal,
            footprint: 100 << 20,
        }
    }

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
        // Its own ledger and a fixed reading: the machine's memory, which other tests and
        // processes move while this runs, decides nothing.
        static LEDGER: Ledger = Ledger(AtomicU64::new(0));
        let read = || (calm(8 * GIB), calm(8 * GIB));
        let half = 4 * GIB + 1;
        let first = LEDGER.claim(half, read).expect("half of what is available");
        let second = LEDGER
            .claim(half, read)
            .expect_err("two halves fit only once");
        assert_eq!(second.available, 8 * GIB - half);
        drop(first);
        drop(
            LEDGER
                .claim(half, read)
                .expect("the first half was given back"),
        );
    }

    #[test]
    fn a_system_this_process_pressed_refuses_what_would_fit() {
        static LEDGER: Ledger = Ledger(AtomicU64::new(0));
        let first = calm(8 * GIB);
        let pressed = Reading {
            available: 2 * GIB,
            pressure: Pressure::Warning,
            footprint: 6 * GIB,
        };
        let shortfall = LEDGER
            .claim(GIB, || (pressed, first))
            .expect_err("the system is short of memory because this process grew");
        assert!(shortfall.pressed);
        assert_eq!((shortfall.needed, shortfall.available), (GIB, 2 * GIB));
        assert!(
            shortfall.to_string().contains("ran short of memory"),
            "{shortfall}"
        );
    }

    #[test]
    fn pressure_this_process_did_not_cause_refuses_nothing_that_fits() {
        static LEDGER: Ledger = Ledger(AtomicU64::new(0));
        let warning = |footprint| Reading {
            available: 6 * GIB,
            pressure: Pressure::Warning,
            footprint,
        };
        // Already pressed when the process first looked: another process's doing.
        drop(
            LEDGER
                .claim(GIB, || (warning(2 * GIB), warning(100 << 20)))
                .expect("pressure from before"),
        );
        // Pressed since, while the process took far less than there still is.
        drop(
            LEDGER
                .claim(GIB, || (warning(2 * GIB), calm(8 * GIB)))
                .expect("the process took less than is left"),
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn anonymous_inactive_memory_is_not_available() {
        // SAFETY: an all-zero vm_statistics64 is valid: it holds integers only.
        let mut info: libc::vm_statistics64 = unsafe { std::mem::zeroed() };
        info.free_count = 1000;
        info.speculative_count = 200;
        info.inactive_count = 5000;
        info.internal_page_count = 4000;
        info.external_page_count = 3000;
        info.purgeable_count = 50;
        assert_eq!(system::without_swapping(&info), 800 + 3000 + 50);
    }

    #[test]
    fn sizes_read_as_people_write_them() {
        assert_eq!(Size(512).to_string(), "512 bytes");
        assert_eq!(Size(3 << 29).to_string(), "1.5 GiB");
    }
}
