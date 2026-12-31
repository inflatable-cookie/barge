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

`container_status` reports each lease's `liveness`: `live`, `ended`, or
`undetermined`. An undetermined lease carries `undetermined_reason`, one of
the checks that failed: a registered volume holding the checkout is absent,
the filesystem holding it changed device, or its parent folder is missing.
`held` says whether a run holds the reservation now. A held lease, or one whose
hold check cannot be read, counts as held. A missing hold file on a persistent
lease means unheld; external unlinking of a held lock file is outside Barge's
protection. `revision` rises on every successful
renewal, so a caller that read the lease earlier can see that its owner renewed
it since, even when liveness and hold did not change. Undetermined leases count against
the limit like any other until returned.

## Consumer duties

- Before leasing or during cleanup, read `container_status`. Tear down each
  ended stack, following `remove_volumes`, then return its lease on success.
  If teardown fails, keep the reservation so the next pass can retry.
- Label new stacks `barge.lease=<id>`. Clean up labelled stacks with IDs
  absent from status. The consumer coordinates teardown and startup for each
  project.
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
barge container release <id> [--release-undetermined] [--json]
```

Release tears down an ended lease's stack and returns its reservation. Under
the profile sweep lock, Barge re-reads the lease, tears down the recorded
Compose project, removes its volumes when the lease policy requests it,
verifies removal, and only then returns the reservation. Failures keep the
reservation. Barge then checks the lease's eligibility again and removes it in
the same step, under the account lock that renewals and hold acquisitions also
take. A renewal or hold taken during teardown keeps the reservation, though its
stack may already be down. One taken after the removal starts a new
reservation.

Release refuses in these cases and keeps the reservation:

- the owner is live without a released-hold ending;
- a live owner has a released-hold ending but its stack contains any containers,
  or its containers cannot be listed;
- the owner renewed the lease after the release read it, including during
  teardown, whatever its liveness;
- a run holds the lease, whatever its owner state;
- the profile exists in Colima but is stopped, since its stack cannot be
  verified or torn down; and
- teardown fails.

A live owner with a released-hold ending can return its reservation when its
running profile has no containers, or its profile no longer exists. No teardown
or volume removal occurs. A profile that no longer exists in Colima in any
state has no stack left, so its reservation returns without a teardown.

An undetermined lease is refused unless `--release-undetermined` is given. The
refusal names the project, the profile, the recorded owner path and the reason
Barge cannot decide liveness. With the flag, Barge tears down the project's
containers and keeps its volumes, because it cannot prove the owner is gone. The
flag never overrides a held lease or the checks for a live owner. Before any teardown, the
release announces the project, profile, recorded owner path and reason, so the
operator sees them even when the flag is passed directly. The CLI writes that
line to stderr, which keeps `--json` output on stdout whole. The app offers the
same release behind a confirmation that names the project and says volumes are
kept.

The refusal, the announcement and the app confirmation list the stack's
containers, running or stopped, or say why Barge could not list them. An
unlistable stack does not block the release.

Limit: a consumer built on a Barge that predates renewal tracking renews a
persistent lease by returning the same ID and writing nothing, so Barge cannot
see that renewal. If such a consumer renews during an undetermined release, the
release still removes its reservation and tears down its stack, with volumes
kept. A renewal by a Barge built with this change is seen and wins. Because of
this limit, the operator must make sure nothing uses the project before
confirming. The refusal, the announcement and the app confirmation say so.
Repeating the CLI release of a missing lease succeeds; the app reports a
missing lease as stale. Both use the same library path,
`release_container_with_runtime_options` with `ReleaseOptions`.
See the [JSON contract](contracts/consumption.md#success-documents).

## Colima VirtioFS release

After a teardown that used a managed Colima profile, the caller can ask Barge
to drop the guest's VirtioFS page, dentry and inode caches (`drop_caches=3`, so
inodes pinned by resident page cache are evicted too). This is best effort: the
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

On 2026-12-12, Tom asked Effigy about the checkout lease-record API,
`Compose::stop_managed` and `transport::LeasedResource`; Effigy declined all
three, so Barge removed them. Existing checkout lease record files are left in
place. The environment store no longer guards against collisions with those
files: a `.barge-lease-records` sidecar is ignored, and a legacy lease value at
an environment record path is handled like any other corrupt record when read
and replaced when a new record is published. Symlink, ownership and permission
refusals still apply.
