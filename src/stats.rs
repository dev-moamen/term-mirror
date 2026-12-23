//! Runtime statistics collection and reporting.
//!
//! Diagnostics never go to stdout while rendering: they are written to stderr
//! and/or a log file. Lines are stable `key=value` text so they are easy to
//! grep in CI logs.

use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result};

use crate::geometry::Size;

#[derive(Debug, Clone, Default)]
pub struct Stats {
    pub frames_captured: u64,
    pub frames_sent: u64,
    pub frames_full: u64,
    pub frames_delta: u64,
    pub frames_skipped: u64,
    pub frames_dropped: u64,
    pub raw_bytes: u64,
    pub encoded_bytes: u64,
    pub wire_bytes: u64,
    pub encode_time: Duration,
    pub send_time: Duration,
}

impl Stats {
    #[allow(clippy::too_many_arguments)]
    pub fn record_frame(
        &mut self,
        delta: bool,
        raw_bytes: u64,
        encoded_bytes: u64,
        wire_bytes: u64,
        encode_time: Duration,
        send_time: Duration,
    ) {
        self.frames_sent += 1;
        if delta {
            self.frames_delta += 1;
        } else {
            self.frames_full += 1;
        }
        self.raw_bytes += raw_bytes;
        self.encoded_bytes += encoded_bytes;
        self.wire_bytes += wire_bytes;
        self.encode_time += encode_time;
        self.send_time += send_time;
    }

    pub fn record_skipped(&mut self) {
        self.frames_skipped += 1;
    }

    pub fn record_dropped(&mut self) {
        self.frames_dropped += 1;
    }

    /// Uncompressed RGB bytes divided by compressed payload bytes.
    pub fn compression_ratio(&self) -> f64 {
        if self.encoded_bytes == 0 {
            0.0
        } else {
            self.raw_bytes as f64 / self.encoded_bytes as f64
        }
    }

    /// Uncompressed RGB bytes divided by total wire bytes (including base64
    /// and escape overhead).
    pub fn wire_ratio(&self) -> f64 {
        if self.wire_bytes == 0 {
            0.0
        } else {
            self.raw_bytes as f64 / self.wire_bytes as f64
        }
    }

    /// One-line periodic status (for `--stats-stderr` / `--stats-file`).
    pub fn periodic_line(&self, elapsed: Duration) -> String {
        let secs = elapsed.as_secs_f64().max(1e-9);
        format!(
            "[stats] t={:.1}s fps={:.1} sent={} full={} delta={} skipped={} dropped={} kbps={:.1} KBps={:.2} ratio={:.2}x",
            elapsed.as_secs_f64(),
            self.frames_captured as f64 / secs,
            self.frames_sent,
            self.frames_full,
            self.frames_delta,
            self.frames_skipped,
            self.frames_dropped,
            self.wire_bytes as f64 * 8.0 / 1000.0 / secs,
            self.wire_bytes as f64 / 1000.0 / secs,
            self.compression_ratio(),
        )
    }
}

/// Static description of a run, embedded in the final summary line.
#[derive(Debug, Clone)]
pub struct SummaryInfo<'a> {
    pub mode: &'a str,
    pub codec: &'a str,
    pub codec_mode: &'a str,
    pub delta_mode: &'a str,
    pub delta_active: bool,
    pub tmux: bool,
    pub elapsed: Duration,
    pub wall: Option<Duration>,
    pub target_size: Option<Size>,
    pub target_fps: u32,
    pub max_kbps: u64,
}

/// Format the final `key=value` summary line for a run.
pub fn summary_line(stats: &Stats, info: &SummaryInfo) -> String {
    let secs = info.elapsed.as_secs_f64().max(1e-9);
    let fps = stats.frames_captured as f64 / secs;
    let kbps = stats.wire_bytes as f64 * 8.0 / 1000.0 / secs;
    let kb_s = stats.wire_bytes as f64 / 1000.0 / secs;
    let size = match info.target_size {
        Some(s) => format!("{}x{}", s.w, s.h),
        None => "n/a".to_string(),
    };
    let mut line = format!(
        "term-mirror summary: mode={} codec={} codec_mode={} delta={} delta_active={} tmux={} \
frames={} sent={} full={} delta_frames={} skipped={} dropped={} raw_bytes={} encoded_bytes={} wire_bytes={} \
compression_ratio={:.2} wire_ratio={:.2} elapsed_ms={} fps={:.1} kbps={:.1} KBps={:.1} target_fps={} max_kbps={} size={}",
        info.mode,
        info.codec,
        info.codec_mode,
        info.delta_mode,
        info.delta_active,
        info.tmux,
        stats.frames_captured,
        stats.frames_sent,
        stats.frames_full,
        stats.frames_delta,
        stats.frames_skipped,
        stats.frames_dropped,
        stats.raw_bytes,
        stats.encoded_bytes,
        stats.wire_bytes,
        stats.compression_ratio(),
        stats.wire_ratio(),
        info.elapsed.as_millis(),
        fps,
        kbps,
        kb_s,
        info.target_fps,
        info.max_kbps,
        size,
    );
    if let Some(wall) = info.wall {
        line.push_str(&format!(" wall_ms={}", wall.as_millis()));
    }
    if stats.frames_sent > 0 {
        let avg_enc = stats.encode_time.as_secs_f64() * 1000.0 / stats.frames_sent as f64;
        let avg_send = stats.send_time.as_secs_f64() * 1000.0 / stats.frames_sent as f64;
        line.push_str(&format!(
            " avg_encode_ms={avg_enc:.2} avg_send_ms={avg_send:.2}"
        ));
    }
    line
}

/// Where diagnostic lines are written. Never stdout.
pub struct StatsSink {
    stderr: bool,
    file: Option<BufWriter<File>>,
}

