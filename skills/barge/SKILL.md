---
name: barge
description: Use when creating scratch, temporary, or test-temp folders (`TMPDIR`), storing run logs, build evidence, or large downloads, or cleaning up temporary directories after a task. Covers expiring scratch roots and CLI help across Storage, Machines, Work, and Network.
---

# Barge Scratch & CLI

## Expiring scratch roots

When you need temporary files, run logs, test temp (`TMPDIR`), build evidence, or large downloads:

1. Allocate a root and write inside the path it prints:
   ```sh
   barge scratch new --label <what>
   ```
   Pass `--project <name>` or `--ttl <duration>` only when you need to override the account defaults (default TTL: 24h; project defaults to the repository folder).
2. Keep every temporary artifact for the run inside that printed root. Never create folders directly inside a scratch area, the home folder, a drive root, the repository, or `/tmp`.
3. When finished, keep only what the operator asked for and remove your root:
   ```sh
   barge scratch done <path>
   ```
4. Anything left behind expires on its own according to its TTL.

## Other areas

Run `barge help` (or `barge help storage`, `barge help machines`, `barge help work`, `barge help network`) for volumes, areas, machines, remote runs/services/containers, and the local gateway.
