#!/usr/bin/env python3
"""Measure Albumen UI work under Xvfb using only Python's standard library.

Usage:
    python3 scripts/bench_ui.py target/release/albumen
    python3 scripts/bench_ui.py before/albumen after/albumen --renderer software

Each run gets its own portable directory and a copy of the fixture's data/cache,
so A and B never share database or log writes and the source fixture is untouched.
Slint's debug logger reports once per second: the frame count covers the trailing
second, and `layers created` describes only the last frame of that window. Here
`frames` is the sum of the reported 1-second frame counts (an approximate frame
total), `avg_fps` is their mean, and `layers_created` is the mean of the reported
per-last-frame layer counts (`layers_max` is the largest single report).
"""

import argparse
import ctypes as C
import ctypes.util
import json
import os
from pathlib import Path
import re
import shutil
import statistics
import struct
import subprocess
import sys
import tempfile
import threading
import time
import zlib

FPS_RE = re.compile(
    r"average frames per second:\s*(\d+)(?:\s+details from last frame:\s*\[(\d+)\s+layers created\])?"
)


def toml_string(value):
    return '"' + value.replace("\\", "\\\\").replace('"', '\\"') + '"'


def png_chunk(kind, payload):
    return (
        struct.pack(">I", len(payload))
        + kind
        + payload
        + struct.pack(">I", zlib.crc32(kind + payload) & 0xFFFFFFFF)
    )


def make_png(width, height, seed):
    rows = [
        bytes(
            channel
            for x in range(width)
            for channel in ((x * 3 + seed * 17 + y * 11) % 256, (x + seed * 7 + y * 5) % 256, (x * 2 + y + seed) % 256)
        )
        for y in range(16)
    ]
    raw = b"".join(b"\x00" + rows[y % 16] for y in range(height))
    return (
        b"\x89PNG\r\n\x1a\n"
        + png_chunk(b"IHDR", struct.pack(">IIBBBBB", width, height, 8, 2, 0, 0, 0))
        + png_chunk(b"IDAT", zlib.compress(raw, 1))
        + png_chunk(b"IEND", b"")
    )


def prepare_portable(binary, fixture, work):
    portable = work / "portable"
    portable.mkdir(parents=True)
    run_exe = portable / "albumen"
    shutil.copy2(binary, run_exe)
    (portable / "portable.txt").write_text("portable\n", encoding="utf-8")

    data_dir = portable / "data"
    data_dir.mkdir(exist_ok=True)
    lib_dir = None
    if fixture is not None and (fixture / "data" / "config.toml").is_file():
        shutil.copytree(fixture / "data", data_dir, dirs_exist_ok=True)
        if (fixture / "cache").is_dir():
            shutil.copytree(
                fixture / "cache",
                portable / "cache",
                dirs_exist_ok=True,
                ignore=shutil.ignore_patterns("logs", "crashes"),
            )
        candidate_lib = fixture / "lib"
        if candidate_lib.is_dir():
            lib_dir = candidate_lib

    if lib_dir is None:
        lib_dir = work / "synthetic-photos"
        lib_dir.mkdir()
        for i in range(240):
            (lib_dir / f"photo-{i:03d}.png").write_bytes(make_png(480, 360, i * 11 + 3))

    config_path = data_dir / "config.toml"
    original = config_path.read_text(encoding="utf-8") if config_path.exists() else ""
    lines = [
        line
        for line in original.splitlines()
        if not line.startswith(("library_roots", "all_local_disks_authorized", "check_updates_on_startup"))
    ]
    lines.extend(
        [
            f"library_roots = [{toml_string(str(lib_dir.resolve()))}]",
            "all_local_disks_authorized = false",
            "check_updates_on_startup = false",
        ]
    )
    config_path.write_text("\n".join(lines) + "\n", encoding="utf-8")
    return run_exe


