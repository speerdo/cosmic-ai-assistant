//! Tells the daemon which commit it was built from, for `cosmo status`.
//!
//! Sets `COSMO_BUILD_COMMIT` to the full hash, plus `-dirty` when the sources
//! have uncommitted changes. Without git, or outside cosmo's own checkout (a
//! release tarball, the rpm build), it sets nothing and the build still works.

use std::path::Path;
use std::process::Command;

/// What the binary is built from, relative to the repository root.
const SOURCES: [&str; 5] = [
    "crates",
    "Cargo.toml",
    "Cargo.lock",
    "rust-toolchain.toml",
    ".cargo",
];

fn main() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    println!("cargo::rerun-if-changed=build.rs");
    // An edit has to turn a clean commit into a dirty one.
    for source in SOURCES {
        watch(&root.join(source));
    }

    // A tarball unpacked inside some other repository must not report that
    // repository's commit.
    let Some(top) = git(&root, &["rev-parse", "--show-toplevel"]) else {
        return;
    };
    match (Path::new(&top).canonicalize(), root.canonicalize()) {
        (Ok(top), Ok(root)) if top == root => {}
        _ => return,
    }

    // Committing or switching branches changes the answer without touching a
    // source file. `--git-path` finds these in a linked worktree too.
    let git_path =
        |name: &str| git(&root, &["rev-parse", "--git-path", name]).map(|path| root.join(path));
    for name in ["HEAD", "logs/HEAD", "packed-refs"] {
        if let Some(path) = git_path(name) {
            watch(&path);
        }
    }
    // A branch that is only in packed-refs has no file of its own until its
    // next commit creates one, so watch the folder that will appear in.
    if let Some(branch) = git(&root, &["symbolic-ref", "-q", "HEAD"])
        && let Some(path) = git_path(&branch)
        && let Some(existing) = path.ancestors().find(|p| p.exists())
    {
        watch(existing);
    }

    let Some(commit) = git(&root, &["rev-parse", "HEAD"]) else {
        return;
    };
    let mut status = vec!["status", "--porcelain", "--"];
    status.extend(SOURCES);
    // If git can't say the sources are clean, don't claim it.
    let clean = git(&root, &status).is_some_and(|changes| changes.is_empty());
    let suffix = if clean { "" } else { "-dirty" };
    println!("cargo::rustc-env=COSMO_BUILD_COMMIT={commit}{suffix}");
}

/// Cargo reruns on every build for a watched path that doesn't exist.
fn watch(path: &Path) {
    if path.exists() {
        println!("cargo::rerun-if-changed={}", path.display());
    }
}

/// `git <args>` in `root`: its trimmed output, or `None` if it failed.
fn git(root: &Path, args: &[&str]) -> Option<String> {
    let out = Command::new("git")
        // A build shouldn't take the index lock from someone's commit.
        .arg("--no-optional-locks")
        .arg("-C")
        .arg(root)
        .args(args)
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_owned())
}
