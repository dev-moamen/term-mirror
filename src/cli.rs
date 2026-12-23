//! Command-line interface (clap derive) and validated runtime configuration.

use std::path::PathBuf;

use anyhow::{Result, bail};
use clap::{Parser, ValueEnum};

use crate::codec::Codec;
use crate::geometry::Rect;
use crate::imageops::Filter;
use crate::pipeline::CodecMode;
use crate::protocol::tmux::TmuxMode;

/// Low-bandwidth live screen mirroring over SSH using the Kitty graphics
/// protocol (Kitty, Ghostty, WezTerm).
#[derive(Debug, Parser, Clone)]
#[command(
    name = "term-mirror",
    version,
    about = "Live screen mirroring in the terminal over SSH via the Kitty graphics protocol",
    long_about = None
)]
pub struct Cli {
    /// Payload codec: compressed 24-bit RGB (`zlib-rgb`), PNG, or `auto`
    /// (pick whichever is smaller for each frame).
    #[arg(long, value_enum, default_value_t = CodecArg::ZlibRgb)]
    pub codec: CodecArg,

    /// Deflate/zlib compression level (0 = store .. 9 = best).
    #[arg(long, value_name = "0..9", default_value_t = 1, value_parser = clap::value_parser!(u32).range(0..=9))]
    pub zlib_level: u32,

    /// Downscale factor applied to captured frames (0.05..=1.0).
    #[arg(long, value_name = "FLOAT", default_value_t = 0.5)]
    pub scale: f64,

    /// Maximum encoded frame width in pixels.
    #[arg(long, value_name = "INT")]
    pub max_width: Option<u32>,

    /// Maximum encoded frame height in pixels.
    #[arg(long, value_name = "INT")]
    pub max_height: Option<u32>,

    /// Resampling filter used when downscaling.
    #[arg(long, value_enum, default_value_t = FilterArg::Triangle)]
    pub filter: FilterArg,

    /// Zero the lowest N bits of every RGB channel (0 disables).
    #[arg(long, value_name = "0..7", default_value_t = 0, value_parser = clap::value_parser!(u8).range(0..=7))]
    pub quantize: u8,

    /// Per-channel difference below/equal to this is ignored by static-frame
    /// detection and dirty-rectangle calculation (0 = exact).
    #[arg(long, value_name = "0..255", default_value_t = 0)]
    pub diff_threshold: u8,

    /// Dirty-rectangle delta updates: `auto` enables them only when the
    /// terminal confirmed support via the startup probe and the dirty box is
    /// small; `on` requires support; `off` always sends full frames.
    #[arg(long, value_enum, default_value_t = DeltaArg::Auto)]
    pub delta: DeltaArg,

    /// Bandwidth cap in kilobits per second (1 kbps = 1000 bits/s; 0 = unlimited).
    #[arg(long, value_name = "INT", default_value_t = 0)]
    pub max_kbps: u64,

    /// Target frames per second (1..=60). Adjusted at runtime with `[` / `]`.
    #[arg(long, value_name = "INT", default_value_t = 10, value_parser = clap::value_parser!(u32).range(1..=60))]
    pub fps: u32,

    /// List available monitors and exit.
    #[arg(long)]
    pub list_monitors: bool,

    /// Monitor index to capture (defaults to the primary monitor).
    #[arg(long, value_name = "INT")]
    pub monitor: Option<usize>,

    /// Capture only a region of the monitor, as X,Y,W,H in pixels of the
    /// captured image (for example `--region 0,0,1280,720`).
    #[arg(long, value_name = "X,Y,W,H", value_parser = parse_region)]
    pub region: Option<Rect>,

    /// tmux/screen passthrough wrapping: `auto` enables when `TMUX` is set or
    /// `TERM` starts with tmux/screen.
    #[arg(long, value_enum, default_value_t = TmuxArg::Auto)]
    pub tmux: TmuxArg,

    /// Write periodic and final diagnostics to stderr.
    #[arg(long)]
    pub stats_stderr: bool,

    /// Append periodic and final diagnostics to this file.
    #[arg(long, value_name = "PATH")]
    pub stats_file: Option<PathBuf>,

