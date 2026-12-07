# Set up RAM-backed scratch

Register your external scratch drive as a Barge volume first. The examples use
`Stash`.

## macOS

```sh
barge volume add-ram --name RAM --size 2GiB
barge scratch new --volume RAM --fallback Stash --project my-project --label tests --json
```

The first scratch request creates and mounts an APFS RAM disk under
`/Volumes/barge-ram` (or a numbered suffix) as your user. Barge reuses it until you eject it or reboot, then
recreates it on the next request. Set your test processes' temp directory to
`data.root.path` and use `data.volume_name` to see where it landed.

```sh
barge volume eject RAM
```

Eject discards the contents of the RAM disk. Barge refuses while a root is held
or pinned. Keep a [hold](knowledge/architecture.md#library-surface) while a
consumer needs to protect a root from sweep and eject.

After all pinned Barge consumers support the short layout, migrate an existing
managed registration with:

```sh
barge volume add-ram --name RAM --size 2GiB --short-layout --json
```

Use its registered size. This keeps the volume identity, ejects the old disk
and discards its idle contents, refusing held or pinned roots. The response
reports the new mount and `root_path`; the disk is recreated on the next request.
See [path lengths](knowledge/resources.md#ram-backed-scratch) when using Unix
sockets. Do not migrate while older pinned consumers still validate only the
old layout.

`barge volume remove RAM` forgets the volume instead. It refuses while any root
is still on the volume, held or idle, telling you which to evict or prune, and
while the layout still places a class there. With nothing left on it, it ejects
the disk and drops the record and the declarations of the areas that held no
roots. On Linux it forgets the record and leaves the tmpfs mount to you.

## Linux

Provision a dedicated tmpfs mount with an `/etc/fstab` entry. In this example,
`1000` is the UID and GID of the account that runs Barge. Create the mount
point and mount it as an administrator.

```fstab
tmpfs /mnt/barge-ram tmpfs size=2G,uid=1000,gid=1000,mode=0700,nosuid,nodev 0 0
```

```sh
barge volume add-ram --name RAM --size 2GiB --mount /mnt/barge-ram
barge scratch new --volume RAM --fallback Stash --project my-project --label tests --json
```

Match `--size` to the mount's configured capacity so the default reserve is
calculated correctly. Barge verifies that the path is a tmpfs or ramfs mount
root and creates scratch folders directly there for new registrations. The mount remains under the
administrator's control. Prefer tmpfs with a size limit. Ramfs has no size
limit and tmpfs may use swap.

See [RAM-backed scratch](knowledge/resources.md#ram-backed-scratch) for the
reserve, fallback and expiry rules.
