#!/usr/bin/env python3
"""Fetches the standalone yt-dlp binaries Sonora bundles.

Downloads the official PyInstaller builds from the latest stable yt-dlp release into
`assets/yt-dlp/<rust-triple>/yt-dlp[.exe]`, one folder per platform Sonora builds for.
The builds carry their own interpreter, so a listener needs no Python installed.

Run from the repository root:

    python3 scripts/fetch-ytdlp.py
"""

import hashlib
import shutil
import sys
import urllib.error
import urllib.request
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
DEST = ROOT / "assets" / "yt-dlp"

# The Rust target triple Sonora builds for and the yt-dlp release asset that carries its
# build. A target without an official build keeps `None` and Sonora asks the `PATH` for
# yt-dlp there. Folders are named after the asset, so the platforms an asset serves share
# one folder: `yt-dlp_macos` runs on both Mac architectures.
TARGETS = {
    "x86_64-unknown-linux-gnu": "yt-dlp_linux",
    "aarch64-unknown-linux-gnu": "yt-dlp_linux_aarch64",
    "x86_64-pc-windows-msvc": "yt-dlp.exe",
    "aarch64-pc-windows-msvc": "yt-dlp_arm64.exe",
    "x86_64-apple-darwin": "yt-dlp_macos",
    "aarch64-apple-darwin": "yt-dlp_macos",
}

RELEASE = "https://github.com/yt-dlp/yt-dlp/releases/latest/download/"


def fetch(name: str) -> bool:
    """Downloads release asset `name` into the folder of the same name. Answers whether it
    exists."""
    url = RELEASE + name
    folder = DEST / name
    folder.mkdir(parents=True, exist_ok=True)
    binary = folder / ("yt-dlp.exe" if name.endswith(".exe") else "yt-dlp")
    try:
        print(f"fetching {name}")
        with urllib.request.urlopen(url, timeout=600) as response, binary.open("wb") as file:
            shutil.copyfileobj(response, file)
    except urllib.error.HTTPError as error:
        binary.unlink(missing_ok=True)
        print(f"  no release asset {name}: {error}", file=sys.stderr)
        return False
    digest = hashlib.sha256(binary.read_bytes()).hexdigest()
    (folder / "SHA256").write_text(f"{digest}  {binary.name}\n")
    print(f"  {binary.stat().st_size / (1 << 20):.1f} MiB  sha256 {digest[:16]}…")
    return True


def main() -> int:
    served = sorted({asset for asset in TARGETS.values()})
    bundled = [asset for asset in served if fetch(asset)]
    print(f"bundled binaries for {len(bundled)} of {len(served)} assets")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
