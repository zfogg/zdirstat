//! Cleanup tasks polled by the host's existing terminal event loop.

use std::{
    io,
    sync::mpsc::{self, Receiver, TryRecvError},
    thread,
};

pub struct CleanupJob<T> {
    receiver: Receiver<T>,
}

impl<T: Send + 'static> CleanupJob<T> {
    pub fn start(task: impl FnOnce() -> T + Send + 'static) -> io::Result<Self> {
        let (sender, receiver) = mpsc::channel();
        thread::Builder::new()
            .name("zdirstat-cleanup".into())
            .spawn(move || {
                let _ = sender.send(task());
            })?;
        Ok(Self { receiver })
    }

    /// A dropped sender indicates a worker failure. Dropping this job abandons
    /// the result only; a confirmed operation must stay visible until done.
    pub fn poll(&self) -> io::Result<Option<T>> {
        match self.receiver.try_recv() {
            Ok(result) => Ok(Some(result)),
            Err(TryRecvError::Empty) => Ok(None),
            Err(TryRecvError::Disconnected) => Err(io::Error::other("cleanup worker stopped")),
        }
    }
}
