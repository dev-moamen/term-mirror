//! Terminal session management: raw mode, startup capability probe, the
//! single buffered stdout writer, alternate screen lifecycle and panic-safe
//! teardown.
//!
//! Nothing in this module (or anywhere else while rendering) prints
//! diagnostics to stdout. The only bytes written to stdout are terminal
//! control sequences (and the frames themselves in dry-run mode).

use std::io::{self, BufWriter, IsTerminal, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};

use crate::geometry::{Size, TermGeometry};
use crate::protocol::kitty::{CLEANUP_TAIL, INIT_SEQUENCE, cleanup_sequence, probe_sequence};
use crate::protocol::probe::{ProbeResult, parse_probe_replies};

/// Set once teardown escape sequences have been emitted (used by the panic
/// hook to avoid duplicating cleanup).
static CLEANUP_DONE: AtomicBool = AtomicBool::new(false);
/// Set once a terminal session has entered raw mode (so the panic hook only
/// writes terminal control sequences when a session actually owns the TTY).
static SESSION_ACTIVE: AtomicBool = AtomicBool::new(false);
/// Whether Kitty APCs must be wrapped in tmux DCS passthrough.
static TMUX_ACTIVE: AtomicBool = AtomicBool::new(false);

/// Total time budget for collecting startup probe replies.
const PROBE_TOTAL: Duration = Duration::from_millis(250);
/// After DA1 arrives, how long to wait for the `CSI 14 t` pixel reply.
const PROBE_POST_DA1: Duration = Duration::from_millis(45);
/// Extra non-blocking drain window so late replies do not leak into the
/// event loop (where a stray ESC would otherwise look like a key press).
const PROBE_DRAIN: Duration = Duration::from_millis(20);

/// Install a panic hook that restores the terminal (deletes images, leaves
/// synchronized output, shows the cursor and leaves the alternate screen)
/// before running the default panic reporting.
pub fn install_panic_hook() {
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        emergency_cleanup();
        default_hook(info);
    }));
}

/// Best-effort cleanup callable from the panic hook (no allocations needed
/// beyond the small sequence buffer).
fn emergency_cleanup() {
    if !SESSION_ACTIVE.load(Ordering::SeqCst) {
        return;
    }
    if CLEANUP_DONE.swap(true, Ordering::SeqCst) {
        return;
    }
    let tmux = TMUX_ACTIVE.load(Ordering::SeqCst);
    let seq = cleanup_sequence(tmux);
    {
        let stdout = io::stdout();
        let mut lock = stdout.lock();
        let _ = lock.write_all(&seq);
        let _ = lock.flush();
    }
    let _ = crossterm::terminal::disable_raw_mode();
}

/// Write the startup probe to stdout and collect replies from stdin for a
/// short window. Raw mode should already be enabled (otherwise the terminal
/// echoes the query and line discipline may buffer/interpret replies).
///
/// Capability probing is Unix-only: on other platforms no probe bytes are
/// written and the DA1 fallback result (full frames, default geometry) is
/// returned.
pub fn probe_terminal(tmux: bool) -> ProbeResult {
    #[cfg(not(unix))]
    {
        let _ = tmux;
        ProbeResult::default()
    }
    #[cfg(unix)]
    {
        {
            let stdout = io::stdout();
            let mut lock = stdout.lock();
            if lock.write_all(&probe_sequence(tmux)).is_err() || lock.flush().is_err() {
                return ProbeResult::default();
            }
        }
        read_probe_replies()
    }
}

