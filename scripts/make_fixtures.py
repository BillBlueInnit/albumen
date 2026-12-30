#!/usr/bin/env python3
"""Generate deterministic synthetic media fixtures using only the Python standard library.

Outputs into --out (never committed to Git):
  - Albumen-01.jpg .. Albumen-NN.jpg: 1200x800 numbered JPEGs with descending
    1-minute timestamps on the same day (for Mixed-library regression fixtures).
  - extras/orient-1.jpg .. orient-8.jpg: small JPEGs with EXIF Orientation 1..8.
  - extras/icc-display-p3.jpg: small JPEG with an embedded Display P3 v2 ICC profile.
  - extras/alpha.png: RGBA8 PNG with transparent, semi-transparent, and opaque regions.
  - extras/corrupt-truncated.jpg, corrupt-bad-header.jpg, corrupt-truncated.png.
"""

import argparse
import colorsys
import datetime as dt
import hashlib
import os
import pathlib
import struct
import zlib

# Standard 5x7 bitmap font for digits 0-9.
DIGITS = {
    "0": ["01110", "10001", "10011", "10101", "11001", "10001", "01110"],
    "1": ["00100", "01100", "00100", "00100", "00100", "00100", "01110"],
    "2": ["01110", "10001", "00001", "00110", "01000", "10000", "11111"],
    "3": ["11110", "00001", "00001", "01110", "00001", "00001", "11110"],
    "4": ["00010", "00110", "01010", "10010", "11111", "00010", "00010"],
    "5": ["11111", "10000", "11110", "00001", "00001", "10001", "01110"],
    "6": ["00110", "01000", "10000", "11110", "10001", "10001", "01110"],
    "7": ["11111", "00001", "00010", "00100", "01000", "01000", "01000"],
    "8": ["01110", "10001", "10001", "01110", "10001", "10001", "01110"],
    "9": ["01110", "10001", "10001", "01111", "00001", "00010", "01100"],
}

# Standard JPEG Annex K Huffman tables (DC luminance & chrominance, minimal EOB AC).
DC_LUM_BITS = [0, 1, 5, 1, 1, 1, 1, 1, 1, 0, 0, 0, 0, 0, 0, 0]
DC_LUM_VALS = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11]
DC_CHR_BITS = [0, 3, 1, 1, 1, 1, 1, 1, 1, 1, 1, 0, 0, 0, 0, 0]
DC_CHR_VALS = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11]
AC_BITS = [0, 2, 1, 3, 3, 2, 4, 3, 5, 5, 4, 4, 0, 0, 1, 125]
AC_VALS = (
    [0x01, 0x02, 0x03, 0x00, 0x04, 0x11, 0x05, 0x12, 0x21, 0x31, 0x41, 0x06, 0x13, 0x51, 0x61, 0x07]
    + [0x22, 0x71, 0x14, 0x32, 0x81, 0x91, 0xA1, 0x08, 0x23, 0x42, 0xB1, 0xC1, 0x15, 0x52, 0xD1, 0xF0]
    + [0x24, 0x33, 0x62, 0x72, 0x82, 0x09, 0x0A, 0x16, 0x17, 0x18, 0x19, 0x1A, 0x25, 0x26, 0x27, 0x28]
    + [0x29, 0x2A, 0x34, 0x35, 0x36, 0x37, 0x38, 0x39, 0x3A, 0x43, 0x44, 0x45, 0x46, 0x47, 0x48, 0x49]
    + [0x4A, 0x53, 0x54, 0x55, 0x56, 0x57, 0x58, 0x59, 0x5A, 0x63, 0x64, 0x65, 0x66, 0x67, 0x68, 0x69]
    + [0x6A, 0x73, 0x74, 0x75, 0x76, 0x77, 0x78, 0x79, 0x7A, 0x83, 0x84, 0x85, 0x86, 0x87, 0x88, 0x89]
    + [0x8A, 0x92, 0x93, 0x94, 0x95, 0x96, 0x97, 0x98, 0x99, 0x9A, 0xA2, 0xA3, 0xA4, 0xA5, 0xA6, 0xA7]
    + [0xA8, 0xA9, 0xAA, 0xB2, 0xB3, 0xB4, 0xB5, 0xB6, 0xB7, 0xB8, 0xB9, 0xBA, 0xC2, 0xC3, 0xC4, 0xC5]
    + [0xC6, 0xC7, 0xC8, 0xC9, 0xCA, 0xD2, 0xD3, 0xD4, 0xD5, 0xD6, 0xD7, 0xD8, 0xD9, 0xDA, 0xE1, 0xE2]
    + [0xE3, 0xE4, 0xE5, 0xE6, 0xE7, 0xE8, 0xE9, 0xEA, 0xF1, 0xF2, 0xF3, 0xF4, 0xF5, 0xF6, 0xF7, 0xF8]
    + [0xF9, 0xFA]
)