class Xvfb:
    def __init__(self, sysroot, work, log_path, width=1400, height=900):
        self.sysroot = Path(sysroot) if sysroot else None
        self.work = Path(work)
        self.log_path = Path(log_path)
        self.width = width
        self.height = height
        self.proc = None
        self.display_name = None
        self.log = None
        self.display = None
        self.use_loader = False
        self.lib_dir = (
            self.sysroot / "usr/lib/x86_64-linux-gnu"
            if self.sysroot and (self.sysroot / "usr/lib/x86_64-linux-gnu").is_dir()
            else None
        )

    def find_binary(self):
        if self.sysroot:
            candidate = self.sysroot / "usr/bin/Xvfb"
            if candidate.is_file():
                return str(candidate)
        return shutil.which("Xvfb")

    def child_env(self, base):
        env = dict(base)
        if self.sysroot and self.lib_dir:
            # Only usr/lib: adding sysroot/lib here breaks the host shell's libreadline.
            env["LD_LIBRARY_PATH"] = f"{self.lib_dir}:{env.get('LD_LIBRARY_PATH', '')}".rstrip(":")
            xkb = self.sysroot / "usr/share/X11/xkb"
            env["XKB_CONFIG_ROOT"] = str(xkb)
        return env

    def __enter__(self):
        xvfb = self.find_binary()
        if not xvfb:
            raise RuntimeError("Xvfb not found; install xvfb or pass --sysroot")
        for num in range(100, 2000):
            if Path(f"/tmp/.X11-unix/X{num}").exists() or Path(f"/tmp/.X{num}-lock").exists():
                continue
            self.display_name = f":{num}"
            break
        else:
            raise RuntimeError("no free X display number")

        cwd = self.work
        self.log = open(self.log_path, "wb")
        cmd = [
            xvfb,
            self.display_name,
            "-screen",
            "0",
            f"{self.width}x{self.height}x24",
            "-nolisten",
            "tcp",
            "-ac",
        ]
        if self.sysroot and (self.sysroot / "usr/bin/xkbcomp").is_file():
            # This sysroot Xvfb has a baked-in relative ./usrbin/xkbcomp path. Run it
            # through the loader so its own libs resolve while host /bin/sh stays clean.
            lib_root = self.sysroot / "lib/x86_64-linux-gnu"
            xkb_cwd = self.work / "xvfb-cwd"
            (xkb_cwd / "usrbin").mkdir(parents=True, exist_ok=True)
            wrapper = xkb_cwd / "usrbin/xkbcomp"
            wrapper.write_text(
                "#!/bin/sh\n"
                f'export LD_LIBRARY_PATH="{self.lib_dir}"\n'
                f'exec "{self.sysroot / "usr/bin/xkbcomp"}" "$@"\n',
                encoding="utf-8",
            )
            wrapper.chmod(0o755)
            loader = next(
                (
                    p
                    for p in (
                        Path("/lib64/ld-linux-x86-64.so.2"),
                        Path("/lib/x86_64-linux-gnu/ld-linux-x86-64.so.2"),
                    )
                    if p.is_file()
                ),
                None,
            )
            if loader is not None and lib_root.is_dir():
                self.use_loader = True
                cwd = xkb_cwd
                cmd = [
                    str(loader),
                    "--library-path",
                    f"{self.lib_dir}:{lib_root}",
                    *cmd,
                ]
            env = dict(os.environ)
            env.pop("LD_LIBRARY_PATH", None)
        else:
            env = self.child_env(os.environ)
        env["PATH"] = str(Path(self.sysroot / "usr/bin")) + ":" + env.get("PATH", "") if self.sysroot else env.get("PATH", "")
        self.proc = subprocess.Popen(cmd, cwd=str(cwd), env=env, stdout=self.log, stderr=subprocess.STDOUT)

        try:
            deadline = time.monotonic() + 10
            while time.monotonic() < deadline:
                if self.proc.poll() is not None:
                    raise RuntimeError(f"Xvfb exited early with {self.proc.returncode}")
                if Path(f"/tmp/.X11-unix/X{self.display_name[1:]}").exists():
                    break
                time.sleep(0.05)
            else:
                raise RuntimeError("Xvfb did not create its socket in 10 seconds")
        except Exception as err:
            self.__exit__(None, None, None)
            tail = self.log_path.read_text(encoding="utf-8", errors="replace").splitlines()[-20:]
            raise RuntimeError(f"{err}\nXvfb log:\n" + "\n".join(tail)) from err
        return self

    def __exit__(self, exc_type, exc, tb):
        if self.proc is not None:
            self.proc.terminate()
            try:
                self.proc.wait(timeout=5)
            except subprocess.TimeoutExpired:
                self.proc.kill()
                self.proc.wait(timeout=5)
        if self.log is not None:
            self.log.close()


