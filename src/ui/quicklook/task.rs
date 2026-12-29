use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex, OnceLock};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Lane {
    Labels = 0,
    Search = 1,
    Export = 2,
    Parse = 3,
}

type Job = Box<dyn FnOnce() + Send + 'static>;

const LANE_COUNT: usize = 4;

struct WorkerSlot {
    jobs: Mutex<[Option<Job>; LANE_COUNT]>,
    ready: Condvar,
}

fn take_next_job(jobs: &mut [Option<Job>; LANE_COUNT]) -> Option<Job> {
    jobs.iter_mut().find_map(Option::take)
}

fn shared_worker() -> &'static Arc<WorkerSlot> {
    static WORKER: OnceLock<Arc<WorkerSlot>> = OnceLock::new();
    WORKER.get_or_init(|| {
        let slot = Arc::new(WorkerSlot {
            jobs: Mutex::new([None, None, None, None]),
            ready: Condvar::new(),
        });
        let worker_slot = Arc::clone(&slot);
        let _ = std::thread::Builder::new()
            .name("clipmini-quicklook-task".into())
            .spawn(move || loop {
                let job = {
                    let mut guard = worker_slot
                        .jobs
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    loop {
                        if let Some(job) = take_next_job(&mut guard) {
                            break job;
                        }
                        guard = worker_slot
                            .ready
                            .wait(guard)
                            .unwrap_or_else(|poisoned| poisoned.into_inner());
                    }
                };
                job();
            });
        slot
    })
}

pub(super) struct Task<T> {
    receiver: mpsc::Receiver<T>,
    cancelled: Arc<AtomicBool>,
}

impl<T: Send + 'static> Task<T> {
    pub(super) fn start(lane: Lane, work: impl FnOnce(&AtomicBool) -> T + Send + 'static) -> Self {
        let (sender, receiver) = mpsc::sync_channel(1);
        let cancelled = Arc::new(AtomicBool::new(false));
        let worker_flag = cancelled.clone();
        let slot = shared_worker();
        // Keep only the latest unstarted request per lane; previous dropped
        // Tasks already set their cancellation flag so stale work is skipped
        // without spawning unbounded OS threads or cancelling other lanes.
        {
            let mut guard = slot
                .jobs
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard[lane as usize] = Some(Box::new(move || {
                if !worker_flag.load(Ordering::Relaxed) {
                    let result = work(&worker_flag);
                    if !worker_flag.load(Ordering::Relaxed) {
                        let _ = sender.send(result);
                    }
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

    #[test]
    fn lanes_stay_isolated_overwrite_same_lane_and_drain_by_priority() {
        let ran = Arc::new(Mutex::new(Vec::new()));
        let mut jobs: [Option<Job>; LANE_COUNT] = [None, None, None, None];
        for (lane, name) in [
            (Lane::Parse, "parse"),
            (Lane::Export, "export"),
            (Lane::Search, "search-old"),
            (Lane::Search, "search-new"),
            (Lane::Labels, "labels"),
        ] {
            let ran = Arc::clone(&ran);
            jobs[lane as usize] = Some(Box::new(move || {
                ran.lock().unwrap().push(name);
            }));
        }
        while let Some(job) = take_next_job(&mut jobs) {
            job();
        }
        assert_eq!(
            *ran.lock().unwrap(),
            ["labels", "search-new", "export", "parse"]
        );
    }
}
