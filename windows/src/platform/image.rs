//! Image decoding, bounded thumbnails and DIB/PNG conversion.

use std::io::Cursor;

use clipmini::constants::{MAX_IMAGE_PIXELS, THUMBNAIL_MAX_EDGE_PX};
use image::{DynamicImage, ImageFormat, RgbaImage};

use crate::config::Thumbnail;

pub fn dimensions(data: &[u8]) -> Option<(u32, u32)> {
    let reader = image::ImageReader::new(Cursor::new(data))
        .with_guessed_format()
        .ok()?;
    reader.into_dimensions().ok()
}

pub fn thumbnail_png(data: &[u8], max_edge: u32) -> Option<Thumbnail> {
    let (width, height) = dimensions(data)?;
    if u64::from(width) * u64::from(height) > MAX_IMAGE_PIXELS {
        return None;
    }
    let image = image::load_from_memory(data).ok()?;
    let (width, height) = (image.width(), image.height());
    let edge = max_edge.max(1);
    let thumb = if width.max(height) > edge {
        image.thumbnail(edge, edge)
    } else {
        image
    };
    let png = encode_png(&thumb)?;
    Some(Thumbnail { png, width, height })
}

pub fn thumbnail_for_ocr(data: &[u8], max_edge: u32) -> Option<RgbaImage> {
    let (width, height) = dimensions(data)?;
    if u64::from(width) * u64::from(height) > MAX_IMAGE_PIXELS {
        return None;
    }
    let image = image::load_from_memory(data).ok()?;
    let (width, height) = (image.width(), image.height());
    let edge = max_edge.max(1);
    let resized = if width.max(height) > edge {
        image.resize(edge, edge, image::imageops::FilterType::Lanczos3)
    } else {
        image
    };
    Some(resized.to_rgba8())
}

pub fn encode_png(image: &DynamicImage) -> Option<Vec<u8>> {
    let mut output = Cursor::new(Vec::new());
    image.write_to(&mut output, ImageFormat::Png).ok()?;
    Some(output.into_inner())
}

pub fn within_pixel_limit(data: &[u8]) -> bool {
    dimensions(data)
        .is_some_and(|(width, height)| u64::from(width) * u64::from(height) <= MAX_IMAGE_PIXELS)
}

pub fn crop_png(data: &[u8], x: u32, y: u32, width: u32, height: u32) -> Option<Vec<u8>> {
    if !within_pixel_limit(data) {
        return None;
    }
    let image = image::load_from_memory(data).ok()?.to_rgba8();
    let width = width.min(image.width().saturating_sub(x));
    let height = height.min(image.height().saturating_sub(y));
    if width == 0 || height == 0 {
        return None;
    }
    let cropped = image::imageops::crop_imm(&image, x, y, width, height).to_image();
    encode_png(&DynamicImage::ImageRgba8(cropped))
}

pub fn tiff_to_png(data: &[u8]) -> Option<Vec<u8>> {
    let reader = image::ImageReader::with_format(Cursor::new(data), ImageFormat::Tiff);
    let (width, height) = reader.into_dimensions().ok()?;
    if width == 0 || height == 0 || u64::from(width) * u64::from(height) > MAX_IMAGE_PIXELS {
        return None;
    }
    let image = image::load_from_memory_with_format(data, ImageFormat::Tiff).ok()?;
    encode_png(&image)
}

