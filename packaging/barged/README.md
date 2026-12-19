# barged packaging

Units, the polkit rule, the desktop entry that names `barged`'s pairing
notifications, the example configuration and the run image recipe for
`barged`. [The install guide](../../docs/install-barged.md) installs these
files; [the machine reference](../../docs/knowledge/machines.md) documents the
behaviour behind each setting.

## Config reference

`config.example.json` is an example, not a required shape. The fields below are
the ones this packaging cares about; every field is documented in
[the machine reference](../../docs/knowledge/machines.md).

### `power`

```json
"power": {"keep_awake_after_s": 600}
```

- `keep_awake_after_s` — seconds the machine stays awake after the last remote
  run ends. `0`–`3600`, default `600`, `0` disables the post-run linger.
  Independent of the hand-back below.
- `idle_suspend_after_s` — **optional** override for the idle hand-back, the
  sleep `barged` requests itself when it releases its last keep-awake lock
  (see [keeping awake](../../docs/knowledge/machines.md#remote-runs)):
  - **omitted (the default):** follow the desktop's own idle-suspend policy.
    The `barged presence` helper publishes GNOME's AC type and timeout in
    `<user>.json`, so a desktop set to `nothing` keeps the machine awake;
    `900` seconds applies when no policy is readable.
  - **`0`:** never hand idle suspend back; the desktop alone decides.
  - **`N` seconds:** suspend after a desk idle for `N` seconds, whatever the
    desktop is set to.

  Add the key only when overriding the desktop, because a written value always
  wins:

  ```json
  "power": {"keep_awake_after_s": 600, "idle_suspend_after_s": 900}
  ```

  The value is not in `config.example.json` so a copied example keeps
  following the desktop. The hand-back needs the `power` polkit rule and the
  `sleep:idle` block inhibitors from `50-barged-power.rules`; without them the
  daemon cannot suspend, and it logs that it could not request the sleep.
