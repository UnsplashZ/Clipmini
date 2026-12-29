//! Native Windows OCR through `Windows.Media.Ocr` (offline, device local).

use std::sync::Arc;
use std::thread;

use windows::Graphics::Imaging::{BitmapAlphaMode, BitmapPixelFormat, SoftwareBitmap};
use windows::Media::Ocr::OcrEngine;
use windows::Storage::Streams::DataWriter;
use windows::Win32::Foundation::E_INVALIDARG;
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize};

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
            outcome: OcrOutcome::Failed(msg_recognition_failed()),
        });
    }
}

fn run_job(png: Vec<u8>, selection: Option<[u32; 4]>) -> OcrOutcome {
    if unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.is_err() {
        return OcrOutcome::Failed(msg_recognition_failed());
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

fn recognize_png(png: &[u8], selection: Option<[u32; 4]>) -> Result<Option<String>, String> {
    let rgba =
        imaging::image_for_ocr(png, selection, OCR_MAX_EDGE).ok_or_else(msg_image_unreadable)?;
    let bitmap = software_bitmap_from_rgba(rgba).map_err(|_| msg_image_unreadable())?;

    let engine =
        OcrEngine::TryCreateFromUserProfileLanguages().map_err(|_| msg_language_missing())?;
    let result = engine
        .RecognizeAsync(&bitmap)
        .and_then(|operation| operation.join())
        .map_err(|_| msg_recognition_failed())?;

    let lines = result.Lines().map_err(|_| msg_recognition_failed())?;
    let count = lines.Size().map_err(|_| msg_recognition_failed())?;
    let mut texts = Vec::with_capacity(count as usize);
    for index in 0..count {
        let line = lines.GetAt(index).map_err(|_| msg_recognition_failed())?;
        texts.push(
            line.Text()
                .map_err(|_| msg_recognition_failed())?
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
