//! Native Windows OCR through `Windows.Media.Ocr` (offline, device local).

use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread;
use std::time::Duration;

use windows::Foundation::AsyncOperationCompletedHandler;
use windows::Graphics::Imaging::{BitmapAlphaMode, BitmapPixelFormat, SoftwareBitmap};
use windows::Media::Ocr::OcrEngine;
use windows::Storage::Streams::DataWriter;
use windows::Win32::Foundation::E_INVALIDARG;
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx};

use crate::config::OcrOutcome;
use crate::events::UiEvent;
use crate::platform::image as imaging;
use crate::runtime::Runtime;

/// Longest edge handed to the recognizer; larger images keep their aspect ratio.
const OCR_MAX_EDGE: u32 = clipmini::constants::OCR_INPUT_MAX_EDGE_PX;

fn msg_image_unreadable() -> String {
    if crate::platform::time::preferred_chinese() {
        "无法读取图片，原图已保留".into()
    } else {
        "Couldn't read image; original kept.".into()
    }
}

fn msg_language_missing() -> String {
    if crate::platform::time::preferred_chinese() {
        "此电脑未安装 OCR 语言包".into()
    } else {
        "No OCR language is installed on this PC.".into()
    }
}

fn msg_recognition_failed() -> String {
    if crate::platform::time::preferred_chinese() {
        "文字识别失败，请重试".into()
    } else {
        "Text recognition failed.".into()
    }
}

/// One queued recognition request. The caller keeps ownership of staleness and
/// passes [`spawn`] a closure that reports whether the result is still wanted.
pub struct OcrJob {
    pub id: i64,
    pub generation: u64,
    pub png: Vec<u8>,
    pub selection: Option<[u32; 4]>,
}

struct PendingOcr {
    runtime: Arc<Runtime>,
    job: OcrJob,
    is_current: Arc<dyn Fn() -> bool + Send + Sync>,
}

struct ActiveOperation {
    cancel: Box<dyn Fn() + Send>,
}

struct QueueState {
    pending: Option<PendingOcr>,
    active: Option<ActiveOperation>,
}

struct OcrQueue {
    state: Mutex<QueueState>,
    ready: Condvar,
}

impl OcrQueue {
    fn global() -> Option<&'static Arc<Self>> {
        static WORKER: OnceLock<Option<Arc<OcrQueue>>> = OnceLock::new();
        WORKER
            .get_or_init(|| {
                let queue = Arc::new(Self {
                    state: Mutex::new(QueueState {
                        pending: None,
                        active: None,
                    }),
                    ready: Condvar::new(),
                });
                let worker_queue = Arc::clone(&queue);
                thread::Builder::new()
                    .name("clipmini-ocr".into())
                    .spawn(move || worker_loop(worker_queue))
                    .ok()?;
                Some(queue)
            })
            .as_ref()
    }

    fn submit(&self, pending: PendingOcr) {
        let cancel_op = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            state.pending = Some(pending);
            state.active.take()
        };
        if let Some(active) = cancel_op {
            (active.cancel)();
        }
        self.ready.notify_one();
    }

    fn has_pending(&self) -> bool {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pending
            .is_some()
    }

    fn set_active(&self, cancel: Box<dyn Fn() + Send>) -> bool {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.pending.is_some() {
            return false;
        }
        state.active = Some(ActiveOperation { cancel });
        true
    }

    fn clear_active(&self) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.active = None;
    }
}

/// Runs a recognition job on a single reusable MTA worker thread (latest-wins)
/// and reports the outcome through `UiEvent::OcrReady` while `is_current` still holds.
pub fn spawn(runtime: Arc<Runtime>, job: OcrJob, is_current: Arc<dyn Fn() -> bool + Send + Sync>) {
    if !is_current() {
        return;
    }
    let Some(queue) = OcrQueue::global() else {
        if is_current() {
            let _ = runtime.ui.send(UiEvent::OcrReady {
                id: job.id,
                generation: job.generation,
                outcome: OcrOutcome::Failed(msg_recognition_failed()),
            });
        }
        return;
    };
    queue.submit(PendingOcr {
        runtime,
        job,
        is_current,
    });
}

fn worker_loop(queue: Arc<OcrQueue>) {
    if unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.is_err() {
        loop {
            let mut state = queue.state.lock().unwrap_or_else(|e| e.into_inner());
            let Some(pending) = state.pending.take() else {
                drop(queue.ready.wait(state).unwrap_or_else(|e| e.into_inner()));
                continue;
            };
            drop(state);
            if (pending.is_current)() {
                let _ = pending.runtime.ui.send(UiEvent::OcrReady {
                    id: pending.job.id,
                    generation: pending.job.generation,
                    outcome: OcrOutcome::Failed(msg_recognition_failed()),
                });
            }
        }
    }
    loop {
        let pending = {
            let mut state = queue.state.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                if let Some(pending) = state.pending.take() {
                    break pending;
                }
                state = queue.ready.wait(state).unwrap_or_else(|e| e.into_inner());
            }
        };
        if !(pending.is_current)() {
            continue;
        }
        let outcome = match recognize_png(
            &pending.job.png,
            pending.job.selection,
            &queue,
            &*pending.is_current,
        ) {
            Ok(Some(text)) => OcrOutcome::Text(text),
            Ok(None) => OcrOutcome::NoText,
            Err(None) => continue, // superseded or cancelled
            Err(Some(message)) => OcrOutcome::Failed(message),
        };
        if (pending.is_current)() && !queue.has_pending() {
            let _ = pending.runtime.ui.send(UiEvent::OcrReady {
                id: pending.job.id,
                generation: pending.job.generation,
                outcome,
            });
        }
    }
}

