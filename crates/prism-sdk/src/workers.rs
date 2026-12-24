//! A stream owns its workers. No borrowed frame or socket crosses into a job.
use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex};
use std::thread;

use crate::{Result, SdkError};
type Job = Box<dyn FnOnce() + Send>;

const CAPACITY: usize = 9;

struct State {
    jobs: VecDeque<Job>,
    closed: bool,
}

struct Queue {
    state: Mutex<State>,
    ready: Condvar,
    space: Condvar,
}

impl Queue {
    // A sleeping worker releases the queue mutex. Each submission can
    // wake another worker even before an earlier one starts its job.
    fn receive(&self) -> Option<Job> {
        let state = self.state.lock().ok()?;
        let mut state = self
            .ready
            .wait_while(state, |s| s.jobs.is_empty() && !s.closed)
            .ok()?;
        let job = state.jobs.pop_front();
        drop(state);
        self.space.notify_one();
        job
    }
}

pub(crate) struct Workers {
    queue: Arc<Queue>,
    threads: Vec<thread::JoinHandle<()>>,
}

impl Workers {
    #[cfg(feature = "jpegxs")]
    pub fn new() -> Result<Self> {
        Self::with_count(
            thread::available_parallelism()
                .map_or(1, usize::from)
                .min(8),
        )
    }
    pub(crate) fn with_count(count: usize) -> Result<Self> {
        if count == 0 {
            return Err(SdkError::InvalidConfig("empty worker pool"));
        }
        let mut pool = Self {
            queue: Arc::new(Queue {
                state: Mutex::new(State {
                    jobs: VecDeque::with_capacity(CAPACITY),
                    closed: false,
                }),
                ready: Condvar::new(),
                space: Condvar::new(),
            }),
            threads: Vec::with_capacity(count),
        };
        for _ in 0..count {
            let queue = Arc::clone(&pool.queue);
            let handle = thread::Builder::new()
                .name("prism-strip".into())
                .spawn(move || {
                    while let Some(job) = queue.receive() {
                        // Closing the per-picture result channel reports a panicked job.
                        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(job));
                    }
                })
                .map_err(|e| SdkError::Codec(e.to_string()))?;
            pool.threads.push(handle);
        }
        Ok(pool)
    }
    pub fn submit(&self, job: impl FnOnce() + Send + 'static) -> Result<()> {
        let job = Box::new(job);
        let closed = || SdkError::Codec("worker pool closed".into());
        let state = self.queue.state.lock().map_err(|_| closed())?;
        let mut state = self
            .queue
            .space
            .wait_while(state, |s| s.jobs.len() == CAPACITY && !s.closed)
            .map_err(|_| closed())?;
        if state.closed {
            return Err(closed());
        }
        state.jobs.push_back(job);
        drop(state);
        self.queue.ready.notify_one();
        Ok(())
    }
}

impl Drop for Workers {
    fn drop(&mut self) {
        self.queue
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .closed = true;
        self.queue.ready.notify_all();
        for t in self.threads.drain(..) {
            let _ = t.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::Workers;
    use std::sync::{Arc, Condvar, Mutex, mpsc};
    use std::time::Duration;

    #[test]
    fn blocked_jobs_wake_distinct_workers_and_shutdown_drains_the_queue() {
        assert!(Workers::with_count(0).is_err());
        let workers = Workers::with_count(4).unwrap();
        let (tx, rx) = mpsc::channel();
        let gate = Arc::new((Mutex::new(false), Condvar::new()));
        for i in 0..4 {
            let started = tx.clone();
            let gate = Arc::clone(&gate);
            workers
                .submit(move || {
                    started.send(i).unwrap();
                    let (lock, ready) = &*gate;
                    let (_guard, timeout) = ready
                        .wait_timeout_while(lock.lock().unwrap(), Duration::from_secs(5), |open| {
                            !*open
                        })
                        .unwrap();
                    assert!(!timeout.timed_out());
                    started.send(i + 4).unwrap();
                })
                .unwrap();
        }
        let mut first = (0..4)
            .map(|_| rx.recv_timeout(Duration::from_secs(3)).unwrap())
            .collect::<Vec<_>>();
        first.sort_unstable();
        assert_eq!(first, [0, 1, 2, 3]);
        for id in 8..17 {
            let done = tx.clone();
            workers.submit(move || done.send(id).unwrap()).unwrap();
        }
        drop(tx);
        *gate.0.lock().unwrap() = true;
        gate.1.notify_all();
        drop(workers);
        let mut completed = rx.into_iter().collect::<Vec<_>>();
        completed.sort_unstable();
        assert_eq!(completed, (4..17).collect::<Vec<_>>());
    }
}
