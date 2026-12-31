#!/usr/bin/env python3
"""Report large pure-black rectangles in captured window PNGs (stdlib only).

Pure black means R, G, B <= 2 (dark themes use ~#202020 or #272727 and the dark
viewer backdrop uses #111111, none of which count). The image is divided into
16x16 px cells; a cell counts as black when at least 90% of its pixels are pure
black. A file is flagged when its largest all-black cell rectangle is at least
1.0% of the image area and at least 32 px wide and tall. Exits 0 (report only)
unless --fail is given, so artifacts and GitHub warnings are produced together.
"""

import argparse
import json
import os
from pathlib import Path
import struct
import sys
import zlib

CELL = 16


def paeth(a, b, c):
    p = a + b - c
    pa, pb, pc = abs(p - a), abs(p - b), abs(p - c)
    if pa <= pb and pa <= pc:
        return a
    if pb <= pc:
        return b
    return c


def read_png(path):
    data = Path(path).read_bytes()
    if data[:8] != b"\x89PNG\r\n\x1a\n":
        raise ValueError(f"{path}: not a PNG")
    pos = 8
    idat = bytearray()
    width = height = bit_depth = color_type = interlace = None
    while pos < len(data):
        length = struct.unpack_from(">I", data, pos)[0]
        kind = data[pos + 4 : pos + 8]
        payload = data[pos + 8 : pos + 8 + length]
        pos += 12 + length
        if kind == b"IHDR":
            width, height, bit_depth, color_type, _, _, interlace = struct.unpack(">IIBBBBB", payload)
        elif kind == b"IDAT":
            idat.extend(payload)
        elif kind == b"IEND":
            break
    if bit_depth != 8 or color_type not in (2, 6) or interlace != 0:
        raise ValueError(f"{path}: expected non-interlaced 8-bit RGB/RGBA PNG, got depth={bit_depth} type={color_type} interlace={interlace}")

    channels = 3 if color_type == 2 else 4
    bpp = channels
    stride = width * channels
    raw = zlib.decompress(bytes(idat))
    expected = (stride + 1) * height
    if len(raw) < expected:
        raise ValueError(f"{path}: truncated image data ({len(raw)} < {expected})")

    rows = []
    prev = bytearray(stride)
    offset = 0
    for _ in range(height):
        ftype = raw[offset]
        offset += 1
        row = bytearray(raw[offset : offset + stride])
        offset += stride
        if ftype == 1:
            for i in range(bpp, stride):
                row[i] = (row[i] + row[i - bpp]) & 0xFF
        elif ftype == 2:
            for i in range(stride):
                row[i] = (row[i] + prev[i]) & 0xFF
        elif ftype == 3:
            for i in range(stride):
                left = row[i - bpp] if i >= bpp else 0
                row[i] = (row[i] + ((left + prev[i]) >> 1)) & 0xFF
        elif ftype == 4:
            for i in range(stride):
                left = row[i - bpp] if i >= bpp else 0
                up = prev[i]
                ul = prev[i - bpp] if i >= bpp else 0
                row[i] = (row[i] + paeth(left, up, ul)) & 0xFF
        elif ftype != 0:
            raise ValueError(f"{path}: invalid PNG filter type {ftype}")
        rows.append(row)
        prev = row
    return width, height, channels, rows


def largest_black_cells(matrix, cols, rows):
    heights = [0] * cols
    best = (0, 0, 0, 0, 0)  # area, x0, y0, x1, y1 (exclusive)
    for y in range(rows):
        line = matrix[y]
        for x in range(cols):
            heights[x] = heights[x] + 1 if line[x] else 0
        stack = []  # (start_x, height)
        x = 0
        while x <= cols:
            h = heights[x] if x < cols else 0
            start = x
            while stack and stack[-1][1] > h:
                sx, sh = stack.pop()
                area = sh * (x - sx)
                if area > best[0]:
                    best = (area, sx, y - sh + 1, x, y + 1)
                start = sx
            stack.append((start, h))
            x += 1
    return best


