//! Native Windows OCR through `Windows.Media.Ocr` (offline, device local).

use std::sync::Arc;
use std::thread;

use windows::Graphics::Imaging::BitmapDecoder;
use windows::Media::Ocr::OcrEngine;
use windows::Storage::Streams::{DataWriter, IRandomAccessStream, InMemoryRandomAccessStream};
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize};
use windows::core::Interface;

use crate::config::OcrOutcome;
use crate::events::UiEvent;
use crate::platform::image as imaging;
use crate::runtime::Runtime;

/// Longest edge handed to the recognizer; larger images keep their aspect ratio.
const OCR_MAX_EDGE: u32 = 2048;

const IMAGE_UNREADABLE: &str = "This image could not be read for text.";
const LANGUAGE_MISSING: &str = "No OCR language is installed on this PC.";
const RECOGNITION_FAILED: &str = "Text recognition failed.";

/// One queued recognition request. The caller keeps ownership of staleness and
/// passes [`spawn`] a closure that reports whether the result is still wanted.
pub struct OcrJob {
    pub id: i64,
    pub generation: u64,
    pub png: Vec<u8>,
    pub selection: Option<[u32; 4]>,
}

/// Recognizes text in `png`, cropping to `selection` first when given.
///
/// Must run on a thread with COM initialized (see [`spawn`]). Returns
/// `Ok(None)` when the image contains no text and a user-safe message on
/// failure; recognized text is never logged.
pub fn recognize(
    _runtime: &Arc<Runtime>,
    _id: i64,
    _generation: u64,
    png: Vec<u8>,
    selection: Option<[u32; 4]>,
) -> Result<Option<String>, String> {
    recognize_png(&png, selection)
}

/// Runs a recognition job on a dedicated MTA thread and reports the outcome
/// through `UiEvent::OcrReady` while `is_current` still holds.
pub fn spawn(runtime: Arc<Runtime>, job: OcrJob, is_current: Arc<dyn Fn() -> bool + Send + Sync>) {
    if !is_current() {
        return;
    }
    let id = job.id;
    let generation = job.generation;
    let thread_runtime = Arc::clone(&runtime);
    let thread_current = Arc::clone(&is_current);
    let spawned = thread::Builder::new()
        .name(format!("ocr-{id}"))
        .spawn(move || {
            if !thread_current() {
                return;
            }
            let outcome = run_job(job.png, job.selection);
            if thread_current() {
                let _ = thread_runtime.ui.send(UiEvent::OcrReady {
                    id,
                    generation,
                    outcome,
                });
            }
        });
    if spawned.is_err() && is_current() {
        let _ = runtime.ui.send(UiEvent::OcrReady {
            id,
            generation,
            outcome: OcrOutcome::Failed(RECOGNITION_FAILED.into()),
        });
    }
}

fn run_job(png: Vec<u8>, selection: Option<[u32; 4]>) -> OcrOutcome {
    if unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.is_err() {
        return OcrOutcome::Failed(RECOGNITION_FAILED.into());
    }
    // Every WinRT value lives inside `recognize_png`, so it is released before
    // the apartment is uninitialized.
    let outcome = match recognize_png(&png, selection) {
        Ok(Some(text)) => OcrOutcome::Text(text),
        Ok(None) => OcrOutcome::NoText,
        Err(message) => OcrOutcome::Failed(message),
    };
    unsafe { CoUninitialize() };
    outcome
}

fn recognize_png(png: &[u8], selection: Option<[u32; 4]>) -> Result<Option<String>, String> {
    let cropped;
    let source = if let Some([x, y, width, height]) = selection {
        cropped = imaging::crop_png(png, x, y, width, height)
            .ok_or_else(|| IMAGE_UNREADABLE.to_string())?;
        cropped.as_slice()
    } else {
        png
    };
    let rgba = imaging::thumbnail_for_ocr(source, OCR_MAX_EDGE)
        .ok_or_else(|| IMAGE_UNREADABLE.to_string())?;
    let resized = imaging::encode_png(&image::DynamicImage::ImageRgba8(rgba))
        .ok_or_else(|| IMAGE_UNREADABLE.to_string())?;

    let stream = InMemoryRandomAccessStream::new().map_err(|_| IMAGE_UNREADABLE.to_string())?;
    let output = stream
        .GetOutputStreamAt(0)
        .map_err(|_| IMAGE_UNREADABLE.to_string())?;
    let writer = DataWriter::CreateDataWriter(&output).map_err(|_| IMAGE_UNREADABLE.to_string())?;
    writer
        .WriteBytes(&resized)
        .map_err(|_| IMAGE_UNREADABLE.to_string())?;
    writer
        .StoreAsync()
        .and_then(|operation| operation.join())
        .map_err(|_| IMAGE_UNREADABLE.to_string())?;
    drop(writer);
    stream.Seek(0).map_err(|_| IMAGE_UNREADABLE.to_string())?;

    let stream: IRandomAccessStream = stream.cast().map_err(|_| IMAGE_UNREADABLE.to_string())?;
    let decoder = BitmapDecoder::CreateAsync(&stream)
        .and_then(|operation| operation.join())
        .map_err(|_| IMAGE_UNREADABLE.to_string())?;
    let bitmap = decoder
        .GetSoftwareBitmapAsync()
        .and_then(|operation| operation.join())
        .map_err(|_| IMAGE_UNREADABLE.to_string())?;

    let engine =
        OcrEngine::TryCreateFromUserProfileLanguages().map_err(|_| LANGUAGE_MISSING.to_string())?;
    let result = engine
        .RecognizeAsync(&bitmap)
        .and_then(|operation| operation.join())
        .map_err(|_| RECOGNITION_FAILED.to_string())?;

    let lines = result.Lines().map_err(|_| RECOGNITION_FAILED.to_string())?;
    let count = lines.Size().map_err(|_| RECOGNITION_FAILED.to_string())?;
    let mut texts = Vec::with_capacity(count as usize);
    for index in 0..count {
        let line = lines
            .GetAt(index)
            .map_err(|_| RECOGNITION_FAILED.to_string())?;
        texts.push(
            line.Text()
                .map_err(|_| RECOGNITION_FAILED.to_string())?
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
}
