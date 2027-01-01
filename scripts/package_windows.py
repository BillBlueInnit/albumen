"""Package and measure the exact Windows Release assets. Uses only Python's stdlib."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import struct
import tomllib
import zipfile

TARGETS = {"x64": ("x86_64", 0x8664), "arm64": ("aarch64", 0xAA64), "x86": ("i686", 0x014C)}
# A guide and not a limit, see "Recommended sizes" in docs/RELEASE.md.
RECOMMENDED = {"exe": 20_000_000, "zip": 10_000_000}


def inspect_pe(image, expected):
    """Check the machine, section sizes and native imports of a PE32 or PE32+ binary."""
    def u32(offset):
        return struct.unpack_from("<I", image, offset)[0]

    pe = u32(60)
    machine, count = struct.unpack_from("<HH", image, pe + 4)
    header = pe + 24
    # The header of 32-bit programs has shorter fields before the list of directories.
    magic, directories = (b"\x0b\x01", 96) if expected == 0x014C else (b"\x0b\x02", 112)
    if (image[pe:pe + 4] != b"PE\0\0" or machine != expected
            or image[header:header + 2] != magic):
        raise ValueError("Unexpected PE architecture or format")
    # IMAGE_OPTIONAL_HEADER.Subsystem, at the same place in both, must be IMAGE_SUBSYSTEM_WINDOWS_GUI.
    if struct.unpack_from("<H", image, header + 68)[0] != 2:
        raise ValueError("Expected a Windows GUI executable without a console window")
    table = header + struct.unpack_from("<H", image, pe + 20)[0]
    sections = {}
    ranges = []
    for i in range(count):
        name, _, start, size, raw = struct.unpack_from("<8sIIII", image, table + i * 40)
        sections[name.rstrip(b"\0").decode("ascii")] = size
        ranges.append((start, start + size, raw))

    def offset(rva):
        for start, end, raw in ranges:
            if start <= rva < end:
                return raw + rva - start
        raise ValueError("Invalid PE import directory")

    imports = set()
    for index, stride, name_offset in [(1, 20, 12), (13, 32, 4)]:
        rva = u32(header + directories + index * 8)
        if not rva:
            continue
        pos = offset(rva)
        while (name_rva := u32(pos + name_offset)):
            start = offset(name_rva)
            imports.add(image[start:image.index(b"\0", start)].decode("ascii").lower())
            pos += stride
    runtime = [dll for dll in imports if re.match(r"(vcruntime|msvcp\d|msvcr\d|concrt\d|vcomp\d)", dll)]
    if runtime:
        raise ValueError(f"External VC runtime dependency {runtime}")
    return sections, sorted(imports)


def archive(path, files):
    with zipfile.ZipFile(path, "w", zipfile.ZIP_DEFLATED, compresslevel=9) as package:
        for file in files:
            if not file.stat().st_size:
                raise ValueError(f"Empty file {file.name}")
            package.write(file, file.name)
    with zipfile.ZipFile(path) as package:
        if package.namelist() != [f.name for f in files] or package.testzip():
            raise ValueError(f"Invalid archive {path.name}")


def package(arch, version, out, debug):
    cpu, machine = TARGETS[arch]
    base = f"albumen-{version}-windows-{arch}"
    folder = Path("target") / f"{cpu}-pc-windows-msvc" / "release"
    exe = folder / "albumen.exe"
    image = exe.read_bytes()
    sections, imports = inspect_pe(image, machine)
    out.mkdir(exist_ok=True, parents=True)
    debug.mkdir(exist_ok=True, parents=True)
    portable = out / f"{base}.zip"
    archive(portable, [exe, Path("LICENSE"), Path("THIRD_PARTY_NOTICES.md")])
    # Symbols and measurements are for us, so they stay out of the release.
    archive(debug / f"{base}-pdb.zip", [folder / "albumen.pdb"])
    sizes = {"exe": len(image), "zip": portable.stat().st_size}
    excess = {k: max(0, v - RECOMMENDED[k]) for k, v in sizes.items()}
    report = dict(arch=arch, version=version, profile="release", bytes=sizes,
                  recommended=RECOMMENDED, excess_bytes=excess, pe_sections=sections, imports=imports,
                  exe_sha256=hashlib.sha256(image).hexdigest(),
                  zip_sha256=hashlib.sha256(portable.read_bytes()).hexdigest())
    (debug / f"{base}-sizes.json").write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")
    lines = [f"### Windows {arch} · {version}", "", "| Asset | Bytes | Recommended (bytes) | Above (bytes) |",
             "|---|---:|---:|---:|"]
    for key, size in sizes.items():
        lines.append(f"| {key.upper()} | {size:,} | {RECOMMENDED[key]:,} | {excess[key]:,} |")
    lines += ["", "Largest PE sections by raw bytes", ""]
    for name, size in sorted(sections.items(), key=lambda x: -x[1])[:3]:
        lines.append(f"- {name}  {size:,}")
    if any(excess.values()):
        lines += ["", "Above the recommended size, which is fine if there is a reason for it."]
        print(f"::notice::Windows {arch} is above the recommended size. EXE {sizes['exe']} bytes, ZIP {sizes['zip']} bytes.")
    summary = "\n".join(lines) + "\n"
    print(summary)
    if "GITHUB_STEP_SUMMARY" in os.environ:
        with open(os.environ["GITHUB_STEP_SUMMARY"], "a", encoding="utf-8") as output:
            output.write(summary)


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("arch", choices=TARGETS)
    parser.add_argument("--out", type=Path, default=Path("target/packages"))
    parser.add_argument("--debug", type=Path, default=Path("target/packages/debug"))
    args = parser.parse_args()
    with open("Cargo.toml", "rb") as manifest:
        version = tomllib.load(manifest)["workspace"]["package"]["version"]
    package(args.arch, version, args.out, args.debug)
