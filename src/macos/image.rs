//! Bounded ImageIO decoding for list thumbnails, previews and OCR.

use objc2_core_foundation::{
    CFBoolean, CFData, CFDictionary, CFMutableData, CFNumber, CFNumberType, CFRange, CFRetained,
    CFString, CFType,
};
use objc2_core_foundation::{CGPoint, CGRect, CGSize, Type};
use objc2_core_graphics::{
    kCGColorSpaceSRGB, CGBitmapContextCreate, CGBitmapContextCreateImage, CGColorSpace, CGContext,
    CGImage, CGImageAlphaInfo, CGImageByteOrderInfo, CGInterpolationQuality,
};
use objc2_foundation::NSData;
use objc2_image_io::{
    kCGImagePropertyOrientation, kCGImagePropertyPixelHeight, kCGImagePropertyPixelWidth,
    kCGImageSourceCreateThumbnailFromImageAlways, kCGImageSourceCreateThumbnailFromImageIfAbsent,
    kCGImageSourceCreateThumbnailWithTransform, kCGImageSourceShouldCacheImmediately,
    kCGImageSourceThumbnailMaxPixelSize, CGImageDestination, CGImageSource,
};

use crate::config::SizedImage;
use crate::macos::bridge;
use clipmini::constants::{MAX_IMAGE_PIXELS, THUMBNAIL_MAX_EDGE_PX};

fn number(dict: &CFDictionary<CFString, CFType>, key: &CFString) -> Option<i64> {
    let value = dict.get(key)?;
    let number = value.downcast_ref::<CFNumber>()?;
    number.as_i64()
}

fn dimensions(source: &CGImageSource) -> Option<(usize, usize)> {
    let properties = unsafe { source.properties_at_index(0, None) }?;
    let dict: &CFDictionary = properties.as_opaque();
    let typed = unsafe { dict.cast_unchecked::<CFString, CFType>() };
    let width = number(typed, unsafe { kCGImagePropertyPixelWidth })?;
    let height = number(typed, unsafe { kCGImagePropertyPixelHeight })?;
    if width <= 0 || height <= 0 {
        return None;
    }
    // ImageIO applies the orientation transform when producing the thumbnail.
    if matches!(
        number(typed, unsafe { kCGImagePropertyOrientation }),
        Some(5..=8)
    ) {
        Some((height as usize, width as usize))
    } else {
        Some((width as usize, height as usize))
    }
}

/// Reads orientation-adjusted dimensions without decoding the bitmap.
pub(crate) fn pixel_size(data: &[u8]) -> Option<(usize, usize)> {
    if data.is_empty() {
        return None;
    }
    let len = isize::try_from(data.len()).ok()?;
    bridge::pool(|| {
        // SAFETY: `kCFAllocatorNull` prevents CFData from freeing `data`;
        // `source` is dropped before `cf_data`, and both borrow `data` for this call.
        let cf_data = unsafe {
            CFData::with_bytes_no_copy(
                None,
                data.as_ptr(),
                len,
                objc2_core_foundation::kCFAllocatorNull,
            )
        }?;
        let source = unsafe { CGImageSource::with_data(&cf_data, None) }?;
        let result = dimensions(&source);
        drop(source);
        drop(cf_data);
        result
    })
}

fn thumbnail_options(
    max_edge: u32,
    reuse_embedded: bool,
) -> Option<CFRetained<CFDictionary<CFString, CFType>>> {
    let enabled = CFBoolean::new(true);
    let mut edge = i64::from(max_edge);
    let edge_ptr: *const std::ffi::c_void = (&mut edge as *mut i64).cast();
    let max = unsafe { CFNumber::new(None, CFNumberType::SInt64Type, edge_ptr) }?;
    let keys: [&CFString; 4] = unsafe {
        let source_key = if reuse_embedded {
            kCGImageSourceCreateThumbnailFromImageIfAbsent
        } else {
            kCGImageSourceCreateThumbnailFromImageAlways
        };
        [
            source_key,
            kCGImageSourceCreateThumbnailWithTransform,
            kCGImageSourceThumbnailMaxPixelSize,
            kCGImageSourceShouldCacheImmediately,
        ]
    };
    let values: [&CFType; 4] = [enabled, enabled, &max, enabled];
    Some(CFDictionary::<CFString, CFType>::from_slices(
        &keys, &values,
    ))
}

