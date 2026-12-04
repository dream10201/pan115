//! Network and file I/O run on a dedicated Tokio runtime (reqwest requires it);
//! GPUI tasks await the returned handles on their own executors.

use std::pin::Pin;
use std::sync::LazyLock;
use std::task::{Context, Poll};

use tokio::runtime::Runtime;
use tokio::task::JoinHandle;

use crate::api::{Error, Result};

static RUNTIME: LazyLock<Runtime> = LazyLock::new(|| {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .thread_name("pan115-io")
        .enable_all()
        .build()
        .expect("failed to start the I/O runtime")
});

/// Runs `work` on the I/O runtime. Dropping the returned handle cancels it.
pub fn spawn<T: Send + 'static>(work: impl Future<Output = Result<T>> + Send + 'static) -> Spawned<T> {
    Spawned(RUNTIME.spawn(work))
}

pub struct Spawned<T>(JoinHandle<Result<T>>);

impl<T> Future for Spawned<T> {
    type Output = Result<T>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        Pin::new(&mut self.0)
            .poll(cx)
            .map(|joined| joined.unwrap_or_else(|error| Err(Error::Local(error.to_string()))))
    }
}

impl<T> Drop for Spawned<T> {
    fn drop(&mut self) {
        self.0.abort();
    }
}
