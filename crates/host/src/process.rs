//! The work another process has done, for telling one that is working from one that is stuck.

/// The CPU time process `pid` has used, in units that only grow while it runs; `None` when it
/// cannot be read, as for a process that has ended.
pub fn cpu_used(pid: u32) -> Option<u64> {
    platform::cpu_used(pid)
}

#[cfg(target_os = "macos")]
mod platform {
    pub(super) fn cpu_used(pid: u32) -> Option<u64> {
        let pid = libc::c_int::try_from(pid).ok()?;
        // SAFETY: an all-zero proc_taskinfo is valid: it holds integers only.
        let mut info: libc::proc_taskinfo = unsafe { std::mem::zeroed() };
        let size = libc::c_int::try_from(size_of::<libc::proc_taskinfo>()).ok()?;
        // SAFETY: proc_pidinfo writes at most `size` bytes into `info`, which has that size.
        let written = unsafe {
            libc::proc_pidinfo(pid, libc::PROC_PIDTASKINFO, 0, (&raw mut info).cast(), size)
        };
        (written == size).then(|| info.pti_total_user + info.pti_total_system)
    }
}

#[cfg(target_os = "linux")]
mod platform {
    pub(super) fn cpu_used(pid: u32) -> Option<u64> {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        // The command name, in parentheses, may hold spaces: fields count from after it.
        let fields: Vec<&str> = stat
            .get(stat.rfind(')')? + 1..)?
            .split_whitespace()
            .collect();
        // utime and stime, fields 14 and 15 of the whole line.
        let user: u64 = fields.get(11)?.parse().ok()?;
        let system: u64 = fields.get(12)?.parse().ok()?;
        Some(user + system)
    }
}

#[cfg(test)]
mod tests {
    use super::cpu_used;

    #[test]
    fn a_working_process_uses_more_cpu_over_time() {
        let pid = std::process::id();
        let before = cpu_used(pid).expect("this process's CPU time");
        let mut spin = 0u64;
        while cpu_used(pid).expect("this process's CPU time") == before {
            spin = std::hint::black_box(spin.wrapping_add(1));
        }
    }
}
