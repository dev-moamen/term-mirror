//! Image preparation pipeline: alpha stripping, resampling, optional bit
//! quantization and dirty-rectangle extraction.

use crate::geometry::{Rect, Size};
use image::{RgbImage, imageops};

/// Resampling filter used when downscaling captured frames.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Filter {
    Nearest,
    Triangle,
    Lanczos3,
}

impl Filter {
    pub fn to_image(self) -> imageops::FilterType {
        match self {
            Filter::Nearest => imageops::FilterType::Nearest,
            Filter::Triangle => imageops::FilterType::Triangle,
            Filter::Lanczos3 => imageops::FilterType::Lanczos3,
        }
    }
}

/// Strip the alpha channel from packed RGBA bytes, producing packed RGB.
pub fn rgba_to_rgb(rgba: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(rgba.len() / 4 * 3);
    for px in rgba.as_chunks::<4>().0 {
        out.extend_from_slice(&px[..3]);
    }
    out
}

/// Resize a packed RGB buffer. If the sizes match, the buffer is copied as-is.
pub fn resize_rgb(src: &[u8], src_size: Size, dst_size: Size, filter: Filter) -> Vec<u8> {
    let dst_size = Size::new(dst_size.w.max(1), dst_size.h.max(1));
    if src_size == dst_size {
        return src.to_vec();
    }
    let img: RgbImage = RgbImage::from_raw(src_size.w, src_size.h, src.to_vec())
        .expect("resize_rgb: source buffer length does not match dimensions");
    let resized = imageops::resize(&img, dst_size.w, dst_size.h, filter.to_image());
    resized.into_raw()
}

/// Channel mask for `bits` masked low bits per channel.
/// `0` bits masked keeps all bits (`0xFF`); valid values are 0..=7.
pub fn quantize_mask(bits: u8) -> u8 {
    match bits {
        0 => 0xFF,
        1..=7 => 0xFFu8 << bits,
        _ => 0x80,
    }
}

/// Zero the lowest `bits` bits of every RGB channel in place.
pub fn quantize_rgb_in_place(buf: &mut [u8], bits: u8) {
    if bits == 0 {
        return;
    }
    let mask = quantize_mask(bits);
    for b in buf.iter_mut() {
        *b &= mask;
    }
}

/// Copy a sub-rectangle out of a packed RGB buffer into a contiguous buffer.
/// The rectangle is clipped to the image bounds defensively.
pub fn extract_rect_rgb(buf: &[u8], size: Size, rect: Rect) -> Vec<u8> {
    let sw = size.w as usize;
    let sh = size.h as usize;
    assert!(
        buf.len() >= sw * sh * 3,
        "extract_rect_rgb: buffer too small for dimensions"
    );
    if rect.w == 0 || rect.h == 0 || sw == 0 || sh == 0 {
        return Vec::new();
    }
    let x0 = (rect.x as usize).min(sw);
    let y0 = (rect.y as usize).min(sh);
    let x1 = (rect.x as usize + rect.w as usize).min(sw);
    let y1 = (rect.y as usize + rect.h as usize).min(sh);
    if x1 <= x0 || y1 <= y0 {
        return Vec::new();
    }
    let rw = x1 - x0;
    let rh = y1 - y0;
    let mut out = Vec::with_capacity(rw * rh * 3);
    for y in y0..y1 {
        let start = (y * sw + x0) * 3;
        out.extend_from_slice(&buf[start..start + rw * 3]);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rgba_to_rgb_strips_alpha() {
        let rgba = [1, 2, 3, 255, 4, 5, 6, 0];
        assert_eq!(rgba_to_rgb(&rgba), vec![1, 2, 3, 4, 5, 6]);
    }

    #[test]
    fn resize_nearest_2x2_to_4x4() {
        // 2x2 image: red, green / blue, white
        let src = [
            255, 0, 0, 0, 255, 0, //
            0, 0, 255, 255, 255, 255,
        ];
        let out = resize_rgb(&src, Size::new(2, 2), Size::new(4, 4), Filter::Nearest);
        assert_eq!(out.len(), 4 * 4 * 3);
        let px = |x: usize, y: usize| -> [u8; 3] {
            let i = (y * 4 + x) * 3;
            [out[i], out[i + 1], out[i + 2]]
        };
        // Top-left quadrant must be red, top-right green, etc.
        assert_eq!(px(0, 0), [255, 0, 0]);
        assert_eq!(px(1, 1), [255, 0, 0]);
        assert_eq!(px(2, 0), [0, 255, 0]);
        assert_eq!(px(3, 1), [0, 255, 0]);
        assert_eq!(px(0, 2), [0, 0, 255]);
        assert_eq!(px(1, 3), [0, 0, 255]);
        assert_eq!(px(2, 2), [255, 255, 255]);
        assert_eq!(px(3, 3), [255, 255, 255]);
    }

    #[test]
    fn resize_same_size_is_identity() {
        let src = vec![7u8; 3 * 3 * 3];
        let out = resize_rgb(&src, Size::new(3, 3), Size::new(3, 3), Filter::Triangle);
        assert_eq!(out, src);
    }

    #[test]
    fn resize_triangle_and_lanczos_produce_correct_dimensions() {
        let src = vec![128u8; 16 * 8 * 3];
        for f in [Filter::Triangle, Filter::Lanczos3] {
            let out = resize_rgb(&src, Size::new(16, 8), Size::new(8, 4), f);
            assert_eq!(out.len(), 8 * 4 * 3);
            assert!(out.iter().all(|&b| b == 128));
        }
    }

    #[test]
    fn quantize_mask_values() {
        assert_eq!(quantize_mask(0), 0xFF);
        assert_eq!(quantize_mask(1), 0xFE);
        assert_eq!(quantize_mask(2), 0xFC);
        assert_eq!(quantize_mask(3), 0xF8);
        assert_eq!(quantize_mask(4), 0xF0);
        assert_eq!(quantize_mask(5), 0xE0);
        assert_eq!(quantize_mask(6), 0xC0);
        assert_eq!(quantize_mask(7), 0x80);
    }

    #[test]
    fn quantize_zeroes_low_bits() {
        let mut buf = vec![0xFF, 0xAB, 0x37, 0x00, 0x80, 0x7F];
        quantize_rgb_in_place(&mut buf, 4);
        assert_eq!(buf, vec![0xF0, 0xA0, 0x30, 0x00, 0x80, 0x70]);
        // 0 bits is a no-op
        let mut buf = vec![0xFF, 0xAB, 0x37];
        quantize_rgb_in_place(&mut buf, 0);
        assert_eq!(buf, vec![0xFF, 0xAB, 0x37]);
    }

    #[test]
    fn extract_rect_copies_rows() {
        // 4x3 image, pixel value encodes (x,y)
        let size = Size::new(4, 3);
        let mut buf = Vec::new();
        for y in 0..3u8 {
            for x in 0..4u8 {
                buf.extend_from_slice(&[x, y, 99]);
            }
        }
        let rect = Rect::new(1, 1, 2, 2);
        let out = extract_rect_rgb(&buf, size, rect);
        assert_eq!(
            out,
            vec![
                1, 1, 99, 2, 1, 99, // row y=1, x=1..3
                1, 2, 99, 2, 2, 99, // row y=2, x=1..3
            ]
        );
    }

    #[test]
    fn extract_full_rect_roundtrips() {
        let size = Size::new(5, 4);
        let buf: Vec<u8> = (0..(5 * 4 * 3)).map(|i| (i % 251) as u8).collect();
        let out = extract_rect_rgb(&buf, size, Rect::full(size));
        assert_eq!(out, buf);
    }
}
