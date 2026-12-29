//! Image decoding, bounded thumbnails and DIB/PNG conversion.

use std::io::{BufRead, BufReader, Cursor, Read, Seek, SeekFrom};
use std::sync::Mutex;

use clipmini::constants::{MAX_IMAGE_PIXELS, MIB, OCR_INPUT_MAX_EDGE_PX, THUMBNAIL_MAX_EDGE_PX};
use image::codecs::png::{CompressionType, FilterType, PngEncoder};
use image::{DynamicImage, ImageDecoder, ImageEncoder, ImageFormat, ImageReader, Limits, RgbaImage};

use crate::config::Thumbnail;

// An 8K RGBA screenshot fits. Charge at least four bytes per pixel even for
// grayscale inputs, and the actual decoder output for wider samples.
const MAX_DECODE_BYTES: u64 = 128 * MIB;
const PREVIEW_EDGE: u32 = 2048;
static LARGE_DECODE: Mutex<()> = Mutex::new(());

fn limits() -> Limits {
    let mut limits = Limits::default();
    limits.max_alloc = Some(MAX_DECODE_BYTES);
    limits.max_image_width = Some(65_536);
    limits.max_image_height = Some(65_536);
    limits
}

pub fn dimensions(data: &[u8]) -> Option<(u32, u32)> {
    let mut reader = ImageReader::new(Cursor::new(data))
        .with_guessed_format()
        .ok()?;
    reader.limits(limits());
    reader.into_dimensions().ok()
}

fn fits_budget(width: u32, height: u32, decoded: u64) -> bool {
    let pixels = u64::from(width) * u64::from(height);
    pixels > 0
        && pixels <= MAX_IMAGE_PIXELS
        && pixels <= MAX_DECODE_BYTES / 4
        && decoded <= MAX_DECODE_BYTES
}

fn with_decoded<T>(
    data: &[u8],
    format: ImageFormat,
    consume: impl FnOnce(DynamicImage) -> Option<T>,
) -> Option<T> {
    with_decoded_reader(Cursor::new(data), format, consume)
}

fn with_decoded_reader<R: BufRead + Seek, T>(
    stream: R,
    format: ImageFormat,
    consume: impl FnOnce(DynamicImage) -> Option<T>,
) -> Option<T> {
    let mut reader = ImageReader::with_format(stream, format);
    reader.limits(limits());
    let decoder = reader.into_decoder().ok()?;
    let (width, height) = decoder.dimensions();
    let decoded = decoder.total_bytes();
    if !fits_budget(width, height, decoded) {
        return None;
    }
    // `reader.limits(limits())` already installed the 128 MiB cap on the
    // decoder; reserving `decoded` here would double-charge decoders such as
    // TiffDecoder against that same budget.
    // Hover, thumbnails, Quick Look and OCR can race on one large capture.
    let _guard = (u64::from(width) * u64::from(height) * 4 >= 16 * MIB || decoded >= 16 * MIB)
        .then(|| {
            LARGE_DECODE
                .lock()
                .unwrap_or_else(|error| error.into_inner())
        });
    consume(DynamicImage::from_decoder(decoder).ok()?)
}

struct BmpPrefixReader<'a> {
    header: [u8; 14],
    data: &'a [u8],
    pos: u64,
}

impl Read for BmpPrefixReader<'_> {
    fn read(&mut self, mut buf: &mut [u8]) -> std::io::Result<usize> {
        let mut total = 0;
        if self.pos < 14 && !buf.is_empty() {
            let start = self.pos as usize;
            let count = (14 - start).min(buf.len());
            buf[..count].copy_from_slice(&self.header[start..start + count]);
            buf = &mut buf[count..];
            self.pos += count as u64;
            total += count;
        }
        if self.pos >= 14 && !buf.is_empty() {
            let start = (self.pos - 14) as usize;
            if start < self.data.len() {
                let count = (self.data.len() - start).min(buf.len());
                buf[..count].copy_from_slice(&self.data[start..start + count]);
                self.pos += count as u64;
                total += count;
            }
        }
        Ok(total)
    }
}

impl Seek for BmpPrefixReader<'_> {
    fn seek(&mut self, style: SeekFrom) -> std::io::Result<u64> {
        let len = 14u64
            .checked_add(self.data.len() as u64)
            .ok_or(std::io::ErrorKind::InvalidInput)?;
        let next = match style {
            SeekFrom::Start(offset) => Some(offset),
            SeekFrom::End(offset) => len.checked_add_signed(offset),
            SeekFrom::Current(offset) => self.pos.checked_add_signed(offset),
        }
        .ok_or(std::io::ErrorKind::InvalidInput)?;
        self.pos = next;
        Ok(next)
    }
}