/// Why one stored body could not become a bounded decoded image.
#[derive(Debug)]
pub(crate) enum BoundedImageError {
    Empty,
    Unreadable,
    TooLarge,
}

enum DecodeTarget {
    Thumbnail { max_edge: u32, reuse_embedded: bool },
    Hover { width_px: u32, height_px: u32 },
    Expanded,
}

fn hover_edge(width: usize, height: usize, width_px: u32, height_px: u32) -> usize {
    // A portrait preview scrolls vertically. Keep text readable at the available
    // width, bounding both bitmap memory (~32 MiB at 4 B/px) and extreme strips.
    const PIXELS: f64 = 8_000_000.0;
    const MAX_EDGE: usize = 16_384;
    let width_px = width_px.max(1);
    let height_px = height_px.max(1);
    let (long, short) = (width.max(height), width.min(height));
    let requested = if height > width {
        (height * width_px as usize).div_ceil(width)
    } else {
        (width_px as usize).min((width * height_px as usize).div_ceil(height))
    };
    let budget = (PIXELS * long as f64 / short as f64).sqrt() as usize;
    requested.min(budget).min(MAX_EDGE).min(long)
}

fn bounded_thumbnail(
    max_edge: usize,
    reuse_embedded: bool,
    mut decode: impl FnMut(bool) -> Option<CFRetained<CGImage>>,
) -> Result<CFRetained<CGImage>, BoundedImageError> {
    let mut embedded = reuse_embedded;
    loop {
        let image = decode(embedded).ok_or(BoundedImageError::Unreadable)?;
        let width = CGImage::width(Some(&image));
        let height = CGImage::height(Some(&image));
        if width == 0 || height == 0 {
            return Err(BoundedImageError::Unreadable);
        }
        if width.max(height) <= max_edge {
            return Ok(image);
        }
        // An embedded preview may ignore the requested size. Retry from
        // the original pixels once, retaining the same ImageIO source.
        if !embedded {
            return Err(BoundedImageError::Unreadable);
        }
        embedded = false;
    }
}

fn decode_bounded_image(
    data: Vec<u8>,
    target: DecodeTarget,
) -> Result<SizedImage<CFRetained<CGImage>>, BoundedImageError> {
    if data.is_empty() {
        return Err(BoundedImageError::Empty);
    }
    bridge::pool(|| {
        let ns_data = NSData::from_vec(data);
        let data_ref: &NSData = &ns_data;
        // NSData and CFData are toll-free bridged; `ns_data` stays alive for the
        // whole ImageIO source lifetime below.
        let cf_ptr: *const CFData = (data_ref as *const NSData).cast();
        let cf_data: &CFData = unsafe { &*cf_ptr };
        let source = unsafe { CGImageSource::with_data(cf_data, None) }
            .ok_or(BoundedImageError::Unreadable)?;
        let (width, height) = dimensions(&source).ok_or(BoundedImageError::Unreadable)?;
        if (width as u64)
            .checked_mul(height as u64)
            .ok_or(BoundedImageError::TooLarge)?
            > MAX_IMAGE_PIXELS
        {
            return Err(BoundedImageError::TooLarge);
        }

        let source_edge = width.max(height);
        let (max_edge, reuse_embedded) = match target {
            DecodeTarget::Thumbnail {
                max_edge,
                reuse_embedded,
            } => (source_edge.min(max_edge as usize), reuse_embedded),
            DecodeTarget::Hover {
                width_px,
                height_px,
            } => (hover_edge(width, height, width_px, height_px), false),
            DecodeTarget::Expanded => (source_edge, false),
        };
        let image = bounded_thumbnail(max_edge, reuse_embedded, |embedded| {
            let options = thumbnail_options(max_edge as u32, embedded)?;
            unsafe { source.thumbnail_at_index(0, Some(options.as_opaque())) }
        })?;
        if matches!(target, DecodeTarget::Expanded)
            && (CGImage::width(Some(&image)), CGImage::height(Some(&image))) != (width, height)
        {
            return Err(BoundedImageError::Unreadable);
        }
        Ok(SizedImage {
            image,
            pixels: (width, height),
        })
    })
}

