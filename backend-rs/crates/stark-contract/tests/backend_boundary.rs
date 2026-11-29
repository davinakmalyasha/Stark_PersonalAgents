//! The backend never depends on the desktop client or Rune.
//!
//! The check is intentionally textual: it is fast, runs with `cargo test`, and
//! catches the mistake at the manifest level, before a reviewer has to notice
//! an inverted dependency in a diff.

use std::path::{Path, PathBuf};

const FORBIDDEN: &[&str] = &[
    "rune",
    "stark-rune-app",
    "stark-rune-web",
    "stark-theme",
    "stark-kit",
    "stark-launcher",
];

fn dependency_names(manifest: &str) -> Vec<String> {
    let mut current = "";
    let mut names = Vec::new();
    for line in manifest.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') {
            current = trimmed;
            continue;
        }
        if !matches!(
            current,
            "[dependencies]" | "[dev-dependencies]" | "[build-dependencies]"
        ) {
            continue;
        }
        let Some((name, _)) = trimmed.split_once('=') else {
            continue;
        };
        names.push(name.trim().to_string());
    }
    names
}

fn crate_manifests() -> Vec<PathBuf> {
    let crates = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("crates directory");
    let mut manifests: Vec<PathBuf> = std::fs::read_dir(crates)
        .expect("backend crates")
        .filter_map(|entry| {
            let path = entry.ok()?.path();
            let manifest = path.join("Cargo.toml");
            manifest.is_file().then_some(manifest)
        })
        .collect();
    manifests.sort();
    manifests
}

#[test]
fn no_backend_crate_depends_on_the_desktop_or_rune() {
    for manifest in crate_manifests() {
        let source = std::fs::read_to_string(&manifest).expect("manifest");
        for dependency in dependency_names(&source) {
            assert!(
                !FORBIDDEN.contains(&dependency.as_str()),
                "{} depends on `{dependency}`; backend → desktop is forbidden",
                manifest.display()
            );
        }
    }
}

#[test]
fn stark_contract_consumes_the_shared_protocol() {
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml");
    let source = std::fs::read_to_string(manifest).expect("contract manifest");
    assert!(
        source.contains("stark-protocol"),
        "stark-contract must re-export the shared protocol"
    );
}

#[test]
fn backend_workspace_still_lists_only_backend_crates() {
    let workspace = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("backend workspace")
        .join("Cargo.toml");
    let source = std::fs::read_to_string(workspace).expect("workspace manifest");
    for member in [
        "stark-contract",
        "stark-core",
        "stark-server",
        "stark-store",
        "stark-tools",
        "stark-voice",
    ] {
        assert!(
            source.contains(member),
            "workspace member `{member}` went missing"
        );
    }
    assert!(
        !source.contains("desktop-rune"),
        "the backend workspace must not include the desktop tree"
    );
}
