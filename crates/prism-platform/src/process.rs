//! Process resource helpers for benchmarks and diagnostics.

#[cfg(unix)]
fn usage() -> Option<libc::rusage> {
    let mut value = core::mem::MaybeUninit::<libc::rusage>::uninit();
    // SAFETY: RUSAGE_SELF is valid and the kernel initializes the writable
    // rusage completely on success. No fields are read on failure.
    #[allow(unsafe_code)]
    unsafe {
        if libc::getrusage(libc::RUSAGE_SELF, value.as_mut_ptr()) == 0 {
            return Some(value.assume_init());
        }
    }
    None
}

/// Peak resident set size in bytes (`getrusage(RUSAGE_SELF).ru_maxrss`; Apple
/// kernels report bytes, other Unix kernels report KiB). Zero when unavailable.
#[must_use]
pub fn peak_rss_bytes() -> u64 {
    #[cfg(windows)]
    #[allow(unsafe_code)]
    // SAFETY: The pseudo handle remains valid and the size matches the writable structure.
    unsafe {
        use windows::Win32::System::{
            ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS},
            Threading::GetCurrentProcess,
        };
        let mut counters = PROCESS_MEMORY_COUNTERS::default();
        let size = std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
        if GetProcessMemoryInfo(GetCurrentProcess(), &raw mut counters, size).is_ok() {
            return counters.PeakWorkingSetSize as u64;
        }
    }
    #[cfg(unix)]
    if let Some(value) = usage() {
        let maxrss = u64::try_from(value.ru_maxrss).unwrap_or(0);
        return if cfg!(target_vendor = "apple") {
            maxrss
        } else {
            maxrss.saturating_mul(1024)
        };
    }
    0
}

/// Total process user and system CPU time in microseconds, or zero when unavailable.
#[must_use]
pub fn cpu_time_us() -> u64 {
    #[cfg(windows)]
    #[allow(unsafe_code)]
    // SAFETY: The current process handle is borrowed and each output is a distinct FILETIME.
    unsafe {
        use windows::Win32::{
            Foundation::FILETIME,
            System::Threading::{GetCurrentProcess, GetProcessTimes},
        };
        let [mut created, mut end, mut kernel, mut user] = [FILETIME::default(); 4];
        if GetProcessTimes(
            GetCurrentProcess(),
            &raw mut created,
            &raw mut end,
            &raw mut kernel,
            &raw mut user,
        )
        .is_ok()
        {
            let ticks =
                |t: FILETIME| u64::from(t.dwHighDateTime) << 32 | u64::from(t.dwLowDateTime);
            return ticks(kernel).saturating_add(ticks(user)) / 10;
        }
    }
    #[cfg(unix)]
    if let Some(value) = usage() {
        let us = |v: libc::timeval| (v.tv_sec as u64) * 1_000_000 + v.tv_usec as u64;
        return us(value.ru_utime) + us(value.ru_stime);
    }
    0
}

#[cfg(test)]
mod tests {
    #[test]
    fn process_counters_are_available() {
        assert!(super::peak_rss_bytes() > 0);
        let start = super::cpu_time_us();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while super::cpu_time_us() == start && std::time::Instant::now() < deadline {
            std::hint::spin_loop();
        }
        assert!(super::cpu_time_us() > start);
    }
}
