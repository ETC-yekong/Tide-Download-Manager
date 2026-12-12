#!/usr/bin/env python3
"""Generate the Tide extension icons.

Dependency-free: only the Python standard library (``zlib`` + ``struct``) is
used, no Pillow / cairo / npm.  The glyph is a white downward arrow over a
small wave, on a rounded orange square, rendered with 4x4 supersampling so the
16 px favicon stays legible.

Usage:
    python3 icons/generate.py

Writes icon16.png, icon32.png, icon48.png and icon128.png next to this file and
verifies each file by parsing the PNG chunks (CRC), checking the IHDR and
decompressing the IDAT rows again.
"""

from __future__ import annotations

import math
import struct
import zlib
from pathlib import Path

OUT_DIR = Path(__file__).resolve().parent
SIZES = (16, 32, 48, 128)
SS = 4  # supersampling factor per axis
PNG_SIGNATURE = b"\x89PNG\r\n\x1a\n"

# Rounded-square background, normalised coordinates.
BG_X0 = BG_Y0 = 0.04
BG_X1 = BG_Y1 = 0.96
BG_RADIUS = 0.19

# Colours.
TOP_COLOR = (255, 146, 43)    # #ff922b
BOTTOM_COLOR = (232, 89, 12)  # #e8590c
GLYPH_COLOR = (255, 255, 255)


def _lerp(a: float, b: float, t: float) -> float:
    return a + (b - a) * t


def _round_rect(x: float, y: float, x0: float, y0: float, x1: float, y1: float, r: float) -> bool:
    cx = x0 + r if x < x0 + r else (x1 - r if x > x1 - r else x)
    cy = y0 + r if y < y0 + r else (y1 - r if y > y1 - r else y)
    return (x - cx) ** 2 + (y - cy) ** 2 <= r * r


def _capsule(x: float, y: float, ax: float, ay: float, bx: float, by: float, r: float) -> bool:
    vx, vy = bx - ax, by - ay
    wx, wy = x - ax, y - ay
    denom = vx * vx + vy * vy
    t = 0.0 if denom == 0 else (wx * vx + wy * vy) / denom
    t = max(0.0, min(1.0, t))
    dx, dy = wx - t * vx, wy - t * vy
    return dx * dx + dy * dy <= r * r


def _triangle(x: float, y: float,
              ax: float, ay: float,
              bx: float, by: float,
              cx: float, cy: float) -> bool:
    d1 = (x - bx) * (ay - by) - (ax - bx) * (y - by)
    d2 = (x - cx) * (by - cy) - (bx - cx) * (y - cy)
    d3 = (x - ax) * (cy - ay) - (cx - ax) * (y - ay)
    has_neg = d1 < 0 or d2 < 0 or d3 < 0
    has_pos = d1 > 0 or d2 > 0 or d3 > 0
    return not (has_neg and has_pos)


def _glyph(x: float, y: float) -> bool:
    """White arrow + wave, normalised to the icon square."""
    # Arrow shaft.
    if _capsule(x, y, 0.5, 0.175, 0.5, 0.475, 0.078):
        return True
    # Arrow head.
    if _triangle(x, y, 0.245, 0.455, 0.755, 0.455, 0.5, 0.715):
        return True
    # Wave under the arrow.
    if 0.235 <= x <= 0.765:
        phase = (x - 0.235) / 0.53 * 4.0 * math.pi
        cy = 0.845 + 0.033 * math.sin(phase)
        if abs(y - cy) <= 0.027:
            return True
    if (x - 0.235) ** 2 + (y - 0.845) ** 2 <= 0.027 ** 2:
        return True
    if (x - 0.765) ** 2 + (y - 0.845) ** 2 <= 0.027 ** 2:
        return True
    return False


def render(size: int) -> bytes:
    """Render one RGBA icon at ``size`` px, returning raw RGBA rows."""
    samples = SS * SS
    inv = 1.0 / samples
    rows = bytearray()
    for oy in range(size):
        for ox in range(size):
            red = green = blue = 0.0
            covered = 0
            for sy in range(SS):
                for sx in range(SS):
                    x = (ox + (sx + 0.5) / SS) / size
                    y = (oy + (sy + 0.5) / SS) / size
                    if not _round_rect(x, y, BG_X0, BG_Y0, BG_X1, BG_Y1, BG_RADIUS):
                        continue
                    covered += 1
                    if _glyph(x, y):
                        r, g, b = GLYPH_COLOR
                    else:
                        t = (y - BG_Y0) / (BG_Y1 - BG_Y0)
                        r = round(_lerp(TOP_COLOR[0], BOTTOM_COLOR[0], t))
                        g = round(_lerp(TOP_COLOR[1], BOTTOM_COLOR[1], t))
                        b = round(_lerp(TOP_COLOR[2], BOTTOM_COLOR[2], t))
                    red += r
                    green += g
                    blue += b
            if covered == 0:
                rows += b"\x00\x00\x00\x00"
            else:
                # Straight (non-premultiplied) alpha: colour averages over the
                # covered samples, alpha is the coverage ratio.
                rows += bytes((
                    round(red / covered),
                    round(green / covered),
                    round(blue / covered),
                    round(255 * covered * inv),
                ))
    return bytes(rows)