pub fn dib_to_png(data: &[u8]) -> Option<Vec<u8>> {
    if data.len() < 40 {
        return None;
    }
    let header_size = u32::from_le_bytes(data[0..4].try_into().ok()?) as usize;
    if header_size < 40 || data.len() < header_size {
        return None;
    }
    let width = i32::from_le_bytes(data[4..8].try_into().ok()?).unsigned_abs();
    let height = i32::from_le_bytes(data[8..12].try_into().ok()?).unsigned_abs();
    if width == 0 || height == 0 || u64::from(width) * u64::from(height) > MAX_IMAGE_PIXELS {
        return None;
    }
    let bit_count = u16::from_le_bytes(data[14..16].try_into().ok()?) as u32;
    let compression = u32::from_le_bytes(data[16..20].try_into().ok()?);
    let colors = u32::from_le_bytes(data[32..36].try_into().ok()?);
    let palette_entries = if bit_count <= 8 {
        if colors == 0 {
            1u32 << bit_count
        } else {
            colors
        }
    } else {
        0
    };
    let palette_bytes = palette_entries.saturating_mul(4) as usize;
    // A 40-byte BITMAPINFOHEADER with BI_BITFIELDS stores its three DWORD
    // colour masks between the header and the palette/pixels. The decoder
    // seeks to bfOffBits for pixels, so the file header has to include them.
    let mask_bytes = usize::from(header_size == 40 && compression == 3) * 12;
    let pixel_offset = 14usize
        .checked_add(header_size)?
        .checked_add(mask_bytes)?
        .checked_add(palette_bytes)?;
    if pixel_offset > 14 + data.len() {
        return None;
    }
    let mut bmp = Vec::with_capacity(14 + data.len());
    bmp.extend_from_slice(b"BM");
    bmp.extend_from_slice(&((14 + data.len()) as u32).to_le_bytes());
    bmp.extend_from_slice(&0u32.to_le_bytes());
    bmp.extend_from_slice(&(pixel_offset as u32).to_le_bytes());
    bmp.extend_from_slice(data);
    // Reject unusual headers through the decoder rather than trusting offsets.
    if compression != 0 && compression != 3 {
        return None;
    }
    let image = image::load_from_memory_with_format(&bmp, ImageFormat::Bmp).ok()?;
    encode_png(&image)
}

pub fn png_to_dib(data: &[u8]) -> Option<Vec<u8>> {
    let (width, height) = dimensions(data)?;
    if width == 0 || height == 0 || u64::from(width) * u64::from(height) > MAX_IMAGE_PIXELS {
        return None;
    }
    let image = image::load_from_memory(data).ok()?.to_rgba8();
    let width = image.width();
    let height = image.height();
    let pixel_bytes = (width as usize)
        .checked_mul(height as usize)?
        .checked_mul(4)?;
    let mut output = Vec::with_capacity(40 + pixel_bytes);
    output.extend_from_slice(&40u32.to_le_bytes());
    output.extend_from_slice(&(width as i32).to_le_bytes());
    output.extend_from_slice(&(height as i32).to_le_bytes());
    output.extend_from_slice(&1u16.to_le_bytes());
    output.extend_from_slice(&32u16.to_le_bytes());
    output.extend_from_slice(&0u32.to_le_bytes());
    output.extend_from_slice(&(pixel_bytes as u32).to_le_bytes());
    output.extend_from_slice(&0i32.to_le_bytes());
    output.extend_from_slice(&0i32.to_le_bytes());
    output.extend_from_slice(&0u32.to_le_bytes());
    output.extend_from_slice(&0u32.to_le_bytes());
    for y in (0..height).rev() {
        for x in 0..width {
            let pixel = image.get_pixel(x, y).0;
            output.extend_from_slice(&[pixel[2], pixel[1], pixel[0], pixel[3]]);
        }
    }
    Some(output)
}

pub fn default_thumbnail_edge() -> u32 {
    THUMBNAIL_MAX_EDGE_PX
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bi_bitfields_dib_includes_its_masks_in_the_pixel_offset() {
        let mut dib = Vec::new();
        dib.extend_from_slice(&40u32.to_le_bytes());
        dib.extend_from_slice(&1i32.to_le_bytes());
        dib.extend_from_slice(&1i32.to_le_bytes());
        dib.extend_from_slice(&1u16.to_le_bytes());
        dib.extend_from_slice(&32u16.to_le_bytes());
        dib.extend_from_slice(&3u32.to_le_bytes());
        dib.extend_from_slice(&4u32.to_le_bytes());
        dib.extend_from_slice(&0i32.to_le_bytes());
        dib.extend_from_slice(&0i32.to_le_bytes());
        dib.extend_from_slice(&0u32.to_le_bytes());
        dib.extend_from_slice(&0u32.to_le_bytes());
        dib.extend_from_slice(&0x00ff0000u32.to_le_bytes());
        dib.extend_from_slice(&0x0000ff00u32.to_le_bytes());
        dib.extend_from_slice(&0x000000ffu32.to_le_bytes());
        dib.extend_from_slice(&0x00ff0000u32.to_le_bytes()); // blue in BGRA memory; red by mask
        let png = dib_to_png(&dib).expect("BI_BITFIELDS DIB");
        let image = image::load_from_memory(&png).unwrap().to_rgba8();
        assert_eq!(image.dimensions(), (1, 1));
        assert_eq!(image.get_pixel(0, 0).0[0], 255);
    }
}
