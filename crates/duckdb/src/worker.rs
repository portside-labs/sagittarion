//! A thread that owns one connection and runs jobs on it in order.
//!
//! DuckDB's API is blocking and a connection must not be used from two threads at once, so every
//! connection lives on its own thread and the async side sends it closures.

use std::panic::AssertUnwindSafe;
use std::sync::mpsc;

use anyhow::anyhow;
use parking_lot::Mutex;

type Job<C> = Box<dyn FnOnce(&mut C) + Send>;

pub(crate) struct Worker<C> {
    tx: Mutex<Option<mpsc::Sender<Job<C>>>>,
}

impl<C: 'static> Worker<C> {
    /// Starts a thread, builds the connection on it with `init`, and waits until that is done.
    pub(crate) async fn start<F>(name: &str, init: F) -> anyhow::Result<Self>
    where
        F: FnOnce() -> anyhow::Result<C> + Send + 'static,
    {
        let (tx, rx) = mpsc::channel::<Job<C>>();
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel::<anyhow::Result<()>>();
        std::thread::Builder::new().name(name.to_string()).spawn(move || {
            let mut conn = match std::panic::catch_unwind(AssertUnwindSafe(init)) {
                Ok(Ok(c)) => {
                    let _ = ready_tx.send(Ok(()));
                    c
                }
                Ok(Err(e)) => {
                    let _ = ready_tx.send(Err(e));
                    return;
                }
                Err(_) => {
                    let _ = ready_tx.send(Err(anyhow!("opening the database panicked")));
                    return;
                }
            };
            while let Ok(job) = rx.recv() {
                // A panicking job drops its reply sender, which the caller sees as an error; the
                // connection stays usable for the next job.
                if std::panic::catch_unwind(AssertUnwindSafe(|| job(&mut conn))).is_err() {
                    tracing::error!("duckdb worker job panicked");
                }
            }
        })?;
        ready_rx.await.map_err(|_| anyhow!("the database thread stopped while opening"))??;
        Ok(Worker { tx: Mutex::new(Some(tx)) })
    }

    /// Runs `f` on the connection's thread and returns its result.
    pub(crate) async fn run<R, F>(&self, f: F) -> anyhow::Result<R>
    where
        F: FnOnce(&mut C) -> R + Send + 'static,
        R: Send + 'static,
    {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let job: Job<C> = Box::new(move |c| {
            let _ = tx.send(f(c));
        });
        {
            let guard = self.tx.lock();
            let sender = guard.as_ref().ok_or_else(|| anyhow!("the connection is closed"))?;
            sender.send(job).map_err(|_| anyhow!("the connection is closed"))?;
        }
        rx.await.map_err(|_| anyhow!("the database call failed unexpectedly (internal panic)"))
    }

    /// Stops accepting jobs; the thread exits (closing the connection) after the job it is running.
    pub(crate) fn close(&self) {
        self.tx.lock().take();
    }
}
