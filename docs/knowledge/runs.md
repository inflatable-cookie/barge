# Platform runs

An initiator supplies a platform constraint, minimum capabilities, source
identity, an argument vector, an optional checkout-relative working directory
(`cwd`), explicit environment entries, a wall-clock budget, a fallback policy,
an optional local container project name, and an owner. The owner identifies an
absolute checkout path (legacy worktree lease IDs remain readable in stored
records, while new runs require a checkout path).

Barge resolves the request. The initiator executes local work and records the
result. A remote resolution reserves capacity, and the `barge-machine` client
executes the request on that machine.

## Targets

The operator puts `run-targets.json` in the account state directory beside
[`container-profiles.json`](containers.md#profiles).
Rust consumers should use [`Barge::run_targets`](contracts/consumption.md#run-targets)
instead of reading this file. It returns `None` only when the file is absent;
an empty file is a present view with no declared targets. `barge run targets
--json` exposes the same view to non-Rust consumers.

```json
{
  "host": {"display": true},
  "local_container": [
    {"profile": "apple-container", "platforms": ["linux-arm64", "linux-any"]}
  ],
  "remote": [
    {"machine": "bazzite", "platform": "linux-x86_64", "max": 2,
     "min_available_gib": 7.5, "when_user_active": "skip",
     "capabilities": {"cores": 16, "memory_gib": 30, "gpu": true, "vram_gib": 8, "display": true}}
  ]
}
```

The host entry and both lists are optional. The host accepts display runs only when explicitly enabled. Optional `host.gpu: true` declares accelerated graphics for native host runs; `host.vram_gib` declares available GPU memory. Without them, GPU and positive VRAM needs remain unmet. Older Barge clients treat these keys as unknown and disable only the host display; update consumers before setting them. With no targets file, only the native host can match.
Unknown keys at the file's top level are ignored. A remote or local-container
entry with an unknown key is skipped as a whole, including when the key is in
`capabilities`; its candidate note names the field and says that a newer Barge
is needed. An unknown key in `host` disables only the host display target, so
the host remains available as the native floor. Known fields are still
validated. New target fields must be safe to skip: older Barge clients will not
use the entry that contains them. A remote entry's recognized `git_relay`
policy still applies when placement skips that entry; unknown keys inside
`git_relay` disable relay for that machine.
Each machine has one entry and a concrete `os-arch` platform. Use its
registry identifier verbatim for the target and the hold commands. A macOS guest
declares `macos-arm64` or `darwin-arm64`. Both are stored as `darwin` and `aarch64`.
`barged` reports the OS as `macos`, which matches `darwin` because `macos` is an
alias. The result record keeps the declared `darwin` platform.
The library treats it as an opaque key and uses only the facts in this file. Omitted
capabilities default to zero or false. `memory_gib` and `vram_gib` are whole
GiB. Positive VRAM requirements also require `gpu: true`. Remote targets also accept optional `min_available_gib` (non-negative float,
defaulting to `memory_gib / max / 2`, or no floor when `memory_gib` is absent),
`when_user_active` (`"skip"` or `"allow"`, defaulting to `"skip"`),
`display_only` (boolean, default `false`; when true the target is considered
only for requests whose needs include `display`, and it must declare
`capabilities.display: true`), and
`git_relay` (`false` to disable, `true` for defaults, or
`{"hosts": [...], "phases": [...], "repos": [...]}` to override the [Git
credential relay](#secrets-and-git-credential-relay) policy). These target options are
validated when `run-targets.json` is loaded. Each lease uses one
of the machine's `max` slots. A display lease also excludes other display leases
on that machine, even when it has more than one slot.

Targets and container platforms use the [platform grammar](#platform-strings).
A remote target needs a concrete `os-arch`. A container profile accepts an
`os-arch`, or an OS alone such as `linux-any`.

## Platform strings

A request's `platform` is one string, `<platform>[+<need>]...`. The
`<platform>` part is `<os>-<arch>`, and either part may be `any`. Omitted
means `local`.

| String | Matches |
|---|---|
| `darwin-arm64` | one OS and architecture |
| `linux-any`, `darwin` | any architecture of one OS |
| `any-arm64` | any OS with one architecture |
| `any`, `any-any` | any platform |
| `host`, `host-host` | this machine's full platform |
| `host-any` | any architecture of this machine's OS |
| `any-host` | any OS with this machine's architecture |
| `local` | this machine, placed natively |

Each `+need` adds a minimum capability. It goes after the platform, and the
platform may be `local`:

| Need | Adds |
|---|---|
| `display` | a display (`display: true`) |
| `remote` | exclude the host and local containers |
| `gpu` | a GPU (`gpu: true`) |
| `cores=8` | at least 8 cores (a positive whole number) |
| `memory=16g` | at least 16 GiB of memory |
| `vram=8g` | at least 8 GiB of VRAM |
| `label=oxide` | a label the machine reports (repeatable) |
| `image=playwright` | an [image profile](#named-run-images) on a remote machine |

Examples: `any+display+remote`, `any+display`, `linux-x86_64+gpu`, `any+cores=8+memory=16g`,
`linux+label=oxide`, `local+display`, `linux-x86_64+image=cuda+gpu`.

- `darwin` is canonical and `macos` is an alias. `arm64` and `aarch64` are
  equivalent, as are `amd64` and `x86_64`. Known OSes are `darwin` and
  `linux`; known architectures are `aarch64` and `x86_64`.
- `host` in either part is replaced at parse time by the invoking process's own
  OS or architecture. It is still a constraint, so any matching machine may run
  the work. On an Apple-silicon Mac, `host-any` means `darwin-any`.
- A bare OS means any architecture; a bare architecture such as `arm64` means
  any OS with that architecture. Unknown single words are rejected as an
  unknown OS or architecture.
- Needs: `memory` and `vram` take a whole number with `g` or `m` (either case),
  in binary units, so `16g` is 16 GiB. Each scalar need may appear once, and
  `label` may repeat. Errors name the bad part, for example
  `unknown need "dispaly" in "any+dispaly"`.
- `+` separates needs because `;` ends a shell command. Unquoted,
  `--platform=linux-any;display` would run `display` as its own command.
- Errors name the bad part, for example `unknown os "linx" in "linx-any"`.
  `local` stands alone in the platform part, so `local-any` is an error.
- A request's JSON `platform` takes the same string, and so does
  `barge run resolve --platform` and `barge run remote --platform`, which
  replace the platform. Their needs merge into the request's `needs`. Where
  both give a need, the stricter value wins: flags are ORed, minimums take the
  larger value, and labels form a union. An `image` suffix overrides the
  request's image profile. A platform with no image suffix keeps it.
- A platform string that is read alone, such as a target's platform or a
  consumer's `PlatformConstraint` parse, refuses the `+` suffix rather than
  dropping it. Read a string with needs through `PlatformRequirement::parse`,
  which returns the platform and its needs.
- The JSON object forms `{"exact":{"os":"linux","arch":"aarch64"}}`, `{"os":"linux"}`
  or `{"arch":"aarch64"}` are also accepted, with no needs suffix. Serialising
  a request writes the platform in its canonical form and the needs in `needs`.

`local` resolves to a native run on this machine. It reads no targets and takes
no lease unless host capabilities must be read. With a display need it considers only the host display, as
`local_only` does. Unlike `fallback: "local_only"`, it never uses a container,
and `remote_only` with `local` is denied as `fallback_forbidden`. Keep
`local_only` for requests that may still use a local container.

### Named run images

Use `any+image=playwright` or set `RunRequest.image` to select a profile from
the host operator's [run image allowlist](../install-barged.md#named-image-profiles-runsimages).
Names match `[a-z0-9][a-z0-9._-]*` and can have up to 64 characters. A platform
string accepts a single image suffix, and the `local` platform rejects it.

Only remote daemons can satisfy a named image request. Placement skips an
awake daemon that lacks the `images` capability or the requested profile, and
names the reason in its candidate notes. Sleeping and unprobed machines are
eligible. `barge_machine::run_remote` checks the connected daemon after wake
and refuses before syncing source if either advertisement is missing.
At run start, the daemon resolves the name through its own allowlist and
refuses unknown names. When the request omits an image, the daemon uses
`runs.image` if configured, or runs natively.

## Resolution order

Display placement probes eligible remote targets even when `cwd` is unset. Display requests prefer a matching remote display target with a free slot that passes live filters, including a sleeping target that execution wakes using its `wake_timeout_s`. If matching remote targets are full, resolution waits up to the capacity wait before using an unlocked host display. Held or filtered targets do not prevent host fallback. Preview reports the target available now; when a remote is full, it shows the host fallback without representing the capacity wait. A `display_only` target receives only display work. `local_only` considers only the host; `+remote` and `remote_only` exclude the host and local containers. `+remote` takes precedence over `local_allowed`; `local+remote` is invalid.

A GPU need matches the host only when `host.gpu` is declared; a positive VRAM need also requires sufficient `host.vram_gib`. Thus a display VM without GPU is skipped for `any+display+gpu`, allowing an eligible host display to take it. Denials name missing GPU capabilities.

Tom ruled on 2026-12-02 that display work should use the VM first, with GPU work able to use the host and `+remote` excluding this Mac.
The macOS probe reads the console session lock flag; a missing flag means
unlocked, and a missing session or unsupported platform is unavailable. If no
placement is available, the denial identifies a locked host, a busy host, or
no display target. A busy display can wait up to the requested capacity wait.

A local display resolution carries a held `DisplayLease`. Stop work and return
its ID with `machine_return`, as for a remote lease; dropping the handle releases
the hold but does not return the reservation. Run status includes the host
display reservation. Lock state can change after placement; the caller owns the
run once admitted.

For requests without a display, `local_allowed` uses this order:

1. A remote machine that matches the platform and capabilities, has a free
   slot, is not held, and passes the hard live-state filters:
   - available memory is at or above the target's `min_available_gib` floor
     (default `memory_gib / max / 2`, or no floor when `memory_gib` is absent);
   - memory pressure is below 10% (`some avg10` < 0.10 on Linux, or neither
     `warn` nor `critical` on macOS);
   - `user_active` is not true when `when_user_active` is `"skip"` (the
     default); unknown activity is not treated as active.
   A sleeping or unreachable machine has no live state, so it passes the
   filters and is woken on execution. An older daemon that omits `load` also
   passes and places by slots alone. Eligible remotes are ranked by: awake over
   asleep, then a warm slot last reserved for the same repository, then memory
   headroom above the floor, then lowest 1-minute load per core, then static
   capabilities, then declaration order and slot number.
2. With local fallback allowed, the native host if it matches. The running
   binary supplies the OS and architecture. Barge compares minimum cores
   with parallelism available to the process and minimum memory with total
   host memory. An unavailable measurement cannot meet a positive minimum.
   A host that matches and meets the needs is taken at once when no machine
   in step 1 qualifies, unless the host reports critical memory pressure
   (macOS `kern.memorystatus_vm_pressure_level` critical), which counts as
   "not now" and allows waiting up to the requested capacity wait for a remote
   or pressure relief. The host stays the floor: a matching run is never
   stranded when no remote can take it.

   A caller that supplies host capacity (`run_resolve_with_capacity`) gates
   the host with it. The host is taken only while the run holds a reservation
   from that capacity, and a host under critical pressure takes none. The run
   waits for whichever comes first, a free remote slot or a reservation. When
   the wait expires, the host takes the run without a reservation, so the
   caller's own queue admits it.
3. The first matching managed local container profile in file order.
   Container placement uses the declared platform and worker capacity.
4. Denied. The host can satisfy GPU and VRAM needs only when declared; local containers cannot.

`needs.labels` requires every string to appear in the remote daemon's
configured labels, with exact case and spelling. Placement checks this for
display runs too. A sleeping, unreachable or older daemon cannot confirm
labels. Wake the machine first if the request requires them. The native
host and local containers have no daemon labels. The selected daemon
checks the required labels again at run start.

When `cwd` is set on the request (after normalising `.` and empty values to
`None`), placement requires an awake remote daemon to advertise `"cwd"` in
`run_capabilities` (`GET /v1/state?runs=1`). An awake daemon without that
capability is skipped with `<machine> skipped (cwd needs a newer barged)` (and
with `remote_only` is denied as `machines_filtered`). Sleeping or unprobed
machines pass placement; `barge_machine::run_remote` refuses after waking if
the daemon lacks `"cwd"`, and older daemons reject unknown fields on
`POST /v1/runs/start`, so `cwd` is never silently ignored. `Barge::run_local`
honours `cwd` by resolving it inside the owner's checkout and spawning the
phases in that directory, enforces `budget` across `prepare` and `command`
(killing the child process group as `budget_expired` on expiry), and refuses non-empty
`outputs` (`outputs_max_bytes`), `secrets`, `container_project`, `image` or a zero
`budget` as usage errors.

`remote_only` stops after the remote attempt and never falls back; when every
matching remote is dropped by a live-state filter, it is denied as
`machines_filtered` naming the filter. `local_only` skips directly to
the native host and then the first matching managed local container profile;
its denial reflects local placement only. Local containers leave GPU and positive
VRAM requirements unmet; the native host uses its declaration.

Every `Resolution` and `RunPreview` carries a short `why` explanation (for
example `bazzite: 1 of 2 free, 21 GiB available` or `host: bazzite skipped
(user active, source: idle_monitor), host 9 GiB available`) plus per-candidate notes in
JSON. The activity source is one of `idle_monitor`, `resume_grace`, `logind` or
`unknown`; a skipped active machine includes that source in its note.
Requests with `"submodules": "checkout"` skip awake remote machines that do
not report `"submodules"` in `run_capabilities` on `GET /v1/state?runs=1`, recording
`<machine>: skipped (submodules need a newer barged)` (`submodules need a newer
barged` in candidate notes). Asleep or unknown machines remain eligible to
wake, and `barge-machine` refuses a daemon at `Syncing` if it wakes without
advertising `submodules_supported: true` instead of re-placing elsewhere.
For native runs (requests without `image` targeting a machine with no default
`runs.image`), placement skips awake remote machines whose `native_isolation`
state reports `ready: false`, recording `<machine>: native runs refused
(<reason>)`, and `barge_machine::run_remote` refuses before syncing source if a
woken machine reports the same refusal. Older daemons omitting
`native_isolation` and containerized runs (`request.image` or `runs.image` set)
are unaffected.
`barge run resolve` prints `why` in human output.

When all eligible unheld machines are full or filtered, `run_resolve` waits up
to the requested capacity wait before trying local fallback, unless the host
takes over as step 2 describes. Without host capacity, a matching host without
critical memory pressure never waits for a busy machine. With host capacity, the
run waits for a remote slot or a reservation as step 2 describes. If all
matching machines are held, the resolver can fall back immediately.

"Free" here means an unleased slot on an unheld machine. `barge` itself
performs no network I/O (`Barge::run_resolve` and `Barge::run_preview` place by
slots alone); consumers with remote `barged` machines use
`barge_machine::run_resolve` / `barge_machine::run_preview` (or pass
`barge_machine::DaemonStateProbe` to `run_resolve_with_probe`, or use
`barge_machine::run_resolve_with_capacity` with host capacity) so live
`GET /v1/state` facts are sampled outside the account lock before slot
selection and lease publication. A
machine that is asleep or unreachable is woken when the run starts, and the
initiator then decides whether to fall back, as
[remote execution](#remote-execution) describes. Display requests keep their
own rules under [display](#resolution-order), and the host-first step does not
apply to them. A local container
can use any capacity wait left after the remote attempt. Callers can receive
advisory positions among runs waiting for the same machine or profile in the
same process. Position starts at one and can change as other callers leave.
All processes compete for capacity through the account lock.

`barge run resolve --json < request.json` previews immediate placement. A
remote preview accounts for current slots, holds and live state. A container preview
names the profile. Preview takes no lease and does not wait. See the
[JSON contract](contracts/consumption.md#run-documents).

## Machine leases

`Resolution::Remote` supplies a held `MachineLease` with an ID, machine and
zero-based slot. The build area on that machine is keyed by repository and
slot. The account records the last repository assigned to each slot, so a
returned slot can be preferred on a later run. Leases, repository assignments
and operator holds are stored in `machine-leases.json`, with lease locks in
`machine-lease-holds/`.

Keep the lease held while work runs. After it stops, call `machine_return(id)`
to free the slot. Return is idempotent. Dropping the handle releases the hold.
At placement, reservations with definite end evidence and a released hold are
reclaimed automatically, preserving remote slot repository assignments. Preview
reports that capacity as free without changing state. The host display has no
retained slot assignment after reclaim.
`machine_status()` reports `owner_ended` or `hold_released` when it has
evidence that a reservation has ended. It uses the same
[owner liveness rules](containers.md#lifecycle) as container leases.
An absent or mismatched registered volume for a missing checkout, or
uncertain owner or hold evidence, keeps the lease reserved until `machine_return`
or `barge run return <id>` frees it. Automatic reclaim never touches a held lease.
Explicit return does not check the hold, so stop work before returning the lease.

A presence hold makes the machine report its user as active to every client, so
placement skips it when `when_user_active` is `skip`; an already running run
continues. An operator hold blocks new leases only on the initiating account.
`barge machine hold <name> [--reason TEXT]` blocks new leases for the initiating
account and lets current leases finish. `barge machine release <name>` clears
the operator hold. Both commands also accept the machine's ID. Release also
clears an older hold keyed by an ID that still resolves to that machine.
`barge run status` shows the account's leases and holds.

## Local container leases

`Barge::run_resolve` takes a held worker lease for a container, with the
request's owner and either its `container_project` or a generated project name.
The supplied name is validated by the container lease API. A repeated request
for the same profile, project and live owner returns the existing lease ID and
class without taking another capacity slot. A different owner cannot adopt that
project. A full profile is denied when the capacity wait expires, or immediately
with no wait.

Keep the hold while the stack runs. Stop the stack before returning the
reservation with `container_return`. When `container_project` adopts a lease
that the caller already owns, that existing reservation remains the caller's:
drop the returned handle after the run, and return the lease only when the
caller stops the stack. Do not return it merely because one `run_resolve` call
finished. If the initiator disappears, the existing
[container lifecycle](containers.md#lifecycle) makes the stack eligible for cleanup.

## Remote execution

Build a `RunRequest` with the exact base commit, expected Git tree ID,
argument vector, optional `cwd`, environment and execution budget. For dirty
source, supply an initiator-local binary patch against the base that reproduces
the expected tree, including any intended new files. The checkout
named by `owner` supplies the local Git objects. A supplied bundle or tree
archive can be used instead (not both).

`cwd` is an optional relative path with `/` separators inside the checkout.
Empty values and `.` normalise to `None`. Both the client library and `barged`
reject a `cwd` with a leading `/`, empty components (including `//` and trailing
`/`), `.` or `..` components, NUL bytes, `.git` or anything under it, or a
length above 4096 bytes. After checkout (or after submodule materialisation when
`"submodules": "checkout"` is set, failing at `Preparing` if resolution fails),
`barged` resolves `cwd` in the materialised tree and refuses the run (naming `cwd`)
if the path is missing, is not a directory, resolves outside the checkout through
a symlink, or resolves inside `.git`. Both version 2 phases (`prepare` and `command`) and
version 1 (`toolchain` probe and `command`) start in that directory.
`BARGE_WORK_DIR` and declared `outputs` stay anchored at the checkout root.

The command environment contains the request's explicit entries, `HOME`,
`PATH`, `USER`, and Barge-managed build and temporary directories. For version 1
runs, `barged` sets `CARGO_NET_GIT_FETCH_WITH_CLI=true` so Cargo uses the `git`
CLI (and in `workstation` mode, the owner's SSH agent and `~/.ssh` keys); version
2 callers set `CARGO_NET_GIT_FETCH_WITH_CLI=true` themselves when needed. On
`managed` machines, `runs.git_https_rewrite` defaults to `true` and rewrites
`ssh://git@github.com/...` and `git@github.com:...` to their HTTPS forms
(supporting anonymous fetches of public repositories or HTTPS credential relay).
On `workstation` machines, `runs.git_https_rewrite` defaults to `false` when
both `runs.git_https_rewrite` and `runs.git_https_rewrite_hosts` are unset, so
Git URLs and the owner's SSH keys and `SSH_AUTH_SOCK` are used as they are.
Setting `runs.git_https_rewrite: true` or setting `runs.git_https_rewrite_hosts`
explicitly enables operator host rewriting on a workstation; setting
`runs.git_https_rewrite: false` disables all automatic SSH-to-HTTPS rewrites
(including relay hosts). Any caller-provided indexed Git config entries
are retained; Barge appends its rewrites after `GIT_CONFIG_COUNT`. The settings
affect only the run command environment, not the daemon host's Git config.

Call `barge_machine::run_remote(&lease, &request, &mut events)` with the held
remote lease. The client looks up the machine in that lease's account and
probes the daemon. Lookup failures and initial probe failures caused by a daemon
response (such as an authentication refusal or protocol error) are `Connecting`.
If the initial probe cannot receive a response, or the daemon reports asleep,
the client enters `Waking`, runs the registered wake command when configured or
sends Wake-on-LAN otherwise, and waits for the daemon to answer.
Transport failures before response headers arrive are retried
until the machine answers or the wake timeout expires. Connect accepts any
non-asleep answer from a probe already sent, even if it arrives after the
timeout; an asleep state or no-response transport failure at expiry ends
waking. Daemon refusals, protocol errors and response-received failures return
immediately. A wake timeout includes the last probe error. The state probe and
the later `/v1/runs/have` request are separate round trips, so an awake answer
is only a point-in-time observation. The reported awake response followed by a
connect timeout shows availability changed between requests, but does not
establish why.

If this run initiated wake and the commit probe or source upload fails
before receiving a response, the client returns to `Waking` and probes again.
It retries that same request after a probe answers awake within the remaining
part of the machine's configured wake window (`wake_timeout_s`, default 60
seconds). Replaying an upload uses the same
request ID and content. Applying the same seed or bundle and staging the same
archive or patch are safe to repeat. Response-received errors and failures when the
machine was already awake are not retried this way. Stage events return to
`Syncing` for each retry, and `waking_ms` covers the time from wake through the
final sync request attempt or wake timeout. No retry occurs after the run start
request is sent.
The client probes for the base, recent ancestors and shallow boundaries
reachable from the base. It reads Git objects from the local checkout.

- When the mirror already has the base, the client sends only a nonempty patch.
- A full checkout sends a bundle that excludes history the mirror already has.
  A shallow checkout sends the same kind of bundle once the mirror has its
  reachable boundaries. Full and shallow clients can share a partly shallow mirror.
- A shallow checkout with a new boundary seeds the mirror with a compressed
  Git pack and its boundary commit IDs. The daemon validates the pack in a
  temporary repository before pinning the base in the mirror. The slot gets
  a shallow Git checkout at that base, and later runs can send incremental bundles.
- If the seed exceeds the daemon's cap, the client tries a gzip-compressed tree
  archive. Daemons from the pre-seed archive implementation accept only the
  original uncompressed tar upload. Daemons from before archive support refuse
  this fallback at `Syncing`.

The client streams every seed and any bundle larger than the JSON limit. The
daemon advertises the seed pack cap, and the client measures the pack before
sending it. Binary bundles can be up to 512 MiB. A patch can be up to 47 MiB,
and the legacy JSON upload and compressed archive upload each cap the combined
source and patch at 47 MiB on the client. The daemon stages the expanded tar
on the run volume and limits expansion to the free space above the volume floor.

Before each Syncing stage uses Git in a slot, `barged` removes the previous
checkout without following links and builds a fresh work tree and `.git` from
the daemon's mirror. Host Git on daemon-owned mirrors (including `unbundle`,
`update-ref`, shallow seed `fetch` and submodule `fetch`) sanitizes existing
mirror `config` files to minimal bare configuration, disables hooks, fsmonitor,
system and global Git configuration, and command-executing repository config
keys, while keeping HTTPS, SSH (with owner SSH config), submodule, seed and
bundle operations working. Run phases can use Git
metadata within that run. Untracked files and nested repositories are cleared
with the checkout. The repo and slot caches persist across syncs.

For archive runs, `barged` validates paths and symlinks before extracting the
tree. It applies any patch and checks the resulting tree ID. Repositories
using `export-ignore` or `export-subst` in `.gitattributes` can fail that
check because those attributes change the archive content. Only archive
runs lack `.git` and carry a warning in the run log.

The client starts the run with the
lease's slot and streams stages and raw output bytes. Return the lease once
the call ends. An initiator can use `run_remote_with_cancel` to signal
cancellation while the run is silent. Unwinding while a run is active
requests cancellation, and the daemon also cancels when its stream disconnects.
The start response advertises stream keepalives with `x-barge-run-keepalive: 15`.
While a stream is quiet, the daemon sends a `syncing` stage event every 15 seconds;
the client ignores those events. These events have normal stream sequence
numbers. A client receiving the header treats 60 seconds without stream traffic as
connection loss. Older daemons without the header retain the run-budget timeout,
so a quiet command is not mistaken for a lost connection. If the start response
was lost, the capability is unknown and the client retains that older behavior.

On stream loss the client requests cancellation if signalled, then attempts a
short result fetch. If no matching final result is available, it reports an
unconfirmed outcome with the stream and result errors. It never starts the run
again automatically. Cancellation is sent independently of a quiet stream read.

Fetch the complete log with `barge_machine::fetch_log(&result.log)` from the
same account and parse tool-specific information there, such as test counts.
Collect declared outputs as described under [declared outputs](#declared-outputs).
The client verifies the bytes against the reference's SHA-256 digest. When
local fallback is allowed, fall back only on a confirmed `Infrastructure`
outcome. An unconfirmed result after start is a client error. Treat that as
an unknown execution outcome and avoid repeating the command automatically.

`barge run remote --json [--platform PLATFORM] [--cwd PATH] < request.json`
resolves a remote slot, forwards live output to stderr, prints the result to
stdout, and returns the lease. Ctrl-C requests cancellation. Pass the result's
`log` object as one JSON argument to `barge run log <ref>` to retrieve raw log
bytes. `--cwd PATH` sets or overrides `request.cwd` on `barge run resolve` and
`barge run remote`.

Image runs retain command status outside the transient unit, so collection does
not erase normal results. After successful cleanup, cancellation and budget
expiry keep Barge's selected outcome even when collection removes the unit. An
unexpected transient-unit exit without the helper's command status is an
infrastructure failure.

The machine needs [`barged` installed](../install-barged.md#run-modes) with
runs enabled, a run mode and a writable registered volume. The machine's
operator selects the mode in the daemon's config. The Barge client requires a
paired identity and verifies signed state before source sync, including for
plain runs. Upgrade the daemon first. A tailnet-only deployment can sign with
an existing client key and still requires the tailnet allowlist. Daemons accept
legacy clients under the existing request authorization rules.
Linux native runs default to unit isolation, which hides the pairing state,
control socket and `barged/logs`, mounts `barged/mirrors` read-only, and
Landlock-restricts the run's signals and socket connects (keeping the forwarded
SSH agent and each phase's own pinned Git credential socket reachable). On macOS, and on Linux with
`runs.isolation` explicitly set to
`"none"`, native runs are inside the daemon account's trust boundary and can
pair and approve clients. See [daemon trust and execution limits](machines.md#remote-runs)
for platform-specific authority and the container mount,
credential-exclusion and cleanup contract.

### Request versions

`RunRequest.version` is a number in CLI JSON and on the wire. Omit it or use
`1` for the legacy run environment. Use `2` for generic places and phases.
Rust callers set `barge::run::RunVersion::V2`. Older daemons refuse v2
requests, so upgrade the daemon before using the new version. The start
endpoint and schema stay the same. Version 1 remains available until both
Oxide and Effigy have switched to v2 and their deployed clients no longer
send v1 requests. Its retirement is a separate change.

Version 2 requests also accept `"submodules": "checkout"` (default off;
rejected on v1). When set, `barged` materialises each `160000` gitlink from the
tree's `.gitmodules` into per-URL bare mirrors in `barged/mirrors` before
`prepare`, recursing up to depth `4`. Relative submodule URLs resolve against
`source.repo` when it is a network URL; non-network `source.repo`, missing
commits, depth > 4, or exceeding `runs.max_submodule_bytes` (default `2 GiB`)
fail the run at `Preparing` naming the submodule path and redacted URL. Daemons
that do not advertise `"submodules"` in `run_capabilities` refuse the run rather than
running with empty submodule directories.

### Version 2 places and phases

| Variable | Location and lifetime |
|---|---|
| `BARGE_WORK_DIR` | The synced work tree (checkout root); phases start here unless `cwd` is set |
| `BARGE_SCRATCH_DIR` | A fresh directory removed at the end of the run. `TMPDIR`, `TMP` and `TEMP` point here too |
| `BARGE_CACHE_DIR` | Kept for the repository and slot, subject to the run volume's eviction budget |
| `BARGE_SHARED_CACHE_DIR` | Kept across repositories and slots on this machine, subject to the same budget. Callers coordinate concurrent writes |

These names and the three temporary directory variables are reserved. The run
holds both caches against eviction while it uses them. Podman mounts all four
places at their exported paths and mounts configured `runs.mounts` at their host
paths, read-only by default. The operator provisions tools in the image or on
the host; host runs ignore these mounts. Missing mounts fail the run.

For version 2, `barged` expands the four place variables in caller
`RunRequest.env` values before both `prepare` and `command`. Both `${NAME}` and
`$NAME` forms are supported; an unbraced name expands only when the next
character is not an ASCII letter, digit or underscore. Expansion is single-pass
and does not invoke a shell. Other variables, `argv` and sealed secret values
remain unchanged. Daemons that support this behavior advertise
`"env_places"` in `run_capabilities` from `GET /v1/state?runs=1`.

Callers may put cache-path fallbacks in the client-side
`RunRequest.env_place_defaults` map. After connecting or waking the machine,
`barge-machine` merges those entries into the outgoing v2 `env` only when the
live daemon advertises `"env_places"`; an explicit `RunRequest.env` entry
wins. The defaults are not a separate daemon protocol field, and are omitted
for older daemons. Non-empty defaults are refused on v1 remote runs. Local
native runs ignore them.

An optional `prepare` argv runs at `Preparing` before `Running`, in the same
work tree and with the same places as `command`. Both phases run as native
commands under the configured `runs.isolation` policy, or in separate
containers using the configured image. Output from prepare appears before
command output in the stream and log. Both phases share the execution budget,
which starts after sync. Cancellation stops the active phase. If prepare ends
the run, the result carries its outcome and
`failed_stage: "preparing"`. The command never starts in that case.

Prepare has network access. Set `command_offline: true` to launch the command
with Podman's `--network=none`. This option requires the run to use a Podman
image. Both phases receive the [configured run
environment](../install-barged.md#run-environment-runsenv) and Git URL
rewrites. Callers own tool-specific setup, including cache variables and
preflight commands. The minimal [base run image](../install-barged.md#customizing-the-run-image)
contains no SDKs or package caches; operators layer tools into their own image
or expose host-managed tools through `runs.mounts`. Callers can set cache-path
defaults directly in v2 `RunRequest.env` values,
which `barged` expands for both phases:

- `CARGO_HOME=$BARGE_SHARED_CACHE_DIR/cargo` (and `CARGO_TARGET_DIR=$BARGE_CACHE_DIR/target`)
- `BUN_INSTALL_CACHE_DIR=$BARGE_SHARED_CACHE_DIR/bun`
- `npm_config_cache=$BARGE_SHARED_CACHE_DIR/npm`
- For pnpm's content-addressable store, set both `pnpm_config_store_dir=$BARGE_SHARED_CACHE_DIR/pnpm` (pnpm 11+) and `npm_config_store_dir=$BARGE_SHARED_CACHE_DIR/pnpm` (pnpm 10 and earlier), or pass `--store-dir "$BARGE_SHARED_CACHE_DIR/pnpm"` (pnpm does not read `PNPM_STORE_DIR`). Verify with `pnpm store path`
- `COREPACK_HOME=$BARGE_SHARED_CACHE_DIR/corepack` (so Corepack stores downloaded `pnpm` or `yarn` archives in the shared cache rather than `$HOME`)

See the [migration example](contracts/consumption.md#migrating-remote-runs-to-v2).

### Secrets and Git credential relay

Version 2 remote runs can extend the initiator's own credentials into a single
remote run without storing secrets on the remote machine. `barged` persists a
static X25519 sealing key (`sealing.key`, mode `0600`) in its state directory.
The client verifies the [pinned identity and signed state](machines.md#pairing)
before syncing source, then uses that pinned key to seal named secrets and Git
credentials. Only verified run stream events can trigger credential relay.

**On-demand Git credential relay (primary).** For managed machines, `barge-machine`
enables an on-demand Git credential relay during `prepare` by default, with no
token to create and no caller code required. When a remote Git process asks for
credentials through `barged`'s ephemeral Unix-socket helper (`GIT_CONFIG_*`),
`barged` emits a `git_credential_request` event on the run's live stream. On
`managed` machines, `runs.git_https_rewrite` defaults to `true`, so `barged`
unions the operator's `runs.git_https_rewrite_hosts` with hosts allowed by the
relay policy (default: `source.repo`'s host and `github.com`) and rewrites
`ssh://git@<host>/` and `git@<host>:` to `https://<host>/` in relay-enabled
phases (including submodule materialisation) so SSH-formatted submodules and
dependencies fetch through the HTTPS relay without touching disallowed hosts.
On `workstation` machines, `runs.git_https_rewrite` defaults to `false` when
left unset (unless `runs.git_https_rewrite_hosts` is set), so SSH fetches use
the owner's own keys and `SSH_AUTH_SOCK`; however, when the initiator enables
`git_relay` for that workstation in `run-targets.json` and `runs.git_https_rewrite`
is left unset on `barged`, `barged` still rewrites the relay-enabled hosts in
relay-enabled phases (and leaves other hosts and non-relay phases untouched)
because the relay speaks HTTPS only. Setting `runs.git_https_rewrite: false`
explicitly disables automatic SSH-to-HTTPS rewrites across both operator and
relay hosts. Fetched submodule commits live in shared `barged/mirrors` caches
keyed by normalised URL (matching the trust model of shared source mirrors), so
a cache hit skips both fetching and relay credential requests. The initiating
client checks the request against policy, runs the initiator's own
`git credential fill`, seals the answer to `barged`'s static X25519 key (using
ephemeral X25519 + HKDF-SHA256 + XChaCha20-Poly1305, bound to the run ID,
machine ID, request digest and credential request ID), and posts it to
`POST /v1/runs/<id>/git-credential`. `barged` unseals it into memory, hands it
to that one Git process, and keeps nothing. Nothing leaves the initiator unless
the remote Git process actually asks.

- **Policy.** Allowed hosts default to the host of `source.repo` plus
  `github.com`, in the `prepare` phase only. Operators can override or disable
  the relay per machine in `run-targets.json` (`"git_relay": false`, `true`, or
  `{"hosts": [...], "phases": ["prepare", "command"]}`). On `workstation`
  machines the relay is off by default (the owner's own credentials are already
  present) unless enabled in `run-targets.json`.
- **Repositories.** On an allowed host the initiator answers only for
  repositories the run declares: `source.repo`, and, when the run sets
  `submodules`, the URLs in `.gitmodules` of the run's tree, including nested
  ones where the local checkout holds them. Add any other private dependency
  as `host/path` in `git_relay.repos`, for example
  `"repos": ["github.com/owner/private-crate"]`; `github.com/owner/` covers
  everything under that owner. Otherwise an entry is that one repository and its
  Git LFS endpoint, not paths nested below it. A request that names no path is
  refused. Older
  Barge clients that read the same file disable the relay for an entry with
  `repos` and skip that remote.
- **Disconnect and audit.** If the initiator stream disconnects, pending and new
  relay requests fail fast with no cached credential. Both sides log every relay
  decision (run ID, host, path, allowed or refused; never the value).

**Named secrets (`secrets.json`).** For non-Git secrets (or explicit scoped Git
tokens), the operator places `secrets.json` next to `run-targets.json` in the
initiator's Barge state directory:

```json
{
  "secrets": {
    "npm_token": {
      "source": { "env": "NPM_TOKEN" },
      "machines": ["bazzite"],
      "phases": ["prepare"],
      "present": { "env": "NPM_TOKEN" }
    },
    "signing_key": {
      "source": { "file": "~/.config/barge/signing.key" },
      "machines": ["bazzite"],
      "phases": ["prepare", "command"],
      "present": { "file": "SIGNING_KEY" }
    },
    "praxis_git": {
      "source": { "command": ["gh", "auth", "token"] },
      "machines": ["bazzite"],
      "present": { "git": { "host": "github.com", "paths": ["inflatable-cookie/praxis"] } }
    }
  }
}
```

Policy is default deny. A request (`RunRequest.secrets: ["name", ...]`) only
names secrets; it cannot widen `machines`, `phases` (default `["prepare"]`) or
`present`. Unknown or unauthorised names fail before sync. Sources are
`{"env": NAME}`, `{"file": PATH}` and `{"command": [argv]}` (trimmed stdout,
bounded by a 15-second timeout). Resolved values are sealed together to
`barged`'s static X25519 key bound to the run ID, machine ID and request digest.
`barged` refuses tampered, mismatched-binding, or replayed payloads, decrypts
into memory only (zeroizing values on drop), and presents each secret only in
its granted phases: as a process environment variable (`env`), as a `0600` file
in a `0700` run-private runtime directory (tmpfs when available, bind-mounted
read-only into Podman for that phase only, exposed as `BARGE_SECRET_<NAME>_FILE`,
and overwritten and removed when the phase ends), or through the phase's
ephemeral Git credential helper restricted to the listed host and path prefixes.

**Redaction and threat model.** `barged` replaces exact secret values and their
base64 encodings in streamed output, retained logs and infrastructure error
messages with `[secret:NAME]` (or `[secret:git-relay]` for relayed credentials).
Redaction is best effort and cannot catch transformed encodings. Any secret
granted to a phase is readable by every process in that phase (including
third-party build scripts), which is why secrets default to `prepare` only and
`command` requires explicit policy opt-in.

The relay is no exception. While a relayed phase runs, any process in it can
call the credential helper, not only Git, and can name any declared repository.
The initiator checks the phase, host and repository, but the credential it
releases is whatever its own Git holds, often a token valid for the whole host.
The repository check limits what can be asked for, not what the answer can do.
For untrusted code, set `"git_relay": false` or forward a fine-grained token as
a named `git` secret.

### Version 1 Rust and Cargo integration

Legacy Rust runs use `rustup` in `~/.cargo/bin`. The daemon supplies
`CARGO_TARGET_DIR`, its legacy temporary directory, and
`CARGO_NET_GIT_FETCH_WITH_CLI=true` (so Cargo uses the `git` CLI both when
Git URL rewriting is active and when a workstation uses the owner's SSH keys
and `SSH_AUTH_SOCK`). The
[legacy Podman mounts](machines.md#remote-runs) provide a writable shared Cargo
cache and read-only host toolchains and Cargo configuration when an image is
configured. Operators install and update toolchains on the host.

Version 1 progresses through `Connecting`, `Waking`, `Syncing`, `Toolchain`,
and `Running`. The former `runs.git_credentials` fetch-phase config has been
removed and replaced by version 2's `prepare` phase with the on-demand Git
credential relay or forwarded `git` secrets above. Remove `runs.git_credentials`
from `barged`'s `config.json` when upgrading.

While a run is active the machine does not idle-suspend, because `barged` holds
a logind sleep lock for it, and explicit sleep, restart or shutdown is refused
until the run ends. A run is refused while a power countdown runs, and until
that action has ended: a sleep resumes, or a restart or shutdown fails. A
desktop-owner workstation unit needs no polkit rule for the lock, whereas a
managed service account needs the inhibitor actions in
[the polkit rule](../install-barged.md#5-grant-exactly-the-three-power-actions)
([machines](machines.md#remote-runs)).

## Service runs

Use a service for a development process that should outlive the command that
started it. The start command takes the machine name.

```sh
barge service start bazzite --name app --port http=4173 --ttl 1h -- python3 -m http.server 4173
barge service list bazzite
barge service status bazzite SERVICE_ID
barge service forward bazzite SERVICE_ID
barge service renew bazzite SERVICE_ID --ttl 30m
barge service logs bazzite SERVICE_ID --follow
barge service stop bazzite SERVICE_ID
```

Start syncs the current Git checkout's committed `HEAD` by default.
`--name NAME` sets a DNS-label service name stored on the service and shown in
`status` and `list`; when omitted, it defaults to the checkout directory's name
sanitised to a DNS label. `--request FILE` reads a [version 2 run request](#request-versions) for custom
source, prepare, environment, submodules or secrets. CLI argv replaces the
request's command. `--cwd` and `--image` override the corresponding request
fields. Service execution uses the same places and credential relay.
When the initiating client disconnects, further on-demand Git credentials are
unavailable. The daemon's [run trust and execution limits](machines.md#remote-runs)
also apply to services.

A service occupies its own slot until cleanup completes. Each slot has one
workspace on the run volume. Reusing a slot moves the old workspace to Barge
trash and starts in a fresh directory. The workspaces are subject to the
volume’s normal pruning policy.

The lease starts when the daemon accepts the service, includes startup, and defaults to one hour
subject to the [configured maximum](../install-barged.md#run-modes).
Any trusted client can reset the lease from the time it renews. Expiry, stop,
process exit or daemon shutdown ends the service. A restart cleans up any
remaining service units and containers. On Linux, services take the same
idle-sleep inhibitor as batch runs, regardless of user activity. The linger
begins when the last batch run or service ends.

In managed mode, each declared TCP port is published from the isolated
container network to an ephemeral port on the daemon host's `127.0.0.1`.
In workstation mode, Barge selects loopback ports and sets
`BARGE_PORT_<UPPERCASE_NAME>` for each, plus `PORT` for one declared port.
The host command must bind that port on `127.0.0.1`. Barge publishes addresses
only after each listener belongs to the service process group; a missing or
foreign listener fails startup. Descendants that leave the process group are
not accepted as owners. Linux uses child lists when available and a bounded
process-group scan otherwise. Reparented members can be missed during startup.
Before ending a running service for a missing listener, Barge confirms across
the whole process group; a reparented listener keeps the service running.
Ordinary process snapshots refresh at most every 250 ms per starting service
or tunnel inspection. The fallback can cost up to four process scans per second
per inspection; confirming a missing listener can add an immediate scan. Socket checks
remain current. Each workstation tunnel verifies that the
accepted connection belongs to that group before sending client data. A foreign
listener may observe an empty TCP connection during this check. A timeout or
unavailable inspection closes that connection without sending data; the service
keeps running. If its listener disappears, Barge ends the service. Its status
shows stopping and then finished, with the reason in the run outcome. A port
name starts with an ASCII letter and may contain letters, digits and underscores. Names and
container port numbers must be unique. The start command returns after the
process launches and its addresses are available. A workstation service must
open its declared listeners within 30 seconds after launch. Applications may
still be initializing when the addresses appear.

### Forward a service port

`barge service forward bazzite SERVICE_ID --port http` prints a local URL and
stays in the foreground. Omit `--port` for a service with one port. The client
binds an ephemeral port on `127.0.0.1` by default. Use
`--local 127.0.0.1:8080` for a fixed port.

`barge service start bazzite --port http=4173 --forward -- python3 -m http.server 4173`
starts the service and opens a local listener for every declared port. Each
local connection opens one authenticated tunnel. It carries raw TCP, including
HTTP and WebSocket traffic. See [transport and trust](machines.md#protocol-and-trust).

Once the local listeners bind, the forward connects to a running
[local gateway](gateway.md) host through the production `Client` paths (never
starting or installing one). If a host answers, it registers one TLS route per
forwarded port with `127.0.0.1:<local port>` as the upstream, owning tool
`barge`, owner token equal to the service ID, and a leased claim renewed at half
its TTL:

- `<name>.<machine>.<tld>` for the service's only declared port, or for the port
  named `http` when there are several;
- `<port>.<name>.<machine>.<tld>` for every other port;
- `<tld>` from the host's first configured suffix, normally `test`.

Registered HTTPS URLs are printed alongside the local addresses and included in
the `--json` forward document. Takeover follows the gateway's rules: a refusal
is printed to stderr while forwarding continues on `localhost`. Concurrent
forwards of the same service port and port names that sanitise to the same DNS
label are likewise refused without disturbing existing routes, keeping
forwarding on `localhost`. When no gateway
host answers, only localhost URLs are printed. Pass `--no-names` to disable
gateway registration.

The forward exits with a reason on Ctrl-C or when the service stops,
unregistering its claims before exit (or retaining the route lock and retrying
until removal is confirmed or the lease expires if the gateway host is
unavailable). Ctrl-C
closes the local listeners and their connections. The service keeps its lease.
Add `--renew` to either forwarding command to renew the current lease halfway
through each term while forwarding. The daemon closes every tunnel when the
service stops. Status includes the active tunnel count.

### Status, logs and endpoints

With `--json`, every command prints a versioned document. Log follow emits
one document per chunk. The daemon combines redacted stdout and stderr into a
rolling log of up to 1 MiB in its retained-log area. Tail and follow start
with up to 16 KiB. A follower that falls behind the rolling log resumes from
the oldest available byte. Follow ends when the service stops. Completed logs
use the ordinary run log retention window. The final log digest covers only
the retained bytes.

Use a paired signature or an allowlisted Tailscale identity for these endpoints.

| Method and path | Result |
|---|---|
| `POST /v1/services/start` | Accept a `barge.service-start/1` document with a v2 `run`, optional `name`, optional `ttl_s` and optional `ports`. Returns HTTP 202 and status. |
| `GET /v1/services` | List live services and their capacity. |
| `GET /v1/services/<id>` | Read status, including assigned ports and the outcome after cleanup. |
| `POST /v1/services/<id>/renew` | Reset the lease with a `barge.service-renew/1` document and optional `ttl_s`. |
| `POST /v1/services/<id>/stop` | Request teardown and return status. |
| `GET /v1/services/<id>/logs` | Read the base64-encoded tail. |
| `GET /v1/services/<id>/logs/follow` | Replay the tail and stream new bytes. |
| `GET /v1/services/<id>/ports/<name>/connect` | Upgrade HTTP/1.1 with `Connection: Upgrade` and `Upgrade: barge-tunnel/1`. A successful `101` carries one TCP connection with half-close in both directions. |

Connect has an empty request body. It returns a JSON refusal before upgrading
if runs are disabled (403), the service or port is unknown (404), the service
isn't live or its tunnel limit is reached (409), or the recorded loopback port
can't be reached (502).

Clients that supply Git credentials attach the ordinary run event stream
during startup. Poll service status for allocated addresses. Service status
and capacity are additive in `GET /v1/state?runs=1` as `services` and
`max_services`. Services stay listed through teardown.
Terminal status is in memory and follows the run retention window while the
daemon remains up. Retained log tails remain available across daemon restarts.

## Declared outputs

A remote request can declare files to keep from its work tree. Each entry is
`{"path": "...", "max_bytes": N}`. The path is relative to the work tree and
names a regular file. It may not start with `/`, have an empty, `.` or `..`
part, or end with `/`. The request also sets `outputs_max_bytes`, the cap on all
collected bytes together, which is required when any output is declared. Before
the run starts, `barged` refuses a malformed or repeated path, a missing total,
and a total above `runs.outputs_max_bytes` (default 1 GiB).

Once the command ends, whatever the outcome, `barged` tries every declared
output while the checkout is still held. Each file is opened without following a
symlink, and must be a regular file that resolves inside the work tree. Its bytes
are copied into the run's retained record as they are hashed. Each output has
its own status:

- `collected`, with `bytes` and `sha256`.
- `missing`, when the file is absent or the command never ran.
- `too_large`, when the file is over its own `max_bytes`, or would pass what is
  left of the total. That file and every later one are `too_large`.
- `not_regular`, for a directory, device, FIFO or socket, or a symlink to one
  inside the tree.
- `outside_tree`, when a symlink resolves outside the tree.
- `unreadable`, when the file exists but cannot be read or stored.

No status changes the run's outcome. The result lists one record per declared
output, in declaration order.

Collected outputs are kept beside the run's log and pruned with it, under
`log_retention_s`. They are written to the run's volume and count toward its
budget. `GET /v1/runs/outputs/<id>/<index>` streams one collected output as
`application/octet-stream`, with its recorded size as `Content-Length` and its
digest in `x-barge-output-sha256`. `barge_machine::fetch_output` takes the run's
log reference and an `OutputSelector` (a position, or a declared path). The
`barge run output <ref> <path> <dest>` command wraps it. The bytes go to a
temporary file beside `dest`. A stream that runs past the recorded size or ends
early, or a digest mismatch, fails and removes the temporary file, so nothing
appears at `dest`. A path is resolved through the run result, so it works only
while that result is retained. An index needs only the log reference.

Declared outputs apply to remote runs. `run_local` refuses requests with
declared outputs or an outputs cap; local native work runs in the caller's tree.

## Result record

A `RunResult` ties the outcome to the machine and actual platform, the
repository URL, base commit, optional patch digest, optional `source_mode`
(`bundle`, `seed` or `archive`), optional `image` (the resolved local Podman
reference) and resulting tree ID. Remote results include the daemon's
configured `mode` and any `labels`. Local results and older daemon results
can omit both.
It records the argument vector, optional `cwd`, optional toolchain, start and
finish timestamps in Unix milliseconds, and any wake time in milliseconds. It
points to the log with its digest and location, and can identify a Barge area
and its byte size after the run. It lists one
[output record](#declared-outputs) for each declared output.

Initiators can construct the record directly with machine `"local"`. Outcomes
distinguish a process exit, a signal, an infrastructure failure with its stage,
cancellation, and budget expiry. The initiator interprets the command's output.
