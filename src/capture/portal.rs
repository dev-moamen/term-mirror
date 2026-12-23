//! Fallback screen capture through the XDG desktop portal's Screenshot API.
//!
//! GNOME Wayland (and some other compositors) refuse direct compositor
//! screenshot D-Bus calls from unprivileged clients, but expose
//! `org.freedesktop.portal.Screenshot`. `xcap` already tries that portal, and
//! this module provides a direct portal client for sessions where `xcap`'s
//! Wayland path cannot complete:
//!
//! * It builds its own session-bus connection and authenticates with the uid
//!   the bus daemon sees for this process (translated through
//!   `/proc/self/uid_map`), which matters inside user namespaces/containers
//!   where `geteuid()` differs from the outer uid the bus compares against.
//! * It requests one non-interactive screenshot at a time, decodes the PNG the
//!   portal wrote, removes that temporary file, then crops the requested
//!   monitor (and optional `--region`) in software.
//!
//! Each frame is a fresh portal request, so frame rate is bounded by how fast
//! the portal/compositor produces a screenshot (typically a few frames per
//! second).

use std::fs;
use std::path::PathBuf;

use anyhow::{Context, Result, anyhow, bail};
use image::RgbaImage;

use crate::capture::CaptureSource;
use crate::capture::xcap_source::{list_monitors, resolve_monitor_index};
use crate::geometry::Rect;

/// Screen capture backed by `org.freedesktop.portal.Screenshot`.
pub struct PortalSource {
    conn: zbus::Connection,
    /// Origin of the selected monitor inside the full-desktop screenshot.
    crop_x: u32,
    crop_y: u32,
    crop_w: u32,
    crop_h: u32,
    region: Option<Rect>,
    out_w: u32,
    out_h: u32,
    description: String,
}

impl PortalSource {
    /// Open the selected monitor (primary when `monitor_index` is `None`).
    ///
    /// This connects to the session bus but does not take a screenshot yet;
    /// call [`CaptureSource::capture`] once to verify the portal works.
    pub fn open(monitor_index: Option<usize>, region: Option<Rect>) -> Result<Self> {
        let monitors = list_monitors()?;
        let idx = resolve_monitor_index(monitor_index, &monitors)?;
        let info = monitors[idx].clone();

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

        // A full-desktop portal screenshot covers the bounding box of every
        // monitor, whose origin can be negative on multi-monitor layouts.
        let origin_x = monitors.iter().map(|m| m.x).min().unwrap_or(0);
        let origin_y = monitors.iter().map(|m| m.y).min().unwrap_or(0);
        let crop_x = info.x - origin_x;
        let crop_y = info.y - origin_y;

        let uid = dbus_auth_uid();
        let conn = pollster::block_on(async {
            zbus::connection::Builder::session()
                .user_id(uid)
                .build()
                .await
        })
        .context("connect to the D-Bus session bus")?;

        let description = format!(
            "xdg-desktop-portal screenshot monitor [{}] {} {}x{}{}",
            idx,
            info.name,
            mw,
            mh,
            region
                .map(|r| format!(" region {}x{}+{}+{}", r.w, r.h, r.x, r.y))
                .unwrap_or_default()
        );
        Ok(Self {
            conn,
            crop_x: crop_x.max(0) as u32,
            crop_y: crop_y.max(0) as u32,
            crop_w: mw,
            crop_h: mh,
            region,
            out_w,
            out_h,
            description,
        })
    }

    async fn request_screenshot_path(conn: &zbus::Connection) -> Result<PathBuf> {
        let response = ashpd::desktop::screenshot::Screenshot::request()
            .interactive(false)
            .connection(Some(conn.clone()))
            .send()
            .await
            .map_err(|e| anyhow!("portal Screenshot request failed: {e}"))?
            .response()
            .map_err(|e| anyhow!("portal Screenshot was refused: {e}"))?;
        uri_to_path(response.uri().as_str())
    }
}

impl CaptureSource for PortalSource {
    fn capture(&mut self) -> Result<RgbaImage> {
        let path = pollster::block_on(Self::request_screenshot_path(&self.conn))?;
        let decoded = image::open(&path)
            .with_context(|| format!("decode portal screenshot {}", path.display()))
            .map(|img| img.to_rgba8());
        // The portal saves every screenshot into the user's Pictures folder;
        // remove it as soon as it has been decoded so streaming does not leave
        // a growing pile of screenshots behind.
        let _ = fs::remove_file(&path);
        let desktop = decoded?;
        let monitor = crop_monitor(&desktop, self.crop_x, self.crop_y, self.crop_w, self.crop_h)?;
        match self.region {
            Some(region) => crop_rgba(&monitor, region),
            None => Ok(monitor),
        }
    }

    fn dimensions(&self) -> (u32, u32) {
        (self.out_w, self.out_h)
    }

    fn describe(&self) -> String {
        self.description.clone()
    }
}

/// The uid to claim in the D-Bus `EXTERNAL` authentication handshake.
///
/// The bus daemon validates the claimed uid against the kernel peer
/// credentials it sees, which are expressed in its own (outer) user namespace.
/// Inside a user namespace `geteuid()` can differ from that outer uid, so map
/// our effective uid through `/proc/self/uid_map`; when the map is unavailable
/// or does not cover our uid, fall back to `geteuid()`.
fn dbus_auth_uid() -> u32 {
    let euid = unsafe { libc::geteuid() };
    fs::read_to_string("/proc/self/uid_map")
        .ok()
        .and_then(|map| parse_uid_map_outer(&map, euid))
        .unwrap_or(euid)
}

