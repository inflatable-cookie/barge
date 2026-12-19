# Machines

Status: design outline approved by Tom, 2026-11-18. Build steps 1, 2, LAN authentication, discovery and pairing, `barged` serving the LAN and the tailnet together ([networks](#networks-and-listeners)), and the Mac menu-bar app's machine routes are complete; the Decky plugin `0.5.0` presence hold was verified live on the Steam Deck on 2026-12-05 (Remote Play from bazzite; `streaming_client` detected only during the stream; hold shown as `presence_hold {client: "Steam Deck", reason: "streaming"}`; released on the plugin's next tick after the stream ended).

Barge manages the machines it distributes resources across. The first is a
Linux PC: wake it, see its state, and sleep, restart or shut it down. This
replaces MoonDeck Buddy, which is no longer maintained, and Tom's MoonDeck
Remote menu-bar app ([vision](vision.md#direction)).

## Parts

- **`barge` CLI on the Mac:** the `machine` verbs listed in
  [architecture](architecture.md#cli). Wake-on-LAN is a client operation and
  needs nothing running on the PC. JSON restart and shutdown requests require
  `--yes` rather than prompting.
- **`barged` on the PC:** a small Rust daemon. It reports state, performs
  power actions, and (when `runs.enabled` is configured) executes remote
  platform runs inside Barge areas on a registered volume
  ([remote runs](#remote-runs)). On Linux it runs as a systemd user unit and
  asks logind over D-Bus for sleep, restart and shutdown, with a polkit rule
  granting only those actions. It never runs a shell command; remote runs invoke
  explicit argv directly as `barged`'s own unprivileged user. It serves its LAN
  address and, when configured, its tailnet address at once: paired LAN clients
  on the LAN, and paired clients or allowlisted nodes on the tailnet.
  [Install guide](../install-barged.md).
- **Barge app:** a menu-bar Tauri app built with Poodle and Longhorn,
  covering machines and storage first ([app](app.md)).

The storage library stays daemon-free: Oxide never depends on `barged` or the UI.
See [Platform runs](runs.md#machine-leases) for machine leases and operator holds.

## Behaviour

These carry over from MoonDeck Remote, which is a reference for behaviour, not
for visual design:

- Sleep starts a cancellable countdown, 15 seconds by default.
- Restart and shutdown need explicit confirmation, then the same countdown.
- A pending power action can be cancelled until it fires.
- An unreachable daemon is shown as Offline, never as asleep. State shown is
  what was observed; an unreachable machine also shows when Barge last saw it.
  A registered machine no poll has reported back on yet is Checking…, never
  an empty registry.
- Wake works while the daemon is down, using the stored MAC and broadcast
  address, or runs an operator-configured wake command when one is set.
- Launching Moonlight against the PC is a convenience action in the UI.

## Wake commands

An operator may register a machine with an optional `wake_command` JSON argv
array. In this form the MAC address is optional:

```sh
barge machine add --name barge-display --hostname localhost \
  --wake-command '["tart","run","--no-graphics","barge-display"]'
```

The command runs directly without a shell, with only the caller's `PATH` and
`HOME` in its environment. Barge returns once the command is still running
after one second; a command that exits non-zero within that first second is a
wake error, and its exit status is logged. For a remote run only, Barge probes
once more after that error and continues with a note if the machine answers
awake. If there is no wake command, Barge sends the existing Wake-on-LAN packet
and requires a MAC address. A wake command can wake a registered machine that
has no MAC. The registry stores it as `wake_command: string[]?`, and
`machine status --json` includes the same field.

The command runs in its own Unix session, so tearing down the caller's process
group does not signal it.

An optional `wake_timeout_s` sets how long Barge waits for this machine to
answer after wake. It accepts 10–600 seconds. Remote runs default to 60 seconds
when it is unset; the app's Wake uses this value when set and keeps its 120
second default otherwise. Set it when registering or editing a machine:

```sh
barge machine add --name barge-display --hostname localhost \
  --wake-command '["/opt/homebrew/bin/tart","run","--no-graphics","barge-display"]' \
  --wake-timeout 150s
barge machine set barge-display --wake-timeout 150s
```

The registry stores it as `wake_timeout_s: integer?`, and
`machine status --json` includes it as `wake_timeout_s` (null when unset).

## VM stop commands

A machine may set `stop_command` to a JSON argv array and `idle_stop_s` to
60–86,400 seconds. The interval is ignored without a stop command.

```sh
barge machine set barge-display --stop-command '["tart","stop","barge-display"]' --idle-stop 1h
```

Clear the fields with `--clear-stop-command` and `--clear-idle-stop`.
`barge machine stop <name>` runs the command on demand. Commands run directly
with only PATH and HOME and must finish within 30 seconds.

The app uses best-effort host-side idle detection: it counts continuously observed idle time while a machine is reachable and awake, with no reported active runs, post-run keep-awake window, pending action, or manual presence override or hold. Busy or unreachable observations reset the timer. Immediately before stopping, the app polls again and abandons the stop if the machine is busy or unreachable. This is not atomic: a run can start after the check. Older daemons omit the active run count, so an active run may be undetectable even during the check; their other reported safeguards still apply. A failed stop is retried no more than once per minute. Automatic stopping only runs while the app is running.

## Editing a registered machine

Use `barge machine set <name>` to change selected connection or wake fields
without removing and re-pairing the machine:

```sh
barge machine set barge-display \
  --wake-command '["/opt/homebrew/bin/tart","run","--no-graphics","barge-display"]'
barge machine set barge-display --hostname 192.0.2.30 --mac 00:11:22:33:44:55
barge machine set barge-display --clear-wake-command
```

The command accepts `--hostname`, `--mac`, `--tailscale-name`,
`--wake-timeout DUR` or `--clear-wake-timeout`, and either
`--wake-command '<json argv>'` or `--clear-wake-command`. Only supplied fields
change. Pairing credentials stay in place. The resulting record must have a MAC
address or a wake command; clearing the only wake method is refused.

## States

One state model, in the app's `machine_state.rs`, is shared by the window and
the native menu. It is a pure function of the last observation, when Barge
received it, whether the daemon answers now, and the last power action Barge
sent. Each state shows what was observed and offers only the actions below.

| State | Shown as | Offers |
| --- | --- | --- |
| Offline (unreachable, no recent action) | Offline | Wake |
| Checking (registered, no observation yet) | Checking… | Wake |
| Waking (Wake sent, not yet reachable) | Waking… | none |
| Awake | Awake | Sleep, Restart…, Shut down…, Open Moonlight |
| Pending (daemon reports a countdown) | Sleeping in 12 s (or Restarting, Shutting down) | Cancel |
| Going down (fired, still reachable) | Going to sleep… / Shutting down… | none |
| Restarting (restart fired) | Restarting… | none |
| Didn't wake (a wake timed out) | Didn't wake | Wake |
| Still on (a sleep, shutdown or restart timed out) | Still on | the awake set |

- A waiting state ends at its target or its timeout, measured from when the
  action was sent: Wake uses `wake_timeout_s` when set (otherwise 120 s),
  Restart 180 s, sleep or shutdown 60 s. Restart passes through unreachable and
  finishes when the daemon answers again.
- A machine waiting on an action is polled every 2 s until the state settles,
  then at the refresh interval.
- A countdown's end is placed on the Mac's clock from the daemon's own
  observation time, so a skewed PC clock does not move it.
- Labels are worded the same in the window and the menu.

Tom's feedback on 2026-11-19 is the reason: the menu showed every action all
the time, and a wake returned to "unavailable" until the next poll.

## VM disks

A virtual machine's disk is kept data, the `vms` class, and the tool reaches it
through a link the tool owns, such as `~/.colima/_lima/<profile>/disk`
([resources](resources.md#known-link-locations)). Retarget that link before the
VM starts: Lima recreates a missing disk, so a VM started with a dangling link
boots a blank machine instead of failing. Tart stores its whole home at
`~/.tart`; when that link dangles, Tart fails safely rather than creating a new
empty store. `barge move --plan` lists both locations when they point inside the
moved folder, and refuses to apply until the move is asked to retarget them
([moving a class](resources.md#moving-a-class)).

## Registry state

The registry is `machines.json` in Barge's account state directory. Its files
and shared lock follow the [account state contract](architecture.md#layout-on-a-volume).
Unknown fields in a machine record or at the registry's top level are ignored
and preserved when this client rewrites the file. Registry fields must be safe
for older clients to ignore.

`crates/barge-machine` depends on `crates/barge` for shared run and storage
types while keeping its own lightweight atomic publication and lock helper in
`crates/barge-machine/src/state.rs` (matching `crates/barge/src/state.rs`). The
storage library (`crates/barge`) stays independent of `barge-machine` so its
dependency tree remains lean for consumers such as Oxide.

A record read from disk is validated on every read. An unreadable document, an
unknown schema, a duplicate name, a non-canonical MAC address or any other
invalid field is an unknown state — exit 3 — never an empty registry. A value
an operator gives, such as `barge machine add --port 0`, is a usage error —
exit 2 — and is refused where the machine is built.

## Networks and listeners

Tom, 2026-11-21: `barged` serves the LAN and the tailnet at once. The Deck
stays on the LAN at home, and the Mac reaches the PC from anywhere on the
tailnet, with nothing typed on either side. The Barge planner dispatches the
change.

A config takes one of three shapes ([install guide](../install-barged.md#3-configure-authentication)):

- **LAN only:** `mode: "lan"`. `listen` is the LAN address.
- **Tailnet only:** no `mode` (or `mode: "tailscale"`) and no `tailscale`
  block. `listen` is the tailnet address and `allowed_nodes` is required.
  Every config written before the combined shape works unchanged.
- **Both (recommended):** `listen` is the LAN address and a `tailscale` block
  names the tailnet listener. Its `listen` is `"auto"`, which asks tailscaled
  for this node's IPv4 address and uses the LAN port, or an explicit
  `"addr:port"` on the same port: a paired client dials one port on both
  networks. Its `allowed_nodes` is optional. `mode` may be `lan` or
  absent; `mode: "tailscale"` and a top-level `allowed_nodes` are refused
  beside the block.

Both listeners serve the same state, power and countdown. What each surface
serves and who may call on it:

- **Pairing** (start, reveal, status, pending, approve and deny) is served only on the LAN listener. Pairing is a LAN act,
  so physical presence keeps counting. The tailnet listener refuses it with
  `400`.
- **Client management** (`/v1/clients`) is also LAN only. An authenticated
  paired client gets `400` on the tailnet.
- **Browsers** are refused on both surfaces ([protocol and
  trust](#protocol-and-trust)).
- **On the LAN,** a caller is a paired client whose HMAC signature checks out.
- **On the tailnet,** a request is accepted when it carries a paired client's
  signature, with the same credentials as on the LAN and no allowlist entry
  needed, or when its Tailscale `whois` matches `tailscale.allowed_nodes`.
  A tailnet-only daemon still requires the allowlist and can authenticate its
  responses when the caller also signs with a stored client key.
- **Tailscale not up yet:** the LAN starts regardless. The tailnet side retries
  with a backoff that starts at one second and doubles to a cap of one minute,
  logs once when it fails and once when it comes up, re-reads its address every
  minute, and rebinds if the address changes.
- **State** (`GET /v1/state`) reports `tailscale_name` (the MagicDNS name, without
  its terminal dot) and `tailscale_ip` (the IPv4 address) as optional fields of
  `barge.machine-state/2` while the tailnet side is up. The mDNS TXT record
  carries `tailscale=<name>` when the name is known at start.

Tailscale encrypts traffic and is recommended across networks. LAN HTTP still
authenticates without encrypting, as described below.

## Routes

A paired machine has two routes with the same credentials: its LAN address
(`hostname`) and its tailnet name (`tailscale_name`). The CLI and the app try the
LAN address first with a connect timeout of 1.5 seconds, then the tailnet name.

- Only a connection that was never made moves on to the next route. Once a
  request has gone out, the daemon's answer, or a failure to read it, is the
  answer. An action is never sent twice.
- The route that answered is recorded on the machine (`last_path`) and tried
  first next time.
- `barge machine status` and the app show the route in use, as `LAN` or
  `Tailscale`.
- A verified state response from the paired daemon updates its tailnet name.
  An mDNS reply can suggest a new LAN address or port. The client saves it
  after the daemon confirms that destination in the signed `lan_endpoint`
  field. The daemon gets the endpoint from the accepted LAN connection.
- Wake stays LAN broadcast only. Listing and revoking clients and pairing use
  the LAN route alone. An unpaired machine uses the one address its record names.

## Protocol and trust

- **A loopback address proves nothing.** Run containers share the host network
  and every local account can dial it, so an unsigned loopback request is
  treated like one from the LAN. Local approval uses the
  [control socket](#control-socket).
- **No browsers.** Every request over TCP is checked before it is routed: one
  carrying an `Origin` header, or a `Host` that is not this machine's, is
  refused `403`. This stops cross-site posts and DNS rebinding. A `Host` may be
  a loopback address, `localhost`, the listen or tailnet address, an address on
  one of the machine's interfaces, its config `name`, its host name or tailnet
  name (alone or on `.local`, `.lan`, `.home`, `.home.arpa` or
  `.localdomain`), or a name listed in the config's `hosts`. List there any
  other DNS name or hosts-file alias a client dials.
- LAN mode assigns each paired client its own 256-bit key (`clients.json`,
  owner-only). Requests carry `x-barge-client-id` alongside an HMAC of the
  method, path, timestamp, nonce and body digest; the daemon takes a timestamp
  up to 60 seconds behind its clock and 5 seconds ahead, and rejects repeated
  nonces, remembering up to 10,000 per client. On upgrade from a shared
  `key_file`, the existing key migrates automatically into `clients.json` as
  the `"legacy"` client so existing clients without `x-barge-client-id` keep
  working until revoked. On the client, credentials are stored separately from
  `machines.json`, owner-only. Removing a machine removes its stored
  credentials before the name can be reused.
- Setting the allow-runs presence override requires a signed paired client or
  the local control socket; tailnet allowlisting alone is insufficient. Clearing
  the override remains available to any authenticated caller.
- A restarted daemon can only tell a captured request from a new one by its
  timestamp. After a clean stop it holds every paired request signed up to 5
  seconds after it started, whether or not the earlier run saw it. After any
  other end it holds for 60 seconds: a crash, a power cut, a kill, a stop that
  could not write the record, or an upgrade from a daemon that kept none. It
  also holds anything up to the newest timestamp recorded for that client
  (`replay.json` in its state directory), in case its clock has gone back. A
  first start has no earlier run and only holds what is older than itself.
- The record is marked as a serving daemon's before the first request, and only
  a clean stop clears the mark, so a state directory that turns unwritable
  cannot leave a stale record that is trusted. A stop is clean once nothing can
  authorize any more: uploads still sending their body are cut off first, and if
  a handler has not finished within 20 seconds the mark stays. A daemon that cannot write the
  mark does not serve, and while the record cannot be written no paired request
  is accepted.
- A held request gets no reply: a client waiting for a machine to wake tries
  again, but would give up on any HTTP refusal. A client whose clock is slow
  waits that much longer.
- The bound on fast clocks is 5 seconds because it is also how long a restart
  holds clients. At 60 seconds the hold alone would outlast the 60 seconds a
  client waits for a wake by default. The Barge machines are expected to keep
  NTP time. A request signed further ahead is refused `401 clock_skew`, naming
  both clocks, and `barge machine status` shows that refusal.
- A refused request must not work later. After a `clock_skew` refusal of one no
  more than 60 seconds ahead, or a refusal because the client's nonce cache is
  full, the daemon takes nothing more from that client signed at or before it,
  and records that. This covers requests whose signature it checked. A captured
  one it never received, or turned away unread, can still be used while its
  timestamp is in the window.
- After verifying a paired request, the daemon signs its HTTP response with
  the same client key. `x-barge-response-signature` advertises support and
  carries the lowercase hex HMAC-SHA256 tag. The signed bytes are
  `"barge-response-v1\n" || request_signature || "\n" || status || "\n" ||
  kind || "\n" || payload`. Here `request_signature` is the request's
  lowercase hex HMAC and `status` is the decimal HTTP status. JSON replies
  use kind `json/15` with the 15-second keepalive header, otherwise `json`,
  and cover the exact body bytes. Refusals before authenticating a request
  and responses authorized only through Tailscale `whois` carry no tag.
  A client that has learned response authentication support or has a stored
  daemon pin requires valid tags on paired responses.
- A run stream header signs an empty payload with kind `run-stream`. Each
  event has kind `run-event` and signs the original JSON object, before its
  final `response_mac` field is appended. The client checks consecutive event
  sequence numbers from 1. A retained output signs its length, a newline and
  its digest with kind `run-output`. The client checks the file bytes against
  the digest. A signed service log follow with `?mac=1` uses
  `service-logs/framed` on the header. Each log frame has a four-byte
  big-endian payload length, a 64-byte hex tag of kind `service-log/<seq>` and
  the payload. Sequence starts at 0, and a signed empty frame ends the stream.
- Callers who have proved nothing cannot hold up the others. The accept loop
  only queues connections. Sixteen workers read them, at most four per source
  address, so idle or slow connections delay only their own source. A signing
  client sends its body's digest in `x-barge-upload-sha256`, and the daemon
  verifies the signature before reading the body. An older client signs the
  body without sending the digest, so only its headers can be checked first (a
  known client ID, a fresh timestamp, an unused nonce) and its signature after.
  Only starting and revealing a pairing need no signature or tailnet identity.
- **Older clients are admitted unless the daemon refuses them (planner ruling
  on barge#296).** Pinned clients must see no wire change, so without
  `refuse_unsigned_bodies: true` their bodies are read after the header check
  alone. In that mode someone who knows a client ID can hold up to 4 workers per
  source for 3 s, or, within ten minutes of that client's signed `have` and from
  its address, 3 upload slots for 60 s. `refuse_unsigned_bodies: true` refuses a
  LAN request body that must authenticate unless the client sends its body
  digest in `x-barge-upload-sha256` and the daemon verifies the signature before
  reading it; an older client that signs the body without the digest header is
  turned away. Tailnet callers identified by `whois` are still accepted.
  `refuse_legacy_pairing: true` separately refuses new v1 pairing requests
  (`barge.pair-request/1`) while existing paired clients keep working. Both
  settings exist, are in use on one machine, and should be enabled only once
  every client has paired again with v2 and signs request bodies.
- LAN HTTP remains plaintext. A network observer can read traffic, including
  source and logs. A caller holding its own shared key can authenticate requests
  and verify which responses belong to them. Keep clocks synchronized. Bind a
  specific LAN address. Wildcard binding requires `allow_wildcard` and produces
  a warning.
- [Service tunnels](runs.md#forward-a-service-port) try LAN first, then
  tailnet if the LAN connection could not be made. They inherit that route's
  transport. Tailscale encrypts tailnet traffic. A paired HTTP upgrade signs
  status 101 with kind `service-upgrade` and an empty payload. After the
  upgrade, LAN tunnels carry plaintext TCP bytes. Use the tailnet across
  untrusted networks.
- Endpoints: `GET /v1/state` (`barge.machine-state/2`, reporting `machine_id`,
  the bound interface's `mac` and `broadcast` when known), `GET /v1/state?load=1`
  to additionally request the optional `load` block cached for five seconds
  (and `run_image` when `runs.image` is configured; `?image=1` requests
  `run_image` alone),
  and `GET /v1/state?power=1` to opt in to
  `keep_awake_until_unix_ms` while a post-run idle-sleep lock is held,
  `POST /v1/presence/hold`, `POST /v1/presence/release`,
  `POST /v1/presence/allow`, `POST /v1/presence/auto`,
  `POST /v1/power` (`{action, delay_s}`), `POST /v1/power/cancel`, the LAN pairing and client
  endpoints (`POST /v1/pair`, `GET /v1/pair/<id>`, `GET /v1/pair/pending`,
  `POST /v1/pair/<id>/approve`, `POST /v1/pair/<id>/deny`, `GET /v1/clients`,
  `DELETE /v1/clients/<id>`), and the opt-in remote-run endpoints
  (`POST /v1/runs/have`, `POST /v1/runs/upload`, `POST /v1/runs/upload-source`,
  `POST /v1/runs/start`,
  `GET /v1/runs/<id>/stream`, `POST /v1/runs/<id>/cancel`,
  `GET /v1/runs/<id>/result`, `GET /v1/runs/logs/<id>`,
  `GET /v1/runs/outputs/<id>/<index>`). Every response carries
  a `schema` field, under the same contract as the CLI's JSON; a non-2xx
  response is a `barge.daemon-error/1` document. State reports the action
  counting down and its deadline when one is pending, and a second action is
  refused `409` until that countdown fires or is cancelled. Placement probes,
  `machine status` and the menu-bar app request `load=1`. The `load` block
  carries optional `mem_available_bytes`, `mem_total_bytes`, `mem_pressure`
  (Linux PSI `some avg10` as a fraction), `load_per_core` (1-minute loadavg
  divided by online cores), `user_active` and `user_active_source`. The source
  is `idle_monitor`, `resume_grace`, `logind` or `unknown`. With configured presence,
  the daemon reports `user_active_source: "idle_monitor"` to stay within the
  existing enum set and adds `user_active_via: "presence_file"` for the
  precise origin, plus the additive `presence_source` carrying the presence
  file's verbatim `source` string (for example `inhibitor`, `idle_monitor`,
  `resume_grace` or `logind`). `presence_source` is present only beside
  `user_active_via: "presence_file"` and is omitted otherwise, so older
  clients that ignore unknown fields keep reading the same `user_active`
  and `user_active_source` values. In [automatic presence mode](#allow-runs-while-active), user activity is
  true when a live client hold exists, or when a seated graphical logind session
  is active and unlocked (`LockedHint` false) and Mutter's `GetIdletime` reports input within five
  minutes (or when `presence` is configured and a fresh presence file reports
  `"active"`). Barge records the monotonic instant from logind's existing
  `PrepareForSleep(false)` notice when the machine resumes and synchronizes with
  that ordered signal stream before classifying activity. The notice starts a
  post-resume sequence, which the helper and the in-process classifier both
  follow. Each reading of the counter advances it:

  - **Proven** (the counter reads within 2 seconds of the notice, or is untouched
    since resume): the resume itself. The machine reads `idle` (`resume_grace`)
    at once, because no input can have followed the notice. From here the normal
    five-minute rule applies at once: a later reset or input reads `active` under
    the five-minute threshold, and idle needs five minutes without input. A proven
    read can come before Mutter's wake reset, which lands about five seconds after
    the notice on bazzite. So a placement check in the first second puts that
    wake on this path, and the machine can read `active` for up to five minutes.
    That is the accepted cost of the planner's ruling: protecting an active user
    from a 60-second pause takes precedence over a longer wait on a wake reset
    that follows a proven read.
  - **Awaiting the first idle transition** (any other reading before that
    transition): the machine reads `active` (`idle_monitor`). The wake reset,
    usually about five seconds after the notice, cannot be told from input, so it
    proves nothing either way. The first idle transition comes when the counter
    reaches 60 seconds with no input since. Input at any time, including after 30
    seconds, keeps the machine active and restarts those 60 seconds.
  - **Idle until input** (after the first transition): the machine reads `idle`
    until input arrives. That input ends the post-resume sequence, and the normal
    five-minute threshold applies again.

  The helper holds one Mutter idle watch at the current threshold, 60 seconds
  while awaiting the first transition and five minutes otherwise. Mutter keeps
  an idle watch across idle periods and re-arms it on input, so the helper keeps
  its id and does not register it again. It removes the watch only when the
  threshold changes or on exit. A user-active watch fires once and is removed.

  Bazzite's wake reset, about five seconds after the notice, is not proven when
  nothing reads the counter before it. Then an unattended wake reads `active` for
  about 60 seconds before `idle`. This is the planner's ruling: ambiguity reads
  active with a bounded cost, instead of waiting five minutes. A proven read
  before that reset changes the outcome, as described under Proven. Because the
  60-second bound lasts until the first idle transition, a pause of 60 seconds or
  more before that transition reads `idle`, even when input came first. The
  planner's rule as written accepts that, and it is a cost to confirm. A sampler
  that first reads after both a wake and an input reaches the same state from the
  counter, so it reads the same story.
  Because resume comes from the signal, clock sampling jitter cannot create a
  false resume. If Mutter, the
  resume notice stream, its barrier or the monotonic clock cannot be read, an
  active graphical session's activity is unknown. The daemon does not fall back
  to `IdleHint`, because logind does not expose whether the desktop's idle delay
  is non-zero; inactive, non-graphical and locked sessions can still be
  established from logind
  (`logind`). Missing or unreadable activity omits `user_active` and reports
  source `unknown`. `user_active_source`, `user_active_via` and
  `presence_source` are present only in the same opt-in `load` block. `load` is omitted when empty or on
  older daemons. The presence file's `state` values belong to the separate
  `barge.presence/1` input; they are not values in the machine-state response.
  Responses are additive: clients ignore unknown fields. Requests remain
  strict, and a breaking protocol change uses a new schema name.

  **Enum compatibility:** add a more precise or new concept through a new
  field, or expand an existing enum only after every supported consumer pin
  tolerates unknown values. Current `barge-machine` response enums map unknown
  values to `unknown`; placement treats an unknown activity source like any
  other source when filtering an active user. Keep server output within the
  values older pins already know until those pins are retired. The daemon's
  optional run-mode field keeps the existing `managed` and `workstation`
  values known to pre-#196 clients; newer clients treat later values as
  `unknown`. The daemon's default port is
  `9777`, and a registered machine records its own `daemon_port`.

### Client presence holds

A presence hold makes the machine report its user as active to every client.
An operator hold blocks new leases only on the initiating account
([runs](runs.md#machine-leases)). `barge machine presence active <name>
[--for 3m] [--reason TEXT]` sets or refreshes this client's hold, which defaults
to three minutes. `barge machine presence auto <name> --client-only` clears
it for the calling client. `machine status` shows the live hold with the latest
expiry. Holds are in memory, are
independent per authenticated client, and disappear on daemon restart. A locked
or idle desktop does not clear them. They affect activity reporting only: they
neither change power nor cancel an already running run.

The endpoints use the same LAN HMAC or tailnet authentication as other client
endpoints. Sign the exact JSON body bytes and request path using the existing
LAN signing rules above. `POST /v1/presence/hold` accepts exactly
`{"ttl_s":180,"reason":"streaming"}`: `ttl_s` is an integer from 30 through
900 inclusive, and `reason` is a UTF-8 string of at most 200 bytes with no
control characters (it may be empty). A successful request returns HTTP 200,
`{"schema":"barge.presence-result/1","until_unix_ms":180000}` with the actual
expiry in Unix milliseconds. `POST /v1/presence/release` takes `{}` and returns
HTTP 200 `{"schema":"barge.presence-result/1","until_unix_ms":null}` even if
there was no hold. Invalid input returns HTTP 400 with
`{"schema":"barge.daemon-error/1","error":"bad_request","message":"..."}`;
invalid TTL has message `ttl_s must be between 30 and 900`. Authentication
failures return 401 or 403 in the same error envelope. Unsupported methods
return 405 and oversized bodies 413 in that envelope; error messages explain
the refusal.

When any hold is live, the opt-in `load` block reports `user_active: true`,
`user_active_source: "idle_monitor"` (the existing compatibility value also used
for presence files), `user_active_via: "hold"`, and `presence_hold: {"until_unix_ms":180000,
"reason":"streaming","client":"deck"}`. `presence_source` is omitted for holds: The displayed hold has the latest
expiry. Expired holds are excluded on every state read, independent of the
five-second desktop load cache. Old clients ignore the additive fields and see
an activity source they already understand. `idle_monitor` groups this with
other interactive presence evidence; it does not mean the hold measured desktop
input.

### Allow runs while active

`barge machine presence allow-runs <name> [--for 30m]` temporarily lets remote
runs through the presence check while you use the desktop, including through
Moonlight. The duration defaults to 30 minutes and ranges from `1m` to `24h`.
`barge machine presence auto <name>` clears the allow-runs override immediately.
`barge machine status` shows the active override and its expiry.

The override is machine-wide and lives in daemon memory until it expires,
is cleared, or the daemon restarts. A new `allow-runs` replaces its deadline.
A client presence hold cancels the override when set, and any live hold
makes `allow-runs` fail with HTTP 409 (`presence_held`). Releasing or expiring a hold
returns to automatic presence. `auto` leaves client holds in effect.

Only a signed paired client or the local control socket may set the override.
An allowlisted tailnet-only caller receives HTTP 403 (`paired_client_required`).
Any authenticated caller may clear the override with `auto`, because this restores
the automatic presence policy. `auto --client-only` releases only the calling
client’s hold; it does not clear other clients’ holds.
`POST /v1/presence/allow` accepts `{"ttl_s":1800}` or `{}` for the default.
`POST /v1/presence/auto` takes `{}` and succeeds even if the override is already
off. Both return the [presence result](#client-presence-holds) with the expiry
for `allow` and a null deadline for `auto`.

While the override is live, `GET /v1/state?load=1` reports
`load.user_active: false` with an existing `user_active_source` value,
`presence_override: true`, and `presence_override_expires_at_unix_ms`.
The override fields are omitted in automatic mode. Expiry and reset take
effect on the next state read, independently of the desktop load cache.
Older clients ignore the additive fields and use the effective `user_active`
value for admission. Memory, load and other placement checks still apply.

### Desktop presence files

In managed mode (`runs.mode: "managed"`), `barged` runs as a separate service
account with no access to the desktop user's session bus. Configure
`presence: {"dir": "/run/barge-presence", "max_age_s": 600}` in `config.json`
to read presence files written by `barged presence --output <dir>/<user>.json`
(or another desktop's helper).

- **File format (`barge.presence/1`):** one JSON object per desktop user
  (`<user>.json`), written atomically via a hidden sibling temp file and rename
  with mode `0644` inside a `1770` group-`barge` directory:

  ```json
  {
    "schema": "barge.presence/1",
    "state": "active",
    "since_unix_ms": 1733134547000,
    "refreshed_at_unix_ms": 1733134547000,
    "source": "idle_monitor",
    "idle_suspend_after_s": 900
  }
  ```

  - `state`: `"active"`, `"idle"`, or `"locked"`.
  - `since_unix_ms`: Unix milliseconds when `state` last changed.
  - `refreshed_at_unix_ms`: Unix milliseconds of the last transition write or
    liveness heartbeat (every 5 minutes so `barged` distinguishes a dead helper
    from an unchanged state).
  - `source`: non-empty string naming the helper's evidence source (for example
    `"idle_monitor"`, `"inhibitor"`, `"resume_grace"`, `"logind"`, or another
    desktop's source name).
  - `idle_suspend_after_s`: optional; the desktop's own idle-suspend timeout in
    seconds, zero when it never idle-suspends. Linux reads GNOME's AC
    `sleep-inactive-ac-type` and `sleep-inactive-ac-timeout` through
    `gsettings` in a background thread every 60 seconds and publishes the
    latest readable value (a zero timeout and the `nothing` type mean never),
    so a state transition never waits for a settings read; a failed read keeps
    the previous value. A changed policy is published at once, without waiting
    for a state change or the heartbeat, because a hand-back may be about to
    act on it. Omitted until the first read succeeds. `barged` follows it for
    the idle hand-back.

- **Helper behaviour (`barged presence`):** writes on state changes and
  5-minute heartbeats. It removes the file when state is unknown. Linux waits
  for events and logs the selected idle source and available inhibitors on
  startup.

- **Linux idle sources** are tried in order using session environment and
  protocol probes. Mutter's `IdleMonitor` uses `AddIdleWatch` and
  `AddUserActiveWatch` on the same D-Bus connection. Wayland binds
  `ext_idle_notifier_v1` and a seat. Native X11 sessions use positive and
  negative XSync alarms on `IDLETIME`. The fallback is logind's `IdleHint`
  property for the active graphical session. A lost display source's reading
  is discarded before trying the next eligible source. Xwayland's counter
  covers its own server. A Wayland session falls back directly to logind when
  its compositor idle source fails. Gamescope 3.17.0 lacks the
  `ext_idle_notifier_v1` global in its Wayland server setup. Steam Game Mode
  uses logind when the global is absent and Wayland idle notifications when
  the compositor advertises it. Logind reflects only what the session
  reports and may keep an unattended session active.
  [Gamescope 3.17.0 server setup](https://github.com/ValveSoftware/gamescope/blob/e6674a98118ca7b098b98a3874b8f195ae1bf750/src/wlserver.cpp#L2264)
  [Wayland Explorer registry capture](https://github.com/vially/wayland-explorer/blob/7dee5a7638f450d8a95a1984fa1853365a33bfc6/src/data/compositors/gamescope.json)

  The packaged Linux user unit shares the host's read-only `/tmp` to reach
  local X11 sockets and display-manager authorization files. Its presence
  directory is writable.

- **Linux session and inhibition:** logind supplies `LockedHint`, `Active`
  and `PrepareForSleep`. Mutter and XSync use the counter-based
  [post-resume sequence](#protocol-and-trust). A new Wayland notification
  starts active and can take five minutes to report an already idle seat.
  On wake the helper uses the existing 60-second first idle threshold and
  post-resume sequence; a proven counter-based wake returns to the normal
  threshold on the first subsequent input. A wake on a threshold-events-only
  source (Wayland ext-idle-notify) does not assume the desk is active:
  it runs the same three-second confirmation, reading idle while the
  window runs. The seat's own two-second idle notification is the evidence:
  if it fires inside the window the wake reads idle, and if the span
  elapses with no idle crossing, input continued through the span and the
  wake reads active with `since` at the resume, holding the 60-second first
  threshold while the resume awaits its first idle transition. A wake that
  resolves idle keeps the short notification so the next resume is
  observed; the 60-second bound applies once input confirms active. So a
  Wake-on-LAN with nobody at the desk no longer reports
  active for the full threshold. Sources that cannot run the confirmation
  keep the immediate active reading on wake.
  After an ordinary idle transition, the helper waits for three seconds of
  input with no two-second idle gap before reporting active; its `since` time
  is the first resume. A shorter burst leaves the desk idle. Wayland retains
  the short idle notification after a rejected burst so it can observe the
  next resume, then restores the normal watch after confirmation. Mutter and
  XSync use the same rule with their idle counters and watches. If a counter
  is sampled while idle after a short burst has already ended, confirmation
  rejects the reading when its idle time reaches two seconds. This does not
  change startup, lock or inhibitor readings; counter-based wakes keep
  their proven path, and only threshold-events-only wakes run the
  confirmation. Logind fallback and macOS
  polling cannot observe the short gaps and keep their existing behavior.
  Wayland's `get_idle_notification` respects surface idle inhibitors, which
  report active with `source: "idle_monitor"`.
  [ext-idle-notify protocol](https://wayland.app/protocols/ext-idle-notify-v1)

  In an unlocked active session, any available D-Bus idle inhibitor reports
  active with `source: "inhibitor"`. The helper combines logind user `idle`
  block inhibitors, GNOME SessionManager `IsInhibited(8)`, and KDE
  PowerDevil `HasInhibition(4)` for the `ChangeScreenSettings` policy,
  updated on `InhibitionsChanged`. KDE routes ScreenSaver requests through
  PowerDevil. Linux also re-queries these sources every 60 seconds, so a
  missed change signal does not leave stale inhibitor state indefinitely.
  barged's own keep-awake locks are not user activity. Workstation barged
  runs as the desk user, so its `sleep:idle` lock has the same UID as the
  user's. The daemon writes its PID and process start time to
  `daemon-identity.json` in its state directory (`$XDG_STATE_HOME/barged`, or
  `~/.local/state/barged`, when `state_dir` is unset), and the helper excludes
  an idle block row only when its PID and start time match that daemon. The
  row's `who` string is ignored, since any process can name itself `barged`.
  A helper reads only the default state directory, so a daemon with a custom
  `state_dir` is not recognised and its locks read as activity, as before.
  GNOME and KDE never see barged's logind lock, so they are unchanged.
  The standard `org.freedesktop.ScreenSaver` API exposes no query for inhibit
  state. The helper uses these desktop APIs for queryable state.
  [PowerDevil policy enum](https://github.com/KDE/powerdevil/blob/v6.3.6/daemon/powerdevilpolicyagent.h#L62-L66)
  [KDE ScreenSaver forwarding](https://github.com/KDE/kscreenlocker/blob/master/interface.cpp)
  [Idle Inhibit D-Bus specification](https://specifications.freedesktop.org/idle-inhibit/latest/)

- **macOS helper:** as an explicit platform exception (since public macOS
  APIs offer no unprivileged, zero-TCC push equivalent to `AddUserActiveWatch`
  or `InhibitorAdded`/`InhibitorRemoved` and no private SPIs or Input
  Monitoring prompts are used), on macOS it pumps `CFRunLoop` on the main
  thread (required for CoreFoundation to deliver Distributed and Darwin
  notifications) while running `PresenceMonitor` on a worker thread. It
  combines event-driven listeners
  for distributed session/lock notifications (`com.apple.screenIsLocked`/
  `screenIsUnlocked`, screensaver, and session switch notifications),
  Darwin console-ownership notifications (`GUIConsoleSessionChanged`/
  `GUISessionUserChanged`, reading `kCGSSessionOnConsoleKey` and treating
  missing evidence as unknown), `IORegisterForSystemPower` sleep/wake notices
  (with the same post-resume sequence), and `SystemLoadAdvisory`, with
  cheap public snapshot queries (`CGEventSourceSecondsSinceLastEventType` and
  IOKit `IOPMCopyAssertionsStatus` for `PreventUserIdleDisplaySleep`/
  `NoDisplaySleepAssertion`) using an adaptive deadline to the 5-minute
  threshold while active and a bounded 15-second re-check interval while idle
  or inhibited. Worst-case transition latency on macOS is therefore up to one
  15-second interval when returning from idle or when a display assertion
  drops; the presence file itself is still written only on state transitions
  and the 5-minute heartbeat.
- **Verified desktop matrix (2026-12-05, Tart VMs):**
  - **GNOME (Wayland):** `Mutter IdleMonitor` + `logind` and `GNOME SessionManager`; verified input, 5-minute idle, `systemd-inhibit --what=idle`, SDL2 `zwp_idle_inhibit` (`source: "inhibitor"`), lock/unlock, and failover to `logind IdleHint` when `gnome-shell` stops.
  - **KDE Plasma (Wayland):** `Wayland ext-idle-notify-v1` + `logind` and `KDE PowerDevil`; verified input, 5-minute idle, `systemd-inhibit --what=idle`, `org.freedesktop.ScreenSaver.Inhibit` via PowerDevil (`source: "inhibitor"`, after PowerDevil's ~5-second enforcement debounce), SDL2 `zwp_idle_inhibit`, lock/unlock, PowerDevil restart clearing stale inhibitions, and failover to `logind IdleHint` when `kwin_wayland` exits.
  - **Sway (wlroots Wayland):** `Wayland ext-idle-notify-v1` + `logind`; verified input, 5-minute idle, `systemd-inhibit --what=idle`, SDL2 `zwp_idle_inhibit` (`source: "idle_monitor"`), lock/unlock via `swayidle` + `swaylock` calling logind `SetLockedHint` (`locked` / `logind`, unlock → `active` / `idle_monitor`), and failover to `logind IdleHint` when `sway` exits.
  - **Xfce (X11/Xorg):** `X11 XSync IDLETIME` + `logind`; verified input, 5-minute idle, `systemd-inhibit --what=idle`, unlocked screensaver (`xfce4-screensaver-command --activate`) keeping `active` / `inhibitor` when inhibited rather than falsely reporting `locked`, actual lock/unlock via `xss-lock` + `i3lock` calling logind `SetLockedHint` (`locked` / `logind` overriding an active inhibitor, unlock → `active`), and failover to `logind IdleHint` when `Xorg` exits. Caveats: Xfce does not activate `graphical-session.target` by default (import `DISPLAY`/`XAUTHORITY` and start the unit from session autostart), and `xfce4-screensaver` owns `org.xfce.ScreenSaver` rather than `org.freedesktop.ScreenSaver` and does not set logind `LockedHint` (its `GetActive` only indicates screensaver activation, not authentication lock).
  - **Managed macOS (Tahoe 26.6.2):** verified CoreGraphics idle past 5 minutes, VNC HID input, `caffeinate -d` and IOKit `PreventUserIdleDisplaySleep` display assertions (`source: "inhibitor"`), screen lock/unlock, fast user switch off-console (`idle`, `source: "logind"`), and managed `barged` reporting `user_active` with `user_active_via: "presence_file"`.
  - **Suspend/resume in VMs:** Tart Linux guests lack RTC wake alarms (`rtcwake` returns `EINVAL`) and Tart macOS guests reject `pmset sleepnow` (`0xe00002e2`); resume grace remains covered by unit tests and live `bazzite` wake.
- **`barged` reader:** when `presence` is set, `barged` ignores its own
  session bus and reads all non-dot `*.json` files in `presence.dir`. Files
  with `now - refreshed_at_unix_ms <= max_age_s * 1000` are fresh; any fresh
  `"active"` file makes `user_active: true`, fresh `"idle"`/`"locked"` files
  without an active or unreadable file make `user_active: false`, with
  `user_active_source: "idle_monitor"` and `user_active_via: "presence_file"`.
  Both cases also report `presence_source` with the deciding file's verbatim
  `source` string, so `barge machine status` can show
  `user active (presence: inhibitor)` instead of only `user active,
  source: idle_monitor`. With several fresh files the latest transition wins,
  breaking ties by refresh time then source name. Missing, empty, unreadable or
  stale-only directories report `unknown` (`user_active` omitted). Without
  `presence`, `barged` reads its own session directly as before.
- Power never names a method: a request carries one of sleep, restart or
  shutdown, and the daemon maps that closed set onto logind's `Suspend`,
  `Reboot` and `PowerOff`. Countdowns are bounded at one hour.
- While a remote run is active, `POST /v1/power` (sleep, restart or shutdown)
  is refused `409 run_active` and no countdown starts. Cancel the run or wait
  for it to finish, then send the action again.
- A run is refused `409 power_pending` from the moment a countdown starts until
  its action has ended. logind can delay an accepted action while another
  process holds a delay inhibitor, so logind accepting the call is not the end.
  The daemon follows logind's `PrepareForSleep` and `PrepareForShutdown`
  notices in the order its bus connection delivers them. Before each action's
  call, it sends a marker over that connection and waits for it to come back.
  Notices delivered before the marker belong to earlier actions, so they are
  never this action's. A start opens the action and the end that closes it
  settles it. An end from an earlier action is skipped, so it cannot settle a
  new one. A notice sent while the daemon is frozen by a sleep is still seen. A
  marker that does not come back within five seconds refuses the action. A sleep ends when its resume
  arrives. A restart or shutdown that logind ends without stopping the daemon
  ends in failure. A restart or shutdown that succeeds takes the daemon down
  with it. If logind has not begun the action within 60 seconds, the countdown
  is reported failed. Each ending reopens runs. A stop of the daemon ends the
  wait within 100 ms. If a subscription fails or ends, the next power action
  subscribes again. To run during a countdown, cancel it with
  `barge machine cancel`, then start the run again. Neither refusal ends
  a run.
- A build with no power backend, such as macOS, answers `POST /v1/power` and
  `POST /v1/power/cancel` with `501 unsupported` before any countdown starts.
  Its opt-in state reports `power_supported: false`. The client reports a
  power request as a refusal. Wake uses the configured Wake-on-LAN or wake
  command.
- Wake-on-LAN goes out on the LAN broadcast. Waking over Tailscale from
  outside the LAN is out of scope until a relay exists, for example another
  always-on device.

## Remote runs

Tom's ruling (2026-11-27, decision `d-4225fcad`): `barged` may receive remote
platform runs and execute commands it is sent, strictly within these limits:

- **Callers:** only callers `barged` already trusts — signed paired clients, or
  Tailscale `whois` on `allowed_nodes`, as for existing actions. Remote runs are
  guarded by their own config block (`runs.enabled`, off by default) and return
  `403 runs_disabled` when off.
- **User:** commands run as `barged`'s own unprivileged account. The operator
  must set `runs.mode` to `managed` (dedicated service account) or `workstation`
  (the owner's account) when enabling runs on any OS. The daemon keeps the
  account it starts with for all runs.
- **Trust boundary:** Linux native runs use unit isolation by default, which
  hides Barge's state, config, control credentials, registry and user-manager
  sockets, and a Landlock layer in the exec helper (below) stops the run
  signalling `barged` or connecting to sockets outside its allow-list.
  Residuals remain: a hostile native run can still access files available
  to the daemon account (the owner's files in workstation mode) and use
  the network over TCP. In workstation mode the forwarded SSH agent stays
  reachable, as ruled below. On macOS, or on
  Linux when `runs.isolation` is explicitly set to `"none"`, a native run can
  do anything the daemon account can, including
  pairing and approving clients through the [control socket](#control-socket)
  or `clients.json`. A socket, token or opt-in setting held by that account
  would not change this. The boundaries are container runs and a different
  account. A run is native when `runs.image` is unset and the request names no
  image, and always on macOS. A LAN-serving machine that runs untrusted code
  should set `runs.image`, so every run is a container run.
- **Workstation ruling (Tom, 2026-12-19):** A workstation-mode machine is
  effectively open for development access, just reached remotely, so native
  runs keep write access to the owner's files, including `~/.ssh/config`,
  `~/.gitconfig` and shell login files. Barge does not protect those from
  runs, because they would not be isolated for someone using the machine
  directly. Consequently `barged` later reads some of them outside the unit
  (submodule fetches and login environment capture), so unit isolation limits
  accidents and casual access and is not a boundary against a hostile run in
  workstation mode.
- **Native isolation (`runs.isolation`):** Linux defaults to `"unit"` in both
  `managed` and `workstation` modes; set `"none"` to opt out. `"none"` runs
  native commands as `barged`'s direct children. On macOS the default remains
  `"none"`, with no isolation, and `"unit"` is a config error. On Linux,
  `"unit"` runs each native command in its own systemd user transient unit.
  The unit hides barged's state directory, config directory, `control.sock`
  and key, `barged/logs`, the barge registry directory (`BARGE_STATE_DIR`, then
  `XDG_STATE_HOME/barge`, then `~/.local/state/barge`), and the user-manager
  sockets
  `$XDG_RUNTIME_DIR/bus` and `$XDG_RUNTIME_DIR/systemd`, and mounts
  `barged/mirrors` read-only (`ReadOnlyPaths=`) so runs keep read access for
  Git alternates without being able to alter mirror config or hooks. Those
  sockets must be
  hidden, or a run could start a sibling unit that sees none of this. The
  daemon probes that the user manager applies the hide and read-only sets at
  startup and
  before a native run. Once a probe passes it is not repeated. A refused probe
  is run again on the next native run, and a refused `GET /v1/state?runs=1`
  readiness state triggers a bounded background re-probe at most every 30
  seconds (without blocking state reads), so a user manager that was not ready
  at boot returns to normal placement without a restart. While it is refused,
  native runs fail
  with `409 native_isolation_unavailable` and a message naming the `"none"`
  opt-out; they never fall back to running unisolated. Cancel, budget and
  shutdown stop the unit and verify it is gone.
  Inside the unit, the exec helper applies a Landlock ruleset to the
  workload child before exec (the static container helper and the libc
  fallback helper carry the same raw syscalls). Connecting to a pathname
  socket created outside the run fails with `EACCES` unless the socket is
  allow-listed: the forwarded SSH agent, a `DOCKER_HOST` or
  `CONTAINER_HOST` unix socket named in barged's own settings (the
  operator's `runs.env`, or the forwarded login environment in
  workstation mode), and that phase's own daemon-created Git credential socket
  (pinned to its device, inode and owner for that phase only, never for
  another phase or run). The kache daemon socket is not granted: its path
  is derived inside a cache directory a workload routinely writes, so
  whatever socket sits there cannot be established as the daemon's;
  builds use kache daemonless or with an in-run daemon. Grants never
  derive from the run request's environment, and only single-link
  socket files are granted, pinned to the verified device, inode and
  owner at derivation time and rechecked on the opened descriptor in
  the helper (`O_NOFOLLOW` plus `fstat`), so a caller naming `/`, the
  bus, or the control socket gains nothing, and neither does a run
  that hard-links or symlinks another socket into a trusted path, or
  replaces it between runs. Signalling a process outside the run
  (including `barged`) fails with `EPERM`, and connecting to an abstract
  socket created outside the run is denied the same way, unless the
  forwarded agent is itself abstract. Sockets the run creates itself stay
  reachable, and cross-directory rename keeps working. The probe also
  requires Landlock ABI 9 or newer; below it, native runs are refused
  `409 native_isolation_unavailable` like any other probe failure. Other
  pathname sockets — Wayland, the journal, a container runtime reached
  only at its default socket — are denied inside isolated native runs, so
  set `DOCKER_HOST` or `CONTAINER_HOST` to hand a run a container runtime
  (whose containers then run outside the Landlock domain). The child also
  gets `PR_SET_NO_NEW_PRIVS`, so setuid and file-capability binaries gain
  nothing, matching the unit's unmapped root.
  Output, exit codes and artifacts match `"none"`. A run whose SSH agent
  socket, run directory, exec helper or status file sits under a hidden path
  fails as an infrastructure error at launch. Services without a container
  image run in the unit too: the exec helper reports the workload's process
  group in the status file, and readiness checks that group's listeners. A
  restarted daemon stops units an earlier one left behind, from the
  `native-units-used` marker in its state directory. Linux barged sets
  `PR_SET_DUMPABLE=0` at start whatever the setting, so same-uid processes
  cannot read its memory or `/proc` entries.
  In isolated native runs, Git defaults to `ssh -F ~/.ssh/config` when that
  file exists, or `ssh -F /dev/null` otherwise. This avoids system SSH config
  includes whose root ownership is unmapped in the unit; the owner's config and
  SSH agent remain available. An existing `GIT_SSH_COMMAND` (including one in
  `runs.env`) takes precedence. System SSH settings are therefore not applied
  by this default. Owner-created run checkouts and Cargo Git databases retain
  their mapped ownership; files owned by another uid can fail Git's ownership
  checks. Root-owned setuid helpers cannot gain root in the unit's user
  namespace, where root is unmapped; builds that require them need another run
  environment. Real-host check: the ignored `host_probe_table` test
  (`BARGE_ISOLATION_HOST_TEST=1`, optionally `BARGE_ISOLATION_HOST_TEST_SSH=1`
  for a real private Git fetch; see `crates/barged/src/runs/native_unit.rs`).
- **Isolation rulings (Tom, 2026-12-14):** (1) Accept the workstation
  residuals: native runs still reach the owner's files and the network, and
  session-bus tools do not work inside them. (2) Keep forwarding the SSH agent
  and `~/.ssh` to native workstation runs, so private git dependencies keep
  working. (3) Hide the barge registry directory from runs by default. (4)
  macOS stays as it is: no isolation. (5) Landlock in the native child
  (slice 4): fail closed below ABI 9, allow-list the SSH agent and the
  sockets above, and scope signals and abstract sockets after the
  listener test on hadron showed abstract connects denied with `EPERM`.
  The Linux canary passed with a plain
  remote `oxide check` and a build fetching a new revision of a private SSH Git
  dependency; Linux now defaults to `"unit"` in both run modes, with `"none"`
  as the explicit opt-out.
- **Command:** explicit `argv` only, with no shell.
- **Environment:** managed runs start with the service account's `HOME`,
  `USER` and system `PATH`. Workstation runs start with the owner's login
  shell environment, including `SSH_AUTH_SOCK` when available (forwarded to
  run phases and v2 submodule fetches). The daemon
  takes that snapshot at startup and refreshes it on the first run after a
  minute. Request variables, [`runs.env`](../install-barged.md#run-environment-runsenv)
  and [executor-managed variables](runs.md#request-versions) apply on top.
  Internal source sync Git operations receive `HOME`, the system `PATH`,
  `USER` and `GIT_TERMINAL_PROMPT=0`, with the checkout protections described
  in [remote execution](runs.md#remote-execution).
- **State:** `GET /v1/state?runs=1` opts in to the configured run `mode`
  when enabled, operator `labels` when present, `power_supported`,
  `sealing_public_key`, `run_mounts`, `run_capabilities` (advertising
  `"cwd"`, `"submodules"`, `"env_places"` and `"images"` when runs are enabled),
  and `native_isolation` (`{ready, reason?}`, reporting cached native-run
  readiness and the refusal reason when native isolation is unavailable).
  These additive fields are omitted from ordinary state. The [placement rules](runs.md#resolution-order)
  define how requests use labels, `run_capabilities` and `native_isolation`.
- **Post-run awake linger:** `power.keep_awake_after_s` defaults to 600 seconds,
  accepts 0–3600, and 0 disables it. On Linux, after the last active run ends,
  `barged` keeps one `sleep:idle` block lock with why `keep awake after runs`
  until the deadline. A new run cancels that linger and uses its ordinary
  per-run lock; when it finishes, the full linger starts again. `barge machine
  status` and the app request the opt-in `power=1` state field and show the
  deadline when present. Explicit sleep, restart or shutdown releases the
  linger before the action is scheduled. A daemon restart drops the lock. When
  the last lock drops, `barged` hands idle suspend back to the desktop rather
  than leaving the refused idle attempt unretried; `power.idle_suspend_after_s`
  (absent follows the desktop's own idle-suspend policy, otherwise 900 seconds;
  zero disables) sets how long the desk must be idle first. The **Keeping
  awake** paragraphs below list every condition. On macOS
  `barged` takes no idle-sleep assertion, so remote-run awake behavior is
  unchanged there.
- **Git dependency URLs:** `runs.git_https_rewrite` defaults to `true` in
  `managed` mode and `false` in `workstation` mode (when both
  `runs.git_https_rewrite` and `runs.git_https_rewrite_hosts` are unset). When
  enabled, `barged` rewrites both `ssh://git@HOST/...` and `git@HOST:...` to
  `https://HOST/...` for the hosts in `runs.git_https_rewrite_hosts`, which
  defaults to `["github.com"]`. Version 1 also sets
  `CARGO_NET_GIT_FETCH_WITH_CLI=true` (whether or not rewrites are active, so
  workstation Cargo fetches use the owner's SSH agent and `~/.ssh` via the
  `git` CLI). Caller-supplied `GIT_CONFIG_COUNT` entries remain in place and
  Barge appends the rewrite entries after them. Set `runs.git_https_rewrite` to
  `false` to disable all automatic SSH-to-HTTPS rewrites (including relay
  hosts). In phases covered by the request's Git credential relay
  (`git_relay_phases`, including v2 submodule materialisation), `barged` unions
  active `runs.git_https_rewrite_hosts` with hosts allowed by `git_relay_hosts`
  unless `runs.git_https_rewrite` is explicitly `false` (so a `workstation`
  with `git_relay` enabled in `run-targets.json` and `runs.git_https_rewrite`
  left unset still rewrites relay-enabled hosts in relay phases), leaving other
  hosts unchanged. These environment settings do not change the host's Git
  config.
- **Placement:** mirrors (`barged/mirrors`), build areas (`barged/builds`, keyed
  by repo plus slot), the shared v2 cache (`barged/shared-cache`), the v1
  container Cargo home (`barged/cargo-home/shared`),
  [service workspaces](runs.md#service-runs) (`barged/service-builds`) and
  retained logs (`barged/logs`) live only in Barge areas on the configured
  registered volume (`runs.volume`), so they count against the volume's budget
  and never fall back to the internal drive.
- **Seed cap:** `runs.max_seed_bytes` limits one streamed shallow Git pack,
  in bytes. The default is 536870912 (512 MiB). Zero disables seeding while
  keeping the binary upload endpoint available for bundles and gzip archives.
  Temporary upload and validation files use the run volume.
- **Submodule cap:** `runs.max_submodule_bytes` limits fetched Git bytes
  across one v2 run's submodule materialisation into `barged/mirrors`. The
  default is 2147483648 (2 GiB).
- **Run image:** on managed Linux machines, optional `runs.image` names the
  default local Podman image (such as `localhost/barge-run:base`, the minimal
  image built from `packaging/barged/run-image/Containerfile`). Operators can
  layer their own SDKs on this image or mount host-managed tools; see the
  [customization guide](../install-barged.md#customizing-the-run-image).
  `barged` verifies the image with
  `podman image exists` at startup, reports `{reference, id}` as `run_image` in
  opt-in `GET /v1/state` responses (`?load=1` or `?image=1`), and records the
  selected reference in `RunResult.image`. Operators can also configure
  [named image profiles](runs.md#named-run-images). Each containerized run phase executes
  inside `podman run --rm --init --userns=keep-id
  --security-opt=label=disable --entrypoint=` via `barged`'s embedded static, zero-libc
  `/.barge-exec __exec-wait` helper (requiring no shell, Python, or libc in the
  image, blocking `SIGTERM`/`SIGINT` across clone/setup, and forwarding them to
  the command's process group). The read-only source mirror and
  [v2 places](runs.md#version-2-places-and-phases) are mounted at the same
  absolute paths, as are operator-configured `runs.mounts` for v2 (read-only
  by default). Podman reads the run environment from a private input descriptor.
  The exec helper reads the same descriptor when values need a format that
  preserves newlines. Run images are used locally without registry pulls.
  V1 mounts its work tree, target dir and temporary directory at their host
  paths. It mounts `~/.rustup` read-only.
  `--security-opt=label=disable` lets enforcing
  SELinux hosts (such as Bazzite) access bind mounts without relabeling host
  files. Config, state and run-volume paths are refused as operator mounts.
  For v1, the host `~/.cargo` directory itself is never mounted; instead, `barged` mounts one volume-wide shared Barge-managed Cargo
  home (`barged/cargo-home/shared` on `runs.volume`, held `Mode::Shared`)
  read-write at `~/.cargo`, pre-creates host `~/.cargo`'s cache directories
  (`registry`, `git`) and lock files (`.package-cache`, `.package-cache-mutate`,
  `.global-cache`), and bind-mounts those read-write on top. Other enumerated
  non-credential entries (`bin`, `config.toml`, `config`, etc.) are read-only.
  The run fails closed if `~/.cargo` cannot be read. The shared home preserves
  new top-level Cargo files across all repositories and slots and guarantees one
  stable lock inode across concurrent slots and host Cargo, while keeping
  existing credentials, atomic replacements, and newly created `credentials.*`
  variants completely outside the container's mount namespace. Exit codes and
  signals are preserved separately through a single-file `/.barge-status` mount
  read from a pre-opened parent descriptor (immune to `TMPDIR` removal or path
  unlinking), and cancel, budget expiry and daemon shutdown stop the container
  by name (`barge-run-tc-<id>`, `barge-run-fetch-<id>`, `barge-run-prep-<id>`,
  `barge-run-cmd-<id>`) so
  no container is left behind.
  On Linux every podman call (image checks, `run`, `stop`/`kill`/`rm`) runs as a
  transient user unit, `systemd-run --user --pipe --wait`, so rootless podman
  works under `barged`'s own sandbox. A run's unit shares its container's name
  and carries `KillMode=mixed`, a runtime deadline, a stop timeout and a
  description. It runs outside the daemon's sandbox. Cancel, budget
  expiry and shutdown stop the unit until its `systemd-run` client has exited,
  then check the unit is inactive and remove the container until it is verified
  gone. A run that cannot be verified reports an infrastructure failure. At every
  start `barged` stops leftover `barge-run-*` units and removes containers
  labelled `io.barge.owner=barged` that an earlier daemon left behind. It refuses
  to start if that cannot be verified, so the service manager retries. When a
  stop fails, the container is killed and removed; direct runs repeat that about
  once a second until the client exits. Startup records `podman-runs-used` in the
  daemon state directory when any run image is configured. Without the marker, startup does not call the user manager or podman at
  all, so a fresh install starts even with the tools installed and the manager
  down. With the marker, a tool missing from `PATH` or a failed check refuses
  startup. Off Linux, podman runs directly and startup does not clear its runs.
  On Linux, native runs default to transient units outside `barged`'s sandbox.
  Only native runs with `runs.isolation: "none"` inherit the daemon's own
  sandbox: while `ProtectKernelTunables`, `ProtectKernelModules`,
  `ProtectControlGroups`, `LockPersonality` or a non-empty `ReadWritePaths`
  remains in force, rootless Podman started from that non-isolated native run
  cannot create its pause user namespace (`newuidmap` cannot write `uid_map`),
  even though container runs through transient units still work. The
  workstation `runs.conf` drop-in resets all five for the explicit opt-out; see
  [installing `barged`](../install-barged.md#workstation).
- **Sealed secrets and Git credential relay:** `barged` persists a static X25519
  sealing key (`sealing.key`, mode `0600`) in its state directory and reports
  its public key in signed state. Version 2 runs accept optional
  `sealed_secrets` (X25519 + HKDF-SHA256 + XChaCha20-Poly1305 bound to the run
  ID, machine ID and request digest, with replay refusal) and `git_relay_phases`.
  `barged` decrypts secrets into memory only, presents each secret only in its
  granted phases (`env`, `0600` files in a `0700` phase runtime dir, or an
  ephemeral `0600` Unix-socket Git credential helper), answers on-demand Git
  relay requests over `POST /v1/runs/<id>/git-credential`, redacts secret values
  and their base64 encodings as `[secret:NAME]` on a best-effort basis, and
  removes phase files and sockets as each phase ends. See
  [secrets and Git credential relay](runs.md#secrets-and-git-credential-relay).

Run metadata uses versioned JSON documents (`barge.run-have-request/1`,
`barge.run-upload-request/1`, `barge.run-start-request/1`,
`barge.run-stream-event/1`, `barge.run-git-credential-request/1`,
`barge.run-cancel-request/1`, `barge.run-finish/1`, `barge.run-log/1`):

1. `POST /v1/runs/have` checks which commits the repo's bare mirror has.
   Clients opt in to binary source uploads with `POST /v1/runs/have?source=1`.
   Its response adds `max_seed_bytes` when the daemon supports binary uploads.
2. `POST /v1/runs/upload` accepts the original base64 bundle, tar archive and
   patch fields. `POST /v1/runs/upload-source` accepts a fixed-length binary
   body. It starts with a four-byte big-endian metadata length (up to 64 KiB),
   then a strict `barge.run-source-upload/1` JSON document, the raw source
   (`bundle`, `seed` or `archive_gzip`), and an optional raw patch. The metadata
   carries the request ID, repo and the length of each payload. Seed metadata
   also carries the base and shallow boundaries. The `x-barge-upload-sha256`
   header is the SHA-256 of the whole body as lowercase hex. Paired callers
   sign that digest with the usual path, timestamp and nonce. The daemon checks
   caller's signature before reading the payload and verifies the digest before
   applying it. Retries reuse the same request ID and bytes with a fresh nonce.
   The other endpoints take the same header from current clients. An older client signs that upload over its body alone, so the
   daemon reads it only within ten minutes of a signed `have` from the same
   client and address, then checks the signature. Someone who can send from
   that address in that window, knowing the client ID, can make the daemon read
   a body it will then refuse.
   The commit probe and both upload endpoints share four slots, at most three
   per source, taken after the caller is checked, and return
   `503 service_unavailable` above that.
3. `POST /v1/runs/start` enforces slot exclusivity (refusing a second concurrent
   run on the same repo plus slot with `409 slot_busy`), holds the slot's build
   area root exclusively, validates any relative `cwd`, checks out `base`,
   applies any staged patch with `git apply --index`, rejects submodules
   (`.gitmodules` or gitlink entries) for v1 runs and v2 runs without
   `"submodules": "checkout"`, rejects Git LFS pointers as `Infrastructure` at
   `Syncing`, and verifies `HEAD` plus `git write-tree` matches
   `expected_tree`. When `"submodules": "checkout"` is set on a v2 run,
   `barged` checks out each gitlinked submodule at its recorded commit into
   `Preparing` (up to depth `4`, enforcing `runs.max_submodule_bytes`) before
   resolving relative `cwd` and running `prepare`; when `cwd` is outside
   submodules or submodules are off, `cwd` resolves immediately after checkout
   (refusing missing paths, non-directories, symlink escapes and `.git`). The
   start response advertises stream keepalives with `x-barge-run-keepalive: 15`.
4. `GET /v1/runs/<id>/stream` streams stage changes (`Syncing`, `Toolchain`,
   `Fetching`, `Running`), live stdout/stderr chunks and the terminal `Finished` event as
   chunked HTTP NDJSON on a dedicated connection thread. Each stream numbers
   its events from 1. When no event is sent for 15 seconds, a `Syncing` stage
   event keeps the stream alive; the client ignores `Syncing` events. Caller
   disconnect or `POST /v1/runs/<id>/cancel` signals the run's own process group (`SIGTERM`
   then `SIGKILL`) and reports `Cancelled`; exceeding `budget_ms` (including
   during the `Toolchain` probe or while a background descendant holds
   stdout/stderr open) kills the group and reports `BudgetExpired` (or
   `Infrastructure` at `Toolchain` if the probe expired). Once finished, the
   in-memory event buffer is released and late stream requests replay the
   retained merged on-disk log in 4 KiB stdout chunks followed by `Finished`.
5. `GET /v1/runs/<id>/result` returns the final `RunResult`, and
   `GET /v1/runs/logs/<id>` fetches the retained full log by `LogRef`. Logs and
   finished run records are retained for `runs.log_retention_s` (default 7 days)
   and pruned automatically. An `Infrastructure` failure before a log file is
   created carries an empty-digest `LogRef` whose fetch returns `404`.
6. Declared outputs are collected after the command ends, whatever its outcome,
   and kept with the log. `GET /v1/runs/outputs/<id>/<index>` streams one
   collected output as raw bytes, with its size and digest in the response. The
   request's total cap may not exceed `runs.outputs_max_bytes` (default 1 GiB).
   The rules and statuses are in [declared outputs](runs.md#declared-outputs).

**Keeping awake:** `barged` takes one logind `sleep:idle` block lock per
active run (`Inhibit`, who `barged`, why `remote run <id>`). It is held from
sync to the end of the run, including cancellation, budget expiry or a stream
disconnect (which cancels the run). When the last run ends, the daemon keeps
one lock with why `keep awake after runs` for `power.keep_awake_after_s`
seconds (default 600, maximum 3600; 0 disables the linger). It releases that
lock at expiry. A new run takes its per-run lock before dropping the linger
lock, then starts a fresh linger when the last run ends. A daemon restart drops
the lock because logind releases it with its descriptor. A refused lock is
logged and the run continues without it. Explicit power actions are refused
while a run is active; after the last run, the sleep, restart or shutdown path
releases the linger before scheduling the action, so callers can still act at
once. The lock stops idle suspend only. A desktop-owner workstation unit
receives the `sleep:idle` block lock without a polkit rule (observed on the PC,
systemd 262, 2026-11-28), whereas a sessionless system service account in
managed mode is refused the lock without polkit permission (observed on
Bazzite, 2026-12-02); `packaging/barged/50-barged-power.rules` grants
`org.freedesktop.login1.inhibit-block-sleep` and
`org.freedesktop.login1.inhibit-block-idle` for that account (see the
[install guide](../install-barged.md#5-grant-exactly-the-three-power-actions)).

On macOS, `barged` takes no idle-sleep assertion, so the linger does not change
workstation mode there.

**Handing idle suspend back:** logind does not retry an automatic idle suspend
that a `sleep:idle` block inhibitor refused; it waits for the user to become
active and idle again. So the machine stayed awake for hours after barged's
last run on bazzite (observed 2026-12-05/06): the desktop's 15-minute attempt at
20:26 and 20:42 was blocked and never repeated, because nobody touched the desk.
When the last keep-awake lock drops — the linger expires, the last run ends
with `power.keep_awake_after_s` 0, or an explicit power request releases the
linger — `barged` therefore requests its ordinary sleep countdown itself. It
fires only when all of these hold:

- the configured desktop presence reports the desk idle, with no `unknown`
  reading counting as idle;
- the desk has been idle for the threshold in force (below), and the threshold
  is not zero;
- no other application holds a `sleep` or `idle` **block** inhibitor in
  logind's `ListInhibitors` (games, streams and media keep the machine up in
  their own right). barged's own locks, matched by PID rather than by name,
  and `delay`-mode inhibitors do not count, and an unreadable list declines
  rather than guessing;
- no run, service run, client presence hold or power countdown is active.

The countdown uses the same path as `POST /v1/power` and the same polkit rule,
so `barge machine status`, the app and `barge machine cancel` see and can stop
it. It is not one-shot: while the countdown runs, `barged` re-reads the desk,
the inhibitors and the work every five seconds and cancels its own countdown
(`POST /v1/power/cancel` semantics) when anything argues against it — a
returning user, a client hold, a newly started game or stream, new work, or an
idle period that restarted. The countdown also runs one final check immediately
before logind is asked to suspend, so a condition that changed after the last
sample still withdraws the sleep instead of suspending under a returning user.
A requested power action takes the same lock as run admission and the sleep
request. Run admission and the sleep request share one lock, so a run cannot be admitted
between the work check and the sleep. A run or service start always wins over
the hand-back: it withdraws the hand-back's countdown and is admitted, where a
caller's explicit power countdown is still refused. A run admitted during the
wait ends the hand-back. A desk that is idle but not yet for the threshold is
re-checked on a bounded timer (`barged` wakes at the threshold, and at least every
minute), not in a busy loop. A wait or countdown that spans a sleep ends too, so
a resume is never suspended straight back: logind's sleep and resume notices
catch a sleep of any length, a replaced notice subscription counts as a break
even when the notice count looks unchanged (so a loss and reconnection between
two readings cannot hide a sleep), and a wall-versus-monotonic clock gap of over
two minutes is an additional signal. When the daemon cannot follow those notices
at all — the subscription failed or its stream ended — it does not hand idle
suspend back rather than guess, and logs `the machine's sleep notices are
unavailable`. The next lock release tries again. Each request,
withdrawal, cancellation, decline and its reason is logged.

The threshold is resolved in this order: an explicit
`power.idle_suspend_after_s` (zero disables the hand-back); otherwise the
desktop's own idle-suspend policy; otherwise 900 seconds. In a managed install
`barged` cannot read the desktop user's gsettings, so the policy arrives in the
`idle_suspend_after_s` field of the presence file the `barged presence` helper
writes from GNOME's AC type and timeout, and it is re-read on every hand-back
step. A desktop set to `nothing`, or to a zero timeout, therefore keeps the
machine awake unless the operator sets a value explicitly. A workstation unit
reads the same policy through `gsettings` itself, and with no readable policy
the default applies. GNOME's `sleep-inactive-ac-timeout` is a signed int32,
which `gsettings` prints as a bare number; `barged presence` and the daemon
accept both that and the `uint32` form, and ignore a negative or unparsable
value. One desktop that never idle-suspends outranks another
that does.

On macOS `barged` takes no assertion and gains no hand-back, so nothing changes
there.

**V1 machine prerequisite:** repositories with `rust-toolchain.toml` or Rust
commands require a user `rustup` install in `~/.cargo/bin`. Provisioning
`rustup` itself is out of scope for `barged`; a missing `rustup` or toolchain
installation failure is reported as `Infrastructure` at the `Toolchain` stage.

## Discovery and pairing

Status: daemon and CLI step built; the Mac app and Decky plugin UIs follow
against this protocol.

Tom, 2026-11-20: for release, the Steam Deck plugin and the desktop app find
machines on the network themselves, with no manual entry of hosts, MACs or
keys.

### Discovery

- `barged` advertises `_barged._tcp` over mDNS (DNS-SD) on its LAN address.
  TXT records carry:
  - `id`: stable random machine ID (32 lowercase hex characters created on first start)
  - `name`: display name (from config `name`, defaulting to the short OS hostname)
  - `mode`: `"lan"`
  - `version`: `"1"` (protocol version)
  - `tailscale`: the node's MagicDNS name, when the tailnet side is up at start
    (optional; see [networks](#networks-and-listeners))
  On Linux it registers through Avahi over D-Bus (`org.freedesktop.Avahi`),
  which ships with the OS; no new service is installed. If Avahi is absent,
  `barged` logs once and keeps serving.
- `GET /v1/state` (`barge.machine-state/2`) also reports `machine_id`, the
  bound interface's `mac`, and that interface's `broadcast` address. A client
  records them at pairing, so Wake still works when the machine is off and not
  advertising.
- Clients browse `_barged._tcp` themselves and list each machine they find
  that they haven't paired, with an Add button. They can't lean on the
  system resolver: SteamOS doesn't resolve `.local` names (found setting up
  the Deck on 2026-11-20), so the client carries its own mDNS browser and
  connects to the address it found. A matching ID makes a new address a
  candidate. The client follows it after proving the daemon's identity as
  described under [routes](#routes).
- A found machine is matched to a registered record by the first rule that
  hits:
  1. the machine ID;
  2. the MAC the found machine reports on `GET /v1/state`, read without
     credentials. A LAN daemon refuses an unsigned read, so this rule matches
     only a daemon that answers one;
  3. the record's hostname resolving to the found address, on the same daemon
     port;
  4. the record's hostname equal, ignoring case, to the SRV host (for example
     `Linux-PC.local`).
  Rules 2 to 4 consider only records with no ID yet. A record that holds another
  ID is a different machine, so it is listed as found and never matched by name,
  address or MAC.
- Verified `GET /v1/state` backfills a registered machine's ID, MAC and
  broadcast where the record lacks them. A record with an ID keeps it. A
  different ID is reported and the found machine is listed separately.

### Pairing

Each client gets its own key, so adding or removing one never touches the
others. Any existing `key_file` shared key becomes the first entry of the list
(`id = "legacy"`, `name = "legacy"`) on upgrade, so existing clients keep working.

1. The client generates a fresh ephemeral X25519 key and sends
   `POST /v1/pair` (`barge.pair-request/2`) with `client_name` and a
   lowercase hex `commitment` computed as
   `SHA-256("barge-pair-commit-v2\0" || client_public)`, using the raw
   32-byte public key. The daemon replies `202` (`barge.pair-response/2`)
   with `request_id`, its own ephemeral `public_key` in lowercase hex
   and `expires_at_unix_ms` (ten minutes from creation).
2. After receiving the daemon key, the client sends its lowercase hex
   `public_key` to `POST /v1/pair/<id>/reveal` (`barge.pair-reveal/2`).
   A matching reveal makes the request eligible for approval and returns
   the same status document as polling. Before the reveal, approval is
   refused and the request is absent from the pending list.
3. Both sides reject non-contributory X25519 outputs and derive the shared
   client key with HKDF-SHA256. The input is the X25519 shared secret,
   the salt is `client_public || daemon_public` (raw bytes), the info is
   `barge-pair-v2`, and the output is 32 bytes. The displayed code is
   the first four bytes of
   `SHA-256("barge-pair-code-v2\0" || client_public || daemon_public)` as
   a big-endian unsigned integer, reduced modulo one million and padded to
   six decimal digits. Both public keys are fixed before the client's
   reveal, so substitutions require guessing the code for that attempt.
4. The client polls `GET /v1/pair/<id>` (`barge.pair-status/1`). Approval
   returns `client_id`. The client uses it and the derived key to verify
   `GET /v1/state`, then pins the machine ID and static sealing public
   key from that response in `machines.json`. A valid signature and the
   same pinned identity are required on later state reads.

A request waits ten minutes for a decision (`PAIR_TTL_MS` in
`barge-machine`; the CLI's default wait, the app's session and the desktop
notification derive from it). The daemon holds at most 16 requests awaiting a
decision, four from one source address. What the longer window changes for
security (it was two minutes):

- A request someone else on the LAN made stays approvable for longer, and can
  hold one of those places for longer: four addresses can fill all sixteen for
  ten minutes. Approving still needs a matching code, and each attempt's chance
  of guessing it is unchanged.
- Cancelling on the requesting side does not withdraw the request. Older CLI
  builds also stop waiting after 125 seconds. Approving an abandoned request
  adds a client whose key nobody holds; remove it with `barged clients remove`.

The wire protocol is unchanged, so older clients pair as before.

Desktop notifications from one address replace each other, and only
the action on the newest counts; earlier requests can still be approved from the
other places below. A pairing notification asks to stay until it is closed
(critical urgency, no auto-expiry). When its request ends, wherever it is
decided or if it expires, the same card first shows the outcome for five
seconds: "Pairing approved", "Pairing denied", "Pairing request expired",
"Pairing request superseded" when a newer request replaced the notification so
the action was ignored, or "Pairing decision failed" with a next step to run
`barged pair` when the decision did not save or no longer applied. A failed
decision never claims approved or denied; a request that returns to pending
after a failed save stays decidable in a terminal until it expires. The card
shows the device name, no code and no buttons. Then `barged` closes it. Only the
request a notification shows can end it, so deciding or expiring an earlier
request leaves the newer prompt up, and a newer request that arrives during
those five seconds takes the card over. A graceful stop of `barged` does not
yet replace the card, so it stays until dismissed. It carries the
`desktop-entry` hint `barged`, so a service that names notifications from the
sender's desktop entry (quickshell's history view does) shows `barged` instead
of a blank name; the install guide puts the matching
`packaging/barged/barged.desktop` beside the user unit.

Existing registrations learn a `pinned_tofu: true` pin on the first
MAC-verified state read after both sides upgrade. This trusts whoever already
holds the stored client key. Re-pairing with v2 and comparing the code
establishes a fresh client key and sets `pinned_tofu: false`. Re-pair with the
same machine ID after an intentional sealing key rotation. Re-register a
replacement daemon that has a new machine ID.

Legacy v1 is enabled by default for older pairing clients. It sends
`public_key` in the initial `barge.pair-request/1`, returns
`barge.pair-response/1`, and uses the v1 HKDF and code domains. An
interceptor can choose a key after seeing its peer's key, so the v1 six
digits provide weaker assurance. Set `refuse_legacy_pairing: true` in the
daemon config once pairing clients support v2. Existing paired requests
continue to work after v1 pairing is disabled. New Barge clients initiate v2.

| Fixed pairing vector | Value |
| --- | --- |
| Client secret | `77076d0a7318a57d3c16c17251b26645df4c2f87ebc0992ab177fba51db92c2a` |
| Client public | `8520f0098930a754748b7ddcb43ef75a0dbf3a0d26381af4eba4a98eaa9b4e6a` |
| Daemon secret | `5dab087e624a8a4b79e17f8b83800ee66f3bb1292618b6fd1c2f8b27ff88e0eb` |
| Daemon public | `de9edb7d7b7dc1b4d35b61c2ece435373f8343c85b78674dadfc7e146f882b4f` |
| v2 commitment | `3aea9664b1e19c32e2b34574162cbbdaa2b0c5bc5e280bf55bf627acd9e04563` |
| v2 key and code | `a405a97d11abae39d350ef5611bf08e9b9607f5ec4725cb8f16712852b87bc70`, `249111` |
| v1 key and code | `18d60e9b82dc130c6972596a7b47f3c1381520faa8704ded8429c85231323ea8`, `340092` |

Where approval happens (Tom, 2026-11-20: a seamless experience needs a UI on
the PC, not a terminal):

- **On the PC, in Gaming Mode:** the Barge Decky plugin, installed on the PC
  as well as the Deck, shows "Steam Deck wants to pair" with the code, and
  Approve or Deny. The PC runs Decky Loader, so this reuses the plugin; on
  the PC it talks to its own `barged` over the
  [control socket](#control-socket).
- **On the PC, in Desktop Mode:** `barged` sends a desktop notification with
  the code and Approve and Deny actions, through the session's
  `org.freedesktop.Notifications` service (no-op when absent). It already runs
  as a user unit in that session.
- **From a paired client on the LAN**, use the Mac app or run
  `barge machine approve <name> [request]` or `barge machine deny <name> [request]`.
  Omit the request ID to see pending requests and their verification codes.
  Check the code against the requesting client before entering its ID.
- **On the daemon host**, `barged pair` uses the control socket and can approve
  the first client. It asks about what is pending, and if nothing is yet it
  says so and waits, so pairing can start on either machine first (keys typed
  while it waited are discarded). With one request it asks a yes/no question
  naming the client and code: `y` approves, `n` denies, Enter leaves it
  pending. With several, typing a request's code approves it, and a list number
  or request ID asks the yes/no question for that one. A typed code that
  matches no request asks again. Nothing approves by default.
  `barged pair --approve` asks only to approve (`--deny`: only to deny) and
  exits if nothing is pending; `--yes` and `--request` are for scripts.
  Without `--config` or `--socket`, `pair` and `barged clients` read the
  per-user config (`~/.config/barged/config.json`, or
  `$XDG_CONFIG_HOME/barged/config.json` when that variable is absolute) first
  and `/etc/barged/config.json` second, naming every path tried when neither
  exists; the daemon itself still defaults to `/etc/barged/config.json` only.
  An explicit `--config` is used as given. On Linux, when no config is found
  and no `--socket` was given, `pair` tries the documented managed control
  socket `/run/barge-control/control.sock` if it exists; the daemon still
  admits only its own account and configured owner by uid. `--socket PATH`
  names a control socket directly, for a managed host whose socket is
  elsewhere.
- **On the requesting side**, `barge machine pair` prints the code, says to
  compare it, names `barged pair` as the fallback to the notification, counts
  down the minutes left, and says how to try again if the request expires. The
  app's pairing dialog says the same. Both count down on their own clock and
  fall back to the whole lifetime if the two machines' clocks disagree.
- **Also over the control socket:** `barge machine approve|deny` for an
  unpaired record that names this machine by any of its names or addresses,
  wherever the config puts the socket. The app asks only machines it is paired
  with for pending requests, and signs its decisions.
- `barge machine clients <name>` (`GET /v1/clients`) and the app's details
  dialog list a machine's paired clients and can revoke one (`barge machine
  revoke <name> <client>`, `DELETE /v1/clients/<id>`, or locally `barged
  clients remove <id>`).
- Out of scope: discovery across networks (Tailscale has its own names) and
  pairing over Tailscale, which already identifies callers through `whois`.

#### Control socket

A LAN `barged` serves a Unix socket, by default `control.sock` in its state
directory, mode `0600`. It speaks the same HTTP and answers only
`GET /v1/pair/pending`, `POST /v1/pair/<id>/approve` and
`POST /v1/pair/<id>/deny`, `POST /v1/presence/allow` and
`POST /v1/presence/auto`, without authentication headers, under the same
`Origin` and `Host` rules as TCP. The daemon checks the connecting process's uid
(`SO_PEERCRED` on Linux, `getpeereid` on macOS) and admits its own account.

A local client learns the path from `GET /v1/control-socket` over TCP
(`barge.control-socket/1`, with a `socket` field). It needs no signature and
answers only a caller connecting from this machine; others get `404`. `barge`
asks only a record that resolves to this machine, so another host cannot send
it to a local socket.

A managed host also admits the desktop owner, with both set:

```json
"control": {"socket": "/run/barge-control/control.sock", "owner": "alice"}
```

The operator makes the directory mode `0750`, owned by the daemon account and
its group, and adds the owner to that group; `barged` refuses a directory open
to other accounts, and makes the socket `0660`. Reaching the socket is not
enough: another member of the group is still refused by uid.

A sandboxed systemd user unit runs in a user namespace, where a caller's uid
need not be the account database's: another account can read as `nobody`, or as
the owner's number. `barged` refuses to start with `control.owner` set unless
every uid maps to itself. The managed install's
[drop-in](../install-barged.md#pairing-approval-for-the-desktop-owner) turns off
the unit settings that create the namespace.

Run containers don't see the socket. A container runs as the daemon's uid, so
`barged` refuses to build one whose mounts, automatic toolchain mounts and
`runs.mounts` alike, would include the socket or key file, or would hold or come
from inside the state or config directory. Keep the config in a directory of its
own: one in the home directory refuses every mount from home. Non-isolated
native runs (the macOS default or Linux with `runs.isolation: "none"`) can
reach these files. Linux native runs default to unit isolation, which hides
them; see the [trust boundary](#remote-runs) for its remaining host access.

### Rulings

Tom, 2026-11-20, approving this design:

- Approval happens on the PC through the Decky plugin in Gaming Mode and a
  desktop notification in Desktop Mode, and from any paired client.
- The current shared key migrates into the per-client list automatically, so
  the Mac and the Deck keep working without pairing again.

## UI

The Barge app is specced in [app](app.md): a menu-bar app built with Tauri,
Poodle and Longhorn, covering Machines and Storage in its first release.

## Repository layout

- `crates/barge-machine`: machine registry, Wake-on-LAN, protocol types and
  the client, shared by the CLI and UI.
- `crates/barged`: the daemon (Linux first), with its unit, polkit rule and
  example config in `packaging/barged/`.
- `crates/barge-cli`: the `barge` binary, which carries the machine verbs
  beside the storage ones.
- [`apps/barge-app`](app.md): the menu-bar app.

## Build order

1. **Built:** machine registry, Wake-on-LAN and protocol types in
   `barge-machine`; `barge machine add|set|list|remove|wake`.
2. **Built:** `barged`: state and power with countdown and cancel, the
   allowlist and Tailscale `whois`, logind over D-Bus, the client in
   `barge-machine`, `barge machine status|sleep|restart|shutdown|cancel`, the
   systemd unit and polkit rule in `packaging/barged/`, and the
   [install guide](../install-barged.md) for Linux.
3. **Built:** LAN pairing and authenticated requests, with no Tailscale required.
4. **Built (2026-11-21):** Tailscale alongside the LAN: the combined config, the
   tailnet listener, and the routes the CLI and app try. The PC's config and the
   deploy follow the merge.
4a. Discovery and per-client pairing, designed in
   [discovery and pairing](#discovery-and-pairing): `barged` and the CLI
   first, then the Mac app and the Decky plugin.
5. The Barge app: see [app](app.md#build-order).
6. Retire MoonDeck Buddy on the PC. This changes host software, so it needs
   Tom's go-ahead. The Steam Deck needs a `barged` client first, or loses
   remote control until it has one.

## MoonDeck Buddy scope

Tom used MoonDeck Buddy on the Steam Deck only for remote control of the PC
(2026-11-18), so `barged` replaces it entirely. No game-launch features carry
over. The Steam Deck becomes a client of `barged` once a client exists for it.
