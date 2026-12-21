//! Process resource helpers for benchmarks and diagnostics.

/// Peak resident set size in bytes (`getrusage(RUSAGE_SELF).ru_maxrss`; Apple
/// kernels report bytes, other Unix kernels report KiB). Zero when unavailable.
#[must_use]
pub fn peak_rss_bytes() -> u64 {
    #[cfg(unix)]
    {
        use core::mem::MaybeUninit;

        let mut usage = MaybeUninit::<libc::rusage>::uninit();
        // SAFETY: RUSAGE_SELF is a valid `who`, `usage.as_mut_ptr()` points to a
        // writable `rusage`, and `getrusage` initializes it completely on rc == 0.
        #[allow(unsafe_code)]
        let rc = unsafe { libc::getrusage(libc::RUSAGE_SELF, usage.as_mut_ptr()) };
        if rc == 0 {
            // SAFETY: `getrusage` returned 0, so `usage` is initialized.
            #[allow(unsafe_code)]
            let usage = unsafe { usage.assume_init() };
            let maxrss = u64::try_from(usage.ru_maxrss).unwrap_or(0);
            return if cfg!(target_vendor = "apple") {
                maxrss
            } else {
                maxrss.saturating_mul(1024)
            };
        }
    }
    0
}
