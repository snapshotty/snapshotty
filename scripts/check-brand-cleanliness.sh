#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT_DIR"

# Ensure no references to external/legacy projects appear anywhere in Snapshotty.
FORBIDDEN_PATTERN='snapli|snapzy|trongduong|apexshot|codegoddy|cleanshot|snagit'

if command -v rg >/dev/null 2>&1; then
  MATCHES="$(rg -i --hidden --glob '!.git' --glob '!target' --glob '!scripts/check-brand-cleanliness.sh' "$FORBIDDEN_PATTERN" . || true)"
else
  MATCHES="$(grep -RniE --exclude-dir=.git --exclude-dir=target --exclude=check-brand-cleanliness.sh "$FORBIDDEN_PATTERN" . || true)"
fi

if [[ -n "$MATCHES" ]]; then
  echo "ERROR: Forbidden external brand reference(s) found:" >&2
  echo "$MATCHES" >&2
  exit 1
fi

echo "Brand cleanliness check passed (0 forbidden matches)."
