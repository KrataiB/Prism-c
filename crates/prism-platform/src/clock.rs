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
    wait_with_spin(deadline, Duration::from_micros(80));
}

/// Wait at least `delay` for packet credit. An oversleep contributes to the
/// next packet, so Unix senders can yield even for sub-frame intervals.
/// Uses the current thread's timer. This does not change scheduling policy.
pub fn wait_for_pacing(delay: Duration) {
    let Some(deadline) = Instant::now().checked_add(delay) else {
        std::thread::sleep(delay);
        return;
    };
    let spin = if cfg!(unix) { 8 } else { 150 };
    wait_with_spin(deadline, Duration::from_micros(spin));
}

fn wait_with_spin(deadline: Instant, spin: Duration) {
    while let Some(remaining) = deadline.checked_duration_since(Instant::now()) {
        if remaining <= spin {
            std::hint::spin_loop();
            continue;
        }
        let delay = remaining.saturating_sub(spin);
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
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::ptr;

    thread_local! {
        static TIMER: Option<OwnedFd> = {
            // SAFETY: kqueue takes no arguments. On success it transfers
            // ownership of a new descriptor to the calling thread.
            let fd = unsafe { libc::kqueue() };
            if fd < 0 {
                None
            } else {
                // SAFETY: this is the only owner of the fresh descriptor.
                let queue = unsafe { OwnedFd::from_raw_fd(fd) };
                // SAFETY: fd remains open and F_SETFD takes an integer flag.
                let rc = unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) };
                (rc == 0).then_some(queue)
            }
        };
    }
    let Ok(ns) = isize::try_from(delay.as_nanos()) else {
        return false;
    };
    TIMER
        .try_with(|timer| {
            let Some(queue) = timer else { return false };
            // A one-shot timer with NOTE_CRITICAL asks Darwin to minimize
            // coalescing. Replacing the same identifier also handles a signal
            // interrupting a previous wait on this thread.
            let change = libc::kevent {
                ident: 1,
                filter: libc::EVFILT_TIMER,
                flags: libc::EV_ADD | libc::EV_ONESHOT,
                fflags: libc::NOTE_NSECONDS | libc::NOTE_CRITICAL,
                data: ns,
                udata: ptr::null_mut(),
            };
            let mut result = change;
            // SAFETY: the queue is live. Each pointer addresses one initialized
            // event until kevent returns. No user pointers are registered.
            let count = unsafe {
                libc::kevent(
                    queue.as_raw_fd(),
                    &raw const change,
                    1,
                    &raw mut result,
                    1,
                    ptr::null(),
                )
            };
            count == 1 && result.flags & libc::EV_ERROR == 0
        })
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packet_waits_cover_the_full_requested_interval() {
        for micros in [0, 3, 53, 240, 1_000] {
            let delay = Duration::from_micros(micros);
            let start = Instant::now();
            wait_for_pacing(delay);
            assert!(start.elapsed() >= delay);
        }
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn video_timer_rearms_and_is_private_to_the_calling_thread() {
        let workers = std::array::from_fn::<_, 2, _>(|_| {
            std::thread::spawn(|| {
                for _ in 0..3 {
                    let delay = Duration::from_millis(2);
                    let start = Instant::now();
                    assert!(darwin_wait(delay));
                    assert!(start.elapsed() >= delay);
                }
            })
        });
        for worker in workers {
            worker.join().unwrap();
        }
    }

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
