//! Deterministic animated synthetic screen used for `--synthetic`,
//! `--dry-run-frames`, tests and headless demos.
//!
//! The canvas is a 1600x900 RGBA image containing:
//! * a static vertical gradient with static colour bars along the top,
//! * a small bouncing square,
//! * a frame counter rendered as 7-segment digits,
//! * a progress bar that sweeps across the bottom.
//!
//! Only the moving elements change between frames, so both the dirty-rect
//! delta path and static-frame skipping can be exercised. An optional capture
//! region crops the canvas after drawing (mirroring how a monitor region
//! works on the live path).

use anyhow::{Result, bail};
use image::{Rgba, RgbaImage};

use crate::capture::CaptureSource;
use crate::geometry::Rect;

/// Default synthetic canvas size.
pub const SYNTH_WIDTH: u32 = 1600;
pub const SYNTH_HEIGHT: u32 = 900;

/// 7-segment bit masks: bit 0 = a (top), 1 = b (upper right), 2 = c (lower
/// right), 3 = d (bottom), 4 = e (lower left), 5 = f (upper left), 6 = g
/// (middle).
const DIGIT_SEGMENTS: [u8; 10] = [
    0b011_1111, // 0
    0b000_0110, // 1
    0b101_1011, // 2
    0b100_1111, // 3
    0b110_0110, // 4
    0b110_1101, // 5
    0b111_1101, // 6
    0b000_0111, // 7
    0b111_1111, // 8
    0b110_1111, // 9
];

pub struct SyntheticSource {
    width: u32,
    height: u32,
    region: Option<Rect>,
    frame_index: u64,
    /// Static background layer (gradient + colour bars) in RGBA.
    background: Vec<u8>,
    /// Reused output canvas for the dynamic layer.
    canvas: RgbaImage,
}

impl SyntheticSource {
    /// Create a synthetic source with the default 1600x900 resolution.
    pub fn new(region: Option<Rect>) -> Self {
        Self::with_resolution(SYNTH_WIDTH, SYNTH_HEIGHT, region)
    }

    pub fn with_resolution(width: u32, height: u32, region: Option<Rect>) -> Self {
        let width = width.max(16);
        let height = height.max(16);
        let canvas = RgbaImage::new(width, height);
        let mut src = Self {
            width,
            height,
            region,
            frame_index: 0,
            background: Vec::new(),
            canvas,
        };
        src.background = src.render_background();
        src
    }

    /// Number of frames captured so far (the index the next frame will use).
    pub fn frame_index(&self) -> u64 {
        self.frame_index
    }

    fn render_background(&self) -> Vec<u8> {
        let w = self.width;
        let h = self.height;
        let mut bg = vec![0u8; (w * h * 4) as usize];
        let bars: [[u8; 3]; 8] = [
            [255, 255, 255],
            [255, 255, 0],
            [0, 255, 255],
            [0, 255, 0],
            [255, 0, 255],
            [255, 0, 0],
            [0, 0, 255],
            [16, 16, 16],
        ];
        let bar_h = (h / 12).max(4);
        let bar_w = (w / 8).max(1);
        for y in 0..h {
            let gy = (y * 180 / h.max(1)) as u8;
            for x in 0..w {
                let i = ((y * w + x) * 4) as usize;
                let px = if y < bar_h {
                    let idx = ((x / bar_w) as usize).min(bars.len() - 1);
                    bars[idx]
                } else {
                    let gx = (x * 60 / w.max(1)) as u8;
                    [gy / 2 + 40, gx / 2 + 60, 140 - gy / 2 + gx / 4]
                };
                bg[i] = px[0];
                bg[i + 1] = px[1];
                bg[i + 2] = px[2];
                bg[i + 3] = 255;
            }
        }
        bg
    }

