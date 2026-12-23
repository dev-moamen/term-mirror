//! Shared frame-processing pipeline used by both the live loop and the
//! deterministic dry run.
//!
//! For every captured RGBA frame the pipeline:
//! 1. strips alpha and computes the target pixel size (scale + limits +
//!    terminal pixel area, aspect-preserving, never upscaling),
//! 2. resamples to the target size and optionally quantizes channels,
//! 3. skips unchanged frames, emits a dirty-rectangle delta when allowed and
//!    small enough, otherwise a full frame (first frame, resize, codec switch,
//!    forced `r` keyframe or periodic keyframe),
//! 4. encodes the RGB payload with zlib-rgb, PNG, or the smaller of the two
//!    in `auto` mode.

use anyhow::Result;
use image::RgbaImage;

use crate::codec::{self, Codec};
use crate::diff::dirty_rect;
use crate::geometry::{Rect, Size, TermGeometry, compute_target_size};
use crate::imageops::{Filter, extract_rect_rgb, quantize_rgb_in_place, resize_rgb, rgba_to_rgb};
use crate::protocol::kitty::{FrameEncoding, FrameKind, render_frame};

/// How delta frames are selected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeltaPolicy {
    /// Never send deltas.
    Off,
    /// Send deltas only when the dirty bounding box is below ~60% of the frame.
    Auto,
    /// Prefer deltas whenever a delta is possible (except full-frame reasons).
    On,
}

/// Fraction of the frame area above which `auto` prefers a full frame.
pub const AUTO_DELTA_AREA_FRACTION: f64 = 0.60;

/// Codec selection: fixed to one codec or whichever is smaller per frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CodecMode {
    Fixed(Codec),
    Auto,
}

#[derive(Debug, Clone)]
pub struct PipelineConfig {
    pub codec: CodecMode,
    pub zlib_level: u32,
    pub scale: f64,
    pub max_width: Option<u32>,
    pub max_height: Option<u32>,
    pub filter: Filter,
    pub quantize: u8,
    pub diff_threshold: u8,
    pub delta: DeltaPolicy,
    /// 0 disables periodic keyframes.
    pub keyframe_interval: u32,
}

/// Why a frame was not transmitted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SkipReason {
    /// Every pixel is within `diff_threshold` of the previous frame.
    Unchanged,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EmittedFrame {
    pub kind: FrameKind,
    pub codec: Codec,
    pub image_size: Size,
    pub cols: u32,
    pub rows: u32,
    pub payload: Vec<u8>,
    /// Uncompressed RGB bytes fed to the encoder (frame or dirty rect).
    pub raw_bytes: u64,
}

impl EmittedFrame {
    pub fn is_delta(&self) -> bool {
        matches!(self.kind, FrameKind::Delta(_))
    }

    /// Dirty rectangle for delta frames, `None` for full frames.
    pub fn delta_rect(&self) -> Option<Rect> {
        match self.kind {
            FrameKind::Delta(r) => Some(r),
            FrameKind::Full => None,
        }
    }

