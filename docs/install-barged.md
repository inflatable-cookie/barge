# Install `barged`

`barged` is the small daemon that lets the Mac's `barge` CLI see a machine's
state and run work there. On Linux it also puts the machine to sleep, restarts
it or shuts it down. Steps 1 to 6 set it up on a Linux PC and pair it with the
Mac. To enable runs, choose a [run mode](#run-modes) before installing the
service. For a macOS workstation or VM, see [macOS guest](#macos-guest).

On an rpm-ostree image, do not layer a package for this: a user-installed
binary plus user unit files is enough and survives image updates.

## 1. Choose a connection

LAN mode works without Tailscale. Its trust model is the LAN half of
[machines](knowledge/machines.md#protocol-and-trust): requests authenticate but
traffic is not hidden, and both clocks must agree. Tailscale encrypts traffic and is
recommended across networks.

The recommended setup is both: the LAN address for the house, and the tailnet
for everywhere else. The combined config in step 3 does both at once, so the
Deck stays on the LAN and the Mac reaches the PC from anywhere. For the tailnet,
sign both machines into the same tailnet. Find the PC's tailnet address with
`tailscale ip -4`, and the Mac's stable node ID or MagicDNS name with
`tailscale status --json` if you want it in `allowed_nodes`. A paired client
needs no allowlist entry.

## 2. Build and install the binary

On the PC, build in a disposable container from the checkout. Podman and a
network connection are needed; no Rust toolchain is installed on the host.

```sh
mkdir -p ~/.local/bin
commit=$(git rev-parse --short=12 HEAD)
test -z "$(git status --porcelain --untracked-files=no)" || commit="$commit-dirty"
podman run --rm -e BARGE_BUILD_COMMIT="$commit" -v "$PWD:/src:ro,z" -v "$HOME/.local/bin:/out:Z" \
  docker.io/library/rust:1.100.0 sh -c \
  'cp -a /src /tmp/barge && cd /tmp/barge && CARGO_TARGET_DIR=/tmp/build cargo build --release --locked -p barged -p barge-cli && install -m 0755 /tmp/build/release/barged /tmp/build/release/barge /out/'
```

The host passes its commit as `BARGE_BUILD_COMMIT`, which the build stamps
into both binaries so `barge --version` and `barged --version` name the commit
they were built from (with `-dirty` for tracked changes). Without it, a build
from a checkout reads git itself; a source tree with no git history reports
`unknown`.

The explicit container build uses `/tmp/build/release/barged` inside the
container. An `oxide build --release` on the host uses Oxide-managed build
storage, so do not assume a `target/release/barged` path for that build.

The daemon uses logind over D-Bus on Linux. Its macOS build reports state and
runs work, but has no power backend; see the [macOS guest](#macos-guest).

### Update a Linux installation

Run the build and file replacement as the account that owns the installed
`~/.local/bin/barged` (the `barge` account for a managed install). Build into a
staging directory, keep the current binary as `.previous`, and rename the new
file from the same directory so the service never sees a partial executable:

```sh
set -e
stage=$(mktemp -d)
trap 'rm -rf -- "$stage"' EXIT
commit=$(git rev-parse --short=12 HEAD)
if test -n "$(git status --porcelain --untracked-files=no)"; then commit="$commit-dirty"; fi
podman run --rm -e BARGE_BUILD_COMMIT="$commit" -v "$PWD:/src:ro,z" -v "$stage:/out:Z" \
  docker.io/library/rust:1.100.0 sh -c \
  'cp -a /src /tmp/barge && cd /tmp/barge && CARGO_TARGET_DIR=/tmp/build cargo build --release --locked -p barged -p barge-cli && install -m 0755 /tmp/build/release/barged /tmp/build/release/barge /out/'
for name in barged barge; do
  cp -p "$HOME/.local/bin/$name" "$HOME/.local/bin/$name.previous"
  install -m 0755 "$stage/$name" "$HOME/.local/bin/.$name.new"
  mv -f "$HOME/.local/bin/.$name.new" "$HOME/.local/bin/$name"
done
```

Restart the service and verify both installed builds:

```sh
set -e
# Workstation install: run in the workstation account
systemctl --user restart barged
"$HOME/.local/bin/barged" --version
"$HOME/.local/bin/barge" --version
```

For a managed install, an administrator restarts the service, then checks the
binaries in the daemon account's home:

```sh
set -e
sudo systemctl --user --machine=barge@.host restart barged
service_home=$(getent passwd barge | cut -d: -f6)
test -n "$service_home"
sudo -u barge "$service_home/.local/bin/barged" --version
sudo -u barge "$service_home/.local/bin/barge" --version
```

The desktop presence helper is a separate process. Restart it only when the
presence code changed, from the desktop user's Linux session:

```sh
systemctl --user restart barged-presence
```

### Update a macOS installation

On a macOS workstation agent or guest, run this from a checkout in the owner's
account. It builds `barged`, stages it, keeps the current binary as
`.previous`, and renames the new file into place from the same directory. It
then reloads the LaunchAgent, so launchd does not keep a cached constraint for
the old executable. Update the `barge` CLI separately with
[the macOS CLI update](install-cli.md), which preserves its signing identity:

```sh
set -e
stage=$(mktemp -d)
trap 'rm -rf -- "$stage"' EXIT
cargo build --release --locked -p barged
install -m 0755 target/release/barged "$stage/"
cp -p "$HOME/.local/bin/barged" "$HOME/.local/bin/barged.previous"
install -m 0755 "$stage/barged" "$HOME/.local/bin/.barged.new"
mv -f "$HOME/.local/bin/.barged.new" "$HOME/.local/bin/barged"
launchctl bootout "gui/$(id -u)/com.barge.barged"
launchctl bootstrap "gui/$(id -u)" "$HOME/Library/LaunchAgents/com.barge.barged.plist"
"$HOME/.local/bin/barged" --version
```

For the managed macOS LaunchDaemon, run this as an administrator from the
checkout. It replaces `barged` under `/usr/local/bin` with the same staging,
backup and rename, then reloads the LaunchDaemon:

```sh
set -e
stage=$(mktemp -d)
trap 'rm -rf -- "$stage"' EXIT
cargo build --release --locked -p barged
install -m 0755 target/release/barged "$stage/"
sudo cp -p "/usr/local/bin/barged" "/usr/local/bin/barged.previous"
sudo install -m 0755 "$stage/barged" "/usr/local/bin/.barged.new"
sudo mv -f "/usr/local/bin/.barged.new" "/usr/local/bin/barged"
sudo launchctl bootout system/com.barge.barged.managed
sudo launchctl bootstrap system /Library/LaunchDaemons/com.barge.barged.managed.plist
sudo /usr/local/bin/barged --version
```

If the managed desktop presence LaunchAgent is installed, reload it after the
managed binary is replaced. It runs `/usr/local/bin/barged presence` in the
desktop user's GUI session:

```sh
launchctl bootout "gui/$(id -u)/com.barge.barged-presence"
launchctl bootstrap "gui/$(id -u)" "$HOME/Library/LaunchAgents/com.barge.barged-presence.plist"
```

## 3. Configure authentication

Create `~/.config/barged/config.json`. For LAN mode use the PC's LAN address:

```json
{
  "listen": "192.0.2.20:9777",
  "mode": "lan",
  "name": "Linux PC"
}
```

`barged` binds this address (plus loopback `127.0.0.1:9777` for local approval
UIs) and advertises `_barged._tcp` over mDNS through Avahi, so clients find it
automatically on the LAN. `name` is optional and defaults to the host name.
Give the PC a DHCP reservation on the router, or let discovery update a
registered machine's address by its stable machine ID. On Fedora-based
desktops the default firewall zone (FedoraWorkstation) already allows high
ports such as 9777; on other distributions, open the port, for example with
`sudo firewall-cmd --add-port=9777/tcp --permanent && sudo firewall-cmd --reload`.

`barged` generates its machine ID and `clients.json` under
`~/.local/state/barged` (or `state_dir` if set). If an existing config sets
`"key_file"`, `barged` migrates that shared key into `clients.json` as the
`"legacy"` client on first start so previously paired clients keep working.

New clients pair one at a time without printing a key on the server: start
pairing on the client (for example `barge machine pair pc`, or Add in the Mac
app), check that the six-digit code matches, and approve it within ten minutes
from the desktop notification on the PC, the Decky plugin on the PC, another
already-paired client, or in a terminal on the PC with:

```sh
~/.local/bin/barged pair
```

It asks about the waiting request, or waits for one, so you can run it before
or after starting on the client. Answer `y` only when both codes match, `n` to
deny, or press Enter to decide later. It reads `~/.config/barged/config.json`,
then `/etc/barged/config.json`; `--config` chooses another, and `--socket PATH`
names the control socket directly. On a managed Linux host, if no config is
found, `barged pair` also tries the documented managed control socket
`/run/barge-control/control.sock` when it exists, so the desktop owner can run
plain `barged pair` without the service account's config.
[Approval details](knowledge/machines.md#pairing) cover several requests and
the scripted flags.

Approving on the PC goes through the
[control socket](knowledge/machines.md#control-socket), which only the daemon's
account (and, on a managed host, the configured owner) can use. `barged` also
refuses a request whose `Host` is not one of the PC's names or addresses; if a
client dials another name, such as a router DNS entry on a different suffix,
add `"hosts": ["pc.example.internal"]` to the config.

Two optional booleans close the older-client paths once every client has
paired again with v2 and signs request bodies:

- `refuse_legacy_pairing: true` refuses new v1 pairing requests
  (`barge.pair-request/1`). Existing paired clients continue to work.
- `refuse_unsigned_bodies: true` refuses a LAN request body that must
  authenticate unless its signed digest (`x-barge-upload-sha256`) is verified
  before the body is read. An older client that signs the body without sending
  the digest header is turned away. Tailnet callers identified through
  Tailscale `whois` are still accepted, and unauthenticated pairing start and
  reveal remain open.

To inspect or revoke paired clients locally on the PC:

```sh
~/.local/bin/barged clients list
~/.local/bin/barged clients remove <client-id>
```

Both find the per-user config first, as `barged pair` does; add `--config`
to choose explicitly.

For both networks, add a `tailscale` block to the LAN config. This is the
recommended shape:

```json
{
  "listen": "192.0.2.20:9777",
  "mode": "lan",
  "name": "Linux PC",
  "tailscale": {
    "listen": "auto"
  }
}
```

`"auto"` asks tailscaled for this node's tailnet IPv4 address and listens on
the LAN port beside the LAN address. Paired clients reach the PC on either
network with the same credentials, and need no entry in the allowlist. Add
`"allowed_nodes": ["laptop.example.ts.net"]` inside the `tailscale` block for
tailnet nodes that may call without pairing; the list may be left out. Pairing
stays a LAN act, so the tailnet listener refuses it. `"listen"` may also be a
fixed tailnet address, such as `"100.101.102.103:9777"`, on the same port as
`listen`: a paired client dials one port on both networks.

For the tailnet only, use this config instead (omitting `mode` also works):

```json
{
  "listen": "100.101.102.103:9777",
  "mode": "tailscale",
  "allowed_nodes": ["laptop.example.ts.net"],
  "tailscale_socket": "/var/run/tailscale/tailscaled.sock"
}
```

The allowlist matches stable node ID or MagicDNS name, case-insensitively.
The socket field is optional; inside a `tailscale` block, `"socket"` plays the
same part. A system tailscaled socket is root-only; grant this account access
with `sudo tailscale set --operator="$USER"`. A user-run socket can be
configured instead. Wildcard addresses are refused unless
`"allow_wildcard": true` is set; doing so logs a warning. If an existing config
enables runs, add `runs.mode` before restarting with the new binary.

## 4. Install the systemd user unit

```sh
mkdir -p ~/.config/systemd/user ~/.local/share/applications
cp packaging/barged/barged.service ~/.config/systemd/user/
cp packaging/barged/barged.desktop ~/.local/share/applications/
systemctl --user daemon-reload
systemctl --user enable --now barged
```

The desktop entry exists only so the desktop names `barged`'s pairing
notifications after `barged` (some notification histories otherwise show a
blank sender name); it launches nothing.

The unit keeps the home folder read-only except `~/.config/barged`, where
`barged` keeps its paired clients and machine ID. After upgrading from a
version without that line, copy the unit again and run
`systemctl --user daemon-reload` before restarting.

The PC should be controllable whether or not someone is logged in at the
desktop, so let the user's services run without a session:

```sh
sudo loginctl enable-linger "$USER"
```

The user unit cannot order itself after the system `tailscaled.service`. In
the combined shape that does not matter: the LAN side starts whether or not
Tailscale is up, and the tailnet side waits for tailscaled, retrying with a
backoff, and binds once it has an address. The log says once when the tailnet
side comes up. Logs: `journalctl --user -u barged -f`.

## 5. Grant exactly the three power actions

logind asks polkit before it sleeps, restarts or powers off. The daemon calls
those three methods with `interactive=false`, so it needs a rule that answers
without a prompt:

```sh
sudo install -m 0644 packaging/barged/50-barged-power.rules \
  /etc/polkit-1/rules.d/50-barged-power.rules
sudo sed -i "s/USER/$USER/" /etc/polkit-1/rules.d/50-barged-power.rules
```

The rule grants `org.freedesktop.login1.suspend`, `…reboot` and `…power-off`,
plus `…inhibit-block-sleep` and `…inhibit-block-idle` for the run sleep lock
(`sleep:idle`, block), to every process running as that account, not just
`barged`, and leaves every other action alone. The desktop owner's own unit gets
the lock without a rule (systemd 262, 2026-11-28), but a managed service account
is refused it, and `barged` logs `continues without a sleep lock` for each run.
Without the lock, the desktop's idle suspend can interrupt a run. Opt-in
remote runs ([machines](knowledge/machines.md#remote-runs)) execute explicit argv
as that unprivileged user inside Barge areas on a registered volume. For
version 1 Rust requests, install user `rustup` in `~/.cargo/bin` so
`rust-toolchain.toml` is honoured automatically. See the
[run settings](knowledge/machines.md#remote-runs) for the volume, seed pack
cap and Git URL rewrites.

### Run modes

Add `"runs": {"enabled": true, "mode": "managed", "volume": "Builds"}` to
the daemon config for a dedicated service account. Use `"mode": "workstation"`
inside `runs` for the owner's account. The top-level `mode` controls network
authentication. Set top-level `labels` to the strings callers can require,
for example `"labels": ["xcode", "fast"]`.

Set `runs.max_services` to the concurrent service capacity (default 2,
0 disables services). Set `runs.max_service_ttl_s` to the maximum lease in
seconds (default 86400). The ordinary lease is one hour or the configured
maximum, whichever is shorter. Set `runs.max_service_tunnels` for the
concurrent TCP connections per service (default 64, 0 disables tunnelling).
See [service runs](knowledge/runs.md#service-runs)
for the CLI, port binding and lease lifecycle.

#### Managed Linux

Use a dedicated volume mount and a fresh Barge root. On Bazzite use
`/var/home/barge` for the service home. On Fedora, `useradd -F` allocates
subordinate IDs for rootless Podman. Check both files before starting Podman.

```sh
service_home=/var/home/barge
mount=/mnt/barge-runs
sudo useradd --system --user-group --create-home --home-dir "$service_home" \
  --shell /usr/sbin/nologin -F barge
sudo chmod 0700 "$service_home"
sudo loginctl enable-linger barge
grep '^barge:' /etc/subuid /etc/subgid
sudo install -d -m 0700 -o barge -g barge \
  "$service_home/.local/bin" "$service_home/.config/barged" \
  "$service_home/.config/systemd/user/barged.service.d"
mountpoint -q "$mount" &&
  sudo install -d -m 0700 -o barge -g barge "$mount/.barge" "$mount/managed-runs"
sudo install -m 0755 ~/.local/bin/barged ~/.local/bin/barge "$service_home/.local/bin/"
sudo install -m 0644 packaging/barged/barged.service "$service_home/.config/systemd/user/"
sudo -Hu barge "$service_home/.local/bin/barge" volume add \
  --name Builds --mount "$mount" --root-dir managed-runs
```

Save `.config/barged/config.json` in the service home with mode `0600` and
owner `barge`. Install the [run-path drop-in](#customizing-the-run-image)
under that account, with the dedicated mount substituted. Install rustup in
the service home for Rust runs.

```sh
curl -fsSL https://sh.rustup.rs | sudo -Hu barge /bin/sh -s -- -y --no-modify-path
```

For version 2 native Rust runs, include the service account's `.cargo/bin` in
[`runs.env.PATH`](#run-environment-runsenv). For Bazzite's Podman runs, build the
base and any customized image as `barge`: rootless Podman stores images per
account, and `barged` can only use images in its own store. Add the SDKs your
workloads need as described in [Customizing the run image](#customizing-the-run-image),
and give `barge` read access to each image build context.

```sh
sudo -Hu barge env XDG_RUNTIME_DIR="/run/user/$(id -u barge)" \
  podman build -t localhost/barge-run:base packaging/barged/run-image
sudo systemctl --user --machine=barge@.host daemon-reload
sudo systemctl --user --machine=barge@.host enable --now barged
sudo journalctl _UID="$(id -u barge)" _SYSTEMD_USER_UNIT=barged.service
```

If replacing a workstation install, stop the old unit before starting the
managed one on the same address. Pair again and approve with
`sudo -Hu barge "$service_home/.local/bin/barged" pair --config "$service_home/.config/barged/config.json"`.
Install the [polkit rule](#5-grant-exactly-the-three-power-actions) with
`USER` set to `barge` so managed runs can take the sleep lock. When the owner
is logged in at the desktop, logind treats the service account as a second user
and checks the `-multiple-sessions` variants
(`org.freedesktop.login1.suspend-multiple-sessions` and the same for reboot and
power-off), so add those three ids too if granting the power actions.

To deploy and operate the service account without a password each time, let
the desktop owner act as `barge` (and only as `barge`, never root). Validate
the file before installing it:

```sh
printf '%s ALL=(barge) NOPASSWD: ALL\n' "$USER" > /tmp/50-barge-deploy
sudo visudo -cf /tmp/50-barge-deploy &&
  sudo install -m 0440 -o root -g root /tmp/50-barge-deploy /etc/sudoers.d/50-barge-deploy
```

Routine work then runs as `barge` without a prompt, for example
`sudo -u barge env XDG_RUNTIME_DIR="/run/user/$(id -u barge)" systemctl --user restart barged`,
or `sudo -u barge … podman build …`. Changes to root-owned files (polkit,
tmpfiles, sudoers) still need the owner's password.

##### Keeping toolchains and paths right

- **Toolchains.** Container runs on this setup mount the service account's rustup read-only,
  so a run whose `rust-toolchain.toml` names a toolchain that isn't installed
  falls back to the Mac at Preparing. Keep every pinned toolchain installed
  with a daily user timer under `barge` that runs `rustup update stable` and
  `rustup toolchain install <each pin> --profile minimal --component clippy,rustfmt`.
  Add a toolchain there when a repository bumps its pin.
- **One spelling of home.** Version 1 mounts the Cargo home at `$HOME/.cargo`,
  and `runs.env` applies to version 1 too. Write `runs.mounts` and `runs.env`
  paths with the same prefix as the account's `$HOME`. On Bazzite, the
  `barge` account's home is `/var/home/barge`; the desktop user's is `/home/<user>`.
  A mismatched prefix breaks every version 1 Rust run.
- **Canaries after any config change.** Run one version 1 and one version 2
  request (the installed Oxide may still send version 1), and check that
  clients pinned to older Barge commits still read the machine
  (`barge machine status`).
- **Desktop idle suspend.** GNOME suspends the PC after its own idle delay
  (15 minutes by default on Bazzite). `barged` blocks that only while a run
  holds its sleep lock, so check the polkit rule above if the PC sleeps during
  runs. When the last keep-awake lock drops, `barged` hands idle suspend back
  to the desktop: it suspends the machine itself once the desk has been idle
  for the desktop's own idle timeout (the presence helper publishes it from
  GNOME's AC setting), or 900 seconds when that is unknown. Set
  `power.idle_suspend_after_s` to override it, or to 0 to leave suspend to the
  desktop. See
  [keeping awake](knowledge/machines.md#remote-runs) for the conditions.

##### Pairing approval for the desktop owner

`sudo -Hu barge … barged pair` works as installed. For the desktop
account to approve without `sudo` (the Decky plugin does), give it the control
socket. `barged` admits it by uid, which it can only read outside a user
namespace, so the drop-in turns off the unit's filesystem sandbox. The unit
keeps its system-call, namespace and privilege limits, and `barge` still has
only its own file permissions. With the socket at the documented
`/run/barge-control/control.sock`, the desktop owner's plain `barged pair` uses
it when no per-user config exists; `--socket` names any other path.

Add the owner to group `barge` (log out and back in), make the directory, and
add the drop-in. Its name sorts after `runs.conf`, so it also clears the paths
listed there:

```sh
sudo usermod -aG barge "$USER"
echo 'd /run/barge-control 0750 barge barge -' |
  sudo tee /etc/tmpfiles.d/barge-control.conf >/dev/null
sudo systemd-tmpfiles --create /etc/tmpfiles.d/barge-control.conf
printf '%s\n' '[Service]' PrivateTmp=no ProtectSystem=no ProtectHome=no \
  ProtectKernelTunables=no ProtectKernelModules=no ProtectControlGroups=no \
  ReadWritePaths= |
  sudo -u barge tee "$service_home/.config/systemd/user/barged.service.d/zz-control.conf" >/dev/null
```

Add this to `barged`'s config, with the desktop account's name, then reload and
restart the unit:

```json
"control": {"socket": "/run/barge-control/control.sock", "owner": "alice"}
```

If `barged` still reports a user namespace when it starts, another setting in the
unit is creating one.

##### Desktop presence on managed Linux

Because `barged` runs as `barge` and cannot read the desktop user's session bus,
run `barged presence` in the desktop user's session so it publishes presence
facts (`active`, `idle` or `locked`) to a shared directory readable by `barge`.

1. Create `/run/barge-presence` via `systemd-tmpfiles` and add the desktop user
   to group `barge` (log out and back in for the group membership to apply):

   ```sh
   printf 'd /run/barge-presence 1770 root barge -\n' |
     sudo tee /etc/tmpfiles.d/barge-presence.conf >/dev/null
   sudo systemd-tmpfiles --create /etc/tmpfiles.d/barge-presence.conf
   sudo usermod -aG barge "$USER"
   ```

2. Install and enable the presence user unit as the desktop user:

   ```sh
   mkdir -p ~/.config/systemd/user
   cp packaging/barged/barged-presence.service ~/.config/systemd/user/
   systemctl --user daemon-reload
   systemctl --user enable --now barged-presence
   ```

   GNOME and KDE import the display environment into the systemd user manager.
   For wlroots compositors that leave this to their startup config, add this
   line before starting the helper:

   ```sh
   dbus-update-activation-environment --systemd WAYLAND_DISPLAY XDG_CURRENT_DESKTOP
   ```

   If the compositor or desktop (such as Sway or Xfce) does not start
   `graphical-session.target`, chain the environment import and service start
   in one command so `barged-presence` does not race ahead of the import (for
   example in Sway: `exec sh -c 'dbus-update-activation-environment --systemd WAYLAND_DISPLAY XDG_CURRENT_DESKTOP XDG_SESSION_ID && systemctl --user start barged-presence'`).
   On wlroots compositors whose locker (such as `swaylock`) does not update
   logind's `LockedHint`, wrap the locker in `swayidle` so `loginctl lock-session`
   reports `locked` to `barged presence`:

   ```sh
   exec swayidle -w lock 'sh -c "busctl call org.freedesktop.login1 /org/freedesktop/login1/session/auto org.freedesktop.login1.Session SetLockedHint b true; swaylock; busctl call org.freedesktop.login1 /org/freedesktop/login1/session/auto org.freedesktop.login1.Session SetLockedHint b false"'
   ```

   On a custom X11 session or Xfce, import `DISPLAY` and, if set,
   `XAUTHORITY` into the user manager before starting the helper. Because
   `xfce4-screensaver` does not set logind's `LockedHint` (and its D-Bus
   `GetActive` reports screensaver activation rather than authentication lock),
   use a locker that updates `LockedHint`, such as `xss-lock` with a small
   wrapper script:

   ```sh
   xss-lock -- sh -c 'busctl call org.freedesktop.login1 /org/freedesktop/login1/session/auto org.freedesktop.login1.Session SetLockedHint b true; i3lock -n; busctl call org.freedesktop.login1 /org/freedesktop/login1/session/auto org.freedesktop.login1.Session SetLockedHint b false'
   ```

   When launching a compositor from a TTY login, also import `XDG_SESSION_ID`
   so the helper can track that login's seat.

3. Point `barged`'s config at the shared directory:

   ```json
   "presence": {"dir": "/run/barge-presence", "max_age_s": 600}
   ```

#### Managed macOS

Install Xcode command-line tools with `xcode-select --install`. Build the
two binaries as in the [macOS workstation instructions](#1-build-and-install-the-binaries).
Choose an unused local UID below 500 for the dedicated standard account.
This example uses 499.

```sh
dscl . -list /Users UniqueID | sort -nk2
barge_uid=499
sudo dscl . -create /Users/barge
sudo dscl . -create /Users/barge UniqueID "$barge_uid"
sudo dscl . -create /Users/barge PrimaryGroupID 20
sudo dscl . -create /Users/barge NFSHomeDirectory /var/lib/barge
sudo dscl . -create /Users/barge UserShell /usr/bin/false
sudo dscl . -create /Users/barge Password '*'
sudo dscl . -create /Users/barge IsHidden 1
sudo install -d -m 0700 -o barge -g staff /var/lib/barge /var/lib/barge/.config/barged
sudo install -d -m 0755 /usr/local/bin
sudo install -o root -g wheel -m 0755 ~/.local/bin/barged ~/.local/bin/barge /usr/local/bin/
```

Use a dedicated APFS volume mounted at boot. Set `mount` to its actual mount
point, enable ownership, and register it under the service account.

```sh
mount=/Volumes/BargeRuns
sudo diskutil enableOwnership "$mount" &&
  sudo install -d -m 0700 -o barge -g staff "$mount/.barge" "$mount/managed-runs"
sudo -Hu barge /usr/local/bin/barge volume add \
  --name Builds --mount "$mount" --root-dir managed-runs
curl -fsSL https://sh.rustup.rs | sudo -Hu barge /bin/sh -s -- -y --no-modify-path
```

Save the daemon config at `/var/lib/barge/.config/barged/config.json` with mode
`0600` and owner `barge`. For version 2 Rust runs, include
`/var/lib/barge/.cargo/bin` in `runs.env.PATH`. Leave `runs.image` unset.
Install the LaunchDaemon in the system domain so it serves before login and
while the console is locked.

```sh
plist=/Library/LaunchDaemons/com.barge.barged.managed.plist
sudo install -o root -g wheel -m 0644 packaging/barged/com.barge.barged.managed.plist "$plist"
plutil -lint "$plist"
sudo launchctl bootstrap system "$plist"
sudo launchctl print system/com.barge.barged.managed
sudo tail /var/lib/barge/barged.log
```

Pair by address and approve on the target with
`sudo -Hu barge /usr/local/bin/barged pair --config /var/lib/barge/.config/barged/config.json`.

For the desktop account to approve without `sudo`, create the shared `barge`
group ([presence](#desktop-presence-on-managed-macos), step 1), make the socket
directory, add the `control` block to the config and restart the daemon:

```sh
sudo install -d -m 0750 -o barge -g barge "/Library/Application Support/barge/control"
```

```json
"control": {"socket": "/Library/Application Support/barge/control/control.sock", "owner": "alice"}
```
Use the [operator's wake setup](knowledge/machines.md#wake-commands).
macOS reports `power_supported: false` in opt-in state.

##### Desktop presence on managed macOS

Create the shared `barge` group and directory so the `barge` account can read
`<user>.json` files written by the desktop user's `barged presence` LaunchAgent
(note `/var/run` is cleared on reboot, so `/Library/Application Support/barge/presence`
persists without an extra boot job):

1. Create the group, add both `barge` and the desktop user, and create the
   shared directory:

   ```sh
   sudo dseditgroup -o create barge
   sudo dseditgroup -o edit -a barge -t user barge
   sudo dseditgroup -o edit -a "$USER" -t user barge
   sudo install -d -m 1770 -o root -g barge "/Library/Application Support/barge/presence"
   ```

2. Install and start the presence LaunchAgent in the desktop user's GUI session:

   ```sh
   mkdir -p ~/Library/LaunchAgents ~/Library/Logs
   sed -e "s|__HOME__|$HOME|g" -e "s|__USER__|$USER|g" \
     packaging/barged/com.barge.barged-presence.plist \
     > ~/Library/LaunchAgents/com.barge.barged-presence.plist
   plutil -lint ~/Library/LaunchAgents/com.barge.barged-presence.plist
   launchctl bootstrap "gui/$(id -u)" ~/Library/LaunchAgents/com.barge.barged-presence.plist
   launchctl kickstart -k "gui/$(id -u)/com.barge.barged-presence"
   ```

   Running `kickstart` starts the agent immediately in the current GUI session
   when macOS would otherwise defer a speculative nondemand spawn until next
   login.

3. Add `"presence": {"dir": "/Library/Application Support/barge/presence", "max_age_s": 600}`
   to `/var/lib/barge/.config/barged/config.json` and restart the managed
   LaunchDaemon (`sudo launchctl kickstart -k system/com.barge.barged.managed`).

No Input Monitoring permission is required. Lock, console-switch, and
sleep/wake transitions are event-driven; as an explicit macOS exception (see
[desktop presence](knowledge/machines.md#desktop-presence-files)), HID idle and
display-assertion checks use an adaptive deadline while active and at most a
15-second re-check while idle or inhibited (worst-case latency of one interval
when returning from idle or when a display assertion drops), still writing only
on state changes and 5-minute heartbeats.

#### Workstation

Install the daemon as the owner using the Linux user unit or the macOS
LaunchAgent below. The owner sets up tools and credentials. Linux native runs
default to unit isolation, which hides Barge's pairing state and control
socket. macOS remains unsandboxed; Linux can opt out with
`runs.isolation: "none"`. The macOS default and Linux opt-out give native
runs the daemon account's full authority, including pairing and approving
clients ([trust boundary](knowledge/machines.md#remote-runs)). Export tool
paths in the shell's non-interactive login startup files.

In `workstation` mode, `runs.git_https_rewrite` defaults to `false`, so SSH Git
URLs and the owner's `~/.ssh` config and keys are used directly instead of being
rewritten to anonymous HTTPS (set `runs.git_https_rewrite: true` or
`runs.git_https_rewrite_hosts` to opt back in; enabling `git_relay` in
`run-targets.json` while leaving `runs.git_https_rewrite` unset still rewrites
relay-enabled hosts during relay phases). For private SSH dependencies:

- Keep the owner's SSH keys and `known_hosts` in `~/.ssh` (`ProtectHome=false`
  in `runs.conf` below keeps `~/.ssh` readable).
- When using a session SSH agent, start `barged` with `SSH_AUTH_SOCK` in its
  environment (or export it in the shell's non-interactive login startup files),
  and restart `barged` after updating the service manager's environment
  (`PrivateTmp=false` in `runs.conf` keeps `/tmp` agent sockets reachable).
- Ensure Cargo uses the `git` CLI so fetches honour `~/.ssh` and `SSH_AUTH_SOCK`:
  `barged` sets `CARGO_NET_GIT_FETCH_WITH_CLI=true` automatically for version 1
  runs; for version 2 runs, set `CARGO_NET_GIT_FETCH_WITH_CLI=true` in the run
  request, `runs.env`, or `[net] git-fetch-with-cli = true` in `~/.cargo/config.toml`.

On Linux, use this workstation drop-in in
`~/.config/systemd/user/barged.service.d/runs.conf` for the owner's writable
home, session and tool access.

```ini
[Service]
ProtectSystem=false
ProtectHome=false
PrivateTmp=false
NoNewPrivileges=no
RestrictNamespaces=no
MemoryDenyWriteExecute=no
SystemCallFilter=
RestrictAddressFamilies=
ProtectKernelTunables=no
ProtectKernelModules=no
ProtectControlGroups=no
LockPersonality=no
ReadWritePaths=
```

Reload the user units and restart `barged`.

The last five lines matter for native runs only when `runs.isolation` is
explicitly set to `"none"`. Under the Linux default, `"unit"`, native commands
run in their own transient units and do not inherit `barged`'s mount namespace
or seccomp filters. With the opt-out, native commands are children of
`barged`, so they inherit those restrictions and a child cannot drop them. Any
of `ProtectKernelTunables`, `ProtectKernelModules`, `ProtectControlGroups`,
`LockPersonality` or a non-empty `ReadWritePaths` left in force puts `barged`
in a private mount namespace (with seccomp filters), where rootless Podman
cannot create its pause user namespace because `newuidmap` cannot write
`uid_map`. Podman started inside a non-isolated native run then fails while
`barged`'s own container runs still work, because those start in transient
units outside the sandbox. Reset all five, as above, or accept that rootless
containers cannot start from a native run with isolation disabled.

### Run environment (`runs.env`)

Set fixed variables for both request versions in the `runs.env` object, for
example `"env": {"PATH": "/opt/run-tools/bin:/usr/bin:/bin", "LANG": "C"}`.
Values are strings and override caller values. `PATH` selects tools for
the run phases. Podman adds its standard binary directories to the path.

Startup refuses `HOME`, `USER`, `TMPDIR`, `TMP`, `TEMP`, `CARGO_TARGET_DIR`
and the four [Barge place variables](knowledge/runs.md#version-2-places-and-phases)
in `runs.env`. Callers can set `CARGO_TARGET_DIR` on v2 requests.

### Customizing the run image

The reference `barge-run:base` is a tool-agnostic Ubuntu 24.04 image pinned by
digest. It contains only the runtime and sync tools needed by `barged`: Git,
CA certificates, curl, archive utilities, process tools and Perl. Build it
from the repository with Podman:

```sh
podman build -t localhost/barge-run:base packaging/barged/run-image
```

Use the base directly when its tools are enough. To add SDKs, create an
operator-owned `Containerfile.runs` and layer it on the base:

```dockerfile
FROM localhost/barge-run:base

# Add only the toolchains and libraries required by these workloads.
```

For Rust projects that compile native code, add C/C++ tools and common native
dependencies:

```dockerfile
RUN apt-get update \
 && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends \
      build-essential clang cmake pkg-config libssl-dev protobuf-compiler libprotobuf-dev \
 && rm -rf /var/lib/apt/lists/*
```

For Node.js 22 and Bun, pin each release and provide its official SHA-256 for
the selected architecture. These snippets follow the checksum pattern used by
the former bundled image. Use `arm64` for `NODE_ARCH` and `aarch64` for
`BUN_ARCH` on ARM64. Keep the architecture and checksum build arguments from
the initial build and pass the same values on every rebuild. The examples below
use the pinned x64 release checksums; use the matching ARM64 checksums when
building for that architecture.

```dockerfile
ARG NODE_VERSION=22.23.5
ARG NODE_ARCH=x64
ARG NODE_SHA256
RUN set -eu; \
    archive="node-v${NODE_VERSION}-linux-${NODE_ARCH}.tar.xz"; \
    curl -fsSL "https://nodejs.org/dist/v${NODE_VERSION}/${archive}" -o "/tmp/${archive}"; \
    printf '%s  %s\n' "$NODE_SHA256" "/tmp/${archive}" | sha256sum -c -; \
    prefix="node-v${NODE_VERSION}-linux-${NODE_ARCH}"; \
    tar -xJf "/tmp/${archive}" -C /usr/local --strip-components=1 --no-same-owner \
      "${prefix}/bin" "${prefix}/include" "${prefix}/lib" "${prefix}/share"; \
    corepack enable; \
    rm "/tmp/${archive}"

ARG BUN_VERSION=1.4.5
ARG BUN_ARCH=x64
ARG BUN_SHA256
RUN set -eu; \
    archive="bun-linux-${BUN_ARCH}.zip"; \
    curl -fsSL "https://github.com/oven-sh/bun/releases/download/bun-v${BUN_VERSION}/${archive}" \
      -o "/tmp/${archive}"; \
    printf '%s  %s\n' "$BUN_SHA256" "/tmp/${archive}" | sha256sum -c -; \
    unzip -q "/tmp/${archive}" "bun-linux-${BUN_ARCH}/bun" -d /tmp; \
    install -m 0755 "/tmp/bun-linux-${BUN_ARCH}/bun" /usr/local/bin/bun; \
    ln -s bun /usr/local/bin/bunx; \
    rm -rf "/tmp/${archive}" /tmp/bun-linux-${BUN_ARCH}
```

For Linux desktop or Tauri builds, add GTK/WebKit and related development
libraries only when needed:

```dockerfile
RUN apt-get update \
 && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends \
      libgtk-3-dev libwebkit2gtk-4.1-dev libjavascriptcoregtk-4.1-dev \
      libsoup-3.0-dev libglib2.0-dev libasound2-dev libudev-dev libdbus-1-dev dbus \
      libwayland-dev libx11-dev libxkbcommon-dev libayatana-appindicator3-dev librsvg2-dev \
 && rm -rf /var/lib/apt/lists/*
```

Build the operator image from a directory readable by the account running
`barged`. On a workstation installation, run this as that account:

```sh
podman build \
  --build-arg NODE_ARCH=x64 \
  --build-arg NODE_SHA256=cdeb8670a0c81f51b4dc4ac61919f9b1ad917b304bf8221eb939570663d240f8 \
  --build-arg BUN_ARCH=x64 \
  --build-arg BUN_SHA256=94559b3b528995a49452f9f2404cec74f2efd7d06e0a000a8cd214b02c3666eb \
  -t localhost/barge-run:custom -f Containerfile.runs .
```

On a managed Bazzite installation, build it as the `barge` service account so
the image lands in the same rootless Podman store as the base image:

```sh
sudo -Hu barge env XDG_RUNTIME_DIR="/run/user/$(id -u barge)" \
  podman build \
    --build-arg NODE_ARCH=x64 \
    --build-arg NODE_SHA256=cdeb8670a0c81f51b4dc4ac61919f9b1ad917b304bf8221eb939570663d240f8 \
    --build-arg BUN_ARCH=x64 \
    --build-arg BUN_SHA256=94559b3b528995a49452f9f2404cec74f2efd7d06e0a000a8cd214b02c3666eb \
    -t localhost/barge-run:custom -f Containerfile.runs .
```

If a tool layer is omitted, remove its architecture and checksum arguments. For
ARM64, use `NODE_ARCH=arm64` and `BUN_ARCH=aarch64` with the official SHA-256
values for those archives.

```json
"image": "localhost/barge-run:custom"
```

The base image leaves Rust installation to the operator. The
[v1 mount contract](knowledge/machines.md#remote-runs) provides read-only host
toolchains and Cargo configuration, plus writable Cargo caches. For v2, the
daemon mounts the [generic places](knowledge/runs.md#version-2-places-and-phases) and the operator's
`runs.mounts` at their host paths. Mount frequently updated host tools read-only
so you can update them on the host without rebuilding the image. For example,
with the Bazzite `barge` account:

```json
"mounts": [
  {"path": "/var/home/barge/.rustup", "writable": false},
  {"path": "/var/home/barge/.cargo/bin", "writable": false}
],
"env": {
  "PATH": "/var/home/barge/.cargo/bin:/usr/local/bin:/usr/bin:/bin",
  "RUSTUP_HOME": "/var/home/barge/.rustup"
}
```

Put these fields inside `runs` and use the account's actual absolute paths.
Mounts must exist and cannot overlap the daemon's config or state, the run
volume's Barge base (its mount joined with `root_dir`), or `/`. The base itself,
paths inside it, and its ancestors are refused; sibling paths under the same
volume mount are allowed. Mounts default to read-only and apply to every v2
container phase; host runs ignore them. A missing path fails the run. Preinstall
pinned toolchains for read-only mounts. Mount only paths whose contents may be
exposed to run commands.

`barged` passes `--security-opt=label=disable` so enforcing SELinux hosts such
as Bazzite can access these bind mounts without relabeling host files, and
embeds a static, zero-libc helper (`/.barge-exec`) that blocks `SIGTERM`/`SIGINT`
across startup and forwards them to the command's process group so runs work in
any Linux image (even shell-less or `FROM scratch` images). Set `runs.image` in
`~/.config/barged/config.json` to `localhost/barge-run:custom` when using your
layered image, or `localhost/barge-run:base` when the base alone is sufficient.
Validate an image with a canary run when upgrading from an older tag. At startup
`barged` checks
`podman image exists` and exits with the build command if the image is missing.

`barged` does not run podman inside its own sandbox. Each podman call starts as
a transient user unit (`systemd-run --user`), which rootless Podman needs in
order to map user IDs, so the packaged unit keeps every sandbox setting
(`NoNewPrivileges`, `RestrictNamespaces`, `MemoryDenyWriteExecute`,
`SystemCallFilter`) and needs no Podman-specific override. The unit passes
`XDG_RUNTIME_DIR` and `DBUS_SESSION_BUS_ADDRESS` from the user manager's
environment so `systemd-run` can reach it. If remote runs cannot start, check
that `systemctl --user show-environment` lists `XDG_RUNTIME_DIR`.

Grant the daemon write access to the run volume and Barge's state. The daemon
also writes to `~/.cargo` to set up shared caches and locks for v1 containers.
When enabling `runs.enabled`, add a user drop-in for the paths your runs need.
A leading `-` skips a path that does not exist on the machine.

```sh
mkdir -p ~/.config/systemd/user/barged.service.d
cat > ~/.config/systemd/user/barged.service.d/runs.conf <<'EOF'
[Service]
# A leading "-" skips a path that does not exist on this machine.
# ~/.local/state/barge is the Barge state directory when barge_state_dir is unset.
ReadWritePaths=-%h/.cargo -%h/.local/state/barge -/path/to/barge-volume
EOF
systemctl --user daemon-reload
systemctl --user restart barged
```

Replace `/path/to/barge-volume` with the mount point of the volume named in
`runs.volume`. Native runs that install Rust toolchains also need write access
to the relevant Rustup directory. To update a base-only image, rebuild the
base. For a customized image, rebuild the base first and then rebuild the
custom layer so its `FROM` uses the new base. On managed Linux, run both builds
as `barge` and restart the service through that account:

```sh
sudo -Hu barge env XDG_RUNTIME_DIR="/run/user/$(id -u barge)" \
  podman build --pull=newer --no-cache -t localhost/barge-run:base packaging/barged/run-image
# For custom installations only; skip when runs.image points directly to :base.
sudo -Hu barge env XDG_RUNTIME_DIR="/run/user/$(id -u barge)" \
  podman build --no-cache \
    --build-arg NODE_ARCH=x64 \
    --build-arg NODE_SHA256=cdeb8670a0c81f51b4dc4ac61919f9b1ad917b304bf8221eb939570663d240f8 \
    --build-arg BUN_ARCH=x64 \
    --build-arg BUN_SHA256=94559b3b528995a49452f9f2404cec74f2efd7d06e0a000a8cd214b02c3666eb \
    -t localhost/barge-run:custom -f Containerfile.runs .
sudo systemctl --user --machine=barge@.host restart barged
```

For workstation installs, run the same build sequence as the `barged` account
and restart with `systemctl --user restart barged`. After restart,
`/v1/state` reports the new image ID.

### Named image profiles (`runs.images`)

On a managed Linux host, add an `images` map inside `runs` for workloads
that need different tools. Build or load each image into the daemon account's
local Podman storage before restarting `barged`.

```json
{
  "image": "localhost/barge-run:base",
  "images": {
    "playwright": "localhost/barge-run:playwright",
    "cuda": "localhost/barge-run:cuda"
  }
}
```

`barged` checks every configured reference at startup and runs with
`--pull=never`. Callers select an allowlisted name with
`--platform=any+image=playwright` or the [typed request](knowledge/runs.md#named-run-images).
`runs.image` is the optional default for jobs without a profile.

### Private Git dependencies and run secrets

`barged` requires no stored Git token. On `managed` machines, version 2 runs use
the [on-demand Git credential relay](knowledge/runs.md#secrets-and-git-credential-relay)
during the `prepare` phase by default, resolving credentials from the
initiating machine's own `git credential fill` and sealing them to `barged`'s
static X25519 key. On `workstation` machines, the relay is off by default and
`runs.git_https_rewrite` defaults to `false`, so runs use the owner's own SSH
keys and `SSH_AUTH_SOCK` directly. Non-Git secrets are configured on the
initiator in `secrets.json`.

**Migration from `runs.git_credentials`:** the former `runs.git_credentials`
config block and token file on `barged` have been removed. Delete
`"git_credentials"` from `config.json` (and its token file) and use version 2
runs with the on-demand relay or `secrets.json`.

## 6. Register and pair the machine on the Mac

In LAN mode, discover and add the machine without typing its IP or MAC:

```sh
barge machine discover
barge machine add "Linux PC" --name pc
barge machine pair pc             # prints the 6-digit code and waits for approval
barge machine clients pc          # list paired clients on pc
barge machine revoke pc <id>      # revoke a paired client
```

Or register manually (and for Tailscale mode):

```sh
barge machine add --name pc --hostname pc.local \
  --mac 00:11:22:33:44:ff # add --tailscale-name pc.example.ts.net for Tailscale
barge machine status pc           # reports `lan` at home, `tailscale` away from it
barge machine sleep pc            # 15 s countdown; `barge machine cancel pc` stops it
barge machine restart pc          # asks first; `--yes` skips the question
barge machine shutdown pc --yes
```

`--daemon-port` overrides the port recorded for the machine (default `9777`);
it must match `listen` in the PC's config.

## Verification and troubleshooting

For the tailnet, from a node on the allowlist (a paired client signs its
requests, so `curl` works only from an allowlisted node):

```sh
curl http://pc.example.ts.net:9777/v1/state
```

- **`curl` cannot connect.** Check `systemctl --user status barged` and that
  `listen` is the PC's current Tailscale address. `barged` binds one address,
  and Tailscale addresses can change when a node is re-added to the tailnet.
- **`403 not_authorized`.** The caller's node is not on the tailnet allowlist
  (`allowed_nodes`, in the `tailscale` block when there is one), and the request
  carries no paired client's signature. The daemon could also not ask tailscaled
  who the caller is. `journalctl --user -u barged` names which. Re-check
  `tailscale status --json` and `tailscale set --operator`.
- **`barged` warns that the bound interface has no `mac` or `broadcast`.** A
  sandboxed unit needs `AF_NETLINK` in `RestrictAddressFamilies` to read the
  interface's MAC. Copy the unit again, run `systemctl --user daemon-reload`
  and restart `barged`.
- **`sleep` accepted but nothing happens.** polkit denied the logind call; the
  journal shows `logind refused Suspend`. Check the rule's account name and
  whether a second active session needs the `-multiple-sessions` variant, or an
  inhibitor requires the `-ignore-inhibit` variant. Grant those variants only
  if needed; they also apply to every process of the account.
- **`sleep` refused with `run_active`.** A remote run is active, so barged
  refuses the power action before it starts a countdown. Cancel the run or wait
  for it to finish. `systemd-inhibit --list` shows the `barged` sleep lock while
  a run holds it.
- **`barge machine status pc` says unreachable.** The Mac cannot reach the
  daemon. It is never reported as asleep: asleep has to be observed, and an
  absent daemon has not been.

## macOS guest

A macOS workstation, including a guest such as a Tart VM, runs `barged` as
a per-user LaunchAgent. macOS state, pairing and remote runs work without a
power backend. For a dedicated service account and operation before login,
see [managed macOS](#managed-macos).

A user agent runs only while its user is logged in. Turn on automatic login for
the guest's account and turn screen locking off, so the agent is always running
and display runs can use the guest.

### 1. Build and install the binaries

On the guest, install Rust with `rustup` and Xcode's command line tools (for
`git`). From a checkout, the first build fetches the toolchain pinned in
`rust-toolchain.toml`:

```sh
cargo build --release --locked -p barged -p barge-cli
mkdir -p ~/.local/bin ~/.config/barged
install -m 0755 target/release/barged target/release/barge ~/.local/bin/
```

The steps below call `~/.local/bin/barged` and `~/.local/bin/barge` by full
path. Workstation runs read the owner's login environment, so put any tool
paths, including `~/.cargo/bin` for Rust, in the owner's login profile.

### 2. Configure the daemon before the agent starts

Find the guest's address on the host's network with `ipconfig getifaddr en0`,
then save this as `~/.config/barged/config.json`. Write the file before the
agent starts: without it `barged` exits at startup and cannot serve or pair.

```json
{
  "listen": "192.0.2.30:9777",
  "mode": "lan",
  "name": "macOS guest",
  "runs": {"enabled": true, "mode": "workstation", "volume": "Builds"}
}
```

Replace `192.0.2.30` with the address you found. The `runs` block is needed for
remote runs; step 4 registers the volume it names.

### 3. Install the launch agent

launchd does not expand `~`, so substitute the home folder into the packaged
plist:

```sh
mkdir -p ~/Library/LaunchAgents ~/Library/Logs
sed "s|__HOME__|$HOME|g" packaging/barged/com.barge.barged.plist \
  > ~/Library/LaunchAgents/com.barge.barged.plist
plutil -lint ~/Library/LaunchAgents/com.barge.barged.plist
launchctl bootstrap "gui/$(id -u)" ~/Library/LaunchAgents/com.barge.barged.plist
```

The agent starts now and at every login, and launchd restarts it after an exit.
The packaged plist marks `barged` as `Interactive` so launchd schedules it
promptly for cold-boot display runs.
Check that it is serving: `~/Library/Logs/barged.log` should show
`listening on` and no config error. After a config change, restart it with
`launchctl kickstart -k "gui/$(id -u)/com.barge.barged"`; after a binary update,
use [Update a macOS installation](#update-a-macos-installation) so launchd
reloads the job. Stop and remove it with
`launchctl bootout "gui/$(id -u)/com.barge.barged"` and
`rm ~/Library/LaunchAgents/com.barge.barged.plist`.

### 4. Register a volume for runs

Barge registers a volume only at its own mount point, and refuses a folder
inside another volume. Add an APFS volume to the guest's container, mount it
under `/Volumes` using its name as the directory name, make it writable by the
guest's user, and register it under the name the config uses. Substitute your
volume's name for `<name>`:

```sh
~/.local/bin/barge volume add --name '<name>' --mount '<volume mount>'
~/.local/bin/barge volume status '<name>'
```

On macOS, use `/Volumes` as the parent directory for `<name>`.

Barge keeps its volume record under `<mount>/.barge`, so the mount must be
writable by the user the agent runs as. Repositories that pin a toolchain also
need the guest's `rustup` in `~/.cargo/bin`.

### 5. Pair and register the guest from the host

The guest does not advertise over mDNS, so `barge machine discover` will not
find it. Register it by address on the host. Give it the guest's MAC, as
`ifconfig en0 | awk '/ether/ {print $2}'` prints it in the guest. That is
enough for a guest that is always running:

```sh
barge machine add --name guest --hostname 192.0.2.30 --mac 00:11:22:33:44:55
barge machine pair guest          # prints the 6-digit code and waits
```

Then, in the guest, approve the request and wait for the host's confirmation:

```sh
~/.local/bin/barged pair
```

A guest that the host should start on demand takes `--wake-command` in place of
`--mac`. The Tart form below is an example; use the command your hypervisor
provides. The wake command runs whenever the host needs the guest up, as it does
for any machine ([machines](knowledge/machines.md#protocol-and-trust)):

```sh
barge machine add --name guest --hostname 192.0.2.30 \
  --wake-command '["tart", "run", "--no-graphics", "barge-guest"]'
```

### 6. Declare the guest as a display target

On the host, add the guest to `run-targets.json` in the account state directory
([runs](knowledge/runs.md#targets)). Its platform is `macos-arm64`, it takes one
slot, and it declares both the display capability and `display_only`, so only
display runs use it; ordinary macOS runs stay on the host:

```json
{
  "remote": [
    {"machine": "guest", "platform": "macos-arm64", "max": 1,
     "display_only": true,
     "capabilities": {"display": true}}
  ]
}
```

`machine` is the registry name from step 5. Check the result with
`barge machine status guest`, which should report `lan`.

## Removing it

Stop active runs first. Remove only the installation you made; retain the run
volume, account, credentials and other data until you have decided how to
handle them. Unpair the machine on each client when retiring it.

### Linux workstation

```sh
systemctl --user disable --now barged
rm -f ~/.config/systemd/user/barged.service \
  ~/.config/systemd/user/barged.service.d/runs.conf \
  ~/.config/systemd/user/barged.service.d/zz-control.conf \
  ~/.local/share/applications/barged.desktop
systemctl --user daemon-reload
```

Remove `~/.local/bin/barged`, `~/.local/bin/barge` and
`~/.config/barged/config.json` if no longer needed; keep `barge` if you still
use the CLI. If this install enabled lingering solely for Barge, disable it with
`sudo loginctl disable-linger "$USER"`. Remove `/etc/polkit-1/rules.d/50-barged-power.rules` with `sudo rm` only if no
remaining daemon uses it.

### Managed Linux

Use the service home chosen at installation (`/var/home/barge` in the example):

```sh
service_home=/var/home/barge
sudo systemctl --user --machine=barge@.host disable --now barged
sudo rm -f "$service_home/.config/systemd/user/barged.service" \
  "$service_home/.config/systemd/user/barged.service.d/runs.conf" \
  "$service_home/.config/systemd/user/barged.service.d/zz-control.conf"
sudo systemctl --user --machine=barge@.host daemon-reload
sudo loginctl disable-linger barge
```

If a desktop entry was installed for the desktop user (for example before
moving to the managed service account), remove it too:

```sh
rm -f ~/.local/share/applications/barged.desktop
```

If installed solely for this daemon, remove
`/etc/sudoers.d/50-barge-deploy`, `/etc/tmpfiles.d/barge-control.conf`,
`/etc/tmpfiles.d/barge-presence.conf`, and
`/etc/polkit-1/rules.d/50-barged-power.rules` with `sudo rm`. Remove the
presence unit below before retiring its shared directory. Review the `barge`
group membership, service account, toolchains, images, binaries, configuration,
state and run volume separately; they may be shared or contain data.

### Managed macOS

```sh
sudo launchctl bootout system/com.barge.barged.managed
sudo rm -f /Library/LaunchDaemons/com.barge.barged.managed.plist
```

Remove the presence agent below if installed. Review `/usr/local/bin/barged`,
`/usr/local/bin/barge`, `/var/lib/barge`, the `barge` user and group, the
shared control and presence directories under `/Library/Application Support/barge`,
and the run volume separately before removing anything shared or persistent.

### macOS workstation

```sh
launchctl bootout "gui/$(id -u)/com.barge.barged"
rm -f ~/Library/LaunchAgents/com.barge.barged.plist
```

Remove `~/.local/bin/barged`, `~/.local/bin/barge` and
`~/.config/barged/config.json` if no longer needed; keep `barge` if you still
use the CLI. The agent's log is `~/Library/Logs/barged.log`.

### Desktop presence agents

On Linux, as the desktop user:

```sh
systemctl --user disable --now barged-presence
rm -f ~/.config/systemd/user/barged-presence.service
systemctl --user daemon-reload
```

On macOS, in the desktop user's GUI session:

```sh
launchctl bootout "gui/$(id -u)/com.barge.barged-presence"
rm -f ~/Library/LaunchAgents/com.barge.barged-presence.plist
```

Remove any compositor startup command added to start the Linux presence unit.
Presence files and control sockets may remain in their shared directories; review
them and group membership before removal. LAN credentials and pairing state can
also remain in `~/.local/state/barged` and `~/.config/barged`; retain or remove
them deliberately, along with logs and run data.
