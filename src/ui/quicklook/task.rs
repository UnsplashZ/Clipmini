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

    pub(super) fn poll(&self) -> Option<Result<T, mpsc::TryRecvError>> {
        match self.receiver.try_recv() {
            Err(mpsc::TryRecvError::Empty) => None,
            Err(mpsc::TryRecvError::Disconnected) => Some(Err(mpsc::TryRecvError::Disconnected)),
            Ok(result) => Some(Ok(result)),
        }
    }
}

impl<T> Drop for Task<T> {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disconnected_worker_finishes_polling() {
        let (sender, receiver) = mpsc::channel::<()>();
        let task = Task {
            receiver,
            cancelled: Arc::new(AtomicBool::new(false)),
        };
        assert_eq!(task.poll(), None);
        drop(sender);
        assert_eq!(task.poll(), Some(Err(mpsc::TryRecvError::Disconnected)));
    }
}