    /// Serialize this frame for the wire (raw or tmux-wrapped Kitty APCs with
    /// synchronized-output framing).
    pub fn render(&self, tmux: bool) -> Vec<u8> {
        let enc = FrameEncoding {
            codec: self.codec,
            image_size: self.image_size,
            cols: self.cols,
            rows: self.rows,
            kind: self.kind,
            payload: &self.payload,
        };
        render_frame(&enc, tmux)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProcessOutcome {
    Skipped(SkipReason),
    Frame(EmittedFrame),
}

/// Stateful frame processor. Keeps the previous processed RGB frame for
/// differencing and the last emitted codec for `c` hotkey cycling.
#[derive(Debug, Clone)]
pub struct Pipeline {
    config: PipelineConfig,
    geometry: TermGeometry,
    /// Whether the terminal confirmed `a=f` dirty-rect support at startup.
    terminal_delta_supported: bool,
    prev_rgb: Option<Vec<u8>>,
    prev_size: Option<Size>,
    /// Frames emitted since the last full keyframe.
    frames_since_keyframe: u32,
    force_keyframe: bool,
    /// Last codec actually used (for toggling in `auto` mode).
    last_codec: Codec,
}

impl Pipeline {
    pub fn new(
        config: PipelineConfig,
        terminal_delta_supported: bool,
        geometry: TermGeometry,
    ) -> Self {
        let last_codec = match config.codec {
            CodecMode::Fixed(c) => c,
            CodecMode::Auto => Codec::ZlibRgb,
        };
        Self {
            config,
            geometry,
            terminal_delta_supported,
            prev_rgb: None,
            prev_size: None,
            frames_since_keyframe: 0,
            force_keyframe: true,
            last_codec,
        }
    }

    pub fn config(&self) -> &PipelineConfig {
        &self.config
    }

    pub fn geometry(&self) -> TermGeometry {
        self.geometry
    }

    pub fn codec_mode(&self) -> CodecMode {
        self.config.codec
    }

    pub fn last_codec(&self) -> Codec {
        self.last_codec
    }

    /// True if deltas can currently be emitted (policy + probe + interval).
    pub fn delta_possible(&self) -> bool {
        if self.config.delta == DeltaPolicy::Off || !self.terminal_delta_supported {
            return false;
        }
        if self.config.keyframe_interval > 0
            && self.frames_since_keyframe >= self.config.keyframe_interval
        {
            return false;
        }
        true
    }

    /// Terminal resize: adopt the new cell grid and request a full keyframe
    /// if the available pixel area (or placement) changes.
    pub fn update_geometry(&mut self, geometry: TermGeometry) {
        if geometry != self.geometry {
            let old_avail = self.geometry.avail_px();
            let new_avail = geometry.avail_px();
            let old_placement = self.prev_size.map(|s| self.geometry.placement(s));
            let new_placement = self.prev_size.map(|s| geometry.placement(s));
            self.geometry = geometry;
            if old_avail != new_avail || old_placement != new_placement {
                self.force_keyframe = true;
            }
        }
    }

    /// Switch the codec mode and request a full keyframe (required after a
    /// codec switch).
    pub fn set_codec_mode(&mut self, mode: CodecMode) {
        let resolved_changed = match (self.config.codec, mode) {
            (CodecMode::Fixed(a), CodecMode::Fixed(b)) => a != b,
            (CodecMode::Auto, CodecMode::Auto) => false,
            _ => true,
        };
        self.config.codec = mode;
        if resolved_changed {
            self.force_keyframe = true;
        }
    }

    /// `c` hotkey: toggle to the other of the two concrete codecs and force
    /// a keyframe.
    pub fn cycle_codec(&mut self) -> Codec {
        let next = self.last_codec.other();
        self.config.codec = CodecMode::Fixed(next);
        self.force_keyframe = true;
        next
    }

    /// Request a full keyframe on the next processed frame (`r` hotkey,
    /// resume from pause, etc.).
    pub fn request_keyframe(&mut self) {
        self.force_keyframe = true;
    }

    /// Effective target size for a source frame given current geometry.
    pub fn target_size(&self, src: Size) -> Size {
        compute_target_size(
            src,
            self.config.scale,
            self.config.max_width,
            self.config.max_height,
            self.geometry.avail_px(),
        )
    }

    /// Feed one captured RGBA frame through the pipeline.
    pub fn process(&mut self, rgba: &RgbaImage) -> Result<ProcessOutcome> {
        let src_size = Size::new(rgba.width(), rgba.height());
        let target = self.target_size(src_size);

        // Capture -> RGB -> target size -> quantize.
        let full_rgb = rgba_to_rgb(rgba.as_raw());
        let mut rgb = resize_rgb(&full_rgb, src_size, target, self.config.filter);
        quantize_rgb_in_place(&mut rgb, self.config.quantize);

        let size_changed = self.prev_size != Some(target) || self.prev_rgb.is_none();
        let forced = self.force_keyframe;

        // Decide full vs delta vs skipped.
        let dirty = if size_changed || forced {
            Some(Rect::full(target))
        } else {
            dirty_rect(
                self.prev_rgb.as_deref().unwrap_or(&[]),
                &rgb,
                target,
                self.config.diff_threshold,
            )
        };

        let dirty = match dirty {
            None => {
                // Unchanged. Do not consume the forced keyframe: a pending
                // explicit `r` / resume keyframe should still produce a full
                // frame once something changes... but an explicit keyframe is
                // also the way to repaint a static screen. Emit a full frame
                // when one was explicitly requested.
                if !forced {
                    return Ok(ProcessOutcome::Skipped(SkipReason::Unchanged));
                }
                Rect::full(target)
            }
            Some(r) => r,
        };

        let area = target.area().max(1) as f64;
        let rect_full = dirty.w == target.w && dirty.h == target.h;
        let can_delta = !size_changed
            && !forced
            && self.config.delta != DeltaPolicy::Off
            && self.terminal_delta_supported
            && !rect_full
            && !(self.config.keyframe_interval > 0
                && self.frames_since_keyframe >= self.config.keyframe_interval);
        let use_delta = can_delta
            && match self.config.delta {
                DeltaPolicy::Off => false,
                DeltaPolicy::On => true,
                DeltaPolicy::Auto => {
                    // Auto: use the dirty rectangle when its bounding box is
                    // under ~60% of the frame area.
                    (dirty.area() as f64) / area < AUTO_DELTA_AREA_FRACTION
                }
            };

        let kind = if use_delta {
            FrameKind::Delta(dirty)
        } else {
            FrameKind::Full
        };

        // Bytes handed to the encoder: full frame or extracted rect.
        let raw: Vec<u8> = match kind {
            FrameKind::Full => rgb.clone(),
            FrameKind::Delta(r) => extract_rect_rgb(&rgb, target, r),
        };

        let (chosen_codec, payload) = match self.config.codec {
            CodecMode::Fixed(c) => (
                c,
                codec::encode(c, &raw, dirty_size(kind, target), self.config.zlib_level)?,
            ),
            CodecMode::Auto => {
                let rect_size = match kind {
                    FrameKind::Delta(r) => Size::new(r.w, r.h),
                    FrameKind::Full => target,
                };
                let z = codec::encode(Codec::ZlibRgb, &raw, rect_size, self.config.zlib_level)?;
                let p = codec::encode(Codec::Png, &raw, rect_size, self.config.zlib_level)?;
                if p.len() < z.len() {
                    (Codec::Png, p)
                } else {
                    (Codec::ZlibRgb, z)
                }
            }
        };

        let (cols, rows) = self.geometry.placement(target);

        // Update state only after successful encoding.
        self.prev_rgb = Some(rgb);
        self.prev_size = Some(target);
        self.force_keyframe = false;
        if matches!(kind, FrameKind::Delta(_)) {
            self.frames_since_keyframe = self.frames_since_keyframe.saturating_add(1);
        } else {
            self.frames_since_keyframe = 0;
        }
        self.last_codec = chosen_codec;

        Ok(ProcessOutcome::Frame(EmittedFrame {
            kind,
            codec: chosen_codec,
            image_size: target,
            cols,
            rows,
            payload,
            raw_bytes: raw.len() as u64,
        }))
    }
}

fn dirty_size(kind: FrameKind, target: Size) -> Size {
    match kind {
        FrameKind::Full => target,
        FrameKind::Delta(r) => Size::new(r.w, r.h),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::Rgba;

    fn geom() -> TermGeometry {
        TermGeometry::from_cell(160, 45, 10, 20)
    }

    fn config(codec: CodecMode, delta: DeltaPolicy) -> PipelineConfig {
        PipelineConfig {
            codec,
            zlib_level: 1,
            scale: 1.0,
            max_width: None,
            max_height: None,
            filter: Filter::Nearest,
            quantize: 0,
            diff_threshold: 0,
            delta,
            keyframe_interval: 60,
        }
    }

    fn image(w: u32, h: u32) -> RgbaImage {
        let mut img = RgbaImage::new(w, h);
        for (x, y, px) in img.enumerate_pixels_mut() {
            *px = Rgba([(x * 3 % 256) as u8, (y * 5 % 256) as u8, 100, 255]);
        }
        img
    }

    fn set(img: &mut RgbaImage, x: u32, y: u32, px: [u8; 3]) {
        img.put_pixel(x, y, Rgba([px[0], px[1], px[2], 255]));
    }

    fn encode_ok(frame: &EmittedFrame) {
        // Round-trip the payload through the codec decoder.
        match frame.codec {
            Codec::ZlibRgb => {
                use flate2::read::ZlibDecoder;
                use std::io::Read;
                let mut out = Vec::new();
                ZlibDecoder::new(&frame.payload[..])
                    .read_to_end(&mut out)
                    .unwrap();
                assert_eq!(out.len() as u64, frame.raw_bytes);
            }
            Codec::Png => {
                let decoded = image::load_from_memory(&frame.payload).unwrap().to_rgb8();
                assert_eq!(decoded.into_raw().len() as u64, frame.raw_bytes);
            }
        }
    }

    #[test]
    fn first_frame_is_full_then_identical_is_skipped() {
        let mut p = Pipeline::new(
            config(CodecMode::Fixed(Codec::ZlibRgb), DeltaPolicy::Off),
            true,
            geom(),
        );
        let img = image(200, 100);
        let out = p.process(&img).unwrap();
        let ProcessOutcome::Frame(f) = out else {
            panic!("expected frame")
        };
        assert_eq!(f.kind, FrameKind::Full);
        assert_eq!(f.image_size, Size::new(200, 100));
        assert_eq!((f.cols, f.rows), (20, 5));
        encode_ok(&f);

        let out = p.process(&img).unwrap();
        assert_eq!(out, ProcessOutcome::Skipped(SkipReason::Unchanged));
    }

    #[test]
    fn partial_change_emits_minimal_delta_when_supported() {
        let mut p = Pipeline::new(
            config(CodecMode::Fixed(Codec::ZlibRgb), DeltaPolicy::Auto),
            true,
            geom(),
        );
        let mut img = image(200, 100);
        let ProcessOutcome::Frame(first) = p.process(&img).unwrap() else {
            panic!()
        };
        assert_eq!(first.kind, FrameKind::Full);

        set(&mut img, 10, 20, [250, 0, 0]);
        set(&mut img, 14, 22, [0, 250, 0]);
        let ProcessOutcome::Frame(f) = p.process(&img).unwrap() else {
            panic!("expected delta")
        };
        assert_eq!(f.kind, FrameKind::Delta(Rect::new(10, 20, 5, 3)));
        assert_eq!(f.image_size, Size::new(200, 100));
        assert_eq!((f.cols, f.rows), (20, 5));
        assert_eq!(f.raw_bytes, 5 * 3 * 3);
        encode_ok(&f);
        assert!(f.is_delta());
    }

    #[test]
    fn without_terminal_support_deltas_are_never_emitted() {
        let mut p = Pipeline::new(
            config(CodecMode::Fixed(Codec::ZlibRgb), DeltaPolicy::On),
            false,
            geom(),
        );
        let mut img = image(200, 100);
        let _ = p.process(&img).unwrap();
        set(&mut img, 10, 20, [250, 0, 0]);
        let ProcessOutcome::Frame(f) = p.process(&img).unwrap() else {
            panic!()
        };
        assert_eq!(f.kind, FrameKind::Full);
    }

    #[test]
    fn delta_off_always_sends_full_frames() {
        let mut p = Pipeline::new(
            config(CodecMode::Fixed(Codec::ZlibRgb), DeltaPolicy::Off),
            true,
            geom(),
        );
        let mut img = image(200, 100);
        let _ = p.process(&img).unwrap();
        set(&mut img, 10, 20, [250, 0, 0]);
        let ProcessOutcome::Frame(f) = p.process(&img).unwrap() else {
            panic!()
        };
        assert_eq!(f.kind, FrameKind::Full);
    }

    #[test]
    fn auto_policy_rejects_large_dirty_rect_but_on_accepts_it() {
        // Change two pixels far apart: bbox is ~80% of frame area.
        let mut img = image(200, 100);
        set(&mut img, 2, 2, [250, 0, 0]);
        set(&mut img, 197, 97, [0, 250, 0]);

        let mut auto = Pipeline::new(
            config(CodecMode::Fixed(Codec::ZlibRgb), DeltaPolicy::Auto),
            true,
            geom(),
        );
        let _ = auto.process(&img).ok();
        let mut img2 = img.clone();
        set(&mut img2, 3, 3, [1, 2, 3]);
        // The whole area is already dirty from the first frame; make a fresh
        // baseline then change two far-apart pixels again.
        let mut base = Pipeline::new(
            config(CodecMode::Fixed(Codec::ZlibRgb), DeltaPolicy::Auto),
            true,
            geom(),
        );
        let base_img = image(200, 100);
        let _ = base.process(&base_img).unwrap();
        let mut changed = base_img.clone();
        set(&mut changed, 1, 1, [250, 0, 0]);
        set(&mut changed, 198, 98, [0, 250, 0]);
        let ProcessOutcome::Frame(f) = base.process(&changed).unwrap() else {
            panic!()
        };
        // bbox 198x98 = 19404 / 20000 = 97% -> full frame in auto mode
        assert_eq!(
            f.kind,
            FrameKind::Full,
            "auto should fall back to full frame"
        );

        let mut on = Pipeline::new(
            config(CodecMode::Fixed(Codec::ZlibRgb), DeltaPolicy::On),
            true,
            geom(),
        );
        let _ = on.process(&base_img).unwrap();
        let ProcessOutcome::Frame(f) = on.process(&changed).unwrap() else {
            panic!()
        };
        assert_eq!(f.kind, FrameKind::Delta(Rect::new(1, 1, 198, 98)));
    }

    #[test]
    fn forced_keyframe_and_periodic_keyframe_emit_full_frames() {
        let mut cfg = config(CodecMode::Fixed(Codec::ZlibRgb), DeltaPolicy::Auto);
        cfg.keyframe_interval = 2;
        let mut p = Pipeline::new(cfg, true, geom());
        let mut img = image(100, 100);
        let ProcessOutcome::Frame(f0) = p.process(&img).unwrap() else {
            panic!()
        };
        assert_eq!(f0.kind, FrameKind::Full);

        set(&mut img, 5, 5, [255, 0, 0]);
        let ProcessOutcome::Frame(f1) = p.process(&img).unwrap() else {
            panic!()
        };
        assert!(
            matches!(f1.kind, FrameKind::Delta(_)),
            "frame 1 should be delta"
        );

        set(&mut img, 6, 5, [255, 0, 0]);
        let ProcessOutcome::Frame(f2) = p.process(&img).unwrap() else {
            panic!()
        };
        assert!(
            matches!(f2.kind, FrameKind::Delta(_)),
            "frame 2 should be delta"
        );

        // 2 delta frames since keyframe -> next is forced full.
        set(&mut img, 7, 5, [255, 0, 0]);
        let ProcessOutcome::Frame(f3) = p.process(&img).unwrap() else {
            panic!()
        };
        assert_eq!(f3.kind, FrameKind::Full, "periodic keyframe");

        set(&mut img, 8, 5, [255, 0, 0]);
        let ProcessOutcome::Frame(f4) = p.process(&img).unwrap() else {
            panic!()
        };
        assert!(matches!(f4.kind, FrameKind::Delta(_)));

        // Explicit keyframe request also emits full.
        p.request_keyframe();
        set(&mut img, 9, 5, [255, 0, 0]);
        let ProcessOutcome::Frame(f5) = p.process(&img).unwrap() else {
            panic!()
        };
        assert_eq!(f5.kind, FrameKind::Full);
    }

    #[test]
    fn forced_keyframe_emits_full_even_when_frame_unchanged() {
        let mut p = Pipeline::new(
            config(CodecMode::Fixed(Codec::ZlibRgb), DeltaPolicy::Auto),
            true,
            geom(),
        );
        let img = image(80, 60);
        let _ = p.process(&img).unwrap();
        p.request_keyframe();
        let ProcessOutcome::Frame(f) = p.process(&img).unwrap() else {
            panic!()
        };
        assert_eq!(f.kind, FrameKind::Full);
    }

    #[test]
    fn resize_triggers_full_frame_and_new_dimensions() {
        let mut p = Pipeline::new(
            config(CodecMode::Fixed(Codec::ZlibRgb), DeltaPolicy::Auto),
            true,
            geom(),
        );
        let img = image(160, 120);
        let _ = p.process(&img).unwrap();
        // Change only geometry cell size -> avail pixels change -> scale-limited size changes.
        let mut cfg = p.config().clone();
        cfg.scale = 1.0;
        p = Pipeline::new(cfg, true, TermGeometry::from_cell(8, 3, 10, 20)); // avail 80x60
        let ProcessOutcome::Frame(f) = p.process(&img).unwrap() else {
            panic!()
        };
        assert_eq!(f.kind, FrameKind::Full);
        assert_eq!(f.image_size, Size::new(80, 60));
        assert_eq!((f.cols, f.rows), (8, 3));

        // Same image, same size -> now deltas possible again.
        let mut p2 = Pipeline::new(
            config(CodecMode::Fixed(Codec::ZlibRgb), DeltaPolicy::Auto),
            true,
            geom(),
        );
        let mut img = image(100, 100);
        let _ = p2.process(&img).unwrap();
        set(&mut img, 1, 1, [250, 250, 250]);
        let ProcessOutcome::Frame(f) = p2.process(&img).unwrap() else {
            panic!()
        };
        assert!(matches!(f.kind, FrameKind::Delta(_)));
        // A geometry change that keeps pixel area but changes placement forces keyframe.
        p2.update_geometry(TermGeometry::from_cell(50, 100, 10, 20)); // avail 500x2000, placement changes rows
        let ProcessOutcome::Frame(f) = p2.process(&img).unwrap() else {
            panic!()
        };
        assert_eq!(f.kind, FrameKind::Full);
        let _ = &mut img;
    }

    #[test]
    fn scale_and_max_limits_apply() {
        let mut cfg = config(CodecMode::Fixed(Codec::ZlibRgb), DeltaPolicy::Off);
        cfg.scale = 0.5;
        cfg.max_width = Some(40);
        let mut p = Pipeline::new(cfg, false, geom());
        let img = image(160, 100); // scale 0.5 -> 80x50 -> max-width 40 -> 40x25
        let ProcessOutcome::Frame(f) = p.process(&img).unwrap() else {
            panic!()
        };
        assert_eq!(f.image_size, Size::new(40, 25));
    }

    #[test]
    fn quantize_is_applied_before_encoding_and_diff() {
        let mut cfg = config(CodecMode::Fixed(Codec::ZlibRgb), DeltaPolicy::Off);
        cfg.quantize = 4;
        let mut p = Pipeline::new(cfg, false, geom());
        let mut img = RgbaImage::from_pixel(32, 32, Rgba([0xAB, 0xCD, 0xEF, 0xFF]));
        let ProcessOutcome::Frame(f) = p.process(&img).unwrap() else {
            panic!()
        };
        let mut decoded = Vec::new();
        use flate2::read::ZlibDecoder;
        use std::io::Read;
        ZlibDecoder::new(&f.payload[..])
            .read_to_end(&mut decoded)
            .unwrap();
        assert!(decoded.iter().all(|b| b & 0x0F == 0));
        assert_eq!(decoded[0], 0xA0);
        // A change in the masked-off low bits only must be skipped.
        img.put_pixel(0, 0, Rgba([0xA5, 0xCD, 0xEF, 0xFF]));
        assert_eq!(
            p.process(&img).unwrap(),
            ProcessOutcome::Skipped(SkipReason::Unchanged)
        );
    }

    #[test]
    fn diff_threshold_controls_skip() {
        let mut cfg = config(CodecMode::Fixed(Codec::ZlibRgb), DeltaPolicy::Off);
        cfg.diff_threshold = 10;
        let mut p = Pipeline::new(cfg, false, geom());
        let mut img = RgbaImage::from_pixel(16, 16, Rgba([100, 100, 100, 255]));
        let _ = p.process(&img).unwrap();
        img.put_pixel(3, 3, Rgba([108, 100, 100, 255]));
        assert!(matches!(
            p.process(&img).unwrap(),
            ProcessOutcome::Skipped(_)
        ));
        img.put_pixel(3, 3, Rgba([120, 100, 100, 255]));
        assert!(matches!(p.process(&img).unwrap(), ProcessOutcome::Frame(_)));
    }

    #[test]
    fn png_and_auto_codecs_emit_valid_payloads() {
        let img = image(200, 100);
        let mut png = Pipeline::new(
            config(CodecMode::Fixed(Codec::Png), DeltaPolicy::Off),
            false,
            geom(),
        );
        let ProcessOutcome::Frame(f) = png.process(&img).unwrap() else {
            panic!()
        };
        assert_eq!(f.codec, Codec::Png);
        encode_ok(&f);

        let mut auto = Pipeline::new(config(CodecMode::Auto, DeltaPolicy::Off), false, geom());
        let ProcessOutcome::Frame(f) = auto.process(&img).unwrap() else {
            panic!()
        };
        encode_ok(&f);
        // Auto picks the smaller encoding (or zlib on a tie).
        let z = codec::encode(
            Codec::ZlibRgb,
            &rgba_to_rgb(img.as_raw()),
            Size::new(200, 100),
            1,
        )
        .unwrap();
        let pn = codec::encode(
            Codec::Png,
            &rgba_to_rgb(img.as_raw()),
            Size::new(200, 100),
            1,
        )
        .unwrap();
        if pn.len() < z.len() {
            assert_eq!(f.codec, Codec::Png);
            assert_eq!(f.payload, pn);
        } else {
            assert_eq!(f.codec, Codec::ZlibRgb);
            assert_eq!(f.payload, z);
        }
    }

    #[test]
    fn delta_frame_with_png_and_auto_codecs() {
        for mode in [CodecMode::Fixed(Codec::Png), CodecMode::Auto] {
            let mut p = Pipeline::new(config(mode, DeltaPolicy::Auto), true, geom());
            let mut img = image(120, 80);
            let _ = p.process(&img).unwrap();
            set(&mut img, 20, 20, [255, 255, 0]);
            let ProcessOutcome::Frame(f) = p.process(&img).unwrap() else {
                panic!()
            };
            assert!(matches!(f.kind, FrameKind::Delta(_)));
            assert_eq!(f.delta_rect(), Some(Rect::new(20, 20, 1, 1)));
            encode_ok(&f);
        }
    }

    #[test]
    fn cycle_codec_toggles_and_requests_keyframe() {
        let mut p = Pipeline::new(
            config(CodecMode::Fixed(Codec::ZlibRgb), DeltaPolicy::Off),
            false,
            geom(),
        );
        let img = image(80, 60);
        let ProcessOutcome::Frame(f) = p.process(&img).unwrap() else {
            panic!()
        };
        assert_eq!(f.codec, Codec::ZlibRgb);
        assert_eq!(p.cycle_codec(), Codec::Png);
        assert_eq!(p.codec_mode(), CodecMode::Fixed(Codec::Png));
        let mut img2 = img.clone();
        set(&mut img2, 1, 1, [1, 2, 3]);
        let ProcessOutcome::Frame(f) = p.process(&img2).unwrap() else {
            panic!()
        };
        assert_eq!(f.codec, Codec::Png);
        assert_eq!(f.kind, FrameKind::Full, "codec switch forces keyframe");
        assert_eq!(p.cycle_codec(), Codec::ZlibRgb);
        p.set_codec_mode(CodecMode::Auto);
        p.request_keyframe();
        let ProcessOutcome::Frame(f) = p.process(&img2).unwrap() else {
            panic!()
        };
        assert_eq!(f.kind, FrameKind::Full);
    }

    #[test]
    fn render_uses_full_vs_delta_framing() {
        let mut p = Pipeline::new(
            config(CodecMode::Fixed(Codec::ZlibRgb), DeltaPolicy::Auto),
            true,
            geom(),
        );
        let mut img = image(100, 100);
        let ProcessOutcome::Frame(f) = p.process(&img).unwrap() else {
            panic!()
        };
        let full = f.render(false);
        assert!(
            full.windows(6)
                .any(|w| w == b"\x1b[?1049" || w == b"a=T,t=")
        );
        // Full frames delete the old placement, home the cursor, then place.
        assert!(full.starts_with(b"\x1b[?2026h\x1b_Ga=d,d=I,i=1,q=2\x1b\\\x1b[H\x1b_G"));
        set(&mut img, 5, 5, [255, 0, 0]);
        let ProcessOutcome::Frame(f) = p.process(&img).unwrap() else {
            panic!()
        };
        let delta = f.render(false);
        assert!(delta.starts_with(b"\x1b[?2026h\x1b_G"));
        assert!(!delta.windows(8).any(|w| w == b"a=d,d=I"));
        assert!(delta.windows(9).any(|w| w == b"a=f,t=d,i"));
        let wrapped = f.render(true);
        assert!(wrapped.windows(5).any(|w| w == b"tmux;"));
    }

    #[test]
    fn delta_possible_reflects_state() {
        let mut cfg = config(CodecMode::Fixed(Codec::ZlibRgb), DeltaPolicy::Auto);
        cfg.keyframe_interval = 1;
        let p = Pipeline::new(cfg, false, geom());
        assert!(!p.delta_possible());
        let p = Pipeline::new(
            config(CodecMode::Fixed(Codec::ZlibRgb), DeltaPolicy::Auto),
            true,
            geom(),
        );
        assert!(p.delta_possible());
        let p = Pipeline::new(
            config(CodecMode::Fixed(Codec::ZlibRgb), DeltaPolicy::Off),
            true,
            geom(),
        );
        assert!(!p.delta_possible());
    }
}
