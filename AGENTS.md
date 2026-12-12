# Barge

Barge moves heavy, rebuildable developer data off the internal drive onto a dedicated external volume and keeps it there safely. Read [docs/README.md](docs/README.md), then [vision](docs/knowledge/vision.md) and [architecture](docs/knowledge/architecture.md), before changing anything.

## Ownership and work

Repository: `inflatable-cookie/barge`. Who plans, owns and may change Barge is recorded in [vision](docs/knowledge/vision.md#authority); this file does not restate it. Briefs, tasks and reviews run through Nucleus; do not create repository planning or status mirrors. Product changes go through a brief, a PR and one independent review. Scope or direction changes go to Tom.

**Quality gate:** every change keeps the parts it touches at 8/10 or above on the [quality rubric](docs/knowledge/contracts/quality.md). Workers rate touched parts before reporting ready; the reviewer rates them at the exact head, lists the scores, and requires changes for any part the change made worse or that is new and below 8.

## Guardrails

- Keep `crates/barge` (storage) small. Its lean design in
  [architecture](docs/knowledge/architecture.md) uses cooperative holds and
  trash-then-delete, with no process scanning, journals, capture harnesses or
  native proof ladders. Container and VM mechanics belong in the separate
  `crates/barge-containers` workspace crate, approved by Tom on
  2026-12-02.
- No Oxide coupling: no Oxide-specific modules, formats or adapters in Barge. Do not change Oxide from this repository.
- No Effigy coupling: no Effigy-specific formats in Barge. Effigy passes typed specs.
- No moving live data, changing host or tool settings, or deleting data outside Barge's own roots without explicit operator approval for that action.
- Tests use their own temporary directories.
- When a change alters current truth, update its owning knowledge file in the same change. Record operator rulings before yielding.
- Every pull request adds one short `changelog.d/<task-or-pr>-<slug>.<type>.md` fragment. Keep `CHANGELOG.md`'s `[Unreleased]` section empty.
- PR screenshots go in the PR description or a scratch root, never in the repository.

## Layout

`crates/barge` is the storage library: every storage mechanic, no argv.
`crates/barge-cli` is the thin binary named `barge`: argument parsing, JSON
output, exit codes and the human summary. `crates/barge-machine` contains
machine registry, Wake-on-LAN, daemon protocol types and the `barged` client,
separate from storage. `crates/barge-containers` contains the standalone
container engine library. See [architecture](docs/knowledge/architecture.md#container-crate).
`crates/barged` is the machine daemon: state and power over HTTP, with
Tailscale `whois` and logind behind seams; `packaging/barged/` holds its unit,
polkit rule and example config. Its platform limits are
[architecture](docs/knowledge/architecture.md#platforms). Toolchain `1.100.0` is
pinned in `rust-toolchain.toml`; the library MSRV remains `1.97.1`; edition
2021 is set in `Cargo.toml` and `Cargo.lock` is committed.
Oxide depends on the library at an exact Git commit. `apps/barge-app` contains
the Tauri menu-bar app and Svelte renderer. UI work on it uses the Impeccable skill
vendored in `.agents/skills/impeccable` (Claude reads it through `.claude/skills`).

The storage library's module surface is
[architecture](docs/knowledge/architecture.md#library-surface). A new storage
mechanic is a module and an ordinary test, not a framework.

## Validate

Rust runs through `oxide` (see the block below).

- Optional Effigy selectors: `machine:check`, `machine:test`, `daemon:check`, `daemon:test` and `containers:relay-check`; the full Rust gate stays `rust:*`.
- `effigy rust:msrv` — check the storage and no-default-features machine libraries on Rust 1.97.1 through `oxide`.
- `effigy packaging:check` — lint packaged plists and systemd units where supported.
- `effigy rust:compile` — `oxide check --workspace --all-targets --all-features --locked`.
- `effigy rust:test` — the unit and integration suites through `oxide test`.
- `effigy rust:lint` — clippy with the workspace lints in `Cargo.toml`.
- `effigy rust:format` — `oxide fmt --all -- --check`; `rust:format:apply` applies it.
- `effigy rust:audit` — `cargo deny check advisories` and `cargo machete`.
- `effigy docs:check` — Northstar's link check, the changelog check, and
  `git diff --check HEAD`. Check its exit code.
- `effigy app:check` — typecheck the Svelte renderer with bun (`svelte-check --fail-on-warnings`).
- `effigy app:lint` — lint the Svelte renderer with `oxlint`.
- `effigy app:format` — check Svelte renderer formatting with `oxfmt`.
- `effigy app:knip` — check unused files, exports, and dependencies with `knip`.
- `effigy app:test` — renderer tests with bun.
- `effigy app:dev` — runs the app in development: it installs the
  renderer's dependencies from the committed `bun.lock`
  (`bun install --frozen-lockfile`) and starts Tauri through `oxide exec`. The
  renderer uses bun, not npm; `apps/barge-app/bun.lock` is committed.
- `effigy app:bundle` — builds an ad-hoc signed local macOS `Barge.app`
  with locked dependencies through `oxide exec`.

These are the repository's Effigy selectors. Add one only for a check this
section names, and run it through Effigy rather than raw `cargo`.

GitHub Actions CI (`.github/workflows/ci.yml`) runs on pull requests and pushes
to `main`, mirroring these gates with the underlying tools directly (since
`effigy` and `oxide` are local developer tools): Rust format, Clippy lint,
workspace compile, and tests on `ubuntu-latest` and `macos-latest` using the
`rust-toolchain.toml` channel; the container relay rebuild with checksummed Zig
0.17.1 on `ubuntu-latest`; library MSRV on Rust `1.97.1`; `cargo deny check
advisories` and `cargo machete`; all Bun renderer checks and tests; the
packaging check on `ubuntu-latest` (systemd units) and `macos-latest`
(plists), with the polkit rule's JS syntax checked on both; and the
changelog and `git diff --check` docs checks (Northstar link checking stays
local in `effigy docs:check`). See the
[quality contract](docs/knowledge/contracts/quality.md#ci).

<!-- oxide:begin -->
<!-- oxide:workspaces: . -->
## Rust commands: use `oxide`

Covers Cargo workspaces `.`, relative to this file's folder.

- Write `oxide` wherever you would write `cargo`: `oxide check`, `oxide test`, `oxide run -- <args>`, `oxide add <crate>`.
- Profiles: `quick` (default), `--profile debug` for a debugger, `--release`. Oxide places build output, so it refuses `--target-dir`.
- A tool that runs Cargo itself (Tauri CLI, npm or bun scripts): `oxide exec -- <command>`.
- A `waiting for …` line means another build holds a slot; let it wait. `oxide status` shows the pool, slots and waits.
- Use `oxide clean`, not `cargo clean`.

Managed by `oxide init`; edits between these markers are replaced.
<!-- oxide:end -->
