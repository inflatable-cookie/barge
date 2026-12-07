# Product surface

Barge is one product with four areas (Tom, 2026-12-06). Every capability has
a home in one area, and the CLI help, `barge status`, the app and the docs
all follow the same map.

## The map

| Area | Holds |
|---|---|
| **Storage** | volumes (including RAM), areas, roots, scratch & defaults, skill, maintenance, usage, pruning, layout, binds and moves, survey, doctor, init |
| **Machines** | discovery, adding and pairing, clients, wake, sleep, restart, shutdown, presence, operator holds |
| **Work** | remote runs, display runs, service runs, containers |
| **Network** | the gateway, its routes, and service forwards |

- **CLI help** groups commands by area. Every command has its own usage line
  and a one-line description. `barge help <area>` shows one area.
- **`barge status`** gives a one-screen overview with one section per area.
  Each area's detailed status stays under its own commands.
- **The app** has one sidebar section per area, plus Settings. The menu bar
  shows one summary line per area.

## Wording

One meaning per word:

- **start / stop:** begin or end something that runs: a service, the
  gateway host, a VM.
- **restart / shutdown:** an operating-system power action on a machine.
- **add / remove:** register or forget a record: a volume, area, machine or
  gateway route.
- **install / uninstall:** change system setup, such as the gateway's helper
  and resolver files.
- **release:** end a lease on a run, service or container. `hold` is kept
  only for operator holds that stop new run leases on a machine. Cooperative
  root holds are a library term, not a CLI verb.
- **done:** evict and delete a finished scratch root (`barge scratch done
  <path|id>`). Kept distinct from `release` so leasing and cooperative holds are
  never confused with deleting a scratch directory.
- **Presence** uses states, not holds: `active`, `allow-runs` and `auto`.

Arguments:

- **Durations** use one format everywhere, `30s`, `10m` or `2h`. Bare
  integers still mean seconds.
- **Machines** are named by their registry name. An id is still accepted.
- **Clearing an optional field** is `--clear-<field>`.

Output: human lines are lowercase and past tense ("stopped service web").
Every command accepts `--json` unless it streams raw bytes, and its help
says so.

Renamed spellings stay as hidden aliases for at least one release, so
existing scripts and consumer pins keep working.

## Gate

A new capability isn't finished until:

- it has a home on the map;
- it has a help line;
- it appears in `barge status`;
- it has a place in the app, or [app](../app.md) records that it stays
  CLI-only and why.

The [quality gate](quality.md) checks this.
