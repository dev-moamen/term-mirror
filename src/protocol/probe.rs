//! Startup capability probing: parses raw terminal replies to the feature
//! query (`a=q,i=31,e=f,r=1,X=1`), Primary Device Attributes (`CSI c`) and
//! text-area pixel size query (`CSI 14 t`).
//!
//! Reply forms handled:
//! * Kitty feature reply: `ESC _ G i=31,e=f,r=1,X=1 ; OK ESC \` (keys may also
//!   appear after `OK` in the payload; order is not significant).
//! * Partial feature reply (e.g. `i=31,e=f,r=1;OK`) — the feature is *not*
//!   confirmed; delta composition stays disabled.
//! * Plain `a=q` reply without `e` (older terminals) — treated as graphics
//!   protocol support but no feature confirmation.
//! * DA1 reply `CSI ? ... c`. Only feature confirmations seen *before* the
//!   DA1 reply count. DA1-only means "no graphics features confirmed".
//! * tmux DCS passthrough-wrapped replies (`ESC P tmux; ... ESC \`) are
//!   unwrapped first (inner ESC bytes are doubled).

use crate::geometry::Size;

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ProbeResult {
    /// Any graphics APC reply was received before DA1.
    pub graphics_reply_seen: bool,
    /// A reply to the feature query (`i=31`) was received before DA1.
    pub feature_reply_seen: bool,
    /// The feature query confirmed all of `e=f`, `r=1` and `X=1` before DA1.
    pub feature_supported: bool,
    /// A Primary Device Attributes reply was received.
    pub da1_seen: bool,
    /// Terminal text area in pixels from a `CSI 4 ; height ; width t` reply.
    pub pixel_area: Option<Size>,
}

impl ProbeResult {
    /// Delta frame composition may only be used when the feature probe
    /// explicitly confirmed it.
    pub fn delta_supported(&self) -> bool {
        self.feature_supported
    }
}

/// Parse raw bytes read from the terminal during the startup probe window.
pub fn parse_probe_replies(bytes: &[u8]) -> ProbeResult {
    let mut result = ProbeResult::default();
    parse_into(bytes, &mut result, 0);
    result
}

fn parse_into(bytes: &[u8], result: &mut ProbeResult, depth: u32) {
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] != 0x1b {
            i += 1;
            continue;
        }
        match bytes.get(i + 1).copied() {
            Some(b'P') if depth < 4 && bytes[i + 2..].starts_with(b"tmux;") => {
                // tmux DCS passthrough: ESC P tmux; <content with doubled ESC> ESC \
                let mut j = i + 2 + b"tmux;".len();
                let mut inner = Vec::new();
                let mut closed = false;
                while j < bytes.len() {
                    if bytes[j] == 0x1b {
                        match bytes.get(j + 1).copied() {
                            Some(0x1b) => {
                                inner.push(0x1b);
                                j += 2;
                            }
                            Some(b'\\') => {
                                j += 2;
                                closed = true;
                                break;
                            }
                            Some(other) => {
                                inner.push(0x1b);
                                inner.push(other);
                                j += 2;
                            }
                            None => {
                                inner.push(0x1b);
                                j += 1;
                            }
                        }
                    } else {
                        inner.push(bytes[j]);
                        j += 1;
                    }
                }
                if closed {
                    parse_into(&inner, result, depth + 1);
                    i = j;
                } else {
                    i += 2;
                }
            }
            Some(b'_') => {
                // APC: ESC _ <content> ESC \  (also tolerate BEL terminator)
                let start = i + 2;
                let mut j = start;
                let mut content_end = None;
                while j < bytes.len() {
                    if bytes[j] == 0x1b && bytes.get(j + 1) == Some(&b'_') {
                        // Start of a new APC; previous one was unterminated.
                        break;
                    }
                    if bytes[j] == 0x1b && bytes.get(j + 1) == Some(&b'\\') {
                        content_end = Some((j, j + 2));
                        break;
                    }
                    if bytes[j] == 0x07 {
                        content_end = Some((j, j + 1));
                        break;
                    }
                    j += 1;
                }
                if let Some((end, next)) = content_end {
                    let content = &bytes[start..end];
                    if let Some(rest) = content.strip_prefix(b"G") {
                        handle_graphics_reply(rest, result);
                    }
                    i = next;
                } else {
                    i += 2;
                }
            }
            Some(b'[') => {
                // CSI: parameter bytes then a final byte in 0x40..=0x7e
                let start = i + 2;
                let mut j = start;
                while j < bytes.len() && !(0x40..=0x7e).contains(&bytes[j]) {
                    j += 1;
                }
                if j < bytes.len() {
                    handle_csi(&bytes[start..j], bytes[j], result);
                    i = j + 1;
                } else {
                    break;
                }
            }
            _ => i += 2,
        }
    }
}