fn premultiply_rgba(pixels: &mut [u8]) {
    for px in pixels.chunks_exact_mut(4) {
        let a = u16::from(px[3]);
        if a == 255 {
            continue;
        }
        if a == 0 {
            px[0] = 0;
            px[1] = 0;
            px[2] = 0;
        } else {
            px[0] = ((u16::from(px[0]) * a + 127) / 255) as u8;
            px[1] = ((u16::from(px[1]) * a + 127) / 255) as u8;
            px[2] = ((u16::from(px[2]) * a + 127) / 255) as u8;
        }
    }
}

fn software_bitmap_from_rgba(mut rgba: image::RgbaImage) -> windows::core::Result<SoftwareBitmap> {
    let width = i32::try_from(rgba.width()).map_err(|_| windows::core::Error::from(E_INVALIDARG))?;
    let height =
        i32::try_from(rgba.height()).map_err(|_| windows::core::Error::from(E_INVALIDARG))?;
    premultiply_rgba(rgba.as_mut());
    let writer = DataWriter::new()?;
    writer.WriteBytes(rgba.as_raw())?;
    let buffer = writer.DetachBuffer()?;
    SoftwareBitmap::CreateCopyWithAlphaFromBuffer(
        &buffer,
        BitmapPixelFormat::Rgba8,
        width,
        height,
        BitmapAlphaMode::Premultiplied,
    )
}

/// Returns `Err(None)` when the job was cancelled/superseded before completion.
fn recognize_png(
    png: &[u8],
    selection: Option<[u32; 4]>,
    queue: &OcrQueue,
    is_current: &(dyn Fn() -> bool + Send + Sync),
) -> Result<Option<String>, Option<String>> {
    let rgba = imaging::image_for_ocr(png, selection, OCR_MAX_EDGE)
        .ok_or_else(|| Some(msg_image_unreadable()))?;
    if !is_current() || queue.has_pending() {
        return Err(None);
    }
    let bitmap = software_bitmap_from_rgba(rgba).map_err(|_| Some(msg_image_unreadable()))?;
    if !is_current() || queue.has_pending() {
        return Err(None);
    }
    let engine = OcrEngine::TryCreateFromUserProfileLanguages()
        .map_err(|_| Some(msg_language_missing()))?;
    // Re-check staleness right before invoking RecognizeAsync.
    if !is_current() || queue.has_pending() {
        return Err(None);
    }
    let operation = engine
        .RecognizeAsync(&bitmap)
        .map_err(|_| Some(msg_recognition_failed()))?;

    let signal = Arc::new((Mutex::new(false), Condvar::new()));
    let done_signal = Arc::clone(&signal);
    let handler = AsyncOperationCompletedHandler::new(move |_op, _status| {
        let (lock, cvar) = &*done_signal;
        *lock.lock().unwrap_or_else(|e| e.into_inner()) = true;
        cvar.notify_all();
        Ok(())
    });
    let mut cancelled = false;
    let set_completed_ok = operation.SetCompleted(&handler).is_ok();
    let cancel_flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let cancel_flag_submit = Arc::clone(&cancel_flag);
    let done_signal_submit = Arc::clone(&signal);
    // WinRT async operations created in MTA are safe to cancel across threads;
    // signaling the condition variable also wakes the wait immediately.
    struct SendOp<T>(T);
    unsafe impl<T> Send for SendOp<T> {}
    let op_for_cancel = SendOp(operation.clone());
    if !queue.set_active(Box::new(move || {
        cancel_flag_submit.store(true, std::sync::atomic::Ordering::Release);
        let _ = op_for_cancel.0.Cancel();
        let (lock, cvar) = &*done_signal_submit;
        *lock.lock().unwrap_or_else(|e| e.into_inner()) = true;
        cvar.notify_all();
    })) {
        let _ = operation.Cancel();
        return Err(None);
    }

    if set_completed_ok {
        let (lock, cvar) = &*signal;
        let mut done = lock.lock().unwrap_or_else(|e| e.into_inner());
        while !*done {
            if !cancelled
                && (cancel_flag.load(std::sync::atomic::Ordering::Acquire)
                    || !is_current()
                    || queue.has_pending())
            {
                cancelled = true;
                let _ = operation.Cancel();
            }
            let (guard, _) = cvar
                .wait_timeout(done, Duration::from_millis(50))
                .unwrap_or_else(|e| e.into_inner());
            done = guard;
        }
    }
    queue.clear_active();
    cancelled |= cancel_flag.load(std::sync::atomic::Ordering::Acquire);

    let result = if set_completed_ok {
        if cancelled || !is_current() || queue.has_pending() {
            return Err(None);
        }
        operation
            .GetResults()
            .map_err(|_| Some(msg_recognition_failed()))?
    } else {
        if cancelled || !is_current() || queue.has_pending() {
            let _ = operation.Cancel();
            return Err(None);
        }
        operation
            .join()
            .map_err(|_| Some(msg_recognition_failed()))?
    };

    let lines = result.Lines().map_err(|_| Some(msg_recognition_failed()))?;
    let count = lines.Size().map_err(|_| Some(msg_recognition_failed()))?;
    let mut texts = Vec::with_capacity(count as usize);
    for index in 0..count {
        let line = lines.GetAt(index).map_err(|_| Some(msg_recognition_failed()))?;
        texts.push(
            line.Text()
                .map_err(|_| Some(msg_recognition_failed()))?
                .to_string_lossy(),
        );
    }
    Ok(join_lines(texts))
}

