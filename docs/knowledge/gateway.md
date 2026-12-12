# Local gateway

The `barge-gateway` library serves local DNS names and forwards HTTP, HTTPS
and raw TCP traffic for development services. Barge and Effigy share a
per-user runtime directory and route store. Each tool decides which names and
targets to register.

## Hosts and clients

Set the same [`Paths`](../../crates/barge-gateway/src/config.rs) in both tools.
The lock and control socket live under `$XDG_RUNTIME_DIR/barge-gateway` on
Linux. When `XDG_RUNTIME_DIR` is unset, the runtime base is `/run/user/<uid>`.
On macOS they live under `/tmp/barge-gateway-<uid>`. `Paths::production()`
puts durable state in the `gateway` subdirectory of the
[Barge account state directory](architecture.md#layout-on-a-volume) and
honors `BARGE_STATE_DIR`. Use owner-only directories and keep the complete
control socket path within the platform's Unix socket limit.

Call `elect(config).await`. The lock winner binds the listeners and returns
`Election::Host`. Run `host.serve(shutdown).await` on a Tokio runtime, with a
future that resolves when the embedding process wants to stop. Listeners retry
receive failures independently while the host keeps the lock. A contender
that loses waits for the winner and returns `Election::Client`. A tool that
only needs to talk to an existing host can use `Client::connect(paths.control)`.
A version handshake precedes all operations. The Unix socket is mode
`0600`, and both ends verify the peer's UID. A protocol mismatch reports both
versions. The server closes idle control connections after 60 seconds.
The client checks an idle connection before sending the next operation and
reconnects once if the peer has closed it.

`Client` exposes `register`, `unregister`, `renew`, `list` and `status`.
Status gives the host label, PID, versions, bound endpoints, configured `local_tlds`, and counters.
[Forwarded service ports](runs.md#forward-a-service-port) register `.test`
(or first configured suffix) TLS routes over this client when a host answers,
renewing their leases at half TTL and unregistering on exit.
List and status reflect lease expiry even while the host retries an expiry
write. Hosts can opt into `Client::stop`. The stop request names the host
identity, so `barge gateway stop` leaves an Effigy host running.
`Config::status_prefix` can expose read-only `health`, `status`, `stats` and
`routes` below a URL prefix to loopback HTTP clients.

Use `barge gateway start` to run the Barge host in the foreground
(`--replace` takes over a foreign host through the handoff). `barge gateway
status` names the hosting tool, and says when Barge is installed but another
tool (or nothing) is hosting, so the precedence above stays visible. A donor
too old to answer `status` is still named (tool and protocol) through the
same version-tolerant probe the agent uses. Add a route
with `barge gateway add app.test 127.0.0.1:3000 my-tool my-project --lease 1h`
and remove it with `barge gateway remove app.test my-tool my-project`.

## Proxy timeouts

TLS handshakes and incoming HTTP headers each have a 30-second timeout. The
upstream HTTP exchange has a 300-second timeout through receipt of the response
headers. Once those headers arrive, the gateway forwards the body stream without
a body timeout, including WebSocket, server-sent event and chunked responses.

## Privileged setup and hosting

The [install guide](../install-gateway.md) covers the Barge host. Installation
is explicit and checks for an existing Effigy job, conflicting listeners and
foreign configuration before changing the machine. A blocked dry run prints
the plan for a clear system and exits with the preflight refusal.

Hosting precedence follows Tom's ruling (barge#257): whenever Barge is
installed, Barge hosts the gateway. Effigy hosts only when Barge is not
installed. The installed agent runs `gateway start --replace`, so when it
starts and finds another tool's host it takes over through the transactional
handoff (`elect_replacing`, protocol 4 or later). Before each attempt the
agent probes the control socket without requiring a version match, so even a
donor that predates protocol 4 still names its tool through the incompatible
handshake; the agent then reports which tool and protocol is holding the
gateway and retries with backoff instead of exiting 1 into a KeepAlive crash
loop. The agent keeps retrying until the other tool updates to a handoff
protocol or stops. Reinstalling over the current plist upgrades it in place,
including the legacy `gateway serve` verb.

CLI updates go through `barge gateway install`. Replacing the CLI binary in
place changes its ad-hoc cdhash, and launchd can refuse the cached launch
constraint with `OS_REASON_CODESIGNING | Launch Constraint Violation` (seen
2026-12-08 after the planner replaced `~/.local/bin/barge` mid-morning: the
agent was removed for consistent codesigning failure, then looped on exit 1
while Effigy hosted). A plain binary replacement plus `launchctl kickstart -k`
is therefore not supported. A reinstall re-bootstraps the loaded LaunchAgent
(`bootout` then `bootstrap`, then `kickstart -k`) so launchd drops the cached
constraint and the fresh executable runs even when launchd throttled the job
after earlier failures, then polls a bounded 10-15 s for the gateway to
answer. If the wait expires, the failure names the
`launchctl print gui/<uid>/dev.barge.gateway` check.

Refresh works from a broken state, not just a healthy one: when the Barge
installation receipt exists, `barge gateway install` proceeds even if the
agent is unloaded and a foreign host holds the gateway (including the state
above, where launchd removed the agent after the codesigning failure).
Bootstrapping the new `--replace` agent then reclaims hosting through the
handoff, so the recovery command is the install itself. The port
preflight excuses exactly the probed donor's standard loopback listeners;
anything else on a gateway port still refuses. A fresh install
without a receipt still refuses while a foreign host runs, so the operator
migrates explicitly. If the foreign donor predates protocol 4, the install
wait can expire while the agent keeps retrying; updating or stopping the
other tool lets the waiting agent take over.

Barge configures trust as the host user. It can create a CA in account state
or adopt an external mkcert CA with an owner-controlled private key. The
installation receipt records the external CA path and ownership. The installer
skips trust installation when the CA is already trusted by the system.
Leaf certificates are cached in Barge's state directory and checked against
the configured CA before reuse.

Uninstall removes the services and managed files. It keeps an external CA
and its trust intact. For a Barge-managed CA, it then asks mkcert to remove
trust. If macOS refuses the trust change, the command exits
nonzero, identifies the CA certificate, and prints a retry command for the
installing user's desktop session. The installation receipt stays available
for that retry. The macOS SSH validation covered service and file removal.
Removing the VM fixture's CA trust is deferred because macOS requires
interactive authorization.

The library can plan, verify and remove macOS per-suffix resolver files and
the Linux systemd-resolved drop-in. The suffix list in the installation
receipt configures the resolver, the host's DNS answers, and uninstall.
The default is `test`. The plan lists the files and resolver service commands,
and the caller supplies elevation. Removal requires matching contents with
the Barge ownership marker.

On macOS, the root launchd job `dev.barge.gateway.bind-broker` accepts its
designated user's requests on a root-owned Unix socket. It binds loopback HTTP
and HTTPS, sends the descriptors using a versioned protocol, and closes its
copies after acknowledgement. It also exposes add and remove operations for
IPv4 loopback aliases on `lo0`. These accept addresses in `127/8` and protect
the primary `127.0.0.1` address. The user host runs DNS, TLS and the proxy.
The library owns the broker identifiers and job definition for both hosts.
When launchd starts the broker on demand, the socket may report launchd's
staging path, `/var/run/com.apple.launchd.<token>/broker`. The broker accepts
that path only if the staging directory is root-owned and private and the
pinned socket is root-owned and not world-accessible.
On Linux, Barge's user unit invokes a root-owned copy with only the
`CAP_NET_BIND_SERVICE` file capability. The explicit fallback uses ports
18080 and 18443 without the capability.

## Replacement and idle shutdown

`elect_replacing` coordinates with normal election using a transition lock.
The running host checks the successor's protocol and state directory, pauses
route mutations, and offers the election lock and bound control, DNS, HTTP,
HTTPS and TCP alias sockets. While the original host serves traffic, the
successor validates the descriptors, opens the registry, prepares TLS and
publishes the endpoint snapshot. If preparation fails or the offer times out,
the original host keeps its listeners and resumes mutations.

The successor names the donor identity from its status pre-check, and the
live donor reports its identity in the handoff handshake. A changed donor
refuses the handoff, so a host started after the pre-check cannot be displaced.
After the successor acknowledges readiness, the original host stops accepting
connections and passes responsibility for the runtime files to the successor.
The same lock and listener descriptors stay open throughout. Accepted HTTP,
HTTPS and TCP alias connections can drain in the original process for up to
30 seconds. Live replacement requires transactional handoff (protocol 4 or
later) on both hosts and refuses an older requester.

Handoff failures are typed (`HandoffError` plus `Error::Incompatible`) rather
than matched by text. `HandoffError::NotAcknowledged` is raised only on the
donor side when the successor fails to confirm adoption (and leaves the donor
serving); on the successor side, a donor that aborts early or fails to commit
surfaces as `Aborted` or `NotCommitted`. `barge gateway start --replace`
retries with exponential backoff (up to 30 seconds) on `Incompatible` when
`host < client`, `DonorChanged`, `Refused`, `Aborted`, and `NotCommitted`
(`NotAcknowledged` also classifies as retryable). Newer-protocol donors
(`host > client`), invalid or duplicate offers (`InvalidOffer`), and local
preparation, certificate, bind, configuration, or I/O errors are not retried
and exit nonzero (`DonorChanged` and `Refused` map to CLI `refused`;
`Aborted`, `NotAcknowledged`, `NotCommitted`, and `InvalidOffer` map to
`unknown_state`).

An embedding tool can set `Config::idle_grace` to exit after the live route
table stays empty for that duration. Barge's installed host keeps serving an
empty table.

## Routes and ownership

Construct a `Route` with a DNS name, an `Owner` and at least one target.
`Route::new` sets the HTTP upstream. `Route::tcp_only` sets a TCP alias
with no HTTP upstream. A route can serve both. TLS requires an HTTP
upstream, and HTTP requests for TCP-only names receive a 404. Names are
case-insensitive. An owner can record a local checkout path as well as its
tool and token. A lease makes the claim expire.

An owner can replace, renew or withdraw its route. On registration, a
different owner can take over when the recorded checkout is missing and
its parent still exists, or when connection attempts to every address of
the recorded targets are refused. A TCP-only claim probes only the TCP target.
A live target, DNS failure
or inconclusive probe protects the current claim. The host checks liveness
only when owners compete. Target downtime alone leaves a route in place.

A lease starts when the host accepts registration or renewal. The host
expires the route at its lease deadline and preserves the deadline across
restarts. The elected host serializes mutations and commits the full route
table as versioned JSON using a same-directory rename and file and
directory sync. An alias bind or certificate issuance failure leaves
the previous route in service.

DNS answers A queries under the configured local suffixes and for registered
names. A name with an alias resolves to the alias IPv4 address. Other
managed names resolve to `127.0.0.1`. The default DNS bind is
`127.0.0.1:15353`. A TLS route redirects plain HTTP to the bound HTTPS
port. The proxy selects certificates by SNI, forwards HTTP/1.1 with a
connection pool per route, and passes WebSocket upgrades through to the
upstream. A TCP alias takes an IPv4 loopback address, a port, and a
destination as `host:port`. With port zero the host picks a port and
reports it as `RouteEntry::tcp_addr`. Aliases on different ports can share an
IP. A macOS host using the broker ensures each additional IP on `lo0`
before binding, including on cold start. It removes the IP after the last
listener using it is retired. A failed registration removes a newly added IP
only when the broker confirms it created the address. An older broker's
acknowledgement or a lost reply leaves the address in place until a route
using it is successfully registered and later retired. Private mode runs
without the system broker.

## Import schema

`barge gateway import FILE` accepts the `barge.gateway.routes/1` document
printed by `barge gateway routes --json`. For example, this document
imports a TCP-only route under the original Effigy checkout claim.

```json
{
  "schema": "barge.gateway.routes/1",
  "data": {
    "routes": [
      {
        "route": {
          "name": "db.test",
          "upstream": null,
          "tls": false,
          "tcp": {"bind": "127.1.0.9:0", "target": "127.0.0.1:5432"},
          "owner": {"tool": "effigy", "token": "/p", "checkout": "/p"},
          "lease": null
        },
        "expires_at_ms": null,
        "tcp_addr": "127.1.0.9:49152"
      }
    ]
  }
}
```

`data.routes` holds [`RouteEntry`](../../crates/barge-gateway/src/routes.rs)
objects. An HTTP route uses a `host:port` string for `upstream`, may set
`tls` to true, and can set `tcp` to null. The original claim is
`route.owner`, including an absolute `checkout` path or null. Tool and
token identify the claim. An export's `route.lease` is null or a duration
with `secs` and `nanos` fields.

Import derives the lease from `expires_at_ms`. Null makes a persistent
claim. A future Unix millisecond timestamp becomes the remaining lease and
a past deadline skips the route with a warning. Import uses `route.tcp.bind`
as the bind request and ignores the host-assigned `tcp_addr`.

Import validates the document before connecting. `--dry-run` stops after
validation and reports expired entries. Actual import registers each route
through the running host under the normal takeover rules and reports the
outcome per route. A registration failure makes the command exit nonzero
after it tries the remaining routes. Successful registrations stay in place.

## Certificates and private mode

A TLS registration reuses a valid cached key and certificate for its
name or issues a replacement through `CertificateIssuer`. The production
configuration uses mkcert for issuance. A new certificate is checked at the
later of the registration clock and the time issuance finished, because
mkcert stamps `notBefore` when it runs. The host user configures
trust through mkcert. The host prunes aged orphan certificates on startup
and during maintenance. Any name still in the route table keeps its
cached certificate, even with TLS disabled.

Use `Config::private(root)` with a separate owner-only state directory
for integration tests, such as a fresh `gateway` subdirectory of a test
tempdir. It binds DNS, HTTP, HTTPS and TCP aliases to
ephemeral loopback ports. The same elected host publishes their gateway
endpoints in `paths.snapshot()` and reports the current endpoints over
the control socket. The snapshot is a discovery hint and can survive
an abrupt exit. Confirm readiness with a control connection. For TLS
in private mode, supply a fixture issuer via `with_issuer` and trust
its CA in the test client. `with_clock` lets a fixture drive leases
without sleeping.

Consumers link the crate by exact Git revision, as with
[`barge-containers`](architecture.md#container-crate). This library was
adapted from Effigy's MIT-licensed gateway at `0f823b57a`.
