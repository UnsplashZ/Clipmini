//! Local Vision text recognition for stored image captures.
//!
//! Recognition runs synchronously on the caller's background thread. Both
//! encoded images and native crops use the same maximum edge for Vision.

use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2::{sel, AllocAnyThread};
use objc2_core_foundation::CGRect;
use objc2_core_graphics::CGImage;
use objc2_foundation::{NSArray, NSDictionary, NSObjectProtocol, NSString};
use objc2_vision::{
    VNImageOption, VNImageRequestHandler, VNRecognizeTextRequest, VNRequest,
    VNRequestTextRecognitionLevel,
};

use clipmini::constants::OCR_INPUT_MAX_EDGE_PX;

use super::bridge;
use super::image;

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
pub fn recognize(data: Vec<u8>, is_current: impl Fn() -> bool) -> Result<Option<String>, OcrError> {
    if !is_current() {
        return Ok(None);
    }
    let text = bridge::pool(|| {
        bridge::guard(|| {
            image::with_bounded_image(data, OCR_INPUT_MAX_EDGE_PX, false, |image| {
                is_current().then(|| recognize_cgimage(image)).transpose()
            })
        })
        .ok_or(OcrError::Image)?
        .map_err(|_| OcrError::Image)?
    })?;
    Ok(text.filter(|_| is_current()))
}

/// Recognizes a native crop without encoding or re-decoding its pixels.
pub fn recognize_cgimage(image: &CGImage) -> Result<String, OcrError> {
    bridge::pool(|| {
        bridge::guard(|| {
            let bounded =
                image::scaled_to_fit(image, OCR_INPUT_MAX_EDGE_PX).ok_or(OcrError::Image)?;
            recognize_image(&bounded)
        })
        .unwrap_or_else(|| {
            Err(OcrError::Recognition(
                "Vision text recognition raised an Objective-C exception".to_string(),
            ))
        })
    })
}

fn recognize_image(image: &CGImage) -> Result<String, OcrError> {
    let request = VNRecognizeTextRequest::new();
    request.setRecognitionLevel(VNRequestTextRecognitionLevel::Accurate);
    request.setUsesLanguageCorrection(true);
    let languages: Vec<Retained<NSString>> = ["zh-Hans", "zh-Hant", "en-US"]
        .into_iter()
        .map(NSString::from_str)
        .collect();
    request.setRecognitionLanguages(&NSArray::from_retained_slice(&languages));
    if request.respondsToSelector(sel!(setAutomaticallyDetectsLanguage:)) {
        request.setAutomaticallyDetectsLanguage(true);
    }

    let options = NSDictionary::<VNImageOption, AnyObject>::new();
    let handler = unsafe {
        VNImageRequestHandler::initWithCGImage_options(
            VNImageRequestHandler::alloc(),
            image,
            &options,
        )
    };
    let super_request = request.clone().into_super().into_super();
    let requests = NSArray::<VNRequest>::from_retained_slice(&[super_request]);
    if let Err(error) = handler.performRequests_error(&requests) {
        return Err(OcrError::Recognition(
            error.localizedDescription().to_string(),
        ));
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
    Ok(reading_order_text(lines))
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
    fn empty_and_stale_inputs_do_not_reach_vision() {
        assert_eq!(reading_order_text(Vec::new()), "");
        assert_eq!(super::recognize(Vec::new(), || false).unwrap(), None);
        assert!(matches!(
            super::recognize(Vec::new(), || true),
            Err(super::OcrError::Image)
        ));
    }
}