fn fitted_size(width: u32, height: u32, edge: u32) -> (u32, u32) {
    let longest = u64::from(width.max(height));
    let scale =
        |value: u32| ((u64::from(value) * u64::from(edge) + longest / 2) / longest).max(1) as u32;
    if longest <= u64::from(edge) {
        (width, height)
    } else {
        (scale(width), scale(height))
    }
}

fn resized(image: DynamicImage, edge: u32) -> DynamicImage {
    let (width, height) = fitted_size(image.width(), image.height(), edge);
    if (width, height) == (image.width(), image.height()) {
        image
    } else {
        image.thumbnail_exact(width, height)
    }
}

pub fn thumbnail_png(data: &[u8], max_edge: u32) -> Option<Thumbnail> {
    let format = image::guess_format(data).ok()?;
    with_decoded(data, format, |image| {
        let (width, height) = (image.width(), image.height());
        let edge = max_edge.clamp(1, PREVIEW_EDGE);
        if format == ImageFormat::Png && fitted_size(width, height, edge) == (width, height) {
            return Some(Thumbnail {
                png: data.to_vec(),
                width,
                height,
            });
        }
        let thumb = resized(image, edge);
        let png = encode_png_fast(&thumb)?;
        Some(Thumbnail { png, width, height })
    })
}

pub fn preview_png(data: &[u8]) -> Option<Vec<u8>> {
    thumbnail_png(data, PREVIEW_EDGE).map(|thumbnail| thumbnail.png)
}

/// Decodes, optionally crops, and resizes an image for OCR in a single pass.
pub fn image_for_ocr(
    data: &[u8],
    selection: Option<[u32; 4]>,
    max_edge: u32,
) -> Option<RgbaImage> {
    with_decoded(data, image::guess_format(data).ok()?, |mut image| {
        if let Some([x, y, width, height]) = selection {
            let width = width.min(image.width().saturating_sub(x));
            let height = height.min(image.height().saturating_sub(y));
            if width == 0 || height == 0 {
                return None;
            }
            if (width, height) != (image.width(), image.height()) {
                image = image.crop_imm(x, y, width, height);
            }
        }
        Some(resized(image, max_edge.clamp(1, OCR_INPUT_MAX_EDGE_PX)).into_rgba8())
    })
}

#[cfg(test)]
pub fn thumbnail_for_ocr(data: &[u8], max_edge: u32) -> Option<RgbaImage> {
    image_for_ocr(data, None, max_edge)
}

pub fn encode_png(image: &DynamicImage) -> Option<Vec<u8>> {
    let mut output = Cursor::new(Vec::new());
    image.write_to(&mut output, ImageFormat::Png).ok()?;
    Some(output.into_inner())
}

pub fn encode_png_fast(image: &DynamicImage) -> Option<Vec<u8>> {
    let mut output = Vec::new();
    let encoder = PngEncoder::new_with_quality(&mut output, CompressionType::Fast, FilterType::Sub);
    encoder
        .write_image(
            image.as_bytes(),
            image.width(),
            image.height(),
            image.color().into(),
        )
        .ok()?;
    Some(output)
}

/// Cover the entire preview selection, including partially covered source pixels.
pub fn preview_rect(data: &[u8], [x, y, width, height]: [u32; 4]) -> Option<[u32; 4]> {
    let (original_width, original_height) = dimensions(data)?;
    let (preview_width, preview_height) =
        fitted_size(original_width, original_height, PREVIEW_EDGE);
    let map_axis = |start: u32, len: u32, preview: u32, original: u32| {
        if start >= preview || len == 0 {
            return None;
        }
        let end = start.saturating_add(len).min(preview);
        let start = u64::from(start) * u64::from(original) / u64::from(preview);
        let end = (u64::from(end) * u64::from(original)).div_ceil(u64::from(preview));
        Some((start as u32, (end - start) as u32))
    };
    let (x, width) = map_axis(x, width, preview_width, original_width)?;
    let (y, height) = map_axis(y, height, preview_height, original_height)?;
    Some([x, y, width, height])
}

pub fn crop_preview_png(data: &[u8], x: u32, y: u32, width: u32, height: u32) -> Option<Vec<u8>> {
    let [x, y, width, height] = preview_rect(data, [x, y, width, height])?;
    crop_png(data, x, y, width, height)
}

