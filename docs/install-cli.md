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
does not need a gateway restart. Run `barge gateway install` to restart it:
replacing the CLI binary changes its cdhash, and launchd can refuse the
cached launch constraint with `OS_REASON_CODESIGNING` until the job is
reloaded. A bare `launchctl kickstart -k` leaves that cached constraint in
place and is not a supported way to pick up a new binary. `barge gateway
install` unloads the LaunchAgent, bootstraps it from the plist again and
kickstarts it, which also clears any throttle from earlier failures. If launchd
refuses the first gateway start after a swap, rerun `barge gateway install`
once; the second start works.

If the hourly `dev.barge.maintain` housekeeping job is installed on this Mac
(see [Schedule storage housekeeping](install-maintain.md)), start it once after
the swap too:

```sh
launchctl kickstart "gui/$(id -u)/dev.barge.maintain"
launchctl print "gui/$(id -u)/dev.barge.maintain"
```

This starts a normal housekeeping run. The job runs the same `barge` binary, so
its first scheduled start after a swap can be refused with
`OS_REASON_CODESIGNING` and that hour's run is lost. Check with
`launchctl print` that the job is running or finished cleanly; if launchd
refused it, run the kickstart once more. On 2026-12-19 a plain kickstart after
a refused start worked, with no reload.
