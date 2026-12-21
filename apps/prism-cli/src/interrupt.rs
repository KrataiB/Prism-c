use std::sync::atomic::{AtomicBool, Ordering};

pub fn run<T>(
    name: &str,
    operation: impl FnOnce(&AtomicBool) -> Result<T, String>,
) -> Result<T, String> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_io()
        .build()
        .map_err(|e| format!("starting interrupt monitor: {e}"))?;
    let cancelled = AtomicBool::new(false);
    std::thread::scope(|scope| {
        let (stop, done) = tokio::sync::oneshot::channel();
        let monitor = scope.spawn(|| {
            runtime.block_on(async {
                tokio::select! {
                    interrupt = tokio::signal::ctrl_c() => {
                        cancelled.store(true, Ordering::Relaxed);
                        interrupt
                    }
                    _ = done => Ok(()),
                }
            })
        });
        let result = operation(&cancelled);
        let _ = stop.send(());
        monitor
            .join()
            .map_err(|_| "interrupt monitor panicked")?
            .map_err(|e| format!("watching for Ctrl-C: {e}"))?;
        if cancelled.load(Ordering::Relaxed) {
            return Err(format!("{name} interrupted"));
        }
        result
    })
}
