//! Kitty graphics protocol wire encoding (direct transmission only).
//!
//! Contract enforced by this module:
//! * `t=d` (direct transmission) only — never file/temp-file/shared-memory.
//! * `q=2` on every streaming image command so the terminal stays silent.
//! * Base64 is encoded first, then split into chunks of at most 4096 bytes;
//!   every non-final chunk is a multiple of 4 bytes long.
//! * Control keys only appear on the first chunk; continuation chunks only
//!   carry `m=1` (more) or `m=0` (final).
//! * A single fixed image id (`i=1`) and placement id (`p=1`) are reused.
//!   Because the protocol requires existing images and their placements to be
//!   deleted before image data is re-transmitted for the same id, every full
//!   frame first deletes image 1 (`a=d,d=I,i=1,q=2`) inside the same
//!   synchronized update and then sends `a=T,...,i=1,p=1`. Without that,
//!   terminals that follow the letter of the spec can append a new placement
//!   per frame (frames stack on screen instead of replacing each other).
//!   Delta frames overwrite a dirty rectangle of the root frame with
//!   `a=f,i=1,r=1,X=1,x=..,y=..` once the terminal has confirmed support.
//! * Frames are framed in synchronized-output markers (`?2026h`/`?2026l`),
//!   never nested, and those markers are never wrapped in tmux passthrough.

use base64::{Engine as _, engine::general_purpose::STANDARD};

use crate::codec::Codec;
use crate::geometry::{Rect, Size};
use crate::protocol::tmux::wrap_tmux_dcs;

/// Maximum base64 characters per APC chunk (must be a multiple of 4).
pub const CHUNK_SIZE: usize = 4096;
/// Fixed Kitty image id reused for every frame so the terminal cannot leak.
pub const IMAGE_ID: u32 = 1;
/// Fixed Kitty placement id, so a re-placement always replaces the same
/// placement rather than adding another one alongside it.
pub const PLACEMENT_ID: u32 = 1;

/// Delete image id 1 and its placement *before* re-transmitting new frame
/// data for that id. The protocol requires the old image and all its
/// placements to be removed before data is re-transmitted for the same id;
/// doing it explicitly makes streaming work on both Kitty (which would also
/// accept a bare re-transmit) and strict terminal implementations (which
/// would otherwise stack a new placement every frame). `q=2` keeps it silent.
pub const DELETE_IMAGE_APC: &[u8] = b"\x1b_Ga=d,d=I,i=1,q=2\x1b\\";

/// Feature query for animation-frame overwrite composition. It is sent before
/// DA1 so a confirmation can be attributed to it; `q` is left at the default
/// because we need the reply. Note that streaming image commands always use
/// `q=2`, but this query intentionally does not.
pub const FEATURE_QUERY: &[u8] = b"\x1b_Ga=q,i=31,e=f,r=1,X=1\x1b\\";

/// Synchronized output markers (not wrapped in tmux passthrough).
pub const SYNC_BEGIN: &[u8] = b"\x1b[?2026h";
pub const SYNC_END: &[u8] = b"\x1b[?2026l";
/// Cursor home: placement always happens at the top-left cell.
pub const CURSOR_HOME: &[u8] = b"\x1b[H";
/// Enter alternate screen, hide cursor, clear once, home cursor.
pub const INIT_SEQUENCE: &[u8] = b"\x1b[?1049h\x1b[?25l\x1b[2J\x1b[H";
/// Cleanup tail emitted after deleting uploaded images.
pub const CLEANUP_TAIL: &[u8] = b"\x1b[?2026l\x1b[0m\x1b[?25h\x1b[?1049l";
/// Delete every image stored by the terminal (`d=a`), silently (`q=2`).
pub const DELETE_ALL_APC: &[u8] = b"\x1b_Ga=d,d=a,q=2\x1b\\";

/// Whether a frame is a full placement or a dirty-rectangle frame overwrite.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameKind {
    /// `a=T` — transmit a complete frame and place/replace image id 1.
    Full,
    /// `a=f` with `r=1,X=1` — overwrite a rectangle of image 1's root frame.
    Delta(Rect),
}

