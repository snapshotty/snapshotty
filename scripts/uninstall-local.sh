#!/usr/bin/env bash
# Removes the user-local Snapshotty installation created by scripts/install-local.sh.
# Pass --purge-data to also delete ~/.config/snapshotty, ~/.local/share/snapshotty, and logs.
set -euo pipefail

PURGE_DATA=0
for arg in "$@"; do
  case "$arg" in
    --purge-data) PURGE_DATA=1 ;;
    -h|--help)
      echo "Usage: $0 [--purge-data]"
      echo "  --purge-data  Also remove configuration, capture history database, and logs."
      exit 0
      ;;
    *)
      echo "Unknown option: $arg" >&2
      exit 2
      ;;
  esac
done

BIN_DIR="$HOME/.local/bin"
APP_DIR="$HOME/.local/share/applications"
METAINFO_DIR="$HOME/.local/share/metainfo"
ICON_ROOT="$HOME/.local/share/icons/hicolor"
CONFIG_DIR="${XDG_CONFIG_HOME:-$HOME/.config}/snapshotty"
DATA_DIR="${XDG_DATA_HOME:-$HOME/.local/share}/snapshotty"
STATE_DIR="${XDG_STATE_HOME:-$HOME/.local/state}/snapshotty"
EXT_UUID="snapshotty-shell@snapshotty.app"
EXT_DIR="$HOME/.local/share/gnome-shell/extensions/$EXT_UUID"
NAUTILUS_SCRIPT="$HOME/.local/share/nautilus/scripts/Run Snapshotty Automation"
AUTOSTART_FILE="$HOME/.config/autostart/snapshotty-autostart.desktop"

if command -v gnome-extensions >/dev/null 2>&1; then
  gnome-extensions disable "$EXT_UUID" >/dev/null 2>&1 || true
fi

rm -f \
  "$BIN_DIR/snapshotty" \
  "$BIN_DIR/snapshotty-app" \
  "$APP_DIR/snapshotty.desktop" \
  "$METAINFO_DIR/app.snapshotty.Snapshotty.metainfo.xml" \
  "$AUTOSTART_FILE" \
  "$NAUTILUS_SCRIPT"

rm -rf "$EXT_DIR"

for size in 16x16 22x22 24x24 32x32 48x48 64x64 96x96 128x128 192x192 256x256 512x512; do
  rm -f "$ICON_ROOT/$size/apps/snapshotty.png"
done
rm -f "$ICON_ROOT/scalable/apps/snapshotty.svg"
rm -f "$ICON_ROOT/symbolic/apps/snapshotty-symbolic.svg"

gtk-update-icon-cache -f -t "$ICON_ROOT" >/dev/null 2>&1 || true
update-desktop-database "$APP_DIR" >/dev/null 2>&1 || true

if [[ "$PURGE_DATA" -eq 1 ]]; then
  rm -rf "$CONFIG_DIR" "$DATA_DIR" "$STATE_DIR"
  echo "Snapshotty binaries, desktop files, and user data removed."
else
  echo "Snapshotty binaries and desktop integration removed."
  echo "User settings and capture history were kept in $CONFIG_DIR and $DATA_DIR."
  echo "Re-run with --purge-data to delete them as well."
fi
