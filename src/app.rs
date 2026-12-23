//! Application orchestration: `--list-monitors`, the deterministic
//! `--dry-run-frames` renderer and the live interactive mirroring loop.
//!
//! stdout carries only rendered frames (live: terminal control sequences and
//! Kitty APCs; dry run: the serialized wire frames). All diagnostics go to
//! stderr and/or `--stats-file`.

use std::io::{self, BufWriter, Write};
use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};

use crate::capture::synthetic::SyntheticSource;
use crate::capture::xcap_source::list_monitors;
use crate::capture::{CaptureSource, open_live_source};
use crate::cli::{Cli, DeltaArg};
use crate::geometry::TermGeometry;
use crate::pacer::{Pacer, RateLimiter};
use crate::pipeline::{DeltaPolicy, Pipeline, PipelineConfig, ProcessOutcome};
use crate::protocol::probe::{ProbeResult, parse_probe_replies};
use crate::protocol::tmux::tmux_active;
use crate::stats::{Stats, StatsSink, SummaryInfo, summary_line};
use crate::term::{TerminalSession, install_panic_hook, term_geometry};

/// How often periodic stats lines are emitted (live seconds / dry-run
/// virtual seconds).
const PERIODIC_STATS_INTERVAL: Duration = Duration::from_secs(5);

/// Entry point called by `main` after clap parsing.
pub fn run(cli: Cli) -> Result<()> {
    cli.validate()?;
    install_panic_hook();

    if cli.list_monitors {
        if cli.uses_synthetic() {
            bail!("--list-monitors cannot be combined with --synthetic or --dry-run-frames");
        }
        for m in list_monitors()? {
            println!("{}", m.display_line());
        }
        return Ok(());
    }

    if let Some(frames) = cli.dry_run_frames {
        return run_dry_run(&cli, frames);
    }
    run_live(&cli)
}

fn pipeline_config(cli: &Cli) -> PipelineConfig {
    PipelineConfig {
        codec: cli.codec_mode(),
        zlib_level: cli.zlib_level,
        scale: cli.scale,
        max_width: cli.max_width,
        max_height: cli.max_height,
        filter: cli.filter(),
        quantize: cli.quantize,
        diff_threshold: cli.diff_threshold,
        delta: match cli.delta {
            DeltaArg::Auto => DeltaPolicy::Auto,
            DeltaArg::On => DeltaPolicy::On,
            DeltaArg::Off => DeltaPolicy::Off,
        },
        keyframe_interval: cli.keyframe_interval,
    }
}

fn tmux_enabled(cli: &Cli) -> bool {
    tmux_active(cli.tmux.to_mode(), &|k| std::env::var(k).ok())
}

