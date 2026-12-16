# /// script
# requires-python = ">=3.12"
# dependencies = [
#   "meson==1.12.1", "ninja==1.13.2", "libclang==18.1.1",
#   "pkgconf==3.0.7.post0; sys_platform == 'win32'",
# ]
# ///
"""Build the pinned native AVIF SDK, then run Cargo with the SDK in scope.

Run from the workspace with uv run scripts/avif.py test -p nsh-core --features avif
or just invoke the script to prepare the SDK. No Cargo build script downloads it.
"""
import hashlib
import os
import platform
import shutil
import subprocess
import sys
import tarfile
import tempfile
import urllib.request
import zipfile
from pathlib import Path

import clang

DAV1D = "b546257f770768b2c88258c533da38b91a06f737"  # 1.5.3
DAV1D_SHA = "c5b7428c3f5b28db0aee0c62f6ffb2b42f4b08e7be5ce49d7ad046aaf0dc151d"
NASM = "2.16.03"
NASM_SHA = "3ee4782247bcb874378d02f7eab4e294a84d3d15f3f6ee2de2f47a46aa7226e6"
ROOT = Path(__file__).resolve().parents[1]
CACHE = ROOT / ".nsh" / "avif"
WINDOWS = sys.platform == "win32"


def archive(url, digest, offline):
    path = CACHE / digest
    if not path.exists():
        if offline:
            raise SystemExit(f"Missing offline archive for {url}")
        with tempfile.TemporaryDirectory(dir=CACHE) as workspace:
            temp = Path(workspace) / digest
            with urllib.request.urlopen(url, timeout=90) as response, temp.open("wb") as file:
                shutil.copyfileobj(response, file)
            with temp.open("rb") as file:
                if hashlib.file_digest(file, "sha256").hexdigest() != digest:
                    raise SystemExit(f"Unexpected SHA-256 for {url}")
            temp.replace(path)
    with path.open("rb") as file:
        if hashlib.file_digest(file, "sha256").hexdigest() != digest:
            raise SystemExit(f"Bad cached archive {path}")
    return path


def prepare(triple, offline):
    sdk = CACHE / triple / DAV1D
    pc = sdk / "lib/pkgconfig/dav1d.pc"
    lib = sdk / "lib" / ("dav1d.lib" if WINDOWS else "libdav1d.a")
    if pc.exists() and lib.exists() and (sdk / "COPYING").exists() and (sdk / "include/dav1d/version.h").exists():
        return sdk
    CACHE.mkdir(parents=True, exist_ok=True)
    source = archive(f"https://codeload.github.com/videolan/dav1d/tar.gz/{DAV1D}",
                     DAV1D_SHA, offline)
    with tempfile.TemporaryDirectory(dir=CACHE) as work:
        work = Path(work)
        with tarfile.open(source, "r:gz") as tar:
            tar.extractall(work, filter="data")
        src = work / f"dav1d-{DAV1D}"
        env = os.environ.copy()
        options = []
        if WINDOWS:
            options += ["--vsenv", "-Db_vscrt=md"]
            if triple.startswith("x86_64"):
                url = f"https://www.nasm.us/pub/nasm/releasebuilds/{NASM}/win64/nasm-{NASM}-win64.zip"
                with zipfile.ZipFile(archive(url, NASM_SHA, offline)) as z:
                    z.extract(f"nasm-{NASM}/nasm.exe", work)
                env["PATH"] = str(work / f"nasm-{NASM}") + os.pathsep + env["PATH"]
            else:
                # clang-cl accepts the upstream ARM assembly directly.
                env["CC"] = "clang-cl"
        elif triple.startswith("x86_64") and not shutil.which("nasm"):
            raise SystemExit("Install nasm to build dav1d for Linux x86_64")
        build = work / "build"
        subprocess.run(["meson", "setup", build, src, "--buildtype=release",
                        "--default-library=static", "--prefix", sdk, "--libdir=lib",
                        "-Denable_tools=false", "-Denable_tests=false", *options],
                       env=env, check=True)
        subprocess.run(["meson", "install", "-C", build], env=env, check=True)
        if WINDOWS:
            shutil.copyfile(sdk / "lib/libdav1d.a", lib)
        shutil.copyfile(src / "COPYING", sdk / "COPYING")
    return sdk


def main(args):
    rust = subprocess.check_output(["rustc", "-vV"], text=True)
    host = next(line[6:] for line in rust.splitlines() if line.startswith("host: "))
    arch = {"amd64": "x86_64", "arm64": "aarch64"}.get(
        platform.machine().lower(), platform.machine().lower())
    targets = [arg.split("=", 1)[1] for arg in args if arg.startswith("--target=")]
    targets += [args[i+1] for i, arg in enumerate(args[:-1]) if arg == "--target"]
    targets = targets or [os.getenv("CARGO_BUILD_TARGET", host)]
    if (arch not in ("x86_64", "aarch64") or sys.platform not in ("win32", "linux")
            or host != arch + ("-pc-windows-msvc" if WINDOWS else "-unknown-linux-gnu")
            or any(target != host for target in targets)):
        raise SystemExit("Use a native x64 or ARM64 Windows MSVC or Linux GNU host and target")
    sdk = prepare(host, "--offline" in args or "--frozen" in args)
    env = os.environ.copy()
    env["LIBCLANG_PATH"] = str(Path(clang.__file__).parent / "native")
    key = "PKG_CONFIG_PATH"
    env[key] = str(sdk / "lib/pkgconfig") + (os.pathsep + env[key] if env.get(key) else "")
    print(f"Using dav1d SDK {sdk}", flush=True)
    if args:
        return subprocess.call(["cargo", *args], env=env)


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