def build_huff_codes(bits, vals):
    codes = {}
    code = 0
    idx = 0
    for length_idx, count in enumerate(bits):
        bit_len = length_idx + 1
        for _ in range(count):
            codes[vals[idx]] = (code, bit_len)
            code += 1
            idx += 1
        code <<= 1
    return codes


DC_LUM_CODES = build_huff_codes(DC_LUM_BITS, DC_LUM_VALS)
DC_CHR_CODES = build_huff_codes(DC_CHR_BITS, DC_CHR_VALS)
AC_CODES = build_huff_codes(AC_BITS, AC_VALS)


class BitWriter:
    def __init__(self):
        self.buf = bytearray()
        self.acc = 0
        self.nbits = 0

    def write(self, value, length):
        self.acc = (self.acc << length) | (value & ((1 << length) - 1))
        self.nbits += length
        while self.nbits >= 8:
            self.nbits -= 8
            byte = (self.acc >> self.nbits) & 0xFF
            self.buf.append(byte)
            if byte == 0xFF:
                self.buf.append(0x00)

    def flush(self):
        if self.nbits > 0:
            pad = 8 - self.nbits
            self.write((1 << pad) - 1, pad)
        return bytes(self.buf)


def encode_dc(writer, diff, table):
    if diff == 0:
        code, length = table[0]
        writer.write(code, length)
        return
    mag = abs(diff)
    cat = mag.bit_length()
    code, length = table[cat]
    writer.write(code, length)
    writer.write(diff if diff > 0 else mag ^ ((1 << cat) - 1), cat)


def rgb_to_ycbcr(rgb):
    r, g, b = rgb
    y = int(round(0.299 * r + 0.587 * g + 0.114 * b))
    cb = int(round(128 - 0.168736 * r - 0.331264 * g + 0.5 * b))
    cr = int(round(128 + 0.5 * r - 0.418688 * g - 0.081312 * b))
    return (max(0, min(255, y)), max(0, min(255, cb)), max(0, min(255, cr)))


def seg(marker, payload):
    return marker + struct.pack(">H", len(payload) + 2) + payload


def build_exif_segment(orientation=1, datetime_original=None):
    entries = [(0x0112, 3, 1, struct.pack("<Hxx", orientation))]
    extra = bytearray()
    if datetime_original is not None:
        text = datetime_original.encode("ascii") + b"\x00"
        exif_ifd_offset = 8 + 2 + (len(entries) + 1) * 12 + 4
        entries.append((0x8769, 4, 1, struct.pack("<I", exif_ifd_offset)))
        exif_dt_offset = exif_ifd_offset + 2 + 12 + 4
        extra.extend(struct.pack("<H", 1))
        extra.extend(struct.pack("<HHII", 0x9003, 2, len(text), exif_dt_offset))
        extra.extend(struct.pack("<I", 0))
        extra.extend(text)
    tiff = bytearray(b"II*\x00" + struct.pack("<I", 8))
    tiff.extend(struct.pack("<H", len(entries)))
    for tag, typ, cnt, val in entries:
        tiff.extend(struct.pack("<HHI", tag, typ, cnt) + val)
    tiff.extend(struct.pack("<I", 0))
    tiff.extend(extra)
    return seg(b"\xff\xe1", b"Exif\x00\x00" + bytes(tiff))


