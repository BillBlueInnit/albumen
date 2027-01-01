"""Package the macOS release: one archive with Albumen.app. Runs on macOS and uses only
Python's stdlib and tools of the system."""
import argparse
import os
from pathlib import Path
import re
import shutil
import subprocess
import tempfile

# A guide and not a limit, see "Recommended sizes" in docs/RELEASE.md.
LIMIT = 30_000_000
# Only parts of the system itself may be loaded.
SYSTEM = ("/usr/lib/", "/System/Library/")


def run(*command):
    return subprocess.run(command, check=True, capture_output=True, text=True).stdout


def icon(picture, target):
    """The sizes that the Finder and the Dock ask for."""
    with tempfile.TemporaryDirectory(suffix=".iconset") as folder:
        for size in (16, 32, 128, 256, 512):
            for scale, suffix in ((1, ""), (2, "@2x")):
                pixels = str(size * scale)
                run("sips", "-z", pixels, pixels, str(picture), "--out", f"{folder}/icon_{size}x{size}{suffix}.png")
        run("iconutil", "--convert", "icns", "--output", str(target), folder)


def package(version, binary, out):
    base = f"albumen-{version}-macos-arm64"
    out.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory() as stage:
        app = Path(stage) / "Albumen.app"
        resources = app / "Contents/Resources"
        program = app / "Contents/MacOS/albumen"
        for folder in (resources, program.parent):
            folder.mkdir(parents=True)
        shutil.copy(binary, program)
        run("strip", "-x", str(program))
        if run("lipo", "-archs", str(program)).strip() != "arm64":
            raise SystemExit("The program is not for Apple silicon")
        libraries = re.findall(r"^\t(\S+)", run("otool", "-L", str(program)), re.M)
        foreign = [library for library in libraries if not library.startswith(SYSTEM)]
        if foreign:
            raise SystemExit(f"The program needs libraries that a Mac does not have: {foreign}")
        size = program.stat().st_size
        icon(Path("packaging/macos/albumen.png"), resources / "albumen.icns")
        for text in ("LICENSE", "THIRD_PARTY_NOTICES.md"):
            shutil.copy(text, resources)
        # The number of a bundle has no suffix such as "beta".
        plist = Path("packaging/macos/Info.plist").read_text(encoding="utf-8")
        plist = plist.replace("$VERSION", version).replace("$NUMBER", version.split("-")[0])
        (app / "Contents/Info.plist").write_text(plist, encoding="utf-8")
        run("plutil", "-lint", str(app / "Contents/Info.plist"))
        # Without a certificate, this is the least that Apple silicon needs to start it.
        run("codesign", "--force", "--sign", "-", str(app))
        run("codesign", "--verify", "--strict", str(app))
        run("ditto", "-c", "-k", "--keepParent", "--norsrc", str(app), str(out / f"{base}.zip"))
    packed = (out / f"{base}.zip").stat().st_size
    if size > LIMIT:
        print(f"::notice::The macOS program has {size} bytes, more than the recommended {LIMIT}.")
    summary = "\n".join([f"### macOS arm64 · {version}", "", "| File | Bytes |", "|---|---:|",
                         f"| albumen | {size:,} |", f"| {base}.zip | {packed:,} |", ""])
    print(summary)
    if "GITHUB_STEP_SUMMARY" in os.environ:
        with open(os.environ["GITHUB_STEP_SUMMARY"], "a", encoding="utf-8") as output:
            output.write(summary + "\n")


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("--binary", type=Path, default=Path("target/release/albumen"))
    parser.add_argument("--out", type=Path, default=Path("target/packages"))
    args = parser.parse_args()
    manifest = Path("Cargo.toml").read_text(encoding="utf-8")
    version = re.search(r'^\[workspace\.package\]$.*?^version = "(.+?)"$', manifest, re.M | re.S)[1]
    package(version, args.binary, args.out)
