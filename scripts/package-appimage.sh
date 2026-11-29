#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
ARCH="${ARCH:-$(uname -m)}"
TAG="${1:-v1.0.0}"
OUT_DIR="${2:-$ROOT_DIR/dist}"

mkdir -p "$OUT_DIR"

WORK_DIR="$(mktemp -d)"
trap 'rm -rf "$WORK_DIR"' EXIT

APPDIR="$WORK_DIR/Snapshotty.AppDir"
mkdir -p \
  "$APPDIR/usr/bin" \
  "$APPDIR/usr/share/applications" \
  "$APPDIR/usr/share/metainfo" \
  "$APPDIR/usr/share/snapshotty/branding" \
  "$APPDIR/usr/share/snapshotty/sounds" \
  "$APPDIR/usr/share/snapshotty/wallpapers" \
  "$APPDIR/usr/share/gnome-shell/extensions/snapshotty-shell@snapshotty.app"

cp "$ROOT_DIR/target/release/snapshotty" "$APPDIR/usr/bin/snapshotty"
cp "$ROOT_DIR/target/release/snapshotty-app" "$APPDIR/usr/bin/snapshotty-app"
chmod 755 "$APPDIR/usr/bin/snapshotty" "$APPDIR/usr/bin/snapshotty-app"

cp "$ROOT_DIR/packaging/snapshotty.desktop" "$APPDIR/snapshotty.desktop"
cp "$ROOT_DIR/packaging/snapshotty.desktop" "$APPDIR/usr/share/applications/snapshotty.desktop"
cp "$ROOT_DIR/packaging/app.snapshotty.Snapshotty.metainfo.xml" "$APPDIR/usr/share/metainfo/app.snapshotty.Snapshotty.metainfo.xml"

cp -r "$ROOT_DIR/assets/icons/hicolor" "$APPDIR/usr/share/icons/"
cp "$ROOT_DIR/assets/icons/hicolor/256x256/apps/snapshotty.png" "$APPDIR/snapshotty.png"
ln -sf snapshotty.png "$APPDIR/.DirIcon"

cp "$ROOT_DIR"/assets/branding/*.png "$APPDIR/usr/share/snapshotty/branding/"
cp "$ROOT_DIR"/assets/sounds/*.ogg "$APPDIR/usr/share/snapshotty/sounds/"
cp "$ROOT_DIR"/assets/wallpapers/*.jpg "$APPDIR/usr/share/snapshotty/wallpapers/"
cp "$ROOT_DIR"/gnome-extension/snapshotty-shell@snapshotty.app/* "$APPDIR/usr/share/gnome-shell/extensions/snapshotty-shell@snapshotty.app/"

cat > "$APPDIR/AppRun" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
HERE="$(dirname "$(readlink -f "${0}")")"
export PATH="${HERE}/usr/bin:${PATH}"
export XDG_DATA_DIRS="${HERE}/usr/share:${XDG_DATA_DIRS:-/usr/local/share:/usr/share}"
if [[ "${1:-}" == "cli" ]]; then
  shift
  exec "${HERE}/usr/bin/snapshotty" "$@"
fi
exec "${HERE}/usr/bin/snapshotty-app" "$@"
EOF
chmod 755 "$APPDIR/AppRun"

APPIMAGETOOL="${APPIMAGETOOL:-}"
if [[ -z "$APPIMAGETOOL" ]]; then
  if command -v appimagetool >/dev/null 2>&1; then
    APPIMAGETOOL="$(command -v appimagetool)"
  else
    APPIMAGETOOL="$WORK_DIR/appimagetool-${ARCH}.AppImage"
    curl -fsSL -o "$APPIMAGETOOL" \
      "https://github.com/AppImage/appimagetool/releases/download/continuous/appimagetool-${ARCH}.AppImage"
    chmod +x "$APPIMAGETOOL"
  fi
fi

OUT_FILE="$OUT_DIR/Snapshotty-${TAG}-linux-${ARCH}.AppImage"
ARCH="$ARCH" "$APPIMAGETOOL" --appimage-extract-and-run "$APPDIR" "$OUT_FILE"
echo "Built AppImage: $OUT_FILE"