/// Materializes a cropped or oversized bitmap into a contiguous 8-bit sRGB
/// `CGImage` bounded to `max_edge`, avoiding Vision issues with sub-images or
/// non-standard pixel layouts.
pub(super) fn prepare_ocr_image(
    image: &CGImage,
    max_edge: u32,
    force_materialize: bool,
) -> Option<CFRetained<CGImage>> {
    let width = CGImage::width(Some(image));
    let height = CGImage::height(Some(image));
    let edge = width.max(height);
    if width == 0 || height == 0 {
        return None;
    }
    if !force_materialize && edge <= max_edge as usize {
        return Some(image.retain());
    }
    let (target_w, target_h) = if edge <= max_edge as usize {
        (width, height)
    } else {
        let scale = f64::from(max_edge) / edge as f64;
        (
            ((width as f64 * scale).round() as usize).max(1),
            ((height as f64 * scale).round() as usize).max(1),
        )
    };
    let color = CGColorSpace::with_name(Some(unsafe { kCGColorSpaceSRGB }))
        .or_else(CGColorSpace::new_device_rgb)?;
    let context = unsafe {
        CGBitmapContextCreate(
            std::ptr::null_mut(),
            target_w,
            target_h,
            8,
            target_w * 4,
            Some(&color),
            CGImageAlphaInfo::PremultipliedLast.0 | CGImageByteOrderInfo::Order32Big.0,
        )
    }?;
    let rect = CGRect::new(
        CGPoint::default(),
        CGSize::new(target_w as f64, target_h as f64),
    );
    CGContext::set_interpolation_quality(Some(&context), CGInterpolationQuality::High);
    CGContext::draw_image(Some(&context), rect, Some(image));
    CGBitmapContextCreateImage(Some(&context))
}

/// Returns an eagerly decoded bitmap after checking the source's pixel budget.
/// List rows can use the embedded thumbnail. OCR uses the original pixels.
pub(crate) fn decode_thumbnail_cgimage(
    data: Vec<u8>,
    max_edge: u32,
    reuse_embedded: bool,
) -> Result<CFRetained<CGImage>, BoundedImageError> {
    decode_bounded_image(
        data,
        DecodeTarget::Thumbnail {
            max_edge,
            reuse_embedded,
        },
    )
    .map(|decoded| decoded.image)
}

/// Decodes a display-sized preview from the original pixels on the worker.
/// AppKit can wrap the retained bitmap directly when the hovered row still matches.
pub(crate) fn hover_preview(
    data: Vec<u8>,
    width_px: u32,
    height_px: u32,
) -> Option<CFRetained<CGImage>> {
    decode_bounded_image(
        data,
        DecodeTarget::Hover {
            width_px,
            height_px,
        },
    )
    .ok()
    .map(|decoded| decoded.image)
}

/// Explicit previews need the original pixels at 1:1. Decode once on the worker.
pub(crate) fn expanded_preview(data: Vec<u8>) -> Option<CFRetained<CGImage>> {
    decode_bounded_image(data, DecodeTarget::Expanded)
        .ok()
        .map(|decoded| decoded.image)
}

/// Encodes the supplied bitmap at its current pixel dimensions.
pub fn encode_png(image: &CGImage) -> Option<Vec<u8>> {
    bridge::pool(|| {
        let output = CFMutableData::new(None, 0)?;
        let png = CFString::from_str("public.png");
        let destination = unsafe { CGImageDestination::with_data(&output, &png, 1, None) }?;
        unsafe { destination.add_image(image, None) };
        if !unsafe { destination.finalize() } {
            return None;
        }
        let len = usize::try_from(output.length()).ok()?;
        if len == 0 {
            return None;
        }
        let mut png_bytes = vec![0u8; len];
        unsafe {
            output.bytes(CFRange::new(0, len as isize), png_bytes.as_mut_ptr());
        }
        Some(png_bytes)
    })
}