/// Everything needed to serialize one frame.
#[derive(Debug, Clone, Copy)]
pub struct FrameEncoding<'a> {
    pub codec: Codec,
    /// Full frame dimensions in pixels.
    pub image_size: Size,
    /// Placement width in terminal cells (`c=`).
    pub cols: u32,
    /// Placement height in terminal cells (`r=`).
    pub rows: u32,
    pub kind: FrameKind,
    /// Encoded payload (zlib stream or PNG bytes) for the full frame or the
    /// dirty rectangle, depending on `kind`.
    pub payload: &'a [u8],
}

impl<'a> FrameEncoding<'a> {
    /// Control keys for the first chunk (without `m`). The first chunk gets
    /// `,m=1` or `,m=0` appended by [`frame_apcs`].
    pub fn control_keys(&self) -> String {
        match (self.kind, self.codec) {
            (FrameKind::Full, Codec::ZlibRgb) => format!(
                "a=T,t=d,i={IMAGE_ID},p={PLACEMENT_ID},q=2,f=24,o=z,s={},v={},c={},r={}",
                self.image_size.w, self.image_size.h, self.cols, self.rows
            ),
            (FrameKind::Full, Codec::Png) => format!(
                "a=T,t=d,i={IMAGE_ID},p={PLACEMENT_ID},q=2,f=100,c={},r={}",
                self.cols, self.rows
            ),
            (FrameKind::Delta(rect), Codec::ZlibRgb) => format!(
                "a=f,t=d,i={IMAGE_ID},r=1,X=1,q=2,f=24,o=z,x={},y={},s={},v={}",
                rect.x, rect.y, rect.w, rect.h
            ),
            (FrameKind::Delta(rect), Codec::Png) => format!(
                "a=f,t=d,i={IMAGE_ID},r=1,X=1,q=2,f=100,x={},y={}",
                rect.x, rect.y
            ),
        }
    }
}

/// Base64-encode `payload`, then split into chunks of at most [`CHUNK_SIZE`]
/// characters. Non-final chunks are always exactly [`CHUNK_SIZE`] bytes (a
/// multiple of 4); the final chunk may be shorter. An empty payload produces
/// one empty chunk so a single final APC is still emitted.
pub fn base64_chunks(payload: &[u8]) -> Vec<String> {
    let encoded = STANDARD.encode(payload);
    if encoded.is_empty() {
        return vec![String::new()];
    }
    encoded
        .as_bytes()
        .chunks(CHUNK_SIZE)
        .map(|chunk| String::from_utf8(chunk.to_vec()).expect("base64 is ASCII"))
        .collect()
}

/// Build the raw (unwrapped) APC sequences for a frame.
///
/// First chunk: `ESC _ G <control>,m=<1|0> ; <base64> ESC \`
/// Later chunks: `ESC _ G m=<1|0> ; <base64> ESC \`
pub fn frame_apcs(enc: &FrameEncoding) -> Vec<Vec<u8>> {
    let chunks = base64_chunks(enc.payload);
    let total = chunks.len();
    let control = enc.control_keys();
    let mut apcs = Vec::with_capacity(total);
    for (idx, chunk) in chunks.iter().enumerate() {
        let m = if idx + 1 == total { 0 } else { 1 };
        let mut apc = Vec::with_capacity(chunk.len() + control.len() + 16);
        apc.extend_from_slice(b"\x1b_G");
        if idx == 0 {
            apc.extend_from_slice(control.as_bytes());
            apc.push(b',');
        }
        apc.extend_from_slice(format!("m={m}").as_bytes());
        apc.push(b';');
        apc.extend_from_slice(chunk.as_bytes());
        apc.extend_from_slice(b"\x1b\\");
        apcs.push(apc);
    }
    apcs
}

