<div align="center">

<img src="assets/AppIcon.png" alt="TxCaster Icon" width="96" height="96" />

# TxCaster

**Native Rust 4K Local Desktop Theater Player &amp; Smart TV (DLNA / UPnP) Video Caster.**  
Drop any video, play tear-free in 4K HDR on your monitor, or cast to any Smart TV — with 1-click bidirectional handoff at the exact timestamp.

[![Version](https://img.shields.io/badge/version-1.5.0-f59e0b)](https://github.com/tuxie80/txcaster/releases/latest) [![License](https://img.shields.io/badge/license-MIT-b45309)](LICENSE) [![Platforms](https://img.shields.io/badge/platforms-Windows%20%C2%B7%20macOS%20%C2%B7%20Linux-lightgrey)](#download) [![Rust](https://img.shields.io/badge/Rust-2024-orange?logo=rust&logoColor=white)](Cargo.toml) [![Languages](https://img.shields.io/badge/UI-EN%20%C2%B7%20CS%20%C2%B7%20DE-d97706)](#interface--footprint)

**[Website (tuxie.eu/txcaster)](https://tuxie.eu/txcaster)** · **[Documentation](https://tuxie.eu/txcaster/docs/)** · **[GitHub Releases](https://github.com/tuxie80/txcaster/releases/latest)** · **[Sibling: TxPlayer](https://github.com/tuxie80/txplayer)**

</div>

---

<table>
  <tr>
    <th align="center" width="50%">Smart TV / DLNA Caster Mode</th>
    <th align="center" width="50%">Local Desktop Theater Player (4K 60 fps GPU)</th>
  </tr>
  <tr>
    <td align="center" valign="middle"><img src="docs/screenshots/txcaster-smart-tv.jpg" alt="TxCaster Smart TV DLNA Caster Mode" /></td>
    <td align="center" valign="middle"><img src="docs/screenshots/txcaster-local-theater.jpg" alt="TxCaster Local Desktop Theater Player Mode" /></td>
  </tr>
</table>

---

## Technical Overview

| Component | Details |
| :--- | :--- |
| **Stack** | Pure native Rust (`eframe` / `egui 0.37` + `glow` OpenGL) — zero Electron, zero Python, zero runtime bloat |
| **Local Playback Engine** | Dynamic `libmpv` v2 C ABI via `libloading` — zero-copy OpenGL FBO blit, GPU hardware decode (`NVDEC` / `D3D11VA` / `VAAPI` / `VideoToolbox`), BT.2446a HDR→SDR tone-mapping |
| **Smart TV Cast Engine** | Embedded HTTP/1.1 Range (`206`) & chunked stream server + generic UPnP `AVTransport:1` SOAP controller + FFmpeg real-time remux/transcode |
| **Footprint** | ~12 MB standalone portable binary; **zero installer, zero Windows Registry writes, zero background services, zero cloud/telemetry** |
| **Platforms** | Windows (`x86_64`), macOS (`arm64` & `x86_64`), Linux (`x86_64` — X11 & Wayland) |

---

## Core Features

### Dual-Mode Workflow & Bidirectional Handoff
- **Header Mode Switcher (`Smart TV` ↔ `Local`):** Instant switch between Smart TV DLNA casting and the built-in local 4K desktop player.
- **`Throw to TV` (Local → Smart TV):** Pauses local playback, exits fullscreen, and casts straight to your selected Smart TV at the **exact playback second** with the same audio track, subtitle track, and subtitle style.
- **`Pull to PC` (Smart TV → Local):** Stops the TV cleanly and resumes playback locally on your monitor at the **exact timestamp**.

### Local Desktop Theater Player
- **Zero-Copy OpenGL GPU Pipeline:** Renders decoded frames directly into an offscreen OpenGL FBO (`mpv_render_context`) and blits atomically to the swapchain — no CPU frame readback.
- **4-Layer Tear-Free Presentation (Linux X11/Wayland, Windows, macOS):**
  - OpenGL VSync (`SwapInterval = 1`) via `eframe`/`glutin`.
  - Linux X11 driver VBlank enforcement (`__GL_SYNC_TO_VBLANK=1` for NVIDIA, `vblank_mode=3` for Mesa) set before GL context creation so unredirected fullscreen windows never tear (Wayland is tear-free by protocol).
  - Non-blocking `MPV_RENDER_PARAM_BLOCK_FOR_TARGET_TIME = 0` so `libmpv` never contends with the host VSync loop.
  - Anti-judder frame pacing (`video-sync=display-resample`, `interpolation=yes`, `tscale=oversample`) eliminating 24 fps-on-60 Hz stutter.
- **True Fullscreen & Auto-Hiding HUD:** `F` or double-click toggles borderless fullscreen; HUD overlay and mouse cursor auto-hide after 2.6 s of idle playback.
- **Live Color & HDR Studio (Zero-Restart GPU Shaders):** Tune HDR → SDR tone-mapping live (`BT.2390` default, `Mobius`, `Hable`, `BT.2446a`, `Reinhard`, `Clip`), Highlight Desaturation, Target Peak Nits, Monitor Gamut (`Auto`, `OS ICC Profile` for wide-gamut displays, `sRGB / Rec.709`, `DCI-P3`), plus Brightness, Contrast, Saturation, Gamma, Hue, Sharpen, Deband, and 5 one-click presets (`Reference`, `OLED Match`, `ICC Fix`, `Vivid`, `Night`).
- **Full Right-Click Context Menu:** Switch audio tracks, speaker downmix (`5.1 → 2.0`), subtitle tracks, load `.srt`, open live Subtitle Style & Color/HDR studios, jump MKV chapters or `Skip Intro`, pick Recent videos, adjust audio/subtitle sync (`±ms`), change aspect ratio (`Auto` / `16:9` / `21:9` / `4:3`), toggle GPU decoding (`hwdec`) & deinterlacing, playback speed (`0.5×–2.5×`), screenshots, Prev/Next video in folder, fullscreen, always-on-top, and `Throw to TV`.
- **Series & Everyday Ergonomics:**
  - **Series Binge Mode (`Auto-Next` & Folder Drop):** Drop an entire season folder or step manually with `PgUp` / `PgDn` (natural alphanumeric sorting: `S01E2` before `S01E10`); automatically advances to the next episode on completion in both Local and Smart TV modes.
  - **MKV Chapter Markers & `Skip Intro`:** Parses embedded chapters via `ffprobe -show_chapters`, draws chapter ticks with titles on the scrubber hover tooltip, and provides a 1-click `Skip Intro` / Chapter Jump menu.
  - **Mouse Wheel Controls:** Scroll over video for Volume `±5%`; `Ctrl`/`Shift` + Scroll to seek `±5 s`.
  - **Unified Portable Auto-Resume & Recent History:** Remembers last timestamp per file across **both Smart TV and Local Player** in `txcaster-preferences.json`, offers 1-click `Resume HH:MM:SS` & `Recent ▾` history, and clears automatically upon completion.
  - **Display Sleep Guard:** Inhibits display sleep/screensaver (`SetThreadExecutionState` on Windows, `stop-screensaver=yes` on Linux/macOS) while playing; releases immediately on pause/stop.
  - **Live Local Telemetry Pill:** Displays active hardware decoder (`NVDEC`/`D3D11VA`/`VAAPI`/`VIDEOTOOLBOX`), live FPS, HDR tag, channel downmix (`5.1→2.0+`), and dropped frame counter.
- **Zero-Footprint `libmpv` Setup:** Automatically detects `libmpv-2.dll` / `libmpv.so.2` / `libmpv.2.dylib`. On Windows, a 1-click portable downloader fetches the latest release (`.7z`) and extracts `libmpv-2.dll` right next to `txcaster.exe`.

### Audio Intelligence (5.1 / 7.1 → 2.0 Dialogue+ & Night Mode)
- **Dialogue-Boosted 5.1 / 7.1 → 2.0 Stereo Downmix:** Uses FFmpeg's clip-safe swresample matrix (`aresample=ochl=stereo:clev=1.414:slev=0.5:lfe_mix_level=0.35:rematrix_maxval=1.0`):
  - **+3 dB Center boost (`clev=1.414`)** keeps voices crisp instead of buried under music/effects.
  - **-6 dB Surrounds (`slev=0.5`)** preserves ambience cleanly.
  - **LFE preservation (`lfe_mix_level=0.35`)** retains `.1` subwoofer punch instead of discarding it.
  - **Peak normalization (`rematrix_maxval=1.0`)** prevents clipping on loud transients.
- **Local Player Speaker Mix:** Automatically detects your OS speaker layout (`audio-channels=auto-safe`, `audio-normalize-downmix=yes`) with live right-click toggle between **Auto**, **Stereo 2.0 · Dialogue Boost (+3 dB)**, and **Stereo 2.0 · Standard**.
- **Smart TV `Stereo 2.0+` Output:** Converts 5.1 / 7.1 audio on the fly to Dialogue-Boosted `AAC 2.0 (256k)` while keeping 4K video untouched (`-c:v copy`). Automatically skips re-encoding and stays **Direct Play** when the source is already 2.0 stereo.
- **Night Mode (`N`):** Dynamic range audio normalization (`dynaudnorm`) tames late-night explosions and composes cleanly with `Stereo 2.0+`.

### Smart TV / DLNA Casting Engine
- **Universal UPnP `AVTransport:1` & `RenderingControl:1`:** Works with **Samsung Tizen**, **LG webOS**, **TCL**, **Sony Bravia / Android TV**, **Panasonic**, **Philips**, **Hisense**, **Kodi**, and any DLNA MediaRenderer — including live **Smart TV Volume & Mute** control directly from the playback bar.
- **Triple-Layer TV Discovery, Home List & Instant Online Check:** Multi-interface SSDP multicast (`IP_MULTICAST_IF`), DIAL → DMR endpoint probing (`9197/dmr`, `7676`, `52323`, `55000`, `1400`), automatic `/24` LAN scan fallback when routers drop multicast, plus direct **Manual TV IP**. Persists discovered/manual TVs with live `Online` / `Offline` status badges and an instant ≤1.2 s pre-flight reachability check before casting.
- **Smart Direct Play, Legacy AVI/XviD Transcode & TV A/V Sync Guard:**
  - Streams compatible `.mp4`/`.mkv` files directly with RFC 7233 HTTP `Range` (`206 Partial Content`) instant seeking and query-string-free DLNA URLs (`.mkv`/`.ts` even when seeking).
  - Automatically detects `HEV1`-tagged HEVC MP4s and non-faststart (`moov`-at-EOF) MP4s and switches to lossless FFmpeg remux (`-c:v copy -c:a copy`, `-noaccurate_seek`, `-avoid_negative_ts make_zero`) to prevent Smart TV A/V sync drift.
  - Automatically adds `-fflags +genpts` and transcodes legacy Smart-TV-incompatible video codecs (`.avi` **XviD / DivX `mpeg4`**, `WMV`, `VC-1`, `FLV1`) to universal GPU H.264.
  - Live audio transcoding for TV-incompatible codecs (**DTS**, **TrueHD**, **Opus**, **FLAC**, **PCM**) to **AC3 5.1 (640k)**, **AAC**, or **Stereo 2.0+** in **Matroska** or **MPEG-TS**.
- **Multi-Audio & Subtitle Pipeline:**
  - Full embedded audio track selector (`-map 0:a:{idx}?`) showing language, codec, channels, bitrate, and `[Transcode]` / `[Default]` tags.
  - Automatic `.srt` matching & encoding detection (`chardetng` + `encoding_rs`: Windows-1250, UTF-8, ISO-8859-2 → clean UTF-8).
  - Embedded MKV/MP4 subtitle inspection (`[SDH]`, `[Forced]`, `[Default]`), UTF-8 extraction for text tracks (`SRT`, `ASS`, `VTT`, `mov_text`), and lossless `-sn` stripping when subtitles are off.
  - **Blu-ray PGS / DVD Bitmap Burn-in & Automatic HDR10 → SDR Tone-Mapping:** Two-Input Isolation eliminates TrueHD/Atmos `sub2video` stalls with 2.39:1 widescreen positioning, and auto-detected HDR10/HLG streams are tone-mapped to Rec.709 SDR (`zscale` + `tonemap=hable`) during Burn-in so colors stay vivid on TV.
  - **GPU-Accelerated Burn-in:** Auto-probes **NVIDIA NVENC + D3D11VA**, **Intel QSV**, **AMD AMF**, and **Apple VideoToolbox** (~150 ms startup check) with automatic CPU `libx264` fallback.
  - **Subtitle Style Studio:** Pick system fonts or load custom **`.ttf` / `.otf`** fonts, tune size, bold, color, outline/dark box, and bottom margin — applies **live in real time** in Local mode or via **Apply & Resume** for TV burn-in.
- **RAM Read-Ahead Cache, Debounced Seeking, Pause-Safe Streaming & Outro Card:** Byte-accurate `16–256 MB` RAM buffer (default `64 MB`) over non-blocking TCP prevents stream corruption during long TV remote pauses (with automatic resume recovery if the TV drops an idle socket); serialized UPnP casting + 280 ms scrubber debounce + single-FFmpeg-process guard keep rapid seeking rock-solid. Live HUD displays video bitrate (`Mb/s`), audio bitrate (`kb/s`), subtitle rate/mode, and cache fill `%`. Optionally auto-plays the next episode or displays a brief Cinema Amber *"Thank you"* outro card at natural end-of-movie before ending cleanly.

### Web & Browser Stream Casting (`Ctrl+U` & TxCaster Bridge Extension)
- **Universal Browser-to-TV Relay (Zero Smart TV Browser Needed):** Cast live broadcasts and VOD replays from browser-based platforms (**volej.tv**, sports portals, news streams, HLS `.m3u8`, DASH `.mpd`, MP4, or optional `yt-dlp` URLs) directly into your Smart TV's native hardware DLNA decoder at full 1080p/4K 50–60 fps — or play locally in TxCaster's 4K GPU theater player with 1-click **Throw to TV**.
- **TxCaster Bridge Companion Extension ([`extension/`](extension/README.md)):** Lightweight zero-dependency Manifest V3 extension for **Chrome, Edge, Brave, Firefox, and Waterfox** (includes ready-to-install `txcaster-bridge-firefox-waterfox.xpi`). Passively detects HLS/DASH streams in your logged-in browser tab along with `Referer`, `Origin`, `Cookie`, `User-Agent`, and `Authorization` headers, highlights `MASTER` vs `VARIANT` playlists, and sends 1-click **Cast to TV** / **Play Local** commands to TxCaster's localhost-only Bridge API (`127.0.0.1:8200/api/*`).
- **Single-Variant HLS Lock & Seamless Live Auto-Reconnect:** Parses `#EXT-X-STREAM-INF` directly to lock onto the single highest-resolution/bitrate variant (avoiding 4-variant parallel download storms), uses resilient non-persistent HLS sockets (`-http_persistent 0 -seg_max_retry 10`), and automatically reconnects live MPEG-TS relays with monotonic `-output_ts_offset` if a CDN drops or rotates the session.
- **Automatic DRM Detection & Zero-Leak Process Cleanup:** Flags Widevine/PlayReady/FairPlay DRM manifests immediately, caps live relay buffers to 4 MB with a 25 s dead-TV stall timeout, enforces atomic epoch-checked FFmpeg registration, reaps active relays immediately on TV Stop/Error, and attaches every child process to a Windows Kernel Job Object (`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`).

### Interface & Footprint
- **Portable-First Storage:** Zero Windows Registry reads/writes. When run from any writable directory, `txcaster-preferences.json`, `ffmpeg`/`ffprobe`, and `libmpv-2.dll` live directly next to the executable (falls back to OS user config dirs only if installed in a read-only system path). Temp files (`%TEMP%\txcaster_*`) are deleted automatically on exit.
- **Borderless Native UI:** Frameless window with drag titlebar, cross-platform Drag & Drop, collapsible selectable Event Log (`Ctrl+C` / `Ctrl+A` / `Copy All` / `Clear`), scrollable multi-track subtitle menus, 10 built-in themes (default: **Cinema Amber**), and instant **EN / CS / DE** localization.

---

## Local Player Shortcuts

| Shortcut / Input | Action |
| :--- | :--- |
| `Space` / Left-Click Video | Play / Pause |
| `F` / Double-Click Video | Toggle Fullscreen (`Esc` to exit) |
| Right-Click Video | Context Menu (Audio, Speaker Mix, Subtitles, Video/Aspect, Speed, Throw to TV) |
| `←` / `→` (`Shift` + `←`/`→`) | Seek `±10 s` (`±30 s` with `Shift`) |
| `↑` / `↓` / Mouse Wheel | Volume `±5%` (0–150%) |
| `Ctrl` or `Shift` + Mouse Wheel | Seek `±5 s` |
| `,` / `.` | Frame-step back / forward |
| `[` / `]` | Playback speed `0.5×–2.5×` |
| `M` / `N` | Mute / Night Mode (`dynaudnorm`) |
| `T` / `S` | Always-on-Top Mini-Player / Lossless PNG Screenshot (with subs) |
| `PageUp` / `PageDown` | Previous / Next video in folder (natural sort) |

---

## Download

Grab standalone portable binaries from **[GitHub Releases (`v1.5.0`)](https://github.com/tuxie80/txcaster/releases/latest)**:

| Platform | Binary | Notes |
| :--- | :--- | :--- |
| **Windows (x64)** | [`txcaster-v1.5.0-windows-x86_64.exe`](https://github.com/tuxie80/txcaster/releases/download/v1.5.0/txcaster-v1.5.0-windows-x86_64.exe) · [`.zip`](https://github.com/tuxie80/txcaster/releases/download/v1.5.0/txcaster-v1.5.0-windows-x86_64.zip) | Standalone `.exe`; 1-click portable FFmpeg & `libmpv-2.dll` setup |
| **macOS (Apple Silicon)** | [`txcaster-v1.5.0-macos-arm64.tar.gz`](https://github.com/tuxie80/txcaster/releases/download/v1.5.0/txcaster-v1.5.0-macos-arm64.tar.gz) | Native `arm64`, VideoToolbox GPU burn-in; `brew install mpv` for local player |
| **macOS (Intel)** | [`txcaster-v1.5.0-macos-x86_64.tar.gz`](https://github.com/tuxie80/txcaster/releases/download/v1.5.0/txcaster-v1.5.0-macos-x86_64.tar.gz) | Native `x86_64`; `brew install mpv` for local player |
| **Linux (x86_64)** | [`txcaster-v1.5.0-linux-x86_64.tar.gz`](https://github.com/tuxie80/txcaster/releases/download/v1.5.0/txcaster-v1.5.0-linux-x86_64.tar.gz) | Native ELF (X11/Wayland); `libmpv2` / `mpv-libs` for local player |

---

## Build from Source & CLI

```bash
# Run unit tests & launch release build (Rust 1.95+)
cargo test && cargo run --release
```

```bash
# CLI usage
txcaster [video_file] [--local] [--autoplay] [--theme <name>] [--lang en|cs|de] [--version]
```

- **Linux build deps (Debian/Ubuntu):** `libgtk-3-dev libxcb-render0-dev libxcb-shape0-dev libxcb-xfixes0-dev libxkbcommon-dev libssl-dev pkg-config`
- **Linux local player runtime:** `sudo apt install libmpv2` (or `sudo dnf install mpv-libs` / `sudo pacman -S mpv`) — dynamically loaded at runtime, not required to compile.
- **Releases:** GitHub Actions (`.github/workflows/release.yml`) runs only on explicit version tags (`vX.Y.Z`) or manual dispatch:
  ```powershell
  .\scripts\bump-version.ps1 -Version 1.3.0 -Release
  ```
