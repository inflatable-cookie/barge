# `barged` reference run image

Reference Podman image for `barged` remote runs when `runs.image` is configured.
Based on `registry.fedoraproject.org/fedora:45`, it provides the Linux
development headers and build tools (C/C++/Clang, GTK3, WebKitGTK 4.1, ALSA,
udev/systemd, D-Bus, Wayland, X11, OpenSSL, Perl, Python 3, Node.js/npm and
`cargo-nextest`) that read-only hosts such as Bazzite do not ship.

Rust is omitted from the reference image. Version 1 runs use the daemon's
[legacy toolchain mounts](../../../docs/knowledge/machines.md#remote-runs).
For version 2, provision required tools in the image and use the
[generic run places](../../../docs/knowledge/runs.md#version-2-places-and-phases)
for scratch and caches.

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
