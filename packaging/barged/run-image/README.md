# `barged` reference run image

Reference Podman image for `barged` remote runs when `runs.image` is configured.
Based on `docker.io/library/ubuntu:24.04` (pinned by digest), it provides the
Linux development headers and build tools (C/C++/Clang, GTK3, WebKitGTK 4.1,
ALSA, udev/systemd, D-Bus, Wayland, X11, OpenSSL, AppIndicator, librsvg, Perl,
Python 3, Node.js 22 LTS, Corepack for `pnpm`/`yarn`, `bun`, and
`cargo-nextest`) that CI (`ubuntu-latest`) and Linux setup guides assume and
that read-only hosts such as Bazzite do not ship.

Rust is omitted from the reference image, and no package caches are baked in.
Version 1 runs use the daemon's
[legacy toolchain mounts](../../../docs/knowledge/machines.md#remote-runs).
For version 2, provision required tools in the image or through `runs.mounts`,
and map tool caches under
[`$BARGE_SHARED_CACHE_DIR`](../../../docs/knowledge/runs.md#version-2-places-and-phases).

## Build

```sh
podman build -t localhost/barge-run:ubuntu24.04 packaging/barged/run-image
```

Then set `"image": "localhost/barge-run:ubuntu24.04"` in the `runs` block of
`~/.config/barged/config.json` and restart `barged`.

## Smoke test

```sh
podman run --rm localhost/barge-run:ubuntu24.04 sh -c \
  'cc --version && pkg-config --modversion webkit2gtk-4.1 && node --version && bun --version && pnpm --version && ps -A'
```

## Update

Edit `Containerfile` (for example to add a package or bump
`UBUNTU_24_04_DIGEST`, `CARGO_NEXTEST_VERSION`, `NODE_VERSION`, or
`BUN_VERSION` and their SHA-256 digests), rebuild with `--pull=newer --no-cache`,
and restart `barged` so `/v1/state` reports the new image ID:

```sh
podman build --pull=newer --no-cache -t localhost/barge-run:ubuntu24.04 packaging/barged/run-image
systemctl --user restart barged
```