def _icc_xyz(x, y, z):
    return struct.pack(">iii", int(round(x * 65536)), int(round(y * 65536)), int(round(z * 65536)))


def _icc_text_desc(text):
    ascii_bytes = text.encode("ascii") + b"\x00"
    payload = b"desc\x00\x00\x00\x00" + struct.pack(">I", len(ascii_bytes)) + ascii_bytes
    payload += b"\x00" * 12  # unicode & scriptcode counts/empty
    return payload


def _icc_curv_gamma(gamma):
    val = int(round(gamma * 256))
    return b"curv\x00\x00\x00\x00" + struct.pack(">IH", 1, val) + b"\x00\x00"


def build_display_p3_icc():
    """Build a minimal valid Display P3 v2.4 RGB ICC profile (D50 PCS)."""
    tags = [
        (b"desc", _icc_text_desc("Synthetic Display P3")),
        (b"cprt", b"text\x00\x00\x00\x00MIT\x00"),
        (b"wtpt", b"XYZ \x00\x00\x00\x00" + _icc_xyz(0.95047, 1.0, 1.08883)),
        (b"rXYZ", b"XYZ \x00\x00\x00\x00" + _icc_xyz(0.5151, 0.2412, -0.00105)),
        (b"gXYZ", b"XYZ \x00\x00\x00\x00" + _icc_xyz(0.2920, 0.6922, 0.0419)),
        (b"bXYZ", b"XYZ \x00\x00\x00\x00" + _icc_xyz(0.1571, 0.0666, 0.7841)),
        (b"rTRC", _icc_curv_gamma(2.2)),
        (b"gTRC", _icc_curv_gamma(2.2)),
        (b"bTRC", _icc_curv_gamma(2.2)),
    ]
    offset = 128 + 4 + len(tags) * 12
    table = bytearray(struct.pack(">I", len(tags)))
    body = bytearray()
    for sig, data in tags:
        padded = data + (b"\x00" * ((4 - (len(data) % 4)) % 4))
        table.extend(sig + struct.pack(">II", offset, len(data)))
        body.extend(padded)
        offset += len(padded)
    header = bytearray(128)
    struct.pack_into(">I", header, 0, offset)
    header[8:12] = b"\x02\x40\x00\x00"  # v2.4
    header[12:16] = b"mntr"
    header[16:20] = b"RGB "
    header[20:24] = b"XYZ "
    struct.pack_into(">6H", header, 24, 2026, 1, 1, 0, 0, 0)
    header[36:40] = b"acsp"
    header[40:44] = b"APPL"
    header[68:80] = _icc_xyz(0.9642, 1.0, 0.8249)  # D50 illuminant
    return bytes(header) + bytes(table) + bytes(body)


