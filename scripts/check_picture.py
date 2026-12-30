"""Generate a known picture and check horizontal alignment in a full desktop capture."""
import pathlib
import struct
import sys
import zlib


def chunk(name, data):
    return (struct.pack(">I", len(data)) + name + data
            + struct.pack(">I", zlib.crc32(name + data)))


def create(path, index):
    # Four saturated, asymmetric panels. Rotate them for each new file so a
    # screenshot of the previous photo cannot pass the test.
    palette = [(236, 37, 33), (28, 199, 42), (34, 51, 234), (245, 211, 18)]
    colors = [bytes(palette[(i + index) % 4]) for i in range(4)]
    data = b"".join((b"\0" + colors[i]*385 + colors[i+1]*515)*rows
                    for i, rows in [(0, 267), (2, 333)])
    header = struct.pack(">2I5B", 900, 600, 8, 2, 0, 0, 0)
    path.write_bytes(b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", header)
                     + chunk(b"IDAT", zlib.compress(data)) + chunk(b"IEND", b""))


def check(path, index):
    data = path.read_bytes()
    start, = struct.unpack_from("<I", data, 10)
    width, height = struct.unpack_from("<ii", data, 18)
    bpp, = struct.unpack_from("<H", data, 28)
    if data[:2] != b"BM" or bpp not in (24, 32):
        raise SystemExit("unexpected screen bitmap")
    rows = abs(height)
    stride = (width*bpp + 31)//32*4

    def color(x, y):
        offset = start + (rows-y-1 if height > 0 else y)*stride + x*(bpp//8)
        b, g, r = data[offset:offset+3]
        if r > 155 and g > 135 and b < 100:
            return 3
        if r > g+80 and r > b+80:
            return 0
        if g > r+65 and g > b+65:
            return 1
        if b > r+80 and b > g+80:
            return 2
        return -1

    # On a good frame both panels meet at the same column on adjacent rows.
    # Test contiguous scan lines in both halves to catch diagonal tearing.
    halves = [[], []]
    for y in range(rows):
        for half in (0, 1):
            left = (2*half+index) % 4
            right = (left+1) % 4
            if color(width*2//5, y) != left or color(width*3//5, y) != right:
                continue
            lo, hi = width*2//5, width*3//5
            while hi-lo > 1:
                mid = (hi+lo)//2
                if color(mid, y) == left:
                    lo = mid
                else:
                    hi = mid
            halves[half].append((y, hi))

    for lines in halves:
        if len(lines) < rows//10:
            raise SystemExit(f"{path}: expected panels missing")
        edges = sorted(x for y, x in lines)
        if edges[-len(edges)//20] - edges[len(edges)//20] > 5:
            raise SystemExit(f"{path}: horizontal tearing or inconsistent edges")
        if lines[-1][0]-lines[0][0]+1 > len(lines)*1.08:
            raise SystemExit(f"{path}: missing or corrupt scan lines")
    print(path.name, "aligned", [len(h) for h in halves], "rows")


if __name__ == "__main__":
    mode, name, n = sys.argv[1:]
    (create if mode == "create" else check)(pathlib.Path(name), int(n))
