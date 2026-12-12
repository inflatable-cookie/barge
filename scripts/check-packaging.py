#!/usr/bin/env python3
"""Check packaged service definitions without installing them."""

from pathlib import Path
import platform
import shutil
import subprocess
import tempfile


ROOT = Path(__file__).resolve().parent.parent / "packaging" / "barged"


def main():
    plists = sorted(ROOT.glob("*.plist"))
    services = sorted(ROOT.glob("*.service"))
    if not plists:
        print("Skipping plist lint (no packaged plists)", flush=True)
    elif platform.system() == "Darwin" and shutil.which("plutil"):
        subprocess.run(["plutil", "-lint", *map(str, plists)], check=True)
    else:
        print("Skipping plist lint (macOS plutil unavailable)", flush=True)

    if not services:
        print("Skipping systemd unit verification (no packaged units)", flush=True)
    elif platform.system() == "Linux" and shutil.which("systemd-analyze"):
        # The packaged commands point into an operator's home. Verify the unit
        # directives without requiring Barge to be installed on the checking host.
        with tempfile.TemporaryDirectory(prefix="barge-units-") as directory:
            units = []
            for source in services:
                target = Path(directory) / source.name
                lines = source.read_text().splitlines(keepends=True)
                target.write_text("".join(
                    "ExecStart=/bin/true\n" if line.startswith("ExecStart=") else line
                    for line in lines
                ))
                units.append(str(target))
            subprocess.run(["systemd-analyze", "--user", "verify", "--man=no", *units], check=True)
    else:
        print("Skipping systemd unit verification (Linux systemd-analyze unavailable)", flush=True)

    rules = sorted(ROOT.glob("*.rules"))
    if not rules:
        print("Skipping polkit rule syntax check (no packaged rules)", flush=True)
    elif shutil.which("node"):
        # Polkit rules are JavaScript; `node --check` parses without running
        # them. Node refuses the `.rules` extension, so check a `.js` copy.
        with tempfile.TemporaryDirectory(prefix="barge-rules-") as directory:
            for source in rules:
                target = Path(directory) / (source.stem + ".js")
                target.write_text(source.read_text())
                subprocess.run(["node", "--check", str(target)], check=True)
    else:
        print("Skipping polkit rule syntax check (node unavailable)", flush=True)


if __name__ == "__main__":
    main()
