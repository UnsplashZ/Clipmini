//! Local Vision text recognition for stored image captures.
//!
//! Recognition runs synchronously on the caller's background thread. Both
//! encoded images and native crops use the same maximum edge for Vision.

use std::sync::Mutex;

use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2::AllocAnyThread;
use objc2_core_foundation::{CFRetained, CGRect};
use objc2_core_graphics::CGImage;
use objc2_foundation::{NSArray, NSDictionary, NSString};
use objc2_vision::{
    VNImageOption, VNImageRequestHandler, VNRecognizeTextRequest, VNRequest,
    VNRequestTextRecognitionLevel,
};

use clipmini::constants::OCR_INPUT_MAX_EDGE_PX;

use super::bridge;
use super::image;

struct ActiveRequest(Retained<VNRequest>);

// SAFETY: Only cancel() crosses threads. The worker retains the request
// throughout synchronous execution and is the sole reader of its results.
unsafe impl Send for ActiveRequest {}

/// Cancels an in-flight Vision OCR request immediately when the user closes
/// the OCR window or triggers a newer recognition job.
#[derive(Default)]
pub struct OcrCancel {
    active: Mutex<Option<ActiveRequest>>,
}

impl OcrCancel {
    pub fn cancel(&self) {
        let active = self.active.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(active) = active {
            let _ = bridge::guard(|| unsafe { active.0.cancel() });
        }
    }

    fn attach(
        &self,
        request: Retained<VNRequest>,
        is_current: &dyn Fn() -> bool,
    ) -> Option<CancelGuard<'_>> {
        let mut active = self.active.lock().unwrap_or_else(|e| e.into_inner());
        // Check the job generation under the same lock used by cancel().
        if !is_current() {
            return None;
        }
        *active = Some(ActiveRequest(request));
        Some(CancelGuard { owner: self })
    }
}

struct CancelGuard<'a> {
    owner: &'a OcrCancel,
}

impl Drop for CancelGuard<'_> {
    fn drop(&mut self) {
        *self.owner.active.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }
}

/// Why one stored image could not be sent through Vision.
#[derive(Debug)]
pub enum OcrError {
    /// Empty, unreadable, or over the image pixel budget.
    Image,
    /// Vision itself failed; the string is the system-provided description.
    Recognition(String),
}

/// Recognizes Chinese and English text in one stored image body.
///
/// `None` means the caller's generation went stale; `Some("")` is a readable
/// image with no recognized text. The generator is checked around both the
/// image work and the synchronous Vision call. Recognition text is never
/// logged.
pub fn recognize(
    data: Vec<u8>,
    prefer_chinese: bool,
    cancel: &OcrCancel,
    is_current: impl Fn() -> bool,
) -> Result<Option<String>, OcrError> {
    if !is_current() {
        return Ok(None);
    }
    bridge::pool(|| {
        let image = bridge::guard(|| {
            image::decode_thumbnail_cgimage(data, OCR_INPUT_MAX_EDGE_PX, false).ok()
        })
        .flatten()
        .ok_or(OcrError::Image)?;
        bridge::guard(|| recognize_prepared(image, false, prefer_chinese, cancel, &is_current))
            .unwrap_or_else(|| {
                Err(OcrError::Recognition(
                    "Vision text recognition raised an Objective-C exception".to_string(),
                ))
            })
    })
}

/// Recognizes a native preview image or crop without re-encoding PNG bytes.
pub fn recognize_cgimage(
    image: CFRetained<CGImage>,
    prefer_chinese: bool,
    cancel: &OcrCancel,
    is_current: impl Fn() -> bool,
) -> Result<Option<String>, OcrError> {
    if !is_current() {
        return Ok(None);
    }
    bridge::pool(|| {
        bridge::guard(|| recognize_prepared(image, true, prefer_chinese, cancel, &is_current))
            .unwrap_or_else(|| {
                Err(OcrError::Recognition(
                    "Vision text recognition raised an Objective-C exception".to_string(),
                ))
            })
    })
}

fn recognize_prepared(
    image: CFRetained<CGImage>,
    force_materialize: bool,
    prefer_chinese: bool,
    cancel: &OcrCancel,
    is_current: &dyn Fn() -> bool,
) -> Result<Option<String>, OcrError> {
    if !is_current() {
        return Ok(None);
    }
    let bounded = image::prepare_ocr_image(&image, OCR_INPUT_MAX_EDGE_PX, force_materialize)
        .ok_or(OcrError::Image)?;
    drop(image);
    if !is_current() {
        return Ok(None);
    }
    recognize_image(&bounded, prefer_chinese, cancel, is_current)
}

