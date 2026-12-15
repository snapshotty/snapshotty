# CLI, Deep Links & MCP Reference

## Global CLI Options

```text
snapshotty [GLOBAL OPTIONS] <COMMAND>
```

| Flag | Description |
| --- | --- |
| `--json` | Force JSON output even when stdout is an interactive terminal (piped stdout always emits JSON). |
| `--timeout <S>` | Request timeout in seconds (default `30`; `automation run`: `300`; `mcp`: `90`). |
| `--launch-timeout <S>` | Seconds to wait when auto-launching `snapshotty-app` (default `15`). |
| `--no-launch` | Fail immediately instead of starting `snapshotty-app` if the daemon is not running. |

### Exit Codes

| Code | Meaning |
| --- | --- |
| `0` | Success |
| `1` | Internal error or an automation step failed |
| `2` | Invalid arguments |
| `3` | No capture backend (desktop portal or GNOME extension) or Snapshotty onboarding missing |
| `4` | Display, window, area, file, recording, or automation not found |
| `5` | Snapshotty unavailable, busy, disabled, or protocol version mismatch |
| `6` | The automation's capture was cancelled |
| `7` | Caller application or automation is not allowed to use Snapshotty |

---

## Commands

### Diagnostics & Discovery

```bash
snapshotty status
snapshotty doctor
snapshotty version
snapshotty list displays
snapshotty list windows [--app <NAME_OR_ID>] [--all]
snapshotty list apps
```

### Headless Capture

```bash
# Capture primary display, all displays, or a specific display ID
snapshotty capture screen [--display main|all|<ID>] [-o PATH] [--format png|jpg|webp|heic|avif] [--quality 0..1] [--max-dimension PX] [--cursor] [--force]

# Capture a specific window (even if occluded)
snapshotty capture window (--active | --id <ID> | --app <APP> [--title <REGEX>] [--index <N>]) [--no-shadow] [-o PATH]

# Capture a screen rectangle (x,y,width,height in logical points)
snapshotty capture area --rect 100,100,800,600 [-o PATH]
```

Pass `-o -` to stream encoded image bytes directly to stdout (with `--json`, metadata is emitted on stderr).

### Screen Recording

```bash
# Record display, window, or area
snapshotty record screen [--display main|<ID>] [--fps 30|60] [--quality high|medium|low] [--format mp4|mov] [--system-audio] [--mic] [--no-cursor] [--duration S | --detach] [-o PATH]
snapshotty record window (--active | --id <ID> | --app <APP>) [...]
snapshotty record area --rect 100,100,1280,720 [...]

# Control detached recordings
snapshotty record status
snapshotty record stop [--id <ID>] [-o PATH] [--force]
```

### UI Edge Measurement (`measure`)

```bash
# Measure an existing image offline (no daemon required)
snapshotty measure image shot.png --at 120,80 --box 40,40,300,200 [--axis both|horizontal|vertical] [--tolerance 0..64] [--no-snap] [--pixels] [--scale S]

# Capture and measure live screen / window / area
snapshotty measure screen --at 200,150 [--keep out.png]
snapshotty measure window --active --box 10,10,400,200
snapshotty measure area --rect 0,0,800,600 --at 100,100
```

### Automations, Triggers & Deep Links

```bash
# List and execute saved automations
snapshotty automation list
snapshotty automation run "<NAME_OR_ID>" [--file path1.png --file path2.png]

# Trigger interactive UI actions (ideal for compositor/WM keybindings)
snapshotty trigger capture-area
snapshotty trigger capture-fullscreen
snapshotty trigger capture-window
snapshotty trigger capture-scrolling
snapshotty trigger capture-ocr
snapshotty trigger record-screen
snapshotty trigger file-picker --file photo.png

# Open a snapshotty:// deep link
snapshotty open "snapshotty://settings?tab=cloud"

# Exec snapshotty-app --daemon directly
snapshotty daemon
```

---

## `snapshotty://` URL Scheme

| URL | Action |
| --- | --- |
| `snapshotty://capture/area` | Interactive area capture |
| `snapshotty://capture/toolbar` | Unified capture toolbar |
| `snapshotty://capture/area-annotate` | Area capture with inline annotations |
| `snapshotty://capture/fullscreen` | Fullscreen capture |
| `snapshotty://capture/delayed` | Delayed area capture |
| `snapshotty://capture/delayed-fullscreen` | Delayed fullscreen capture |
| `snapshotty://capture/window` | Active window capture |
| `snapshotty://capture/scrolling` | Scrolling capture |
| `snapshotty://capture/ocr` | Capture text (OCR) |
| `snapshotty://capture/translate` | Capture and translate text |
| `snapshotty://capture/smart-element` | Smart element capture |
| `snapshotty://capture/object` | Object cutout capture |
| `snapshotty://capture/previous` | Repeat last captured area |
| `snapshotty://record/area` / `record/window` / `record/screen` | Start recording |
| `snapshotty://record/stop` / `record/pause` / `record/toggle` / `record/pen` | Control live recording |
| `snapshotty://pick-color` | Color picker |
| `snapshotty://measure` | Screen ruler |
| `snapshotty://open/annotate?file=<PATH>` | Open file in Annotation Studio |
| `snapshotty://open/combine?files=<P1,P2>` | Open files in Combine Images |
| `snapshotty://open/video-editor?file=<PATH>` | Open file in Video & GIF Studio |
| `snapshotty://open/history` | Toggle Capture History |
| `snapshotty://open/cloud-uploads` | Open Cloud Uploads |
| `snapshotty://open/canvas?id=<UUID>` | Open Automation Canvas |
| `snapshotty://settings` / `snapshotty://settings/<TAB>` | Open Preferences |
| `snapshotty://shortcuts` | Toggle keyboard shortcut overlay |
| `snapshotty://automation/run?name=<NAME>` | Run automation (external `file=` params are stripped for security) |

---

## Model Context Protocol (MCP) Server

Snapshotty embeds a stdio JSON-RPC MCP server used by AI agents launched from the Annotation Studio and Video Studio:

```bash
snapshotty mcp --session "$SNAPSHOTTY_AGENT_SESSION"
```

- **Protocol**: JSON-RPC 2.0 over newline-delimited stdio (`initialize`, `notifications/initialized`, `tools/list`, `tools/call`).
- **Session Gate**: Every invocation requires a valid session token (`--session` or `$SNAPSHOTTY_AGENT_SESSION`) issued by the running Snapshotty daemon. Invocations without a token fail immediately.
- **Toolboxes**:
  - **Annotate Toolbox** (`17` tools): inspect scene/OCR/targets, add arrows/shapes/callouts/steps/redactions/blurs/highlights, configure canvas/backgrounds, undo/rollback as a single undo group.
  - **Video Toolbox** (`31` tools): inspect timeline/transcript/silence, split/trim/cut clips, manage Smart Auto-Zoom keyframes, configure cursor/camera/captions/motion blur, undo/rollback atomically.
