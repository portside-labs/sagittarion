//! Background work: futures on the app's tokio runtime whose results the UI picks up on a later frame.

use std::future::Future;
use std::sync::{Arc, OnceLock};

use parking_lot::Mutex;

static RUNTIME: OnceLock<tokio::runtime::Runtime> = OnceLock::new();

pub fn runtime() -> &'static tokio::runtime::Runtime {
    RUNTIME.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .thread_name("sag-io")
            .worker_threads(std::thread::available_parallelism().map(|n| n.get().clamp(2, 8)).unwrap_or(4))
            .build()
            .expect("tokio runtime")
    })
}

/// A running future. Poll it each frame; the UI is repainted when it finishes.
pub struct Task<T> {
    slot: Arc<Mutex<Option<anyhow::Result<T>>>>,
    handle: tokio::task::JoinHandle<()>,
    done: bool,
}

impl<T: Send + 'static> Task<T> {
    pub fn spawn(ctx: &egui::Context, fut: impl Future<Output = anyhow::Result<T>> + Send + 'static) -> Task<T> {
        let slot = Arc::new(Mutex::new(None));
        let s = slot.clone();
        let ctx = ctx.clone();
        let handle = runtime().spawn(async move {
            let r = fut.await;
            *s.lock() = Some(r);
            ctx.request_repaint();
        });
        Task { slot, handle, done: false }
    }

    /// Runs blocking work on tokio's blocking pool.
    pub fn blocking(ctx: &egui::Context, f: impl FnOnce() -> anyhow::Result<T> + Send + 'static) -> Task<T> {
        Task::spawn(ctx, async move { tokio::task::spawn_blocking(f).await? })
    }

    /// The result, once (later calls return `None`).
    pub fn poll(&mut self) -> Option<anyhow::Result<T>> {
        if self.done {
            return None;
        }
        let r = self.slot.lock().take();
        if r.is_some() {
            self.done = true;
        }
        r
    }

    pub fn is_running(&self) -> bool {
        !self.done && self.slot.lock().is_none()
    }

    pub fn abort(&self) {
        self.handle.abort();
    }
}

impl<T> Drop for Task<T> {
    fn drop(&mut self) {
        // A dropped task's result is not wanted; let it finish on its own unless it never will.
    }
}

/// Polls an optional task, clearing it when done.
pub fn take<T: Send + 'static>(task: &mut Option<Task<T>>) -> Option<anyhow::Result<T>> {
    let r = task.as_mut()?.poll();
    if r.is_some() {
        *task = None;
    }
    r
}