/// Map an inner uid to the parent-namespace uid using `/proc/self/uid_map`
/// contents (`<inside> <outside> <length>` per line).
fn parse_uid_map_outer(map: &str, inner: u32) -> Option<u32> {
    let inner = u64::from(inner);
    for line in map.lines() {
        let mut fields = line.split_whitespace();
        let inside: u64 = fields.next()?.parse().ok()?;
        let outside: u64 = fields.next()?.parse().ok()?;
        let len: u64 = fields.next()?.parse().ok()?;
        if len > 0 && inner >= inside && inner - inside < len {
            return u32::try_from(outside + (inner - inside)).ok();
        }
    }
    None
}

/// Convert the `file://` URI returned by the portal into a local path.
fn uri_to_path(uri: &str) -> Result<PathBuf> {
    let rest = uri
        .strip_prefix("file://")
        .ok_or_else(|| anyhow!("portal returned a non-file screenshot URI: {uri}"))?;
    let path = rest.strip_prefix("localhost").unwrap_or(rest);
    if !path.starts_with('/') {
        bail!("unsupported file URI from portal: {uri}");
    }
    let bytes = percent_decode(path)?;
    #[cfg(unix)]
    {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt;
        Ok(PathBuf::from(OsString::from_vec(bytes)))
    }
    #[cfg(not(unix))]
    {
        Ok(PathBuf::from(String::from_utf8_lossy(&bytes).into_owned()))
    }
}

fn percent_decode(s: &str) -> Result<Vec<u8>> {
    fn hex(b: u8) -> Option<u8> {
        match b {
            b'0'..=b'9' => Some(b - b'0'),
            b'a'..=b'f' => Some(b - b'a' + 10),
            b'A'..=b'F' => Some(b - b'A' + 10),
            _ => None,
        }
    }
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                bail!("truncated percent escape in portal URI path");
            }
            let hi = hex(bytes[i + 1]).ok_or_else(|| anyhow!("invalid percent escape in URI"))?;
            let lo = hex(bytes[i + 2]).ok_or_else(|| anyhow!("invalid percent escape in URI"))?;
            out.push((hi << 4) | lo);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    Ok(out)
}

/// Crop the selected monitor rectangle out of the full-desktop screenshot.
fn crop_monitor(img: &RgbaImage, x: u32, y: u32, w: u32, h: u32) -> Result<RgbaImage> {
    let (iw, ih) = img.dimensions();
    if w == 0 || h == 0 {
        bail!("empty monitor rectangle");
    }
    if x >= iw || y >= ih {
        bail!("monitor origin ({x}, {y}) lies outside the portal screenshot ({iw}x{ih})");
    }
    let cw = w.min(iw - x);
    let ch = h.min(ih - y);
    Ok(image::imageops::crop_imm(img, x, y, cw, ch).to_image())
}

/// Crop a `--region` rectangle out of the monitor image (same clamping rules
/// as the `xcap` capture path).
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
    Ok(image::imageops::crop_imm(img, region.x, region.y, rw, rh).to_image())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_uid_map_mapping_for_parent_namespace() {
        // Typical nested namespace: euid 0 inside maps to outer uid 1000.
        assert_eq!(
            parse_uid_map_outer("         0       1000          1\n", 0),
            Some(1000)
        );
        // Identity map: every uid maps to itself.
        assert_eq!(
            parse_uid_map_outer("         0          0 4294967295\n", 1000),
            Some(1000)
        );
        // Multi-line map.
        let map = "0 100000 65536\n65536 200000 65536\n";
        assert_eq!(
            parse_uid_map_outer(map, 70000),
            Some(200000 + 70000 - 65536)
        );
        assert_eq!(parse_uid_map_outer(map, 1000000), None);
        assert_eq!(parse_uid_map_outer("", 0), None);
        assert_eq!(parse_uid_map_outer("garbage", 0), None);
    }

    #[test]
    fn uri_to_path_decodes_file_uris() {
        assert_eq!(
            uri_to_path("file:///tmp/Screenshot.png").unwrap(),
            PathBuf::from("/tmp/Screenshot.png")
        );
        assert_eq!(
            uri_to_path("file:///home/me/Pictures/Screenshot%20from%202026.png").unwrap(),
            PathBuf::from("/home/me/Pictures/Screenshot from 2026.png")
        );
        assert_eq!(
            uri_to_path("file://localhost/tmp/a%2Bb.png").unwrap(),
            PathBuf::from("/tmp/a+b.png")
        );
        assert!(uri_to_path("https://example.com/x.png").is_err());
        assert!(uri_to_path("file://relative.png").is_err());
        assert!(uri_to_path("file:///tmp/bad%2.png").is_err());
        assert!(uri_to_path("file:///tmp/bad%zz.png").is_err());
    }

    #[test]
    fn crop_monitor_extracts_selected_screen_from_desktop() {
        let mut desktop = RgbaImage::new(10, 4);
        for y in 0..4 {
            for x in 0..10 {
                desktop.put_pixel(x, y, image::Rgba([x as u8, y as u8, 0, 255]));
            }
        }
        let right = crop_monitor(&desktop, 4, 0, 6, 4).unwrap();
        assert_eq!(right.dimensions(), (6, 4));
        assert_eq!(*right.get_pixel(0, 0), image::Rgba([4, 0, 0, 255]));
        let clipped = crop_monitor(&desktop, 8, 2, 6, 6).unwrap();
        assert_eq!(clipped.dimensions(), (2, 2));
        assert!(crop_monitor(&desktop, 10, 0, 1, 1).is_err());
        assert!(crop_monitor(&desktop, 0, 0, 0, 1).is_err());
    }
}
