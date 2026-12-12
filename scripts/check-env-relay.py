#!/usr/bin/env python3
"""Rebuild, normalize, and verify the committed Linux environment relays."""

from __future__ import annotations

import argparse
import hashlib
import shutil
import struct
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
ELF64_SECTION = struct.Struct("<IIQQQQIIQQ")
ELF64_PROGRAM = struct.Struct("<IIQQQQQQ")


def sha256(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def _overlaps(start: int, size: int, other_start: int, other_size: int) -> bool:
    return (
        size > 0
        and other_size > 0
        and start < other_start + other_size
        and other_start < start + size
    )


def _shift_offset(value: int, start: int, end: int, removed: int) -> int:
    if value >= end:
        return value - removed
    if value > start:
        raise ValueError("an ELF file offset points into the .comment payload")
    return value


def remove_comment_payload(data: bytes) -> bytes:
    """Drop host-specific, non-loaded .comment bytes and repair ELF offsets."""
    if len(data) < 64 or data[:4] != b"\x7fELF" or data[4:6] != b"\x02\x01":
        raise ValueError("expected a 64-bit little-endian ELF")

    phoff = struct.unpack_from("<Q", data, 32)[0]
    shoff = struct.unpack_from("<Q", data, 40)[0]
    phentsize, phnum = struct.unpack_from("<HH", data, 54)
    shentsize, shnum, shstrndx = struct.unpack_from("<HHH", data, 58)
    if shentsize != ELF64_SECTION.size or shnum == 0 or shstrndx >= shnum:
        raise ValueError("unsupported ELF section table")
    if shoff + shentsize * shnum > len(data):
        raise ValueError("ELF section table extends past end of file")
    if phnum and phentsize != ELF64_PROGRAM.size:
        raise ValueError("unsupported ELF program table")
    if phnum and phoff + phentsize * phnum > len(data):
        raise ValueError("ELF program table extends past end of file")

    sections = [
        list(ELF64_SECTION.unpack_from(data, shoff + index * shentsize))
        for index in range(shnum)
    ]
    names_header = sections[shstrndx]
    if names_header[1] != 3:
        raise ValueError("ELF section names are not in a string table")
    names_start, names_size = names_header[4], names_header[5]
    if names_start + names_size > len(data):
        raise ValueError("ELF section name table extends past end of file")

    comment_index = None
    for index, section in enumerate(sections):
        name_offset = section[0]
        if name_offset >= names_size:
            raise ValueError("ELF section name points outside its string table")
        name_start = names_start + name_offset
        name_end = data.find(b"\0", name_start, names_start + names_size)
        if name_end < 0:
            raise ValueError("ELF section name is not terminated")
        if data[name_start:name_end] == b".comment":
            if comment_index is not None:
                raise ValueError("ELF has more than one .comment section")
            comment_index = index

    if comment_index is None:
        return data

    comment = sections[comment_index]
    comment_offset, comment_size = comment[4], comment[5]
    if comment_size == 0:
        return data
    if comment[1] != 1:
        raise ValueError("ELF .comment is not a PROGBITS section")
    comment_end = comment_offset + comment_size
    if comment_offset < 64 or comment_end > len(data):
        raise ValueError("ELF .comment payload extends outside the file")
    if shoff < comment_end:
        raise ValueError("ELF section table precedes the .comment payload")
    if comment[2] & 0x2:
        raise ValueError("ELF .comment section is loadable")
    if _overlaps(comment_offset, comment_size, phoff, phentsize * phnum):
        raise ValueError("ELF .comment payload overlaps the program table")
    if phnum and phoff + phentsize * phnum > comment_offset:
        raise ValueError("ELF program table follows the .comment payload")
    if _overlaps(comment_offset, comment_size, shoff, shentsize * shnum):
        raise ValueError("ELF .comment payload overlaps the section table")

    for index, section in enumerate(sections):
        if index == comment_index:
            continue
        if section[1] != 8 and _overlaps(
            comment_offset, comment_size, section[4], section[5]
        ):
            raise ValueError("ELF .comment payload overlaps another section")

    program_headers = [
        list(ELF64_PROGRAM.unpack_from(data, phoff + index * phentsize))
        for index in range(phnum)
    ]
    for program in program_headers:
        if _overlaps(comment_offset, comment_size, program[2], program[5]):
            raise ValueError("ELF .comment payload overlaps a program segment")
        if program[5] and program[2] + program[5] > comment_offset:
            raise ValueError("ELF program segment follows the .comment payload")

    normalized = bytearray(data[:comment_offset] + data[comment_end:])
    new_phoff = _shift_offset(phoff, comment_offset, comment_end, comment_size)
    new_shoff = _shift_offset(shoff, comment_offset, comment_end, comment_size)

    data_end = 0
    for index, section in enumerate(sections):
        if index == comment_index or section[1] == 8 or section[5] == 0:
            continue
        offset = _shift_offset(section[4], comment_offset, comment_end, comment_size)
        data_end = max(data_end, offset + section[5])
    if data_end > new_shoff:
        raise ValueError("ELF section data overlaps the section table")
    if any(normalized[data_end:new_shoff]):
        raise ValueError("ELF has non-padding data before the section table")
    padding = (-data_end) % 8
    normalized = bytearray(
        normalized[:data_end]
        + bytes(padding)
        + normalized[new_shoff:]
    )
    new_shoff = data_end + padding

    struct.pack_into("<Q", normalized, 32, new_phoff)
    struct.pack_into("<Q", normalized, 40, new_shoff)

    for index, program in enumerate(program_headers):
        entry_offset = new_phoff + index * phentsize
        new_offset = _shift_offset(program[2], comment_offset, comment_end, comment_size)
        struct.pack_into("<Q", normalized, entry_offset + 8, new_offset)

    for index, section in enumerate(sections):
        entry_offset = new_shoff + index * shentsize
        if index == comment_index:
            struct.pack_into("<QQ", normalized, entry_offset + 24, 0, 0)
        else:
            new_offset = _shift_offset(
                section[4], comment_offset, comment_end, comment_size
            )
            struct.pack_into("<Q", normalized, entry_offset + 24, new_offset)

    return bytes(normalized)


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--require-zig",
        action="store_true",
        help="fail if Zig is missing instead of skipping the check",
    )
    parser.add_argument(
        "--update",
        action="store_true",
        help="replace the committed ELFs with the normalized rebuilds",
    )
    args = parser.parse_args()

    zig = shutil.which("zig")
    if zig is None:
        if args.require_zig or args.update:
            print(
                f"env relay check: Zig {ZIG_VERSION} is required but not installed",
                file=sys.stderr,
            )
            return 1
        print(f"env relay check: skipped (Zig {ZIG_VERSION} is not installed)")
        return 0

    try:
        version = subprocess.run(
            [zig, "version"], capture_output=True, check=False, text=True
        )
    except OSError as error:
        print(f"env relay check: failed to run Zig: {error}", file=sys.stderr)
        return 1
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

    rebuilds: dict[str, bytes] = {}
    with tempfile.TemporaryDirectory(prefix="barge-env-relay-") as temporary:
        output_dir = Path(temporary)
        for architecture in ARCHITECTURES:
            name = f"env_relay-{architecture}.elf"
            rebuilt = output_dir / name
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
            try:
                rebuilds[name] = remove_comment_payload(rebuilt.read_bytes())
            except (OSError, ValueError) as error:
                print(
                    f"env relay check: could not normalize {name}: {error}",
                    file=sys.stderr,
                )
                return 1

    if args.update:
        for name, rebuilt in rebuilds.items():
            (SOURCE_DIR / name).write_bytes(rebuilt)
            print(f"env relay check: updated {name} ({sha256(rebuilt)})")
        return 0

    for name, rebuilt in rebuilds.items():
        committed_path = SOURCE_DIR / name
        try:
            committed = committed_path.read_bytes()
        except OSError as error:
            print(f"env relay check: could not read {name}: {error}", file=sys.stderr)
            return 1
        if rebuilt != committed:
            print(f"env relay check: {name} differs from the normalized rebuild")
            print(f"  rebuilt:   {sha256(rebuilt)}")
            print(f"  committed: {sha256(committed)}")
            return 1
        print(f"env relay check: {name} matches")

    return 0


if __name__ == "__main__":
    raise SystemExit(main())
