Container release can now return a lease whose owner Barge cannot determine,
with `barge container release --release-undetermined` or a confirmed app
release. Volumes are kept. The release names the stack's containers and warns
that a consumer on an older Barge can renew without Barge seeing it, so nothing
should use the project first. A live owner or a held lease is still refused, and
a lease whose profile no longer exists returns without a teardown.
