use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::thread;

pub(super) const JOB_FAILED: &str = "Background processing did not complete. Try again.";

static WORKER_BUSY: AtomicBool = AtomicBool::new(false);

struct WorkerPermit;

impl WorkerPermit {
    fn try_acquire() -> Option<Self> {
        WORKER_BUSY
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .ok()
            .map(|_| Self)
    }
}

impl Drop for WorkerPermit {
    fn drop(&mut self) {
        WORKER_BUSY.store(false, Ordering::Release);
    }
}

pub(super) struct Job<T> {
    launch: Option<Box<dyn FnOnce(WorkerPermit) -> std::io::Result<()> + Send>>,
    result: Receiver<T>,
}

impl<T: Send + 'static> Job<T> {
    pub(super) fn new(work: impl FnOnce() -> T + Send + 'static) -> Self {
        let (sender, result) = mpsc::sync_channel(1);
        let launch = Box::new(move |permit| {
            thread::Builder::new()
                .name("clipmini-compose-output".into())
                .spawn(move || {
                    let _permit = permit;
                    let value = objc2::rc::autoreleasepool(|_| work());
                    let _ = sender.send(value);
                })
                .map(|_| ())
        });
        Self {
            launch: Some(launch),
            result,
        }
    }

    pub(super) fn poll(&mut self) -> Option<Result<T, &'static str>> {
        if self.launch.is_some() {
            let permit = WorkerPermit::try_acquire()?;
            if let Some(launch) = self.launch.take() {
                if launch(permit).is_err() {
                    return Some(Err(JOB_FAILED));
                }
            }
        }
        match self.result.try_recv() {
            Ok(value) => Some(Ok(value)),
            Err(TryRecvError::Empty) => None,
            Err(TryRecvError::Disconnected) => Some(Err(JOB_FAILED)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    fn dropping_jobs_discards_pending_work_and_releases_the_worker_for_the_next_job() {
        let (started_sender, started) = mpsc::sync_channel(1);
        let (release, released) = mpsc::sync_channel(1);
        let caller = thread::current().id();
        let mut running = Job::new(move || {
            started_sender.send(thread::current().id()).unwrap();
            released.recv().unwrap();
            "stale output"
        });
        assert!(running.poll().is_none());
        assert_ne!(
            started.recv_timeout(Duration::from_secs(2)).unwrap(),
            caller
        );

        let (ran, was_run) = mpsc::channel();
        let mut queued = Job::new(move || ran.send(()).unwrap());
        assert!(queued.poll().is_none());
        drop(queued);
        assert_eq!(was_run.try_recv(), Err(TryRecvError::Disconnected));
        drop(running);
        release.send(()).unwrap();

        let mut next = Job::new(|| "current output");
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            if let Some(result) = next.poll() {
                assert_eq!(result, Ok("current output"));
                break;
            }
            assert!(Instant::now() < deadline);
            thread::yield_now();
        }
    }
}
