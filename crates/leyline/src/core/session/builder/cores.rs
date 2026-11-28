use std::future::Future;

use super::SessionBuilder;
use crate::core::session::Session;
use crate::error::Result;

impl SessionBuilder {
    /// Runs `work` once per CPU core, each on its own single-threaded runtime (pinned to a distinct CPU on Linux when the worker count matches the allowed CPU set) with a session that shares cookies, cache, tokens and HSTS but keeps its own connections, and returns every core's output.
    pub fn run_per_core<F, Fut, T>(self, work: F) -> Result<Vec<T>>
    where
        F: Fn(Session) -> Fut + Sync,
        Fut: Future<Output = T>,
        T: Send,
    {
        let cores = std::thread::available_parallelism().map_or(1, std::num::NonZero::get);
        self.run_workers(cores, work)
    }

    /// Runs `work` on `workers` single-threaded runtimes (pinned on Linux when `workers` matches the allowed CPU set) with core-local sessions that share cookies, cache, tokens and HSTS, and returns every worker's output.
    pub fn run_per_core_with<F, Fut, T>(self, workers: usize, work: F) -> Result<Vec<T>>
    where
        F: Fn(Session) -> Fut + Sync,
        Fut: Future<Output = T>,
        T: Send,
    {
        if workers == 0 {
            return Err(crate::error::Error::config(
                "run_per_core_with requires at least one worker",
            ));
        }
        self.run_workers(workers, work)
    }

    fn run_workers<F, Fut, T>(self, workers: usize, work: F) -> Result<Vec<T>>
    where
        F: Fn(Session) -> Fut + Sync,
        Fut: Future<Output = T>,
        T: Send,
    {
        #[cfg(target_os = "linux")]
        let cpus = crate::net::allowed_cpus();
        let root = self.build()?;
        std::thread::scope(|scope| {
            let threads: Vec<_> = (0..workers)
                .map(|idx| {
                    let (session, work) = (root.per_core(), &work);
                    #[cfg(target_os = "linux")]
                    let cpu = (cpus.len() == workers).then(|| cpus[idx]);
                    #[cfg(not(target_os = "linux"))]
                    let _ = idx;
                    scope.spawn(move || -> Result<T> {
                        #[cfg(target_os = "linux")]
                        if let Some(cpu) = cpu {
                            crate::net::pin_to_cpu(cpu);
                        }
                        let runtime = tokio::runtime::Builder::new_current_thread()
                            .enable_all()
                            .build()?;
                        Ok(runtime.block_on(work(session)))
                    })
                })
                .collect();
            threads
                .into_iter()
                .map(|thread| {
                    thread
                        .join()
                        .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
                })
                .collect()
        })
    }
}
