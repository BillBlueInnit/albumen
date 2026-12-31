"""Render the committed raster icons from crates/app/assets/albumen.svg.

Needs `resvg` (cargo install resvg). Run it only after editing the SVG.
With `--shadows` it only draws the soft shadows, which needs nothing.
"""
import math
import re
import struct
import subprocess
import sys
import tempfile
import zlib
from pathlib import Path

ASSETS = Path(__file__).resolve().parent.parent / "crates" / "app" / "assets"
# Icon size -> margin in pixels. The tile spans 4..44 of the 48 unit canvas, so a
# whole-pixel margin keeps its straight edges sharp at every size.
MARGINS = {16: 1, 20: 1, 24: 2, 32: 2, 40: 3, 48: 4, 64: 5, 256: 21}


def render(svg, size, folder):
    scale = (size - 2 * MARGINS[size]) / 40
    origin, extent = 4 - MARGINS[size] / scale, size / scale
    box = f'viewBox="{origin:.5f} {origin:.5f} {extent:.5f} {extent:.5f}"'
    source, target = folder / f"{size}.svg", folder / f"{size}.png"
    source.write_text(re.sub(r'viewBox="[^"]*"', box, svg, count=1), encoding="utf-8")
    subprocess.run(["resvg", "-w", str(size), "-h", str(size), source, target], check=True)
    return target.read_bytes()


def ico(images):
    entries, data = b"", b""
    offset = 6 + 16 * len(images)
    for size, png in images.items():
        edge = size % 256  # 0 means 256
        entries += struct.pack("<BBBBHHII", edge, edge, 0, 0, 1, 32, len(png), offset + len(data))
        data += png
    return struct.pack("<HHH", 0, 1, len(images)) + entries + data


# Name -> blur, the room for it around the box and the part of the box that is not stretched,
# in pixels. `SoftShadow` in crates/app/ui/widgets/surface.slint repeats the last two numbers.
SHADOWS = {"near": (6, 16, 16), "wide": (14, 40, 48)}
CORNER = 8


def shadow(sigma, margin, kept):
    """The blurred shape of a box with round corners, in black. Its middle can be stretched."""
    edge = 2 * (margin + kept) + 1
    low, high = margin, edge - margin

    def inside(x, y):
        dx = max(low + CORNER - x, x - (high - CORNER), 0)
        dy = max(low + CORNER - y, y - (high - CORNER), 0)
        within = low <= x <= high and low <= y <= high
        return min(1, max(0, CORNER + 0.5 - math.hypot(dx, dy))) if within else 0

    kernel = [math.exp(-(i * i) / (2 * sigma * sigma)) for i in range(-3 * sigma, 3 * sigma + 1)]
    kernel = [weight / sum(kernel) for weight in kernel]

    def blur(rows):
        reach = 3 * sigma
        padded = [[0] * reach + row + [0] * reach for row in rows]
        return [[sum(map(lambda a, b: a * b, kernel, row[x:])) for x in range(edge)] for row in padded]

    rows = [[inside(x + 0.5, y + 0.5) for x in range(edge)] for y in range(edge)]
    rows = [list(row) for row in zip(*blur([list(row) for row in zip(*blur(rows))]))]
    # Gray and alpha.
    pixels = b"".join(b"\0" + b"".join(bytes((0, round(a * 255))) for a in row) for row in rows)

    def chunk(kind, data):
        return struct.pack(">I", len(data)) + kind + data + struct.pack(">I", zlib.crc32(kind + data))

    header = struct.pack(">IIBBBBB", edge, edge, 8, 4, 0, 0, 0)
    return b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", header) + chunk(b"IDAT", zlib.compress(pixels, 9)) + chunk(b"IEND", b"")


def main():
    for name, sizes in SHADOWS.items():
        (ASSETS / f"shadow-{name}.png").write_bytes(shadow(*sizes))
    if "--shadows" in sys.argv:
        return
    svg = (ASSETS / "albumen.svg").read_text(encoding="utf-8")
    with tempfile.TemporaryDirectory() as folder:
        images = {size: render(svg, size, Path(folder)) for size in MARGINS}
    (ASSETS / "albumen.ico").write_bytes(ico(images))
    (ASSETS / "albumen-256.png").write_bytes(images[256])


if __name__ == "__main__":
    sys.exit(main())
