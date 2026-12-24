//! Monotonic clock: milliseconds and nanoseconds since process start.

use std::sync::LazyLock;
use std::time::{Duration, Instant};

static START: LazyLock<Instant> = LazyLock::new(Instant::now);

/// Milliseconds elapsed since the first call in this process (monotonic).
#[must_use]
pub fn monotonic_ms() -> u64 {
    u64::try_from(START.elapsed().as_millis()).unwrap_or(u64::MAX)
}

/// Nanoseconds elapsed since the first call in this process (monotonic).
#[must_use]
pub fn monotonic_ns() -> u64 {
    u64::try_from(START.elapsed().as_nanos()).unwrap_or(u64::MAX)
}

/// Wait for an absolute frame deadline. Use one origin for the whole capture
/// sequence so an overrun does not shift later frames. Late calls return
/// immediately. The OS may still wake the thread late.
pub fn wait_until(deadline: Instant) {
    while let Some(remaining) = deadline.checked_duration_since(Instant::now()) {
        if remaining <= Duration::from_micros(80) {
            std::hint::spin_loop();
            continue;
        }
        let delay = remaining.saturating_sub(Duration::from_micros(80));
        #[cfg(target_os = "macos")]
        if darwin_wait(delay) {
            continue;
        }
        std::thread::sleep(delay);
    }
}

/// Request user-initiated scheduling on a dedicated macOS video thread.
/// This changes only the calling thread and lasts until it exits or changes
/// its scheduling class. Call explicitly, before entering the video loop.
///
/// # Errors
/// Returns the system error if the thread cannot accept a QoS request.
#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
pub fn request_video_qos() -> std::io::Result<()> {
    unsafe extern "C" {
        fn pthread_set_qos_class_self_np(class: u32, priority: i32) -> i32;
    }
    // SAFETY: sys/qos.h defines QOS_CLASS_USER_INITIATED as 0x19. Relative
    // priority zero is in range. Only the current thread is affected.
    let rc = unsafe { pthread_set_qos_class_self_np(0x19, 0) };
    if rc == 0 {
        Ok(())
    } else {
        Err(std::io::Error::from_raw_os_error(rc))
    }
}

#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
fn darwin_wait(delay: Duration) -> bool {
    #[repr(C)]
    struct Timebase {
        numer: u32,
        denom: u32,
    }
    unsafe extern "C" {
        fn mach_absolute_time() -> u64;
        fn mach_timebase_info(info: *mut Timebase) -> i32;
        fn mach_wait_until(deadline: u64) -> i32;
    }
    static SCALE: LazyLock<Option<Timebase>> = LazyLock::new(|| {
        let mut scale = Timebase { numer: 0, denom: 0 };
        // SAFETY: the C layout matches mach_timebase_info_data_t. The
        // writable buffer remains live through the call.
        let rc = unsafe { mach_timebase_info(&raw mut scale) };
        (rc == 0 && scale.numer != 0 && scale.denom != 0).then_some(scale)
    });
    let Some(scale) = SCALE.as_ref() else {
        return false;
    };
    let ticks = delay.as_nanos() * u128::from(scale.denom) / u128::from(scale.numer);
    let Ok(ticks) = u64::try_from(ticks) else {
        return false;
    };
    // SAFETY: both calls take only scalar values and use the same Mach
    // uptime clock. A failed wait falls back to the portable sleep.
    unsafe {
        mach_absolute_time()
            .checked_add(ticks)
            .is_some_and(|due| mach_wait_until(due) == 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn video_wait_reaches_future_and_elapsed_deadlines() {
        let now = Instant::now();
        wait_until(now);
        let due = now + std::time::Duration::from_millis(3);
        wait_until(due);
        assert!(Instant::now() >= due);
    }

    #[test]
    fn monotonic_never_goes_backwards() {
        let a = monotonic_ns();
        let b = monotonic_ns();
        assert!(b >= a);
        assert!(monotonic_ms() >= a / 1_000_000);
    }
}
