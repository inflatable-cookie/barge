# Install the local gateway

Use the regular account that will host development routes. Install `barge`
and `mkcert` somewhere stable, then run these commands from an active desktop
session.

```sh
barge gateway install --dry-run
barge gateway install
barge gateway status
```

On macOS, Barge uses a launch agent and a root launchd bind broker. On Linux,
it uses an active systemd-resolved service and a systemd user unit. Linux also
needs `ss` and `setcap` (from iproute2 and libcap). If file capabilities are
unavailable, pass `--high-ports` to both install commands and use
`https://<name>.test:18443`. Install requests sudo for system files and
uses mkcert to add the gateway CA to the trust store. macOS may require
administrator approval in the desktop session when trust changes.

If install names an Effigy job, a foreign resolver file, or a conflicting
listener, stop there and arrange the gateway migration. The dry run shows
the files and service commands the operator is authorizing.

The following example forwards to a local HTTP server on port 3000.

```sh
barge gateway register app.test 127.0.0.1:3000 my-tool my-project --tls
curl https://app.test
barge gateway routes --json
barge gateway unregister app.test my-tool my-project
```

For a TCP-only route, use `-` for the HTTP upstream and pass a loopback
bind address and an upstream to `--tcp`.

```sh
barge gateway register db.test - my-tool my-project --tcp 127.0.0.1:3307 127.0.0.1:3306
```

To replace a running gateway in the foreground, run
`barge gateway serve --replace` with the updated executable. On Linux use
the installed capability-bearing executable for cold starts, or keep
`--high-ports` if the original host used it. The foreground process keeps
serving until it exits. Start the installed user service again when returning
to service-managed hosting. Use `barge gateway stop` (also `down`) to stop
a running Barge host and keep the installation in place.

```sh
barge gateway uninstall --dry-run
barge gateway uninstall
```

Uninstall stops the installed jobs, removes its resolver and service files,
and removes trust for the gateway CA. Route and certificate data stay under
the account's Barge state directory. See [the gateway contract](knowledge/gateway.md)
for listener handoff and library integration.
