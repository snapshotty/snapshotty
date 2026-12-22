<div align="center">

<img src="assets/icons/snapshotty.svg" alt="Snapshotty Logo" width="96" height="96" />

# Snapshotty

**Native Linux screenshot, scrolling capture, screen recording, annotation studio, video editor, automation engine, CLI, and MCP server — built in Rust + GTK4 for Wayland & X11.**

[![CI](https://github.com/snapshotty/snapshotty/actions/workflows/ci.yml/badge.svg)](https://github.com/snapshotty/snapshotty/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/snapshotty/snapshotty?display_name=tag)](https://github.com/snapshotty/snapshotty/releases)
[![License: BSD-3-Clause](https://img.shields.io/badge/License-BSD--3--Clause-blue.svg)](LICENSE)
[![Rust 1.88+](https://img.shields.io/badge/Rust-1.88%2B-orange.svg)](https://www.rust-lang.org/)
[![Platform: Linux Wayland & X11](https://img.shields.io/badge/Platform-Linux%20%28Wayland%20%7C%20X11%29-success.svg)](#system-requirements)

<br />

![Snapshotty Hero](assets/branding/snapshotty-hero.png)

[Features](#features) · [Installation](#installation) · [Quick Start](#quick-start) · [CLI & MCP](#cli--mcp-automation) · [Architecture](#architecture) · [Contributing](CONTRIBUTING.md)

</div>

---

## Why Snapshotty?

Linux power users shouldn't have to stitch together five separate tools to capture a scrolling page, polish a screenshot with backgrounds and redaction, record a smooth product demo with auto-zoom and captions, upload to S3/R2, or let a script or AI agent capture and measure UI layouts.

**Snapshotty** brings the entire visual capture and post-production workflow into one fast, native, Wayland-first Rust + GTK4 suite:

- **Zero Electron overhead** — compiled Rust binaries (`snapshotty-app` + `snapshotty` CLI) with GTK4, Cairo, Pango, PipeWire/GStreamer, and SQLite.
- **Wayland-native & X11-ready** — XDG Desktop Portals, PipeWire screencast, GNOME Shell companion extension, and X11 fallback.
- **Scriptable & agent-native** — JSON-first CLI, Unix domain socket IPC with peer verification, `snapshotty://` deep links, visual workflow automations, and an integrated Model Context Protocol (MCP) server.
- **Privacy-first** — offline OCR, secrets kept in the desktop keyring (with an encrypted-file fallback), loopback-only enforcement for local AI runtimes, and explicit consent gating for any remote provider.

---

## Features

### Capture & Measurement
- **Interactive Area Selection** with live magnifier loupe, pixel coordinates, and inline annotation toolbar.
- **Window, App, Fullscreen & Delayed Captures** plus repeat-last-area capture.
- **Scrolling Capture (`snapshotty-scroll`)** with automatic frame stitching, sticky header/footer edge detection, and offset verification.
- **Smart Element Capture & Object Cutout** for isolating UI widgets and foreground subjects.
- **Screen Ruler & Edge Scanner (`snapshotty-measure`)** for sub-pixel/HiDPI UI spacing measurement from live captures or existing PNGs.
- **Color Picker** with instant hex/RGB copy.

### Annotation Studio (`snapshotty-annotate`)
- **19 non-destructive annotation tools** — arrows, shapes, freehand, highlighter with text snapping, numbered steps, callouts, blur/pixelate/8 redaction modes, crop, cutout, stamps, emojis, and stickers.
- **Presentation Canvas** — curated gradients, bundled wallpapers, solid/blurred backgrounds, padding/inset/corner-radius/shadows, aspect-ratio presets, saved canvas presets, and **3D device mockups**.
- **Image Adjustments & Filters** — 15 filter presets, 14 adjustment sliders, combine-images layout, and custom/favorite role-based color palettes.
- **Built-in OCR, Redaction & Translation (`snapshotty-media`)** — offline Tesseract OCR with vertical CJK normalization, QR code detection, automatic sensitive-data redaction (emails, tokens, keys), and block translation.

### Screen Recording & Studio Video Editor (`snapshotty-video`)
- **PipeWire/GStreamer & FFmpeg Recording** for area, window, or full display at 30/60 FPS with optional system audio, microphone, live recording HUD, pause/resume, and live annotation pen.
- **Non-Destructive 3-Axis Timeline** — split, trim, cut, crop, rearrange clips, and full 50-step undo history with persistent sessions.
- **Smart Auto-Zoom v2 & Follow-Mouse Camera** — cursor and click telemetry drive smooth spline zooms and dynamic framing.
- **Studio Polish** — shutter-angle camera & cursor motion blur, custom cursor styling & click sounds, Picture-in-Picture (PiP) webcam overlay, SRT/VTT captions, audio enhancement, and optimized animated GIF export.

### Quick Access, History & Cloud Sharing
- **Floating Quick Access Overlay** with drag-and-drop export, DPI-ladder & two-stage file-size optimizer, and **Pin-to-Screen** floating reference windows.
- **Searchable Capture History (`snapshotty-db`)** backed by SQLite with thumbnails and configurable retention policies.
- **Cloud Uploaders (`snapshotty-cloud`)** — S3-compatible & Cloudflare R2, ImgBB, Google Drive, Custom HTTP / `.sxcu` profiles, Markdown/HTML/BBCode link formatting, and AES-256-GCM `.snapshottycloud` encrypted credential archives.

### Automations, AI, CLI & MCP
- **Visual Workflow Automations (`snapshotty-automations`)** — node-graph editor (`Trigger -> Source -> Steps`), folder & clipboard watchers, conditional predicates, shareable recipes, and Nautilus/Nemo context-menu integration.
- **AI Toolboxes (`snapshotty-agent`)** — 17 annotation tools, 31 video editing tools, AI image description, configurable local (Ollama) or remote OpenAI-compatible endpoints, and CLI agent adapters.
- **CLI & MCP Server (`snapshotty-cli`, `snapshotty-proto`)** — `snapshotty` CLI with automatic JSON output when piped, Unix IPC control, and `snapshotty mcp` stdio JSON-RPC server.
- **GNOME Shell Companion Extension** (`gnome-extension/snapshotty-shell@snapshotty.app`) — window enumeration, overlay stacking, outside-region dim masks, and pointer/click telemetry on GNOME 45–51.

---

## System Requirements

Snapshotty targets modern Linux desktops running **Wayland** (GNOME, KDE Plasma, Hyprland/wlroots) or **X11**.

### Runtime Dependencies

| Component | Package (Debian/Ubuntu) | Purpose |
| --- | --- | --- |
| GTK4 & Cairo/Pango | `libgtk-4-1` | Desktop UI, overlays, studio editors |
| GStreamer & PipeWire | `gstreamer1.0-plugins-base`, `pipewire`, `xdg-desktop-portal` | Wayland screencast & audio capture |
| FFmpeg | `ffmpeg` | Video encoding, compositing, GIF conversion |
| Tesseract OCR | `tesseract-ocr` | Offline text extraction & redaction |
| Clipboard (Wayland/X11) | `wl-clipboard` (or `xclip`) | Clipboard integration |

### Build Dependencies

- **Rust**: `1.88+` (Edition 2024) via [rustup](https://rustup.rs/)

<details>
<summary><strong>Ubuntu / Debian (24.04+)</strong></summary>

```bash
sudo apt-get update
sudo apt-get install -y \
  pkg-config \
  libgtk-4-dev \
  libcairo2-dev \
  libpango1.0-dev \
  libgstreamer1.0-dev \
  libgstreamer-plugins-base1.0-dev \
  libdbus-1-dev \
  libsqlite3-dev \
  libssl-dev \
  libwayland-dev \
  libx11-dev \
  libxcb1-dev \
  ffmpeg \
  tesseract-ocr \
  pipewire \
  xdg-desktop-portal \
  wl-clipboard
```

</details>

<details>
<summary><strong>Fedora (40+)</strong></summary>

```bash
sudo dnf install -y \
  pkgconf-pkg-config \
  gtk4-devel \
  cairo-devel \
  pango-devel \
  gstreamer1-devel \
  gstreamer1-plugins-base-devel \
  dbus-devel \
  sqlite-devel \
  openssl-devel \
  wayland-devel \
  libX11-devel \
  libxcb-devel \
  ffmpeg-free \
  tesseract \
  pipewire \
  xdg-desktop-portal \
  wl-clipboard
```

</details>

<details>
<summary><strong>Arch Linux</strong></summary>

```bash
sudo pacman -S --needed \
  pkgconf \
  gtk4 \
  cairo \
  pango \
  gstreamer \
  gst-plugins-base-libs \
  dbus \
  sqlite \
  openssl \
  wayland \
  libx11 \
  libxcb \
  ffmpeg \
  tesseract \
  tesseract-data-eng \
  pipewire \
  xdg-desktop-portal \
  wl-clipboard
```

</details>

---

## Installation

### Option 1: Debian / Ubuntu `.deb` Package

Download the latest `.deb` from [GitHub Releases](https://github.com/snapshotty/snapshotty/releases) and install:

```bash
sudo apt install ./snapshotty_*.deb
```

Or build the `.deb` directly from source:

```bash
cargo install cargo-deb --locked
make deb
sudo apt install ./target/debian/snapshotty_*.deb
```

### Option 2: User-Local Install from Source (`~/.local`)

Installs `snapshotty` and `snapshotty-app` into `~/.local/bin`, registers `.desktop`, AppStream metainfo, autostart, `snapshotty://` URL handler, icons, sounds, wallpapers, Nautilus script, and the GNOME Shell companion extension:

```bash
git clone https://github.com/snapshotty/snapshotty.git
cd snapshotty
./scripts/install-local.sh
```

Verify your installation:

```bash
snapshotty doctor
```

To uninstall later (preserves your settings and history unless `--purge-data` is passed):

```bash
./scripts/uninstall-local.sh
```

See [docs/packaging.md](docs/packaging.md) for full packaging, GNOME Shell extension, and release details.

---

## Quick Start

### Launch the Desktop App & Daemon

```bash
# Start background daemon (tray, global hotkeys, IPC socket, automation watchers)
snapshotty daemon

# Open preferences or capture history
snapshotty open snapshotty://settings
snapshotty open snapshotty://open/history
```

### Trigger Interactive Desktop Captures

```bash
snapshotty trigger capture-area
snapshotty trigger capture-scrolling
snapshotty trigger capture-ocr
snapshotty trigger record-screen
```

---

## CLI & MCP Automation

`snapshotty` prints human-friendly output in terminals and structured JSON automatically when piped (or with `--json`).

```bash
# Inspect connected displays and open windows
snapshotty list displays --json
snapshotty list windows --app Firefox --json

# Headless screenshot to file or stdout
snapshotty capture screen --display main --output ~/Pictures/screen.png
snapshotty capture window --active --no-shadow --output - | wl-copy

# Record a screen region for 5 seconds as MP4 at 60 FPS
snapshotty record area --rect 100,100,1280,720 --fps 60 --duration 5 --output demo.mp4

# Measure UI element spacing inside a PNG (works offline without the daemon running)
snapshotty measure image ui-shot.png --at 240,120 --json

# Run a configured workflow automation
snapshotty automation list
snapshotty automation run "Docs Polish" --file screenshot.png
```

### Model Context Protocol (MCP)

Snapshotty ships a stdio JSON-RPC MCP server (`snapshotty mcp --session <TOKEN>`) gated by time-limited session tokens generated by the desktop app, exposing Annotate and Video Studio toolboxes to AI coding agents.

For the full CLI flags, exit codes, `snapshotty://` URL scheme reference, and MCP setup, see **[docs/cli-and-mcp.md](docs/cli-and-mcp.md)**.

---

## Architecture

Snapshotty is organized as a modular 14-crate Cargo workspace so core engines remain fast, testable, and cleanly separated from GTK4/desktop bindings:

| Crate | Responsibility |
| --- | --- |
| [`snapshotty-core`](crates/snapshotty-core) | Geometry, colors, design tokens, XDG paths, naming templates, i18n, diagnostics |
| [`snapshotty-proto`](crates/snapshotty-proto) | Framed Unix IPC protocol, error codes, CLI/daemon RPC schemas |
| [`snapshotty-config`](crates/snapshotty-config) | Preferences, keyboard shortcuts, TOML sync, AES-GCM/Secret Service secrets |
| [`snapshotty-db`](crates/snapshotty-db) | SQLite capture history, cloud upload records, recording metadata, temp lifecycle |
| [`snapshotty-measure`](crates/snapshotty-measure) | HiDPI pixel-accurate UI edge scanner and screen ruler engine |
| [`snapshotty-media`](crates/snapshotty-media) | Image encoding, Quick Access DPI optimizer, GIF conversion, OCR, QR, redaction, cutout, translation |
| [`snapshotty-scroll`](crates/snapshotty-scroll) | Scrolling capture ring buffer, sticky-edge detection, offset verification, stitching |
| [`snapshotty-annotate`](crates/snapshotty-annotate) | 19-tool annotation renderer, backgrounds, 3D mockups, filters, session store |
| [`snapshotty-video`](crates/snapshotty-video) | 3-axis video/GIF timeline, Smart Auto-Zoom v2, motion blur, PiP camera, captions, exporter |
| [`snapshotty-cloud`](crates/snapshotty-cloud) | S3/R2 (AWS SigV4), ImgBB, Google Drive, Custom HTTP/`.sxcu`, encrypted transfer archives |
| [`snapshotty-agent`](crates/snapshotty-agent) | Local/remote AI providers, Annotate (17) & Video (31) toolboxes, AI Describe |
| [`snapshotty-automations`](crates/snapshotty-automations) | Node-graph workflow engine, watchers, recipe import/export, trust validation |
| [`snapshotty-cli`](crates/snapshotty-cli) | `snapshotty` binary — CLI frontend, doctor, offline measure, MCP stdio server |
| [`snapshotty-app`](crates/snapshotty-app) | `snapshotty-app` binary — GTK4 daemon, overlays, tray, studios, Wayland/X11 backends |

Dive deeper in **[docs/architecture.md](docs/architecture.md)**.

---

## Development & Verification

```bash
# Run the full quality gate (fmt, brand check, desktop/AppStream validation, clippy, tests, docs)
make check

# Run live Wayland/X11 desktop, IPC, measure, MCP, and area-recording parity checks
make verify
```

---

## Contributing, Security & License

- **Contributing**: Read [CONTRIBUTING.md](CONTRIBUTING.md) and our [Code of Conduct](CODE_OF_CONDUCT.md) before opening a PR.
- **Security**: Please report vulnerabilities privately as described in [SECURITY.md](SECURITY.md).
- **Changelog**: See [CHANGELOG.md](CHANGELOG.md) for release history.
- **License**: Snapshotty is open-source software licensed under the **BSD 3-Clause License** — see [LICENSE](LICENSE).
