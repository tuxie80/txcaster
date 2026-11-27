<div align="center">

<img src="assets/AppIcon.png" alt="TxCaster Icon" width="104" height="104" />

# TxCaster

**Fast, 100% free native Rust DLNA / UPnP Smart TV video &amp; subtitle caster — drop any 4K movie and play instantly on your TV.**

[![Version](https://img.shields.io/badge/version-1.1.1-f59e0b)](https://github.com/tuxie80/txcaster/releases/latest) [![License](https://img.shields.io/badge/license-MIT-b45309)](LICENSE) [![Platforms](https://img.shields.io/badge/platforms-Windows%20%C2%B7%20macOS%20%C2%B7%20Linux-lightgrey)](#download) [![Rust](https://img.shields.io/badge/Rust-2024-orange?logo=rust&logoColor=white)](Cargo.toml) [![Languages](https://img.shields.io/badge/i18n-EN%20%C2%B7%20CS%20%C2%B7%20DE-d97706)](#highlights) [![Built with Gemini 4 Neon](https://img.shields.io/badge/Built%20with-Gemini%204%20Neon-4285F4?logo=googlegemini&logoColor=white)](https://gemini.google.com/)

**[Website (tuxie.eu/txcaster)](https://tuxie.eu/txcaster)** · **[Download Releases](https://github.com/tuxie80/txcaster/releases/latest)** · **[Sibling: TxPlayer](https://github.com/tuxie80/txplayer)**

</div>

---

<table>
  <tr>
    <th align="center" width="50%">Cinema Amber (Default Dark)</th>
    <th align="center" width="50%">Catppuccin Mocha &amp; Multi-Language (EN · CS · DE)</th>
  </tr>
  <tr>
    <td align="center" valign="middle"><img src="docs/screenshots/txcaster-cinema-amber.jpg" alt="TxCaster Cinema Amber Theme" /></td>
    <td align="center" valign="middle"><img src="docs/screenshots/txcaster-catppuccin-mocha.jpg" alt="TxCaster Catppuccin Mocha Theme" /></td>
  </tr>
</table>

---

## Download

Grab standalone zero-dependency native binaries from **[GitHub Releases (`v1.1.1`)](https://github.com/tuxie80/txcaster/releases/latest)**:

| Platform | Download | Notes |
| :--- | :--- | :--- |
| **Windows (x64)** | [`txcaster-v1.1.1-windows-x86_64.exe`](https://github.com/tuxie80/txcaster/releases/download/v1.1.1/txcaster-v1.1.1-windows-x86_64.exe) / [`.zip`](https://github.com/tuxie80/txcaster/releases/download/v1.1.1/txcaster-v1.1.1-windows-x86_64.zip) | Single standalone `.exe`, D3D11VA + NVENC / QSV / AMF GPU burn-in |
| **macOS (Apple Silicon)** | [`txcaster-v1.1.1-macos-arm64.tar.gz`](https://github.com/tuxie80/txcaster/releases/download/v1.1.1/txcaster-v1.1.1-macos-arm64.tar.gz) | Native `arm64` binary with Apple VideoToolbox GPU burn-in |
| **macOS (Intel)** | [`txcaster-v1.1.1-macos-x86_64.tar.gz`](https://github.com/tuxie80/txcaster/releases/download/v1.1.1/txcaster-v1.1.1-macos-x86_64.tar.gz) | Native `x86_64` binary |
| **Linux (x86_64)** | [`txcaster-v1.1.1-linux-x86_64.tar.gz`](https://github.com/tuxie80/txcaster/releases/download/v1.1.1/txcaster-v1.1.1-linux-x86_64.tar.gz) | Native ELF binary (X11 / Wayland) |

> **Zero setup & 100% portable:** TxCaster is distributed strictly as a standalone portable binary — **no installer, zero Windows Registry entries, no background services, and no shortcuts**. Both `txcaster-preferences.json` and auto-downloaded `ffmpeg` / `ffprobe` are stored directly next to the executable when its folder is writable, so deleting that folder removes TxCaster completely with zero leftovers.

---

## Portable & Zero-Footprint Storage

TxCaster is engineered to leave no clutter behind on your system:

- **Windows Registry:** Zero reads or writes (no context-menu keys, no startup keys, no uninstall entries).
- **Portable-First Storage (Default):** When run from any writable folder (e.g. `D:\Apps\TxCaster\`), **all persistent files stay inside that folder**:
  - `txcaster-preferences.json` — saved theme, language, subtitle style, RAM cache size, and Home TV list.
  - `ffmpeg` / `ffprobe` — only created if you click **Download Now** in the FFmpeg setup modal.
- **Read-Only Folder Fallback:** Only if the executable sits in a read-only system directory (such as `Program Files` or `/usr/local/bin`) does TxCaster fall back to standard per-user directories:
  - **Windows:** `%APPDATA%\TxCaster\preferences.json` and `%LOCALAPPDATA%\TxCaster\bin\`
  - **macOS:** `~/Library/Application Support/TxCaster/`
  - **Linux:** `~/.config/txcaster/` and `~/.local/share/txcaster/bin/`
- **Temporary Files (Auto-Cleaned):** Runtime subtitle conversions and FFmpeg download archives use OS temp folders (`%TEMP%\txcaster_*`) and are automatically deleted on exit / after extraction.

---

## Highlights

### Works With Any DLNA / UPnP Smart TV
- **Generic UPnP MediaRenderer (`AVTransport:1`):** Works with **Samsung Tizen**, **LG webOS**, **Sony Bravia / Android TV**, **Panasonic**, **Philips**, **Hisense**, **Kodi**, and any DLNA renderer.
- **Triple-Layer Discovery & Saved Home TVs:** Multi-interface SSDP multicast (`IP_MULTICAST_IF`), automatic DIAL → DMR endpoint probing (`9197/dmr`, `7676`, `52323`, `55000`, `1400`), automatic fast `/24` LAN TCP scan fallback when routers block multicast, plus direct **Manual TV IP** connection. Discovered and manual TVs are persisted across restarts (**Home TVs** list with **Scan & Add**, **Refresh All**, **Clear All**, and per-TV delete) for instant startup without rescanning.
- **Clean Exit:** Sends a fast short-timeout UPnP `Stop` when closing the app so your TV stops cleanly instead of playing stale buffer or showing a network error.

### 4K Stream Copy, Multi-Audio & GPU-Accelerated Burn-in
- **Smart Direct Play, TV A/V Sync Guard & Real-Time FFmpeg Engine:** Serves compatible `.mp4`/`.mkv` files directly with full RFC 7233 HTTP `Range` (`206 Partial Content`) instant seeking. Automatically detects `HEV1`-tagged or non-faststart (`moov` at EOF) MP4s and switches to lossless FFmpeg remux (`-c:v copy -c:a copy`) for locked TV A/V sync, while converting incompatible audio (**DTS**, **TrueHD**, **Opus**, **FLAC**) live to **AC3 5.1 (640k)** or **AAC** in **Matroska** or **MPEG-TS**.
- **Multi-Audio Track Selector:** Lists every embedded audio track with language, codec, channels, bitrate, title, and `[Transcode]` / `[Default]` tags, mapping the exact selected track (`-map 0:a:{idx}?`).
- **GPU Hardware-Accelerated Burn-in & PGS Overlay:** Auto-probes available H.264 hardware encoders at startup (~150 ms) — **NVIDIA NVENC (`h264_nvenc` + D3D11VA)**, **Intel QSV (`h264_qsv`)**, **AMD AMF (`h264_amf`)**, and **Apple VideoToolbox (`h264_videotoolbox`)** — for smooth real-time 4K subtitle burn-in, with automatic **CPU (`libx264`)** fallback (downscaling 4K to 1080p on CPU-only hardware).

### External SRT, Embedded MKV / PGS & Subtitle Style Studio
- **Automatic `.srt` Detection & Encoding Fix:** Finds matching `.srt` subtitles next to your movie, detects **Windows-1250**, **UTF-8**, **ISO-8859-2**, etc. via Firefox's `chardetng` + `encoding_rs` engine with Central-European heuristics, and serves clean UTF-8 (stripping inline `<font>` overrides).
- **Embedded MKV / MP4 Subtitles & Blu-ray PGS / DVD Overlay:** Inspects embedded tracks with `[SDH]`, `[Forced]`, and `[Default]` badges, extracts embedded text tracks (`SRT`, `ASS/SSA`, `WebVTT`, `mov_text`) to clean UTF-8 SRT, and losslessly strips unwanted embedded tracks (`-sn`) so Smart TVs never force-show the wrong track. For image-based **Blu-ray PGS / DVD** subtitles, Two-Input Isolation avoids TrueHD/Atmos `sub2video` stalls and scales bitmaps with 2.39:1 widescreen letterbox compensation.
- **Universal Delivery + Subtitle Style Studio:** Sends Samsung `CaptionInfoEx` + `CaptionInfo.sec`, LG/Sony `pv:subtitleFileUri`, and standard DLNA `text/srt` headers simultaneously — or switch to **Burn-in** with the built-in **Subtitle Style…** live-preview studio: pick system fonts or load any **`.ttf` / `.otf`** font, tune size, bold, sRGB color, **Outline + Shadow** or **Dark Cinema Box** backdrop, outline width, and bottom margin (also adjusts PGS scale & height), then click **Apply & Resume** to restart seamlessly at the exact paused timestamp.

### RAM Read-Ahead Cache, Transport Deck & Live Telemetry
- **Configurable RAM Cache (16–256 MB):** Byte-accurate read-ahead buffer (`16` / `32` / `64` / `128` / `256 MB`, default `64 MB`) protects playback against Wi-Fi dips or disk spikes, with clean HTTP/1.1 chunked EOF (`0\r\n\r\n`) and instant FFmpeg cleanup on Stop.
- **Full Transport Deck & Live Stream Telemetry HUD:** Play, Pause, Stop, ±30s skip, clickable remaining/elapsed time toggle, interactive hover-preview scrubber (with automatic FFmpeg `-ss` server-side seek and PTS-synced burned subtitles), plus a real-time monospace HUD showing live **Video bitrate (`Mb/s`)**, **Audio bitrate (`kb/s`)**, **Subtitle rate/mode**, and **RAM Cache fill `%`**.

### Borderless Studio Design, 10 Themes & 3 Languages
- **Borderless Studio Window:** Frameless window with TxPlayer-style traffic-light controls (Close / Minimize / Maximize), full titlebar drag zone, native cross-platform Drag & Drop, and a collapsible Event Log.
- **10 Built-In Themes:** **Cinema Amber (Default Dark)**, Obsidian Studio, Studio Reference, Tokyo Night, Tokyo Night Storm, Solarized Dark, Solarized Light, Nord, Catppuccin Mocha, and Gruvbox Dark.
- **Multilingual UI:** Instant live switcher between **English (`EN`)**, **Čeština (`CS`)**, and **Deutsch (`DE`)**.
- **100% Free, Native & Local:** Pure Rust (`eframe`/`egui 0.37`), zero Python, zero Electron, zero cloud, zero telemetry.

---

## Build from Source & Release Versioning

```bash
# Run unit tests & launch release build (Rust 1.95+)
cargo test && cargo run --release
```

### CLI Options
```bash
txcaster [video_file] [--autoplay] [--theme <name>] [--lang en|cs|de] [--version]
```

> **Linux dev deps (Debian/Ubuntu):** `libgtk-3-dev libxcb-render0-dev libxcb-shape0-dev libxcb-xfixes0-dev libxkbcommon-dev libssl-dev pkg-config`

**Versioning & Manual-Only Releases:**  
GitHub Actions (`.github/workflows/release.yml`) **never runs on regular commits**. Releases are triggered exclusively when an explicit semantic version tag (`vX.Y.Z`, matching `Cargo.toml`) is pushed or via manual workflow dispatch:

```powershell
# Bump version across Cargo.toml, README.md, and web/index.html + force tag & release:
.\scripts\bump-version.ps1 -Version 1.1.1 -Release
```

---

## More Themes

| Tokyo Night (DE) | Solarized Light |
| :---: | :---: |
| ![Tokyo Night](docs/screenshots/txcaster-tokyo-night.jpg) | ![Solarized Light](docs/screenshots/txcaster-solarized-light.jpg) |
