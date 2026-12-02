# `barged` reference run image

Reference Podman image for `barged` remote runs when `runs.image` is configured.
Based on `registry.fedoraproject.org/fedora:45`, it provides the Linux
development headers and build tools (C/C++/Clang, GTK3, WebKitGTK 4.1, ALSA,
udev/systemd, D-Bus, Wayland, X11, OpenSSL, Perl, Python 3, Node.js/npm and
`cargo-nextest`) that read-only hosts such as Bazzite do not ship.

Rust is intentionally omitted from the image: `barged` bind-mounts the host
user's `~/.rustup` and the non-credential entries of `~/.cargo` (such as `bin`,
`registry`, `git` and `config.toml`, excluding `credentials` and
`credentials.toml`) at the same absolute paths so toolchains, Cargo
configuration and warm caches stay shared across runs.

## Build

```sh
podman build -t localhost/barge-run:fedora45 packaging/barged/run-image
```

Then set `"image": "localhost/barge-run:fedora45"` in the `runs` block of
`~/.config/barged/config.json` and restart `barged`.

## Update

Edit `Containerfile` (for example to add a package or bump
`CARGO_NEXTEST_VERSION` and its SHA-256 digests), rebuild with the same
`podman build` command (pass `--pull=newer --no-cache` to refresh the Fedora
base and packages), and restart `barged` so `/v1/state` reports the new image
ID:

```sh
podman build --pull=newer --no-cache -t localhost/barge-run:fedora45 packaging/barged/run-image
systemctl --user restart barged
```