class XTest:
    def __init__(self, lib_dir, display):
        self.display_name = display

        def load(name, soname):
            if lib_dir and (Path(lib_dir) / soname).is_file():
                return C.CDLL(str(Path(lib_dir) / soname), mode=C.RTLD_GLOBAL)
            return C.CDLL(ctypes.util.find_library(name) or soname, mode=C.RTLD_GLOBAL)

        self.x = load("X11", "libX11.so.6")
        self.t = load("Xtst", "libXtst.so.6")
        x, t = self.x, self.t
        x.XOpenDisplay.argtypes = [C.c_char_p]
        x.XOpenDisplay.restype = C.c_void_p
        x.XCloseDisplay.argtypes = [C.c_void_p]
        x.XDefaultRootWindow.argtypes = [C.c_void_p]
        x.XDefaultRootWindow.restype = C.c_ulong
        x.XFlush.argtypes = [C.c_void_p]
        x.XSetInputFocus.argtypes = [C.c_void_p, C.c_ulong, C.c_int, C.c_ulong]
        x.XQueryPointer.argtypes = [
            C.c_void_p,
            C.c_ulong,
            C.POINTER(C.c_ulong),
            C.POINTER(C.c_ulong),
            C.POINTER(C.c_int),
            C.POINTER(C.c_int),
            C.POINTER(C.c_int),
            C.POINTER(C.c_int),
            C.POINTER(C.c_uint),
        ]
        t.XTestFakeMotionEvent.argtypes = [C.c_void_p, C.c_int, C.c_int, C.c_int, C.c_ulong]
        t.XTestFakeButtonEvent.argtypes = [C.c_void_p, C.c_uint, C.c_int, C.c_ulong]

        deadline = time.monotonic() + 10
        self.d = None
        while time.monotonic() < deadline:
            self.d = x.XOpenDisplay(display.encode("ascii"))
            if self.d:
                break
            time.sleep(0.1)
        if not self.d:
            raise RuntimeError(f"cannot open X display {display}")

    def close(self):
        if self.d:
            self.x.XCloseDisplay(C.c_void_p(self.d))
            self.d = None

    def move(self, x, y):
        self.t.XTestFakeMotionEvent(C.c_void_p(self.d), -1, int(x), int(y), C.c_ulong(0))
        self.x.XFlush(C.c_void_p(self.d))
        time.sleep(0.03)

    def click(self, x=None, y=None, button=1):
        if x is not None and y is not None:
            self.move(x, y)
        handle = C.c_void_p(self.d)
        self.t.XTestFakeButtonEvent(handle, button, 1, C.c_ulong(0))
        self.x.XFlush(handle)
        time.sleep(0.02)
        self.t.XTestFakeButtonEvent(handle, button, 0, C.c_ulong(0))
        self.x.XFlush(handle)

    def wheel(self, direction):
        self.click(button=5 if direction > 0 else 4)

    def focus_window_under_pointer(self):
        handle = C.c_void_p(self.d)
        root = self.x.XDefaultRootWindow(handle)
        w = C.c_ulong()
        child = C.c_ulong()
        ints = [C.c_int() for _ in range(4)]
        mask = C.c_uint()
        self.x.XQueryPointer(
            handle,
            root,
            C.byref(w),
            C.byref(child),
            C.byref(ints[0]),
            C.byref(ints[1]),
            C.byref(ints[2]),
            C.byref(ints[3]),
            C.byref(mask),
        )
        if child.value:
            self.x.XSetInputFocus(handle, child.value, 1, 0)
            self.x.XFlush(handle)