    /// Render N synthetic frames to stdout through the real encoder and wire
    /// protocol using a virtual clock, then print a summary to stderr and exit.
    #[arg(long, value_name = "INT", value_parser = clap::value_parser!(u32).range(1..=1_000_000))]
    pub dry_run_frames: Option<u32>,

    /// Use the built-in animated synthetic source instead of capturing the
    /// real screen.
    #[arg(long)]
    pub synthetic: bool,

    /// Force a full keyframe every N transmitted frames while delta updates
    /// are active (0 disables periodic keyframes).
    #[arg(long, value_name = "INT", default_value_t = 60)]
    pub keyframe_interval: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum CodecArg {
    #[value(name = "zlib-rgb")]
    ZlibRgb,
    #[value(name = "png")]
    Png,
    #[value(name = "auto")]
    Auto,
}

impl CodecArg {
    pub fn name(self) -> &'static str {
        match self {
            CodecArg::ZlibRgb => "zlib-rgb",
            CodecArg::Png => "png",
            CodecArg::Auto => "auto",
        }
    }
}

impl CodecArg {
    pub fn to_mode(self) -> CodecMode {
        match self {
            CodecArg::ZlibRgb => CodecMode::Fixed(Codec::ZlibRgb),
            CodecArg::Png => CodecMode::Fixed(Codec::Png),
            CodecArg::Auto => CodecMode::Auto,
        }
    }

