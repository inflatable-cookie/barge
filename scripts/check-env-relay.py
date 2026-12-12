#!/usr/bin/env python3
"""Rebuild the committed Linux environment relays and compare their bytes."""

from __future__ import annotations

import hashlib
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path


ROOT = Path(__file__).resolve().parent.parent
SOURCE_DIR = ROOT / "crates/barge-containers/src/transport"
ZIG_VERSION = "0.17.1"
ARCHITECTURES = ("x86_64", "aarch64")
FLAGS = (
    "-std=c11",
    "-Oz",
    "-static",
    "-s",
    "-ffunction-sections",
    "-fdata-sections",
    "-Wl,--gc-sections",
)


def sha256(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as artifact:
        for chunk in iter(lambda: artifact.read(65536), b""):
            digest.update(chunk)
    return digest.hexdigest()


def main() -> int:
    zig = shutil.which("zig")
    if zig is None:
        print(f"env relay check: skipped (Zig {ZIG_VERSION} is not installed)")
        return 0

    version = subprocess.run(
        [zig, "version"], capture_output=True, check=False, text=True
    )
    if version.returncode != 0:
        print("env relay check: failed to read Zig version", file=sys.stderr)
        if version.stderr:
            print(version.stderr.rstrip(), file=sys.stderr)
        return 1
    actual_version = version.stdout.strip()
    if actual_version != ZIG_VERSION:
        print(
            f"env relay check: Zig {ZIG_VERSION} is required, found {actual_version!r}",
            file=sys.stderr,
        )
        return 1

    with tempfile.TemporaryDirectory(prefix="barge-env-relay-") as temporary:
        output_dir = Path(temporary)
        for architecture in ARCHITECTURES:
            name = f"env_relay-{architecture}.elf"
            rebuilt = output_dir / name
            committed = SOURCE_DIR / name
            command = [
                zig,
                "cc",
                "-target",
                f"{architecture}-linux-musl",
                *FLAGS,
                "-o",
                str(rebuilt),
                "env_relay.c",
            ]
            result = subprocess.run(
                command,
                check=False,
                cwd=SOURCE_DIR,
                text=True,
                capture_output=True,
            )
            if result.returncode != 0:
                print(
                    f"env relay check: Zig failed to build {name}", file=sys.stderr
                )
                if result.stderr:
                    print(result.stderr.rstrip(), file=sys.stderr)
                return 1

            if rebuilt.read_bytes() != committed.read_bytes():
                print(f"env relay check: {name} differs from the committed artifact")
                print(f"  rebuilt:   {sha256(rebuilt)}")
                print(f"  committed: {sha256(committed)}")
                return 1
            print(f"env relay check: {name} matches")

    return 0


if __name__ == "__main__":
    raise SystemExit(main())