class StderrLog:
    def __init__(self, pipe, path):
        self.pipe = pipe
        self.records = []
        self.lock = threading.Lock()
        self.file = open(path, "w", encoding="utf-8")
        self.path = Path(path)
        self.thread = threading.Thread(target=self._run, daemon=True)
        self.thread.start()

    def _run(self):
        for raw in iter(self.pipe.readline, b""):
            stamp = time.monotonic()
            line = raw.decode("utf-8", errors="replace").rstrip("\n")
            with self.lock:
                self.records.append((stamp, line))
                self.file.write(line + "\n")
                self.file.flush()

    def between(self, start, end):
        with self.lock:
            return [line for stamp, line in self.records if start <= stamp <= end]

    def close(self):
        self.thread.join(timeout=10)
        self.file.close()
        self.pipe.close()


def read_proc(pid):
    stat_text = Path(f"/proc/{pid}/stat").read_text(encoding="ascii")
    fields = stat_text[stat_text.rfind(")") + 2 :].split()
    ticks = int(fields[11]) + int(fields[12])
    mem = {}
    for line in Path(f"/proc/{pid}/status").read_text(encoding="ascii").splitlines():
        for key in ("VmRSS", "RssAnon", "VmHWM"):
            if line.startswith(key + ":"):
                mem[key] = int(line.split()[1])
    return ticks, mem


def parse_metrics(lines):
    fps_values = []
    layer_values = []
    for line in lines:
        match = FPS_RE.search(line)
        if not match:
            continue
        fps_values.append(int(match.group(1)))
        if match.group(2) is not None:
            layer_values.append(int(match.group(2)))
    return {
        "frames": sum(fps_values),
        "avg_fps": round(statistics.mean(fps_values), 2) if fps_values else 0.0,
        "fps_reports": fps_values,
        "layers_created": round(statistics.mean(layer_values), 2) if layer_values else 0.0,
        "layers_max": max(layer_values) if layer_values else 0,
        "layers_reports": len(layer_values),
    }


