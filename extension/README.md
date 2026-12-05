# TxCaster Bridge — Browser Extension

Cast **volej.tv** and any other browser-playable HLS (`.m3u8`), DASH (`.mpd`), or MP4 stream straight to your Smart TV via **TxCaster** — completely bypassing slow Smart TV browsers and feeding directly into your TV's hardware DLNA decoder at native 1080p/4K 50–60 fps.

## Install (30 seconds, zero build step)

### Chrome / Edge / Brave / Vivaldi / Opera
1. Open `chrome://extensions` (or `edge://extensions`).
2. Turn on **Developer mode** (top right).
3. Click **Load unpacked** and select this `extension/` folder.
4. Pin **TxCaster Bridge** to your toolbar for 1-click access.

### Waterfox (Permanent Install — survives restarts)
1. Open `about:config`, search for `xpinstall.signatures.required`, and set it to **`false`** (Waterfox supports unsigned local add-ons).
2. Open `about:addons` → click the gear icon ⚙️ → **Install Add-on From File…** → pick `extension/txcaster-bridge-firefox-waterfox.xpi`.
3. Pin **TxCaster Bridge** to your toolbar, click it once, and click **Grant Permission** (required once by Firefox/Waterfox MV3 for `<all_urls>` stream detection).

### Firefox
- **Quick test (Standard Firefox):** Open `about:debugging#/runtime/this-firefox` → **Load Temporary Add-on…** → select `extension/manifest.json`.
- **Permanent install (Firefox Developer Edition / Nightly / ESR):** set `xpinstall.signatures.required = false` in `about:config`, then install `extension/txcaster-bridge-firefox-waterfox.xpi` via `about:addons`.
- Click the toolbar icon once and click **Grant Permission** (or go to `about:addons` → *TxCaster Bridge* → *Permissions* → enable *Access your data for all websites*).

## Usage
1. Launch **TxCaster** on your PC (it listens locally on `http://127.0.0.1:8200` — localhost only, unreachable from LAN).
2. Open **volej.tv** (e.g. `https://volej.tv/match/4695406`) or any other streaming site in your browser, log in normally, and press **Play**.
3. The **TxCaster Bridge** toolbar icon lights up with an amber badge (`1`).
4. Click the icon and hit **Cast to TV** (lossless MPEG-TS relay straight to your Samsung/LG/Sony/TCL TV) or **Play Local** (4K GPU `libmpv` player with 1-click *Throw to TV*).

## Privacy & Security
- 100% local: the extension talks **only** to `http://127.0.0.1:8200` on your own machine.
- TxCaster's `/api/*` bridge strictly rejects all non-loopback requests (`403 Forbidden`).
- No telemetry, no external servers, no cloud relay.