fn recognize_image(
    image: &CGImage,
    prefer_chinese: bool,
    cancel: &OcrCancel,
    is_current: &dyn Fn() -> bool,
) -> Result<Option<String>, OcrError> {
    let request = VNRecognizeTextRequest::new();
    request.setRecognitionLevel(VNRequestTextRecognitionLevel::Accurate);
    request.setUsesLanguageCorrection(true);
    let ordered = if prefer_chinese {
        ["zh-Hans", "en-US", "zh-Hant"]
    } else {
        ["en-US", "zh-Hans", "zh-Hant"]
    };
    let languages: Vec<Retained<NSString>> = ordered.into_iter().map(NSString::from_str).collect();
    request.setRecognitionLanguages(&NSArray::from_retained_slice(&languages));

    let options = NSDictionary::<VNImageOption, AnyObject>::new();
    let handler = unsafe {
        VNImageRequestHandler::initWithCGImage_options(
            VNImageRequestHandler::alloc(),
            image,
            &options,
        )
    };
    let super_request = request.clone().into_super().into_super();
    let requests = NSArray::<VNRequest>::from_retained_slice(std::slice::from_ref(&super_request));
    let Some(guard) = cancel.attach(super_request, is_current) else {
        return Ok(None);
    };
    let result = handler.performRequests_error(&requests);
    drop(guard);
    if let Err(error) = result {
        if !is_current() {
            return Ok(None);
        }
        return Err(OcrError::Recognition(
            error.localizedDescription().to_string(),
        ));
    }
    if !is_current() {
        return Ok(None);
    }

    let results = request.results().ok_or_else(|| {
        OcrError::Recognition("Vision returned no text recognition results".to_string())
    })?;
    let mut lines: Vec<(CGRect, String)> = Vec::with_capacity(results.count());
    for index in 0..results.count() {
        let observation = results.objectAtIndex(index);
        let Some(candidate) = observation.topCandidates(1).firstObject() else {
            continue;
        };
        let bounds = unsafe { observation.boundingBox() };
        lines.push((bounds, candidate.string().to_string()));
    }
    Ok(Some(reading_order_text(lines)))
}

fn same_visual_line(first: CGRect, other: CGRect) -> bool {
    let first_bottom = first.origin.y;
    let first_top = first_bottom + first.size.height;
    let other_bottom = other.origin.y;
    let other_top = other_bottom + other.size.height;
    let overlap = first_top.min(other_top) - first_bottom.max(other_bottom);
    let smaller_height = first.size.height.min(other.size.height);
    overlap > 0.0 && overlap >= smaller_height * 0.5
}

fn reading_order_text(mut lines: Vec<(CGRect, String)>) -> String {
    lines.sort_by(|left, right| {
        let left_top = left.0.origin.y + left.0.size.height;
        let right_top = right.0.origin.y + right.0.size.height;
        right_top
            .total_cmp(&left_top)
            .then_with(|| left.0.origin.x.total_cmp(&right.0.origin.x))
    });

    let mut text = String::new();
    let mut start = 0;
    while start < lines.len() {
        let mut anchor = lines[start].0;
        let mut end = start + 1;
        while end < lines.len() && same_visual_line(anchor, lines[end].0) {
            // A tall label can span several rows. Use the shortest matching
            // box to constrain subsequent segments to the current row.
            if lines[end].0.size.height < anchor.size.height {
                anchor = lines[end].0;
            }
            end += 1;
        }
        let row = &mut lines[start..end];
        row.sort_by(|left, right| left.0.origin.x.total_cmp(&right.0.origin.x));
        if start > 0 {
            text.push('\n');
        }
        for (index, (_, segment)) in row.iter().enumerate() {
            if index > 0 {
                text.push(' ');
            }
            text.push_str(segment);
        }
        start = end;
    }
    text
}

#[cfg(test)]
mod tests {
    use super::reading_order_text;
    use objc2_core_foundation::{CGPoint, CGRect, CGSize};

    fn line(x: f64, max_y: f64, height: f64, text: &str) -> (CGRect, String) {
        (
            CGRect::new(CGPoint::new(x, max_y - height), CGSize::new(0.1, height)),
            text.to_string(),
        )
    }

    #[test]
    fn groups_staggered_boxes_into_one_visual_line() {
        let lines = vec![
            line(0.1, 0.750, 0.02, "左"),
            line(0.6, 0.752, 0.02, "右"),
            line(0.1, 0.700, 0.02, "下一行"),
        ];
        assert_eq!(reading_order_text(lines), "左 右\n下一行");
    }

    #[test]
    fn tall_label_does_not_merge_stacked_lines_or_reorder_them_by_x() {
        let lines = vec![
            line(0.6, 0.79, 0.025, "top"),
            line(0.5, 0.75, 0.025, "middle"),
            line(0.1, 0.80, 0.14, "label"),
            line(0.4, 0.71, 0.025, "bottom"),
            line(0.7, 0.75, 0.025, "right"),
        ];
        assert_eq!(reading_order_text(lines), "label top\nmiddle right\nbottom");
    }

    #[test]
    fn stale_generation_cannot_register_a_vision_request() {
        super::bridge::pool(|| {
            let cancel = super::OcrCancel::default();
            let request = super::VNRecognizeTextRequest::new()
                .into_super()
                .into_super();
            assert!(cancel.attach(request.clone(), &|| false).is_none());
            assert!(cancel.active.lock().unwrap().is_none());
            let guard = cancel.attach(request, &|| true).unwrap();
            assert!(cancel.active.lock().unwrap().is_some());
            drop(guard);
            assert!(cancel.active.lock().unwrap().is_none());
        });
    }

    #[test]
    fn empty_and_stale_inputs_do_not_reach_vision() {
        let cancel = super::OcrCancel::default();
        assert_eq!(reading_order_text(Vec::new()), "");
        assert_eq!(
            super::recognize(Vec::new(), true, &cancel, || false).unwrap(),
            None
        );
        assert!(matches!(
            super::recognize(Vec::new(), true, &cancel, || true),
            Err(super::OcrError::Image)
        ));
    }
}
