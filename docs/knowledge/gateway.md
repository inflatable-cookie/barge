# Local gateway

The `barge-gateway` library serves local DNS names and forwards HTTP, HTTPS
and raw TCP traffic for development services. Barge and Effigy share one
runtime directory and one route store. Each tool decides which names and
targets to register.

## Hosts and clients

Set the same [`Paths`](../../crates/barge-gateway/src/config.rs) in both tools.
`Paths::production()` uses `/tmp/barge-gateway` for the machine's lock and
control socket and `~/.barge/gateway` for durable state. Both tools run under
the designated host user's UID. The Barge CLI places durable gateway state
under the [Barge account state directory](architecture.md#layout-on-a-volume). An installation can supply different paths
as long as all contenders use the same ones and the directories are
owner-only.

Call `elect(config).await`. The lock winner binds the listeners and returns
`Election::Host`. Run `host.serve(shutdown).await` on a Tokio runtime, with a
future that resolves when the embedding process wants to stop. Listeners retry
receive failures independently while the host keeps the lock. A contender
that loses waits for the winner and returns `Election::Client`. A tool that
only needs to talk to an existing host can use `Client::connect(paths.control)`.
A version handshake precedes all operations. The Unix socket is mode
`0600`, and both ends verify the peer's UID. A protocol mismatch reports both
versions. Use a short control socket path so it fits the platform's Unix socket
address limit. The server closes idle control connections after 60 seconds.
The client checks an idle connection before sending the next operation and
reconnects once if the peer has closed it.

`Client` exposes `register`, `unregister`, `renew`, `list` and `status`.
Status gives the host label, PID, versions, bound endpoints and counters.
List and status reflect lease expiry even while the host retries an expiry
write. `Config::status_prefix` can expose read-only `health`, `status`, `stats`
and `routes` below a URL prefix to loopback HTTP clients.

## Privileged setup and hosting

The [install guide](../install-gateway.md) covers the Barge host. Installation
is explicit and checks for an existing Effigy job, conflicting listeners and
foreign configuration before changing the machine. Barge keeps its own
mkcert CA in account state and configures trust as the host user.

The library can plan, verify and remove macOS per-TLD resolver files and the
Linux systemd-resolved drop-in. Both direct local TLD queries to the gateway's
loopback DNS listener. The plan lists the files and resolver service commands,
and the caller supplies elevation. Removal checks the expected file contents.

On macOS, the root launchd job `dev.barge.gateway.bind-broker` accepts its
designated user's requests on a root-owned Unix socket. It binds loopback HTTP
and HTTPS, sends the descriptors using a versioned protocol, and closes its
copies after acknowledgement. The user host runs DNS, TLS and the proxy.
The library owns the broker identifiers and job definition for both hosts.
On Linux, Barge's user unit invokes a root-owned copy with only the
`CAP_NET_BIND_SERVICE` file capability. The explicit fallback uses ports
18080 and 18443 without the capability.

## Replacement and idle shutdown

`elect_replacing` coordinates with normal election using a transition lock.
The running host checks the successor's protocol and state directory, pauses
route mutations and sends the bound DNS, HTTP and HTTPS sockets. It releases
the primary lock after the successor validates the descriptors and acknowledges
them. The successor uses the same sockets and reloads the route table. Accepted
HTTP and HTTPS connections can drain in the old process for up to 30 seconds.
Optional TCP aliases are rebound from the route table. A declined or timed-out
transfer before acknowledgement leaves the original host in service.

An embedding tool can set `Config::idle_grace` to exit after the live route
table stays empty for that duration. Barge's installed host keeps serving an
empty table.

## Routes and ownership

Construct a `Route` with a DNS name, an HTTP upstream as `host:port` and an
`Owner` made of a tool and a token. Names are case-insensitive. An owner
can record a local checkout path in addition to its token. Set `tls` for
HTTPS, `tcp` for a raw TCP alias, or `lease` for an expiring claim.

An owner can replace, renew or withdraw its route. On registration, a
different owner can take over when the recorded checkout is missing and
its parent still exists, or when connection attempts to every address of
the recorded target or targets are refused. A live target, DNS failure
or inconclusive probe protects the current claim. The host checks liveness
only when owners compete. Target downtime alone leaves a route in place.

A lease starts when the host accepts registration or renewal. The host
expires the route at its lease deadline and preserves the deadline across
restarts. The elected host serializes mutations and commits the full route
table as versioned JSON using a same-directory rename and file and
directory sync. An alias bind or certificate issuance failure leaves
the previous route in service.

DNS answers A queries under the configured local TLDs and for registered
names. A name with an alias resolves to the alias IPv4 address. Other
managed names resolve to `127.0.0.1`. The default DNS bind is
`127.0.0.1:15353`. A TLS route redirects plain HTTP to the bound HTTPS
port. The proxy selects certificates by SNI, forwards HTTP/1.1 with a
connection pool per route, and passes WebSocket upgrades through to the
upstream. A TCP alias takes an IPv4 loopback address, a port, and a
destination as `host:port`. With port zero the host picks a port and
reports it as `RouteEntry::tcp_addr`. The caller supplies any additional
loopback addresses required by its operating system.

## Certificates and private mode

A TLS registration reuses a valid cached key and certificate for its
name or issues a replacement through `CertificateIssuer`. The production
configuration uses mkcert for issuance. The host user configures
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