/// Returns the decoded list bitmap and orientation-adjusted source dimensions.
pub fn thumbnail_cgimage(data: Vec<u8>) -> Option<SizedImage<CFRetained<CGImage>>> {
    decode_bounded_image(
        data,
        DecodeTarget::Thumbnail {
            max_edge: THUMBNAIL_MAX_EDGE_PX,
            reuse_embedded: true,
        },
    )
    .ok()
}

/// Produces one bounded PNG thumbnail, keeping the original pixel dimensions.
#[cfg(test)]
pub fn thumbnail_png(data: Vec<u8>) -> Option<SizedImage<Vec<u8>>> {
    let decoded = thumbnail_cgimage(data)?;
    Some(SizedImage {
        image: encode_png(&decoded.image)?,
        pixels: decoded.pixels,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use objc2_core_graphics::CGBitmapContextGetData;

    fn bitmap(width: usize, height: usize) -> CFRetained<CGContext> {
        let color = CGColorSpace::new_device_rgb().unwrap();
        unsafe {
            CGBitmapContextCreate(
                std::ptr::null_mut(),
                width,
                height,
                8,
                width * 4,
                Some(&color),
                CGImageAlphaInfo::PremultipliedLast.0 | CGImageByteOrderInfo::Order32Big.0,
            )
        }
        .unwrap()
    }

    fn rect(x: f64, y: f64, width: f64, height: f64) -> CGRect {
        CGRect::new(CGPoint::new(x, y), CGSize::new(width, height))
    }

    fn two_bands() -> CFRetained<CGImage> {
        let context = bitmap(80, 40);
        CGContext::set_rgb_fill_color(Some(&context), 0.0, 0.0, 1.0, 1.0);
        CGContext::fill_rect(Some(&context), rect(0.0, 0.0, 80.0, 20.0));
        CGContext::set_rgb_fill_color(Some(&context), 1.0, 0.0, 0.0, 1.0);
        CGContext::fill_rect(Some(&context), rect(0.0, 20.0, 80.0, 20.0));
        CGBitmapContextCreateImage(Some(&context)).unwrap()
    }

    fn pixel(image: &CGImage, x: f64, y: f64) -> [u8; 4] {
        let sample = CGImage::with_image_in_rect(Some(image), rect(x, y, 1.0, 1.0)).unwrap();
        let context = bitmap(1, 1);
        CGContext::draw_image(Some(&context), rect(0.0, 0.0, 1.0, 1.0), Some(&sample));
        unsafe {
            CGBitmapContextGetData(Some(&context))
                .cast::<[u8; 4]>()
                .read()
        }
    }

    #[test]
    fn crops_top_left_pixels_and_round_trips_png_without_changing_source() {
        let source = two_bands();
        let crop = CGImage::with_image_in_rect(Some(&source), rect(5.0, 2.0, 12.0, 8.0)).unwrap();
        let png = encode_png(&crop).unwrap();
        assert_eq!(pixel_size(&png), Some((12, 8)));
        let decoded = expanded_preview(png).unwrap();
        assert_eq!(pixel(&decoded, 6.0, 4.0), [255, 0, 0, 255]);
        assert_eq!(pixel(&source, 6.0, 4.0), [255, 0, 0, 255]);
        assert_eq!(pixel(&source, 6.0, 32.0), [0, 0, 255, 255]);
        assert_eq!(pixel_size(&encode_png(&source).unwrap()), Some((80, 40)));
    }

    #[test]
    fn thumbnail_keeps_original_dimensions_after_resizing() {
        let edge = THUMBNAIL_MAX_EDGE_PX as usize;
        let source = CGBitmapContextCreateImage(Some(&bitmap(edge * 2, edge))).unwrap();
        let thumbnail = thumbnail_png(encode_png(&source).unwrap()).unwrap();
        assert_eq!(thumbnail.pixels, (edge * 2, edge));
        assert_eq!(pixel_size(&thumbnail.image), Some((edge, edge / 2)));
        let direct = thumbnail_cgimage(encode_png(&source).unwrap()).unwrap();
        assert_eq!(direct.pixels, thumbnail.pixels);
        assert_eq!(CGImage::width(Some(&direct.image)), edge);
        assert_eq!(CGImage::height(Some(&direct.image)), edge / 2);
    }

    #[test]
    fn oversized_embedded_thumbnail_retries_once_from_original_pixels() {
        let mut attempts = Vec::new();
        let image = bounded_thumbnail(40, true, |embedded| {
            attempts.push(embedded);
            if embedded {
                Some(two_bands())
            } else {
                CGBitmapContextCreateImage(Some(&bitmap(40, 20)))
            }
        })
        .unwrap();
        assert_eq!(attempts, [true, false]);
        assert_eq!(CGImage::width(Some(&image)), 40);
        attempts.clear();
        let result = bounded_thumbnail(40, true, |embedded| {
            attempts.push(embedded);
            Some(two_bands())
        });
        assert!(matches!(result, Err(BoundedImageError::Unreadable)));
        assert_eq!(attempts, [true, false]);
    }

    #[test]
    fn zero_hover_bounds_still_request_pixels() {
        assert_eq!(hover_edge(80, 40, 0, 0), 1);
        assert_eq!(hover_edge(80, 40, 80, 0), 2);
        assert_eq!(hover_edge(40, 80, 0, 0), 2);
    }

    #[test]
    fn bounded_crops_reuse_the_bitmap_and_larger_crops_keep_orientation() {
        let source = two_bands();
        let same = prepare_ocr_image(&source, 80, false).unwrap();
        assert!(std::ptr::eq(&*source, &*same));
        let materialized = prepare_ocr_image(&source, 80, true).unwrap();
        assert_eq!(CGImage::width(Some(&materialized)), 80);
        assert_eq!(CGImage::height(Some(&materialized)), 40);
        let scaled = prepare_ocr_image(&source, 40, false).unwrap();
        assert_eq!(CGImage::width(Some(&scaled)), 40);
        assert_eq!(CGImage::height(Some(&scaled)), 20);
        assert_eq!(pixel(&scaled, 5.0, 2.0), [255, 0, 0, 255]);
        assert_eq!(pixel(&scaled, 5.0, 17.0), [0, 0, 255, 255]);
    }

    #[test]
    fn reads_rotated_dimensions_and_crops_the_displayed_orientation() {
        let output = CFMutableData::new(None, 0).unwrap();
        let jpeg = CFString::from_str("public.jpeg");
        let destination =
            unsafe { CGImageDestination::with_data(&output, &jpeg, 1, None) }.unwrap();
        let orientation = CFNumber::new_i32(6);
        let properties = CFDictionary::<CFString, CFType>::from_slices(
            &[unsafe { kCGImagePropertyOrientation }],
            &[&orientation],
        );
        unsafe { destination.add_image(&two_bands(), Some(properties.as_opaque())) };
        assert!(unsafe { destination.finalize() });
        let data = output.to_vec();
        assert_eq!(pixel_size(&data), Some((40, 80)));
        let upright = expanded_preview(data).unwrap();
        assert_eq!(CGImage::width(Some(&upright)), 40);
        assert_eq!(CGImage::height(Some(&upright)), 80);
        let blue = pixel(&upright, 5.0, 20.0);
        let red = pixel(&upright, 35.0, 20.0);
        assert!(blue[2] > 240 && blue[0] < 15);
        assert!(red[0] > 240 && red[2] < 15);
    }

    #[test]
    fn rejects_data_without_image_metadata() {
        assert_eq!(pixel_size(b""), None);
        assert_eq!(pixel_size(b"plain text"), None);
    }
}