def run_one(binary, label, args, repo, sysroot):
    with tempfile.TemporaryDirectory(prefix=f"albumen-bench-{label}-") as tmp:
        work = Path(tmp)
        for sub in ("run", "home", "config", "cache-home"):
            (work / sub).mkdir()
        (work / "run").chmod(0o700)
        run_exe = prepare_portable(binary, args.fixture, work)

        xvfb_log = work / "xvfb.log"
        with Xvfb(sysroot=sysroot, work=work, log_path=xvfb_log, width=args.width, height=args.height) as server:
            env = server.child_env(os.environ)
            if sysroot:
                font_dir = Path(sysroot) / "usr/share/fonts"
                fc_cache = work / "font-cache"
                fc_cache.mkdir()
                dirs = [d for d in (font_dir, Path("/usr/share/fonts")) if d.is_dir()]
                fonts_conf = work / "fonts.conf"
                fonts_conf.write_text(
                    '<?xml version="1.0"?><fontconfig>'
                    + "".join(f"<dir>{d}</dir>" for d in dirs)
                    + f"<cachedir>{fc_cache}</cachedir></fontconfig>\n",
                    encoding="utf-8",
                )
                env["FONTCONFIG_FILE"] = str(fonts_conf)
            env.update(
                {
                    "DISPLAY": server.display_name,
                    "HOME": str(work / "home"),
                    "XDG_CONFIG_HOME": str(work / "config"),
                    "XDG_CACHE_HOME": str(work / "cache-home"),
                    "XDG_RUNTIME_DIR": str(work / "run"),
                    "SLINT_DEBUG_PERFORMANCE": "refresh_lazy,console",
                    "LC_ALL": "C",
                }
            )
            env.pop("WAYLAND_DISPLAY", None)

            cmd = [str(run_exe), "--renderer", args.renderer, "--theme", args.theme, *args.app_arg]
            proc = subprocess.Popen(
                cmd, cwd=str(work / "portable"), env=env, stdout=subprocess.PIPE, stderr=subprocess.PIPE
            )
            stdout_drain = threading.Thread(target=lambda: proc.stdout.read(), daemon=True)
            stdout_drain.start()
            slog = StderrLog(proc.stderr, work / "app-stderr.log")
            xt = XTest(server.lib_dir, server.display_name)
            ticks_per_s = os.sysconf("SC_CLK_TCK")
            steps = {}

            def measure(name, action):
                if proc.poll() is not None:
                    raise RuntimeError(f"{label} exited with {proc.returncode} before step {name}")
                t0 = time.monotonic()
                cpu0, mem0 = read_proc(proc.pid)
                action()
                t1 = time.monotonic()
                cpu1, mem1 = read_proc(proc.pid)
                elapsed = t1 - t0
                data = parse_metrics(slog.between(t0, t1))
                data.update(
                    {
                        "seconds": round(elapsed, 3),
                        "cpu_ms": round((cpu1 - cpu0) * 1000.0 / ticks_per_s, 1),
                        "vmrss_kb": mem1.get("VmRSS", 0),
                        "rssanon_kb": mem1.get("RssAnon", 0),
                        "vmhwm_kb": mem1.get("VmHWM", 0),
                        "vmrss_start_kb": mem0.get("VmRSS", 0),
                        "rssanon_start_kb": mem0.get("RssAnon", 0),
                    }
                )
                steps[name] = data

            def startup():
                time.sleep(args.startup)
                xt.move(args.width // 2, args.height // 2)
                xt.focus_window_under_pointer()

            def pane():
                for _ in range(args.pane_toggles):
                    xt.click(args.pane_x, args.pane_y)
                    time.sleep(args.pane_interval_ms / 1000.0)

            def scroll():
                xt.move(args.width // 2, args.height // 2 + 60)
                for _ in range(args.wheel_events):
                    xt.wheel(1)
                    time.sleep(args.wheel_interval_ms / 1000.0)
                for _ in range(args.wheel_events):
                    xt.wheel(-1)
                    time.sleep(args.wheel_interval_ms / 1000.0)

            try:
                measure("startup", startup)
                measure("pane", pane)
                measure("scroll", scroll)
                measure("idle", lambda: time.sleep(args.idle))
            finally:
                if proc.poll() is None:
                    proc.terminate()
                    try:
                        proc.wait(timeout=5)
                    except subprocess.TimeoutExpired:
                        proc.kill()
                        proc.wait(timeout=5)
                xt.close()
                slog.close()
                proc.stdout.close()

            stderr_tail = slog.path.read_text(encoding="utf-8", errors="replace").splitlines()[-30:]
            retained = steps["idle"]["vmrss_kb"] - steps["scroll"]["vmrss_kb"]
            result = {
                "label": label,
                "binary": str(binary),
                "renderer": args.renderer,
                "theme": args.theme,
                "steps": steps,
                "idle_retained_vmrss_kb": retained,
                "stderr_tail": stderr_tail,
            }
            if args.out:
                out = Path(args.out).resolve()
                out.mkdir(parents=True, exist_ok=True)
                shutil.copy2(slog.path, out / f"{label}-stderr.log")
            return result


def fmt_mb(kb):
    return f"{kb / 1024.0:.1f}"


def print_run(run):
    print(f"\n== {run['label']} ({Path(run['binary']).name}, renderer={run['renderer']}) ==")
    print(
        "step       dur(s)   frames  avg_fps  layers_avg  layers_max   cpu(ms)   VmRSS(MB)  RssAnon(MB)"
    )
    for name, s in run["steps"].items():
        print(
            f"{name:<9} {s['seconds']:>7.2f} {s['frames']:>8} {s['avg_fps']:>8.2f} "
            f"{s['layers_created']:>11.2f} {s['layers_max']:>10} {s['cpu_ms']:>10.0f} "
            f"{fmt_mb(s['vmrss_kb']):>11} {fmt_mb(s['rssanon_kb']):>12}"
        )
    print(
        f"VmRSS change from after-scroll to after-idle: "
        f"{run['idle_retained_vmrss_kb'] / 1024.0:+.2f} MB"
    )


def print_comparison(before, after):
    print(f"\n== Difference ({after['label']} - {before['label']}) ==")
    print("step       avg_fps Δ    frames Δ   layers_avg Δ   cpu(ms) Δ   VmRSS Δ(MB)  RssAnon Δ(MB)")
    for name in before["steps"]:
        a, b = before["steps"][name], after["steps"][name]
        print(
            f"{name:<9} {b['avg_fps'] - a['avg_fps']:>11.2f} "
            f"{b['frames'] - a['frames']:>10} {b['layers_created'] - a['layers_created']:>14.2f} "
            f"{b['cpu_ms'] - a['cpu_ms']:>12.0f} {(b['vmrss_kb'] - a['vmrss_kb']) / 1024.0:>14.2f} "
            f"{(b['rssanon_kb'] - a['rssanon_kb']) / 1024.0:>15.2f}"
        )


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("binaries", nargs="+", metavar="BINARY", help="one binary, or BEFORE AFTER to compare")
    parser.add_argument("--renderer", default="software", choices=("software", "femtovg"))
    parser.add_argument("--theme", default="light", choices=("light", "dark", "high-contrast"))
    parser.add_argument("--fixture", type=Path, help="existing portable fixture containing data/ and lib/")
    parser.add_argument("--sysroot", type=Path, help="project sysroot (auto-detected from .toolchain)")
    parser.add_argument("--out", type=Path, help="directory to keep per-run stderr logs in")
    parser.add_argument("--app-arg", action="append", default=[], help="extra argument passed to albumen (repeatable)")
    parser.add_argument("--json", type=Path, help="also write the full results as JSON here")
    parser.add_argument("--startup", type=float, default=5.0, help="startup phase seconds")
    parser.add_argument("--pane-toggles", type=int, default=12, help="number of sidebar clicks")
    parser.add_argument("--pane-interval-ms", type=int, default=450)
    parser.add_argument("--pane-x", type=int, default=24)
    parser.add_argument("--pane-y", type=int, default=24)
    parser.add_argument("--wheel-events", type=int, default=60, help="wheel events each way")
    parser.add_argument("--wheel-interval-ms", type=int, default=30)
    parser.add_argument("--idle", type=float, default=5.0, help="idle phase seconds")
    parser.add_argument("--width", type=int, default=1400)
    parser.add_argument("--height", type=int, default=900)
    args = parser.parse_args()

    if len(args.binaries) > 2:
        parser.error("pass one binary or exactly two (BEFORE AFTER)")
    if sys.platform != "linux":
        parser.error("bench_ui.py only runs on Linux with Xvfb")

    repo = Path(__file__).resolve().parent.parent
    if args.fixture is not None and not args.fixture.is_dir():
        parser.error(f"--fixture directory does not exist: {args.fixture}")

    sysroot = args.sysroot
    if sysroot is None:
        for candidate in (repo / ".toolchain" / "sysroot", repo.parent / ".toolchain" / "sysroot"):
            if (candidate / "usr/bin/Xvfb").is_file():
                sysroot = candidate
                break

    runs = []
    for index, name in enumerate(args.binaries):
        binary = Path(name).resolve()
        if not binary.is_file():
            parser.error(f"binary does not exist: {binary}")
        label = "before" if len(args.binaries) == 2 and index == 0 else ("after" if len(args.binaries) == 2 else "run")
        runs.append(run_one(binary, label, args, repo, sysroot))
        print_run(runs[-1])

    comparison = None
    if len(runs) == 2:
        print_comparison(runs[0], runs[1])
        comparison = {
            name: {
                key: runs[1]["steps"][name][key] - runs[0]["steps"][name][key]
                for key in ("frames", "avg_fps", "layers_created", "layers_max", "cpu_ms", "vmrss_kb", "rssanon_kb")
            }
            for name in runs[0]["steps"]
        }

    if args.json:
        args.json.parent.mkdir(parents=True, exist_ok=True)
        args.json.write_text(
            json.dumps({"runs": runs, "comparison": comparison}, indent=2, ensure_ascii=False) + "\n",
            encoding="utf-8",
        )


if __name__ == "__main__":
    main()