def encode_block_jpeg(width, height, color_at, extra_segments=()):
    """Encode an 8x8 block-grid baseline 4:4:4 JPEG using pure Python stdlib."""
    bw = (width + 7) // 8
    bh = (height + 7) // 8
    # Quantization tables: DC=1 so block colors are exact (within rounding).
    qt_lum = bytes([1] + [16] * 63)
    qt_chr = bytes([1] + [16] * 63)
    out = bytearray(b"\xff\xd8")
    out.extend(seg(b"\xff\xe0", b"JFIF\x00\x01\x01\x00\x00\x01\x00\x01\x00\x00"))
    for s in extra_segments:
        out.extend(s)
    out.extend(seg(b"\xff\xdb", b"\x00" + qt_lum))
    out.extend(seg(b"\xff\xdb", b"\x01" + qt_chr))
    out.extend(
        seg(
            b"\xff\xc0",
            struct.pack(">BHHB", 8, height, width, 3)
            + bytes([1, 0x11, 0, 2, 0x11, 1, 3, 0x11, 1]),
        )
    )
    out.extend(seg(b"\xff\xc4", b"\x00" + bytes(DC_LUM_BITS) + bytes(DC_LUM_VALS)))
    out.extend(seg(b"\xff\xc4", b"\x01" + bytes(DC_CHR_BITS) + bytes(DC_CHR_VALS)))
    out.extend(seg(b"\xff\xc4", b"\x10" + bytes(AC_BITS) + bytes(AC_VALS)))
    out.extend(seg(b"\xff\xc4", b"\x11" + bytes(AC_BITS) + bytes(AC_VALS)))
    out.extend(seg(b"\xff\xda", bytes([3, 1, 0x00, 2, 0x11, 3, 0x11, 0, 63, 0])))

    writer = BitWriter()
    prev_dc = [0, 0, 0]
    eob_code, eob_len = AC_CODES[0x00]
    for by in range(bh):
        for bx in range(bw):
            y, cb, cr = rgb_to_ycbcr(color_at(bx, by, bw, bh))
            for ch, val, table in ((0, y, DC_LUM_CODES), (1, cb, DC_CHR_CODES), (2, cr, DC_CHR_CODES)):
                # Level-shifted 8x8 DCT DC coefficient is 8 * (val - 128).
                dc = 8 * (val - 128)
                encode_dc(writer, dc - prev_dc[ch], table)
                prev_dc[ch] = dc
                writer.write(eob_code, eob_len)
    out.extend(writer.flush())
    out.extend(b"\xff\xd9")
    return bytes(out)


def palette_color(index):
    # Golden-angle HSV hues keep neighboring indices and 01 vs 08 visually distinct.
    hue = ((index - 1) * 0.618033988749895) % 1.0
    r, g, b = colorsys.hsv_to_rgb(hue, 0.58, 0.68)
    return (int(round(r * 255)), int(round(g * 255)), int(round(b * 255)))


