//! Screen capture abstraction.
//!
//! The live path uses `xcap` behind the [`CaptureSource`] trait so the rest of
//! the program never depends on a display server; on Linux a failing `xcap`
//! capture falls back to the xdg-desktop-portal Screenshot source in
//! [`portal`]. The synthetic source provides deterministic, animated,
//! headless frames for tests, `--synthetic` and `--dry-run-frames`.

use anyhow::{Result, bail};
use image::RgbaImage;

use crate::capture::xcap_source::XcapSource;
use crate::geometry::Rect;

#[cfg(target_os = "linux")]
pub mod portal;
pub mod synthetic;
pub mod xcap_source;

/// A source of RGBA frames.
pub trait CaptureSource {
    /// Capture the next frame. The returned buffer always has dimensions
    /// `self.dimensions()`.
    fn capture(&mut self) -> Result<RgbaImage>;

    /// Pixel dimensions of every frame returned by [`CaptureSource::capture`].
    fn dimensions(&self) -> (u32, u32);

    /// Short human-readable description for diagnostics.
    fn describe(&self) -> String;
}

/// Open the live screen capture source.
///
/// `xcap` is tried first with a single probe capture; on Linux, if it cannot
/// capture (for example GNOME Wayland sessions where only the desktop portal
/// is usable), the xdg-desktop-portal Screenshot source is tried before
/// giving up with both errors.
pub fn open_live_source(
    monitor_index: Option<usize>,
    region: Option<Rect>,
) -> Result<Box<dyn CaptureSource>> {
    let attempt_xcap = || -> Result<Box<dyn CaptureSource>> {
        let mut src = XcapSource::open(monitor_index, region)?;
        src.capture()?;
        Ok(Box::new(src))
    };
    let xcap_err = match attempt_xcap() {
        Ok(src) => return Ok(src),
        Err(e) => e,
    };

    #[cfg(target_os = "linux")]
    {
        let attempt_portal = || -> Result<Box<dyn CaptureSource>> {
            let mut src = portal::PortalSource::open(monitor_index, region)?;
            src.capture()?;
            Ok(Box::new(src))
        };
        match attempt_portal() {
            Ok(src) => Ok(src),
            Err(portal_err) => bail!(
                "xcap capture failed: {xcap_err:#}; xdg-desktop-portal screenshot fallback failed: {portal_err:#}"
            ),
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        Err(xcap_err)
    }
}