def analyze_image(path):
    w, h, channels, pixels = read_png(path)
    cols = (w + CELL - 1) // CELL
    rows = (h + CELL - 1) // CELL
    matrix = [[0] * cols for _ in range(rows)]
    black_pixels = 0
    for y, row in enumerate(pixels):
        for x in range(w):
            p = x * channels
            if row[p] <= 2 and row[p + 1] <= 2 and row[p + 2] <= 2:
                black_pixels += 1
    for gy in range(rows):
        y_start = gy * CELL
        y_end = min(h, y_start + CELL)
        for gx in range(cols):
            x_start = gx * CELL
            x_end = min(w, x_start + CELL)
            total = (y_end - y_start) * (x_end - x_start)
            black = 0
            for y in range(y_start, y_end):
                row = pixels[y]
                for x in range(x_start, x_end):
                    p = x * channels
                    if row[p] <= 2 and row[p + 1] <= 2 and row[p + 2] <= 2:
                        black += 1
            matrix[gy][gx] = 1 if black * 10 >= total * 9 else 0

    area_cells, x0, y0, x1, y1 = largest_black_cells(matrix, cols, rows)
    bx0, by0 = x0 * CELL, y0 * CELL
    bx1, by1 = min(w, x1 * CELL), min(h, y1 * CELL)
    bw, bh = bx1 - bx0, by1 - by0
    block_area = area_cells * CELL * CELL
    block_pct = 100.0 * block_area / (w * h)
    black_pct = 100.0 * black_pixels / (w * h)
    flagged = block_pct >= 1.0 and bw >= 32 and bh >= 32
    return {
        "file": Path(path).name,
        "width": w,
        "height": h,
        "black_percent": round(black_pct, 3),
        "largest_black_block_percent": round(block_pct, 3),
        "block_width": bw,
        "block_height": bh,
        "block_origin": [bx0, by0],
        "flagged": flagged,
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("directory", type=Path)
    parser.add_argument("--fail", action="store_true", help="exit 1 when a large pure-black block is found")
    args = parser.parse_args()

    files = sorted(args.directory.glob("*.png")) if args.directory.is_dir() else []
    reports = [analyze_image(p) for p in files]
    flagged = [r for r in reports if r["flagged"]]

    lines = [
        "| Image | Pure black % | Largest black block % | Block px | Flag |",
        "| --- | ---: | ---: | --- | --- |",
    ]
    for r in reports:
        flag = "YES" if r["flagged"] else "no"
        print(
            f"{r['file']}: black={r['black_percent']:.2f}% "
            f"max_block={r['largest_black_block_percent']:.2f}% ({r['block_width']}x{r['block_height']}) flag={flag}"
        )
        lines.append(
            f"| `{r['file']}` | {r['black_percent']:.2f}% | {r['largest_black_block_percent']:.2f}% "
            f"| {r['block_width']}x{r['block_height']} | {flag} |"
        )
    if not files:
        print(f"::warning::No PNG screenshots found in {args.directory}")
        lines.append("\nNo PNG screenshots found.")

    (args.directory / "black-report.json").write_text(
        json.dumps({"flagged_count": len(flagged), "files": reports}, indent=2) + "\n", encoding="utf-8"
    )
    (args.directory / "black-report.txt").write_text("\n".join(lines) + "\n", encoding="utf-8")
    summary_path = os.environ.get("GITHUB_STEP_SUMMARY")
    if summary_path:
        with open(summary_path, "a", encoding="utf-8") as handle:
            handle.write("\n### Pure-black block check\n\n" + "\n".join(lines) + "\n")

    for r in flagged:
        print(
            f"::warning::{r['file']} has a large pure-black region: "
            f"{r['block_width']}x{r['block_height']} ({r['largest_black_block_percent']:.2f}% of window)"
        )

    if args.fail and flagged:
        sys.exit(1)


if __name__ == "__main__":
    main()
