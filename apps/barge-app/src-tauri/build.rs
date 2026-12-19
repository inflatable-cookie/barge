// Shared with `barge-cli` and `barged`: stamp the app with the commit it was
// built from, with its unit tests in `barge-machine`.
#[path = "../../../crates/barge-machine/src/build_commit.rs"]
mod build_commit;

fn main() {
    build_commit::stamp();
    // Plain `build()` (no `codegen` feature) emits no `rerun-if-changed` for
    // the bundle icons, so an icon edit would otherwise leave a stale icon
    // embedded. `include_bytes!` already rebuilds the crate itself; this
    // rebuilds what tauri-build embeds.
    println!("cargo:rerun-if-changed=icons");
    tauri_build::build()
}
