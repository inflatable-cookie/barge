# Schedule storage housekeeping

`barge maintain` sweeps expired idle scratch roots (including on an attached RAM
volume) and reaps leftover entries in Barge area `.trash/` folders, respecting
holds and pins. It runs at low I/O priority, stops when its time budget expires,
and resumes from the saved cursor on the next run.

Install `barge` at a stable path (such as `~/.local/bin/barge` or
`/usr/local/bin/barge`), then opt into the hourly per-user timer once:

```sh
barge maintain install --dry-run
barge maintain install
barge status
```

Upgrades never install or overwrite timers automatically. Keep the binary at the
installed path, or uninstall and reinstall to point the timer at a new path.

## macOS

`barge maintain install` writes a per-user LaunchAgent at
`~/Library/LaunchAgents/dev.barge.maintain.plist` with a 3600-second
`StartInterval`, `ProcessType=Background`, `LowPriorityIO=true`, and
`BARGE_STATE_DIR` pinned to the account state directory, then bootstraps it into
the current GUI session. `--dry-run` prints the plist without writing files or
calling `launchctl`.

## Linux

`barge maintain install` writes `barge-maintain.service` and
`barge-maintain.timer` under `~/.config/systemd/user/` (respecting
`XDG_CONFIG_HOME`) with `IOSchedulingClass=idle` and `OnUnitActiveSec=1h`, then
reloads and enables `barge-maintain.timer`. `--dry-run` prints both units
without modifying the session.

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
