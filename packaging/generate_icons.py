#!/usr/bin/env python3
"""Generate VieNeu Studio app icons (PNG + multi-size ICO) using only Python stdlib."""

from pathlib import Path
import math
import struct
import zlib

# Palette matching VieNeu Studio UI (warm obsidian + amber-gold)
BG_RGB = (20, 22, 27)       # #14161b
RING_RGB = (46, 51, 61)     # subtle 1px border tone
BAR_RGB = (229, 154, 60)    # #e59a3c

# 5 symmetrical waveform bars (cx, half_height, half_width) in normalized [0..1] space
BARS = [
    (0.22, 0.11, 0.042),
    (0.36, 0.21, 0.042),
    (0.50, 0.30, 0.044),
    (0.64, 0.21, 0.042),
    (0.78, 0.11, 0.042),
]


def sd_rounded_box(px: float, py: float, cx: float, cy: float, hw: float, hh: float, r: float) -> float:
    dx = abs(px - cx) - (hw - r)
    dy = abs(py - cy) - (hh - r)
    out_d = math.hypot(max(dx, 0.0), max(dy, 0.0))
    in_d = min(max(dx, dy), 0.0)
    return out_d + in_d - r


def clamp01(v: float) -> float:
    return 0.0 if v < 0.0 else (1.0 if v > 1.0 else v)


def sample_pixel(u: float, v: float, aa: float) -> tuple[float, float, float, float]:
    # Outer squircle / rounded square (margin 0.04)
    d_bg = sd_rounded_box(u, v, 0.5, 0.5, 0.46, 0.46, 0.20)
    bg_a = clamp01(0.5 - d_bg / aa)
    if bg_a <= 0.0:
        return (0.0, 0.0, 0.0, 0.0)

    # Slight vertical luminance lift on the dark tile
    lift = (1.0 - v) * 10.0
    r = BG_RGB[0] + lift
    g = BG_RGB[1] + lift
    b = BG_RGB[2] + lift * 1.15

    # Subtle inner border ring
    d_ring = abs(d_bg + 0.012) - 0.008
    ring_a = clamp01(0.5 - d_ring / aa) * 0.55
    r = r * (1.0 - ring_a) + RING_RGB[0] * ring_a
    g = g * (1.0 - ring_a) + RING_RGB[1] * ring_a
    b = b * (1.0 - ring_a) + RING_RGB[2] * ring_a

    # Waveform bars
    d_bar = 1e9
    for cx, hh, hw in BARS:
        d = sd_rounded_box(u, v, cx, 0.5, hw, hh, hw)
        if d < d_bar:
            d_bar = d
    bar_a = clamp01(0.5 - d_bar / aa)
    if bar_a > 0.0:
        bar_lift = (1.0 - v) * 18.0
        br = min(255.0, BAR_RGB[0] + bar_lift)
        bg_c = min(255.0, BAR_RGB[1] + bar_lift * 0.85)
        bb = min(255.0, BAR_RGB[2] + bar_lift * 0.35)
        r = r * (1.0 - bar_a) + br * bar_a
        g = g * (1.0 - bar_a) + bg_c * bar_a
        b = b * (1.0 - bar_a) + bb * bar_a

    return (r, g, b, bg_a)


def render_png(size: int) -> bytes:
    ss = 2 if size <= 64 else 1
    aa = 1.15 / (size * ss)
    rows = bytearray()
    for y in range(size):
        rows.append(0)  # PNG filter type 0 (None)
        for x in range(size):
            if ss == 1:
                r, g, b, a = sample_pixel((x + 0.5) / size, (y + 0.5) / size, aa)
            else:
                ar = ag = ab = aa_sum = 0.0
                for sy in range(ss):
                    for sx in range(ss):
                        u = (x + (sx + 0.5) / ss) / size
                        v = (y + (sy + 0.5) / ss) / size
                        pr, pg, pb, pa = sample_pixel(u, v, aa)
                        ar += pr * pa
                        ag += pg * pa
                        ab += pb * pa
                        aa_sum += pa
                if aa_sum > 1e-6:
                    r, g, b = ar / aa_sum, ag / aa_sum, ab / aa_sum
                else:
                    r = g = b = 0.0
                a = aa_sum / (ss * ss)
            rows.extend((
                int(round(max(0.0, min(255.0, r)))),
                int(round(max(0.0, min(255.0, g)))),
                int(round(max(0.0, min(255.0, b)))),
                int(round(max(0.0, min(255.0, a * 255.0)))),
            ))

    def chunk(tag: bytes, data: bytes) -> bytes:
        return struct.pack(">I", len(data)) + tag + data + struct.pack(">I", zlib.crc32(tag + data) & 0xFFFFFFFF)

    ihdr = struct.pack(">IIBBBBB", size, size, 8, 6, 0, 0, 0)
    idat = zlib.compress(bytes(rows), level=9)
    return b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", ihdr) + chunk(b"IDAT", idat) + chunk(b"IEND", b"")


def build_ico(png_entries: list[tuple[int, bytes]]) -> bytes:
    header = struct.pack("<HHH", 0, 1, len(png_entries))
    offset = 6 + 16 * len(png_entries)
    dirs = bytearray()
    payload = bytearray()
    for sz, png in png_entries:
        dim = 0 if sz >= 256 else sz
        dirs.extend(struct.pack("<BBBBHHII", dim, dim, 0, 0, 1, 32, len(png), offset))
        payload.extend(png)
        offset += len(png)
    return header + bytes(dirs) + bytes(payload)


def main() -> None:
    root = Path(__file__).resolve().parent.parent
    out_dir = root / "crates" / "vieneu-desktop" / "assets"
    out_dir.mkdir(parents=True, exist_ok=True)

    png_by_size = {sz: render_png(sz) for sz in (16, 32, 48, 256, 512)}
    (out_dir / "icon-512.png").write_bytes(png_by_size[512])
    (out_dir / "icon-256.png").write_bytes(png_by_size[256])

    ico_bytes = build_ico([(sz, png_by_size[sz]) for sz in (16, 32, 48, 256)])
    (out_dir / "icon.ico").write_bytes(ico_bytes)

    for name in ("icon-512.png", "icon-256.png", "icon.ico"):
        p = out_dir / name
        print(f"Wrote {p.relative_to(root)} ({p.stat().st_size} bytes)")


if __name__ == "__main__":
    main()
