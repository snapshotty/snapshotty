# Snapshotty Architecture

Snapshotty is structured as a 14-crate Rust workspace separating platform-agnostic engines from GTK4 UI and Linux desktop integration.

## Crate Dependency Overview

```text
                        ┌───────────────────┐       ┌──────────────────┐
                        │  snapshotty-app   │       │  snapshotty-cli  │
                        │ (GTK4 GUI/Daemon) │       │  (CLI & MCP)     │
                        └─────────┬─────────┘       └────────┬─────────┘
                                  │                          │
      ┌───────────────┬───────────┼───────────┬──────────────┤
      ▼               ▼           ▼           ▼              ▼
snapshotty-agent  automations  video      annotate      measure
      │               │           │           │              │
      └───────┬───────┴─────┬─────┴─────┬─────┘              │
              ▼             ▼           ▼                    │
       snapshotty-media   cloud      scroll                  │
              │             │           │                    │
              └──────┬──────┴─────┬─────┘                    │
                     ▼            ▼                          ▼
              snapshotty-db   config                 snapshotty-proto
                     │            │                          │
                     └────────────┴────────────┬─────────────┘
                                               ▼
                                        snapshotty-core
```

## Workspace Crates

### Foundation Layer
- **`snapshotty-core`**: Geometry primitives (`Point`, `Size`, `Rect`), color conversion, design tokens, XDG directory resolution (`SnapshottyPaths`), capture file naming templates, i18n helpers, and diagnostic bundle export.
- **`snapshotty-proto`**: Framed Unix domain socket JSON-RPC protocol (`WireRequest`, `WireResponse`), protocol versioning (`PROTOCOL_VERSION`), exit-code-mapped `CliErrorCode`, and request/response DTOs shared between `snapshotty` and `snapshotty-app`.
- **`snapshotty-config`**: Strongly typed preferences model, shortcut parsing/formatting, human-editable `config.toml` bidirectional sync, and encrypted/Secret-Service-backed secret storage.
- **`snapshotty-db`**: SQLite persistence (`rusqlite`) for capture history, thumbnail indexing, cloud upload history, recording sidecar metadata, and temporary capture cleanup.

### Media, Capture & Editing Engines
- **`snapshotty-measure`**: HiDPI-aware pixel edge scanner (`MeasureEdgeScanner`) for snapping boxes and scanning color runs across screenshots without requiring a live GUI session.
- **`snapshotty-media`**: Image encoding/decoding, Quick Access DPI-ladder and two-stage file-size optimizer, video-to-GIF conversion, offline Tesseract OCR + vertical CJK normalization, QR decoding (`rqrr`), sensitive-data redaction, foreground object cutout, and text translation.
- **`snapshotty-scroll`**: Frame ring buffer, offset verification, sticky header/footer edge detection, edge dimming, auto-scroll orchestration, and vertical/horizontal stitching.
- **`snapshotty-annotate`**: Non-destructive annotation document model, 19 tool renderers via Cairo/Pango/resvg, backgrounds/gradients/wallpapers/3D mockups, 15 filter presets & 14 adjustment sliders, combine-images layout, color palettes, emoji/sticker stamps, and session persistence.
- **`snapshotty-video`**: Non-destructive 3-axis video/GIF timeline, clip splitting/trimming, Smart Auto-Zoom v2 spline generator, Follow-Mouse camera, shutter-angle motion blur, cursor/click styling, PiP webcam compositor, SRT/VTT caption renderer, and FFmpeg exporter.

### Connectivity, Intelligence & Automation
- **`snapshotty-cloud`**: AWS Signature V4 S3/Cloudflare R2 uploader, ImgBB, Google Drive, Custom HTTP / `.sxcu` profile engine, Markdown/HTML/BBCode/URL link formatting, and AES-256-GCM `.snapshottycloud` credential archive import/export.
- **`snapshotty-agent`**: AI provider resolver (local Ollama loopback-only enforcement, remote OpenAI-compatible with capability probing and per-host consent, CLI agent adapters), 17-tool Annotate toolbox, 31-tool Video toolbox, AI Describe runner, and session-token agent bridge.
- **`snapshotty-automations`**: Visual node-graph workflow schema (`Trigger -> Source -> Steps`), expression/variable expansion, predicate validation, folder & clipboard event watchers, and `.snapshottyautomation` recipe codec.

### Binaries & Desktop Integration
- **`snapshotty-cli`** (`snapshotty`): Command-line frontend with automatic human/JSON rendering, `doctor` diagnostics, offline `measure image`, desktop hotkey trigger forwarding, and `mcp` stdio JSON-RPC server.
- **`snapshotty-app`** (`snapshotty-app`): Single-instance GTK4 desktop daemon and GUI hosting system tray (`ksni`), global hotkeys (XDG GlobalShortcuts portal / GNOME gsettings), Unix IPC server, pooled fullscreen capture overlays, Quick Access & pin windows, Annotation Studio, Video & GIF Studio, History, Cloud Uploads, and Preferences.
- **`gnome-extension/snapshotty-shell@snapshotty.app`**: Companion GNOME Shell extension providing Wayland window enumeration, capture helpers, non-activating overlay stacking, dim masks, and pointer/click telemetry.

## Runtime & IPC Model

1. **`snapshotty-app --daemon`** owns the GTK4 main loop, system tray, global shortcuts, automation watchers, and Unix IPC socket at `$XDG_DATA_HOME/snapshotty/CLI/snapshotty.sock` (falling back to `$XDG_RUNTIME_DIR/snapshotty-cli/snapshotty.sock` when the path exceeds the Unix socket length limit, or `$SNAPSHOTTY_SOCKET` when overridden).
2. **`snapshotty`** connects to the socket, performs a `hello` version handshake, and sends framed RPC requests. If the daemon is not running (and `--no-launch` is not passed), `snapshotty` spawns `snapshotty-app --launched-by-cli` and waits up to `--launch-timeout` seconds.
3. **Peer Verification**: The daemon inspects the connecting process's PID/executable via kernel peer credentials and checks `cli_approved_callers` (prompting interactively on first use unless already approved).

## XDG Directory Layout

| Directory | Default Path | Contents |
| --- | --- | --- |
| Config | `~/.config/snapshotty/` | `config.toml` |
| Data | `~/.local/share/snapshotty/` | `snapshotty.db`, `preferences.json`, `Captures/`, `AnnotationSessions/`, `VideoEditorSessions/`, `CLI/snapshotty.sock`, `Sounds/`, `Wallpapers/`, `branding/` |
| State | `~/.local/state/snapshotty/` | `logs/` |
| Default Screenshot Export | `~/Pictures/Snapshotty/` | Saved screenshots |
| Default Recording Export | `~/Videos/Snapshotty/` | Saved screen recordings |
