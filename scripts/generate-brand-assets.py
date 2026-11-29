#!/usr/bin/env python3
"""Regenerates Snapshotty vector + raster brand assets.

Inputs : assets/branding/snapshotty-icon-master.png  (1024px squircle master, RGBA)
Outputs: assets/icons/*.svg, assets/icons/hicolor/<N>x<N>/apps/snapshotty.png,
         assets/icons/snapshotty.ico, assets/branding/*
"""
import os
import sys

from PIL import Image

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
ICONS = os.path.join(ROOT, "assets", "icons")
BRAND = os.path.join(ROOT, "assets", "branding")
MASTER = os.path.join(BRAND, "snapshotty-icon-master.png")
SIZES = [16, 22, 24, 32, 48, 64, 96, 128, 192, 256, 512]


def app_icon_svg():
    return """<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 256 256">
  <defs>
    <radialGradient id="bg" cx="50%" cy="46%" r="65%">
      <stop offset="0%" stop-color="#11242B"/>
      <stop offset="55%" stop-color="#0B1319"/>
      <stop offset="100%" stop-color="#070A0F"/>
    </radialGradient>
    <linearGradient id="rim" x1="0" y1="0" x2="1" y2="1">
      <stop offset="0%" stop-color="#E2F8F5" stop-opacity="0.7"/>
      <stop offset="45%" stop-color="#14F1C9" stop-opacity="0.28"/>
      <stop offset="100%" stop-color="#94A3B8" stop-opacity="0.35"/>
    </linearGradient>
    <linearGradient id="bracketFill" x1="0" y1="0" x2="1" y2="1">
      <stop offset="0%" stop-color="#1E3138"/>
      <stop offset="50%" stop-color="#0C171D"/>
      <stop offset="100%" stop-color="#12262E"/>
    </linearGradient>
    <linearGradient id="tealEdge" x1="0" y1="0" x2="1" y2="1">
      <stop offset="0%" stop-color="#D8FFF8"/>
      <stop offset="35%" stop-color="#22F3CF"/>
      <stop offset="75%" stop-color="#06B6D4"/>
      <stop offset="100%" stop-color="#A7F3D0"/>
    </linearGradient>
    <radialGradient id="lensGlass" cx="42%" cy="38%" r="60%">
      <stop offset="0%" stop-color="#2ADEC7" stop-opacity="0.45"/>
      <stop offset="55%" stop-color="#0B222B" stop-opacity="0.92"/>
      <stop offset="100%" stop-color="#07131A"/>
    </radialGradient>
    <radialGradient id="coralCore" cx="50%" cy="50%" r="50%">
      <stop offset="0%" stop-color="#FFB088"/>
      <stop offset="45%" stop-color="#FF6B3D"/>
      <stop offset="100%" stop-color="#E0421B"/>
    </radialGradient>
    <filter id="tealGlow" x="-30%" y="-30%" width="160%" height="160%">
      <feGaussianBlur stdDeviation="5"/>
    </filter>
    <filter id="coralGlow" x="-80%" y="-80%" width="260%" height="260%">
      <feGaussianBlur stdDeviation="4.5"/>
    </filter>
  </defs>
  <rect x="14" y="14" width="228" height="228" rx="54" fill="url(#bg)"/>
  <rect x="15" y="15" width="226" height="226" rx="53" fill="none" stroke="url(#rim)" stroke-width="1.8"/>
  <!-- Upper interlocking viewfinder S-bracket -->
  <path d="M182 90 V64 Q182 54 172 54 H118 Q110 54 104 60 L60 104 Q52 112 60 120 L86 146 Q92 152 100 152 H108 L82 126 Q77 121 82 116 L120 78 H158 V90 Q158 96 164 96 H176 Q182 96 182 90 Z"
        fill="#14F1C9" opacity="0.22" filter="url(#tealGlow)"/>
  <path d="M182 90 V64 Q182 54 172 54 H118 Q110 54 104 60 L60 104 Q52 112 60 120 L86 146 Q92 152 100 152 H108 L82 126 Q77 121 82 116 L120 78 H158 V90 Q158 96 164 96 H176 Q182 96 182 90 Z"
        fill="url(#bracketFill)" stroke="url(#tealEdge)" stroke-width="3.8" stroke-linejoin="round"/>
  <!-- Lower interlocking viewfinder S-bracket (180-deg rotational symmetry) -->
  <path d="M74 166 V192 Q74 202 84 202 H138 Q146 202 152 196 L196 152 Q204 144 196 136 L170 110 Q164 104 156 104 H148 L174 130 Q179 135 174 140 L136 178 H98 V166 Q98 160 92 160 H80 Q74 160 74 166 Z"
        fill="#14F1C9" opacity="0.22" filter="url(#tealGlow)"/>
  <path d="M74 166 V192 Q74 202 84 202 H138 Q146 202 152 196 L196 152 Q204 144 196 136 L170 110 Q164 104 156 104 H148 L174 130 Q179 135 174 140 L136 178 H98 V166 Q98 160 92 160 H80 Q74 160 74 166 Z"
        fill="url(#bracketFill)" stroke="url(#tealEdge)" stroke-width="3.8" stroke-linejoin="round"/>
  <!-- Central optical prism lens + coral recording spark -->
  <circle cx="128" cy="128" r="20" fill="url(#lensGlass)" stroke="url(#tealEdge)" stroke-width="2.4"/>
  <circle cx="128" cy="128" r="13.5" fill="none" stroke="#67E8F9" stroke-opacity="0.35" stroke-width="1.2"/>
  <circle cx="128" cy="128" r="7.5" fill="#FF6B3D" opacity="0.65" filter="url(#coralGlow)"/>
  <circle cx="128" cy="128" r="5.6" fill="url(#coralCore)"/>
</svg>
"""