def _chunk(tag: bytes, body: bytes) -> bytes:
    return (
        struct.pack(">I", len(body))
        + tag
        + body
        + struct.pack(">I", zlib.crc32(tag + body) & 0xFFFFFFFF)
    )


def write_png(path: Path, size: int, rgba: bytes) -> None:
    stride = size * 4
    raw = bytearray()
    for y in range(size):
        raw.append(0)  # filter type: none
        raw += rgba[y * stride:(y + 1) * stride]
    ihdr = struct.pack(">IIBBBBB", size, size, 8, 6, 0, 0, 0)
    png = (
        PNG_SIGNATURE
        + _chunk(b"IHDR", ihdr)
        + _chunk(b"IDAT", zlib.compress(bytes(raw), 9))
        + _chunk(b"IEND", b"")
    )
    path.write_bytes(png)


def verify_png(path: Path) -> tuple[int, int, int]:
    """Validate chunk CRCs, IHDR and the IDAT payload. Returns (w, h, opaque)."""
    data = path.read_bytes()
    if not data.startswith(PNG_SIGNATURE):
        raise AssertionError(f"{path.name}: missing PNG signature")
    offset = len(PNG_SIGNATURE)
    ihdr = None
    idat = bytearray()
    saw_iend = False
    order = []
    while offset < len(data):
        if offset + 8 > len(data):
            raise AssertionError(f"{path.name}: truncated chunk header")
        length, tag = struct.unpack(">I4s", data[offset:offset + 8])
        body_start = offset + 8
        body_end = body_start + length
        crc_end = body_end + 4
        if crc_end > len(data):
            raise AssertionError(f"{path.name}: truncated chunk {tag!r}")
        body = data[body_start:body_end]
        (crc,) = struct.unpack(">I", data[body_end:crc_end])
        if zlib.crc32(tag + body) & 0xFFFFFFFF != crc:
            raise AssertionError(f"{path.name}: bad CRC in {tag!r}")
        order.append(tag)
        if tag == b"IHDR":
            ihdr = body
        elif tag == b"IDAT":
            idat += body
        elif tag == b"IEND":
            saw_iend = True
        offset = crc_end
    if order[:1] != [b"IHDR"] or not saw_iend or order[-1] != b"IEND":
        raise AssertionError(f"{path.name}: chunk order invalid: {order}")
    if ihdr is None or len(ihdr) != 13:
        raise AssertionError(f"{path.name}: missing/short IHDR")
    width, height, depth, color, comp, filt, interlace = struct.unpack(">IIBBBBB", ihdr)
    if (depth, color, comp, filt, interlace) != (8, 6, 0, 0, 0):
        raise AssertionError(f"{path.name}: unexpected IHDR {width}x{height} d{depth} c{color}")
    if width != height or width <= 0:
        raise AssertionError(f"{path.name}: non-square icon {width}x{height}")
    raw = zlib.decompress(bytes(idat))
    stride = width * 4
    if len(raw) != height * (stride + 1):
        raise AssertionError(f"{path.name}: IDAT size {len(raw)} != {height * (stride + 1)}")
    opaque = 0
    for y in range(height):
        row = raw[y * (stride + 1):(y + 1) * (stride + 1)]
        if row[0] != 0:
            raise AssertionError(f"{path.name}: unsupported filter {row[0]} on row {y}")
        for x in range(width):
            if row[1 + x * 4 + 3] == 255:
                opaque += 1
    # A real icon must cover a good part of the canvas and have a transparent
    # rounded-corner margin, otherwise the renderer silently produced junk.
    if opaque < width * height * 0.45:
        raise AssertionError(f"{path.name}: only {opaque} opaque pixels")
    if raw[4] != 0 or raw[stride + 1 + 4] != 0:
        raise AssertionError(f"{path.name}: expected transparent corners")
    # Glyph pixels must exist (pure white, opaque).
    white = 0
    for y in range(height):
        base = y * (stride + 1) + 1
        for x in range(width):
            p = base + x * 4
            if raw[p] > 250 and raw[p + 1] > 250 and raw[p + 2] > 250 and raw[p + 3] == 255:
                white += 1
    if white < width * height * 0.02:
        raise AssertionError(f"{path.name}: white glyph barely visible ({white} px)")
    return width, height, opaque


def main() -> None:
    for size in SIZES:
        path = OUT_DIR / f"icon{size}.png"
        write_png(path, size, render(size))
        width, height, opaque = verify_png(path)
        print(f"ok {path.name}: {width}x{height}, {path.stat().st_size} bytes, "
              f"{opaque} opaque px")


if __name__ == "__main__":
    main()
