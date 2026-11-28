#!/usr/bin/env python3
import math
import os
import struct
import subprocess
import tempfile
import wave
import zlib

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
ICONS_DIR = os.path.join(ROOT, "assets", "icons")
WALLPAPERS_DIR = os.path.join(ROOT, "assets", "wallpapers")
SOUNDS_DIR = os.path.join(ROOT, "assets", "sounds")

os.makedirs(WALLPAPERS_DIR, exist_ok=True)
os.makedirs(SOUNDS_DIR, exist_ok=True)

# App icons and brand art are produced by scripts/generate-brand-assets.py


def write_ppm(path, width, height, c1, c2, c3):
    # Write high-resolution smooth mesh-gradient PPM then convert to crisp JPEG via ffmpeg.
    header = f"P6\n{width} {height}\n255\n".encode("ascii")
    rows = bytearray(header)
    for y in range(height):
        v = y / max(1, height - 1)
        for x in range(width):
            u = x / max(1, width - 1)
            w1 = max(0.0, 1.0 - math.hypot(u - 0.18, v - 0.22) * 1.1)
            w2 = max(0.0, 1.0 - math.hypot(u - 0.85, v - 0.30) * 1.05)
            w3 = max(0.0, 1.0 - math.hypot(u - 0.50, v - 0.88) * 1.05)
            ws = w1 + w2 + w3 + 0.35
            r = int(min(255, max(0, (c1[0] * w1 + c2[0] * w2 + c3[0] * w3 + 0.35 * ((c1[0] + c3[0]) * 0.5)) / ws)))
            g = int(min(255, max(0, (c1[1] * w1 + c2[1] * w2 + c3[1] * w3 + 0.35 * ((c1[1] + c3[1]) * 0.5)) / ws)))
            b = int(min(255, max(0, (c1[2] * w1 + c2[2] * w2 + c3[2] * w3 + 0.35 * ((c1[2] + c3[2]) * 0.5)) / ws)))
            rows.extend((r, g, b))
    with open(path, "wb") as f:
        f.write(rows)


PALETTES = [
    ((56, 189, 248), (99, 102, 241), (236, 72, 153)),
    ((16, 185, 129), (14, 165, 233), (59, 130, 246)),
    ((249, 115, 22), (239, 68, 68), (168, 85, 247)),
    ((245, 158, 11), (244, 63, 94), (139, 92, 246)),
    ((20, 184, 166), (6, 182, 212), (37, 99, 235)),
    ((139, 92, 246), (236, 72, 153), (244, 114, 182)),
    ((30, 41, 59), (71, 85, 105), (15, 23, 42)),
    ((251, 146, 60), (250, 204, 21), (244, 63, 94)),
    ((99, 102, 241), (45, 212, 191), (14, 116, 144)),
    ((217, 70, 239), (124, 58, 237), (37, 99, 235)),
    ((34, 197, 94), (16, 185, 129), (6, 95, 70)),
    ((248, 113, 113), (251, 191, 36), (192, 132, 252)),
]

with tempfile.TemporaryDirectory() as tmp:
    for idx, (c1, c2, c3) in enumerate(PALETTES, start=1):
        jpg = os.path.join(WALLPAPERS_DIR, f"wallpaper-{idx:02d}.jpg")
        if not os.path.exists(jpg):
            ppm = os.path.join(tmp, f"w{idx}.ppm")
            write_ppm(ppm, 640, 400, c1, c2, c3)
            subprocess.run(
                ["ffmpeg", "-y", "-v", "error", "-i", ppm, "-vf", "scale=1920:1200:flags=bicubic", "-q:v", "3", jpg],
                check=True,
            )

    def write_tone(name, freqs, duration_ms):
        ogg = os.path.join(SOUNDS_DIR, f"{name}.ogg")
        if os.path.exists(ogg):
            return
        wav_path = os.path.join(tmp, f"{name}.wav")
        sr = 44100
        n = int(sr * duration_ms / 1000)
        with wave.open(wav_path, "wb") as wf:
            wf.setnchannels(1)
            wf.setsampwidth(2)
            wf.setframerate(sr)
            frames = bytearray()
            for i in range(n):
                t = i / sr
                env = math.exp(-t * 18.0) * min(1.0, i / 120.0)
                val = 0.0
                for idx_f, f in enumerate(freqs):
                    val += math.sin(2.0 * math.pi * f * t) / (idx_f + 1)
                sample = int(max(-32767, min(32767, val * env * 12000.0)))
                frames.extend(struct.pack("<h", sample))
            wf.writeframes(bytes(frames))
        subprocess.run(["ffmpeg", "-y", "-v", "error", "-i", wav_path, "-c:a", "libvorbis", "-q:a", "4", ogg], check=True)

    write_tone("camera", [1200.0, 2400.0], 110)
    write_tone("classic", [880.0, 1320.0], 140)
    write_tone("pop", [660.0, 990.0], 90)
    write_tone("complete", [784.0, 1046.5], 180)
    write_tone("failed", [330.0, 247.0], 220)

print("Generated Snapshotty icons, wallpapers, and sound assets.")