    pub fn to_codec(self) -> Option<Codec> {
        match self {
            CodecArg::ZlibRgb => Some(Codec::ZlibRgb),
            CodecArg::Png => Some(Codec::Png),
            CodecArg::Auto => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum FilterArg {
    Nearest,
    Triangle,
    Lanczos3,
}

impl FilterArg {
    pub fn to_filter(self) -> Filter {
        match self {
            FilterArg::Nearest => Filter::Nearest,
            FilterArg::Triangle => Filter::Triangle,
            FilterArg::Lanczos3 => Filter::Lanczos3,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum DeltaArg {
    Auto,
    On,
    Off,
}

impl DeltaArg {
    pub fn name(self) -> &'static str {
        match self {
            DeltaArg::Auto => "auto",
            DeltaArg::On => "on",
            DeltaArg::Off => "off",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum TmuxArg {
    Auto,
    On,
    Off,
}

impl TmuxArg {
    pub fn to_mode(self) -> TmuxMode {
        match self {
            TmuxArg::Auto => TmuxMode::Auto,
            TmuxArg::On => TmuxMode::On,
            TmuxArg::Off => TmuxMode::Off,
        }
    }
}

/// Parse `X,Y,W,H` into a [`Rect`]. Width and height must be non-zero.
pub fn parse_region(s: &str) -> Result<Rect, String> {
    let parts: Vec<&str> = s.split(',').collect();
    if parts.len() != 4 {
        return Err(format!(
            "expected X,Y,W,H (four comma-separated integers), got {s:?}"
        ));
    }
    let mut nums = [0u32; 4];
    for (i, part) in parts.iter().enumerate() {
        nums[i] = part
            .trim()
            .parse::<u32>()
            .map_err(|_| format!("invalid integer {:?} in region {s:?}", part.trim()))?;
    }
    let rect = Rect::new(nums[0], nums[1], nums[2], nums[3]);
    if rect.w == 0 || rect.h == 0 {
        return Err(format!(
            "region width and height must be greater than zero, got {s:?}"
        ));
    }
    Ok(rect)
}

impl Cli {
    /// Cross-flag validation beyond clap's per-argument parsers.
    pub fn validate(&self) -> Result<()> {
        if !self.scale.is_finite() || !(0.05..=1.0).contains(&self.scale) {
            bail!(
                "--scale must be between 0.05 and 1.0 inclusive, got {}",
                self.scale
            );
        }
        if self.quantize > 7 {
            bail!(
                "--quantize must be between 0 and 7 inclusive, got {}",
                self.quantize
            );
        }
        if !(1..=60).contains(&self.fps) {
            bail!("--fps must be between 1 and 60 inclusive, got {}", self.fps);
        }
        if self.zlib_level > 9 {
            bail!(
                "--zlib-level must be between 0 and 9 inclusive, got {}",
                self.zlib_level
            );
        }
        if self.max_width == Some(0) {
            bail!("--max-width must be at least 1");
        }
        if self.max_height == Some(0) {
            bail!("--max-height must be at least 1");
        }
        if self.monitor.is_some() && self.synthetic {
            // Not an error, but the monitor flag is simply ignored in
            // synthetic/dry-run modes; only reject when it could never apply.
        }
        Ok(())
    }

    /// True when this invocation renders the deterministic dry run.
    pub fn is_dry_run(&self) -> bool {
        self.dry_run_frames.is_some()
    }

    /// True when frames come from the synthetic source (live synthetic or
    /// dry run).
    pub fn uses_synthetic(&self) -> bool {
        self.synthetic || self.is_dry_run()
    }

    /// The final configured codec mode.
    pub fn codec_mode(&self) -> CodecMode {
        self.codec.to_mode()
    }

    pub fn filter(&self) -> Filter {
        self.filter.to_filter()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Cli {
        Cli::try_parse_from(std::iter::once("term-mirror").chain(args.iter().copied()))
            .unwrap_or_else(|e| panic!("failed to parse {args:?}: {e}"))
    }

    #[test]
    fn defaults_match_contract() {
        let cli = parse(&[]);
        assert_eq!(cli.codec, CodecArg::ZlibRgb);
        assert_eq!(cli.zlib_level, 1);
        assert_eq!(cli.scale, 0.5);
        assert_eq!(cli.max_width, None);
        assert_eq!(cli.max_height, None);
        assert_eq!(cli.filter, FilterArg::Triangle);
        assert_eq!(cli.quantize, 0);
        assert_eq!(cli.diff_threshold, 0);
        assert_eq!(cli.delta, DeltaArg::Auto);
        assert_eq!(cli.max_kbps, 0);
        assert_eq!(cli.fps, 10);
        assert!(!cli.list_monitors);
        assert_eq!(cli.monitor, None);
        assert_eq!(cli.region, None);
        assert_eq!(cli.tmux, TmuxArg::Auto);
        assert!(!cli.stats_stderr);
        assert_eq!(cli.stats_file, None);
        assert_eq!(cli.dry_run_frames, None);
        assert!(!cli.synthetic);
        assert_eq!(cli.keyframe_interval, 60);
        cli.validate().unwrap();
    }

    #[test]
    fn parses_full_explicit_command_line() {
        let cli = parse(&[
            "--codec",
            "png",
            "--zlib-level",
            "6",
            "--scale",
            "0.25",
            "--max-width",
            "640",
            "--max-height",
            "360",
            "--filter",
            "lanczos3",
            "--quantize",
            "3",
            "--diff-threshold",
            "12",
            "--delta",
            "on",
            "--max-kbps",
            "500",
            "--fps",
            "15",
            "--monitor",
            "2",
            "--region",
            "10,20,300,200",
            "--tmux",
            "on",
            "--stats-stderr",
            "--stats-file",
            "/tmp/mirror.log",
            "--keyframe-interval",
            "30",
            "--synthetic",
        ]);
        cli.validate().unwrap();
        assert_eq!(cli.codec, CodecArg::Png);
        assert_eq!(cli.zlib_level, 6);
        assert_eq!(cli.scale, 0.25);
        assert_eq!(cli.max_width, Some(640));
        assert_eq!(cli.max_height, Some(360));
        assert_eq!(cli.filter.to_filter(), Filter::Lanczos3);
        assert_eq!(cli.quantize, 3);
        assert_eq!(cli.diff_threshold, 12);
        assert_eq!(cli.delta, DeltaArg::On);
        assert_eq!(cli.max_kbps, 500);
        assert_eq!(cli.fps, 15);
        assert_eq!(cli.monitor, Some(2));
        assert_eq!(cli.region, Some(Rect::new(10, 20, 300, 200)));
        assert_eq!(cli.tmux, TmuxArg::On);
        assert!(cli.stats_stderr);
        assert_eq!(
            cli.stats_file.as_deref(),
            Some(std::path::Path::new("/tmp/mirror.log"))
        );
        assert_eq!(cli.dry_run_frames, None);
        assert!(cli.synthetic);
    }

    #[test]
    fn codec_and_tmux_value_names() {
        assert_eq!(parse(&["--codec", "zlib-rgb"]).codec, CodecArg::ZlibRgb);
        assert_eq!(parse(&["--codec", "auto"]).codec, CodecArg::Auto);
        assert_eq!(parse(&["--tmux", "off"]).tmux, TmuxArg::Off);
        assert_eq!(parse(&["--tmux", "auto"]).tmux, TmuxArg::Auto);
        assert_eq!(parse(&["--delta", "off"]).delta, DeltaArg::Off);
        assert_eq!(parse(&["--filter", "nearest"]).filter, FilterArg::Nearest);
        assert!(Cli::try_parse_from(["term-mirror", "--codec", "bogus"]).is_err());
        assert!(Cli::try_parse_from(["term-mirror", "--filter", "cubic"]).is_err());
        assert!(Cli::try_parse_from(["term-mirror", "--delta", "yes"]).is_err());
        assert!(Cli::try_parse_from(["term-mirror", "--tmux", "yes"]).is_err());
    }

    #[test]
    fn clap_ranges_reject_out_of_range_numbers() {
        assert!(Cli::try_parse_from(["term-mirror", "--fps", "0"]).is_err());
        assert!(Cli::try_parse_from(["term-mirror", "--fps", "61"]).is_err());
        assert!(Cli::try_parse_from(["term-mirror", "--zlib-level", "10"]).is_err());
        assert!(Cli::try_parse_from(["term-mirror", "--quantize", "8"]).is_err());
        assert!(Cli::try_parse_from(["term-mirror", "--diff-threshold", "256"]).is_err());
        assert!(Cli::try_parse_from(["term-mirror", "--dry-run-frames", "0"]).is_err());
    }

    #[test]
    fn validate_rejects_bad_scale_and_bounds() {
        for bad in ["0", "0.01", "1.5", "-0.5", "NaN", "inf"] {
            let arg = format!("--scale={bad}");
            let res = Cli::try_parse_from(["term-mirror", arg.as_str()]);
            // clap itself may reject the literal (e.g. -0.5) before validation.
            if let Ok(cli) = res {
                assert!(cli.validate().is_err(), "scale {bad} should fail");
            }
        }
        for good in ["0.05", "0.5", "1.0"] {
            parse(&["--scale", good]).validate().unwrap();
        }
        assert!(parse(&["--max-width", "0"]).validate().is_err());
        assert!(parse(&["--max-height", "0"]).validate().is_err());
    }

    #[test]
    fn region_parser_accepts_valid_and_rejects_malformed() {
        assert_eq!(
            parse_region("0,0,1280,720").unwrap(),
            Rect::new(0, 0, 1280, 720)
        );
        assert_eq!(
            parse_region(" 5 , 6 , 7 , 8 ").unwrap(),
            Rect::new(5, 6, 7, 8)
        );
        for bad in [
            "",
            "1,2,3",
            "1,2,3,4,5",
            "a,b,c,d",
            "1,2,0,4",
            "1,2,4,0",
            "-1,2,3,4",
            "1;2;3;4",
        ] {
            assert!(parse_region(bad).is_err(), "region {bad:?} should fail");
        }
        assert!(Cli::try_parse_from(["term-mirror", "--region", "1,2,3"]).is_err());
    }

    #[test]
    fn helper_predicates() {
        let live = parse(&[]);
        assert!(!live.is_dry_run());
        assert!(!live.uses_synthetic());
        let syn = parse(&["--synthetic"]);
        assert!(syn.uses_synthetic());
        let dry = parse(&["--dry-run-frames", "5"]);
        assert!(dry.is_dry_run());
        assert!(dry.uses_synthetic());
        assert_eq!(dry.codec_mode(), CodecMode::Fixed(Codec::ZlibRgb));
        assert_eq!(
            parse(&["--codec", "png"]).codec_mode(),
            CodecMode::Fixed(Codec::Png)
        );
        assert_eq!(parse(&["--codec", "auto"]).codec_mode(), CodecMode::Auto);
        assert_eq!(parse(&["--codec", "auto"]).codec.to_codec(), None);
    }
}