pub fn crop_png(data: &[u8], x: u32, y: u32, width: u32, height: u32) -> Option<Vec<u8>> {
    with_decoded(data, ImageFormat::Png, |image| {
        let width = width.min(image.width().saturating_sub(x));
        let height = height.min(image.height().saturating_sub(y));
        if width == 0 || height == 0 {
            return None;
        }
        if (width, height) == (image.width(), image.height()) {
            return Some(data.to_vec());
        }
        let cropped = image.crop_imm(x, y, width, height);
        drop(image);
        encode_png(&cropped)
    })
}

pub fn tiff_to_png(data: &[u8]) -> Option<Vec<u8>> {
    with_decoded(data, ImageFormat::Tiff, |image| encode_png(&image))
}

pub fn dib_palette_bytes(bit_count: u16, colors: u32) -> Option<usize> {
    // High-color DIBs can still have an explicit optimization palette.
    let entries = if bit_count <= 8 && colors == 0 {
        1u32 << bit_count
    } else {
        colors
    };
    (entries as usize).checked_mul(4)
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
    if !fits_budget(width, height, 0) {
        return None;
    }
    let bit_count = u16::from_le_bytes(data[14..16].try_into().ok()?);
    let compression = u32::from_le_bytes(data[16..20].try_into().ok()?);
    if compression != 0 && compression != 3 {
        return None;
    }
    let colors = u32::from_le_bytes(data[32..36].try_into().ok()?);
    let palette_bytes = dib_palette_bytes(bit_count, colors)?;
    // A 40-byte BITMAPINFOHEADER with BI_BITFIELDS stores its three DWORD
    // colour masks between the header and the palette/pixels. The decoder
    // seeks to bfOffBits for pixels, so the file header has to include them.
    let mask_bytes = usize::from(header_size == 40 && compression == 3) * 12;
    let pixel_offset = 14usize
        .checked_add(header_size)?
        .checked_add(mask_bytes)?
        .checked_add(palette_bytes)?;
    let file_size = 14usize.checked_add(data.len())?;
    if pixel_offset > file_size {
        return None;
    }
    let bf_size = u32::try_from(file_size).ok()?;
    let bf_off_bits = u32::try_from(pixel_offset).ok()?;
    let mut header = [0u8; 14];
    header[0..2].copy_from_slice(b"BM");
    header[2..6].copy_from_slice(&bf_size.to_le_bytes());
    header[10..14].copy_from_slice(&bf_off_bits.to_le_bytes());
    let reader = BufReader::new(BmpPrefixReader {
        header,
        data,
        pos: 0,
    });
    with_decoded_reader(reader, ImageFormat::Bmp, |image| encode_png(&image))
}

pub fn png_to_dib(data: &[u8]) -> Option<Vec<u8>> {
    with_decoded(data, ImageFormat::Png, |image| {
        let image = image.into_rgba8();
        let width = image.width();
        let height = image.height();
        let row_bytes = (width as usize).checked_mul(4)?;
        let pixel_bytes = row_bytes.checked_mul(height as usize)?;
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
        output.resize(40 + pixel_bytes, 0);
        let src = image.as_raw();
        for (dst_row, src_row) in output[40..]
            .chunks_exact_mut(row_bytes)
            .zip(src.chunks_exact(row_bytes).rev())
        {
            for (d, s) in dst_row.chunks_exact_mut(4).zip(src_row.chunks_exact(4)) {
                d[0] = s[2];
                d[1] = s[1];
                d[2] = s[0];
                d[3] = s[3];
            }
        }
        Some(output)
    })
}