def tray_svg():
    return """<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round">
  <path d="M18.5 8.5V5.5a1.5 1.5 0 0 0-1.5-1.5h-5.2a1.5 1.5 0 0 0-1.06.44L4.9 10.28a1.5 1.5 0 0 0 0 2.12l2.9 2.9"/>
  <path d="M5.5 15.5v3a1.5 1.5 0 0 0 1.5 1.5h5.2a1.5 1.5 0 0 0 1.06-.44l5.84-5.84a1.5 1.5 0 0 0 0-2.12l-2.9-2.9"/>
  <circle cx="12" cy="12" r="2.2" fill="currentColor" stroke="none"/>
</svg>
"""


def recording_svg():
    return """<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 256 256">
  <defs>
    <linearGradient id="rec" x1="0" y1="0" x2="1" y2="1">
      <stop offset="0%" stop-color="#FF6B4A"/>
      <stop offset="100%" stop-color="#DC2626"/>
    </linearGradient>
  </defs>
  <rect x="14" y="14" width="228" height="228" rx="54" fill="url(#rec)"/>
  <path d="M182 90 V64 Q182 54 172 54 H118 Q110 54 104 60 L60 104 Q52 112 60 120 L86 146 Q92 152 100 152 H108 L82 126 Q77 121 82 116 L120 78 H158 V90 Q158 96 164 96 H176 Q182 96 182 90 Z"
        fill="#FFFFFF" fill-opacity="0.96"/>
  <path d="M74 166 V192 Q74 202 84 202 H138 Q146 202 152 196 L196 152 Q204 144 196 136 L170 110 Q164 104 156 104 H148 L174 130 Q179 135 174 140 L136 178 H98 V166 Q98 160 92 160 H80 Q74 160 74 166 Z"
        fill="#FFFFFF" fill-opacity="0.96"/>
  <circle cx="128" cy="128" r="17" fill="#FFFFFF" fill-opacity="0.96"/>
  <circle cx="128" cy="128" r="8.5" fill="#DC2626"/>
</svg>
"""


def write(path, text):
    os.makedirs(os.path.dirname(path), exist_ok=True)
    with open(path, "w") as f:
        f.write(text)


def main():
    write(os.path.join(ICONS, "snapshotty.svg"), app_icon_svg())
    write(os.path.join(ICONS, "snapshotty-symbolic.svg"), tray_svg())
    write(os.path.join(ICONS, "tray-default.svg"), tray_svg())
    write(os.path.join(ICONS, "snapshotty-recording.svg"), recording_svg())

    if not os.path.exists(MASTER):
        print(f"master icon missing: {MASTER}", file=sys.stderr)
        sys.exit(1)
    master = Image.open(MASTER).convert("RGBA")
    for s in SIZES:
        d = os.path.join(ICONS, "hicolor", f"{s}x{s}", "apps")
        os.makedirs(d, exist_ok=True)
        master.resize((s, s), Image.LANCZOS).save(os.path.join(d, "snapshotty.png"))
    master.resize((256, 256), Image.LANCZOS).save(
        os.path.join(ICONS, "snapshotty.ico"),
        sizes=[(16, 16), (32, 32), (48, 48), (64, 64), (128, 128), (256, 256)],
    )
    scal = os.path.join(ICONS, "hicolor", "scalable", "apps")
    os.makedirs(scal, exist_ok=True)
    write(os.path.join(scal, "snapshotty.svg"), app_icon_svg())
    sym = os.path.join(ICONS, "hicolor", "symbolic", "apps")
    os.makedirs(sym, exist_ok=True)
    write(os.path.join(sym, "snapshotty-symbolic.svg"), tray_svg())
    print("brand assets generated")


if __name__ == "__main__":
    main()
