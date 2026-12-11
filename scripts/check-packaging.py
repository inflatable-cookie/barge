#!/usr/bin/env python3
"""Check packaged service definitions without installing them."""

from pathlib import Path
import platform
import shutil
import subprocess
import tempfile


ROOT = Path(__file__).resolve().parent.parent / "packaging" / "barged"


def main():
    if platform.system() == "Darwin" and shutil.which("plutil"):
        subprocess.run(["plutil", "-lint", *sorted(map(str, ROOT.glob("*.plist")))], check=True)
    else:
        print("Skipping plist lint (macOS plutil unavailable)", flush=True)

    if platform.system() == "Linux" and shutil.which("systemd-analyze"):
        # The packaged commands point into an operator's home. Verify the unit
        # directives without requiring Barge to be installed on the checking host.
        with tempfile.TemporaryDirectory(prefix="barge-units-") as directory:
            units = []
            for source in sorted(ROOT.glob("*.service")):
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


if __name__ == "__main__":
    main()
