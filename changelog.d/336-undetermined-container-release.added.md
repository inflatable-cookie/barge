Container release can now return a lease whose owner Barge cannot determine,
with `barge container release --release-undetermined` or a confirmed app
release. Volumes are kept. A live owner or a held lease is still refused, and a
lease whose profile no longer exists returns without a teardown.
