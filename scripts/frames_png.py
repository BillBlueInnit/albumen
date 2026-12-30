"""Lossless PNG encoding for RGB and RGBA test snapshots, with no image dependencies."""
from pathlib import Path
import struct
import sys
import zlib
from check_picture import chunk


def save(path):
    w, h = map(int, path.stem.rsplit("-", 1)[-1].split("x"))
    colors = 4 if path.suffix == ".rgba" else 3
    stride = w*colors
    frame = path.read_bytes()
    if len(frame) != h*stride:
        raise ValueError(f"truncated {path.name}")
    rows = b"".join(b"\0"+frame[i:i+stride] for i in range(0, len(frame), stride))
    header = struct.pack(">2I5B", w, h, 8, 6 if colors == 4 else 2, 0, 0, 0)
    png = (b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", header)
           + chunk(b"IDAT", zlib.compress(rows, 2)) + chunk(b"IEND", b""))
    path.with_suffix(".png").write_bytes(png)


if __name__ == "__main__":
    for arg in sys.argv[1:]:
        for file in Path(arg).rglob("*.rgb*"):
            if file.suffix in (".rgb", ".rgba"):
                save(file)
