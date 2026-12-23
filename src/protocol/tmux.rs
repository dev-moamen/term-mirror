//! tmux/screen detection and DCS passthrough wrapping for Kitty APC sequences.
//!
//! tmux (>= 3.3) only forwards DCS passthrough sequences when
//! `set -g allow-passthrough on` is configured. Inside the passthrough every
//! ESC byte of the wrapped payload must be doubled; the outer DCS introducer
//! (`ESC P tmux;`) and terminator (`ESC \`) are not doubled.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TmuxMode {
    Auto,
    On,
    Off,
}

/// Decide whether Kitty APC sequences must be wrapped in tmux DCS passthrough.
///
/// `auto` enables passthrough when `TMUX` is set (non-empty) or `TERM` starts
/// with `tmux` or `screen`.
pub fn tmux_active(mode: TmuxMode, get_env: &dyn Fn(&str) -> Option<String>) -> bool {
    match mode {
        TmuxMode::On => true,
        TmuxMode::Off => false,
        TmuxMode::Auto => {
            if get_env("TMUX").is_some_and(|v| !v.is_empty()) {
                return true;
            }
            match get_env("TERM") {
                Some(term) => {
                    let t = term.to_ascii_lowercase();
                    t.starts_with("tmux") || t.starts_with("screen")
                }
                None => false,
            }
        }
    }
}

/// Wrap one complete escape sequence in a tmux DCS passthrough, doubling every
/// `0x1b` byte inside the wrapped sequence.
pub fn wrap_tmux_dcs(seq: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(seq.len() + seq.len() / 8 + 16);
    out.extend_from_slice(b"\x1bPtmux;");
    for &b in seq {
        if b == 0x1b {
            out.push(0x1b);
        }
        out.push(b);
    }
    out.extend_from_slice(b"\x1b\\");
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn env(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let map: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        move |k: &str| map.get(k).cloned()
    }

    #[test]
    fn auto_detection_matrix() {
        assert!(tmux_active(
            TmuxMode::Auto,
            &env(&[("TMUX", "/tmp/tmux-1000/default,1,0")])
        ));
        assert!(tmux_active(TmuxMode::Auto, &env(&[("TMUX", "/tmp/x")])));
        assert!(tmux_active(
            TmuxMode::Auto,
            &env(&[("TERM", "tmux-256color")])
        ));
        assert!(tmux_active(
            TmuxMode::Auto,
            &env(&[("TERM", "screen-256color")])
        ));
        assert!(tmux_active(TmuxMode::Auto, &env(&[("TERM", "screen")])));
        assert!(!tmux_active(
            TmuxMode::Auto,
            &env(&[("TERM", "xterm-kitty")])
        ));
        assert!(!tmux_active(TmuxMode::Auto, &env(&[])));
        // empty TMUX does not count
        assert!(!tmux_active(
            TmuxMode::Auto,
            &env(&[("TMUX", ""), ("TERM", "xterm-kitty")])
        ));
    }

    #[test]
    fn explicit_on_off_override_environment() {
        let plain = env(&[("TERM", "xterm-kitty")]);
        assert!(tmux_active(TmuxMode::On, &plain));
        let tmux = env(&[("TMUX", "/tmp/x"), ("TERM", "tmux-256color")]);
        assert!(!tmux_active(TmuxMode::Off, &tmux));
    }

    #[test]
    fn wrap_doubles_every_escape_and_adds_dcs_wrapper() {
        let apc = b"\x1b_Ga=d,d=a,q=2\x1b\\";
        let wrapped = wrap_tmux_dcs(apc);
        assert_eq!(
            wrapped,
            b"\x1bPtmux;\x1b\x1b_Ga=d,d=a,q=2\x1b\x1b\\\x1b\\".to_vec()
        );
        assert!(wrapped.starts_with(b"\x1bPtmux;"));
        assert!(wrapped.ends_with(b"\x1b\\"));
        // Strip wrapper and undo doubling -> original sequence.
        let inner = &wrapped[b"\x1bPtmux;".len()..wrapped.len() - 2];
        let mut decoded = Vec::new();
        let mut i = 0;
        while i < inner.len() {
            if inner[i] == 0x1b {
                assert_eq!(inner.get(i + 1), Some(&0x1b), "lone ESC inside payload");
                decoded.push(0x1b);
                i += 2;
            } else {
                decoded.push(inner[i]);
                i += 1;
            }
        }
        assert_eq!(decoded, apc);
    }

    #[test]
    fn wrap_doubles_multiple_escapes_and_handles_arbitrary_bytes() {
        let seq = b"a\x1b[31mb\x1b_Gxyz\x1b\\\x1b[0m";
        let wrapped = wrap_tmux_dcs(seq);
        let inner = &wrapped[b"\x1bPtmux;".len()..wrapped.len() - 2];
        let esc_count = inner.iter().filter(|&&b| b == 0x1b).count();
        assert_eq!(esc_count, 8);
        // no lone ESC inside the wrapped payload (every ESC occurs in pairs)
        let mut i = 0;
        while i < inner.len() {
            if inner[i] == 0x1b {
                assert_eq!(inner.get(i + 1), Some(&0x1b), "lone ESC at {i}");
                i += 2;
            } else {
                i += 1;
            }
        }
        assert_eq!(
            wrapped,
            b"\x1bPtmux;a\x1b\x1b[31mb\x1b\x1b_Gxyz\x1b\x1b\\\x1b\x1b[0m\x1b\\".to_vec()
        );
    }

    #[test]
    fn wrap_sequence_without_escapes_is_unchanged_inside() {
        let wrapped = wrap_tmux_dcs(b"hello");
        assert_eq!(wrapped, b"\x1bPtmux;hello\x1b\\".to_vec());
    }
}
