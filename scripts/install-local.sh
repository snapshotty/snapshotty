#!/usr/bin/env bash
# Builds Snapshotty in release mode and installs it for the current user only.
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT_DIR"
export PATH="$HOME/.cargo/bin:$HOME/.local/bin:$PATH"

BIN_DIR="$HOME/.local/bin"
APP_DIR="$HOME/.local/share/applications"
METAINFO_DIR="$HOME/.local/share/metainfo"
ICON_ROOT="$HOME/.local/share/icons/hicolor"
DATA_DIR="${XDG_DATA_HOME:-$HOME/.local/share}/snapshotty"
EXT_UUID="snapshotty-shell@snapshotty.app"
EXT_DIR="$HOME/.local/share/gnome-shell/extensions/$EXT_UUID"
NAUTILUS_DIR="$HOME/.local/share/nautilus/scripts"
AUTOSTART_DIR="$HOME/.config/autostart"

if [[ "${SKIP_BUILD:-0}" != "1" ]]; then
  cargo build --release --locked -p snapshotty-cli -p snapshotty-app
fi

install -d "$BIN_DIR" "$APP_DIR" "$METAINFO_DIR" "$DATA_DIR/Sounds" "$DATA_DIR/Wallpapers" "$DATA_DIR/branding" "$NAUTILUS_DIR"
install -m 0755 target/release/snapshotty "$BIN_DIR/snapshotty"
install -m 0755 target/release/snapshotty-app "$BIN_DIR/snapshotty-app"

# Desktop entry (absolute Exec so it works even when ~/.local/bin is not on the session PATH).
sed -e "s#^Exec=snapshotty-app #Exec=$BIN_DIR/snapshotty-app #" \
    -e "s#^TryExec=snapshotty-app#TryExec=$BIN_DIR/snapshotty-app#" \
    -e "s#^Exec=snapshotty #Exec=$BIN_DIR/snapshotty #" \
    -e "s#^TryExec=snapshotty#TryExec=$BIN_DIR/snapshotty#" \
    packaging/snapshotty.desktop > "$APP_DIR/snapshotty.desktop"
chmod 0644 "$APP_DIR/snapshotty.desktop"

# AppStream metainfo
install -m 0644 packaging/app.snapshotty.Snapshotty.metainfo.xml \
    "$METAINFO_DIR/app.snapshotty.Snapshotty.metainfo.xml"

# Icons
for size_dir in assets/icons/hicolor/*/; do
  name="$(basename "$size_dir")"
  case "$name" in
    scalable|symbolic) sub="apps" ;;
    *) sub="apps" ;;
  esac
  [[ -d "$size_dir/$sub" ]] || continue
  install -d "$ICON_ROOT/$name/$sub"
  cp -f "$size_dir/$sub/"* "$ICON_ROOT/$name/$sub/"
done
gtk-update-icon-cache -f -t "$ICON_ROOT" >/dev/null 2>&1 || true

# Sounds and wallpapers
cp -f assets/sounds/*.ogg "$DATA_DIR/Sounds/"
cp -f assets/wallpapers/*.jpg "$DATA_DIR/Wallpapers/"
install -d "$DATA_DIR/branding"
cp -f assets/branding/*.png "$DATA_DIR/branding/"

# Nautilus context-menu script
install -m 0755 "packaging/nautilus-script/Run Snapshotty Automation" "$NAUTILUS_DIR/Run Snapshotty Automation"

# Autostart (background service: tray, shortcuts, CLI socket)
install -d "$AUTOSTART_DIR"
sed -e "s#^Exec=snapshotty #Exec=$BIN_DIR/snapshotty #" \
    -e "s#^TryExec=snapshotty#TryExec=$BIN_DIR/snapshotty#" \
    packaging/snapshotty-autostart.desktop > "$AUTOSTART_DIR/snapshotty-autostart.desktop"

# URL scheme handler
update-desktop-database "$APP_DIR" >/dev/null 2>&1 || true
xdg-mime default snapshotty.desktop x-scheme-handler/snapshotty >/dev/null 2>&1 || true

# GNOME Shell companion extension
install -d "$EXT_DIR"
cp -f gnome-extension/"$EXT_UUID"/* "$EXT_DIR/"
if command -v gnome-extensions >/dev/null 2>&1; then
  if gnome-extensions enable "$EXT_UUID" >/dev/null 2>&1; then
    echo "GNOME extension enabled."
  else
    echo "GNOME extension installed; log out and back in (Wayland), then run: gnome-extensions enable $EXT_UUID"
  fi
fi

echo "Snapshotty installed to $BIN_DIR. Run: snapshotty doctor"