#[cfg(unix)]
fn read_probe_replies() -> ProbeResult {
    use std::os::fd::AsRawFd;

    let stdin = io::stdin();
    let fd = stdin.as_raw_fd();
    let start = Instant::now();
    let mut da1_at: Option<Instant> = None;
    let mut buf: Vec<u8> = Vec::with_capacity(512);
    let mut chunk = [0u8; 512];

    let poll_for = |timeout_ms: i32| -> bool {
        let mut pfd = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: `pfd` points to one valid pollfd for the duration of the call.
        let rc = unsafe { libc::poll(&mut pfd, 1, timeout_ms) };
        rc > 0 && (pfd.revents & (libc::POLLIN | libc::POLLHUP)) != 0
    };

    let read_available = |buf: &mut Vec<u8>, chunk: &mut [u8; 512]| -> bool {
        // SAFETY: `chunk` is a valid writable buffer of `chunk.len()` bytes.
        let n = unsafe { libc::read(fd, chunk.as_mut_ptr().cast(), chunk.len()) };
        if n > 0 {
            buf.extend_from_slice(&chunk[..n as usize]);
            true
        } else {
            false
        }
    };

    loop {
        let elapsed = start.elapsed();
        if elapsed >= PROBE_TOTAL {
            break;
        }
        let parsed = parse_probe_replies(&buf);
        if parsed.da1_seen {
            let since_da1 = *da1_at.get_or_insert_with(Instant::now);
            if parsed.pixel_area.is_some() {
                break;
            }
            if since_da1.elapsed() >= PROBE_POST_DA1 {
                break;
            }
        }
        let slice = 10i32;
        if poll_for(slice) {
            while read_available(&mut buf, &mut chunk) {
                // keep draining as long as bytes are immediately available
                if !poll_for(0) {
                    break;
                }
            }
        }
    }

    // Drain late replies without blocking.
    let drain_start = Instant::now();
    while drain_start.elapsed() < PROBE_DRAIN {
        if poll_for(5) {
            while read_available(&mut buf, &mut chunk) {
                if !poll_for(0) {
                    break;
                }
            }
        } else {
            break;
        }
    }

    parse_probe_replies(&buf)
}

/// Single-writer terminal session.
pub struct TerminalSession {
    writer: BufWriter<io::Stdout>,
    tmux: bool,
    raw_mode: bool,
    alt_screen: bool,
    finished: bool,
}

impl TerminalSession {
    /// Enter raw mode, probe capabilities, then enter the alternate screen,
    /// hide the cursor and clear the screen. The panic hook must already be
    /// installed.
    pub fn start(tmux: bool) -> Result<(Self, ProbeResult)> {
        if !io::stdout().is_terminal() || !io::stdin().is_terminal() {
            bail!(
                "stdout/stdin must be a TTY for live mirroring (use --dry-run-frames for a headless run)"
            );
        }
        crossterm::terminal::enable_raw_mode().context("failed to enable terminal raw mode")?;
        SESSION_ACTIVE.store(true, Ordering::SeqCst);
        TMUX_ACTIVE.store(tmux, Ordering::SeqCst);
        let mut session = Self {
            writer: BufWriter::with_capacity(256 * 1024, io::stdout()),
            tmux,
            raw_mode: true,
            alt_screen: false,
            finished: false,
        };

        // Capability probe runs in raw mode, before the alternate screen so
        // reply bytes never get mixed with rendered frames.
        let probe = probe_terminal(tmux);

        session
            .writer
            .write_all(INIT_SEQUENCE)
            .context("failed to write terminal init sequence")?;
        session
            .writer
            .flush()
            .context("failed to flush init sequence")?;
        session.alt_screen = true;
        Ok((session, probe))
    }

    pub fn tmux(&self) -> bool {
        self.tmux
    }

    /// Write one complete frame and flush it, returning how long the write +
    /// flush took (fed back into the adaptive pacer).
    pub fn write_frame(&mut self, bytes: &[u8]) -> Result<Duration> {
        let t0 = Instant::now();
        self.writer
            .write_all(bytes)
            .context("failed to write frame to terminal")?;
        self.writer.flush().context("failed to flush frame")?;
        Ok(t0.elapsed())
    }

    /// Flush any buffered bytes.
    pub fn flush(&mut self) -> Result<()> {
        self.writer.flush().context("failed to flush stdout")
    }

