//! Payload encoders for the two Kitty graphics formats we use:
//!
//! * `zlib-rgb`: 24-bit RGB (`f=24`) compressed as an RFC 1950 zlib stream
//!   (`o=z`). Alpha is stripped before compression.
//! * `png`: an RGB8 PNG (`f=100`). The terminal reads the dimensions from the
//!   PNG header and decompresses the PNG itself.

use std::io::Write;

use anyhow::{Context, Result, bail};
use flate2::{Compression, write::ZlibEncoder};
use image::{
    ExtendedColorType, ImageEncoder,
    codecs::png::{CompressionType, FilterType as PngFilterType, PngEncoder},
};

use crate::geometry::Size;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Codec {
    ZlibRgb,
    Png,
}

impl Codec {
    pub fn name(self) -> &'static str {
        match self {
            Codec::ZlibRgb => "zlib-rgb",
            Codec::Png => "png",
        }
    }

    /// The other codec (used by the runtime `c` hotkey and `--codec auto`).
    pub const fn other(self) -> Codec {
        match self {
            Codec::ZlibRgb => Codec::Png,
            Codec::Png => Codec::ZlibRgb,
        }
    }
}

/// Compress packed RGB bytes with zlib (RFC 1950). `level` is clamped to 0..=9.
pub fn encode_zlib_rgb(rgb: &[u8], level: u32) -> Result<Vec<u8>> {
    let level = level.min(9);
    let mut encoder = ZlibEncoder::new(
        Vec::with_capacity(rgb.len() / 4 + 16),
        Compression::new(level),
    );
    encoder.write_all(rgb).context("zlib compression failed")?;
    encoder.finish().context("zlib finish failed")
}

/// Encode packed RGB bytes as a PNG (color type RGB8, no alpha).
/// `level` is clamped to 0..=9 and maps directly to the PNG deflate level.
pub fn encode_png_rgb(rgb: &[u8], size: Size, level: u32) -> Result<Vec<u8>> {
    let expected = size.w as usize * size.h as usize * 3;
    if rgb.len() != expected {
        bail!(
            "png encode: buffer length {} does not match {}x{} RGB ({} bytes)",
            rgb.len(),
            size.w,
            size.h,
            expected
        );
    }
    let level = level.min(9);
    let compression = if level == 0 {
        CompressionType::Uncompressed
    } else {
        CompressionType::Level(level as u8)
    };
    let mut out = Vec::with_capacity(rgb.len() / 2 + 64);
    let encoder = PngEncoder::new_with_quality(&mut out, compression, PngFilterType::Adaptive);
    encoder
        .write_image(rgb, size.w, size.h, ExtendedColorType::Rgb8)
        .context("png encode failed")?;
    Ok(out)
}

/// Encode a packed RGB buffer with the selected codec.
pub fn encode(codec: Codec, rgb: &[u8], size: Size, level: u32) -> Result<Vec<u8>> {
    match codec {
        Codec::ZlibRgb => encode_zlib_rgb(rgb, level),
        Codec::Png => encode_png_rgb(rgb, size, level),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::read::ZlibDecoder;
    use std::io::Read;

    fn sample_rgb(w: u32, h: u32) -> Vec<u8> {
        let mut v = Vec::with_capacity((w * h * 3) as usize);
        for y in 0..h {
            for x in 0..w {
                v.push(((x * 7) % 256) as u8);
                v.push(((y * 11) % 256) as u8);
                v.push((((x + y) * 3) % 256) as u8);
            }
        }
        v
    }

    #[test]
    fn zlib_rgb_roundtrip_with_standard_inflate() {
        let size = Size::new(64, 48);
        let rgb = sample_rgb(size.w, size.h);
        let enc = encode_zlib_rgb(&rgb, 6).unwrap();
        // RFC 1950 zlib header: CMF low nibble must be 8 (deflate).
        assert_eq!(enc[0] & 0x0F, 8);
        assert_eq!(((enc[0] as u16) << 8 | enc[1] as u16) % 31, 0);
        let mut dec = ZlibDecoder::new(&enc[..]);
        let mut out = Vec::new();
        dec.read_to_end(&mut out).unwrap();
        assert_eq!(out, rgb);
    }

    #[test]
    fn zlib_rgb_all_levels_roundtrip() {
        let size = Size::new(32, 24);
        let rgb = sample_rgb(size.w, size.h);
        for level in [0, 1, 3, 6, 9] {
            let enc = encode_zlib_rgb(&rgb, level).unwrap();
            let mut out = Vec::new();
            ZlibDecoder::new(&enc[..]).read_to_end(&mut out).unwrap();
            assert_eq!(out, rgb, "level {level}");
        }
    }

    #[test]
    fn zlib_rgb_compresses_constant_image() {
        let rgb = vec![42u8; 128 * 128 * 3];
        let enc = encode_zlib_rgb(&rgb, 1).unwrap();
        assert!(enc.len() < rgb.len() / 10, "encoded {} bytes", enc.len());
    }

    #[test]
    fn png_roundtrip_decodes_to_same_rgb_pixels() {
        let size = Size::new(40, 30);
        let rgb = sample_rgb(size.w, size.h);
        let png = encode_png_rgb(&rgb, size, 1).unwrap();
        assert_eq!(&png[..8], b"\x89PNG\r\n\x1a\n");
        let decoded = image::load_from_memory(&png).unwrap().to_rgb8();
        assert_eq!(decoded.dimensions(), (size.w, size.h));
        assert_eq!(decoded.into_raw(), rgb);
    }

    #[test]
    fn png_roundtrip_all_levels() {
        let size = Size::new(24, 16);
        let rgb = sample_rgb(size.w, size.h);
        for level in [0, 1, 6, 9] {
            let png = encode_png_rgb(&rgb, size, level).unwrap();
            let decoded = image::load_from_memory(&png).unwrap().to_rgb8();
            assert_eq!(decoded.into_raw(), rgb, "level {level}");
        }
    }

    #[test]
    fn png_rejects_bad_buffer_length() {
        let err = encode_png_rgb(&[0u8; 10], Size::new(4, 4), 1);
        assert!(err.is_err());
    }

    #[test]
    fn quantized_input_roundtrips_through_both_codecs() {
        use crate::imageops::quantize_rgb_in_place;
        let size = Size::new(32, 32);
        let mut rgb = sample_rgb(size.w, size.h);
        quantize_rgb_in_place(&mut rgb, 4);
        assert!(rgb.iter().all(|b| b & 0x0F == 0));

        let z = encode(Codec::ZlibRgb, &rgb, size, 1).unwrap();
        let mut out = Vec::new();
        ZlibDecoder::new(&z[..]).read_to_end(&mut out).unwrap();
        assert_eq!(out, rgb);

        let p = encode(Codec::Png, &rgb, size, 1).unwrap();
        let decoded = image::load_from_memory(&p).unwrap().to_rgb8();
        assert_eq!(decoded.into_raw(), rgb);
    }

    #[test]
    fn codec_names_and_toggle() {
        assert_eq!(Codec::ZlibRgb.name(), "zlib-rgb");
        assert_eq!(Codec::Png.name(), "png");
        assert_eq!(Codec::ZlibRgb.other(), Codec::Png);
        assert_eq!(Codec::Png.other(), Codec::ZlibRgb);
    }
}
