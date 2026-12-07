# Vision

Barge moves heavy, rebuildable developer data off the internal drive onto a
dedicated external volume, and keeps it there safely. Build output, caches,
scratch and similar bulk data stop churning the internal SSD. Tools that would
each reinvent drive handling link Barge's library or call its CLI instead.

## What it does

- **Registers volumes.** A volume is identified by its UUID at its mount and
  declares its availability (permanent or ephemeral). Durability belongs to
  resource classes; see [resources](resources.md#resource-classes).
- **Gives consumers areas.** A consumer such as Oxide declares an area on a
  volume. Barge creates owned roots there, tracks holds and pins, and prunes
  whole idle roots when space runs low. What lives inside a root is the
  consumer's business.
- **Falls back deliberately.** When a volume is absent, each area either fails
  clearly or uses a declared internal fallback, visibly. It never silently moves
  bulk writes back onto the internal drive.
- **Keeps space by pruning.** The reserve triggers pruning of the oldest idle
  roots; only a hard floor stops work.
- **Hands out scratch.** Per-project scratch roots with expiry, so test runs
  never scatter folders across a drive root or a home folder.
- **Shows where writes go.** Status reports what lives where and how much space
  each area uses.
- **Provisions and leases VMs and containers.** Local Colima and Tart, and
  remote machines through `barged`, give tools such as Effigy resources on
  which to execute work.

## Who uses it

- **Oxide**, by linking the library. An operator who installs only Oxide gets
  drive placement, fallback and pruning with nothing else installed.
- **Effigy**, by linking Barge's container and gateway libraries while keeping
  its own CLI; other tools can use Barge's CLI and JSON output.
- **A developer directly**, for status, pruning and scratch.

## Success

- The internal SSD carries a small, measured share of development writes.
- One small, readable implementation of volume selection, fallback, ownership
  and pruning replaces the per-tool copies.
- Unplugging the drive, a full drive and a crash mid-delete are all handled
  conservatively and explained clearly.

## Not this

- Not a backup, sync or archive tool.
- Not a build system. Rust build logic stays in Oxide.
- Storage needs no daemon. Oxide links the library and works on its own.
- Container and VM mechanics live in a separate `barge-containers` crate;
  neither the storage library nor Oxide depends on it.
- No silent rewriting of other tools' configuration.
- Not a proof of what every process on the machine is doing. Barge protects
  roots through cooperative holds and never reuses an evicted path
  ([architecture](architecture.md#safety-model)).

## Direction

Barge's larger aim (Tom, 2026-11-17) is to distribute developer resources
across machines: storage, compute, memory and networking, with the glue
between them. That means a library, a CLI for agents, a daemon for machine
management and cross-network reach, and an operator UI. None of it may make
Oxide depend on a running Barge.

Tom's rulings of 2026-11-18 set the next steps:

- **One policy surface for storage.** Barge owns the registered external-volume
  layout at a general level. Other tools subscribe to it rather than each
  carrying its own drive handling, and the drive is tidied through Barge rather
  than piecemeal. See [resources](resources.md).
- **Worktrees stay placed on Stash.** The `worktrees` resource class places external worktree directories (such as `worktrees/nucleus`) on Stash. Tom's 2026-11-18 ruling originally planned warm, reusable worktree pools in Barge; on 2026-12-04 Tom red-penned worktree pools (`barge-worktree-pools` dropped), removing pool/lease machinery from `crates/barge` because Oxide already pools `target/` slots and Kache handles compiler caching. Oxide stays standalone because it is a drop-in Cargo replacement that only lightly touches Barge's domain.
- **Barge controls machines.** A daemon on the PC and a Barge UI
  replace MoonDeck Buddy and MoonDeck Remote. The UI is a menu-bar Tauri app
  built with Poodle and Longhorn, covering machines and storage. See
  [machines](machines.md) and [app](app.md).

- **Barge runs work on other machines.** Platform runs (Tom, 2026-11-27) send
  a run to a matching machine through `barged`, over Tailscale or the LAN, with
  wake on demand and placement by free slots and live load. No external
  scheduler such as Nomad is used. See [runs](runs.md).

Tom approved the shared container direction on 2026-12-02: Barge provisions
and leases VMs and containers for Effigy, with the mechanics in a separate
workspace crate. `barged` is its first consumer; the storage core and Oxide
remain independent. See [architecture](architecture.md#boundary-with-effigy).

- **Barge owns the machine-wide DNS and HTTPS gateway** (Tom, 2026-12-05).
  The gateway is a `barge-gateway` library crate. When Barge is installed, it
  hosts the gateway and other tools register routes with it. When it isn't,
  Effigy links the same library and hosts the gateway itself, so Effigy keeps
  no gateway of its own. Long-running service runs on remote machines, reached
  through an authenticated `barged` tunnel, register their names with it. The
  two pieces are built as parallel tracks.

- **One product, four areas** (Tom, 2026-12-06). Storage, Machines, Work and
  Network organise the CLI, `barge status`, the app and the docs, with one
  meaning per verb. The map and the wording rules are in
  [surface](contracts/surface.md).

- **One storage registry, forward compatible** (Tom, 2026-12-06). RAM
  declarations stay in `volumes.json` beside the disk volumes. Tom rejected a
  separate RAM registry file: splitting the registry makes Barge brittle. Every
  version from now on tolerates the fields and entries it does not understand,
  reading past them and writing them back, so a consumer pinned to an older
  commit keeps starting and an older writer never drops newer data. The rollout
  is the planner's: Oxide, Effigy and Nucleus pin a commit containing the
  tolerant readers before RAM is declared again. See
  [consumption](contracts/consumption.md#forward-compatibility) and
  [resources](resources.md#ram-backed-scratch).

- **Scheduled storage housekeeping and scratch hygiene** (Tom, 2026-12-06).
  "Trash clearance needs to be made systemic, not just when we feel like it" and
  "We need to coax agents to use scratch more conscientiously: tidy up after runs
  rather than leaving loads of trash behind that we have to clear up."
  Tom ruled to replace per-repository `AGENTS.local.md` files with "something
  like a combination of a general purpose barge skill that gets installed
  globally, then a single user or system-level configuration that all projects
  can use. Writing agents.local.md is really brittle." Accordingly:
  - Barge embeds a general-purpose `barge` skill installed globally into
    `~/.agents/skills/barge/` with a `~/.claude/skills/barge` symlink
    (`barge skill install` / `uninstall` / `--check`, refreshed automatically by
    `barge maintain` when Barge-owned);
  - Account-level scratch defaults (`scratch-defaults.json`, `barge scratch
    defaults`) set preferred volume, optional fallback, and default TTL (24h out
    of the box) so `barge scratch new --label <what>` works without extra flags
    while `barge scratch done <path|id>` cleans up finished roots;
  - `barge init` is retired to a migration notice plus `--remove` (deleting
    Barge-written `AGENTS.local.md`, its `info/exclude` entry, and the
    `workflow` binding), while `init --check` and `doctor` report leftover
    files or `AGENTS.md` pointer lines as stale without editing committed files;
  - `barge maintain` runs one bounded, idempotent pass over every registered
    volume at low I/O priority to sweep expired idle scratch roots, detect or
    expire untouched loose-scratch stragglers inside registered `scratch` class
    folders (defaulting to report-only mode with a 7-day grace period and
    explicit glob exclusions), and reap leftover area trash, resuming on the next
    run after its time bound. The operator installs the per-user timer once
    (`barge maintain install`), never automatically on upgrade. Barge only
    deletes inside Barge-owned scratch folders and area trash, never other
    tools' folders. See [resources](resources.md#housekeeping).

## Authority

Tom approved Barge as a separate product on 2026-10-26, split out of Oxide's
external-drive machinery, with Oxide as a consumer. Tom owns scope and naming.

On 2026-11-17 Tom reset Barge:

- Barge is planned by its own planner (a Claude Code thread), no longer by the
  Oxide Supervisor. Oxide's planner keeps Oxide.
- Storage stays a library Oxide links; an Oxide operator must not need Barge
  installed or running.
- The earlier design (about 141k lines of Rust and 20k lines of proof scripts
  for this one feature) is replaced by the lean design in
  [architecture](architecture.md). Tom: "just get it working without all the
  ceremony". Ordinary tests and one independent review replace native proof
  ladders and capture harnesses.
- Barge and Oxide must not be coupled: Barge carries no Oxide-specific code
  and reads no Oxide formats.

Moving live data, changing host or tool settings, and deleting existing data
outside Barge's own roots still need Tom's explicit approval.

On 2026-11-21 Tom approved making `inflatable-cookie/barge` public under the MIT
licence, alongside Oxide v0.2.0. Tom changes the repository's visibility himself.
The licence and metadata are in `Cargo.toml` and `LICENSE`; the README is the
public entry point.
