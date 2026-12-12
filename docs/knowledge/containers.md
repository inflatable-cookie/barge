# Container leases

## Environment relay artifacts

The container crate commits `env_relay-x86_64.elf` and
`env_relay-aarch64.elf`, guest executables built from
`src/transport/env_relay.c`. Rebuild them with Zig 0.17.1 and these flags:

```sh
cd crates/barge-containers/src/transport
for arch in x86_64 aarch64; do
  zig cc -target "$arch-linux-musl" -std=c11 -Oz -static -s \
    -ffunction-sections -fdata-sections -Wl,--gc-sections \
    -o "env_relay-$arch.elf" env_relay.c
done
```

Zig writes compiler and linker IDs into each ELF's non-loaded `.comment`
section, and that text varies between upstream and Homebrew distributions. The
checker removes the payload, repairs the ELF offsets and section-table padding,
then compares bytes. Run `python3 scripts/check-env-relay.py --update` from the
repository root to rebuild and replace the canonical artifacts. For a
read-only check, run `effigy containers:relay-check`; it skips with a clear
message if Zig is absent and otherwise requires exactly version 0.17.1. CI
downloads the Linux x86_64 Zig archive, verifies its SHA-256, and passes
`--require-zig` so a missing compiler fails the gate.

Barge reserves one Compose project per runtime profile and records its owner.
The consumer starts and stops the stack. Effigy uses the lease API through a
pinned Barge library dependency.

## Profiles

The operator declares profiles in `container-profiles.json` in the account
directory, beside `layout.json`.

```json
{
  "profiles": [
    {"name": "effigy", "max": 4},
    {"name": "effigy-release", "max": 1}
  ]
}
```

Tom approved these initial limits on 2026-11-25. Each limit applies to its
profile alone. Interactive leases use no worker slots. The operator writes the
file once the consumer is ready. Missing and undeclared profiles return
`NotManaged`. A worker that reaches its capacity wait limit gets `Full`.

## Lifecycle

A lease is keyed by profile and project. A repeat with the same live owner,
profile and project gets the same ID and class; a different owner cannot adopt
that project. Repeating a lease is one-way on lifecycle: `hold: false` promotes
a held lease to persistent, while `hold: true` never demotes a persistent
lease. A run can therefore temporarily hold a detached stack's lease without
making it end when that run's handle is dropped. The returned
`ContainerLease` keeps a shared flock until dropped. A lease without a hold
can be used for a detached stack. Barge keeps each reservation in
`container-leases/<id>.json` (`barge.container-lease/1`), with the hold alongside
it at `<id>.lock` when needed.

`container_status` lists every reservation. An owner ends when its absolute
checkout path disappears while its parent exists, any registered volume
containing it is present, and its recorded filesystem device still matches (any
legacy worktree lease owner also reports ended). New leases record the resolved
checkout and device;
a missing parent, changed device, or absent or mismatched registered volume leaves
liveness unknown. A device number can change after a replug or reboot, leaving a
removed checkout's lease reserved until returned. Older records without a device
use the parent and volume checks. An ended owner produces `OwnerEnded` with `remove_volumes: true`. A worker whose last hold is
released while its owner is live shows `HoldReleased` with
`remove_volumes: false`, preserving data for the next run. Interactive leases
end only with their owner. If Barge cannot determine liveness, it leaves
`ended` empty, and a repeat request from the same owner keeps the lease ID.

Ended worker leases still count against the limit until returned. The leased
project stays reserved for cleanup. `container_return(id)` drops the
reservation and succeeds if the ID has already gone.

## Consumer duties

- Before leasing or during cleanup, read `container_status`. Tear down each
  ended stack, following `remove_volumes`, then return its lease on success.
  If teardown fails, keep the reservation so the next pass can retry.
- Label new stacks `barge.lease=<id>`. Clean up labelled stacks with IDs
  absent from status. The consumer coordinates teardown and startup for each
  project.
- Checkout lease-ID writes and removals share the environment store's
  per-project gate and use synced publication and removal. Reads do not create
  store state. Lease paths refuse symlink components; the final directory must
  be owned by the current user and not writable by group or others. Record files
  must be owned regular files and not writable by group or others; symlinked
  record files are refused. Lease names that overlap an environment gate, JSON
  record, or hold lock use an atomically published private sidecar at
  `.barge-lease-records/<profile>.<project>`. The sidecar contains the plain ID
  and is the canonical publication path returned by `lease_record_path`.
  Existing flat-path collision IDs remain readable through `recorded_lease`;
  an explicit update publishes the new value at the sidecar path and leaves the
  old flat file intact. Callers should use the returned sidecar path for direct
  reads after an update, since the old flat path may be an environment file or
  lock gate. Clear markers live in its `.cleared` subdirectory; clearing removes
  the public sidecar while preserving the environment file and lock inodes.
  JSON-shaped values at an environment JSON path remain environment data even
  when their bytes also pass lease-ID validation. A path matching an
  environment JSON record can hold a lease only while that record is absent;
  environment transitions remain blocked until the lease is cleared, and a
  lease cannot replace existing environment data.
- Return the lease after a normal stop or a failed start.

`run_resolve` can adopt a consumer's existing lease by setting
`RunRequest.container_project` to that project's name. The returned handle
refers to the same reservation. Drop that handle when the run ends, and keep
the reservation until the consumer stops the retained stack and returns it.

## Colima start bounds

Starting an existing stopped profile has a 180-second bound to allow VM boot
under host load. Creating a managed profile keeps its 300-second bound. After
any `colima start` command times out, Barge kills the owned command process
group and reaps the `colima start` child before checking `colima status` with
the 30-second status bound. This prevents a timed-out client from continuing
in the background while Barge proceeds. If status says the profile is running,
Barge continues with the normal runtime readiness check and adds a warning to
the ensure report. Stopped or broken status fails with that status; an
inconclusive status also fails and is never treated as running.

## CLI

```
barge container status [--json]
barge container release <id> [--json]
```

Stop the stack before releasing its reservation. See the
[JSON contract](contracts/consumption.md#success-documents).

## Colima VirtioFS release

After a teardown that used a managed Colima profile, the caller can ask Barge
to drop the guest's VirtioFS dentry and inode caches. This is best effort: the
bounded cache drop may take up to 20 seconds, and a failure or non-zero exit
adds a warning without changing the teardown result. The warning includes the
exit code or timeout and a short stderr excerpt when one is available.

After a successful drop, Barge samples surviving workspace handles every
250 ms for up to three seconds. It warns only for handles present in the final
sample, with the final count and whether that count fell while settling. The
caller chooses whether to run this maintenance because it knows which profile
the teardown used. The operation is macOS-only and refuses undeclared profiles.

Container engine clients run from `/` unless a transport explicitly requests a
working directory. Compose receives its project directory and file paths
explicitly. A specified Compose project directory controls `.env` lookup and
relative paths in the model, including when its first file is in a subdirectory.
Without one, relative file arguments resolve from the caller’s directory. Spawn errors distinguish a missing program from a missing working
directory when possible; command failures retain the exit status, including a
terminating signal.
