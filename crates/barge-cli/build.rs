//! Stamp the binary with the commit it was built from, for `--version`.
//! The resolution logic and its tests live in `barge-machine`'s
//! `build_commit` module, included here so both binaries share one stamp.

#[path = "../barge-machine/src/build_commit.rs"]
mod build_commit;

fn main() {
    build_commit::stamp();
}
