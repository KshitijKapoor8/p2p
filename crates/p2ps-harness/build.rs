// Embed the git SHA and dirty flag the binary was BUILT from (provenance for manifests).
use std::process::Command;

fn git(args: &[&str]) -> String {
    Command::new("git")
        .args(args)
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default()
}

fn main() {
    let sha = git(&["rev-parse", "HEAD"]);
    let dirty = !git(&[
        "status",
        "--porcelain",
        "--",
        "crates",
        "Cargo.toml",
        "Cargo.lock",
    ])
    .is_empty();
    println!("cargo:rustc-env=P2PS_BUILD_SHA={sha}");
    println!("cargo:rustc-env=P2PS_BUILD_DIRTY={dirty}");
    let root = git(&["rev-parse", "--show-toplevel"]);
    println!("cargo:rerun-if-changed={root}/.git/HEAD");
    println!("cargo:rerun-if-changed={root}/.git/index");
}
