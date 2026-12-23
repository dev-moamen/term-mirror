//! Live screen capture backed by `xcap`, isolated behind this module.
//!
//! Nothing else in the crate refers to `xcap` types; the rest of the program
//! only sees [`CaptureSource`] and `image::RgbaImage`.
//!
//! Platform notes:
//! * Linux/X11 (and XWayland sessions detected as X11): captures the selected
//!   monitor with `XGetImage`.
//! * Linux/Wayland: xcap may go through the desktop portal (a permission or
//!   screen-share prompt can appear and each frame can be slow) or a
//!   compositor-specific path. If xcap cannot capture, [`crate::capture::open_live_source`]
//!   falls back to [`crate::capture::portal::PortalSource`]. See the README for limitations.
//! * macOS: monitor dimensions and `--region` are in points; the captured
//!   image is in pixels (`width * scale_factor`).
//! * Windows: uses the native desktop duplication / GDI paths.

use anyhow::{Context, Result, anyhow, bail};
use image::RgbaImage;

use crate::capture::CaptureSource;
use crate::geometry::Rect;

/// Summary of one available monitor, used by `--list-monitors`.
#[derive(Debug, Clone)]
pub struct MonitorInfo {
    /// Index passed to `--monitor`.
    pub index: usize,
    pub name: String,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub scale_factor: f32,
    pub is_primary: bool,
    pub is_builtin: bool,
}

impl MonitorInfo {
    pub fn display_line(&self) -> String {
        format!(
            "[{}{}] {}: {}x{} at ({}, {}) scale {}x{}{}",
            self.index,
            if self.is_primary { "*" } else { "" },
            self.name,
            self.width,
            self.height,
            self.x,
            self.y,
            self.scale_factor,
            if self.is_builtin { " builtin" } else { "" },
            if self.is_primary { " (primary)" } else { "" }
        )
    }
}

/// Enumerate monitors without starting a capture.
pub fn list_monitors() -> Result<Vec<MonitorInfo>> {
    let monitors =
        xcap::Monitor::all().map_err(|e| anyhow!("failed to enumerate monitors: {e}"))?;
    if monitors.is_empty() {
        bail!("no monitors found (is a graphical session available?)");
    }
    let mut out = Vec::with_capacity(monitors.len());
    for (index, m) in monitors.iter().enumerate() {
        let name = m
            .name()
            .or_else(|_| m.friendly_name())
            .unwrap_or_else(|_| format!("monitor-{index}"));
        out.push(MonitorInfo {
            index,
            name,
            x: m.x().unwrap_or(0),
            y: m.y().unwrap_or(0),
            width: m.width().unwrap_or(0),
            height: m.height().unwrap_or(0),
            scale_factor: m.scale_factor().unwrap_or(1.0),
            is_primary: m.is_primary().unwrap_or(false),
            is_builtin: m.is_builtin().unwrap_or(false),
        });
    }
    Ok(out)
}

/// Select the monitor index to capture: an explicit `--monitor N` or the
/// primary monitor (falling back to index 0 when none reports primary).
pub fn resolve_monitor_index(requested: Option<usize>, monitors: &[MonitorInfo]) -> Result<usize> {
    match requested {
        Some(idx) => {
            if idx < monitors.len() {
                Ok(idx)
            } else {
                bail!(
                    "--monitor {idx} is out of range: {} monitor(s) available (0..={})",
                    monitors.len(),
                    monitors.len().saturating_sub(1)
                )
            }
        }
        None => Ok(monitors.iter().position(|m| m.is_primary).unwrap_or(0)),
    }
}

pub struct XcapSource {
    monitor: xcap::Monitor,
    region: Option<Rect>,
    description: String,
    /// Cached frame dimensions after applying the region crop.
    out_w: u32,
    out_h: u32,
}

impl XcapSource {
    /// Open the selected monitor (primary when `monitor_index` is `None`).
    pub fn open(monitor_index: Option<usize>, region: Option<Rect>) -> Result<Self> {
        let monitors = list_monitors()?;
        let idx = resolve_monitor_index(monitor_index, &monitors)?;
        let info = &monitors[idx];
        let all = xcap::Monitor::all().map_err(|e| anyhow!("failed to enumerate monitors: {e}"))?;
        let monitor = all
            .into_iter()
            .nth(idx)
            .ok_or_else(|| anyhow!("monitor {idx} disappeared"))?;

        let (mw, mh) = (info.width.max(1), info.height.max(1));
        let (out_w, out_h) = match region {
            Some(r) => {
                if r.x >= mw || r.y >= mh {
                    bail!(
                        "--region {},{},{},{} starts outside monitor {} ({}x{})",
                        r.x,
                        r.y,
                        r.w,
                        r.h,
                        idx,
                        mw,
                        mh
                    );
                }
                (r.w.min(mw - r.x).max(1), r.h.min(mh - r.y).max(1))
            }
            None => (mw, mh),
        };
        let description = format!(
            "xcap monitor [{}] {} {}x{}{}",
            idx,
            info.name,
            mw,
            mh,
            region
                .map(|r| format!(" region {}x{}+{}+{}", r.w, r.h, r.x, r.y))
                .unwrap_or_default()
        );
        Ok(Self {
            monitor,
            region,
            description,
            out_w,
            out_h,
        })
    }
}

