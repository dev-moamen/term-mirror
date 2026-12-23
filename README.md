# term-mirror

Low-bandwidth **live screen mirroring inside your terminal** over SSH.

`term-mirror` captures a monitor (or a region of one), downscales and compresses each frame, and renders it natively in the terminal using the
[Kitty graphics protocol](https://sw.kovidgoyal.net/kitty/graphics-protocol/) (direct transmission, `t=d`). It is designed for SSH sessions: the
wire format is plain escape sequences on stdout, dirty-rectangle deltas and frame skipping cut bandwidth, and adaptive pacing plus `--max-kbps`
keep slow links responsive.

It works in terminals that implement the Kitty graphics protocol: **Kitty**, **Ghostty**, **WezTerm**, and inside **tmux** (3.3+) with
passthrough enabled.

```
┌──────────────────────── remote host ─────────────────────────┐
│ term-mirror                                                  │
│   capture (xcap / portal / synthetic)                        │
│     → RGBA→RGB → resize/scale → quantize                     │
│     → unchanged-frame skip → dirty-rect delta or full frame  │
│     → zlib-rgb / png / auto encode                           │
│     → base64 → ≤4096-char APC chunks (t=d, q=2, i=1, p=1)    │
│     → ^[[?2026h … ^[[?2026l  (optional tmux DCS wrapping)    │
└──────────────────────────────┬───────────────────────────────┘
                               │ SSH (stdout)
                    local terminal (Kitty / Ghostty / WezTerm)
```

## Quick start

```sh
# Build (see "Building" for system packages)
cargo build --release

# Run on the machine whose screen you want to mirror (stdout must be a TTY):
./target/release/term-mirror

# Typical SSH usage — the -t allocates the remote TTY that term-mirror needs:
ssh -t user@host './term-mirror --max-kbps 500 --fps 5 --scale 0.35'

# Pick a codec, limit size, list monitors, mirror one region:
./target/release/term-mirror --codec png --max-width 960 --fps 8
./target/release/term-mirror --list-monitors
./target/release/term-mirror --monitor 1 --region 0,0,1280,720

# Headless, deterministic wire-format dry run (synthetic frames):
./target/release/term-mirror --synthetic --dry-run-frames 15 --codec zlib-rgb > /dev/null
./target/release/term-mirror --dry-run-frames 15 --codec png > /dev/null
```

**Which machine captures?** `term-mirror` captures the screen of the machine where it runs. Run it on the remote host (via `ssh -t`) to mirror
the remote screen into your local graphics-capable terminal. The terminal emulator on the *viewing* side must support Kitty graphics; the
remote host does not need a graphics-capable terminal, only a display session to capture from.

## Hotkeys

| Key | Action |
| --- | --- |
| `q`, `Esc`, `Ctrl+C` | Quit (restores the terminal and deletes uploaded images) |
| `p`, `Space` | Pause / resume (resume requests a fresh full keyframe) |
| `c` | Cycle codec between `zlib-rgb` and `png` (forces a full keyframe) |
| `r` | Force a full keyframe now; while paused, emit exactly one full frame |
| `[` / `]` | Decrease / increase target FPS (1..=60) |

Diagnostics are never printed to stdout while rendering; only terminal control sequences and frames are written there. Use `--stats-stderr`
and/or `--stats-file PATH` for periodic stats and the final summary.

## Options

| Flag | Default | Meaning |
| --- | --- | --- |
| `--codec {zlib-rgb,png,auto}` | `zlib-rgb` | `zlib-rgb`: 24-bit RGB (`f=24,o=z`, RFC 1950 zlib). `png`: RGB8 PNG (`f=100`). `auto`: encode with both and send the smaller payload each frame. |
| `--zlib-level 0..9` | `1` | Deflate level for both zlib-rgb and PNG (0 = store, 9 = best). |
| `--scale FLOAT` | `0.5` | Downscale factor applied to the captured frame (0.05..=1.0; never upscales). |
| `--max-width INT` | none | Maximum encoded frame width in pixels (aspect preserved). |
| `--max-height INT` | none | Maximum encoded frame height in pixels (aspect preserved). |
| `--filter {nearest,triangle,lanczos3}` | `triangle` | Resampling filter when downscaling. |
| `--quantize 0..7` | `0` | Zero the lowest N bits of every RGB channel (mask `0xFF << N`); helps flat content compress and can make more frames identical. |
| `--diff-threshold 0..255` | `0` | Per-channel difference ignored by static-frame detection and dirty-rect calculation (0 = exact). |
| `--delta {auto,on,off}` | `auto` | Dirty-rectangle updates (`a=f,r=1,X=1`). `auto`: only if the terminal confirmed support via the probe **and** the dirty bounding box is under 60% of the frame. `on`: use deltas whenever support was confirmed (even large boxes). `off`: always full frames. If support is not confirmed, all modes fall back to full frames. |
| `--keyframe-interval INT` | `60` | While deltas are active, force a full keyframe after this many delta frames (0 disables periodic keyframes). |
| `--max-kbps INT` | `0` | Bandwidth cap in kilobits/s (1 kbps = 1000 bits/s). Rolling one-second window: no one-second span carries more than `max-kbps/8*1000` wire bytes. 0 = unlimited. |
| `--fps INT` | `10` | Target FPS (1..=60). Adaptive pacing multiplies the interval up to 4× if terminal writes are slow, and recovers after a fast streak. |
| `--list-monitors` | | Print available monitors (`[index*]` marks the primary) and exit. |
| `--monitor INT` | primary | Monitor index to capture (from `--list-monitors`). |
| `--region X,Y,W,H` | full monitor | Capture only this pixel rectangle of the monitor's captured image (width/height must be > 0; clipped to the image bounds). |
| `--tmux {auto,on,off}` | `auto` | Wrap every Kitty APC in tmux/screen DCS passthrough. `auto` enables when `TMUX` is non-empty or `TERM` starts with `tmux`/`screen`. |
| `--stats-stderr` | off | Write periodic (every 5 s) and final stats to stderr. |
| `--stats-file PATH` | none | Also write periodic stats and the final summary to `PATH`. |
| `--dry-run-frames INT` | none | Render INT synthetic frames through the real encoder/protocol using a virtual clock and write the raw wire stream to stdout; a summary is always printed to stderr. No TTY, no display, no sleeps. |
| `--synthetic` | off | Use the built-in animated synthetic screen (1600×900: static gradient + colour bars, bouncing square, 7-segment frame counter, progress bar) instead of capturing a real monitor. Works with live mode and the dry run. |

`--scale`, `--max-width`/`--max-height`, and the terminal's available pixel area are applied in that order; the final size is always
aspect-preserving, rounded down to whole pixels, and clamped to at least 1×1. Placement is `c=<cols>,r=<rows>` computed from the target image
size and the terminal cell size (from `TIOCGWINSZ` pixel fields, the `CSI 14 t` probe reply, or a 10×20 px fallback).

## Terminal wire protocol

Every transmitted **frame** is one complete synchronized-output group:

```
^[[?2026h [^[_Ga=d,d=I,i=1,q=2^[\ ^[[H if full frame] <APC>… <APC> ^[[?2026l
```

* **Direct transmission only**: `t=d` on every image command. Never `t=f`, `t=t` or `t=s`.
* **Silent streaming**: `q=2` on every streaming image command and every per-frame/final image delete; the startup feature query deliberately
  has no `q` because its reply is needed.
* **Fixed image id and placement id**: `i=1` is reused for the lifetime of the session, and each full-frame placement uses placement id
  `p=1`; the final image is deleted on exit so nothing leaks.
* **Replace, never stack (full frames)**: before re-transmitting image data for `i=1`, a full frame first deletes the existing image and all
  its placements with `^[_Ga=d,d=I,i=1,q=2^[\` (uppercase `I` frees the old data too, `q=2` is silent). It then homes the cursor with
  `^[[H` and sends the chunked `a=T` placement for `i=1,p=1`. The delete and the new placement are inside the **same** synchronized-output
  group, so the terminal commits them atomically and the preview is replaced in place without flicker or stacking. (The protocol notes that a
  client should delete an existing image/placements before re-transmitting data under the same id; doing it explicitly makes streaming
  correct on strict implementations as well as on Kitty, which would also tolerate a bare re-transmit. A fixed placement id alone would
  replace a placement with the same `(i,p)` pair, but the delete guarantees the old image data itself is dropped.)
* **Strict chunking**: the payload is base64-encoded *first*, then split into chunks of at most 4096 base64 characters. Every non-final chunk
  is exactly 4096 characters (a multiple of 4); the final chunk may be shorter. Non-final chunks carry `m=1`, the final chunk `m=0`.
  Control keys appear only on the first chunk; continuation chunks carry only `m=1`/`m=0`:
  `^[_G<control>,m=1;<b64>^[\` then `^[_Gm=1;<b64>^[\` … `^[_Gm=0;<b64>^[\`.
* **Full frames** place the image with `a=T` and include `c=<cols>,r=<rows>`. Before placing a full frame the cursor is moved to the top-left
  cell with `^[[H`; the protocol's `C=1` cursor policy is never used.
  * zlib-rgb: `a=T,t=d,i=1,p=1,q=2,f=24,o=z,s=<w>,v=<h>,c=<cols>,r=<rows>`
  * png: `a=T,t=d,i=1,p=1,q=2,f=100,c=<cols>,r=<rows>` (dimensions come from the PNG header; `s,v,o` are omitted)
* **Delta frames** overwrite only the dirty rectangle of image `i=1` in place and neither delete the image nor move the cursor:
  * zlib-rgb: `a=f,t=d,i=1,r=1,X=1,q=2,f=24,o=z,x=<x>,y=<y>,s=<rect_w>,v=<rect_h>`
  * png: `a=f,t=d,i=1,r=1,X=1,q=2,f=100,x=<x>,y=<y>`
* `x,y` and `s,v` are in pixels of the encoded frame (the root image); the rectangle is always inside the frame.
* **Synchronized output** markers `^[[?2026h`/`^[[?2026l` wrap each complete frame emission, are never nested, and are never wrapped in tmux
  passthrough.

### Startup and teardown

1. Enter raw mode.
2. **Probe capabilities** (Unix): write the feature query `^[_Ga=q,i=31,e=f,r=1,X=1^[\`, then `^[[c` (Primary DA1) and `^[[14t` (text-area
   pixel size), and collect replies from stdin for a short bounded window (~250 ms, stopping as soon as DA1 and the pixel reply arrive;
   leftover reply bytes are drained so they cannot be mistaken for key presses later).
3. Enter the alternate screen, hide the cursor, clear once and home the cursor: `^[[?1049h^[[?25l^[[2J^[[H`.
4. Render frames until the user quits or an error occurs.

On exit (`q`, `Esc`, `Ctrl+C`, a panic via the panic hook, or a runtime error unwinding through `Drop`), the teardown sequence is:

```
^[_Ga=d,d=a,q=2^[\                    (tmux-wrapped when active)
^[[?2026l^[[0m^[[?25h^[[?1049l        (raw, never tmux-wrapped)
```

then raw mode is disabled and stdout is flushed. Cleanup is idempotent and runs at most once per process.

### Feature probing and delta fallback

The feature query asks the terminal to confirm animation-frame overwrite composition (`a=f` with `r=1`, `X=1`). Delta updates are enabled
**only** when a reply to that query arrives **before** the DA1 reply and contains all of `e=f`, `r=1`, and `X=1` (key order does not matter;
keys are accepted before `;OK` or after it). Partial replies (missing `X=1`, `r=1`, or `e=f`), unrelated graphics replies, or a DA1-only
reply all mean "fallback": every frame is sent as a full `a=T` placement on `i=1`.

* Kitty implements the query from **0.50.0** onward. Kitty ≤ 0.49 (including 0.49.2) rejects the unknown `e` key, logs a harmless
  `[PARSE ERROR] Malformed GraphicsCommand control block, invalid key character: 0x65` line in its own log, answers DA1, and receives
  full frames.
* Other terminals that support Kitty graphics but not the feature query also get automatic full-frame fallback.

Full keyframes are sent for the first frame, after a resize, after a codec switch (`c` or `--codec` change path), after resume from pause,
on `r`, and periodically every `--keyframe-interval` delta frames. Unchanged frames (all channel differences ≤ `--diff-threshold`) are
skipped completely to save bandwidth.

### tmux / screen passthrough

With tmux passthrough active, every Kitty APC (feature query, per-frame image delete, image chunks, final image delete) is wrapped
individually as:

```
ESC P tmux; <APC with every 0x1b byte doubled> ESC \
```

Synchronized-output markers and plain cursor/alternate-screen sequences are emitted raw outside the wrappers.

**tmux 3.3+ requires this in your tmux configuration:**

```tmux
set -g allow-passthrough on
```

Then reload (`tmux source-file ~/.tmux.conf`) or restart tmux. `tmux show -g allow-passthrough` should report `on`.

* Auto-detection (`--tmux auto`): passthrough is enabled when `TMUX` is set and non-empty, or `TERM` starts with `tmux` or `screen`.
* If you run `term-mirror` inside tmux on the **remote** host, the wrapped sequences are forwarded by the remote tmux through SSH to your
  local graphics-capable terminal. The *local* terminal (e.g. Kitty on your laptop) is what renders them, and the remote tmux needs
  `allow-passthrough on`.
* Inside tmux, tmux itself must pass query replies back through passthrough for the feature probe to confirm delta support. If replies are
  consumed or altered by the multiplexer, term-mirror falls back to full frames automatically.
* Use `--tmux off` when a multiplexer is not actually in the path (e.g. you want raw output for a custom wrapper), or `--tmux on` to force
  wrapping.

## Terminal compatibility

| Terminal / multiplexer | Graphics rendering | Dirty-rect deltas (`a=f,r=1,X=1`) | Notes |
| --- | --- | --- | --- |
| Kitty ≥ 0.50 | Yes | Yes, when the feature reply confirms | Full feature query support. |
| Kitty < 0.50 (verified 0.49.2) | Yes | No — full frames | Rejects the `e` key in the probe; logs a harmless parse-error line in its own log; DA1-only fallback. |
| Ghostty | Kitty graphics protocol | Terminal-dependent; confirmed only if it answers the feature query | Not exercised in this repository's test environment. |
| WezTerm | Kitty graphics protocol | Terminal-dependent; confirmed only if it answers the feature query | Not exercised in this repository's test environment. |
| tmux ≥ 3.3 + a graphics terminal | Yes via DCS passthrough, with `set -g allow-passthrough on` | Only if the reply reaches term-mirror through tmux | `--tmux auto` detects tmux. |
| GNU screen | DCS wrapping is applied when detected | Unlikely / falls back | Not verified; screen passthrough depends on the terminal and screen version. |

Verification status in the development environment (Linux with a GNOME Wayland desktop session and two monitors):

* `cargo test` (128 unit tests) and `cargo clippy --all-targets` pass with no warnings.
* `cargo build --release` succeeds; `--synthetic --dry-run-frames 15` runs for both `zlib-rgb` and `png` were parsed structurally to confirm
  strict base64 chunking, `m` flags, the per-frame delete + `p=1` placement headers, sync framing, and payload decode.
* A PTY harness verified the live loop: startup probe/init ordering, hotkeys, one-shot `r` while paused, codec cycle, tmux wrapping, and
  teardown. Simulated terminal replies verified the confirmed-feature delta path (`a=f` headers, rect extraction, payload decode) both with
  and without tmux.
* A real **Kitty 0.49.2** session ran the live synthetic path at the requested FPS using the full-frame fallback and emitted the expected
  parse-error line for the unsupported probe key. Terminal screenshots taken seconds apart showed the frame counter/colour bars advancing
  inside a **single** image at the same spot (replaced in place, no stacked placements).
* Real screen capture was exercised with a real Kitty window over the GNOME Wayland session: `--monitor 0 --scale 0.25 --fps 2` streamed the
  live desktop at ~1.7–1.8 fps (portal round-trip bound), and `--monitor 1 --region 0,0,2560,720 --scale 0.2` showed the correctly cropped
  right-hand monitor. `--list-monitors` reported both outputs, the portal's temporary PNG was removed after every frame, and `q` produced a
  clean summary and teardown.

## Building

Rust **stable** with the 2024 edition is required (tested with `rustc`/`cargo` 1.100). Build the release binary with:

```sh
cargo build --release
# binary at target/release/term-mirror
```

Dependencies: `xcap` (primary screen capture, isolated behind `CaptureSource`), `image` (PNG + resampling, `png` feature only), `flate2`
(pure-Rust `miniz_oxide` backend, RFC 1950 zlib), `base64`, `clap` (derive), `crossterm`, `libc` (Unix probe poll/read), `anyhow`. On Linux
only, `ashpd` + `zbus` + `pollster` implement the xdg-desktop-portal Screenshot fallback (`capture/portal.rs`) and are already part of
`xcap`'s dependency tree; no extra system libraries beyond `xcap`'s are needed.

### Linux (Debian / Ubuntu)

`xcap` on Linux builds PipeWire bindings with `bindgen` and links `libpipewire-0.3`, plus `libxcb` for X11 capture. Install:

```sh
sudo apt-get install -y \
  build-essential pkg-config clang libclang-dev \
  libpipewire-0.3-dev libspa-0.2-dev \
  libxcb1-dev libxcb-randr0-dev
```

If `pkg-config --cflags libpipewire-0.3` fails, the PipeWire development package is missing. `libpipewire-0.3-dev` normally pulls in
`libspa-0.2-dev`. At runtime the desktop session must be reachable (X11 `DISPLAY`, or a supported Wayland compositor, see below).

Fedora/RHEL names are similar: `gcc pkgconf-pkg-config clang clang-devel pipewire-devel libxcb-devel` (package names vary by release).
Arch: `base-devel clang pkgconf pipewire libxcb`.

### macOS

Install the Xcode command-line tools (or full Xcode) so a linker and system frameworks are available; no third-party packages are needed:

```sh
xcode-select --install
cargo build --release
```

Grant **Screen Recording** permission to the application hosting the terminal session (Terminal.app, iTerm2, Kitty, VS Code, …) in
*System Settings → Privacy & Security → Screen Recording*. Without it macOS returns blank/denied captures or prompts once, and you must
restart the host application after granting access.

### Windows

Install the Rust MSVC toolchain and Visual Studio Build Tools (C++ build tools + Windows SDK), then run `cargo build --release` from a
Developer PowerShell. No pkg-config or extra native libraries are needed beyond what `xcap`/`crossterm` bring in.

**Windows caveat (transparent limitation):** this code path is compile-oriented and has not been exercised here. Capability probing is
Unix-only; on Windows `term-mirror` skips the probe, never enables dirty-rect deltas, and sends full frames using the terminal's cell size
with the 10×20 px fallback cell estimate. `crossterm` key-release events are filtered so hotkeys are not triggered twice.

## Platform limitations (please read)

Screen capture is inherently platform- and session-dependent; `term-mirror` isolates it behind `CaptureSource`/`xcap` and reports capture
errors to stderr after clean terminal teardown. Known constraints:

* **Linux / X11:** capture uses `xcap`'s X11 path (`XGetImage`). It needs `DISPLAY` and permission to read the root window. Works on Xorg
  sessions and XWayland-aware setups.
* **Linux / Wayland:** there is no single universal Wayland screenshot protocol. `term-mirror` tries `xcap` first (compositor-specific
  paths such as wlroots/`wlr-screencopy`, GNOME Shell D-Bus, or the portal). If that cannot capture, on Linux it automatically falls back to
  its own `xdg-desktop-portal` **Screenshot** client (`capture/portal.rs`), which requests a non-interactive full-desktop PNG, crops the
  selected monitor (and `--region`) in software, and deletes the portal's temporary file after each frame. This fallback was verified on
  GNOME Wayland (Mutter), where `xcap` 0.10.2 failed with `Cannot find required wayland protocol`. In practice:
  * A portal-based capture can show a **screen-share/screenshot permission prompt** on some desktops (permission is remembered per session,
    but portal restarts or new sessions may re-prompt). On the verified GNOME setup the non-interactive request worked without a prompt.
  * Each frame is one portal round-trip and is **slow** (roughly 0.3–0.6 s per frame on the verified machine). The effective frame rate is
    therefore around 1–3 fps regardless of a higher `--fps`; the adaptive pacer and the capture-start-relative scheduler avoid adding extra
    idle interval on top of slow captures. For a persistent high-FPS Wayland stream a PipeWire ScreenCast portal session would be required,
    which is not implemented.
  * The portal client authenticates to the D-Bus session bus using the uid the bus daemon sees for this process (mapped through
    `/proc/self/uid_map`), so it also works inside user namespaces/containers where `geteuid()` differs from the outer uid.
  * Some compositors or nested/headless Wayland sessions expose no working capture path at all; capture then fails after clean terminal
    teardown with an error listing both the `xcap` failure and the portal fallback failure.
  * `xcap` selects its backend from session environment variables (`XDG_SESSION_TYPE`, `WAYLAND_DISPLAY`, `DISPLAY`). Running under an
    X11 session (or unsetting `WAYLAND_DISPLAY`/`XDG_SESSION_TYPE=wayland` where XWayland capture works) uses the X11 path instead; this
    depends on your compositor and distribution.
* **Mirroring the screen that shows the preview (self-capture):** a screenshot of a monitor includes everything drawn on it, including the
  terminal running `term-mirror`. If you mirror the monitor that hosts the viewing terminal, each frame contains the previous preview, so you
  see nested/recursive copies of the screen (a "hall of mirrors"). This is not frame stacking—frames still replace one image in place—but it
  makes the picture hard to read. Mirror a different monitor (`--monitor N`), or use `--region` that excludes the viewer's area, or run the
  viewer on another display. Portal screenshots cannot exclude a single window.
* **macOS:** monitor dimensions and `--region` coordinate space follow points in `xcap`'s monitor metadata, while the captured image is in
  **pixels** (`width × scale_factor` on Retina displays). `term-mirror` crops `--region` from the captured image, so region coordinates are
  pixels of the captured image. Capture requires Screen Recording permission (see above); without it capture fails or returns blank frames.
* **Windows:** see the caveat above; desktop capture depends on the active session (locked/secure desktops cannot be captured).
* **Headless servers / CI:** no display, no capture. Use `--synthetic` (live loop in a PTY) or `--dry-run-frames` (no TTY required) to
  exercise the pipeline and wire protocol.
* **Terminal must be local to the viewer:** running term-mirror in a terminal that does not implement Kitty graphics (or piping its stdout
  through a non-passthrough tool) prints escape garbage instead of an image. `--dry-run-frames` is the only mode that intentionally writes a
  raw wire stream to a pipe.
* **High DPI:** cell pixel size comes from `TIOCGWINSZ` pixel fields, the `CSI 14 t` reply, or a conservative 10×20 fallback. Wrong cell
  estimates only change the `c`/`r` placement hint; image content is unaffected.

## Bandwidth tuning

* `--scale 0.5` is the default; `0.25`–`0.35` is usually enough text/UI legibility on a laptop and cuts pixel count by 4–16×. Combine with
  `--max-width` / `--max-height`.
* `--fps 5` or lower over slow links. The adaptive pacer further backs off on slow terminal writes.
* `--max-kbps` enforces a rolling 1-second wire-byte budget; frames waiting on the limiter can be superseded by hotkeys (`c`, `r`, resize,
  pause) without sending stale data.
* `--codec`: `zlib-rgb` avoids PNG filter overhead and is fast; `png` often compresses synthetic/flat UI content better and has lower CPU
  overhead on some images; `auto` encodes both and sends the smaller one (roughly doubles encode CPU).
* `--quantize 2`–`4` zeros low channel bits: visually subtle, improves compression, and lets more pixels fall under `--diff-threshold`.
* `--delta auto` (default) uses dirty-rect overwrite only when the terminal confirms support and the dirty box is under 60% of the frame;
  otherwise a full frame is fresher and often not much larger.
* `--keyframe-interval` controls periodic full-frame repair while deltas are active.

## Statistics

`--stats-stderr` prints periodic lines to stderr every 5 seconds:

```
[stats] t=5.1s fps=4.9 sent=25 full=25 delta=0 skipped=0 dropped=0 kbps=2004.6 KBps=250.58 ratio=27.63x
```

`--stats-file PATH` writes the same lines plus the final summary to a file. On normal exit the summary line is:

```
term-mirror summary: mode=live codec=zlib-rgb codec_mode=zlib-rgb delta=auto delta_active=false tmux=false
frames=13 sent=13 full=13 delta_frames=0 skipped=0 dropped=0 raw_bytes=... encoded_bytes=... wire_bytes=...
compression_ratio=43.87 wire_ratio=32.77 elapsed_ms=2339 fps=5.6 kbps=1465.3 KBps=183.2 target_fps=10 max_kbps=0
size=800x450 wall_ms=2339 avg_encode_ms=16.27 avg_send_ms=0.47
```

* `raw_bytes`: uncompressed RGB bytes fed to the encoder (full frames or extracted dirty rects).
* `encoded_bytes`: compressed payload bytes (zlib stream or PNG file).
* `wire_bytes`: actual bytes written to the terminal, including base64, APC headers, sync markers, cursor-home and tmux DCS wrappers.
* `compression_ratio = raw_bytes / encoded_bytes`; `wire_ratio = raw_bytes / wire_bytes`.
* `frames_dropped` counts frames prepared during a `--max-kbps` wait that became stale due to a hotkey/resize.
* `delta_active` in the summary reports whether deltas are enabled for this run (policy not `off` and the feature probe confirmed support);
  in `--dry-run-frames` it is always `false` because no probe is performed.

## Dry run

`--dry-run-frames N` runs the complete capture→pipeline→encode→wire path on the built-in synthetic source with:

* a deterministic virtual terminal: 160 columns × 45 rows at 10×20 px cells (1600×900 px available), regardless of the real TTY;
* a virtual clock: frame pacing and `--max-kbps` waits advance simulated time with no real sleeps;
* no capability probe, so deltas are disabled and every frame is a full frame;
* stdout = the raw wire bytes (exactly what would be written to the terminal, including tmux DCS wrappers when `--tmux on`/auto detects tmux);
* stderr = periodic lines (if `--stats-stderr`) and always the final summary line.

This makes it easy to inspect or test the protocol without a terminal, display server or SSH connection:

```sh
./target/release/term-mirror --synthetic --dry-run-frames 15 --codec zlib-rgb > /tmp/frames.bin
./target/release/term-mirror --synthetic --dry-run-frames 15 --codec png --scale 0.25 --max-kbps 300 --stats-file /tmp/stats.log > /tmp/frames.bin
```

`--synthetic` without `--dry-run-frames` runs the normal interactive live loop (needs a TTY) with the synthetic screen instead of capturing a
monitor — handy for testing a terminal's graphics support or hotkeys. `--region` crops the synthetic canvas (1600×900) in that mode too.

## Development & tests

```sh
cargo test
cargo clippy --all-targets
cargo build --release
```

Module layout (`src/`):

| Module | Responsibility |
| --- | --- |
| `cli.rs` | clap derive CLI, defaults, range validation, `--region` parser. |
| `geometry.rs` | `Size`/`Rect`, aspect-preserving fit math, `TermGeometry` cell grid and `c`/`r` placement. |
| `diff.rs` | Dirty-rectangle bounding box + threshold/static-frame detection. |
| `imageops.rs` | Alpha stripping, resize with filter selection, low-bit quantization, rect extraction. |
| `codec.rs` | `zlib-rgb` (RFC 1950) and RGB8 PNG encoders; codec names/toggle. |
| `pipeline.rs` | Stateful frame processor: sizing, skip/delta/full decisions, encoding, keyframe scheduling. |
| `protocol/kitty.rs` | APC construction, strict base64 chunking, frame headers, sync framing, init/cleanup sequences. |
| `protocol/tmux.rs` | tmux/screen detection and DCS passthrough wrapping with ESC doubling. |
| `protocol/probe.rs` | Startup reply parser (feature query, partial replies, DA1 fallback, `CSI 14 t` pixel area, tmux-unwrapped replies). |
| `capture/mod.rs` | `CaptureSource` trait and `open_live_source`: probe `xcap`, fall back to the portal on Linux. |
| `capture/synthetic.rs` | Deterministic animated 1600×900 synthetic screen with region crop. |
| `capture/xcap_source.rs` | `xcap` monitor enumeration and `CaptureSource` implementation. |
| `capture/portal.rs` | Linux fallback: xdg-desktop-portal Screenshot client, D-Bus uid mapping, URI decode, monitor/region crop. |
| `pacer.rs` | Adaptive FPS pacer and rolling-window `--max-kbps` rate limiter. |
| `stats.rs` | Counters, periodic lines, summary formatting, stats sink (stderr/file). |
| `term.rs` | Single-writer terminal session, raw mode, Unix poll/read probe, teardown, panic hook. |
| `app.rs` | Dispatch: `--list-monitors`, dry run, live event loop with hotkeys and pending-frame invalidation. |
| `lib.rs` / `main.rs` | Library root and thin binary entry point. |

Unit tests cover strict chunking/multiples of four, control keys on the first chunk only, full/delta/PNG header shapes, synchronized-output and
tmux wrapping with exact ESC doubling, startup probe parsing (full confirmation, key order, payload-side keys, missing `X=1`, missing `r=1`,
missing `e`, DA1-only, reply after DA1, tmux-wrapped replies, pixel area), dirty-rect math (identical → `None`, single pixel, partial
bounding box, full frame, mismatched buffers), zlib-rgb and PNG round-trips for all levels, quantize masking, fit/placement math, adaptive
pacer backoff/recovery, rolling-window rate limiter, stats formatting, synthetic determinism/dirty fraction, the pipeline's
skip/delta/full/keyframe/codec-cycle transitions, and the portal helper routines (`/proc/self/uid_map` mapping, `file://` URI percent
decoding, desktop-to-monitor cropping).