/// Deterministic headless renderer: N synthetic frames encoded and serialized
/// exactly as on the live path, paced with a virtual clock (no sleeps), and
/// written to stdout. Capabilities are not probed, so dirty-rect deltas are
/// conservatively disabled.
fn run_dry_run(cli: &Cli, frames: u32) -> Result<()> {
    let tmux = tmux_enabled(cli);
    let mut source = SyntheticSource::new(cli.region);
    let geometry = TermGeometry::dry_run_default();
    let mut pipeline = Pipeline::new(pipeline_config(cli), false, geometry);
    let mut limiter = RateLimiter::new(cli.max_kbps);
    let pacer = Pacer::new(cli.fps);
    let mut stats = Stats::default();
    let mut sink = StatsSink::new(cli.stats_stderr, cli.stats_file.as_deref())?;

    let (sw, sh) = source.dimensions();
    let target_size = pipeline.target_size(crate::geometry::Size::new(sw, sh));

    let wall_start = Instant::now();
    let mut out = BufWriter::with_capacity(256 * 1024, io::stdout());
    let mut now_ms: u64 = 0;
    let mut last_periodic_ms: u64 = 0;
    let interval_ms = pacer.interval().as_millis().max(1) as u64;

    for _ in 0..frames {
        let frame = source.capture()?;
        stats.frames_captured += 1;
        let encode_start = Instant::now();
        let outcome = pipeline.process(&frame)?;
        let encode_time = encode_start.elapsed();

        match outcome {
            ProcessOutcome::Skipped(_) => stats.record_skipped(),
            ProcessOutcome::Frame(emitted) => {
                let wire = emitted.render(tmux);
                let wire_len = wire.len() as u64;
                let wait_ms = limiter.delay_for(now_ms, wire_len).as_millis() as u64;
                now_ms = now_ms.saturating_add(wait_ms);
                out.write_all(&wire)?;
                limiter.record(now_ms, wire_len);
                stats.record_frame(
                    emitted.is_delta(),
                    emitted.raw_bytes,
                    emitted.payload.len() as u64,
                    wire_len,
                    encode_time,
                    Duration::ZERO,
                );
            }
        }

        now_ms = now_ms.saturating_add(interval_ms);

        if sink.has_output() {
            let elapsed = Duration::from_millis(now_ms);
            if elapsed >= Duration::from_millis(last_periodic_ms) + PERIODIC_STATS_INTERVAL {
                last_periodic_ms = elapsed.as_millis() as u64;
                sink.line(&stats.periodic_line(elapsed));
            }
        }
    }
    out.flush()?;

    let wall = wall_start.elapsed();
    let info = SummaryInfo {
        mode: "dry-run",
        codec: cli.codec.name(),
        codec_mode: cli.codec.name(),
        delta_mode: cli.delta.name(),
        delta_active: false,
        tmux,
        elapsed: Duration::from_millis(now_ms),
        wall: Some(wall),
        target_size: Some(target_size),
        target_fps: cli.fps,
        max_kbps: cli.max_kbps,
    };
    let line = summary_line(&stats, &info);
    sink.summary(&line, true);
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum KeyAction {
    Quit,
    TogglePause,
    CycleCodec,
    Keyframe,
    FpsDown,
    FpsUp,
}

fn map_key(k: &KeyEvent) -> Option<KeyAction> {
    if k.kind == KeyEventKind::Release {
        return None;
    }
    if k.modifiers.contains(KeyModifiers::CONTROL) {
        return match k.code {
            KeyCode::Char('c') | KeyCode::Char('C') => Some(KeyAction::Quit),
            _ => None,
        };
    }
    match k.code {
        KeyCode::Char('q') | KeyCode::Esc => Some(KeyAction::Quit),
        KeyCode::Char('p') | KeyCode::Char(' ') => Some(KeyAction::TogglePause),
        KeyCode::Char('c') | KeyCode::Char('C') => Some(KeyAction::CycleCodec),
        KeyCode::Char('r') | KeyCode::Char('R') => Some(KeyAction::Keyframe),
        KeyCode::Char('[') => Some(KeyAction::FpsDown),
        KeyCode::Char(']') => Some(KeyAction::FpsUp),
        _ => None,
    }
}

struct PendingFrame {
    wire: Vec<u8>,
    raw_bytes: u64,
    encoded_bytes: u64,
    encode_time: Duration,
    is_delta: bool,
    generation: u64,
    send_at: Instant,
}

struct LiveState {
    stats: Stats,
    pacer: Pacer,
    limiter: RateLimiter,
    paused: bool,
    one_shot: bool,
    pending: Option<PendingFrame>,
    generation: u64,
    next_capture: Instant,
    started: Instant,
    last_periodic: Duration,
}

impl LiveState {
    fn new(fps: u32, max_kbps: u64) -> Self {
        let now = Instant::now();
        Self {
            stats: Stats::default(),
            pacer: Pacer::new(fps),
            limiter: RateLimiter::new(max_kbps),
            paused: false,
            one_shot: false,
            pending: None,
            generation: 0,
            next_capture: now,
            started: now,
            last_periodic: Duration::ZERO,
        }
    }

    /// Schedule the next capture relative to when the current capture cycle
    /// started, so time spent capturing/encoding does not stretch the target
    /// interval. If the cycle overran the interval, capture again immediately.
    fn schedule_next_after(&mut self, cycle_start: Instant) {
        let ideal = cycle_start + self.pacer.interval();
        let now = Instant::now();
        self.next_capture = if ideal > now { ideal } else { now };
    }

    /// Drop a pending rate-limited frame if an event invalidated it.
    fn drop_stale_pending(&mut self) {
        let stale = self
            .pending
            .as_ref()
            .is_some_and(|p| p.generation != self.generation);
        if stale {
            self.pending = None;
            self.stats.record_dropped();
        }
    }

    fn maybe_periodic_stats(&mut self, sink: &mut StatsSink) {
        if !sink.has_output() {
            return;
        }
        let elapsed = self.started.elapsed();
        if elapsed >= self.last_periodic + PERIODIC_STATS_INTERVAL {
            self.last_periodic = elapsed;
            sink.line(&self.stats.periodic_line(elapsed));
        }
    }
}

/// Apply one terminal event to the live state. Returns `true` when the user
/// asked to quit.
fn handle_event(
    ev: Event,
    pipeline: &mut Pipeline,
    probe: &ProbeResult,
    state: &mut LiveState,
) -> bool {
    match ev {
        Event::Key(key) => match map_key(&key) {
            Some(KeyAction::Quit) => return true,
            Some(KeyAction::TogglePause) => {
                state.paused = !state.paused;
                state.one_shot = false;
                state.generation = state.generation.wrapping_add(1);
                if !state.paused {
                    pipeline.request_keyframe();
                    state.next_capture = Instant::now();
                }
            }
            Some(KeyAction::CycleCodec) => {
                let _ = pipeline.cycle_codec();
                state.generation = state.generation.wrapping_add(1);
                // While paused, the new codec takes effect on the next frame
                // (which will be a keyframe).
                if !state.paused {
                    state.next_capture = Instant::now();
                }
            }
            Some(KeyAction::Keyframe) => {
                pipeline.request_keyframe();
                state.generation = state.generation.wrapping_add(1);
                if state.paused {
                    // One-shot full frame while paused.
                    state.one_shot = true;
                } else {
                    state.next_capture = Instant::now();
                }
            }
            Some(KeyAction::FpsDown) => {
                let fps = state.pacer.fps().saturating_sub(1).max(1);
                state.pacer.set_fps(fps);
                if !state.paused {
                    state.next_capture = Instant::now() + state.pacer.interval();
                }
            }
            Some(KeyAction::FpsUp) => {
                let fps = (state.pacer.fps() + 1).min(60);
                state.pacer.set_fps(fps);
                if !state.paused {
                    state.next_capture = Instant::now() + state.pacer.interval();
                }
            }
            None => {}
        },
        Event::Resize(_, _) => {
            let geometry = term_geometry(probe, Some(pipeline.geometry()));
            pipeline.update_geometry(geometry);
            // A resize always triggers a fresh full keyframe.
            pipeline.request_keyframe();
            state.generation = state.generation.wrapping_add(1);
            state.next_capture = Instant::now();
        }
        _ => {}
    }
    state.drop_stale_pending();
    false
}

fn send_pending(
    pending: PendingFrame,
    session: &mut TerminalSession,
    state: &mut LiveState,
) -> Result<()> {
    let wire_len = pending.wire.len() as u64;
    let send_time = session.write_frame(&pending.wire)?;
    let now_ms = state.started.elapsed().as_millis() as u64;
    state.limiter.record(now_ms, wire_len);
    state.pacer.observe_write(send_time);
    state.stats.record_frame(
        pending.is_delta,
        pending.raw_bytes,
        pending.encoded_bytes,
        wire_len,
        pending.encode_time,
        send_time,
    );
    if state.paused && state.one_shot {
        state.one_shot = false;
    }
    if !state.paused {
        state.next_capture = Instant::now() + state.pacer.interval();
    }
    Ok(())
}

/// Interactive live mirroring loop.
fn run_live(cli: &Cli) -> Result<()> {
    let tmux = tmux_enabled(cli);
    let mut sink = StatsSink::new(cli.stats_stderr, cli.stats_file.as_deref())?;

    let mut source: Box<dyn CaptureSource> = if cli.synthetic {
        Box::new(SyntheticSource::new(cli.region))
    } else {
        open_live_source(cli.monitor, cli.region)?
    };

    let (mut session, probe) = TerminalSession::start(tmux)?;
    let geometry = term_geometry(&probe, None);
    let mut pipeline = Pipeline::new(pipeline_config(cli), probe.delta_supported(), geometry);
    let delta_active = cli.delta != DeltaArg::Off && probe.delta_supported();

    if cli.delta != DeltaArg::Off && !probe.delta_supported() {
        eprintln!(
            "term-mirror: note: dirty-rect delta not confirmed by the terminal (no e=f,r=1,X=1 feature reply before DA1); using full frames"
        );
    }

    let mut state = LiveState::new(cli.fps, cli.max_kbps);
    let mut quit = false;

    while !quit {
        // Paused without a one-shot request: block until an event arrives.
        if state.paused && !state.one_shot {
            if event::poll(Duration::from_millis(100))? {
                let ev = event::read()?;
                quit = handle_event(ev, &mut pipeline, &probe, &mut state);
            }
            continue;
        }

        let now = Instant::now();

        // A frame is waiting out the bandwidth limiter: handle events while
        // waiting, then send when its time comes.
        if let Some(send_at) = state.pending.as_ref().map(|p| p.send_at) {
            if now < send_at {
                let wait = (send_at - now).min(Duration::from_millis(50));
                if event::poll(wait)? {
                    let ev = event::read()?;
                    quit = handle_event(ev, &mut pipeline, &probe, &mut state);
                }
                continue;
            }
            let pending = state.pending.take().expect("checked above");
            send_pending(pending, &mut session, &mut state)?;
            state.maybe_periodic_stats(&mut sink);
            continue;
        }

        // Wait for the capture deadline or an input event. Even when the
        // deadline has already passed (e.g. a slow portal capture overran the
        // frame interval), poll input without blocking first so hotkeys are
        // never starved by back-to-back captures.
        if !state.one_shot {
            let wait = state
                .next_capture
                .saturating_duration_since(now)
                .min(Duration::from_millis(50));
            if event::poll(wait)? {
                let ev = event::read()?;
                quit = handle_event(ev, &mut pipeline, &probe, &mut state);
            }
            if quit || state.paused || Instant::now() < state.next_capture {
                continue;
            }
        }

        // Capture one frame and run it through the pipeline.
        let capture_started = Instant::now();
        let frame = source.capture()?;
        state.stats.frames_captured += 1;
        let encode_start = Instant::now();
        let outcome = pipeline.process(&frame)?;
        let encode_time = encode_start.elapsed();

        match outcome {
            ProcessOutcome::Skipped(_) => {
                state.stats.record_skipped();
                if state.paused && state.one_shot {
                    state.one_shot = false;
                }
                if !state.paused {
                    state.schedule_next_after(capture_started);
                }
                state.maybe_periodic_stats(&mut sink);
            }
            ProcessOutcome::Frame(emitted) => {
                let wire = emitted.render(tmux);
                let wire_len = wire.len() as u64;
                let now_ms = state.started.elapsed().as_millis() as u64;
                let wait = state.limiter.delay_for(now_ms, wire_len);
                if wait.is_zero() {
                    let pending = PendingFrame {
                        wire,
                        raw_bytes: emitted.raw_bytes,
                        encoded_bytes: emitted.payload.len() as u64,
                        encode_time,
                        is_delta: emitted.is_delta(),
                        generation: state.generation,
                        send_at: Instant::now(),
                    };
                    send_pending(pending, &mut session, &mut state)?;
                    if !state.paused {
                        state.schedule_next_after(capture_started);
                    }
                    state.maybe_periodic_stats(&mut sink);
                } else {
                    state.pending = Some(PendingFrame {
                        wire,
                        raw_bytes: emitted.raw_bytes,
                        encoded_bytes: emitted.payload.len() as u64,
                        encode_time,
                        is_delta: emitted.is_delta(),
                        generation: state.generation,
                        send_at: Instant::now() + wait,
                    });
                }
            }
        }
    }

    let elapsed = state.started.elapsed();
    let _ = state.pending.take();
    session.cleanup()?;

    let info = SummaryInfo {
        mode: "live",
        codec: cli.codec.name(),
        codec_mode: cli.codec.name(),
        delta_mode: cli.delta.name(),
        delta_active,
        tmux,
        elapsed,
        wall: Some(elapsed),
        target_size: Some(pipeline.target_size(crate::geometry::Size::new(
            source.dimensions().0,
            source.dimensions().1,
        ))),
        target_fps: state.pacer.fps(),
        max_kbps: cli.max_kbps,
    };
    let line = summary_line(&state.stats, &info);
    sink.summary(&line, false);
    Ok(())
}

/// Exposed for tests: parse a canned set of probe bytes the same way the
/// startup probe does.
pub fn parse_probe_for_tests(bytes: &[u8]) -> ProbeResult {
    parse_probe_replies(bytes)
}

/// Exposed for tests: the probe sequence used when tmux is inactive, to make
/// sure the binary's startup ordering matches the protocol contract.
#[cfg(test)]
mod tests {
    use super::*;
    use crate::geometry::Size;
    use crossterm::event::{KeyEventState, KeyModifiers};

    fn key(code: KeyCode, mods: KeyModifiers, kind: KeyEventKind) -> KeyEvent {
        KeyEvent {
            code,
            modifiers: mods,
            kind,
            state: KeyEventState::NONE,
        }
    }

    fn test_pipeline(geometry: TermGeometry) -> Pipeline {
        let cfg = PipelineConfig {
            codec: crate::pipeline::CodecMode::Fixed(crate::codec::Codec::ZlibRgb),
            zlib_level: 1,
            scale: 1.0,
            max_width: None,
            max_height: None,
            filter: crate::imageops::Filter::Nearest,
            quantize: 0,
            diff_threshold: 0,
            delta: DeltaPolicy::Off,
            keyframe_interval: 60,
        };
        Pipeline::new(cfg, false, geometry)
    }

    #[test]
    fn hotkey_mapping_matches_contract() {
        let m = |code, mods| map_key(&key(code, mods, KeyEventKind::Press));
        assert_eq!(
            m(KeyCode::Char('q'), KeyModifiers::NONE),
            Some(KeyAction::Quit)
        );
        assert_eq!(m(KeyCode::Esc, KeyModifiers::NONE), Some(KeyAction::Quit));
        assert_eq!(
            m(KeyCode::Char('c'), KeyModifiers::CONTROL),
            Some(KeyAction::Quit)
        );
        assert_eq!(
            m(KeyCode::Char('p'), KeyModifiers::NONE),
            Some(KeyAction::TogglePause)
        );
        assert_eq!(
            m(KeyCode::Char(' '), KeyModifiers::NONE),
            Some(KeyAction::TogglePause)
        );
        assert_eq!(
            m(KeyCode::Char('c'), KeyModifiers::NONE),
            Some(KeyAction::CycleCodec)
        );
        assert_eq!(
            m(KeyCode::Char('r'), KeyModifiers::NONE),
            Some(KeyAction::Keyframe)
        );
        assert_eq!(
            m(KeyCode::Char('['), KeyModifiers::NONE),
            Some(KeyAction::FpsDown)
        );
        assert_eq!(
            m(KeyCode::Char(']'), KeyModifiers::NONE),
            Some(KeyAction::FpsUp)
        );
        assert_eq!(m(KeyCode::Char('x'), KeyModifiers::NONE), None);
        // Release events (Windows) are ignored.
        assert_eq!(
            map_key(&key(
                KeyCode::Char('q'),
                KeyModifiers::NONE,
                KeyEventKind::Release
            )),
            None
        );
        // Ctrl+C must not be mistaken for the codec hotkey.
        assert_eq!(
            m(
                KeyCode::Char('c'),
                KeyModifiers::CONTROL | KeyModifiers::SHIFT
            ),
            Some(KeyAction::Quit)
        );
    }

    #[test]
    fn pause_resume_and_resize_request_keyframes() {
        let probe = ProbeResult::default();
        let mut pipeline = test_pipeline(TermGeometry::from_cell(160, 45, 10, 20));
        let mut state = LiveState::new(10, 0);

        // Pause.
        let quit = handle_event(
            Event::Key(key(
                KeyCode::Char('p'),
                KeyModifiers::NONE,
                KeyEventKind::Press,
            )),
            &mut pipeline,
            &probe,
            &mut state,
        );
        assert!(!quit);
        assert!(state.paused);

        // `r` while paused requests a one-shot keyframe; pipeline must emit full.
        let img = image::RgbaImage::from_pixel(64, 32, image::Rgba([1, 2, 3, 255]));
        let _ = pipeline.process(&img).unwrap();
        let _ = handle_event(
            Event::Key(key(
                KeyCode::Char('r'),
                KeyModifiers::NONE,
                KeyEventKind::Press,
            )),
            &mut pipeline,
            &probe,
            &mut state,
        );
        assert!(state.one_shot);
        let ProcessOutcome::Frame(f) = pipeline.process(&img).unwrap() else {
            panic!("one-shot keyframe should emit a frame even when unchanged");
        };
        assert!(matches!(f.kind, crate::protocol::kitty::FrameKind::Full));

        // Resume clears pause and requests keyframe.
        let _ = handle_event(
            Event::Key(key(
                KeyCode::Char('p'),
                KeyModifiers::NONE,
                KeyEventKind::Press,
            )),
            &mut pipeline,
            &probe,
            &mut state,
        );
        assert!(!state.paused);
        let ProcessOutcome::Frame(f) = pipeline.process(&img).unwrap() else {
            panic!()
        };
        assert!(matches!(f.kind, crate::protocol::kitty::FrameKind::Full));

        // Resize bumps generation so a pending frame would be dropped.
        let gen_before = state.generation;
        state.pending = Some(PendingFrame {
            wire: vec![1, 2, 3],
            raw_bytes: 0,
            encoded_bytes: 0,
            encode_time: Duration::ZERO,
            is_delta: false,
            generation: state.generation,
            send_at: Instant::now() + Duration::from_secs(10),
        });
        let _ = handle_event(Event::Resize(100, 40), &mut pipeline, &probe, &mut state);
        assert_ne!(state.generation, gen_before);
        assert!(
            state.pending.is_none(),
            "resize must drop a stale pending frame"
        );
        assert_eq!(state.stats.frames_dropped, 1);
    }

    #[test]
    fn codec_and_fps_hotkeys_update_state() {
        let probe = ProbeResult::default();
        let mut pipeline = test_pipeline(TermGeometry::from_cell(160, 45, 10, 20));
        let mut state = LiveState::new(10, 0);
        let _ = handle_event(
            Event::Key(key(
                KeyCode::Char('c'),
                KeyModifiers::NONE,
                KeyEventKind::Press,
            )),
            &mut pipeline,
            &probe,
            &mut state,
        );
        assert_eq!(
            pipeline.codec_mode(),
            crate::pipeline::CodecMode::Fixed(crate::codec::Codec::Png)
        );

        let _ = handle_event(
            Event::Key(key(
                KeyCode::Char(']'),
                KeyModifiers::NONE,
                KeyEventKind::Press,
            )),
            &mut pipeline,
            &probe,
            &mut state,
        );
        assert_eq!(state.pacer.fps(), 11);
        let _ = handle_event(
            Event::Key(key(
                KeyCode::Char('['),
                KeyModifiers::NONE,
                KeyEventKind::Press,
            )),
            &mut pipeline,
            &probe,
            &mut state,
        );
        assert_eq!(state.pacer.fps(), 10);
        for _ in 0..20 {
            let _ = handle_event(
                Event::Key(key(
                    KeyCode::Char('['),
                    KeyModifiers::NONE,
                    KeyEventKind::Press,
                )),
                &mut pipeline,
                &probe,
                &mut state,
            );
        }
        assert_eq!(state.pacer.fps(), 1);
        for _ in 0..100 {
            let _ = handle_event(
                Event::Key(key(
                    KeyCode::Char(']'),
                    KeyModifiers::NONE,
                    KeyEventKind::Press,
                )),
                &mut pipeline,
                &probe,
                &mut state,
            );
        }
        assert_eq!(state.pacer.fps(), 60);

        let quit = handle_event(
            Event::Key(key(
                KeyCode::Char('q'),
                KeyModifiers::NONE,
                KeyEventKind::Press,
            )),
            &mut pipeline,
            &probe,
            &mut state,
        );
        assert!(quit);
    }

    #[test]
    fn parse_probe_for_tests_wrapper() {
        let r = parse_probe_for_tests(b"\x1b_Gi=31,e=f,r=1,X=1;OK\x1b\\\x1b[?62;c");
        assert!(r.delta_supported());
        let _ = Size::new(1, 1);
    }
}