/// Crop a sub-rectangle out of an RGBA image (xcap `capture_region` is not
/// used so that region semantics are identical across platforms and match
/// the synthetic source: coordinates are pixels of the captured image).
fn crop_rgba(img: &RgbaImage, region: Rect) -> Result<RgbaImage> {
    let (w, h) = img.dimensions();
    if region.w == 0 || region.h == 0 {
        bail!("empty capture region");
    }
    if region.x >= w || region.y >= h {
        bail!(
            "capture region {},{},{},{} lies outside the captured frame ({}x{})",
            region.x,
            region.y,
            region.w,
            region.h,
            w,
            h
        );
    }
    let rw = region.w.min(w - region.x);
    let rh = region.h.min(h - region.y);
    let cropped = image::imageops::crop_imm(img, region.x, region.y, rw, rh).to_image();
    Ok(cropped)
}

impl CaptureSource for XcapSource {
    fn capture(&mut self) -> Result<RgbaImage> {
        let img = self
            .monitor
            .capture_image()
            .map_err(|e| anyhow!("screen capture failed: {e}"))
            .context("xcap capture_image")?;
        match self.region {
            Some(region) => crop_rgba(&img, region),
            None => Ok(img),
        }
    }

    fn dimensions(&self) -> (u32, u32) {
        (self.out_w, self.out_h)
    }

    fn describe(&self) -> String {
        self.description.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::Rgba;

    fn info(index: usize, primary: bool, name: &str) -> MonitorInfo {
        MonitorInfo {
            index,
            name: name.to_string(),
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
            scale_factor: 1.0,
            is_primary: primary,
            is_builtin: false,
        }
    }

    #[test]
    fn resolve_monitor_prefers_primary_then_zero() {
        let monitors = vec![info(0, false, "DP-1"), info(1, true, "eDP-1")];
        assert_eq!(resolve_monitor_index(None, &monitors).unwrap(), 1);
        assert_eq!(resolve_monitor_index(Some(0), &monitors).unwrap(), 0);
        let none_primary = vec![info(0, false, "DP-1"), info(1, false, "DP-2")];
        assert_eq!(resolve_monitor_index(None, &none_primary).unwrap(), 0);
    }

    #[test]
    fn resolve_monitor_rejects_out_of_range() {
        let monitors = vec![info(0, true, "eDP-1")];
        let err = resolve_monitor_index(Some(1), &monitors)
            .unwrap_err()
            .to_string();
        assert!(err.contains("out of range"), "{err}");
        assert!(resolve_monitor_index(Some(0), &[]).is_err());
    }

    #[test]
    fn display_line_marks_primary_and_builtin() {
        let m = info(2, true, "eDP-1");
        let line = m.display_line();
        assert!(
            line.starts_with("[2*] eDP-1: 1920x1080 at (0, 0) scale 1x "),
            "{line}"
        );
        assert!(line.contains("(primary)"), "{line}");
    }

    #[test]
    fn crop_rgba_extracts_region() {
        let mut img = RgbaImage::new(8, 6);
        for y in 0..6 {
            for x in 0..8 {
                img.put_pixel(x, y, Rgba([x as u8, y as u8, 7, 255]));
            }
        }
        let out = crop_rgba(&img, Rect::new(2, 1, 3, 4)).unwrap();
        assert_eq!(out.dimensions(), (3, 4));
        assert_eq!(*out.get_pixel(0, 0), Rgba([2, 1, 7, 255]));
        assert_eq!(*out.get_pixel(2, 3), Rgba([4, 4, 7, 255]));
    }

    #[test]
    fn crop_rgba_clamps_at_edges_and_rejects_bad_origin() {
        let img = RgbaImage::new(4, 4);
        let out = crop_rgba(&img, Rect::new(3, 3, 10, 10)).unwrap();
        assert_eq!(out.dimensions(), (1, 1));
        assert!(crop_rgba(&img, Rect::new(4, 0, 1, 1)).is_err());
        assert!(crop_rgba(&img, Rect::new(0, 0, 0, 1)).is_err());
    }
}
