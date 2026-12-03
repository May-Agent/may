//! Build script: declares the sibling `tool-dist` manifests `src/lib.rs` embeds
//! with `include_bytes!`, so Cargo and compilation caches track edits outside
//! this package's manifest directory.

fn main() {
    println!("cargo::rerun-if-changed=build.rs");
    println!("cargo::rerun-if-changed=../tool-dist/src/host-programs.json");
    println!("cargo::rerun-if-changed=../tool-dist/src/tool-artifacts.json");
    println!("cargo::rerun-if-changed=../tool-dist/src/third-party-tools.json");
}
