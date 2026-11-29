//! The shared protocol must stay free of backend and desktop dependencies.
//!
//! This is the architectural guardrail, not a style preference: if this crate
//! grows an `axum` or `rune` dependency, native and wasm stop sharing one
//! contract and the seam is gone.

use std::path::Path;

fn dependency_names(manifest: &str, sections: &[&str]) -> Vec<String> {
    let mut current = "";
    let mut names = Vec::new();
    for line in manifest.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') {
            current = trimmed;
            continue;
        }
        if !sections.contains(&current) {
            continue;
        }
        let Some((name, _)) = trimmed.split_once('=') else {
            continue;
        };
        names.push(name.trim().to_string());
    }
    names
}

#[test]
fn protocol_dependencies_are_serde_json_and_thiserror_only() {
    let manifest = include_str!("../Cargo.toml");
    let dependencies = dependency_names(manifest, &["[dependencies]"]);
    let allowed = ["serde", "serde_json", "thiserror"];
    for dependency in &dependencies {
        assert!(
            allowed.contains(&dependency.as_str()),
            "shared/stark-protocol must not depend on `{dependency}`; move it behind a port"
        );
    }
}

#[test]
fn protocol_manifest_has_no_workspace_or_path_dependencies() {
    let manifest = include_str!("../Cargo.toml");
    assert!(
        !manifest.contains("workspace = true"),
        "the shared crate is standalone; it cannot inherit a workspace"
    );
    assert!(
        !manifest.contains("path ="),
        "the shared crate must not depend on another path crate"
    );
}

#[test]
fn protocol_does_not_reference_rune_or_backend_internals() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    for entry in std::fs::read_dir(&root).expect("protocol src") {
        let path = entry.expect("entry").path();
        if path.extension().and_then(|value| value.to_str()) != Some("rs") {
            continue;
        }
        let source = std::fs::read_to_string(&path).expect("source");
        for forbidden in [
            "rune::",
            "stark_core",
            "stark_server",
            "stark_store",
            "axum::",
        ] {
            assert!(
                !source.contains(forbidden),
                "{} must not reference `{forbidden}`",
                path.display()
            );
        }
    }
}
