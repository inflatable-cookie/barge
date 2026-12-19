# Consumption

Rust consumers depend on the `barge` library at an exact 40-hex Git commit, not
a branch or tag. For example, substitute a reviewed pushed-main revision:

```toml
barge = { git = "https://github.com/inflatable-cookie/barge", rev = "<40-hex-commit>" }
```

Commit the consumer's lockfile. Offline builds need the locked Git commit and
its locked dependencies seeded in the consumer's Cargo cache in advance. A
missing candidate is an offline failure, not permission to resolve a moving
ref. Tom ruled on 2026-11-24 that there are no release tags during active
development; consumers pin exact commits. Releases remain operator-gated.

## Forward compatibility

A consumer pinned to an older commit reads the same operator and state files a
newer Barge writes. Every one of them is read leniently and written back whole:

- **Readers ignore unknown fields.** A field this build does not know is
  skipped, never refused, so `barge volume add-ram` writing a new `ram` object
  cannot stop a consumer pinned before RAM existed from starting.
- **Volume entries that cannot be parsed or validated are skipped with a warning.**
  Writers preserve those entries verbatim, and refuse a replacement with the same
  name. The registry schema itself remains strict.
- **Writers preserve unknown fields.** Each shared record keeps the fields it
  did not understand and writes them again, so an older writer never drops a
  newer writer's data. That includes the parts of a record: a binding's target,
  its applied value, the identity inside it and what was there before, a
  layout's placement, a machine lease's slot. A record a build replaces rather
  than updates (an `init` that rewrites its workflow block) carries them across
  too. A variant with no fields of its own (an area's `fail` absent policy) has
  nothing to put a field beside: a refinement there is a new policy value, which
  is refused by name like any other value this build does not know.

That covers `volumes.json` (a volume record and its `ram` object), `layout.json`
and the copy each volume carries at `.barge/layout.json`, area records,
`bindings.json`, root markers, pins, activity records, `machines.json`,
`machine-leases.json`, `container-leases/`, `container-profiles.json`,
`run-targets.json` and `secrets.json`. Native code does it with a flattened
extra map (`barge::Extra`). A CLI document that projects stored state (`status`,
`volume list`, `layout show`, `bind list`) carries only the fields its shape
lists, so an operator's own data never appears there; a move or bind plan is the
reviewed state itself and keeps the records as stored. `run-targets.json`, `container-profiles.json`, `secrets.json`, and
`scratch-defaults.json` (which only Barge writes) keep tolerant readers; `extra` maps carry unknown fields forward on write.

Two rules follow for a change that adds to a shared file:

- A new field in a file a pinned consumer reads waits until every consumer pins
  a tolerant commit, or goes in a new file that only the new build reads.
  Consumers become tolerant only at the commit they pin; until then they still
  refuse the file.
- A new **value** of an existing field is a schema change, not an additive one.
  A volume's `availability` or `durability`, an area's absent policy and a RAM
  `source` are never used when this build does not know them, because guessing
  one could mean pruning kept data or using a volume that is not there. Unknown
  volume values cause that entry to be skipped; unknown area policies are refused. A layout
  entry naming a class this build does not know is kept verbatim and not
  placed.

Strict parsing stays where strictness is a safety property:

- `barge.move-plan/2` and `barge.bind-plan/2`. Their own fields are refused when
  unknown, because a plan is applied exactly as it was reviewed. The shared
  records they carry (volume, area, placement, binding, observed state) are read
  leniently like the files they come from.
- A remote target's own fields in `run-targets.json`. The file is read
  leniently, but a target carrying a field this build does not know is skipped
  for placement and reported under `skipped_remote` rather than used: sending
  work to a machine whose declaration cannot be read is not safe. The rest of
  the file stays usable.
- The owner-only credential files: `machine-keys/<name>.key` and the
  paired-client records in it. A field there is key material, not an extension
  point.
- `barged`'s own `config.json`, daemon state and `sealing.key`, and the daemon's
  request and sealed-payload messages. Only `barged` reads them, at the version
  it was installed with, and a mistyped config key must be refused by name.
- The `barge.gateway.import/1` input document, which is an operator's reviewed
  input rather than reader state.
- `maintain.json` (and `maintain/installation.json`), plus `maintain-config.json`
  for straggler-sweep mode, grace period and exclusions, which only Barge itself
  reads and writes. `maintain-config.json` is strictly parsed so a mistyped key
  is refused by name rather than silently disabling exclusions.

Non-Rust consumers use the CLI's `barge.<kind>/<n>` JSON documents. The
document schema name and integer version identify the contract; consumers must
check both and handle unknown versions rather than assuming a compatible
shape. [Architecture](../architecture.md#cli) owns the CLI's verbs and exit
codes.

Move plans are `barge.move-plan/2` documents, printed directly by `barge move
--plan` and supplied unchanged to `barge move --apply --plan`. A version 1 plan
is refused: make a fresh one. A `barge.bind-plan/2` document records the
destination's device and inode as well, so `barge bind apply` refuses a
destination that was replaced since it was reviewed; a version 1 plan is refused
the same way. A plan lists the links at [known link locations](../resources.md#known-link-locations)
that no binding records, and applying it needs `--retarget-unrecorded` while it
lists any. Successful JSON apply output is a `barge.move/1` envelope containing
the plan and doctor report, or the doctor error if that subsequent check fails. The move is already committed in either case.

## Host capacity in Rust

`barge::run::HostCapacity` lets a Rust consumer gate host builds with its own
permits. `try_reserve` must not block. Pass the capacity to
`barge::Barge::run_resolve_with_capacity` or
`barge_machine::run_resolve_with_capacity`; `None` behaves as `run_resolve`.

`Resolution::LocalNative` carries `reservation`. `Some` means Barge reserved the
host for this run: convert it into the consumer's own permit, and dropping it
releases the capacity. `None` means the host was taken without a reservation
(no capacity supplied, `local_only`, `local`, or the wait expired and the host
became the floor). The consumer then admits the run through its own queue, as it
does without capacity.

A free remote slot still wins over the host. A matching `local_allowed` run is
never denied when its wait expires. Its progress names `host` while the host is
what it awaits, or the remote's name while a full remote is.

`barge status --json` keeps `volumes` unchanged and adds `housekeeping`, `machines`, `work` and `network`. Machine observations time out after 800 ms; `unreachable` does not imply asleep. Services are partial when `services_complete` is false. A null lease list or route count means unavailable, not zero. Service forwards are Barge-owned gateway routes; unnamed direct forwards are not discoverable. `status --storage --json` has the same additive document.

## Run targets

Use `Barge::run_targets()` instead of reading `run-targets.json`. It returns
`None` only when the file is absent; a present file with no declarations returns
an empty view. The view includes usable remote targets, skipped remote entries
and their notes, local container targets, and host display availability. The
CLI exposes it as `barge run targets --json` with the `barge.run-targets/1`
schema. For busy remote routing with local fallback, use `barge_machine::run_resolve`
or `barge_machine::run_resolve_with_capacity` and its capacity wait; `run_preview`
is for display only. Consumers must still stop work and return machine leases;
placement reclaims definitively ended leases whose holds are released.

## Success documents

A success document is `{"schema": "...", "data": {...}}` on **stdout**. Every
field below is written as `name: type`, and a type is one of:

- `string`, `int`, `bool`, `float`, `null` — one JSON kind;
- `[T]` — an array whose every element is a `T`;
- `{a: T, b?: T, *: T}` — an object with those fields (`b?` may be absent) or,
  with `*`, any number of keys whose values are a `T`;
- `A|B` — either shape, which is how a variant is written;
- `T?` — a `T` or `null`;
- a shape name from [Shapes](#shapes).

`crates/barge-cli/tests/contract.rs` parses this table, this grammar and the
Shapes table, and holds every command's real document to them, nested objects
included, so the doc and the output cannot drift. It also refuses one field
name carrying two shapes in the `data` level, except `machines` in the additive
status overview; the existing machine-list array keeps its established shape.

| Schema | `data` fields | Commands |
| --- | --- | --- |
| `barge.status/1` | `volumes: [volume-status], usage: overview-usage, housekeeping: housekeeping-status, scratch_defaults: scratch-defaults?, skill_state: string?, machines: overview-machines, work: overview-work, network: overview-network` | status |
| `barge.usage/1` | `breakdown: [cached-volume-usage]` | usage |
| `barge.version/1` | `version: string, commit: string` | --version |
| `barge.volume-registered/1` | `volume: volume-spec`, `state: volume-state`, `root_path?: string` (RAM only) | volume add, volume add-ram |
| `barge.volume-removed/1` | `volume_name: string`, `ejected: bool`, `forgotten_areas: [string]` | volume remove |
| `barge.volume-ejected/1` | `volume_name: string` | volume eject |
| `barge.volume-list/1` | `volumes: [volume-status]` | volume list |
| `barge.volume/1` | `volume: volume-spec`, `state: volume-state`, `free_bytes: int?` | volume status |
| `barge.area-declared/1` | `area: area-status` | area add |
| `barge.areas/1` | `areas: [area-status]` | area list |
| `barge.roots/1` | `area_key: string`, `bytes_included: bool`, `roots: [listed-root]`, `stragglers: [straggler]` | root list |
| `barge.root-action/1` | `area_key: string`, `id: string`, `action: string` | root pin, root unpin |
| `barge.root-evicted/1` | `action: string`, `eviction: eviction` | root evict, scratch done |
| `barge.prune/1` | `prune: prune-report` | prune |
| `barge.scratch/1` | `area_key: string`, `root: root`, `volume_name: string` | scratch new |
| `barge.scratch-defaults/1` | `defaults: scratch-defaults` | scratch defaults |
| `barge.skill/1` | `operation: string`, `action: string`, `dry_run: bool`, `skill_dir: string`, `claude_link: string`, `version: string` | skill install, skill uninstall |
| `barge.skill-check/1` | `skill_state: string?`, `skill_dir: string`, `claude_link: string`, `version: string`, `installed_version: string?`, `reason: string?` | skill install --check |
| `barge.sweep/1` | `sweep: sweep-report` | scratch sweep |
| `barge.maintain/1` | `maintain: maintain-report` | maintain |
| `barge.maintain.setup/1` | `operation: string`, `dry_run: bool`, `steps: [string]` | maintain install, maintain uninstall |
| `barge.layout-show/1` | `layout: layout`, `disagreements: [string]` | layout show |
| `barge.layout-updated/1` | `layout: layout` | layout set |
| `barge.path/1` | `path: string`, `fallback: bool` | path |
| `barge.survey/1` | `volume_name: string`, `items: [survey-item]` | survey |
| `barge.binding-list/1` | `bindings: [binding-record]` | bind list |
| `barge.bind-plan/2` | `plan: link-plan` | bind plan |
| `barge.binding/1` | `action: string`, `binding: binding-record`, `previous_identity?: entry-identity?` | bind apply, bind adopt, bind undo |
| `barge.move/1` | `report: move-report` | move apply |
| `barge.doctor/1` | `ok: bool`, `volume_reports: [volume-report]`, `binding_reports: [binding-report]`, `misplaced_areas: [misplaced-area]`, `straggler_areas: [area-stragglers]`, `unscanned_areas: [unscanned-area]` | doctor |
| `barge.init/1` | `retired: bool`, `notice: string`, `path: string`, `removed_file: bool`, `removed_exclude: bool`, `removed_binding: bool`, `stale: bool`, `warnings: [string]` | init, init --remove |
| `barge.init-check/1` | `path: string`, `stale: bool`, `local_file_present: bool`, `exclude_present: bool`, `binding_present: bool`, `committed_pointer_present: bool`, `warnings: [string]` | init --check |
| `barge.machine-discover/1` | `discovered: [discovered-machine]` | machine discover |
| `barge.machine/1` | `machine: machine` | machine add |
| `barge.machine-list/1` | `machines: [machine]` | machine list |
| `barge.machine-removed/1` | `removed: machine` | machine remove |
| `barge.machine-stop/1` | `machine_name: string` | machine stop |
| `barge.machine-wake/2` | `machine_name: string`, `method: string`, `destination: string?`, `bytes_sent: int?` | machine wake; destination and bytes are null for a configured command |
| `barge.machine-paired/1` | `machine_name: string`, `client_id: string` | machine pair |
| `barge.machine-pair-decision/1` | `machine_name: string`, `request_id: string`, `decision: string` | machine approve, machine deny |
| `barge.machine-unpaired/1` | `machine_name: string` | machine unpair |
| `barge.machine-clients/1` | `machine_name: string`, `clients: [paired-client]` | machine clients |
| `barge.machine-client-revoked/1` | `machine_name: string`, `client_id: string` | machine revoke |
| `barge.machine-status/1` | `machine_name: string`, `mode: string`, `machine_state: machine-state`, `wake_command: [string]?`, `wake_timeout_s: int?` | machine status; wake fields are null when no override is configured |
| `barge.machine-presence/1` | `machine_name: string`, `until_unix_ms: int?` | expiry after `presence active` or `presence allow-runs`, null after `presence auto` |
| `barge.machine-held/1` | `machine_id: string`, `reason: string?` | machine hold |
| `barge.machine-released/1` | `machine_id: string` | machine release |
| `barge.machine-power/1` | `machine_name: string`, `action: string`, `deadline_unix_ms: int` | machine sleep, restart, shutdown |
| `barge.machine-cancel/1` | `machine_name: string`, `cancelled: bool` | machine cancel |
| `barge.container-status/1` | `leases: [container-lease-status]` | container status |
| `barge.container-return/1` | `id: string` | container release |
| `barge.run-resolution/1` | `resolution: run-resolution` | run resolve |
| `barge.run-result/1` | `result: run-result` | run remote |
| `barge.run-return/1` | `id: string` | run return |
| `barge.run-status/1` | `machine_leases: [machine-lease-status]`, `machine_holds: [machine-hold]` | run status |
| `barge.run-targets/1` | `targets: run-targets-view?` | run targets; null when the file is absent |
| `barge.run-output/1` | `path: string`, `dest: string`, `bytes: int`, `sha256: string` | run output |
| `barge.service-forward/1` | `service: string`, `forwards: [forwarded-port]` | service forward, service start --forward |

Service forwarding writes its document to stdout once all listeners bind
and any gateway registration attempts finish.
The document describes the listeners for the lifetime of the process. A
connection failure affects that TCP connection. A terminal error is reported
on stderr and ends the forward with a nonzero exit.

Survey items use `bytes: null` by default. The CLI measures non-system items
only when `barge survey <volume> --bytes` is requested; that walks every
non-system item and can take minutes on a large drive. System items always
have `bytes: null`.

## Run documents

`barge run resolve` and `barge run remote` read a bare request object from stdin. The fields are
`platform`, `needs`, optional `image`, `source`, `command`, optional `cwd`, `env`, `budget`, `fallback`, optional
`container_project`, `owner`, and the optional `outputs` and `outputs_max_bytes`.

- `platform` is a platform string such as `"linux-x86_64"`, `"linux-any"`,
  `"any-arm64"`, `"arm64"` (any OS with that architecture), `"host"`, `"any"`
  or `"local"`. It can also be
  `{"exact":{"os":"linux","arch":"aarch64"}}`, `{"os":"linux"}` (any
  architecture) or `{"arch":"aarch64"}` (any OS). Omitted means `"local"`. The
  [platform strings](../runs.md#platform-strings) section defines the grammar.
  A string may carry need suffixes, such as `"any+display"` or
  `"linux-any+cores=8+label=oxide"`; capability needs merge into `needs`,
  while `+remote` sets `fallback` to `remote_only`.
  `barge run resolve` and `barge run remote` also take `--platform <string>`,
  which replaces this field and merges its needs the same way.
- `image` selects a [named run image profile](../runs.md#named-run-images) for
  either remote run version. A `+image=<name>` suffix sets this field, including
  on a `--platform` override. A platform override without the suffix keeps the
  current profile. Serializing a request writes the profile as a top-level
  `image` field and omits it when unset.

  Daemons with runs enabled advertise `"images"` in `run_capabilities`
  and sorted configured names in `run_images` on `GET /v1/state?runs=1`.
  `run_images` is additive and omitted when empty. `POST /v1/runs/start`
  carries the requested profile as `image` and omits the field when unset
  for compatibility with older daemons. An unknown profile returns HTTP 409
  with error code `refused`.
- `needs` can include `min_cores`, `min_memory_bytes`, `gpu`,
  `min_vram_bytes`, `display` and `labels` (an array of strings). Omitted
  minimums, false booleans and an empty label list add no requirements.
  An omitted `needs` is equivalent to `{}`.
- `source` has string fields `repo` (URL), `base` (commit), and `tree`
  (expected tree ID). The optional `bundle`, `archive`, and `patch` are
  initiator-local path strings (supply at most one of `bundle` and `archive`).
- `command` is an array of argument strings. Optional `cwd` is a relative path
  with `/` separators inside the checkout (no leading `/`, empty parts, `.`,
  `..`, NUL bytes, or `.git`, up to 4096 bytes; `.` and `""` normalise to
  unset). `barge run resolve` and `barge run remote` also take `--cwd <path>`
  to set or override `cwd`. `env` maps names to string
  values and defaults to `{}`. Optional `env_place_defaults` is a separate
  map of version 2 remote defaults. `barge-machine` merges it into the outgoing
  environment only after connecting to a daemon that advertises `env_places`;
  explicit `env` values win, and older daemons receive no defaults. Non-empty
  defaults require version 2. Local native runs ignore this field. `budget`
  is an object with integer `secs` and `nanos`.
- For [remote execution](../runs.md#request-versions), `version` is `1`
  by default. Version `2` accepts an optional `prepare` argv,
  `command_offline` (default `false`), `submodules` (`"checkout"`, default
  off), and `secrets` (an array of secret names resolved from the initiator's
  `secrets.json`, default `[]`, alongside automatic HTTPS relay rewrites for
  allowed SSH hosts). Local execution remains the caller's responsibility.
- On-demand Git credential relay needs no caller code or request flag:
  `barge_machine::run_remote` answers relay requests inside its streaming loop
  according to the operator's `run-targets.json` policy. Consumers such as Oxide
  get it by updating their `barge` pin and sending version `2` requests.
- `fallback` is `"local_allowed"`, `"remote_only"` or `"local_only"`.
  `local_only` skips remote placement; display requests consider only the host.
  `+remote` excludes the host and local containers. Native GPU work requires
  a `host.gpu` declaration, with sufficient `host.vram_gib` for VRAM needs.
- `container_project`, when supplied, names the project to use for local
  container placement. It adopts the same reservation when profile, project
  and live owner match; another owner cannot adopt it. Omit it to use a generated
  project name. `owner` has the
  [container-owner shape](#shapes).
- `outputs` is an array of `{"path": string, "max_bytes": int}` objects, which
  default to none. `outputs_max_bytes` is the integer cap on all collected
  bytes, required when `outputs` is not empty. Both apply to remote runs. A
  malformed path, a missing cap, or a cap over the daemon's limit is refused
  before the run starts. See [declared outputs](../runs.md#declared-outputs).
  A record's `status` is `collected`, `missing`, `too_large`, `not_regular`,
  `outside_tree` or `unreadable`. Only a `collected` record has `bytes` and
  `sha256`.

The preview uses `kind: "remote"` with `machine`, `kind: "local_native"`,
`kind: "local_display"`, `kind: "local_container"` with `profile`, or `kind: "denied"` with `reason`.
Every resolution carries a short human-readable `why` string and optional per-candidate notes in `candidates`.
Denial is a successful preview. Its reason has a `kind` of
`"no_matching_platform"`, `"unmet_capability"`, `"fallback_forbidden"`,
`"machines_full"`, `"machines_held"`, or `"machines_filtered"` (with `detail` naming the active filter). The library's leased resolution can
also report `"profile_full"` with `profile`, `max`, and `active`. Display
denials use `"no_display_available"` with `detail` equal to `"host_locked"`,
`"host_busy"`, or `"no_display_target"`.

In run status, `slot` starts at zero. `cwd` is included when set on the
request. A lease's `ended` is `"owner_ended"`,
`"hold_released"`, or null when an ending has not been established. A hold's
`reason` is null when omitted. The host display reservation uses machine `"host display"`, slot 0. Other machine identifiers match the strings in
[`run-targets.json`](../runs.md#targets).

Initiators store the [result record](../runs.md#result-record) as a bare object
with `machine`, `platform` (an `os` and `arch` object), `repo`, `base`,
`patch_digest`, `tree`, `toolchain`, `command`, optional `cwd`, `started_ms`, `finished_ms`,
`waking_ms`, `outcome`, `log` (`digest` and `location`), `area` (`id` and
`bytes`), `outputs` (one [output record](#shapes) for each declared output),
and optional `source_mode` (`"bundle"`, `"seed"` or `"archive"`), `image`,
`mode` (`"managed"` or `"workstation"`) and `labels` (an array of strings).
`patch_digest`, `toolchain`, `waking_ms`, and `area` are nullable. `outputs` is
present only when the request declared some, and `source_mode` is present once
a remote source mode is selected.
The outcome object has a `kind` of `"exited"` with `code`, `"signalled"`
with `signal`, `"infrastructure"` with `stage` and `reason`, `"cancelled"`,
or `"budget_expired"`. The infrastructure stage is `"connecting"`,
`"waking"`, `"syncing"`, `"toolchain"`, `"fetching"`, `"preparing"`, or
`"running"`. The optional `failed_stage` is `"preparing"` when the prepare
phase ended the run. Read `outcome` for that phase's exit status, signal, or
other outcome.

`run remote` returns the result envelope for any confirmed outcome, including
a nonzero command exit. Its retrievable log locations have the form
`barge://<machine>/v1/runs/logs/<id>`. A client failure before it starts a
remote run leaves both log fields empty. `run log` takes the JSON `log` object
as one argument and writes raw bytes to stdout.

`run output <ref> <path> <dest>` takes the same `log` object and the declared
path. It writes the collected bytes to `dest` only once they match the recorded
size and digest, and returns a `barge.run-output/1` document with the `path`,
`dest`, `bytes` and `sha256` of the file it wrote. A failed fetch leaves no file
at `dest`.

### Migrating remote runs to v2

Upgrade `barged` first, then set `"version": 2` in requests. Provision tools in
the run image or on the host. Put preflight and dependency fetching in
`prepare` and read `failed_stage` alongside the outcome. Map
[Barge's places](../runs.md#version-2-places-and-phases) to your tools in both
phases.

For Cargo, set `CARGO_TARGET_DIR=$BARGE_CACHE_DIR/target` and
`CARGO_HOME=$BARGE_SHARED_CACHE_DIR/cargo` directly in the `env` map, then use
`["cargo","fetch","--locked"]` as the prepare argv. Version 2 expands the
four reserved place variables in `RunRequest.env` values before both phases;
version 1 leaves them literal. See [Version 2 places and
phases](../runs.md#version-2-places-and-phases) for the supported names and
syntax. A `sh -c` launcher is needed only when a phase needs shell behavior or
expansion of variables other than those four place variables. Set
`CARGO_NET_GIT_FETCH_WITH_CLI=true` when Cargo should use Barge's Git URL
rewrite and [Git credential relay](../runs.md#secrets-and-git-credential-relay),
or a workstation's SSH keys and agent, via the Git CLI. `runs.git_credentials` has been removed from `barged`: remove
that block from `config.json` and rely on the on-demand Git credential relay (or
named secrets in `secrets.json`) in version 2's `prepare` phase instead.

## Error documents

A failing command writes `{"schema": "barge.error/1", "error": {"kind": "...",
"message": "..."}}` to **stderr** in `--json` mode. Some commands also report
completed work or a plan on stdout. See [gateway documents](#gateway-documents)
for those cases. Human mode prints a plain error to stderr. `kind` is one of `refused`, `not_found`, `usage`, `io`, `unknown_state`,
`unsupported`. [Architecture](../architecture.md#cli) owns the exit codes each
kind maps to. `--json` may appear anywhere before `--` and selects the
document form. `--help` (or `-h`) before `--` prints the deepest matching
command's usage, or the top-level usage when nothing matches, and exits 0
without running anything. `env`, `run log` and `gateway start` refuse `--json`. A move or bind plan is read from a file
or from standard input (`-`). Input that cannot be read is `usage`.

## Shapes

| Shape | Fields |
| --- | --- |
| `volume-spec` | `name: string`, `uuid: string`, `mount: string`, `root_dir: string`, `availability: string`, `durability: string`, `reserve_bytes: int`, `floor_bytes: int`, `ram?: ram-spec` |
| `ram-spec` | `size_bytes: int`, `source: string` |
| `volume-state` | `state: string`, `registered?: string`, `found?: string` |
| `overview-usage` | `volumes: [cached-volume-usage]`, `error: string?` |
| `cached-volume-usage` | `name: string`, `measurement: usage-measurement?` |
| `usage-measurement` | `used_bytes: int`, `free_bytes: int`, `measured_at: int`, `entries: [usage-entry]`, `progress: usage-progress?` |
| `usage-entry` | `path: string`, `kind: string`, `bytes: int`, `files: int`, `newest_mtime: int`, `measured_at: int`, `complete: bool`, `stale: bool`, `cleanup_candidate: bool` |
| `usage-progress` | `visited: int`, `pending: [string]` |
| `overview-machines` | `entries: [overview-machine]`, `error: string?` |
| `overview-machine` | `name: string`, `state: string`, `pending: pending?` |
| `overview-work` | `run_leases: [machine-lease-status]?`, `run_error: string?`, `container_leases: [container-lease-status]?`, `container_error: string?`, `services: [overview-service]`, `services_complete: bool` |
| `overview-service` | `machine: string`, `id: string`, `name: string?`, `phase: string`, `active_tunnels: int?` |
| `overview-network` | `gateway: string`, `route_count: int?`, `service_forwards: [overview-forward]?`, `error: string?` |
| `overview-forward` | `name: string`, `service_id: string` |
| `volume-status` | `name: string`, `uuid: string`, `mount: string`, `root_dir: string`, `availability: string`, `durability: string`, `reserve_bytes: int`, `floor_bytes: int`, `ram?: ram-spec`, `state: volume-state`, `free_bytes: int?`, `areas: [area-status]` |
| `area-status` | `namespace: string`, `name: string`, `volume: string`, `folder: string`, `absent: absent`, `soft_cap_bytes?: int`, `counts_toward_reserve: bool`, `location?: string`, `fallback: bool`, `roots: int`, `bytes: int`, `bytes_approximate: bool`, `unmeasured_roots: int`, `stragglers: int`, `unavailable?: string`, `displaced_at?: string` |
| `absent` | `kind: string`, `path?: string` |
| `root` | `id: string`, `label: string`, `path: string`, `folder: string`, `created_unix_ms: int`, `expires_unix_ms?: int` |
| `listed-root` | `id: string`, `label: string`, `path: string`, `created_unix_ms: int`, `last_used_unix_ms: int`, `expires_unix_ms?: int`, `held: bool`, `pinned: bool`, `bytes: int`, `bytes_approximate: bool`, `on_volume: bool` |
| `straggler` | `path: string`, `reason: string` |
| `area-stragglers` | `area: string`, `count: int`, `examples: [straggler]` (up to five; not counted as doctor problems) |
| `unscanned-area` | `area: string`, `reason: string` (counted as a doctor problem) |
| `eviction` | `area: string`, `id: string`, `label: string`, `path: string`, `trash_path: string`, `bytes: int`, `bytes_approximate: bool`, `deleted: bool`, `kept_reason?: string` |
| `prune-report` | `volume: string`, `dry_run: bool`, `free_before_bytes: int`, `free_after_bytes: int`, `freed_bytes: int`, `reserve_bytes: int`, `target_bytes: int`, `floor_bytes: int`, `evicted: [evicted-root]`, `kept: [kept-root]`, `swept: [swept-root]`, `trash_kept: [skipped-root]` |
| `evicted-root` | `area: string`, `id: string`, `label: string`, `path: string`, `bytes: int`, `bytes_approximate: bool`, `reason: string` |
| `kept-root` | `area: string`, `id: string`, `label: string`, `bytes: int`, `bytes_approximate: bool`, `reason: string`, `detail?: string` |
| `swept-root` | `path: string`, `bytes: int` |
| `skipped-root` | `path: string`, `reason: string` |
| `sweep-report` | `deleted: [swept-root]`, `kept: [skipped-root]` |
| `maintain-report` | `dry_run: bool`, `started_unix_ms: int`, `finished_unix_ms: int`, `reclaimed_bytes: int`, `reclaimed_entries: int`, `kept_entries: int`, `complete: bool`, `resumed: bool`, `entry_error?: string`, `deleted: [swept-root]`, `preview_trash_paths?: [string]`, `kept: [skipped-root]`, `straggler_mode?: string`, `stragglers?: [straggler-candidate]`, `straggler_scan_incomplete: bool`, `straggler_decisions: [straggler-decision]`, `excluded?: [excluded-straggler]`, `skill_refreshed: bool` |
| `scratch-defaults` | `configured: bool`, `volume?: string`, `fallback?: string`, `ttl_s: int` |
| `straggler-candidate` | `path: string`, `bytes: int`, `bytes_approximate: bool`, `age_s: int`, `action: string`, `inspection: string` |
| `straggler-decision` | `path: string`, `inspection: string`, `disposition: string` |
| `excluded-straggler` | `path: string`, `rule: string` |
| `maintain-run` | `started_unix_ms: int`, `finished_unix_ms: int`, `reclaimed_bytes: int`, `reclaimed_entries: int`, `kept_entries: int`, `complete: bool`, `usage_duration_ms?: int`, `usage_skipped?: bool`, `error?: string`, `budget_exceeded?: bool`, `straggler_mode?: string`, `straggler_count?: int`, `straggler_bytes?: int`, `straggler_bytes_approximate?: bool`, `straggler_pending_count?: int`, `straggler_scan_incomplete?: bool`, `stragglers_excluded?: int` |
| `housekeeping-status` | `last_run: maintain-run?`, `error: string?`, `scheduled_budget_s: int?` |
| `layout` | `schema: string`, `classes: {*: placement}` |
| `placement` | `volume: string`, `path: string`, `absent?: absent` |
| `survey-item` | `path: string`, `classification: string`, `bytes: int?`, `bytes_approximate: bool` |
| `binding-record` | `consumer: string`, `class: string`, `kind: string`, `target: binding-target`, `applied: applied`, `prior: prior` |
| `binding-target` | `kind: string`, `path?: string`, `volume?: recorded-volume`, `repository?: string`, `project?: string` |
| `recorded-volume` | `state: string`, `uuid?: string` |
| `applied` | `value: string`, `at_unix_ms: int`, `identity?: entry-identity` |
| `prior` | `state: string`, `destination?: string`, `path?: string`, `entry?: string` |
| `link-plan` | `consumer: string`, `class: string`, `link: string`, `before: observed`, `after: observed`, `destination_identity: entry-identity`, `replace: bool` |
| `entry-identity` | `dev: int`, `ino: int` |
| `observed` | `state: string`, `destination?: string`, `dev?: int`, `ino?: int` |
| `volume-report` | `name: string`, `mount: string`, `state: volume-state`, `layout: layout-report?`, `owners_enforced: bool?` |
| `layout-report` | `agrees: bool`, `classes: [class-folder]`, `unknown: [string]` |
| `class-folder` | `class: string`, `path: string`, `exists: bool` |
| `binding-report` | `consumer: string`, `class: string`, `kind: string`, `path: string`, `state: string`, `observed?: string?`, `expected?: string`, `reason?: string`, `expected_identity?: entry-identity`, `observed_identity?: entry-identity`, `expected_volume?: string`, `observed_volume?: string` |
| `misplaced-area` | `area: string`, `recorded: string`, `found: string` |
| `doctor-report` | `ok: bool`, `volume_reports: [volume-report]`, `binding_reports: [binding-report]`, `misplaced_areas: [misplaced-area]`, `straggler_areas: [area-stragglers]`, `unscanned_areas: [unscanned-area]` |
| `move-report` | `plan: move-plan`, `doctor: doctor-report?`, `doctor_error: string?` |
| `move-plan` | `schema: string`, `volume: string`, `volume_spec: volume-spec`, `class: string`, `source: string`, `source_identity: move-identity`, `destination: string`, `destination_parent_identity: move-identity`, `create_directory?: string`, `bindings: [move-binding]`, `unrecorded_links: [unrecorded-link]`, `layout: move-layout?`, `areas: [move-area]`, `consumers: [string]`, `manual_steps: [string]` |
| `move-identity` | `dev: int`, `ino: int` |
| `move-binding` | `record: binding-record`, `before: observed`, `after: string`, `link_after: string` |
| `unrecorded-link` | `location: string`, `link: string`, `before: string`, `after: string`, `consumer: string`, `adopt: string` |
| `move-layout` | `class: string`, `before: placement`, `after: placement` |
| `move-area` | `before: area-record`, `after: area-record` |
| `area-record` | `schema: string`, `namespace: string`, `name: string`, `volume: string`, `folder?: string`, `absent: absent`, `soft_cap_bytes?: int`, `counts_toward_reserve: bool` |
| `machine` | `id?: string`, `daemon_pin?: {machine_id: string, sealing_public_key: string, pinned_tofu: bool}`, `name: string`, `hostname: string`, `tailscale_name: string?`, `mac: string?`, `broadcast: string`, `port: int`, `daemon_port: int`, `last_path?: string`, `wake_command?: [string]`, `wake_timeout_s?: int`, `stop_command?: [string]`, `idle_stop_s?: int` |
| `discovered-machine` | `id: string`, `name: string`, `mode: string`, `protocol_version: string`, `address: string`, `port: int`, `registered_as: string?` |
| `paired-client` | `id: string`, `name: string`, `paired_at_unix_ms: int` |
| `machine-state` | `schema: string`, `power: string`, `observed_at_unix_ms: int`, `pending?: pending`, `machine_id: string`, `mac?: string`, `broadcast?: string`, `lan_endpoint?: string`, `tailscale_name?: string`, `tailscale_ip?: string`, `load?: machine-load`, `run_image?: {reference: string, id?: string}`, `mode?: string`, `labels?: [string]`, `power_supported?: bool`, `active_runs?: int`, `sealing_public_key?: string`, `run_capabilities?: [string]`, `run_images?: [string]`, `native_isolation?: {ready: bool, reason?: string}`, `max_services?: int`, `services?: [service-status]`, `keep_awake_until_unix_ms?: int` (opt-in with `?power=1`) |
| `service-status` | `schema: string`, `id: string`, `name?: string`, `phase: string`, `lease_until_unix_ms: int`, `lease_ttl_s?: int`, `lease_remaining_ms?: int`, `ports: [service-binding]`, `active_tunnels?: int`, `lease_expired?: bool`, `outcome?: run-outcome` |
| `service-binding` | `name: string`, `port: int`, `address?: string` |
| `forwarded-port` | `port: string` (declared name), `local_address: string` (`127.0.0.1:PORT`), `url?: string` |
| `machine-load` | `mem_available_bytes?: int`, `mem_total_bytes?: int`, `mem_pressure?: float`, `load_per_core?: float`, `user_active?: bool`, `user_active_source?: string`, `user_active_via?: string`, `presence_source?: string`, `presence_hold?: {until_unix_ms: int, reason: string, client: string}`, `presence_override?: bool`, `presence_override_expires_at_unix_ms?: int` |
| `pending` | `action: string`, `deadline_unix_ms: int` |
| `container-lease-status` | `id: string`, `profile: string`, `project: string`, `owner: container-owner`, `class: string`, `ended: container-ending?`, `liveness: string`, `undetermined_reason?: string`, `held: bool`, `revision: int` |
| `container-owner` | `worktree?: string`, `checkout?: string` |
| `container-ending` | `reason: string`, `remove_volumes: bool` |
| `machine-lease-status` | `id: string`, `machine: string`, `slot: int`, `repo: string`, `owner: container-owner`, `cwd?: string`, `ended: string?` |
| `machine-hold` | `machine: string`, `reason: string?` |
| `run-resolution` | `kind: string`, `machine?: string`, `profile?: string`, `reason?: run-denial`, `why: string`, `candidates?: [run-candidate]` |
| `run-candidate` | `target: string`, `status: string`, `note: string` |
| `run-denial` | `kind: string`, `detail?: string` |
| `run-result` | `machine: string`, `platform: {os: string, arch: string}`, `repo: string`, `base: string`, `patch_digest: string?`, `tree: string`, `toolchain: string?`, `command: [string]`, `cwd?: string`, `started_ms: int`, `finished_ms: int`, `waking_ms: int?`, `outcome: run-outcome`, `failed_stage?: string`, `log: {digest: string, location: string}`, `area: run-area?`, `outputs?: [run-output-record]`, `source_mode?: string`, `image?: string`, `mode?: string`, `labels?: [string]` |
| `run-output-record` | `path: string`, `status: string`, `bytes?: int`, `sha256?: string` |
| `run-outcome` | `kind: string`, `code?: int`, `signal?: int`, `stage?: string`, `reason?: string` |
| `run-area` | `id: string`, `bytes: int` |
| `run-targets-view` | `remote: [remote-run-target]`, `skipped_remote: [skipped-remote-target]`, `local_container: [local-container-target]`, `host_display: bool` |
| `remote-run-target` | `machine: string`, `platform: string`, `max: int`, `display_only: bool`, `capabilities: run-target-capabilities`, `git_relay_enabled?: bool` |
| `run-target-capabilities` | `cores: int`, `memory_gib: int`, `gpu: bool`, `vram_gib: int`, `display: bool` |
| `skipped-remote-target` | `machine: string`, `note: string` |
| `local-container-target` | `name: string`, `platforms: [string]` |

`active_runs` counts active batch runs and services. The
`active_runs`, `max_services`, `services` and `native_isolation` state fields
are available with `?runs=1`. See [service runs](../runs.md#service-runs) for
their lifecycle.
`active_tunnels` counts connections holding a slot, including handshakes.
`lease_ttl_s` is the current lease's granted duration and
`lease_remaining_ms` is its remaining time on the daemon's monotonic clock.
Older daemons can omit these fields.

`doctor`, `init --check`, and `skill install --check` can exit 1 while emitting their success document when they detect drift or missing/stale skill state.

A container owner carries `checkout` (an absolute path) or, in legacy records,
`worktree` (a legacy lease ID). Lease class is `worker` or `interactive`.
An ending has reason `owner_ended` or `hold_released`. A lease's `liveness` is
`live`, `ended` or `undetermined`; an undetermined lease has `ended` null and
carries `undetermined_reason`. See the [container
lifecycle](../containers.md#lifecycle).

## Gateway documents

The local gateway CLI uses the same success envelope. Status and route
commands serialize the gateway library's public `Status` and `RouteEntry`
types, respectively. A TCP-only route has a null `upstream` field.

- `barge.gateway.status/1` has a `status` object for the gateway host.
- `barge.gateway.routes/1` has a `routes` array of active entries.
- `barge.gateway.import/1` has a `dry_run` boolean and a `results` array.
  Each result has a `name` and a `status` of `validated`, `registered`,
  `skipped`, or `failed`. A registered result includes an `entry` object,
  a skipped result has a `warning` string, and a failed result has an
  `error` string. For the input document, see the
  [import schema](../gateway.md#import-schema).
- `barge.gateway.register/1` has a `route` object for the published entry.
- `barge.gateway.unregister/1` has a `name` string and a `removed` boolean.
- `barge.gateway.stop/1` has a `stopped` boolean for an accepted shutdown.
- `barge.gateway.setup/1` has an `operation` string (`install` or `uninstall`),
  a `dry_run` boolean, and a `steps` string array in execution order.

Import emits its results even when some registrations fail. A blocked install
dry run emits its setup plan. In both cases stdout has the gateway document,
stderr has the error document, and the command exits nonzero.

Area status does not search for displaced areas; `displaced_at` is reserved for compatibility. Doctor reports discovered displacements. Area status `bytes` sums recorded sizes only; `bytes_approximate` is true when `unmeasured_roots` counts roots omitted from that sum. Recorded sizes can be stale between hold releases.