fn handle_csi(params: &[u8], final_byte: u8, result: &mut ProbeResult) {
    match final_byte {
        b'c' if params.first() == Some(&b'?') => {
            // Primary Device Attributes reply (e.g. ESC [ ? 62 ; 52 ; c).
            result.da1_seen = true;
        }
        b't' => {
            // CSI 4 ; height ; width t  (text area size in pixels)
            if let Ok(text) = std::str::from_utf8(params) {
                let parts: Vec<&str> = text.split(';').collect();
                if parts.first() == Some(&"4")
                    && parts.len() >= 3
                    && let (Ok(h), Ok(w)) = (parts[1].parse::<u32>(), parts[2].parse::<u32>())
                    && w > 0
                    && h > 0
                {
                    result.pixel_area = Some(Size::new(w, h));
                }
            }
        }
        _ => {}
    }
}

fn collect_kv<'a>(text: &'a str, out: &mut Vec<(&'a str, &'a str)>) {
    for token in text.split(',') {
        let token = token.trim();
        if let Some((k, v)) = token.split_once('=') {
            out.push((k.trim(), v.trim()));
        }
    }
}

fn handle_graphics_reply(rest: &[u8], result: &mut ProbeResult) {
    let text = String::from_utf8_lossy(rest);
    let (control, payload) = text.split_once(';').unwrap_or((text.as_ref(), ""));
    let mut pairs: Vec<(&str, &str)> = Vec::new();
    collect_kv(control, &mut pairs);
    if payload.contains('=') {
        // Tolerate terminals that echo supported keys after "OK" in the payload.
        collect_kv(payload, &mut pairs);
    }
    if pairs.is_empty() {
        return;
    }

    result.graphics_reply_seen = true;

    let id = pairs
        .iter()
        .find(|(k, _)| *k == "i")
        .and_then(|(_, v)| v.parse::<u32>().ok());
    if id != Some(31) {
        return;
    }

    result.feature_reply_seen = true;
    let has_e_f = pairs.iter().any(|(k, v)| *k == "e" && *v == "f");
    let has_r1 = pairs.iter().any(|(k, v)| *k == "r" && *v == "1");
    let has_x1 = pairs.iter().any(|(k, v)| *k == "X" && *v == "1");
    if !result.da1_seen && has_e_f && has_r1 && has_x1 {
        result.feature_supported = true;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::tmux::wrap_tmux_dcs;

    #[test]
    fn parses_full_feature_confirmation_before_da1() {
        let raw = b"\x1b_Gi=31,e=f,r=1,X=1;OK\x1b\\\x1b[?62;52;c";
        let r = parse_probe_replies(raw);
        assert!(r.graphics_reply_seen);
        assert!(r.feature_reply_seen);
        assert!(r.feature_supported);
        assert!(r.delta_supported());
        assert!(r.da1_seen);
        assert_eq!(r.pixel_area, None);
    }

    #[test]
    fn key_order_does_not_matter() {
        let raw = b"\x1b_Gi=31,X=1,r=1,e=f;OK\x1b\\\x1b[?62;c";
        let r = parse_probe_replies(raw);
        assert!(r.feature_supported);
    }

    #[test]
    fn accepts_keys_after_ok_in_payload() {
        let raw = b"\x1b_Gi=31;OK,e=f,r=1,X=1\x1b\\\x1b[?62;c";
        let r = parse_probe_replies(raw);
        assert!(r.feature_supported);
        assert!(r.da1_seen);
    }

    #[test]
    fn partial_reply_without_x1_is_not_supported() {
        let raw = b"\x1b_Gi=31,e=f,r=1;OK\x1b\\\x1b[?62;c";
        let r = parse_probe_replies(raw);
        assert!(r.feature_reply_seen);
        assert!(!r.feature_supported);
        assert!(!r.delta_supported());
        assert!(r.da1_seen);
    }

    #[test]
    fn partial_reply_missing_e_is_not_supported() {
        // Older terminal answering the query action without feature echo.
        let raw = b"\x1b_Gi=31;OK\x1b\\\x1b[?62;c";
        let r = parse_probe_replies(raw);
        assert!(r.graphics_reply_seen);
        assert!(r.feature_reply_seen);
        assert!(!r.feature_supported);
        assert!(r.da1_seen);
    }

    #[test]
    fn partial_reply_missing_r_is_not_supported() {
        let raw = b"\x1b_Gi=31,e=f,X=1;OK\x1b\\\x1b[?62;c";
        let r = parse_probe_replies(raw);
        assert!(!r.feature_supported);
    }

    #[test]
    fn da1_only_falls_back() {
        let raw = b"\x1b[?62;52;c";
        let r = parse_probe_replies(raw);
        assert!(r.da1_seen);
        assert!(!r.feature_reply_seen);
        assert!(!r.feature_supported);
        assert!(!r.graphics_reply_seen);
    }

    #[test]
    fn feature_reply_after_da1_is_not_counted() {
        let raw = b"\x1b[?62;c\x1b_Gi=31,e=f,r=1,X=1;OK\x1b\\";
        let r = parse_probe_replies(raw);
        assert!(r.da1_seen);
        assert!(r.feature_reply_seen);
        assert!(!r.feature_supported);
    }

    #[test]
    fn unrelated_graphics_reply_before_da1_counts_as_graphics_only() {
        let raw = b"\x1b_Gi=30;OK\x1b\\\x1b[?62;c";
        let r = parse_probe_replies(raw);
        assert!(r.graphics_reply_seen);
        assert!(!r.feature_reply_seen);
        assert!(!r.feature_supported);
        assert!(r.da1_seen);
    }

    #[test]
    fn parses_pixel_area_reply() {
        let raw = b"\x1b[4;900;1600t";
        let r = parse_probe_replies(raw);
        assert_eq!(r.pixel_area, Some(Size::new(1600, 900)));
        assert!(!r.da1_seen);
    }

    #[test]
    fn parses_combined_tmux_wrapped_feature_reply_and_da1_and_pixels() {
        let wrapped = wrap_tmux_dcs(b"\x1b_Gi=31,e=f,r=1,X=1;OK\x1b\\");
        let mut raw = wrapped;
        raw.extend_from_slice(b"\x1b[?62;52;c");
        raw.extend_from_slice(b"\x1b[4;1200;2000t");
        let r = parse_probe_replies(&raw);
        assert!(r.feature_supported);
        assert!(r.da1_seen);
        assert_eq!(r.pixel_area, Some(Size::new(2000, 1200)));
    }

    #[test]
    fn ignores_garbage_and_incomplete_sequences() {
        let raw = b"hello\x1b_Gi=31,e=f,r=1,X=\x1b[?62;c\x1b[4;0;0t";
        let r = parse_probe_replies(raw);
        assert!(r.da1_seen);
        assert!(!r.feature_supported);
        assert_eq!(r.pixel_area, None);
    }

    #[test]
    fn empty_input_is_all_defaults() {
        let r = parse_probe_replies(&[]);
        assert_eq!(r, ProbeResult::default());
    }

    #[test]
    fn secondary_da_does_not_count_as_da1() {
        let raw = b"\x1b_Gi=31,e=f,r=1,X=1;OK\x1b\\\x1b[>0;276;0c";
        let r = parse_probe_replies(raw);
        assert!(r.feature_supported);
        assert!(!r.da1_seen);
    }
}
