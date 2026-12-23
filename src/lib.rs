//! `term-mirror` — low-bandwidth live screen mirroring for terminals that
//! implement the Kitty graphics protocol (Kitty, Ghostty, WezTerm).
//!
//! The crate is split into small, mostly pure modules so that the wire
//! protocol, image pipeline, pacing and probing logic can be unit-tested
//! without a display server or a graphics-capable terminal.

pub mod app;
pub mod capture;
pub mod cli;
pub mod codec;
pub mod diff;
pub mod geometry;
pub mod imageops;
pub mod pacer;
pub mod pipeline;
pub mod protocol;
pub mod stats;
pub mod term;
