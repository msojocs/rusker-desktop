//! Shared Tokio runtime builder for backend services (Engine, RuntimeHost,
//! Updates). Bounds the worker pool size for an I/O-oriented desktop app
//! instead of spawning a separate full-core runtime per service.

use std::{io, sync::Arc};

use tokio::runtime::Runtime;

const MAX_WORKER_THREADS: usize = 4;

fn worker_thread_count(available_parallelism: usize) -> usize {
    available_parallelism.clamp(2, MAX_WORKER_THREADS)
}

/// Builds a bounded multi-threaded Tokio runtime shared across services.
pub fn build_shared_runtime() -> io::Result<Arc<Runtime>> {
    let workers = std::thread::available_parallelism()
        .map(|count| worker_thread_count(count.get()))
        .unwrap_or(2);
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(workers)
        .enable_all()
        .thread_name("rusker-io")
        .build()
        .map(Arc::new)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn worker_threads_are_bounded_between_two_and_four() {
        assert_eq!(worker_thread_count(1), 2);
        assert_eq!(worker_thread_count(2), 2);
        assert_eq!(worker_thread_count(3), 3);
        assert_eq!(worker_thread_count(4), 4);
        assert_eq!(worker_thread_count(16), 4);
        assert_eq!(worker_thread_count(64), 4);
    }
}