def numbered_color_fn(index):
    label = f"{index:02d}"
    bg = palette_color(index)
    fg = (245, 245, 245)
    stripe = (min(255, bg[0] + 40), min(255, bg[1] + 40), min(255, bg[2] + 40))

    def color_at(bx, by, bw, bh):
        if by < 4 or by >= bh - 4 or bx < 4 or bx >= bw - 4:
            return stripe
        scale = max(2, min(bw // 18, bh // 12))
        text_w = (len(label) * 6 - 1) * scale
        text_h = 7 * scale
        ox = (bw - text_w) // 2
        oy = (bh - text_h) // 2
        lx = bx - ox
        ly = by - oy
        if 0 <= lx < text_w and 0 <= ly < text_h:
            gx, gy = lx // scale, ly // scale
            char_idx = gx // 6
            col = gx % 6
            if col < 5 and char_idx < len(label) and DIGITS[label[char_idx]][gy][col] == "1":
                return fg
        return bg

    return color_at


def make_orient_color_fn():
    # Asymmetric L-shape + marker corner so every EXIF orientation 1..8 is visually distinct.
    def color_at(bx, by, bw, bh):
        if by < bh // 4 and bx < bw // 2:
            return (220, 48, 48)  # top-left red bar
        if bx < bw // 4 and by < bh * 3 // 4:
            return (40, 175, 90)  # left green stem
        if bx >= bw * 3 // 4 and by >= bh * 3 // 4:
            return (40, 110, 235)  # bottom-right blue corner
        return (230, 232, 236)

    return color_at


def png_chunk(name, data):
    return struct.pack(">I", len(data)) + name + data + struct.pack(">I", zlib.crc32(name + data) & 0xFFFFFFFF)


def make_alpha_png(width=64, height=64):
    raw = bytearray()
    for y in range(height):
        raw.append(0)  # filter type None
        for x in range(width):
            if y < height // 2 and x < width // 2:
                rgba = (220, 60, 40, 0)  # fully transparent
            elif y < height // 2:
                rgba = (40, 140, 220, 128)  # semi-transparent
            elif x < width // 2:
                rgba = (40, 190, 90, 255)  # opaque green
            else:
                alpha = int((x - width // 2) * 255 / max(1, (width // 2) - 1))
                rgba = (240, 190, 40, alpha)
            raw.extend(rgba)
    ihdr = struct.pack(">IIBBBBB", width, height, 8, 6, 0, 0, 0)
    return b"\x89PNG\r\n\x1a\n" + png_chunk(b"IHDR", ihdr) + png_chunk(b"IDAT", zlib.compress(bytes(raw), 6)) + png_chunk(b"IEND", b"")


def write_with_mtime(path, data, unix_ts):
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_bytes(data)
    os.utime(path, (unix_ts, unix_ts))
    return hashlib.sha256(data).hexdigest()


def parse_size(text):
    w_s, h_s = text.lower().split("x", 1)
    w, h = int(w_s), int(h_s)
    if w <= 0 or h <= 0 or w % 8 != 0 or h % 8 != 0:
        raise argparse.ArgumentTypeError("size must be positive multiples of 8 (e.g. 1200x800)")
    return (w, h)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--out", required=True, type=pathlib.Path, help="Output directory")
    parser.add_argument("--count", type=int, default=24, help="Number of Albumen-XX.jpg fixtures")
    parser.add_argument("--size", type=parse_size, default=(1200, 800), help="Main fixture WxH (default 1200x800)")
    parser.add_argument(
        "--base-time",
        default="2026-12-30T12:00:00Z",
        help="UTC timestamp for Albumen-01.jpg (subsequent files step back 1 minute)",
    )
    parser.add_argument("--manifest", action="store_true", help="Print SHA-256 manifest to stdout")
    args = parser.parse_args()

    base = dt.datetime.fromisoformat(args.base_time.replace("Z", "+00:00"))
    if base.tzinfo is None:
        base = base.replace(tzinfo=dt.timezone.utc)
    base_ts = int(base.timestamp())
    w, h = args.size
    manifest = []

    for i in range(1, args.count + 1):
        when = base - dt.timedelta(minutes=i - 1)
        exif = build_exif_segment(1, when.strftime("%Y:%m:%d %H:%M:%S"))
        data = encode_block_jpeg(w, h, numbered_color_fn(i), extra_segments=(exif,))
        path = args.out / f"Albumen-{i:02d}.jpg"
        digest = write_with_mtime(path, data, base_ts - (i - 1) * 60)
        manifest.append((path.relative_to(args.out).as_posix(), len(data), digest))

    extras = args.out / "extras"
    orient_fn = make_orient_color_fn()
    for orient in range(1, 9):
        exif = build_exif_segment(orient)
        data = encode_block_jpeg(96, 64, orient_fn, extra_segments=(exif,))
        path = extras / f"orient-{orient}.jpg"
        digest = write_with_mtime(path, data, base_ts)
        manifest.append((path.relative_to(args.out).as_posix(), len(data), digest))

    icc_payload = b"ICC_PROFILE\x00\x01\x01" + build_display_p3_icc()
    icc_jpg = encode_block_jpeg(96, 64, make_orient_color_fn(), extra_segments=(seg(b"\xff\xe2", icc_payload),))
    p = extras / "icc-display-p3.jpg"
    manifest.append((p.relative_to(args.out).as_posix(), len(icc_jpg), write_with_mtime(p, icc_jpg, base_ts)))

    alpha = make_alpha_png(64, 64)
    p = extras / "alpha.png"
    manifest.append((p.relative_to(args.out).as_posix(), len(alpha), write_with_mtime(p, alpha, base_ts)))

    corrupt_files = {
        "corrupt-truncated.jpg": icc_jpg[: len(icc_jpg) // 2],
        "corrupt-bad-header.jpg": b"NOTAJPEG" + bytes(range(64)),
        "corrupt-truncated.png": alpha[: len(alpha) // 2],
    }
    for name, payload in corrupt_files.items():
        p = extras / name
        manifest.append((p.relative_to(args.out).as_posix(), len(payload), write_with_mtime(p, payload, base_ts)))

    if args.manifest:
        for rel, size, digest in manifest:
            print(f"{digest}  {size:8d}  {rel}")


if __name__ == "__main__":
    main()
