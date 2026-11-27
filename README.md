<div align="center">

<img src="assets/AppIcon.png" alt="TxCaster Icon" width="104" height="104" />

# TxCaster

**Fast, 100% free native Rust DLNA / UPnP Smart TV video &amp; subtitle caster — drop any 4K movie and play instantly on your TV.**

[![Version](https://img.shields.io/badge/version-1.0.0-2dd4bf)](https://github.com/tuxie80/txcaster/releases/latest) [![License](https://img.shields.io/badge/license-MIT-0f8c7d)](LICENSE) [![Platforms](https://img.shields.io/badge/platforms-Windows%20%C2%B7%20macOS%20%C2%B7%20Linux-lightgrey)](#download) [![Rust](https://img.shields.io/badge/Rust-2024-orange?logo=rust&logoColor=white)](Cargo.toml) [![Languages](https://img.shields.io/badge/i18n-EN%20%C2%B7%20CS%20%C2%B7%20DE-2aa198)](#highlights) [![Built with Gemini 4 Neon](https://img.shields.io/badge/Built%20with-Gemini%204%20Neon-4285F4?logo=googlegemini&logoColor=white)](https://gemini.google.com/)

**[Website (tuxie.eu/txcaster)](https://tuxie.eu/txcaster)** · **[Download Releases](https://github.com/tuxie80/txcaster/releases/latest)** · **[Sibling: TxPlayer](https://github.com/tuxie80/txplayer)**

</div>

---

<table>
  <tr>
    <th align="center" width="50%">Obsidian Studio (Default Dark)</th>
    <th align="center" width="50%">Solarized Light &amp; Multi-Language (EN · CS · DE)</th>
  </tr>
  <tr>
    <td align="center" valign="middle"><img src="docs/screenshots/txcaster-obsidian.jpg" alt="TxCaster Obsidian Studio Theme" /></td>
    <td align="center" valign="middle"><img src="docs/screenshots/txcaster-solarized-light.jpg" alt="TxCaster Solarized Light Theme" /></td>
  </tr>
</table>

---

## Download

Grab standalone zero-dependency native binaries from **[GitHub Releases (`v1.0.0`)](https://github.com/tuxie80/txcaster/releases/latest)**:

| Platform | Download | Notes |
| :--- | :--- | :--- |
| **Windows (x64)** | [`txcaster-v1.0.0-windows-x86_64.exe`](https://github.com/tuxie80/txcaster/releases/download/v1.0.0/txcaster-v1.0.0-windows-x86_64.exe) / [`.zip`](https://github.com/tuxie80/txcaster/releases/download/v1.0.0/txcaster-v1.0.0-windows-x86_64.zip) | Single ~7 MB `.exe`, 1-click Windows context menu |
| **macOS (Apple Silicon)** | [`txcaster-v1.0.0-macos-arm64.tar.gz`](https://github.com/tuxie80/txcaster/releases/download/v1.0.0/txcaster-v1.0.0-macos-arm64.tar.gz) | Native `arm64` binary |
| **macOS (Intel)** | [`txcaster-v1.0.0-macos-x86_64.tar.gz`](https://github.com/tuxie80/txcaster/releases/download/v1.0.0/txcaster-v1.0.0-macos-x86_64.tar.gz) | Native `x86_64` binary |
| **Linux (x86_64)** | [`txcaster-v1.0.0-linux-x86_64.tar.gz`](https://github.com/tuxie80/txcaster/releases/download/v1.0.0/txcaster-v1.0.0-linux-x86_64.tar.gz) | Native ELF binary (X11 / Wayland) |

> **Zero setup:** On first launch, if `ffmpeg` / `ffprobe` are not installed, TxCaster automatically detects your OS and CPU architecture (including Apple Silicon / Rosetta 2 & Windows ARM64) and offers a 1-click download with progress bar.

---

## Highlights

### Works With Any DLNA / UPnP Smart TV
- **Generic UPnP MediaRenderer (`AVTransport:1`):** Works with **Samsung Tizen**, **LG webOS**, **Sony Bravia / Android TV**, **Panasonic**, **Philips**, **Hisense**, **Kodi**, and any DLNA renderer.
- **Triple-Layer Discovery:** Multi-interface SSDP multicast (`IP_MULTICAST_IF`), automatic DIAL → DMR endpoint probing (`9197/dmr`, `7676`, `52323`, `55000`), automatic fast `/24` LAN TCP scan fallback when routers block multicast, plus direct **Manual IP** connection.

### 4K Stream Copy, DTS Audio & Smart Subtitles
- **Smart Direct Play & Real-Time FFmpeg Engine:** Serves compatible `.mp4`/`.mkv` files directly with full RFC 7233 HTTP `Range` (`206 Partial Content`) instant seeking. Automatically switches to on-the-fly FFmpeg remuxing (`-c:v copy`, keeping 4K HEVC/H.264 untouched) and converts incompatible audio (**DTS**, **TrueHD**, **Opus**, **FLAC**) to **AC3 5.1** or **AAC**.
- **Automatic `.srt` Detection & Encoding Fix:** Finds matching `.srt` subtitles next to your movie, detects **Windows-1250**, **UTF-8**, **ISO-8859-2**, etc. via Firefox's `chardetng` + `encoding_rs` engine with Czech/Central-European heuristics, and serves clean UTF-8.
- **Universal Subtitle Delivery:** Sends Samsung `CaptionInfoEx` + `CaptionInfo.sec`, LG/Sony `pv:subtitleFileUri`, and standard DLNA `text/srt` headers simultaneously — plus a 1-click **Burn-in** toggle that works on 100% of TVs.
- **Full Transport Deck:** Play, Pause, Stop, ±30s skip, interactive hover-preview scrubber (with automatic FFmpeg `-ss` server-side seek fallback when transcoding), and live TV playback polling.

### Studio Design, 9 Themes & 3 Languages
- **9 Built-In Themes** (shared with [TxPlayer](https://github.com/tuxie80/txplayer)): Obsidian Studio, Studio Reference, Tokyo Night, Tokyo Night Storm, Solarized Dark, Solarized Light, Nord, Catppuccin Mocha, and Gruvbox Dark.
- **Multilingual UI:** Instant live switcher between **English (`EN`)**, **Čeština (`CS`)**, and **Deutsch (`DE`)**.
- **Native Drag & Drop & Windows Context Menu:** Drop video or `.srt` files directly onto the window on Windows, macOS, and Linux — or right-click any video on Windows 11 → *Send via TxCaster to TV*.
- **100% Free, Native & Local:** Pure Rust (`eframe`/`egui 0.37`), ~7 MB binary, zero Python, zero Electron, zero cloud, zero telemetry.

---

## Build from Source & Release Versioning

```bash
# Run unit tests & launch release build (Rust 1.95+)
cargo test && cargo run --release
```

> **Linux dev deps (Debian/Ubuntu):** `libgtk-3-dev libxcb-render0-dev libxcb-shape0-dev libxcb-xfixes0-dev libxkbcommon-dev libssl-dev pkg-config`

**Versioning & Manual-Only Releases:**  
GitHub Actions (`.github/workflows/release.yml`) **never runs on regular commits**. Releases are triggered exclusively when an explicit semantic version tag (`vX.Y.Z`, matching `Cargo.toml`) is pushed or via manual workflow dispatch:

```powershell
# Bump version across Cargo.toml, README.md, and web/index.html + force tag & release:
.\scripts\bump-version.ps1 -Version 1.0.1 -Release
```

---

## More Themes

| Tokyo Night | Nord |
| :---: | :---: |
| ![Tokyo Night](docs/screenshots/txcaster-tokyo-night.jpg) | ![Nord](docs/screenshots/txcaster-nord.jpg) |
