//! Bounded ImageIO decoding for list thumbnails, hover previews and OCR.

use objc2_core_foundation::{
    CFBoolean, CFData, CFDictionary, CFMutableData, CFNumber, CFNumberType, CFRange, CFRetained,
    CFString, CFType,
};
use objc2_core_graphics::CGImage;
use objc2_foundation::NSData;
use objc2_image_io::{
    kCGImagePropertyPixelHeight, kCGImagePropertyPixelWidth,
    kCGImageSourceCreateThumbnailFromImageAlways, kCGImageSourceCreateThumbnailFromImageIfAbsent,
    kCGImageSourceCreateThumbnailWithTransform, kCGImageSourceShouldCacheImmediately,
    kCGImageSourceThumbnailMaxPixelSize, CGImageDestination, CGImageSource,
};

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
    Some((width as usize, height as usize))
}

fn thumbnail_options(
    max_edge: u32,
    reuse_embedded: bool,
    cache_immediately: bool,
) -> Option<CFRetained<CFDictionary<CFString, CFType>>> {
    let enabled = CFBoolean::new(true);
    let cache = CFBoolean::new(cache_immediately);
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
    let values: [&CFType; 4] = [enabled, enabled, &max, cache];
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

fn decode_bounded_image(
    data: Vec<u8>,
    max_edge: u32,
    reuse_embedded: bool,
    cache_immediately: bool,
) -> Result<CFRetained<CGImage>, BoundedImageError> {
    if data.is_empty() {
        return Err(BoundedImageError::Empty);
    }
    let ns_data = NSData::from_vec(data);
    let data_ref: &NSData = &ns_data;
    // NSData and CFData are toll-free bridged; `ns_data` stays alive for the
    // whole ImageIO source lifetime below.
    let cf_ptr: *const CFData = (data_ref as *const NSData).cast();
    let cf_data: &CFData = unsafe { &*cf_ptr };
    let source =
        unsafe { CGImageSource::with_data(cf_data, None) }.ok_or(BoundedImageError::Unreadable)?;
    let (width, height) = dimensions(&source).ok_or(BoundedImageError::Unreadable)?;
    if (width as u64)
        .checked_mul(height as u64)
        .ok_or(BoundedImageError::TooLarge)?
        > MAX_IMAGE_PIXELS
    {
        return Err(BoundedImageError::TooLarge);
    }

    let max_edge = (max_edge as usize).min(width.max(height)) as u32;
    let options = thumbnail_options(max_edge, reuse_embedded, cache_immediately)
        .ok_or(BoundedImageError::Unreadable)?;
    let image = unsafe { source.thumbnail_at_index(0, Some(options.as_opaque())) }
        .ok_or(BoundedImageError::Unreadable)?;
    let image_ref: &CGImage = &image;
    let image_width = CGImage::width(Some(image_ref));
    let image_height = CGImage::height(Some(image_ref));
    if image_width == 0 || image_height == 0 || image_width.max(image_height) > max_edge as usize {
        return Err(BoundedImageError::Unreadable);
    }
    Ok(image)
}

/// Runs `decode` with a thumbnail after checking the source's pixel budget.
/// List rows can use the embedded thumbnail. OCR uses the original pixels.
pub(crate) fn with_bounded_image<T>(
    data: Vec<u8>,
    max_edge: u32,
    reuse_embedded: bool,
    decode: impl FnOnce(&CGImage) -> T,
) -> Result<T, BoundedImageError> {
    let image = decode_bounded_image(data, max_edge, reuse_embedded, false)?;
    Ok(decode(&image))
}

/// Decodes a display-sized preview from the original pixels on the worker.
/// AppKit can wrap the retained bitmap directly when the hovered row still matches.
pub(crate) fn hover_preview(data: Vec<u8>, max_edge_px: u32) -> Option<CFRetained<CGImage>> {
    decode_bounded_image(data, max_edge_px, false, true).ok()
}

fn png_from_image(image: &CGImage) -> Option<Vec<u8>> {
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
}

/// Produces one bounded PNG thumbnail from a stored PNG/TIFF body.
///
/// Images over the pixel budget or without an ImageIO-readable source return
/// `None`; the original body remains untouched for replay.
pub fn thumbnail_png(data: Vec<u8>) -> Option<Vec<u8>> {
    with_bounded_image(data, THUMBNAIL_MAX_EDGE_PX, true, png_from_image)
        .ok()
        .flatten()
}