    #[allow(clippy::too_many_arguments)]
    fn fill_rect_rgba(
        buf: &mut [u8],
        w: u32,
        h: u32,
        x0: i64,
        y0: i64,
        rw: i64,
        rh: i64,
        c: [u8; 4],
    ) {
        let x0 = x0.max(0);
        let y0 = y0.max(0);
        let x1 = (x0 + rw).min(w as i64);
        let y1 = (y0 + rh).min(h as i64);
        if x1 <= x0 || y1 <= y0 {
            return;
        }
        for y in y0..y1 {
            for x in x0..x1 {
                let i = ((y as u32 * w + x as u32) * 4) as usize;
                buf[i..i + 4].copy_from_slice(&c);
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_digit(
        buf: &mut [u8],
        w: u32,
        h: u32,
        digit: u8,
        ox: i64,
        oy: i64,
        scale: i64,
        c: [u8; 4],
    ) {
        let segs = DIGIT_SEGMENTS[(digit % 10) as usize];
        let t = scale; // segment thickness
        let dw = 4 * scale;
        let dh = 6 * scale;
        let mut seg = |on: bool, x: i64, y: i64, rw: i64, rh: i64| {
            if on {
                Self::fill_rect_rgba(buf, w, h, ox + x, oy + y, rw, rh, c);
            }
        };
        // a top, b upper right, c lower right, d bottom, e lower left, f upper left, g middle
        seg(segs & 0b000_0001 != 0, t / 2, 0, dw - t, t);
        seg(segs & 0b000_0010 != 0, dw - t, t / 2, t, dh / 2 - t / 2 + 1);
        seg(
            segs & 0b000_0100 != 0,
            dw - t,
            dh / 2,
            t,
            dh / 2 - t / 2 + 1,
        );
        seg(segs & 0b000_1000 != 0, t / 2, dh - t, dw - t, t);
        seg(segs & 0b001_0000 != 0, 0, dh / 2, t, dh / 2 - t / 2 + 1);
        seg(segs & 0b010_0000 != 0, 0, t / 2, t, dh / 2 - t / 2 + 1);
        seg(segs & 0b100_0000 != 0, t / 2, dh / 2 - t / 2, dw - t, t);
    }

    fn draw_frame(&mut self) {
        let w = self.width;
        let h = self.height;
        let n = self.frame_index;
        self.canvas.as_mut().copy_from_slice(&self.background);
        let buf = self.canvas.as_mut();

        // Bouncing square (moves horizontally each frame, bobs vertically).
        let sq = (h / 10).max(12) as i64;
        let travel_x = (w as i64 - sq * 2).max(1);
        let period = 120u64;
        let phase = (n % period) as i64;
        let tri = if phase < period as i64 / 2 {
            phase
        } else {
            period as i64 - phase
        };
        let sx = tri * travel_x / (period as i64 / 2);
        let bob = ((n as f64 * 0.35).sin() * (h as f64 * 0.25)) as i64;
        let sy = (h as i64 / 2 - sq / 2 + bob).clamp(h as i64 / 8, h as i64 * 7 / 8 - sq);
        Self::fill_rect_rgba(buf, w, h, sx, sy, sq, sq, [255, 96, 32, 255]);
        Self::fill_rect_rgba(
            buf,
            w,
            h,
            sx + sq / 4,
            sy + sq / 4,
            sq / 2,
            sq / 2,
            [255, 230, 120, 255],
        );

        // Frame counter as 7-segment digits near the top-left.
        let scale = (h as i64 / 150).max(3);
        let digits = format!("{n:06}");
        let base_x = (w as i64 / 30).max(8);
        let base_y = (h as i64 / 8).max(8);
        for (idx, ch) in digits.bytes().enumerate() {
            let d = ch.wrapping_sub(b'0');
            let ox = base_x + idx as i64 * (5 * scale);
            Self::draw_digit(buf, w, h, d, ox, base_y, scale, [250, 250, 250, 255]);
        }

        // Progress bar sweeping along the lower part of the canvas.
        let bar_x = w as i64 / 12;
        let bar_w = (w as i64 - 2 * bar_x).max(16);
        let bar_h = (h as i64 / 30).max(6);
        let bar_y = h as i64 - bar_h - h as i64 / 12;
        Self::fill_rect_rgba(buf, w, h, bar_x, bar_y, bar_w, bar_h, [20, 24, 34, 255]);
        let span = 240u64;
        let fill = ((n % span) as i64 * bar_w / span as i64).max(2);
        Self::fill_rect_rgba(buf, w, h, bar_x, bar_y, fill, bar_h, [64, 200, 255, 255]);

        self.frame_index = self.frame_index.wrapping_add(1);
    }

    fn crop_region(&self, region: Rect) -> Result<RgbaImage> {
        let x0 = region.x.min(self.width);
        let y0 = region.y.min(self.height);
        let x1 = region.x.saturating_add(region.w).min(self.width);
        let y1 = region.y.saturating_add(region.h).min(self.height);
        if x1 <= x0 || y1 <= y0 {
            bail!(
                "synthetic region {}x{}+{}+{} is outside the {}x{} canvas",
                region.w,
                region.h,
                region.x,
                region.y,
                self.width,
                self.height
            );
        }
        let rw = x1 - x0;
        let rh = y1 - y0;
        let src_canvas = self.canvas.as_raw();
        let mut out = RgbaImage::new(rw, rh);
        for y in 0..rh {
            for x in 0..rw {
                let src = ((y + y0) * self.width + (x + x0)) * 4;
                let dst = (y * rw + x) * 4;
                out.as_mut()[dst as usize..dst as usize + 4]
                    .copy_from_slice(&src_canvas[src as usize..src as usize + 4]);
            }
        }
        Ok(out)
    }
}

impl CaptureSource for SyntheticSource {
    fn capture(&mut self) -> Result<RgbaImage> {
        self.draw_frame();
        match self.region {
            Some(region) => self.crop_region(region),
            None => Ok(self.canvas.clone()),
        }
    }

    fn dimensions(&self) -> (u32, u32) {
        match self.region {
            Some(region) => {
                let w = region.w.min(self.width.saturating_sub(region.x)).max(1);
                let h = region.h.min(self.height.saturating_sub(region.y)).max(1);
                (w, h)
            }
            None => (self.width, self.height),
        }
    }

    fn describe(&self) -> String {
        match self.region {
            Some(r) => format!(
                "synthetic {}x{} region {}x{}+{}+{}",
                self.width, self.height, r.w, r.h, r.x, r.y
            ),
            None => format!("synthetic {}x{}", self.width, self.height),
        }
    }
}

/// Keep the `Rgba` import used so downstream code can construct pixels
/// without re-importing `image`.
#[allow(dead_code)]
pub fn solid_rgba(w: u32, h: u32, px: [u8; 4]) -> RgbaImage {
    RgbaImage::from_pixel(w, h, Rgba(px))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::diff::dirty_rect;
    use crate::geometry::Size;
    use crate::imageops::rgba_to_rgb;

    #[test]
    fn synthetic_frames_are_deterministic_and_animated() {
        let mut a = SyntheticSource::new(None);
        let mut b = SyntheticSource::new(None);
        let f0a = a.capture().unwrap();
        let f0b = b.capture().unwrap();
        assert_eq!(f0a.dimensions(), (SYNTH_WIDTH, SYNTH_HEIGHT));
        assert_eq!(f0a.as_raw(), f0b.as_raw());

        let f1 = a.capture().unwrap();
        assert_ne!(f0a.as_raw(), f1.as_raw());
        assert_eq!(a.frame_index(), 2);
    }

    #[test]
    fn synthetic_frames_have_static_background_and_small_dirty_rect() {
        let mut s = SyntheticSource::new(None);
        let a = s.capture().unwrap();
        let b = s.capture().unwrap();
        let size = Size::new(SYNTH_WIDTH, SYNTH_HEIGHT);
        let ra = rgba_to_rgb(a.as_raw());
        let rb = rgba_to_rgb(b.as_raw());
        let rect = dirty_rect(&ra, &rb, size, 0).expect("frames differ");
        let full_area = size.area() as f64;
        let frac = rect.area() as f64 / full_area;
        assert!(frac < 0.60, "dirty fraction too large: {frac}");
        // The static gradient/colour bars never change: top row and far
        // corners match in every frame.
        assert_eq!(&a.as_raw()[0..4], &b.as_raw()[0..4]);
        let last = (size.area() as usize - 1) * 4;
        assert_eq!(&a.as_raw()[last..last + 4], &b.as_raw()[last..last + 4]);
    }

    #[test]
    fn synthetic_region_crops_output() {
        let region = Rect::new(100, 50, 320, 200);
        let mut s = SyntheticSource::new(Some(region));
        assert_eq!(s.dimensions(), (320, 200));
        let img = s.capture().unwrap();
        assert_eq!(img.dimensions(), (320, 200));
        assert!(s.describe().contains("region 320x200+100+50"));
    }

    #[test]
    fn synthetic_out_of_bounds_region_errors() {
        let mut s = SyntheticSource::new(Some(Rect::new(5000, 5000, 10, 10)));
        assert!(s.capture().is_err());
    }

    #[test]
    fn solid_rgba_helper() {
        let img = solid_rgba(2, 2, [1, 2, 3, 4]);
        assert_eq!(img.dimensions(), (2, 2));
        assert!(
            img.as_raw()
                .as_chunks::<4>()
                .0
                .iter()
                .all(|p| p == &[1, 2, 3, 4])
        );
    }
}