/// Serialize a complete frame for the wire, ready to be written in one go.
///
/// Full frames first delete the previous image/placement and move the cursor
/// to the top-left cell (`ESC [ H`) before the new placement APC, instead of
/// relying on the optional `C=1` cursor policy. Deleting first is what makes
/// full frames *replace* the displayed frame instead of stacking new
/// placements over the old one in strict terminals. Every complete frame is
/// wrapped in one synchronized-output pair, so the deletion and the new
/// placement are committed atomically; the markers are emitted raw (never
/// inside tmux DCS passthrough). Delta frames only overwrite a rectangle of
/// the existing image and need neither the delete nor the cursor home.
pub fn render_frame(enc: &FrameEncoding, tmux: bool) -> Vec<u8> {
    let apcs = frame_apcs(enc);
    let mut out = Vec::with_capacity(apcs.iter().map(|a| a.len() + 16).sum::<usize>() + 64);
    out.extend_from_slice(SYNC_BEGIN);
    if matches!(enc.kind, FrameKind::Full) {
        if tmux {
            out.extend_from_slice(&wrap_tmux_dcs(DELETE_IMAGE_APC));
        } else {
            out.extend_from_slice(DELETE_IMAGE_APC);
        }
        out.extend_from_slice(CURSOR_HOME);
    }
    for apc in &apcs {
        if tmux {
            out.extend_from_slice(&wrap_tmux_dcs(apc));
        } else {
            out.extend_from_slice(apc);
        }
    }
    out.extend_from_slice(SYNC_END);
    out
}

/// The startup feature-probe byte stream: graphics feature query, then DA1
/// (`CSI c`), then a text-area pixel size query (`CSI 14 t`). Only the Kitty
/// APC is wrapped in tmux passthrough when active; DA1 and CSI 14 t are
/// ordinary terminal queries that tmux itself understands.
pub fn probe_sequence(tmux: bool) -> Vec<u8> {
    let mut out = Vec::new();
    if tmux {
        out.extend_from_slice(&wrap_tmux_dcs(FEATURE_QUERY));
    } else {
        out.extend_from_slice(FEATURE_QUERY);
    }
    out.extend_from_slice(b"\x1b[c\x1b[14t");
    out
}

/// Delete all uploaded images, wrapped in tmux passthrough when active.
pub fn delete_all_images(tmux: bool) -> Vec<u8> {
    if tmux {
        wrap_tmux_dcs(DELETE_ALL_APC)
    } else {
        DELETE_ALL_APC.to_vec()
    }
}

