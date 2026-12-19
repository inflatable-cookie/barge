# Barge app

Status: Four-area structure built (Storage, Machines, Work, Network) plus Settings, following Tom's 2026-12-06 surface ruling. Machines cards follow Tom's 2026-11-19 and 2026-11-20 rulings (instant wait, one countdown, one actions menu, mDNS discovery, six-digit pairing, approval prompts, paired clients). Storage includes areas, root details and a read-only cleanup preview. Layout, bindings, survey, moves and general notifications remain planned.

The Barge app is a macOS menu-bar app covering Barge's four product areas:
Storage, Machines, Work, and Network ([surface](contracts/surface.md)). It sits
next to the CLI and never replaces it. Everything the app does, the CLI can
also do, and both go through the same library code.
Use `barge --version` in the terminal to identify the installed CLI, which
can be installed separately from the app. Settings shows the app's own version
and build commit, stamped the same way.

## Decisions (Tom, 2026-11-18)

- **Stack:** Tauri, with [Poodle](https://github.com/inflatable-cookie/poodle)
  (`poodle-core` and `poodle-svelte`) for the UI and
  [Longhorn](https://github.com/inflatable-cookie/longhorn) for the app
  backbone and services. Visual tokens, themes and components come from
  Poodle; Barge defines no visual system of its own.
- **Form:** a menu-bar app, with a window opened on demand.
- **First release:** Machines and Storage.
- **Agent control:** Longhorn's agent-control surface is useful for testing
  the UI, but not needed to use Barge. It's added when there's time.

The first design pass (barge PR #81) contributed the interaction rules below.
Its visual system is replaced by Poodle.

## Decisions (Tom, 2026-11-19)

Tom ran the app after the machines menu (PR #96) and asked for:

- a menu that shows only what the operator can click now, not disabled
  entries for every action;
- no "This Mac" in the menu or the window, and no awake line for this Mac;
- a card per machine in the window, with the actions that apply at that
  moment, in the style of MoonDeck Remote;
- a visible waiting state after a power action, not a return to "unavailable"
  until the next poll.

After reviewing those cards (PR #103) the same day, Tom asked for:

- a profile-card layout: Wake and Sleep as a large icon button in the avatar
  position, everything else to its right, and Restart, Shut down and Moonlight
  as small icon buttons;
- details in a modal or a page, not a revealer, which also broke the grid;
- a roomier grid, so a card isn't squashed;
- no native title bar: floating traffic lights over a top strip that drags the
  window;
- a fix for "Last observation: in 5s".

After using the cards once more (PR #106) Tom asked for:

- the wait to show as soon as a button is clicked: the wake packet went out at
  once, but the card sat unchanged for 3–4 s;
- a countdown shown once, not in the label and again under the button;
- the small action buttons consolidated into one `[...]` menu at the card's top
  right, because a sleeping machine's single icon claimed a whole row;
- the card down to the height of its power button and text.

## Decisions (Tom, 2026-12-06)

Tom approved the four-area product map ([surface](contracts/surface.md)):

- **Sidebar:** Storage, Machines, Work, Network, Settings. `Activity` is
  replaced by `Work`.
- **Menu bar:** one summary line per area opening its view, above the existing
  per-machine actions.
- **Labels:** follow the surface wording — VM "Shut down" becomes "Stop"
  (physical machines keep "Shut down"), and the presence switch stays readable
  ("Allow runs while active") while mapping to `allow-runs`.
- **Work and Network:** first releases are read-only plus the obvious safe
  actions (service Stop, Renew, Copy URL; container lease Release; HTTPS route
  Open in browser). All data comes through Tauri commands calling the Rust
  libraries directly.
- **Storage:** shows free space against reserve and floor, RAM volume state
  (treating "no RAM volume" as a normal state), scratch use per project,
  doctor findings, and a quiet line for the last housekeeping run (prominent
  only on failure), including straggler counts/bytes and mode. A prune dry-run
  preview is deferred to a later release. Global agent-skill management (`barge
  skill install|uninstall`), account scratch defaults (`barge scratch
  defaults`), `AGENTS.local.md` retirement (`barge init --remove`), and
  housekeeping schedule budgets stay CLI-only: they configure operator-managed
  maintenance jobs rather than routine menu-bar controls.

Tom chose **Grouped overview (option A)** in the design pass. The main
window leads with each area's status and exceptions, then full-width groups of
comparable rows. Selecting a row opens its detail dialog.

### Grouped overview

- Rows are 48–52 pt high with an optional type icon, a 13–14 pt semibold
  name, and one 12 pt context line. A text-labelled Poodle StatusIndicator
  carries state. One comparable value sits at the right in tabular numerals.
  Use IEC sizes with a space before the unit and at most one duration per row.
- Use iceberg and midnight. The page title is 22–24 pt and the detail title is
  16–18 pt. Use 12 pt group labels, a 24–28 pt content inset and 16–20 pt
  between groups.
- Detail shows full names, facts and explicit actions. Stop and Release follow
  the facts and keep their target-specific confirmations. Closing detail returns
  focus and scroll to the selected row.
- On first read, show group placeholders. Keep earlier rows during refresh and
  mark them stale on failure. Offer one Retry with expandable diagnostics.
  Use one-line empty states. Observation ages use the window's advancing
  clock. An unavailable probe does not establish a stopped gateway or an
  empty roster.

## Form

- **Menu-bar icon:** a monochrome template image opens a native menu with the
  four area summaries, each registered machine with only the actions its state
  offers, Open Barge, Settings and Quit. The menu updates while Barge runs.
  Its contents are described under [Native menu](#native-menu).
- **The app is never reachable only through the menu bar.** macOS parks menu-bar
  items off-screen when the space beside the notch is full, so:
  - the window opens when the app launches, controlled by the "Show window at
    launch" setting (on by default);
  - launching the app again while it runs reopens the window (macOS
    `RunEvent::Reopen`);
- **Window on demand:** also opened from the menu. Closing the main window
  (red close button or Cmd+W) destroys it, hides the Dock icon and leaves the
  menu-bar app running (`ActivationPolicy::Accessory`). Open Barge, Settings,
  Storage or macOS Reopen builds or shows the window again and restores the
  Dock icon (`ActivationPolicy::Regular`). Quit in the menu, Cmd+Q, and the
  app's explicit quit command exit the process.
  An unbundled dev build has no bundle icon, so the app sets the Dock icon
  itself on every switch to Regular, again shortly after (the Dock creates the
  tile asynchronously), and once more when AppKit has finished launching,
  which otherwise resets it to the generic executable icon.
- **Launch at login** is a setting, off by default.

### Window

On macOS the window has no title bar (`titleBarStyle: Overlay`, title
hidden). The native traffic lights float in a 40 px strip along the top, inset
from the corner over the sidebar, and keep their hover glyphs, full screen and
accessibility. The whole strip is the drag region (`data-tauri-drag-region`),
above the sidebar and the content alike; nothing interactive sits in it, and no
content sits under the lights. The "Barge" title sits in the strip, vertically
centred with the traffic lights and just to their right; it is part of the
drag region and takes no pointer events, so the whole strip keeps dragging.
The title's 90 px left margin and the native lights' `(18, 22)` position are
paired in the renderer CSS and Tauri window command.
The sidebar and the content share one top inset below the strip
(`--top-inset`), so the first navigation item and the page heading share a top
line. Other platforms keep their decorations.

### Native menu

Four clickable area summary lines sit at the top, each opening its view. Below
them, each registered machine has a disabled header and only the clickable
actions its state offers; countdown text updates every second.

```
Storage · 857 GiB free           → opens the Storage view
Machines · 1 awake               → opens the Machines view
Work · 2 services                → opens the Work view
Network · Gateway up · 29 routes → opens the Network view
─────────
linux-pc — Awake                 (disabled header)
  Sleep
  Restart…
  Shut down…                     (VMs read "Stop…")
  Open Moonlight
─────────
Open Barge
Settings…
Quit
```

- Storage shows the highest-priority volume exception or free space across
  present disks (RAM when only RAM is registered). A doctor count appears when
  there are findings. No volumes stays distinct from Checking.
- Machines shows the awake count with the most urgent state cue. Checking
  stays distinct from None. An offline machine offers Wake, and a pending
  machine shows its countdown and Cancel.
- Work leads with expired or expiring service leases. Otherwise it counts
  services, active runs and container leases, with a cue when services were
  unchecked. A complete empty read shows Idle.
- Network shows gateway health, install exceptions and the route count when
  available. Gateway stopped and Gateway status unavailable are distinct.
- A chosen action shows in the menu's header at once, before the daemon answers
  and before the next poll: the click is recorded in the shared state the
  window also reads, and is rolled back if the send fails.
- The error row shows only when there is an error.

## First release scope

### Machines

The Details dialog shows a configured host stop command and idle interval. When a daemon reports that it has no power backend, a configured stop command supplies the Shut down action. The tray poller uses best-effort host-side idle detection and rechecks the daemon before stopping a machine; the remaining race and older-daemon limitation are described in [machines](machines.md#vm-stop-commands).

- **Cards:** one profile-style card per registered machine, with its state
  from [machines](machines.md#states): Offline, Waking…, Awake, Sleeping in
  12 s, Going to sleep…, Shutting down…, Restarting…, Didn't wake, Still on, or
  Unknown. Checking shows the registered profile while the first poll runs.
  - **Power button,** in the avatar position: a large round icon button whose
    ring carries the state colour. Wake (power icon) when offline or after a
    failed wake, Sleep (moon) when awake or still on, Cancel (✕) while a
    countdown runs. The button names its action and target and keeps Cancel
    visible while offered. While a machine waits (Waking, Going to sleep, Shutting
    down, Restarting) the button shows that action, an arc runs round the ring,
    and it can't be pressed.
  - **The click shows at once.** Pressing the power button or a menu action
    shows its wait in the same frame: the click is recorded in the shared Rust
    state before the daemon answers, and a refused send rolls it back with an
    error. The renderer keeps no state model of its own.
  - **One countdown:** it appears in the state label only ("Sleeping in 6 s").
    The button carries the progress in its ring, with no seconds beneath it; a
    waiting state says its progress once the same way.
  - **Identity:** command-woken machines are labelled as VMs (Tart when recognized); other machines are physical. When both kinds exist, cards are grouped under Machines and Virtual Machines. Available run-target platform and display-only metadata appear on the cards; details show kind and wake method. Run-target metadata is best-effort and does not change the registry.
  - **Beside it:** the name with one `[...]` button at the card's top right, the
    state label, and a muted line with connection mode and platform.
    An offline machine folds its last observation into
    the state label (`Offline for 27 s`, `Offline for 5 min`, `Offline for
    2 h`); the card has no separate last-seen line. The `[...]` button opens
    a menu with the rest of what the state offers — Restart, Shut down, Open
    Moonlight — then a separator and Details; with nothing else to offer,
    Details alone. (The native menu-bar menu keeps its ellipses: Restart…,
    Shut down…, Details….) Both the power button
    and the menu button have an accessible label and a tooltip.
  - **Allow runs while active:** when the daemon reports a known presence source or an active override or hold, the switch enables the
    [presence override](machines.md#allow-runs-while-active) for 30 minutes and
    shows the time left. Switch it off to restore automatic presence.
    The control is disabled while the machine is unreachable or a client
    presence hold is active.
  - Only the actions the state offers appear. Restart and Shut down name the
    machine and ask first. Moonlight launch, which the MoonDeck Remote user
    relies on, is an action the awake card offers.
- **Grid:** cards are at least 380 px wide, with generous gaps; the grid wraps
  by width, and one machine fills the row rather than sitting cramped.
- **Details dialog:** opened from the card's menu (Details…): connection mode,
  address, port, MAC, wake and stop methods, last observation, the last error, and the machine's
  paired clients with Revoke… (confirmed), plus Pair… and Remove… (Remove asks
  first). A dialog rather than a page keeps the window to one level of
  navigation.
- **Ages** come from the window's own one-second clock and are never in the
  future: an observation stamped slightly ahead reads "now". (Poodle's
  `TimeAgo` keeps a private clock that ticks every 30 s, so a fresh poll read
  "in 5s".)
- **Empty:** a short line when nothing is registered or discovered, and the Add
  by address button.
- **Waiting:** after an action, a machine is polled every 2 s until the target
  state is observed or its timeout passes, then at the refresh interval (see
  [machines](machines.md#states)).
- **Add, pair and approve:**
  Tom's 2026-11-20 ruling ([machines](machines.md#discovery-and-pairing)): the
  desktop app finds and pairs machines on the network itself with no manual
  entry of hosts, MACs or keys.
  - **Discovery:** the Machines view browses `_barged._tcp` and lists
    unregistered machines as cards with Add. A registered machine found under a
    new address (same machine ID) updates itself. A small "Add by address"
    fallback covers networks without mDNS.
  - **Pairing:** Add runs the pairing flow through `barge-machine`, taking
    host, port, machine ID, MAC and broadcast from discovery and `GET /v1/state`,
    and shows the six-digit code, asking the operator to compare it, approve from
    the machine's notification or run `barged pair` there, with the time left.
    An expired request offers Try again.
  - **Approving others:** for each paired machine, Barge polls
    `GET /v1/pair/pending` and shows a prompt (in the window and as a native
    notification) with the requesting client's name, the six-digit code,
    Approve and Deny.

  The app writes the same records and per-client credentials the CLI does. See
  [Keys](#keys).

### Storage

  - **Volumes (built):** total free space and the worst exception lead. A row
    shows one volume's headroom and state. Detail adds its mount and durability,
    a free-space scale with reserve and floor marked, and Copy path for the mount.
  - **Folder usage (built):** disk and RAM details show the five largest
    folders from the [maintenance cache](resources.md#storage-usage), their
    measurement age, and partial, stale and cleanup candidate labels.
  - **Areas and Scratch (built):** declared areas show their volume, folder,
    policy, soft cap and straggler count. Scratch groups legacy `scratch`
    areas and areas scoped to the current volume identity by project.
    Areas scoped to earlier identities appear under Areas.
    Details show availability, roots and last use. Each root shows one badge,
    with Held taking precedence over Pinned, then scratch expiry.
    Copy path works from the folder and root details. The first read uses
    recorded sizes and a background read measures missing sizes without
    writing state. An unavailable area shows its diagnosis.
  - **RAM volume (built):** size, usage, reserve and attached state appear
    when configured.
  - **Doctor (built):** the count opens the structured findings when action
    is needed. The overview loads independently of the doctor check.
  - **Housekeeping (built):** a quiet line at the bottom of Storage shows the
    last `barge maintain` run time, reclaimed space, and straggler count and
    size when present, or turns into a prominent alert banner when the last run
    failed or its state is unreadable.
  - **Preview cleanup (built):** read-only prune dry runs on present volumes
    and a separate housekeeping dry run. Prune results appear as soon as they
    are ready while housekeeping loads independently, with a Cancel button;
    closing the dialog or leaving Storage stops the housekeeping work. Each
    pass shows its own candidates and figures because they can overlap. The
    overview shows the prune estimate for up to one minute, or until Storage
    refreshes. Applying prune and housekeeping stays in the CLI.
  - **Scratch cleanup stays CLI-only:** `barge scratch done <path|id>` is
    called by agents and shell runs when finishing a scratch root.
  - **Layout (planned):** each class, its volume and folder, and whether the two
    layout copies agree.
  - **Bindings (planned):** each binding with its doctor state (ok, drifted with
    observed and expected values, missing, unavailable).
  - **Survey (planned):** top-level items classified as class folders, area
    paths, Barge's own, system, or unknown. Sizes are walked only on request.
  - **Moves (planned):** build a `barge move` plan from a survey item or a
    class, review it (rename, bindings, layout change, consumers to stop, manual
    steps), and apply it.
  - **Changing volumes stays a CLI action:** adding, ejecting and removing a
    volume are `barge volume add|add-ram|eject|remove`. The Volumes view reads
    them and reports their state.

The CLI equivalents are `barge status --storage --json` for area and volume
metadata, `barge root list <namespace/name> --bytes --json` for root metadata
and current measurements, `barge prune --volume <name> --dry-run --json` for
each prune pass, and `barge maintain --dry-run --json` for housekeeping.

### Work

Read-only first release plus safe actions, replacing the earlier Activity
placeholder:

- **Service runs:** first, with target, state and remaining lease time.
  Exceptions appear above the rows. Detail owns ports, URLs and identifiers,
  with **Copy URL**, **Open in browser**, **Renew** and **Stop** (confirmed).
- **Remote runs:** active leases by project, machine and slot, plus operator
  machine holds. Owner and checkout are in detail.
- **Container leases:** active reservations by project and profile. Detail
  holds class and owner. Ended records go in History, where ended container
  leases offer **Release** (confirmed). Release coordinates under the
  profile's sweep lock and tears down the ended stack through the same
  `barge-containers` API as `barge container release`. It follows the lease's
  recorded `remove_volumes` policy and returns the reservation only when
  teardown succeeds; active leases, stopped profiles, and
  failed teardowns keep the reservation intact. A lease whose owner Barge
  cannot determine stays in Active as **Owner undetermined**, with the reason.
  Its **Release…** is a separate confirmation that names the project, lists the
  stack's containers (or says why they cannot be listed), says volumes are
  kept, and warns that a consumer on an older Barge can renew without Barge
  seeing it, so nothing should use the project first. A run hold, or a live
  owner, offers no release.

### Network

- **Gateway:** health, install exceptions and route count lead. Detail shows
  listeners, PID, socket, host and exact active and installed suffixes.
- **Routes:** one row per hostname, with protocol and forward context.
  Service forwards sit inside Routes. Detail shows upstream, bind and target,
  owner and lease expiry, with **Open in browser** for HTTPS routes.

### Settings

General holds launch at login and show window at launch. Appearance holds
the system, light and dark themes. Refresh sets the interval for Machines and
the menu bar. Controls become editable after preferences load, with save
progress and retryable errors beside the affected setting. The app's version
and build commit appear below the settings.

### Out of the first release

Agent control, app updates, applying prune, and machine metrics beyond power state.

## Interaction rules

- **Show what was observed, and when.** Never infer a current state. An
  unreachable machine reads "Offline for 27 s" from its last observation,
  never "asleep". Ages read in the past tense ("12 s ago", "now") and appear only
  for a stale observation, not on every line.
- **The daemon owns countdowns.** On reconnect or reopen, the app reads the
  pending action and its deadline from `barged`; it never restarts a local
  timer. While an action is pending, a second action is unavailable and
  Cancel is always visible. If the connection drops mid-countdown, say that a
  cancel can't be confirmed until it's back.
- **A click answers before the network does.** The action the operator chose is
  written to the shared state as the click is accepted, so the card and the
  menu show its wait without waiting for the command or the next poll. A
  refused send removes that record and reports the error. When an action
  completes during a poll, the shared worker checks again on its next cycle.
- **Confirmation names the target.** Restart, shutdown and applying a move
  need a confirmation that names the machine or move and what it interrupts.
  Escape cancels it.
- **Absent is not empty.** An absent volume shows as absent, with its data
  unavailable, never as an empty list. A volume mismatch is its own state.
- **Errors stay visible,** with what to do next. A failed or timed-out cancel
  is never shown as success.
- **Accessibility follows Poodle's contracts:** keyboard access, focus,
  announcements without per-tick noise, reduced motion, and system text size.

## Architecture

```
Svelte + Poodle (renderer)
        │  typed Tauri commands, registered by qualified path
Tauri Rust host (apps/barge-app/src-tauri)
  ├── barge             storage, runs, container leases: read-only opener for
  │                     reads; a writable open only inside an explicit action
  ├── barge-containers  coordinated stack teardown for ended container lease release
  ├── barge-machine     registry, Wake-on-LAN, barged client, service actions
  ├── barge-gateway     gateway control client and read-only resolver verification
  └── Longhorn          config, settings, notifications, operation,
                        credential keyring
```

- **Library, not CLI:** the Rust side calls `barge`, `barge-machine` and
  `barge-gateway` directly. It never shells out to the CLI or parses CLI output.
- **Reads use the read-only account opener.** A writable open happens only
  inside an action the operator started (pair, move apply), and is released
  when the action ends. The app holds no Barge locks or holds while idle.
- **Refresh:**
  - one Rust worker polls the machines for both the menu and window. It uses
    the refresh interval (default 10 s) whether the window is open or closed,
    and checks every 2 s while a machine is waiting on an action;
  - the Machines view subscribes to updates and reads the registry and shared
    observations on open. An unobserved machine shows Checking…. Retry and
    completed actions request a cycle from the same worker. LAN discovery
    remains a separate scan for new machines and moved addresses;
  - authenticated identity and routing changes still use atomic registry
    updates. A poll with the same stored fields leaves `machines.json` alone;
  - the menu's local storage summary refreshes at the refresh interval; the
    Storage view reads on open and on Refresh;
  - the menu Work summary refreshes at the refresh interval while the window
    is visible, and at most once every five minutes while it is closed;
  - survey sizes and doctor's binding checks run on request, never in the
    background. Opening the Storage view runs doctor. The menu shows the issue
    count from the last doctor result and nothing else about doctor; it has no
    Refresh item.
- **Longhorn crates** (the "minimal" shape plus services):
  - `longhorn-core`, `longhorn-config`, `longhorn-settings`,
    `longhorn-settings-config` and `longhorn-tauri-settings` for app preferences;
  - `longhorn-notifications` / `longhorn-tauri-notifications` (planned; pairing
    notifications use macOS Notification Center in the bundle, with an
    informational `osascript` banner for unbundled development);
  - `longhorn-operation` / `longhorn-tauri-operation` (planned, for a running
    move apply);
  - `longhorn-credential-keyring` (planned, if keys move to the Keychain; see
    [Keys](#keys)).

  Longhorn Rust crates are pinned by tag (`v0.7.0`) in the workspace
  `Cargo.toml` (with exact commits locked in `Cargo.lock`); TypeScript packages
  are pinned in `apps/barge-app/bun.lock`, which bun installs and the Effigy
  selectors use.
  The scaffold's renderer talks to its own typed commands, so it does not import
  Longhorn's TypeScript packages yet; they return when the Longhorn settings
  surface or agent control is rendered.
- **Preferences keep the full Longhorn shape now.** Four settings still go
  through Longhorn's config store, settings registry and apply unit rather
  than a plain JSON file, because the registry is already the second writer:
  the settings surface and agent control render through it next, and the
  store gives one atomic handle both writers share, with validation and a
  rollback for the OS login item. A plain file would duplicate that under a
  second authority and need replacing when the settings surface lands.
- **The menu bar** uses Tauri's tray API with one template image: it is
  marked `icon_as_template`, so macOS tints and scales it for any display.
  Longhorn has no menu-bar system today.
- **Poodle components,** a first mapping:
  - `SidebarNav` for the window's navigation (Storage, Machines, Work, Network,
    Settings);
  - `Card` for a machine, `IconButton` for its power button, `Menu` for its
    actions, `Switch` for its presence override, and `Dialog` with `DetailItem`
    for its details;
  - `StatusIndicator` for observed state, and `TimeAgo` outside Machines;
  - `ConfirmAction` and `AlertDialog` for confirmations;
  - `Progress` for countdowns and move progress;
  - `MetricTile` and `Meter` for space;
  - `DataTable` for survey and bindings;
  - `Callout` and `RemediationBanner` for doctor findings;
  - `EmptyState`, `DetailShell` and `SettingsShell`;
  - `ToastStack` for transient results;

## Keys

LAN mode stores each machine's key owner-only in Barge's account state
(barge#081), where the CLI reads it. The app must use the same key. Two
options:
- **Same file (first release):** the app reads and writes the file the CLI
  uses. One source of truth, and nothing new.
- **Keychain:** move key storage in `barge-machine` to the macOS Keychain, for
  the CLI and the app alike, perhaps through `longhorn-credential-keyring`.
  That's better at rest, but it's a change to `barge-machine` and its tests,
  so it gets its own brief.

Recommended: the same file now, and the Keychain as a later brief, so the two
interfaces never disagree.

## Repository layout

- `apps/barge-app/`: the Tauri app; Svelte renderer, `src-tauri` and
  `bun.lock`.
- `src-tauri` is a workspace member, so the workspace checks cover it. Oxide
  links only `crates/barge`, whose dependency tree must not change because of
  the app.

## Local macOS bundle

Tom approved local bundling on 2026-12-12. Run `effigy app:bundle` from the
repository root to build `target/release/bundle/macos/Barge.app` through
Oxide. The app is signed ad hoc and uses `com.inflatable-cookie.barge` and
the Barge app icon. The build needs no signing credentials or notarization
and publishes nothing. Tom's 2026-11-24 ruling on
[release tags](contracts/consumption.md) still applies.

To switch from a development build, turn off **Launch at login** in that
copy if enabled, then quit it from the menu bar. Copy `Barge.app` into
`/Applications` and open it from there. It uses the same Barge account and
app preferences. Turn **Launch at login** back on in Settings if wanted.
When the first pairing request arrives, allow Barge notifications if macOS
asks. You can approve or deny from the notification or in Machines.

To update, run `effigy app:bundle` from the repository root, quit the installed
app, replace it at the same path, and reopen it. The login registration points
to that installed path. If you move the app, turn off Launch at login before
moving it and turn it back on from the new location.

`effigy app:dev` is the development entry point. It installs the renderer's
locked dependencies and starts the app without bundling it.

## Testing

- Rust: the state model is a pure function (`machine_state.rs`), tested row by
  row against the states table, each timeout, restart passing through
  unreachable, cancel, and a stale observation. The observations (`machines.rs`)
  keep a click's wait before the daemon answers and roll it back on a refused
  send. Signed loopback polls check atomic publication on a stored change
  and verify that the following unchanged poll leaves the file untouched.
  The menu's item set per state is tested in `menu_plan.rs`.
- Renderer: Vitest and Svelte Testing Library over each machine card state and
  the actions its menu offers, the wait showing before a deferred command
  resolves, a refused send rolling back, and the countdown appearing once.
  The Machines view reads host updates without starting a poll. The suite
  also covers grouped view content, recovery, detail actions and focus.
  `apps/barge-app/fixtures.html?view=<view>&scenario=<scenario>&theme=<light|dark>`
  mounts the real renderer against a fake api, so a view's states can be
  screenshotted without a build. Storage scenarios include `normal`,
  `volume-missing`, `low-space`, `cleanup-preview`, `nothing-reclaimable`,
  `housekeeping-loading` and `storage-errors`. Use `&area` or `&scratch` for root detail.
  `&details` opens volume or machine details, `&menu` opens machine actions,
  and `&chrome=native` drops the macOS top strip.
- Rust: command tests against the fake OS identity and a loopback `barged`
  stub, as the crates already do.
- End-to-end through Longhorn's agent-control surface, when it's added.

## Build order

1. **Scaffold (built):** Tauri, the Longhorn minimal shape and Poodle; tray icon,
   window; settings; an empty Machines view with real navigation.
   Tom reviews it running.
2. **Machines (built, reworked 2026-11-19):** cards, power with countdown and
   cancel, waiting states, pairing, Moonlight and the native tray menu.
3. **Storage, read views (slice 1 built):** volumes, areas, scratch roots,
   doctor and cleanup preview. Layout, bindings and survey remain planned.
4. **Moves:** plan from survey, review, apply with confirmation, and progress
   through `longhorn-operation`.
5. **Activity and notifications.**

Later: agent control, app updates, and Keychain keys.

Instead of a separate visual design pass, Tom reviews the running app after
steps 1 and 2: with Poodle supplying the components, the build is the
quickest honest picture.

## Display runs

[Display runs](runs.md#resolution-order) are placed automatically; the app does
not prompt for a host or VM choice.
