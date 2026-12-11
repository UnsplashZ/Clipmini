//! Bounded ImageIO decoding shared by thumbnails and text recognition.
//!
//! The caller loads one stored representation, then this module validates the
//! source pixel count and asks ImageIO for a thumbnail with a bounded maximum
//! edge. Thumbnails are encoded as PNG; OCR borrows the bounded image only for
//! the duration of its closure. Full decoded pixels are never kept by
//! Clipmini.

use objc2_core_foundation::{
    CFBoolean, CFData, CFDictionary, CFMutableData, CFNumber, CFNumberType, CFRange, CFString,
    CFType,
};
use objc2_core_graphics::CGImage;
use objc2_foundation::NSData;
use objc2_image_io::{
    kCGImagePropertyPixelHeight, kCGImagePropertyPixelWidth,
    kCGImageSourceCreateThumbnailFromImageAlways, kCGImageSourceCreateThumbnailFromImageIfAbsent,
    kCGImageSourceCreateThumbnailWithTransform, kCGImageSourceThumbnailMaxPixelSize,
    CGImageDestination, CGImageSource,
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
) -> Option<objc2_core_foundation::CFRetained<CFDictionary<CFString, CFType>>> {
    let fallback = CFBoolean::new(true);
    let transform = CFBoolean::new(true);
    let mut edge = i64::from(max_edge);
    let edge_ptr: *const std::ffi::c_void = (&mut edge as *mut i64).cast();
    let max = unsafe { CFNumber::new(None, CFNumberType::SInt64Type, edge_ptr) }?;
    let keys: [&CFString; 3] = unsafe {
        let source_key = if reuse_embedded {
            kCGImageSourceCreateThumbnailFromImageIfAbsent
        } else {
            kCGImageSourceCreateThumbnailFromImageAlways
        };
        [
            source_key,
            kCGImageSourceCreateThumbnailWithTransform,
            kCGImageSourceThumbnailMaxPixelSize,
        ]
    };
    let values: [&CFType; 3] = [fallback, transform, &max];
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

/// Runs `decode` with one ImageIO thumbnail whose longest edge is at most
/// `max_edge` pixels.
///
/// `reuse_embedded` keeps the thumbnail panel's fast path, where an embedded
/// preview is acceptable. OCR passes `false` so the bounded image is always
/// rendered from the original pixels instead of a small embedded preview.
/// The compressed body is moved into `NSData` without a second copy and stays
/// alive, together with its ImageIO source, for the duration of `decode`. The
/// pixel-count budget is checked from metadata before decoding, so no
/// full-resolution image is ever produced. The decoded image is not retained
/// after the closure returns.
pub(crate) fn with_bounded_image<T>(
    data: Vec<u8>,
    max_edge: u32,
    reuse_embedded: bool,
    decode: impl FnOnce(&CGImage) -> T,
) -> Result<T, BoundedImageError> {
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

    let options =
        thumbnail_options(max_edge, reuse_embedded).ok_or(BoundedImageError::Unreadable)?;
    let image = unsafe { source.thumbnail_at_index(0, Some(options.as_opaque())) }
        .ok_or(BoundedImageError::Unreadable)?;
    let image_ref: &CGImage = &image;
    let image_width = CGImage::width(Some(image_ref));
    let image_height = CGImage::height(Some(image_ref));
    if image_width == 0 || image_height == 0 || image_width.max(image_height) > max_edge as usize {
        return Err(BoundedImageError::Unreadable);
    }
    Ok(decode(image_ref))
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
