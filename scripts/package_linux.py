"""Package the Linux release: one archive to run from anywhere, and .deb, .rpm and Arch
packages with the same program. Needs `nfpm` in PATH. Uses only Python's stdlib."""
import argparse
import gzip
import os
from pathlib import Path
import re
import shutil
import subprocess
import tarfile
import tempfile

# The newest glibc symbol that the program may need. Older systems would not start it.
GLIBC = (2, 35)
# A guide and not a limit, see "Recommended sizes" in docs/RELEASE.md.
LIMIT = 30_000_000
FORMATS = {"deb": "deb", "rpm": "rpm", "archlinux": "pkg.tar.zst"}


def read_elf(option, binary):
    # Its words are translated, and are searched for below.
    return subprocess.run(["readelf", option, binary], check=True, capture_output=True, text=True,
                          env=os.environ | {"LC_ALL": "C"}).stdout


def check(binary):
    dynamic = read_elf("-dW", binary)
    if re.search(r"\((RPATH|RUNPATH)\)", dynamic):
        raise SystemExit("The program looks for libraries in a folder of the build machine")
    symbols = read_elf("-VW", binary)
    needed = max(tuple(map(int, v.split("."))) for v in re.findall(r"GLIBC_(\d+\.\d+)", symbols))
    if needed > GLIBC:
        raise SystemExit(f"Needs glibc {needed}, more than {GLIBC}")
    libraries = re.findall(r"Shared library: \[(.+?)\]", dynamic)
    print("Libraries:", ", ".join(libraries), "· glibc", ".".join(map(str, needed)))


def archive(path, folder, files):
    def anonymous(entry):
        entry.uid = entry.gid = 0
        entry.uname = entry.gname = "root"
        entry.mode = 0o755 if entry.name.endswith("/albumen") else 0o644
        return entry

    with gzip.GzipFile(path, "wb", compresslevel=9, mtime=0) as packed, tarfile.open(fileobj=packed, mode="w") as tar:
        for file in files:
            tar.add(file, f"{folder}/{file.name}", filter=anonymous)


def package(version, binary, out):
    base = f"albumen-{version}-linux-x64"
    out.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory() as stage:
        program = Path(stage) / "albumen"
        subprocess.run([os.environ.get("STRIP", "strip"), "--strip-all", "-o", program, binary], check=True)
        # Some versions of strip leave an empty file behind and report success.
        size = program.stat().st_size
        shown = subprocess.run([program, "--help"], capture_output=True, text=True).stderr if os.access(program, os.X_OK) else ""
        if size < 1_000_000 or f"albumen {version}" not in shown:
            raise SystemExit(f"The stripped program does not work ({size} bytes)")
        check(program)
        archive(out / f"{base}.tar.gz", base, [program, Path("LICENSE"), Path("THIRD_PARTY_NOTICES.md")])
        config = Path("packaging/linux/nfpm.yaml")
        # nfpm leaves the suffix of a beta out of Arch packages. There it is written without a
        # hyphen, and pacman sorts 0.1.0beta.1 before 0.1.0.
        arch_config = Path(stage) / "arch.yaml"
        arch_config.write_text(config.read_text(encoding="utf-8").replace("version_schema: semver", "version_schema: none"),
                               encoding="utf-8")
        for kind, suffix in FORMATS.items():
            is_arch = kind == "archlinux"
            environment = os.environ | {"VERSION": version.replace("-", "") if is_arch else version, "STAGE": stage}
            target = out / f"{base}.{suffix}"
            subprocess.run(["nfpm", "package", "--config", arch_config if is_arch else config, "--packager", kind,
                            "--target", target], check=True, env=environment)
    lines = [f"### Linux x64 · {version}", "", "| File | Bytes |", "|---|---:|", f"| albumen | {size:,} |"]
    lines += [f"| {file.name} | {file.stat().st_size:,} |" for file in sorted(out.glob(f"{base}.*"))]
    if size > LIMIT:
        print(f"::notice::The Linux program has {size} bytes, more than the recommended {LIMIT}.")
    summary = "\n".join(lines) + "\n"
    print(summary)
    if "GITHUB_STEP_SUMMARY" in os.environ:
        with open(os.environ["GITHUB_STEP_SUMMARY"], "a", encoding="utf-8") as output:
            output.write(summary)


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("--binary", type=Path, default=Path("target/release/albumen"))
    parser.add_argument("--out", type=Path, default=Path("target/packages"))
    args = parser.parse_args()
    if shutil.which("nfpm") is None:
        parser.error("nfpm is not installed, see https://nfpm.goreleaser.com")
    # Python 3.10, which the build machine has, cannot read TOML by itself.
    manifest = Path("Cargo.toml").read_text(encoding="utf-8")
    version = re.search(r'^\[workspace\.package\]$.*?^version = "(.+?)"$', manifest, re.M | re.S)[1]
    package(version, args.binary, args.out)
