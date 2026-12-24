//! A stream owns its workers. No borrowed frame or socket crosses into a job.
use std::sync::{Arc, Mutex, mpsc};
use std::thread;

use crate::{Result, SdkError};
type Job = Box<dyn FnOnce() + Send>;

pub(crate) struct Workers {
    queue: Option<mpsc::SyncSender<Job>>,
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
        let (queue, rx) = mpsc::sync_channel::<Job>(9);
        let rx = Arc::new(Mutex::new(rx));

        let mut pool = Self {
            queue: Some(queue),
            threads: Vec::with_capacity(count),
        };
        for _ in 0..count {
            let rx = Arc::clone(&rx);
            let handle = thread::Builder::new()
                .name("prism-strip".into())
                .spawn(move || {
                    loop {
                        let job = {
                            let Ok(lock) = rx.lock() else { break };
                            lock.recv()
                        };
                        let Ok(job) = job else { break };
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
        self.queue
            .as_ref()
            .expect("active worker queue")
            .send(Box::new(job))
            .map_err(|_| SdkError::Codec("worker pool closed".into()))
    }
}

impl Drop for Workers {
    fn drop(&mut self) {
        self.queue.take();
        for t in self.threads.drain(..) {
            let _ = t.join();
        }
    }
}
