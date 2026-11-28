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
    let root = git(&["rev-parse", "--show-toplevel"]);
    let sha = git(&["rev-parse", "HEAD"]);
    // Cargo runs build scripts in the package dir and git pathspecs are relative to the cwd, so
    // run status from the repository root (before 2026-11-28 the pathspecs matched nothing and
    // the flag was always false; JOURNAL).
    let dirty = !git(&[
        "-C",
        &root,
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
    // Rerun on commits/checkouts (HEAD, index; `--git-path` also works in worktrees, where .git
    // is a file) and on any source change, so the flag never goes stale.
    for p in ["HEAD", "index"] {
        let path = git(&["rev-parse", "--path-format=absolute", "--git-path", p]);
        println!("cargo:rerun-if-changed={path}");
    }
    for p in ["crates", "Cargo.toml", "Cargo.lock"] {
        println!("cargo:rerun-if-changed={root}/{p}");
    }
}
