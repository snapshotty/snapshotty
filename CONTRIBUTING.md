# Contributing to Snapshotty

Thank you for your interest in contributing to **Snapshotty**! Whether you're reporting a Wayland edge case, improving documentation, adding a cloud uploader, or polishing GTK4 overlays, we welcome your help.

## Code of Conduct

All contributors and community members are expected to uphold our [Code of Conduct](CODE_OF_CONDUCT.md).

## Getting Started

### Prerequisites

1. **Rust 1.88+** (Edition 2024) with `rustfmt` and `clippy`:
   ```bash
   rustup component add rustfmt clippy
   ```
2. **Linux system libraries** (GTK4, Cairo, Pango, GStreamer, D-Bus, SQLite, OpenSSL, Wayland/X11 headers, FFmpeg, Tesseract). See the [System Requirements](README.md#system-requirements) section in `README.md` for copy-paste install commands on Ubuntu/Debian, Fedora, and Arch Linux.
3. Optional metadata validators used in CI:
   - `desktop-file-validate` (`desktop-file-utils`)
   - `appstreamcli` (`appstream`)

### Clone & Verify

```bash
git clone https://github.com/snapshotty/snapshotty.git
cd snapshotty
make check
```

## Project Layout

Snapshotty is a 14-crate Cargo workspace:

- `crates/snapshotty-core` through `crates/snapshotty-automations`: Pure/headless engines with thorough unit and integration tests that run in CI without a live display server.
- `crates/snapshotty-cli`: The `snapshotty` CLI binary and MCP stdio server.
- `crates/snapshotty-app`: The GTK4 desktop application, daemon, tray, IPC server, overlays, and studio windows.
- `gnome-extension/snapshotty-shell@snapshotty.app`: Companion GNOME Shell extension for Wayland window enumeration and telemetry.
- `packaging/`: `.desktop` entries, AppStream metainfo, autostart file, and Nautilus script.
- `scripts/`: Asset generators, local installer/uninstaller, brand cleanliness check, and live parity test harness.

See [docs/architecture.md](docs/architecture.md) for a detailed architectural walkthrough.

## Development Workflow

1. **Create a feature or fix branch** from `main`:
   ```bash
   git checkout -b fix/short-descriptive-name
   ```
2. **Keep core logic decoupled from GTK4**: Put testable algorithms, serialization, rendering, and state machines in the appropriate headless crate (`snapshotty-annotate`, `snapshotty-video`, `snapshotty-media`, etc.) and keep `snapshotty-app` focused on UI wiring and desktop backends.
3. **Write tests**: Add unit or integration tests covering new behavior and edge cases.
4. **Format and lint**:
   ```bash
   make fmt
   make check
   ```
   `make check` runs:
   - `cargo fmt --all -- --check`
   - `bash scripts/check-brand-cleanliness.sh`
   - `desktop-file-validate` and `appstreamcli validate --no-net`
   - `cargo clippy --workspace --all-targets --locked -- -D warnings`
   - `cargo test --workspace --locked`
   - `RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps --locked`
5. **Run live desktop parity checks** (when modifying capture, recording, IPC, MCP, or UI):
   ```bash
   make release
   make verify
   ```

## Coding Guidelines

- Follow `rustfmt.toml` formatting and keep `clippy --all-targets -- -D warnings` clean.
- Avoid `unwrap()` / `expect()` in production runtime paths; return structured `anyhow::Result` or typed crate errors (`thiserror`).
- Respect XDG Base Directory paths via `SnapshottyPaths` — never hardcode user home directories.
- Maintain security invariants:
  - External `snapshotty://automation/run` URLs must never accept arbitrary `file=` query parameters.
  - Local AI providers must enforce loopback-only endpoints.
  - Secrets must go through `snapshotty-config`'s secret store, never plain logs or diagnostic exports.
- Keep `scripts/check-brand-cleanliness.sh` passing.

## Pull Request Checklist

- Keep PRs focused on a single bug fix or feature.
- Explain *what* changed and *why* in the PR description, referencing any related issue.
- Include screenshots or `snapshotty --json` output for UI or CLI changes.
- Confirm all CI checks pass locally via `make check`.

## Reporting Bugs & Requesting Features

- For bugs, use the [Bug Report](https://github.com/snapshotty/snapshotty/issues/new?template=bug_report.yml) template and attach `snapshotty doctor` output when possible.
- For feature ideas, open a [Feature Request](https://github.com/snapshotty/snapshotty/issues/new?template=feature_request.yml) or start a thread in GitHub Discussions.
- For security issues, **do not open a public issue** — follow [SECURITY.md](SECURITY.md).