impl StatsSink {
    pub fn new(stderr: bool, file_path: Option<&Path>) -> Result<Self> {
        let file = match file_path {
            Some(path) => {
                let f = File::create(path)
                    .with_context(|| format!("failed to open stats file {}", path.display()))?;
                Some(BufWriter::new(f))
            }
            None => None,
        };
        Ok(Self { stderr, file })
    }

    /// True when at least one diagnostic destination is configured.
    pub fn has_output(&self) -> bool {
        self.stderr || self.file.is_some()
    }

    pub fn line(&mut self, line: &str) {
        if self.stderr {
            eprintln!("{line}");
        }
        if let Some(f) = self.file.as_mut() {
            let _ = writeln!(f, "{line}");
            let _ = f.flush();
        }
    }

    /// Emit the final summary. It goes to stderr when `force_stderr` is set
    /// (always for the dry run) or when `--stats-stderr` is active, and to
    /// the stats file whenever one was configured.
    pub fn summary(&mut self, line: &str, force_stderr: bool) {
        if self.stderr || force_stderr {
            eprintln!("{line}");
        }
        if let Some(f) = self.file.as_mut() {
            let _ = writeln!(f, "{line}");
            let _ = f.flush();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_info() -> SummaryInfo<'static> {
        SummaryInfo {
            mode: "dry-run",
            codec: "zlib-rgb",
            codec_mode: "zlib-rgb",
            delta_mode: "auto",
            delta_active: false,
            tmux: false,
            elapsed: Duration::from_millis(1500),
            wall: Some(Duration::from_millis(120)),
            target_size: Some(Size::new(800, 450)),
            target_fps: 10,
            max_kbps: 800,
        }
    }

    #[test]
    fn stats_accumulates_totals_and_ratios() {
        let mut s = Stats {
            frames_captured: 3,
            ..Default::default()
        };
        s.record_frame(
            false,
            1_000_000,
            100_000,
            140_000,
            Duration::from_millis(10),
            Duration::from_millis(5),
        );
        s.record_frame(
            true,
            100_000,
            20_000,
            28_000,
            Duration::from_millis(2),
            Duration::from_millis(1),
        );
        s.record_skipped();
        s.record_dropped();
        assert_eq!(s.frames_sent, 2);
        assert_eq!(s.frames_full, 1);
        assert_eq!(s.frames_delta, 1);
        assert_eq!(s.frames_skipped, 1);
        assert_eq!(s.frames_dropped, 1);
        assert_eq!(s.raw_bytes, 1_100_000);
        assert_eq!(s.encoded_bytes, 120_000);
        assert_eq!(s.wire_bytes, 168_000);
        assert!((s.compression_ratio() - 1_100_000.0 / 120_000.0).abs() < 1e-9);
        assert!((s.wire_ratio() - 1_100_000.0 / 168_000.0).abs() < 1e-9);
    }

    #[test]
    fn summary_line_contains_expected_fields() {
        let mut s = Stats {
            frames_captured: 15,
            ..Default::default()
        };
        s.record_frame(
            false,
            1_000_000,
            100_000,
            150_000,
            Duration::from_millis(10),
            Duration::from_millis(5),
        );
        let line = summary_line(&s, &sample_info());
        for needle in [
            "term-mirror summary:",
            "mode=dry-run",
            "codec=zlib-rgb",
            "delta=auto",
            "tmux=false",
            "frames=15",
            "sent=1",
            "full=1",
            "delta_frames=0",
            "skipped=0",
            "raw_bytes=1000000",
            "encoded_bytes=100000",
            "wire_bytes=150000",
            "compression_ratio=10.00",
            "elapsed_ms=1500",
            "kbps=800.0",
            "size=800x450",
            "target_fps=10",
            "max_kbps=800",
            "wall_ms=120",
            "avg_encode_ms=10.00",
            "avg_send_ms=5.00",
        ] {
            assert!(line.contains(needle), "missing {needle:?} in {line}");
        }
    }

    #[test]
    fn summary_line_handles_no_sent_frames() {
        let s = Stats::default();
        let line = summary_line(&s, &sample_info());
        assert!(line.contains("size=800x450"));
        assert!(line.contains("compression_ratio=0.00"));
        assert!(line.contains("fps=0.0"));
        assert!(!line.contains("avg_encode_ms"));
    }

    #[test]
    fn summary_without_size_or_wall() {
        let s = Stats::default();
        let mut info = sample_info();
        info.target_size = None;
        info.wall = None;
        let line = summary_line(&s, &info);
        assert!(line.contains("size=n/a"));
        assert!(!line.contains("wall_ms"));
    }

    #[test]
    fn periodic_line_has_rates() {
        let mut s = Stats {
            frames_captured: 10,
            frames_sent: 5,
            frames_skipped: 5,
            ..Default::default()
        };
        s.record_frame(
            true,
            200_000,
            40_000,
            60_000,
            Duration::ZERO,
            Duration::ZERO,
        );
        let line = s.periodic_line(Duration::from_secs(2));
        assert!(line.starts_with("[stats] t=2.0s"));
        assert!(line.contains("fps=5.0"));
        assert!(line.contains("skipped=5"));
        assert!(line.contains("delta=1"));
        assert!(line.contains("kbps=240.0"));
        assert!(line.contains("KBps=30.0"));
    }

    #[test]
    fn sink_writes_to_file() {
        let path =
            std::env::temp_dir().join(format!("term-mirror-stats-test-{}.log", std::process::id()));
        {
            let mut sink = StatsSink::new(false, Some(&path)).unwrap();
            sink.line("line-one");
            sink.line("line-two");
        }
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(text, "line-one\nline-two\n");
        let _ = std::fs::remove_file(&path);
    }
}
