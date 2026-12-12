use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};

pub(super) struct Task<T> {
    receiver: mpsc::Receiver<T>,
    cancelled: Arc<AtomicBool>,
}

impl<T: Send + 'static> Task<T> {
    pub(super) fn start(work: impl FnOnce(&AtomicBool) -> T + Send + 'static) -> Self {
        let (sender, receiver) = mpsc::sync_channel(1);
        let cancelled = Arc::new(AtomicBool::new(false));
        let worker_flag = cancelled.clone();
        std::thread::spawn(move || {
            if !worker_flag.load(Ordering::Relaxed) {
                let result = work(&worker_flag);
                let _ = sender.send(result);
            }
        });
        Self {
            receiver,
            cancelled,
        }
    }

    pub(super) fn poll(&self) -> Option<T> {
        self.receiver.try_recv().ok()
    }
}

impl<T> Drop for Task<T> {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Relaxed);
    }
}
