# `barged` base run image

Minimal Podman image for `barged` remote runs when `runs.image` is configured.
It uses the pinned Ubuntu 24.04 base and includes the runtime and sync tools
`barged` needs. It does not include language toolchains, compilers, desktop
SDKs or package caches. See the
[operator customization guide](../../../docs/install-barged.md#customizing-the-run-image)
to layer project-specific tools on top or mount host-managed tools.

## Build

```sh
podman build -t localhost/barge-run:base packaging/barged/run-image
```

Set `"image": "localhost/barge-run:base"` in the `runs` block of
`~/.config/barged/config.json` and restart `barged`.

## Smoke test

```sh
podman run --rm localhost/barge-run:base sh -c \
  'git --version && curl --version && tar --version && unzip -v && ps -A && /usr/sbin/lsof -v'
```

## Update

Edit `Containerfile` to change the runtime packages or bump
`UBUNTU_24_04_DIGEST`, rebuild with `--pull=newer --no-cache`, and restart
`barged` so `/v1/state` reports the new image ID:

```sh
podman build --pull=newer --no-cache -t localhost/barge-run:base packaging/barged/run-image
systemctl --user restart barged
```