/// Joins recognized lines with `\n`, normalizing each line's words to single
/// spaces and dropping blank lines. Returns `None` when nothing remains.
fn join_lines<I: IntoIterator<Item = String>>(lines: I) -> Option<String> {
    let mut text = String::new();
    for line in lines {
        for (index, word) in line.split_whitespace().enumerate() {
            if !text.is_empty() {
                text.push(if index == 0 { '\n' } else { ' ' });
            }
            text.push_str(word);
        }
    }
    (!text.is_empty()).then_some(text)
}

#[cfg(test)]
mod tests {
    use super::join_lines;

    #[test]
    fn joins_words_and_preserves_line_breaks() {
        let text = join_lines(vec![
            "  Hello   world ".to_string(),
            String::new(),
            "Second\tline".to_string(),
        ]);
        assert_eq!(text.as_deref(), Some("Hello world\nSecond line"));
    }

    #[test]
    fn blank_lines_have_no_text() {
        assert_eq!(join_lines(vec!["   ".to_string(), String::new()]), None);
    }

    #[test]
    fn ocr_queue_cancels_active_job_and_keeps_only_latest_pending() {
        use super::*;
        use std::sync::atomic::{AtomicUsize, Ordering};
        let (tx, _rx) = std::sync::mpsc::channel();
        let runtime = Runtime::new(Default::default(), crate::events::UiSender::new(tx));
        let queue = OcrQueue {
            state: Mutex::new(QueueState {
                pending: None,
                active: None,
            }),
            ready: Condvar::new(),
        };
        let cancelled = Arc::new(AtomicUsize::new(0));
        let cancelled_cb = Arc::clone(&cancelled);
        assert!(queue.set_active(Box::new(move || {
            cancelled_cb.fetch_add(1, Ordering::SeqCst);
        })));
        let make = |id: i64| PendingOcr {
            runtime: Arc::clone(&runtime),
            job: OcrJob {
                id,
                generation: 1,
                png: Vec::new(),
                selection: None,
            },
            is_current: Arc::new(|| true),
        };
        queue.submit(make(1));
        assert_eq!(cancelled.load(Ordering::SeqCst), 1);
        assert!(!queue.set_active(Box::new(|| panic!("must not install over pending"))));
        queue.submit(make(2));
        assert_eq!(queue.state.lock().unwrap().pending.as_ref().unwrap().job.id, 2);
    }

    #[test]
    fn builds_software_bitmap_directly_from_rgba_pixels() {
        let mut pixels = vec![200u8, 100, 50, 128, 255, 255, 255, 255, 10, 20, 30, 0];
        super::premultiply_rgba(&mut pixels);
        assert_eq!(&pixels[0..4], &[100, 50, 25, 128]);
        assert_eq!(&pixels[4..8], &[255, 255, 255, 255]);
        assert_eq!(&pixels[8..12], &[0, 0, 0, 0]);

        let img = image::RgbaImage::from_pixel(4, 2, image::Rgba([255, 255, 255, 255]));
        let bitmap = super::software_bitmap_from_rgba(img).expect("SoftwareBitmap from RGBA8");
        assert_eq!(bitmap.PixelWidth().unwrap(), 4);
        assert_eq!(bitmap.PixelHeight().unwrap(), 2);
        assert_eq!(
            bitmap.BitmapPixelFormat().unwrap(),
            windows::Graphics::Imaging::BitmapPixelFormat::Rgba8
        );
        assert_eq!(
            bitmap.BitmapAlphaMode().unwrap(),
            windows::Graphics::Imaging::BitmapAlphaMode::Premultiplied
        );
        // Empirically verify OcrEngine accepts Rgba8 + Premultiplied directly
        // when an OCR language is installed on this machine.
        if let Ok(engine) = windows::Media::Ocr::OcrEngine::TryCreateFromUserProfileLanguages() {
            let result = engine
                .RecognizeAsync(&bitmap)
                .and_then(|op| op.join());
            assert!(result.is_ok(), "OcrEngine rejected Rgba8 Premultiplied: {result:?}");
        }
    }
}
