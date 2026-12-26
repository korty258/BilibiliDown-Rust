<div align="center">

<img src="apps/desktop/src-tauri/icons/128x128.png" width="88" alt="BilibiliDown-Rust Logo" />

# BilibiliDown-Rust

**A fast, cross-platform Bilibili video downloader built with Rust, Tokio, Tauri 2, and React/TypeScript**

[![CI](https://github.com/korty258/BilibiliDown-Rust/actions/workflows/ci.yml/badge.svg)](https://github.com/korty258/BilibiliDown-Rust/actions/workflows/ci.yml)
[![Release](https://github.com/korty258/BilibiliDown-Rust/actions/workflows/release.yml/badge.svg)](https://github.com/korty258/BilibiliDown-Rust/actions/workflows/release.yml)
[![GitHub Release](https://img.shields.io/github/v/release/korty258/BilibiliDown-Rust?color=fb7299)](https://github.com/korty258/BilibiliDown-Rust/releases)
[![Rust](https://img.shields.io/badge/Rust-1.80%2B-orange?logo=rust)](https://www.rust-lang.org/)
[![Tauri 2](https://img.shields.io/badge/Tauri-2.x-24C8DB?logo=tauri)](https://v2.tauri.app/)
[![License](https://img.shields.io/badge/License-Apache%202.0-blue.svg)](LICENSE)

[简体中文](README.md) | **English**

[Features](#key-features) · [Screenshots](#screenshots) · [Supported Links](#supported-urls--ids) · [Installation](#download--installation) · [CLI Guide](#cli-usage) · [Config & Portable Mode](#configuration--portable-mode) · [FAQ](#faq)

</div>

---

**BilibiliDown-Rust** is a modern cross-platform rewrite of the open-source [nICEnnnnnnnLee/BilibiliDown](https://github.com/nICEnnnnnnnLee/BilibiliDown) project in Rust, covering **Windows, macOS, Linux, and Android 12+**.

Structured as a clean **Cargo Workspace**, it decouples the pure async core engine (`bili-core`) from the CLI (`bili-cli`) and the Tauri 2 desktop & mobile client (`bili-desktop`), delivering a compact binary footprint, low memory usage, and zero runtime dependencies.

## Key Features

- **Full-Platform Coverage**: Runs natively across **Windows / macOS / Linux** desktops and **Android 12+ (API 31+)** devices, powered by a single shared Rust async engine.
- **Full-Site Parser & Media Support**: Videos (`BV`/`AV`), `b23.tv` short links, Bangumi/Anime (`ep`/`ss`/`md`), Cheese courses, Favorites (`ml`/`favlist`), UP space / Collections (`season`) / Series, Watch Later, Audio & Playlists (`au`/`am`), Articles/Opus posts (`cv`/`opus`), and Interactive videos; supports DASH lossless muxing, FLV, MP4, FLAC/M4A audio, CC subtitles (`JSON → SRT`), Danmaku (`XML → ASS`), and original covers.
- **Resilient Engine & Cross-FS Atomic Commits**:
  - Multi-threaded HTTP `Range` segmented downloads with `.part` / `.seg*.part` resume, automatic CDN fallback, Akamai bounded 4 MiB chunk compatibility, and live hot-reload for concurrency, proxy, and TLS settings.
  - Strict `HTTP 206` & `Content-Range` offset verification plus non-overwriting atomic commits across filesystems (hard-link first, falling back to native atomic rename on exFAT/FAT32/NAS via `MoveFileExW` / `SYS_RENAMEAT2` / `renamex_np`).
- **Real-Time Official Quality Probing**: Inspects server-returned streams to clearly badge `Login Required` / `VIP Required` / `Unavailable`, and reports exact `Requested → Actual` downgrade reasons in the queue.
- **Native Android Export & Keystore Vault**: Two-phase `IS_PENDING` atomic export via `MediaMuxer` + `MediaStore` to `Download/BilibiliDown` (no FFmpeg required), `dataSync` foreground service with progress notifications, system share intents (`ACTION_SEND`), and Android **Keystore AES-GCM** (v2 AAD-bound) session encryption.
- **Security Hardening & Safe CLI**:
  - Atomic writes across config, history, dedup repo, and credentials (`0600` permissions on Unix) with `.corrupt.<timestamp>` backup on malformed JSON, plus pure-Rust **RSA-OAEP (SHA-256)** QR-login cookie auto-refresh.
  - Webhook notifications (DingTalk, Feishu/Lark, WeCom, Discord, generic JSON) use a dedicated strict-TLS client with custom DNS IP checks against cloud-metadata and DNS-rebinding SSRF, a 64 KiB response cap, and credential redaction.
  - CLI supports safe `--cookie-stdin` / `--cookie-file` import and **graceful `Ctrl+C` pause convergence** to avoid leaking secrets into shell history or corrupting paused state.
- **Polished Experience**: Desktop supports System (default) / Light / Dark themes, system tray, batch queue controls, download history, and bundled `ffmpeg.exe` in the Windows installer; legacy-compatible with `app.config` / `repo.config` / `batchDownload.config`.

---

## Screenshots

### Desktop (Windows / macOS / Linux)

<table>
  <tr>
    <td align="center" width="50%">
      <img src="docs/screenshots/desktop-parse-light.png" alt="Desktop Light Theme Multi-Part Parsing and Quality Permission Hint" /><br />
      <sub><b>Light Theme · Multi-Part Parsing &amp; Quality Hint</b><br />Original cover, batch clip selection, stream mode &amp; Login/VIP permission notices</sub>
    </td>
    <td align="center" width="50%">
      <img src="docs/screenshots/desktop-home-dark.png" alt="Desktop Dark Theme Appearance" /><br />
      <sub><b>Dark Theme Appearance</b><br />Live System / Light / Dark theme switching</sub>
    </td>
  </tr>
  <tr>
    <td align="center" width="50%">
      <img src="docs/screenshots/desktop-queue.png" alt="Desktop Download Queue and Batch Controls" /><br />
      <sub><b>Download Queue · Batch Controls &amp; Live Progress</b><br />One-click pause/restart/cancel, multi-threaded speed &amp; folder reveal</sub>
    </td>
    <td align="center" width="50%">
      <img src="docs/screenshots/desktop-history.png" alt="Desktop Download History Manager" /><br />
      <sub><b>Download History Manager</b><br />Keyword search, locate file, allow redownload &amp; dedup repo cleanup</sub>
    </td>
  </tr>
</table>

### Android (Android 12+ / API 31+)

<table>
  <tr>
    <td align="center" width="33%">
      <img src="docs/screenshots/android-home.png" width="250" alt="Android Video Parser Home Screen" /><br />
      <sub><b>Parser Home Screen</b><br />Clipboard paste &amp; system share intent launch</sub>
    </td>
    <td align="center" width="33%">
      <img src="docs/screenshots/android-parse.png" width="250" alt="Android Multi-Part Parse Result Screen" /><br />
      <sub><b>Multi-Part Results &amp; Sidecars</b><br />Quality/mode pickers with danmaku, subtitle &amp; cover toggles</sub>
    </td>
    <td align="center" width="33%">
      <img src="docs/screenshots/android-settings.png" width="250" alt="Android Account Preferences and Settings Screen" /><br />
      <sub><b>Account &amp; Download Preferences</b><br />Keystore-encrypted session, theme &amp; concurrency controls</sub>
    </td>
  </tr>
</table>

---

## Supported URLs & IDs

| Category | Examples |
| --- | --- |
| Regular Videos (BV / AV) | `BV1Yx411w777`, `av250000`, `https://www.bilibili.com/video/BV...` |
| Short Links | `https://b23.tv/...` |
| Bangumi / Shows | `ep123456`, `ss12345`, `md12345`, `https://www.bilibili.com/bangumi/play/ep...` |
| Cheese Courses | `https://www.bilibili.com/cheese/play/ss...`, `.../cheese/play/ep...` |
| Creator Collections | `https://space.bilibili.com/<uid>/lists/<sid>?type=season`, `.../channel/collectiondetail?sid=<sid>` |
| Creator Series | `https://space.bilibili.com/<uid>/lists/<sid>?type=series`, `.../channel/seriesdetail?sid=<sid>` |
| Creator Uploads | `https://space.bilibili.com/<uid>/video`, `https://space.bilibili.com/<uid>` |
| Favorites | `ml123456`, `https://space.bilibili.com/<uid>/favlist?fid=<fid>` |
| Watch Later | `https://www.bilibili.com/watchlater/#/list`, `watchlater` |
| Audio & Playlists | `au123456`, `am123456`, `https://www.bilibili.com/audio/au...` |
| Opus / Articles | `https://www.bilibili.com/opus/<id>`, `https://t.bilibili.com/<id>`, `https://www.bilibili.com/read/cv<id>` |
| Interactive Videos | Paste the `BV` link directly to traverse all story branches |

---

## Quality (`qn`) & Permission Rules

| `qn` | Quality / Asset | Bilibili Requirement |
| --- | --- | --- |
| `16` / `32` | 360P / 480P | Guest (no login required) |
| `64` / `80` | 720P / 1080P | Login required (some regular videos allow guest preview via `try_look`) |
| `74` | 720P60 | Login required |
| `112` / `116` | 1080P+ High Bitrate / 1080P60 | Bilibili VIP required |
| `120` / `125` / `126` / `127` | 4K / HDR / Dolby Vision / 8K | Bilibili VIP required |
| `800` / `801` | CC Subtitles (SRT) / Danmaku (ASS) | Login required for CC / Guest for Danmaku |

---

## Download & Installation

> **Platform verification status for v1.0.0**
>
> - **Windows 11 VM (21/21)** and **Android API 37 AVD (8/8 + 15/15 instrumented tests)** have passed simulated real-device acceptance.
> - **macOS and Linux** pass full GitHub Actions build and unit test gates, but **have not yet been verified on native GUI hardware**. Try a small download first to check pause, resume, and audio/video merging.

### Option 1: Prebuilt Releases (Recommended)

Download the latest release from [GitHub Releases](https://github.com/korty258/BilibiliDown-Rust/releases) (see [CHANGELOG.md](CHANGELOG.md) for release notes):

| Platform | Desktop / Mobile Installer | CLI Binary | FFmpeg / Runtime Note |
| --- | --- | --- | --- |
| **Windows (x64)** | `*_x64-setup.exe` | `bili-windows-x86_64.exe` | `ffmpeg.exe` bundled in installer — zero setup |
| **macOS (Apple Silicon)** | `*.dmg` | `bili-macos-aarch64` | Install FFmpeg via `brew install ffmpeg` |
| **Linux (x64)** | `*.AppImage` / `*.deb` | `bili-linux-x86_64` | Install FFmpeg via `sudo apt install ffmpeg` |
| **Android (12+ / API 31+)** | `BilibiliDown-v*-arm64-v8a*.apk` / `BilibiliDown-v*-universal*.apk` | - | Native `MediaMuxer` + `MediaStore` export to `Download/BilibiliDown` — no FFmpeg required (Keystore AES-GCM session, share intents, foreground service; if release signing secrets are not configured, `-unsigned.apk` assets are published) |

> **Integrity Checksums (SHA-256)**: Every release ships `SHA256SUMS.txt` covering all 9 build artifacts. Verify downloaded files before installing:
> ```bash
> # macOS / Linux
> sha256sum -c SHA256SUMS.txt --ignore-missing
> # Windows PowerShell
> Get-FileHash .\downloaded-file -Algorithm SHA256
> ```

### Option 2: Build from Source

> Prerequisites: Rust stable, Node.js **22.18+** (`npm test` relies on native TypeScript type stripping; frontend builds alone work on Node.js 20+), FFmpeg (plus WebKitGTK/AppIndicator dev packages on Linux; JDK 17, Android SDK/NDK, and `aarch64-linux-android` / `x86_64-linux-android` Rust targets for Android builds).

```bash
# 1. Run formatting, Clippy lints, and all unit + Mock HTTP integration tests
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace

# 2. Launch the Tauri 2 desktop app in dev mode (or run lint / unit tests / build)
cd apps/desktop
npm install
npm run lint
npm test
npm run tauri dev

# 3. Build a native installer for your platform
npm run tauri build

# 4. Build Android APKs (requires ANDROID_HOME and NDK_HOME)
npm run tauri -- android build --apk --ci --target aarch64 x86_64
```

---

## CLI Usage

```bash
# Check login session, FFmpeg detection, and config summary
bili status

# Sign in via terminal QR code (recommended)
bili login

# Import cookies safely via stdin or a file (recommended; avoids leaking via shell history or process list)
echo "SESSDATA=...; bili_jct=...; DedeUserID=..." | bili login --cookie-stdin
bili login --cookie-file path/to/cookies.txt

# (Not recommended) Pass cookies directly on the command line
bili login --cookie "SESSDATA=...; bili_jct=...; DedeUserID=..."

# Check & auto-refresh cookies (requires QR login refresh_token; add --force to force refresh)
bili refresh-cookie

# Parse any Bilibili URL or ID (--json prints structured JSON; -p/--page selects page)
bili parse "https://space.bilibili.com/525210770/lists/2576611?type=season"
bili parse "ml123456" --page 2 --json

# Download videos with quality, clip selection, format/mode, and sidecars (Ctrl+C pauses gracefully and preserves resume state)
bili download BV1Yx411w777 -q 80 --danmaku --subtitle --cover
bili download BV1Yx411w777 -q 80 --clips 1,3,5 --format dash --mode all

# Run a batch sync rule file (optional -q overrides default quality)
bili batch config/batchDownload.config -q 80

# Search download history / offline AV-BV conversion / local XML-to-ASS danmaku conversion
bili history -k Rust
bili convert-id BV1Yx411w777
bili xml2-ass input.xml output.ass --width 1920 --height 1080
```

> Tip: Use the global `--config-dir <PATH>` flag to point `bili` to a custom config directory (defaults to `./config`).

---

## Configuration & Portable Mode

- **Packaged Desktop App (Default)**: Stores settings, cookies, history, and dedup records in the OS standard user config directory (`%APPDATA%/com.bilibilidown.rust` on Windows, `~/Library/Application Support/com.bilibilidown.rust` on macOS, `~/.config/com.bilibilidown.rust` on Linux) and defaults downloads to `Downloads/BilibiliDown`.
- **Portable Mode**: Create an empty file named `portable` (or place an existing `config/bili-rust.json`) next to the desktop executable to keep all configuration and state in a local `config/` folder.

<details>
<summary><strong>Expand: Naming Template Syntax & Batch Sync Rules</strong></summary>

### Naming Templates (Legacy-Compatible)

Default template: `(:listName listName/)avTitle-pAv2-(:clipTitle clipTitle-)qn`

- **Variables**: `avId`, `numAvId`, `pAv` / `pAv2` / `pAv3`, `pDisplay` / `pDisplay2`, `qn`, `avTitle`, `clipTitle`, `UpName`, `UpId`, `listName`, `listOwnerName`, `cTime`, `favTime`
- **Conditionals**: `(:field text when present)` and `(!field text when absent)` with live preview in Settings. Path segments are automatically sanitized against control characters, trailing dots/spaces, and Windows reserved device names.

### Batch Rules (`batchDownload.config`)

```ini
[url:https://space.bilibili.com/378034/video]
start.page = 1
max.pages = 3
qn = 80
stop.condition = _:downloaded
stop.condition = page>2
download.condition = avTitle:.*Tutorial.*, cTime>2025-01-01
stop.bv.bounds = exclude
```

</details>

---

## Project Structure

```text
.
├── Cargo.toml                  # Cargo Workspace root manifest
├── CHANGELOG.md                # Release history
├── docs/
│   └── screenshots/            # Real Desktop & Android UI screenshots
├── crates/
│   ├── bili-core/              # Pure Rust async engine (parsers, downloader, WBI, danmaku, history, batch, webhooks)
│   │   └── tests/              # Offline Mock HTTP robustness integration tests
│   └── bili-cli/               # Command-line interface (`bili`)
├── apps/
│   └── desktop/                # Tauri 2 + React 19 + TypeScript desktop & Android app
│       ├── src/                # Shared desktop & mobile frontend
│       ├── src-tauri/          # Rust Tauri bridge & native Android Kotlin layer
│       └── tests/              # Frontend Node unit tests
├── e2e/                        # Windows VM & Android AVD end-to-end regression suites & offline mock proxy
│   ├── windows/                # Win11 VM snapshot provisioning & full E2E guest suite
│   ├── android/                # Android AVD automated regression & build verification runner
│   └── mock/                   # Offline Bilibili HTTPS mock proxy & media fixtures
└── .github/workflows/          # Desktop & Android CI gates and automated release pipelines
```

---

## FAQ

- **Why do high resolutions (4K / 1080P60 / 1080P+) automatically downgrade?**
  Per Bilibili's official rules, 1080P+, 1080P60, 4K, HDR, Dolby Vision, and 8K require an active VIP account. When requested without VIP permissions, Bilibili omits those streams and the engine gracefully falls back to the highest available quality while displaying the exact reason in the queue.
- **Why doesn't Cookie Auto-Refresh work when I signed in by pasting cookies?**
  Automatic refresh requires the `refresh_token` issued exclusively during QR-code login, which is not present in browser `Cookie` headers. Use QR-code login to enable automatic cookie renewal.
- **Does it work behind a proxy or on overseas CDN nodes?**
  Yes. The downloader supports both open `Range: bytes=0-` and bounded 4 MiB chunked fallback for overseas Akamai nodes, and you can configure an HTTP/SOCKS proxy in Settings with instant hot-reload.

---

## License & Acknowledgments

Licensed under the **Apache License 2.0**. See [LICENSE](LICENSE) and [NOTICE](NOTICE) for details.

- Original Java project: [nICEnnnnnnnLee/BilibiliDown](https://github.com/nICEnnnnnnnLee/BilibiliDown) (Apache-2.0)
- AV/BV conversion algorithm: [Colerar/abv](https://github.com/Colerar/abv) (MIT)
- Bilibili API documentation: [SocialSisterYi/bilibili-API-collect](https://github.com/SocialSisterYi/bilibili-API-collect) (CC BY-NC 4.0)
- Prebuilt Windows FFmpeg: [nICEnnnnnnnLee/FFmpeg-Builds](https://github.com/nICEnnnnnnnLee/FFmpeg-Builds)
