# Changelog

All notable changes to **Snapshotty** will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [1.0.0] - 2026-11-28

Initial public open-source release of Snapshotty — a native Linux screenshot, scrolling capture, screen recording, annotation studio, video editor, automation, CLI, and MCP suite built in Rust + GTK4.

### Added
- **Capture Suite**: Interactive area selection with magnifier loupe and inline annotation toolbar, active window, app window, fullscreen, delayed capture, repeat-last-area, smart element capture, object cutout, scrolling capture (`snapshotty-scroll`), color picker, and HiDPI UI edge measurement (`snapshotty-measure`).
- **Annotation Studio (`snapshotty-annotate`)**: 19 non-destructive tools, canvas backgrounds/gradients/wallpapers/3D device mockups/presets, 15 filter presets & 14 adjustment sliders, combine-images layout, favorite/custom color palettes, searchable emoji & sticker stamps, and persistent annotation sessions.
- **Screen Recording & Studio Video Editor (`snapshotty-video`)**: PipeWire/GStreamer and FFmpeg recording with cursor/click telemetry and system/microphone audio; non-destructive 3-axis timeline, Smart Auto-Zoom v2 & Follow-Mouse camera, shutter-angle camera & cursor motion blur, PiP camera overlay, SRT/VTT captions, and optimized GIF export.
- **Quick Access & Capture History (`snapshotty-db`, `snapshotty-media`)**: Floating Quick Access overlay with DPI-ladder & two-stage file-size optimizer, pin-to-screen floating windows, SQLite capture history with thumbnails, and retention management.
- **OCR, Redaction & Translation (`snapshotty-media`)**: Offline Tesseract OCR with vertical CJK normalization, QR decoding, sensitive-data auto-redaction, and block translation.
- **Cloud Sharing (`snapshotty-cloud`)**: S3-compatible & Cloudflare R2 (AWS SigV4), ImgBB, Google Drive, Custom HTTP / `.sxcu` uploaders, Markdown/HTML/BBCode formatting, and AES-256-GCM `.snapshottycloud` credential archive transfer.
- **AI Toolboxes (`snapshotty-agent`)**: 17 annotation tools, 31 video editing tools, AI Describe runner, local Ollama and OpenAI-compatible provider routing with host-scoped consent, and CLI agent adapters.
- **Workflow Automations (`snapshotty-automations`)**: Visual node-graph workflow editor, folder & clipboard watchers, conditional predicates, recipe import/export, and Nautilus/Nemo context-menu integration.
- **CLI & MCP Server (`snapshotty-cli`, `snapshotty-proto`)**: JSON-capable `snapshotty` CLI, Unix IPC daemon protocol with peer verification, `snapshotty://` deep links, and `snapshotty mcp` stdio JSON-RPC server.
- **Desktop Packaging & GNOME Shell Integration**: GNOME Shell companion extension (`snapshotty-shell@snapshotty.app`), Freedesktop `.desktop` & AppStream metainfo, Debian `.deb` packaging, user-local install/uninstall scripts, and GitHub Actions CI & release pipelines.