/// Complete teardown escape sequence: delete uploaded images (tmux-wrapped
/// when active), end synchronized output, reset attributes, show cursor and
/// leave the alternate screen.
pub fn cleanup_sequence(tmux: bool) -> Vec<u8> {
    let mut out = delete_all_images(tmux);
    out.extend_from_slice(CLEANUP_TAIL);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn parse_apc(apc: &[u8]) -> (String, String) {
        assert!(
            apc.starts_with(b"\x1b_G"),
            "not an APC: {:?}",
            String::from_utf8_lossy(apc)
        );
        assert!(apc.ends_with(b"\x1b\\"), "APC not terminated");
        let body = &apc[3..apc.len() - 2];
        let semi = body.iter().position(|&b| b == b';').expect("missing ;");
        (
            String::from_utf8(body[..semi].to_vec()).unwrap(),
            String::from_utf8(body[semi + 1..].to_vec()).unwrap(),
        )
    }

    fn parse_control(control: &str) -> HashMap<String, String> {
        control
            .split(',')
            .filter(|p| !p.is_empty())
            .map(|p| {
                let (k, v) = p.split_once('=').expect("control key missing =");
                (k.to_string(), v.to_string())
            })
            .collect()
    }

    fn pattern(len: usize) -> Vec<u8> {
        (0..len).map(|i| ((i * 37 + 11) % 251) as u8).collect()
    }

    fn unwrap_one_tmux(wrapped: &[u8]) -> Vec<u8> {
        const PREFIX: &[u8] = b"\x1bPtmux;";
        assert!(wrapped.starts_with(PREFIX));
        assert!(wrapped.ends_with(b"\x1b\\"));
        let inner = &wrapped[PREFIX.len()..wrapped.len() - 2];
        let mut out = Vec::new();
        let mut i = 0;
        while i < inner.len() {
            if inner[i] == 0x1b {
                assert_eq!(inner[i + 1], 0x1b, "lone ESC inside tmux passthrough");
                out.push(0x1b);
                i += 2;
            } else {
                out.push(inner[i]);
                i += 1;
            }
        }
        out
    }

    /// Split a stream of concatenated tmux-wrapped DCS payloads back into
    /// their unwrapped inner sequences.
    fn unwrap_tmux_stream(stream: &[u8]) -> Vec<Vec<u8>> {
        const PREFIX: &[u8] = b"\x1bPtmux;";
        let mut out = Vec::new();
        let mut i = 0;
        while i < stream.len() {
            if stream[i..].starts_with(PREFIX) {
                let mut j = i + PREFIX.len();
                let mut inner = Vec::new();
                while j < stream.len() {
                    if stream[j] == 0x1b {
                        if stream.get(j + 1) == Some(&0x1b) {
                            inner.push(0x1b);
                            j += 2;
                        } else if stream.get(j + 1) == Some(&b'\\') {
                            j += 2;
                            break;
                        } else {
                            inner.push(0x1b);
                            j += 1;
                        }
                    } else {
                        inner.push(stream[j]);
                        j += 1;
                    }
                }
                out.push(inner);
                i = j;
            } else {
                i += 1;
            }
        }
        out
    }

    #[test]
    fn base64_chunks_respect_limits_and_multiples_of_four() {
        let payload = pattern(10_000);
        let chunks = base64_chunks(&payload);
        // ceil(10000/3)*4 = 13336 chars -> 4096 + 4096 + 4096 + 1048
        assert_eq!(chunks.len(), 4);
        for (i, c) in chunks.iter().enumerate() {
            assert!(c.len() <= CHUNK_SIZE, "chunk {i} too large: {}", c.len());
            if i + 1 < chunks.len() {
                assert_eq!(c.len() % 4, 0, "non-final chunk {i} not multiple of 4");
                assert_eq!(c.len(), CHUNK_SIZE);
            }
        }
        assert!(chunks.iter().all(|c| c.len() % 4 == 0));
        let joined: String = chunks.concat();
        assert_eq!(joined, STANDARD.encode(&payload));
    }

    #[test]
    fn base64_chunks_handles_exact_chunk_boundary_and_empty_payload() {
        // 3072 raw bytes -> 4096 base64 chars -> exactly one chunk, no trailing empty chunk
        let chunks = base64_chunks(&pattern(3072));
        assert_eq!(chunks.len(), 1);
        assert_eq!(chunks[0].len(), 4096);
        // empty payload -> one empty final chunk
        let chunks = base64_chunks(&[]);
        assert_eq!(chunks, vec![String::new()]);
    }

    #[test]
    fn chunk_apcs_put_controls_only_on_first_chunk() {
        let payload = pattern(9000); // 12000 base64 chars -> 4096, 4096, 3808
        let enc = FrameEncoding {
            codec: Codec::ZlibRgb,
            image_size: Size::new(640, 360),
            cols: 64,
            rows: 18,
            kind: FrameKind::Full,
            payload: &payload,
        };
        let apcs = frame_apcs(&enc);
        assert_eq!(apcs.len(), 3);

        let mut decoded_b64 = String::new();
        let mut sizes = Vec::new();
        for (idx, apc) in apcs.iter().enumerate() {
            let (control, data) = parse_apc(apc);
            sizes.push(data.len());
            assert!(data.len() <= CHUNK_SIZE);
            decoded_b64.push_str(&data);
            if idx == 0 {
                let map = parse_control(&control);
                assert_eq!(map.get("a").map(String::as_str), Some("T"));
                assert_eq!(map.get("t").map(String::as_str), Some("d"));
                assert_eq!(map.get("i").map(String::as_str), Some("1"));
                assert_eq!(map.get("p").map(String::as_str), Some("1"));
                assert_eq!(map.get("q").map(String::as_str), Some("2"));
                assert_eq!(map.get("f").map(String::as_str), Some("24"));
                assert_eq!(map.get("o").map(String::as_str), Some("z"));
                assert_eq!(map.get("s").map(String::as_str), Some("640"));
                assert_eq!(map.get("v").map(String::as_str), Some("360"));
                assert_eq!(map.get("c").map(String::as_str), Some("64"));
                assert_eq!(map.get("r").map(String::as_str), Some("18"));
                assert_eq!(map.get("m").map(String::as_str), Some("1"));
            } else {
                // continuation chunks carry ONLY m=1/m=0
                let map = parse_control(&control);
                assert_eq!(map.len(), 1, "unexpected keys on chunk {idx}: {control}");
                assert!(map.contains_key("m"));
                let expected_m = if idx + 1 == apcs.len() { "0" } else { "1" };
                assert_eq!(map.get("m").map(String::as_str), Some(expected_m));
                assert_eq!(control, format!("m={expected_m}"));
            }
        }
        assert_eq!(sizes, vec![4096, 4096, 3808]);
        assert!(sizes[..2].iter().all(|s| s % 4 == 0));
        let decoded = STANDARD.decode(&decoded_b64).unwrap();
        assert_eq!(decoded, payload);
    }

    #[test]
    fn single_chunk_has_m0_and_never_uses_file_transmission() {
        let payload = pattern(100);
        let enc = FrameEncoding {
            codec: Codec::ZlibRgb,
            image_size: Size::new(32, 16),
            cols: 4,
            rows: 1,
            kind: FrameKind::Full,
            payload: &payload,
        };
        let apcs = frame_apcs(&enc);
        assert_eq!(apcs.len(), 1);
        let (control, _) = parse_apc(&apcs[0]);
        let map = parse_control(&control);
        assert_eq!(map.get("m").map(String::as_str), Some("0"));
        assert_eq!(map.get("t").map(String::as_str), Some("d"));
        // Never t=f / t=t / t=s
        assert!(!control.contains("t=f"));
        assert!(!control.contains("t=t"));
        assert!(!control.contains("t=s"));
        // No response-eliciting q values (q must be 2)
        assert_eq!(map.get("q").map(String::as_str), Some("2"));
    }

    #[test]
    fn full_png_header_omits_rgb_only_keys() {
        let payload = pattern(50);
        let enc = FrameEncoding {
            codec: Codec::Png,
            image_size: Size::new(800, 450),
            cols: 80,
            rows: 23,
            kind: FrameKind::Full,
            payload: &payload,
        };
        let (control, _) = parse_apc(&frame_apcs(&enc)[0]);
        let map = parse_control(&control);
        assert_eq!(map.get("a").map(String::as_str), Some("T"));
        assert_eq!(map.get("i").map(String::as_str), Some("1"));
        assert_eq!(map.get("p").map(String::as_str), Some("1"));
        assert_eq!(map.get("f").map(String::as_str), Some("100"));
        assert_eq!(map.get("c").map(String::as_str), Some("80"));
        assert_eq!(map.get("r").map(String::as_str), Some("23"));
        assert!(!map.contains_key("o"), "PNG must not request o=z");
        assert!(
            !map.contains_key("s"),
            "PNG dimensions come from the header"
        );
        assert!(!map.contains_key("v"));
        assert!(
            !map.contains_key("S"),
            "S only needed when combining PNG with o=z"
        );
    }

    #[test]
    fn delta_zlib_header_carries_dirty_rect_and_overwrite_flags() {
        let payload = pattern(50);
        let rect = Rect::new(12, 34, 200, 100);
        let enc = FrameEncoding {
            codec: Codec::ZlibRgb,
            image_size: Size::new(800, 450),
            cols: 80,
            rows: 23,
            kind: FrameKind::Delta(rect),
            payload: &payload,
        };
        let (control, _) = parse_apc(&frame_apcs(&enc)[0]);
        let map = parse_control(&control);
        assert_eq!(map.get("a").map(String::as_str), Some("f"));
        assert_eq!(map.get("t").map(String::as_str), Some("d"));
        assert_eq!(map.get("i").map(String::as_str), Some("1"));
        assert_eq!(map.get("r").map(String::as_str), Some("1"));
        assert_eq!(map.get("X").map(String::as_str), Some("1"));
        assert_eq!(map.get("q").map(String::as_str), Some("2"));
        assert_eq!(map.get("f").map(String::as_str), Some("24"));
        assert_eq!(map.get("o").map(String::as_str), Some("z"));
        assert_eq!(map.get("x").map(String::as_str), Some("12"));
        assert_eq!(map.get("y").map(String::as_str), Some("34"));
        assert_eq!(map.get("s").map(String::as_str), Some("200"));
        assert_eq!(map.get("v").map(String::as_str), Some("100"));
        // Delta frames are not placements: no c/r placement keys
        assert!(!map.contains_key("c"));
    }

    #[test]
    fn delta_png_header_carries_offset_but_not_size() {
        let payload = pattern(50);
        let rect = Rect::new(5, 6, 70, 80);
        let enc = FrameEncoding {
            codec: Codec::Png,
            image_size: Size::new(800, 450),
            cols: 80,
            rows: 23,
            kind: FrameKind::Delta(rect),
            payload: &payload,
        };
        let (control, _) = parse_apc(&frame_apcs(&enc)[0]);
        let map = parse_control(&control);
        assert_eq!(map.get("a").map(String::as_str), Some("f"));
        assert_eq!(map.get("f").map(String::as_str), Some("100"));
        assert_eq!(map.get("r").map(String::as_str), Some("1"));
        assert_eq!(map.get("X").map(String::as_str), Some("1"));
        assert_eq!(map.get("x").map(String::as_str), Some("5"));
        assert_eq!(map.get("y").map(String::as_str), Some("6"));
        assert!(!map.contains_key("o"));
        assert!(!map.contains_key("s"));
        assert!(!map.contains_key("v"));
    }

    #[test]
    fn render_full_frame_uses_sync_markers_and_cursor_home() {
        let payload = pattern(64);
        let enc = FrameEncoding {
            codec: Codec::ZlibRgb,
            image_size: Size::new(64, 36),
            cols: 8,
            rows: 2,
            kind: FrameKind::Full,
            payload: &payload,
        };
        let bytes = render_frame(&enc, false);
        // Sync begin, delete old placement, home cursor, then transmit/place.
        assert!(bytes.starts_with(b"\x1b[?2026h"));
        assert!(bytes[8..].starts_with(DELETE_IMAGE_APC));
        let after_delete = &bytes[8 + DELETE_IMAGE_APC.len()..];
        assert!(after_delete.starts_with(b"\x1b[H\x1b_G"));
        assert!(bytes.ends_with(b"\x1b[?2026l"));
        assert_eq!(bytes.windows(8).filter(|w| *w == b"\x1b[?2026h").count(), 1);
        assert_eq!(bytes.windows(8).filter(|w| *w == b"\x1b[?2026l").count(), 1);
        assert!(!bytes.windows(2).any(|w| w == b"\x1bP"));
        // must not rely on C=1 cursor policy
        assert!(!bytes.windows(3).any(|w| w == b"C=1"));
    }

    #[test]
    fn full_frame_deletes_existing_image_before_retransmitting() {
        // DELETE_IMAGE_APC targets image 1, frees its data (uppercase I) and
        // is silent, with no payload section.
        assert_eq!(DELETE_IMAGE_APC, b"\x1b_Ga=d,d=I,i=1,q=2\x1b\\");
        let body = &DELETE_IMAGE_APC[3..DELETE_IMAGE_APC.len() - 2];
        assert!(!body.contains(&b';'), "delete APC must not carry payload");
        let del_map = parse_control(std::str::from_utf8(body).unwrap());
        assert_eq!(del_map.get("a").map(String::as_str), Some("d"));
        assert_eq!(del_map.get("d").map(String::as_str), Some("I"));
        assert_eq!(del_map.get("i").map(String::as_str), Some("1"));
        assert_eq!(del_map.get("q").map(String::as_str), Some("2"));

        let payload = pattern(128);
        for codec in [Codec::ZlibRgb, Codec::Png] {
            let enc = FrameEncoding {
                codec,
                image_size: Size::new(64, 36),
                cols: 8,
                rows: 2,
                kind: FrameKind::Full,
                payload: &payload,
            };
            let bytes = render_frame(&enc, false);
            let del_pos = bytes
                .windows(DELETE_IMAGE_APC.len())
                .position(|w| w == DELETE_IMAGE_APC)
                .expect("full frame must delete the old image first");
            let home_pos = bytes
                .windows(3)
                .position(|w| w == b"\x1b[H")
                .expect("full frame must home the cursor");
            let apc_pos = bytes
                .windows(6)
                .position(|w| w == b"\x1b_Ga=T")
                .expect("full frame must place the image");
            assert!(
                del_pos < home_pos && home_pos < apc_pos,
                "order must be delete -> cursor home -> place"
            );

            // The transmit/place APC reuses image id 1 and a fixed placement
            // id so strict terminals replace instead of stacking placements.
            let first = &frame_apcs(&enc)[0];
            let (control, _) = parse_apc(first);
            let map = parse_control(&control);
            assert_eq!(map.get("a").map(String::as_str), Some("T"));
            assert_eq!(map.get("i").map(String::as_str), Some("1"));
            assert_eq!(map.get("p").map(String::as_str), Some("1"));
        }
    }

    #[test]
    fn render_delta_frame_has_no_cursor_home() {
        let payload = pattern(64);
        let enc = FrameEncoding {
            codec: Codec::Png,
            image_size: Size::new(64, 36),
            cols: 8,
            rows: 2,
            kind: FrameKind::Delta(Rect::new(1, 2, 3, 4)),
            payload: &payload,
        };
        let bytes = render_frame(&enc, false);
        assert!(bytes.starts_with(b"\x1b[?2026h\x1b_G"));
        assert!(!bytes.starts_with(b"\x1b[?2026h\x1b[H"));
        assert!(bytes.ends_with(b"\x1b[?2026l"));
        // Deltas overwrite the existing image in place; they must not delete it.
        assert!(
            !bytes
                .windows(DELETE_IMAGE_APC.len())
                .any(|w| w == DELETE_IMAGE_APC)
        );
        let first = &frame_apcs(&enc)[0];
        let (control, _) = parse_apc(first);
        let map = parse_control(&control);
        assert!(!map.contains_key("p"), "delta is not a placement");
    }

    #[test]
    fn render_frame_with_tmux_wraps_every_apc_but_not_sync_markers() {
        let payload = pattern(9000);
        let enc = FrameEncoding {
            codec: Codec::ZlibRgb,
            image_size: Size::new(320, 180),
            cols: 32,
            rows: 9,
            kind: FrameKind::Full,
            payload: &payload,
        };
        let raw = render_frame(&enc, false);
        let wrapped = render_frame(&enc, true);

        // Sync markers remain raw at the outer level, and the first thing
        // after sync-begin is the tmux-wrapped delete of the old placement.
        assert!(wrapped.starts_with(b"\x1b[?2026h\x1bPtmux;\x1b\x1b_G"));
        let wrapped_delete = wrap_tmux_dcs(DELETE_IMAGE_APC);
        assert!(wrapped[8..].starts_with(&wrapped_delete));
        assert!(wrapped[8 + wrapped_delete.len()..].starts_with(b"\x1b[H\x1bPtmux;"));
        assert!(wrapped.ends_with(b"\x1b[?2026l"));

        // One DCS wrapper per APC: the delete plus 3 payload chunks (9000
        // bytes -> 4096 + 4096 + 3808 base64 chars).
        let inner = unwrap_tmux_stream(&wrapped);
        let raw_apcs = frame_apcs(&enc);
        assert_eq!(inner.len(), 1 + raw_apcs.len());
        assert_eq!(inner[0], DELETE_IMAGE_APC);
        assert_eq!(inner[1..], raw_apcs[..]);
        assert_eq!(wrapped.windows(3).filter(|w| *w == b"\x1b_G").count(), 4);
        assert_eq!(
            wrapped.windows(4).filter(|w| *w == b"\x1b\x1b_G").count(),
            4
        );
        // No sync marker inside a tmux wrapper: DCS wrapper count matches APCs.
        assert_eq!(wrapped.windows(5).filter(|w| *w == b"tmux;").count(), 4);
        // Sync markers stay raw at the outer level.
        assert_eq!(
            wrapped.windows(8).filter(|w| *w == b"\x1b[?2026h").count(),
            1
        );
        assert_eq!(
            wrapped.windows(8).filter(|w| *w == b"\x1b[?2026l").count(),
            1
        );

        assert!(wrapped.len() > raw.len());
    }

    #[test]
    fn probe_sequence_orders_feature_query_da1_and_pixel_query() {
        let seq = probe_sequence(false);
        assert!(seq.starts_with(FEATURE_QUERY));
        let rest = &seq[FEATURE_QUERY.len()..];
        assert!(rest.starts_with(b"\x1b[c"));
        assert!(rest.ends_with(b"\x1b[14t"));
        // No q=2 on the feature query: the terminal must reply.
        assert!(!FEATURE_QUERY.windows(3).any(|w| w == b"q=2"));
        assert!(FEATURE_QUERY.windows(5).any(|w| w == b"a=q,i"));
        assert!(FEATURE_QUERY.windows(10).any(|w| w == b"e=f,r=1,X="));
    }

    #[test]
    fn probe_sequence_wraps_only_the_kitty_apc_in_tmux() {
        let seq = probe_sequence(true);
        assert!(seq.starts_with(b"\x1bPtmux;\x1b\x1b_G"));
        let wrapped_len = wrap_tmux_dcs(FEATURE_QUERY).len();
        assert_eq!(&seq[..wrapped_len], &wrap_tmux_dcs(FEATURE_QUERY)[..]);
        // DA1 and CSI 14 t are sent raw after the wrapped query.
        assert!(seq.ends_with(b"\x1b[c\x1b[14t"));
    }

    #[test]
    fn init_sequence_enters_alt_screen_hides_cursor_clears_once() {
        assert!(INIT_SEQUENCE.starts_with(b"\x1b[?1049h\x1b[?25l\x1b[2J"));
        assert_eq!(
            INIT_SEQUENCE
                .windows(4)
                .filter(|w| *w == b"\x1b[2J")
                .count(),
            1
        );
    }

    #[test]
    fn cleanup_sequence_deletes_images_and_restores_terminal() {
        let raw = cleanup_sequence(false);
        assert!(raw.starts_with(b"\x1b_Ga=d,d=a"));
        assert!(raw.ends_with(CLEANUP_TAIL));
        assert_eq!(&raw[..DELETE_ALL_APC.len()], DELETE_ALL_APC);
        // The cleanup tail itself must not contain a synchronized begin.
        assert!(!CLEANUP_TAIL.windows(8).any(|w| w == b"\x1b[?2026h"));

        let tmux = cleanup_sequence(true);
        // delete APC is tmux-wrapped: every inner ESC doubled
        let wrapped_delete = wrap_tmux_dcs(DELETE_ALL_APC);
        assert!(tmux.starts_with(&wrapped_delete));
        assert_eq!(&tmux[wrapped_delete.len()..], CLEANUP_TAIL);
        // the sync/cursor/alt-screen tail is emitted raw, never wrapped
        assert!(tmux.ends_with(b"\x1b[?2026l\x1b[0m\x1b[?25h\x1b[?1049l"));
        // and unwrapping the wrapped delete yields the original APC
        let inner = unwrap_one_tmux(&tmux[..wrapped_delete.len()]);
        assert_eq!(inner, DELETE_ALL_APC);
    }

    #[test]
    fn full_frame_bytes_decode_to_exact_payload() {
        let payload = pattern(5000);
        let enc = FrameEncoding {
            codec: Codec::ZlibRgb,
            image_size: Size::new(123, 45),
            cols: 13,
            rows: 3,
            kind: FrameKind::Full,
            payload: &payload,
        };
        let bytes = render_frame(&enc, false);
        // Extract all APC data chunks and verify concatenated base64 decodes.
        let mut b64 = String::new();
        let mut rest = &bytes[..];
        while let Some(pos) = rest.windows(3).position(|w| w == b"\x1b_G") {
            let after = &rest[pos + 3..];
            let end = after.windows(2).position(|w| w == b"\x1b\\").unwrap();
            let body = &after[..end];
            // Control-only APCs (the delete sent before full frames) have no
            // `;payload` section; only image chunks carry base64 data.
            if let Some(semi) = body.iter().position(|&b| b == b';') {
                b64.push_str(std::str::from_utf8(&body[semi + 1..]).unwrap());
            }
            rest = &after[end + 2..];
        }
        assert_eq!(STANDARD.decode(&b64).unwrap(), payload);
    }
}
