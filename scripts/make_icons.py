"""Render the committed raster icons from crates/app/assets/albumen.svg.

Needs `resvg` (cargo install resvg). Run it only after editing the SVG.
"""
import re
import struct
import subprocess
import sys
import tempfile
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


def main():
    svg = (ASSETS / "albumen.svg").read_text(encoding="utf-8")
    with tempfile.TemporaryDirectory() as folder:
        images = {size: render(svg, size, Path(folder)) for size in MARGINS}
    (ASSETS / "albumen.ico").write_bytes(ico(images))
    (ASSETS / "albumen-256.png").write_bytes(images[256])


if __name__ == "__main__":
    sys.exit(main())
