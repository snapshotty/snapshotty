# Packaging, Installation & Releases

## User-Local Installation (`~/.local`)

The fastest way to install Snapshotty from a local checkout without `sudo`:

```bash
./scripts/install-local.sh
```

What `install-local.sh` installs:
- Binaries: `~/.local/bin/snapshotty` and `~/.local/bin/snapshotty-app`
- Desktop entry & `snapshotty://` URL handler: `~/.local/share/applications/snapshotty.desktop`
- AppStream metainfo: `~/.local/share/metainfo/app.snapshotty.Snapshotty.metainfo.xml`
- Autostart service: `~/.config/autostart/snapshotty-autostart.desktop`
- Icons: `~/.local/share/icons/hicolor/*/apps/snapshotty.{png,svg}`
- Assets: `~/.local/share/snapshotty/{Sounds,Wallpapers,branding}`
- Nautilus/Nemo context-menu script: `~/.local/share/nautilus/scripts/Run Snapshotty Automation`
- GNOME Shell companion extension: `~/.local/share/gnome-shell/extensions/snapshotty-shell@snapshotty.app`

Pass `SKIP_BUILD=1 ./scripts/install-local.sh` if you already built `target/release/{snapshotty,snapshotty-app}`.

To uninstall:

```bash
./scripts/uninstall-local.sh            # Keep settings & capture history
./scripts/uninstall-local.sh --purge-data  # Remove everything including config & DB
```

---

## Debian / Ubuntu `.deb` Package

Snapshotty defines its Debian package metadata in `crates/snapshotty-app/Cargo.toml` under `[package.metadata.deb]`.

```bash
cargo install cargo-deb --locked
make deb
```

This builds `target/debian/snapshotty_<version>_<arch>.deb`, bundling:
- `/usr/bin/snapshotty` and `/usr/bin/snapshotty-app`
- `/usr/share/applications/snapshotty.desktop`
- `/usr/share/metainfo/app.snapshotty.Snapshotty.metainfo.xml`
- `/etc/xdg/autostart/snapshotty-autostart.desktop`
- `/usr/share/icons/hicolor/...` (all PNG sizes, scalable SVG, and symbolic SVG)
- `/usr/share/snapshotty/{branding,sounds,wallpapers}`
- `/usr/share/gnome-shell/extensions/snapshotty-shell@snapshotty.app/`

Install and verify:

```bash
sudo apt install ./target/debian/snapshotty_*.deb
snapshotty doctor
```

---

## GNOME Shell Companion Extension

Snapshotty works on Wayland and X11 without the extension via XDG Desktop Portals, and gains richer window enumeration, non-activating overlay stacking, outside-region recording dim masks, and pointer/click telemetry on GNOME Shell 45–51 when the companion extension is enabled.

After installing the extension on Wayland, log out and log back in once so GNOME Shell discovers it, then enable it:

```bash
gnome-extensions enable snapshotty-shell@snapshotty.app
```

---

## Validating Desktop & AppStream Metadata

```bash
make validate-desktop
```

This runs:
- `desktop-file-validate packaging/snapshotty.desktop packaging/snapshotty-autostart.desktop`
- `appstreamcli validate --no-net packaging/app.snapshotty.Snapshotty.metainfo.xml`

---

## Cutting a Release

1. Update workspace `version` in root `Cargo.toml`, add a dated section in `CHANGELOG.md`, and add a `<release>` entry to `packaging/app.snapshotty.Snapshotty.metainfo.xml`.
2. Run `make check` and `make verify` to confirm all tests, lints, docs, metadata, and live checks pass.
3. Tag and push:
   ```bash
   git tag -a v1.0.0 -m "Release v1.0.0"
   git push origin main v1.0.0
   ```
4. The GitHub Actions [`Release`](../.github/workflows/release.yml) workflow automatically builds the Linux x86_64 binaries, `.deb` package, `.tar.xz` bundle, and `SHA256SUMS.txt`, and publishes the GitHub Release.
