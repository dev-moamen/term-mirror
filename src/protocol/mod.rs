//! Terminal wire protocol helpers for the Kitty graphics protocol.
//!
//! Three submodules:
//! * `kitty` — APC construction, strict base64 chunking, frame headers,
//!   sync-output framing, cleanup sequence.
//! * `tmux`  — tmux/screen detection and DCS passthrough wrapping.
//! * `probe` — startup capability reply parser (feature query + DA1 + CSI 14 t).

pub mod kitty;
pub mod probe;
pub mod tmux;
