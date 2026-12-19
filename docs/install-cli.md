# Update the Barge CLI on macOS

Build from the checkout at the commit you want to install. `BARGE_BUILD_COMMIT`
keeps `barge --version` tied to that source revision; the dirty suffix makes a
tracked local change visible.

```sh
set -e
commit=$(git rev-parse --short=12 HEAD)
if test -n "$(git status --porcelain --untracked-files=no)"; then commit="$commit-dirty"; fi
set -o pipefail
binary=$(BARGE_BUILD_COMMIT="$commit" oxide build --release --locked -p barge-cli --message-format=json |
  python3 -c 'import json, sys
for line in sys.stdin:
    message = json.loads(line)
    target = message.get("target", {})
    if message.get("reason") == "compiler-artifact" and target.get("name") == "barge" and "bin" in target.get("kind", []):
        print(message["executable"])
        break')
```

Sign the staged executable with the same local code-signing identity each time
and the identifier `dev.barge.cli`. macOS associates removable-volume access
with the executable's signature; an ad-hoc signature changes on each build and
can lose that access. `security find-identity -v -p codesigning` lists the
identities in the local keychain. Replace the placeholder below with the
certificate name from that list.

```sh
set -e
mkdir -p "$HOME/.local/bin"
staged=$(mktemp "$HOME/.local/bin/.barge.XXXXXX")
trap 'rm -f "$staged"' EXIT
install -m 0755 "$binary" "$staged"
codesign --force --sign "<certificate name>" --identifier dev.barge.cli "$staged"
mv -f "$staged" "$HOME/.local/bin/barge"
trap - EXIT
"$HOME/.local/bin/barge" --version
```

The staged file is beside the installed binary, so the final rename is atomic.
Restart the installed gateway only when its code changed; a CLI-only update
does not need a gateway restart. If launchd refuses the first gateway start
after a swap, retry `barge gateway install` once; the second start works.
