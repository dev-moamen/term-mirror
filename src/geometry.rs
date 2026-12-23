//! Pixel/cell geometry helpers: aspect-ratio-preserving fit math and the
//! terminal cell grid used for Kitty placement rectangles.

/// A pixel (or cell) dimension pair.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Size {
    pub w: u32,
    pub h: u32,
}

impl Size {
    pub const fn new(w: u32, h: u32) -> Self {
        Self { w, h }
    }

    pub fn area(&self) -> u64 {
        self.w as u64 * self.h as u64
    }
}

/// An axis-aligned rectangle in pixel coordinates (top-left origin).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rect {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
}

impl Rect {
    pub const fn new(x: u32, y: u32, w: u32, h: u32) -> Self {
        Self { x, y, w, h }
    }

    pub const fn full(size: Size) -> Self {
        Self {
            x: 0,
            y: 0,
            w: size.w,
            h: size.h,
        }
    }

    pub fn area(&self) -> u64 {
        self.w as u64 * self.h as u64
    }

    pub fn size(&self) -> Size {
        Size::new(self.w, self.h)
    }
}

/// Downscale `size` so it fits inside `limit`, preserving aspect ratio.
/// Never upscales and never returns a zero dimension.
pub fn fit_within(size: Size, limit: Size) -> Size {
    let sw = size.w.max(1);
    let sh = size.h.max(1);
    let lw = limit.w.max(1);
    let lh = limit.h.max(1);
    if sw <= lw && sh <= lh {
        return Size::new(sw, sh);
    }
    let factor = (lw as f64 / sw as f64).min(lh as f64 / sh as f64);
    let w = ((sw as f64 * factor).floor() as u32).clamp(1, lw);
    let h = ((sh as f64 * factor).floor() as u32).clamp(1, lh);
    Size::new(w, h)
}

/// Compute the encoded/transmitted frame size for a source capture.
///
/// 1. Downscale the source by `scale` (rounding to nearest pixel).
/// 2. Fit the result inside the terminal's available pixel area and any
///    explicit `--max-width` / `--max-height` limits, preserving aspect ratio.
pub fn compute_target_size(
    src: Size,
    scale: f64,
    max_width: Option<u32>,
    max_height: Option<u32>,
    avail: Size,
) -> Size {
    let sw = src.w.max(1);
    let sh = src.h.max(1);
    let scale = if scale.is_finite() && scale > 0.0 {
        scale
    } else {
        1.0
    };
    // Never upscale beyond the source: this is a downscaling pipeline.
    let w = ((sw as f64 * scale).round() as u32).clamp(1, sw);
    let h = ((sh as f64 * scale).round() as u32).clamp(1, sh);
    let mut limit_w = avail.w.max(1);
    let mut limit_h = avail.h.max(1);
    if let Some(mw) = max_width {
        limit_w = limit_w.min(mw.max(1));
    }
    if let Some(mh) = max_height {
        limit_h = limit_h.min(mh.max(1));
    }
    fit_within(Size::new(w, h), Size::new(limit_w, limit_h))
}

/// Terminal grid geometry: text cells plus the estimated/measured pixel size
/// of a single cell.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TermGeometry {
    pub cols: u32,
    pub rows: u32,
    pub cell_w: u32,
    pub cell_h: u32,
}

impl TermGeometry {
    /// Conservative fallback cell size (pixels) when neither `TIOCGWINSZ`
    /// pixel fields nor a `CSI 14 t` reply are available.
    pub const DEFAULT_CELL_W: u32 = 10;
    pub const DEFAULT_CELL_H: u32 = 20;

    /// Build geometry from a cell count and an optional pixel area
    /// (from `CSI 14 t` or `TIOCGWINSZ`). Falls back to 10x20 px cells.
    pub fn new(cols: u32, rows: u32, pixel_area: Option<Size>) -> Self {
        let cols = cols.max(1);
        let rows = rows.max(1);
        let (cell_w, cell_h) = match pixel_area {
            Some(p) if p.w >= cols && p.h >= rows => ((p.w / cols).max(1), (p.h / rows).max(1)),
            _ => (Self::DEFAULT_CELL_W, Self::DEFAULT_CELL_H),
        };
        Self {
            cols,
            rows,
            cell_w,
            cell_h,
        }
    }

    /// Build geometry directly from cell counts and a known cell pixel size
    /// (used after a resize event when the cell size has not changed).
    pub fn from_cell(cols: u32, rows: u32, cell_w: u32, cell_h: u32) -> Self {
        Self {
            cols: cols.max(1),
            rows: rows.max(1),
            cell_w: cell_w.max(1),
            cell_h: cell_h.max(1),
        }
    }

    /// Virtual terminal used by `--dry-run-frames`: 160x45 cells at 10x20 px
    /// (1600x900 pixels). Deterministic regardless of the real TTY.
    pub fn dry_run_default() -> Self {
        Self::from_cell(160, 45, Self::DEFAULT_CELL_W, Self::DEFAULT_CELL_H)
    }

