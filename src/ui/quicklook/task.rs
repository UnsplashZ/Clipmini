use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex, OnceLock};

type Job = Box<dyn FnOnce() + Send + 'static>;

struct WorkerSlot {
    job: Mutex<Option<Job>>,
    ready: Condvar,
}

fn shared_worker() -> &'static Arc<WorkerSlot> {
    static WORKER: OnceLock<Arc<WorkerSlot>> = OnceLock::new();
    WORKER.get_or_init(|| {
        let slot = Arc::new(WorkerSlot {
            job: Mutex::new(None),
            ready: Condvar::new(),
        });
        let worker_slot = Arc::clone(&slot);
        let _ = std::thread::Builder::new()
            .name("clipmini-quicklook-task".into())
            .spawn(move || loop {
                let job = {
                    let mut guard = worker_slot
                        .job
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    while guard.is_none() {
                        guard = worker_slot
                            .ready
                            .wait(guard)
                            .unwrap_or_else(|poisoned| poisoned.into_inner());
                    }
                    guard.take()
                };
                if let Some(job) = job {
                    job();
                }
            });
        slot
    })
}

pub(super) struct Task<T> {
    receiver: mpsc::Receiver<T>,
    cancelled: Arc<AtomicBool>,
}

impl<T: Send + 'static> Task<T> {
    pub(super) fn start(work: impl FnOnce(&AtomicBool) -> T + Send + 'static) -> Self {
        let (sender, receiver) = mpsc::sync_channel(1);
        let cancelled = Arc::new(AtomicBool::new(false));
        let worker_flag = cancelled.clone();
        let slot = shared_worker();
        // Keep only the latest unstarted request; previous dropped Tasks already
        // set their cancellation flag so stale work is skipped without spawning
        // unbounded OS threads during rapid scrolling.
        {
            let mut guard = slot
                .job
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            *guard = Some(Box::new(move || {
                if !worker_flag.load(Ordering::Relaxed) {
                    let result = work(&worker_flag);
                    let _ = sender.send(result);
                }
            }));
        }
        slot.ready.notify_one();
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