pub fn default_thumbnail_edge() -> u32 {
    THUMBNAIL_MAX_EDGE_PX
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn high_color_dib_pixels_follow_the_explicit_palette() {
        assert_eq!(dib_palette_bytes(8, 0), Some(1024));
        assert_eq!(dib_palette_bytes(32, 0), Some(0));
        let mut dib = vec![0u8; 40];
        dib[..4].copy_from_slice(&40u32.to_le_bytes());
        dib[4..8].copy_from_slice(&1i32.to_le_bytes());
        dib[8..12].copy_from_slice(&1i32.to_le_bytes());
        dib[12..14].copy_from_slice(&1u16.to_le_bytes());
        dib[14..16].copy_from_slice(&32u16.to_le_bytes());
        dib[32..36].copy_from_slice(&1u32.to_le_bytes());
        dib.extend_from_slice(&[255, 0, 0, 0, 0, 0, 255, 255]);
        let png = dib_to_png(&dib).unwrap();
        let rgb = image::load_from_memory(&png).unwrap().to_rgb8();
        assert_eq!(rgb.get_pixel(0, 0).0, [255, 0, 0]);
    }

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

    #[test]
    fn rejects_empty_over_pixel_and_high_bit_depth_buffers_before_decode() {
        assert!(!fits_budget(0, 1, 0));
        assert!(!fits_budget(u32::MAX, u32::MAX, 0));
        assert!(!fits_budget(10001, 10000, 0));
        assert!(!fits_budget(8192, 4097, 0));
        assert!(!fits_budget(7680, 4320, 7680 * 4320 * 8));
        assert!(fits_budget(7680, 4320, 7680 * 4320 * 4));
        assert!(fits_budget(8192, 4096, MAX_DECODE_BYTES));
        assert!(!fits_budget(8192, 4096, MAX_DECODE_BYTES + 1));
        assert!(preview_png(b"invalid PNG").is_none());
        let mut dib = [0u8; 40];
        dib[0..4].copy_from_slice(&40u32.to_le_bytes());
        dib[4..8].copy_from_slice(&8192i32.to_le_bytes());
        dib[8..12].copy_from_slice(&4097i32.to_le_bytes());
        assert!(dib_to_png(&dib).is_none());
    }

    #[test]
    fn preview_and_ocr_are_bounded_and_crops_use_original_pixels() {
        let mut original = RgbaImage::new(4096, 256);
        original.put_pixel(4095, 255, image::Rgba([7, 15, 255, 255]));
        let png = encode_png(&DynamicImage::ImageRgba8(original)).unwrap();
        let preview = preview_png(&png).unwrap();
        assert_eq!(dimensions(&preview), Some((2048, 128)));
        let thumb = thumbnail_png(&png, 160).unwrap();
        assert_eq!(dimensions(&thumb.png), Some((160, 10)));
        assert_eq!((thumb.width, thumb.height), (4096, 256));
        assert_eq!(
            thumbnail_for_ocr(&png, 512).unwrap().dimensions(),
            (512, 32)
        );
        assert_eq!(
            preview_rect(&png, [2047, 127, u32::MAX, 1]),
            Some([4094, 254, 2, 2])
        );
        assert!(preview_rect(&png, [2048, 0, 1, 1]).is_none());
        assert!(preview_rect(&png, [0, 0, 0, 1]).is_none());
        let cropped = crop_preview_png(&png, 2047, 127, 1, 1).unwrap();
        let pixels = image::load_from_memory(&cropped).unwrap().into_rgba8();
        assert_eq!(pixels.dimensions(), (2, 2));
        assert_eq!(pixels.get_pixel(1, 1).0, [7, 15, 255, 255]);
        let cropped_ocr = image_for_ocr(&png, Some([4094, 254, 2, 2]), 512).unwrap();
        assert_eq!(cropped_ocr.dimensions(), (2, 2));
        assert_eq!(cropped_ocr.get_pixel(1, 1).0, [7, 15, 255, 255]);
        assert!(image_for_ocr(&png, Some([4096, 0, 1, 1]), 512).is_none());
        let dib = png_to_dib(&png).unwrap();
        let last_in_bottom_row = 40 + 4095 * 4;
        assert_eq!(
            &dib[last_in_bottom_row..last_in_bottom_row + 4],
            &[255, 15, 7, 255]
        );
        assert_eq!(dimensions(&dib_to_png(&dib).unwrap()), Some((4096, 256)));
    }

    #[test]
    fn unchanged_png_thumbnail_and_full_crop_reuse_original_bytes() {
        let img = RgbaImage::from_pixel(16, 12, image::Rgba([12, 34, 56, 255]));
        let png = encode_png(&DynamicImage::ImageRgba8(img)).unwrap();
        let thumb = thumbnail_png(&png, 160).unwrap();
        assert_eq!((thumb.width, thumb.height), (16, 12));
        assert_eq!(thumb.png, png);
        assert_eq!(crop_png(&png, 0, 0, 16, 12).as_deref(), Some(png.as_slice()));
    }

    #[test]
    fn large_tiff_does_not_double_charge_decode_budget() {
        use image::codecs::tiff::TiffEncoder;
        let width = 4096u32;
        let height = 4352u32; // 4096 * 4352 * 4 = 71,303,168 bytes (> 64 MiB, < 128 MiB)
        let raw = vec![0u8; (width * height * 4) as usize];
        let mut tiff = Vec::new();
        TiffEncoder::new(Cursor::new(&mut tiff))
            .write_image(&raw, width, height, image::ExtendedColorType::Rgba8)
            .unwrap();
        let dims = with_decoded(&tiff, ImageFormat::Tiff, |img| Some((img.width(), img.height())));
        assert_eq!(dims, Some((width, height)));
    }
}