    /// Available pixel area for the image.
    pub fn avail_px(&self) -> Size {
        Size::new(
            self.cols.saturating_mul(self.cell_w),
            self.rows.saturating_mul(self.cell_h),
        )
    }

    /// Cell rectangle (`c=` columns, `r=` rows) that the image should span.
    /// Clamped to the visible grid.
    pub fn placement(&self, img: Size) -> (u32, u32) {
        let cw = self.cell_w.max(1);
        let ch = self.cell_h.max(1);
        let c = (img.w.max(1).div_ceil(cw)).clamp(1, self.cols);
        let r = (img.h.max(1).div_ceil(ch)).clamp(1, self.rows);
        (c, r)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fit_within_keeps_small_images() {
        let s = fit_within(Size::new(320, 200), Size::new(800, 600));
        assert_eq!(s, Size::new(320, 200));
    }

    #[test]
    fn fit_within_letterboxes_by_width() {
        let s = fit_within(Size::new(1920, 1080), Size::new(800, 800));
        assert_eq!(s, Size::new(800, 450));
        assert!(s.w <= 800 && s.h <= 800);
    }

    #[test]
    fn fit_within_pillarboxes_by_height() {
        let s = fit_within(Size::new(1080, 1920), Size::new(800, 800));
        assert_eq!(s, Size::new(450, 800));
    }

    #[test]
    fn fit_within_preserves_aspect_ratio_within_rounding() {
        let src = Size::new(1377, 811);
        let limit = Size::new(640, 640);
        let out = fit_within(src, limit);
        assert!(out.w <= limit.w && out.h <= limit.h);
        let src_ratio = src.w as f64 / src.h as f64;
        let out_ratio = out.w as f64 / out.h as f64;
        assert!(
            (src_ratio - out_ratio).abs() < 0.02,
            "{out_ratio} vs {src_ratio}"
        );
    }

    #[test]
    fn fit_within_never_returns_zero_dimensions() {
        let s = fit_within(Size::new(10000, 10000), Size::new(1, 1));
        assert_eq!(s, Size::new(1, 1));
        let s = fit_within(Size::new(10000, 10), Size::new(1, 1));
        assert!(s.w >= 1 && s.h >= 1);
    }

    #[test]
    fn compute_target_size_applies_scale_then_limits() {
        let src = Size::new(1920, 1080);
        // scale 0.5 -> 960x540, fits inside a huge terminal
        let s = compute_target_size(src, 0.5, None, None, Size::new(3840, 2160));
        assert_eq!(s, Size::new(960, 540));
        // terminal pixel area shrinks it to fit 800x450
        let s = compute_target_size(src, 0.5, None, None, Size::new(800, 450));
        assert_eq!(s, Size::new(800, 450));
        // max-width alone
        let s = compute_target_size(src, 1.0, Some(640), None, Size::new(3840, 2160));
        assert_eq!(s, Size::new(640, 360));
        // max-height alone
        let s = compute_target_size(src, 1.0, None, Some(360), Size::new(3840, 2160));
        assert_eq!(s, Size::new(640, 360));
        // both max limits applied together
        let s = compute_target_size(src, 1.0, Some(500), Some(360), Size::new(3840, 2160));
        assert_eq!(s, Size::new(500, 281));
    }

    #[test]
    fn compute_target_size_never_upscales() {
        let src = Size::new(200, 100);
        let s = compute_target_size(src, 0.5, None, None, Size::new(4000, 3000));
        assert_eq!(s, Size::new(100, 50));
        let s = compute_target_size(src, 1.0, Some(4000), Some(3000), Size::new(4000, 3000));
        assert_eq!(s, Size::new(200, 100));
    }

    #[test]
    fn term_geometry_cells_and_pixels() {
        // 100x30 cells, 1000x600 px -> 10x20 px cells
        let g = TermGeometry::new(100, 30, Some(Size::new(1000, 600)));
        assert_eq!((g.cell_w, g.cell_h), (10, 20));
        assert_eq!(g.avail_px(), Size::new(1000, 600));

        // missing pixel data -> default estimates
        let g = TermGeometry::new(80, 24, None);
        assert_eq!((g.cell_w, g.cell_h), (10, 20));
        assert_eq!(g.avail_px(), Size::new(800, 480));

        // bogus tiny pixel area -> defaults
        let g = TermGeometry::new(80, 24, Some(Size::new(10, 10)));
        assert_eq!((g.cell_w, g.cell_h), (10, 20));
    }

    #[test]
    fn placement_spans_image_and_clamps() {
        let g = TermGeometry::from_cell(160, 45, 10, 20);
        assert_eq!(g.placement(Size::new(800, 450)), (80, 23));
        assert_eq!(g.placement(Size::new(960, 540)), (96, 27));
        // never exceeds grid
        assert_eq!(g.placement(Size::new(99999, 99999)), (160, 45));
        // never zero
        assert_eq!(g.placement(Size::new(1, 1)), (1, 1));
    }

    #[test]
    fn dry_run_geometry_is_deterministic() {
        let g = TermGeometry::dry_run_default();
        assert_eq!(g.avail_px(), Size::new(1600, 900));
    }
}
