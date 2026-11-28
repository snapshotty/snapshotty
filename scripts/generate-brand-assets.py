#!/usr/bin/env python3
"""Regenerates Snapshotty vector + raster brand assets.

Inputs : assets/branding/snapshotty-icon-master.png  (1024px squircle master, RGBA)
Outputs: assets/icons/*.svg, assets/icons/hicolor/<N>x<N>/apps/snapshotty.png,
         assets/icons/snapshotty.ico, assets/branding/*
"""
import math
import os
import sys

from PIL import Image

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
ICONS = os.path.join(ROOT, "assets", "icons")
BRAND = os.path.join(ROOT, "assets", "branding")
MASTER = os.path.join(BRAND, "snapshotty-icon-master.png")
SIZES = [16, 22, 24, 32, 48, 64, 96, 128, 192, 256, 512]


def blade_gaps(cx, cy, r_out, r_in, n=6):
    """Shutter separator lines: tangent to an inner circle, ending on the outer rim."""
    parts = []
    for i in range(n):
        a = 2 * math.pi * i / n
        # point on the inner circle
        ix, iy = cx + r_in * math.cos(a), cy + r_in * math.sin(a)
        # tangent direction
        tx, ty = -math.sin(a), math.cos(a)
        # extend tangent to the outer circle
        t = math.sqrt(r_out**2 - r_in**2)
        ox, oy = ix + tx * t, iy + ty * t
        parts.append(f"M{ix:.2f} {iy:.2f}L{ox:.2f} {oy:.2f}")
    return "".join(parts)


def app_icon_svg():
    cx = cy = 128
    gaps = blade_gaps(cx, cy, 70, 24)
    return f"""<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 256 256">
  <defs>
    <linearGradient id="base" x1="0" y1="0" x2="0" y2="1">
      <stop offset="0" stop-color="#3A3C48"/>
      <stop offset="0.45" stop-color="#1B1C2B"/>
      <stop offset="1" stop-color="#14123A"/>
    </linearGradient>
    <linearGradient id="rim" x1="0" y1="0" x2="1" y2="1">
      <stop offset="0" stop-color="#FFFFFF" stop-opacity="0.85"/>
      <stop offset="0.5" stop-color="#FFFFFF" stop-opacity="0.12"/>
      <stop offset="1" stop-color="#A5B4FC" stop-opacity="0.4"/>
    </linearGradient>
    <linearGradient id="glass" x1="0" y1="0" x2="1" y2="1">
      <stop offset="0" stop-color="#6366F1"/>
      <stop offset="0.55" stop-color="#38BDF8"/>
      <stop offset="1" stop-color="#C084FC"/>
    </linearGradient>
    <linearGradient id="brk" x1="0" y1="0" x2="1" y2="1">
      <stop offset="0" stop-color="#818CF8"/>
      <stop offset="1" stop-color="#22D3EE"/>
    </linearGradient>
    <clipPath id="iris"><circle cx="{cx}" cy="{cy}" r="70"/></clipPath>
    <filter id="glow" x="-30%" y="-30%" width="160%" height="160%">
      <feGaussianBlur stdDeviation="5"/>
    </filter>
  </defs>
  <rect x="16" y="16" width="224" height="224" rx="56" fill="url(#base)"/>
  <rect x="16.8" y="16.8" width="222.4" height="222.4" rx="55.2" fill="none" stroke="url(#rim)" stroke-width="1.6"/>
  <circle cx="{cx}" cy="{cy}" r="74" fill="#6366F1" opacity="0.45" filter="url(#glow)"/>
  <circle cx="{cx}" cy="{cy}" r="70" fill="url(#glass)"/>
  <circle cx="{cx}" cy="{cy}" r="70" fill="none" stroke="#FFFFFF" stroke-opacity="0.35" stroke-width="1.2"/>
  <g clip-path="url(#iris)"><path d="{gaps}" stroke="#14123A" stroke-width="5" stroke-linecap="butt" fill="none"/></g>
  <circle cx="{cx}" cy="{cy}" r="24" fill="#14123A"/>
  <path d="M60 78V64a8 8 0 0 1 8-8h14M174 56h14a8 8 0 0 1 8 8v14M196 178v14a8 8 0 0 1-8 8h-14M82 200H68a8 8 0 0 1-8-8v-14"
        fill="none" stroke="url(#brk)" stroke-width="9" stroke-linecap="round" stroke-linejoin="round"/>
</svg>
"""


def tray_svg():
    gaps = blade_gaps(12, 12, 6.4, 2.4)
    return f"""<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.7" stroke-linecap="round" stroke-linejoin="round">
  <path d="M3.5 8V6.5a3 3 0 0 1 3-3H8M16 3.5h1.5a3 3 0 0 1 3 3V8M20.5 16v1.5a3 3 0 0 1-3 3H16M8 20.5H6.5a3 3 0 0 1-3-3V16"/>
  <circle cx="12" cy="12" r="6.4"/>
  <path d="{gaps}" stroke-width="1.3"/>
</svg>
"""


def recording_svg():
    gaps = blade_gaps(128, 128, 62, 20)
    return f"""<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 256 256">
  <defs>
    <linearGradient id="rec" x1="0" y1="0" x2="1" y2="1">
      <stop offset="0" stop-color="#F87171"/>
      <stop offset="1" stop-color="#DC2626"/>
    </linearGradient>
    <clipPath id="iris"><circle cx="128" cy="128" r="62"/></clipPath>
  </defs>
  <rect x="16" y="16" width="224" height="224" rx="56" fill="url(#rec)"/>
  <circle cx="128" cy="128" r="62" fill="#FFFFFF" fill-opacity="0.96"/>
  <g clip-path="url(#iris)"><path d="{gaps}" stroke="#DC2626" stroke-width="5" fill="none"/></g>
  <circle cx="128" cy="128" r="20" fill="#DC2626"/>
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
    write(os.path.join(sym, "snapshotty-symbolic.svg"), tray_svg())
    print("brand assets generated")


if __name__ == "__main__":
    main()
