# Schedule storage housekeeping

`barge maintain` sweeps expired idle scratch roots (including on an attached RAM
volume) and reaps leftover entries in Barge area `.trash/` folders, respecting
holds and pins. It runs at utility I/O priority, pauses when its time budget
expires and resumes from the saved cursor on the next run, and a watchdog ends
the process if it is still stuck at budget plus a 2-minute grace period.

Install `barge` at a stable path (such as `~/.local/bin/barge` or
`/usr/local/bin/barge`), then opt into the hourly per-user timer once:

```sh
barge maintain install --dry-run
barge maintain install
barge status
```

Upgrades never install or overwrite timers automatically. Keep the binary at the
installed path, or uninstall and reinstall to point the timer at a new path.

The hourly job runs plain `barge maintain` and uses `budget_s` from
`maintain-config.json` in account state. The default is 300 seconds and the
maximum is 3,000 seconds; `barge maintain --budget` overrides the config for one
manual run. Reinstalling a Barge-managed schedule that still has an explicit
`--budget` rewrites it to the plain command and reports that change. A pass
whose per-entry failure leaves it incomplete exits 1 so launchd or systemd
records the failed run; the timer still starts the next hourly pass. A pass
that only pauses at its time limit exits 0 and resumes on the next run.

`maintain-config.json` is shared with Barge consumers. Do not add `budget_s`
until Oxide and Nucleus have both bumped to a Barge revision that accepts it;
their current pinned reader rejects unknown fields. See
[Housekeeping](knowledge/resources.md#housekeeping) for the compatibility note.

## macOS

`barge maintain install` writes a per-user LaunchAgent at
`~/Library/LaunchAgents/dev.barge.maintain.plist` with a 3600-second
`StartInterval`, `ProcessType=Background` (and deliberately no `LowPriorityIO`:
launchd applies `IOPOL_THROTTLE` for it, which starved maintain on a busy disk;
the process sets `IOPOL_UTILITY` itself), and `BARGE_STATE_DIR` pinned to the
account state directory, then bootstraps it into the current GUI session.
`--dry-run` prints the plist without writing files or calling `launchctl`.
After replacing the `barge` binary, kickstart this job once so a codesigning
refusal does not lose an hourly run; see the post-swap step in
[Update the Barge CLI on macOS](install-cli.md).

## Linux

`barge maintain install` writes `barge-maintain.service` and
`barge-maintain.timer` under `~/.config/systemd/user/` (respecting
`XDG_CONFIG_HOME`) with `IOSchedulingClass=best-effort` and
`IOSchedulingPriority=7` (the idle class starved maintain the same way
`IOPOL_THROTTLE` did on macOS) and `OnUnitActiveSec=1h`, then reloads and
enables `barge-maintain.timer`. `--dry-run` prints both units without modifying
the session.

## Uninstall and manual runs

```sh
barge maintain uninstall --dry-run
barge maintain uninstall
```

Uninstall stops the timer and removes only files carrying Barge's managed
marker. You can run a pass manually anytime with `barge maintain` (add
`--dry-run` to preview, `--budget 30s` to bound a manual run, or `--json` for
structured output). See [Housekeeping](knowledge/resources.md#housekeeping) for
what it sweeps and keeps.