    /// Idempotent teardown: delete images (tmux-wrapped when active), close
    /// synchronized output, reset attributes, show the cursor, leave the
    /// alternate screen, flush, disable raw mode.
    pub fn cleanup(&mut self) -> Result<()> {
        if self.finished {
            return Ok(());
        }
        self.finished = true;
        let already = CLEANUP_DONE.swap(true, Ordering::SeqCst);
        let mut result = Ok(());
        if !already {
            let seq = cleanup_sequence(self.tmux);
            if let Err(e) = self
                .writer
                .write_all(&seq)
                .and_then(|_| self.writer.flush())
                .context("failed to write terminal cleanup sequence")
            {
                result = Err(e);
            }
        }
        if self.raw_mode {
            self.raw_mode = false;
            if let Err(e) = crossterm::terminal::disable_raw_mode()
                && result.is_ok()
            {
                result = Err(anyhow::anyhow!("failed to disable raw mode: {e}"));
            }
        }
        self.alt_screen = false;
        SESSION_ACTIVE.store(false, Ordering::SeqCst);
        result
    }
}

impl Drop for TerminalSession {
    fn drop(&mut self) {
        let _ = self.cleanup();
    }
}

/// Query the current terminal cell grid and pixel area for Kitty placement.
///
/// Uses `crossterm::terminal::window_size()` (cells + pixel fields where the
/// OS provides them) and the startup probe's `CSI 14 t` pixel reply as a
/// fallback/override. Falls back to 10x20 px cells when no pixel data exists.
pub fn term_geometry(probe: &ProbeResult, previous: Option<TermGeometry>) -> TermGeometry {
    match crossterm::terminal::window_size() {
        Ok(ws) => {
            let cols = (ws.columns as u32).max(1);
            let rows = (ws.rows as u32).max(1);
            let px = if ws.width > 0 && ws.height > 0 {
                Some(Size::new(ws.width as u32, ws.height as u32))
            } else {
                probe.pixel_area
            };
            match px {
                Some(p) => TermGeometry::new(cols, rows, Some(p)),
                None => match previous {
                    Some(prev) => TermGeometry::from_cell(cols, rows, prev.cell_w, prev.cell_h),
                    None => TermGeometry::new(cols, rows, None),
                },
            }
        }
        Err(_) => match previous {
            Some(prev) => prev,
            None => TermGeometry::new(80, 24, probe.pixel_area),
        },
    }
}

/// Emit the cleanup tail alone (used by tests / documentation): the bytes
/// every exit path writes after deleting uploaded images.
pub fn cleanup_tail_bytes() -> &'static [u8] {
    CLEANUP_TAIL
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::geometry::Size;
    use crate::protocol::probe::parse_probe_replies;

    #[test]
    fn cleanup_tail_contract() {
        let tail = cleanup_tail_bytes();
        assert_eq!(tail, b"\x1b[?2026l\x1b[0m\x1b[?25h\x1b[?1049l");
    }

    #[test]
    fn cleanup_tail_has_no_sync_begin_or_clear() {
        let tail = cleanup_tail_bytes();
        assert!(!tail.windows(8).any(|w| w == b"\x1b[?2026h"));
        assert!(!tail.windows(4).any(|w| w == b"\x1b[2J"));
    }

    #[test]
    fn term_geometry_falls_back_cleanly_without_window_size() {
        // In a test harness stdout is not a terminal; window_size() fails and
        // term_geometry must still return a usable grid.
        let probe = parse_probe_replies(b"\x1b[4;900;1600t");
        let g = term_geometry(&probe, None);
        assert!(g.cols >= 1 && g.rows >= 1);
        assert!(g.cell_w >= 1 && g.cell_h >= 1);
        let prev = TermGeometry::from_cell(120, 40, 9, 18);
        let g2 = term_geometry(&ProbeResult::default(), Some(prev));
        assert_eq!(g2, prev);
    }

    #[test]
    fn probe_result_size_math() {
        let p = ProbeResult {
            pixel_area: Some(Size::new(1600, 900)),
            feature_supported: true,
            ..ProbeResult::default()
        };
        let g = TermGeometry::new(160, 45, p.pixel_area);
        assert_eq!((g.cell_w, g.cell_h), (10, 20));
        assert!(p.delta_supported());
    }
}
