//! Experimental flag resolution — a port of upstream
//! `packages/core/src/flag/resolve.ts` over the registry in
//! `packages/schema/src/config/flag.ts` (MIT, OpenCode authors).
//!
//! Flags default on in local and dev builds and off in releases, except
//! opt-in-only flags (`todo`), which must be named explicitly. Local-only
//! flags (`opencode_api`) are off outside local/dev whatever the
//! environment says.
//!
//! The `experimental.*` layer is fed from the process-global config
//! documents (`document::refresh_global`, refreshed at config-store
//! open/reload): the highest-priority global-layer document that sets
//! `experimental` wins wholesale, as upstream.
//!
//! DIVERGES FROM vendor/opencode (packages/core/src/flag/resolve.ts):
//! upstream resolves flags per Location from every document layer
//! including project documents; Stark's flags are process-global, so
//! project-layer `experimental` keys feed instruction selection only,
//! never flag resolution.

use std::collections::BTreeMap;

/// Upstream `ConfigFlag.wildcard`: enables every flag except opt-in-only.
pub const WILDCARD: &str = "all";

/// Upstream `ConfigFlag.registry` keys, in registry order
/// (packages/schema/src/config/flag.ts at the pinned reference).
pub const REGISTRY: &[&str] = &[
    "todo",
    "media_blob",
    "session_asset",
    "artifacts",
    "console_watches",
    "model_promotions",
    "model_speeds",
    "full_codemode",
    "codemode_wait",
    "subagent_join",
    "codemode_repl",
    "codemode_shell_timeout",
    "codemode_agents",
    "machines",
    "home_memory",
    "project_overlay",
    "opencode_api",
    "idle_compaction",
    "compaction_jobs",
    "sqlite_fts",
    "portkey",
    "bifrost",
    "identity_status",
    "browser_stream_tunnel",
    "rich_media",
    "mcp_apps",
    "no_project",
    "sidebar_multi_select",
    "env_secrets",
];

/// Upstream `ConfigFlag.ui`: flags reported to clients so they can
/// adapt their UI.
pub const UI_FLAGS: &[&str] = &[
    "full_codemode",
    "mcp_apps",
    "env_secrets",
    "sidebar_multi_select",
    "no_project",
];

/// Flags that skip both wildcards and default off on every channel.
pub const OPT_IN_ONLY: &[&str] = &[
    "todo",
    "codemode_wait",
    "env_secrets",
    "model_speeds",
    "idle_compaction",
];

/// Flags that stay off outside local/dev builds, whatever overrides
/// say. Upstream is `{opencode_api}`.
pub const LOCAL_ONLY: &[&str] = &["opencode_api"];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    Env,
    Config,
    Default,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct State {
    pub enabled: bool,
    pub source: Source,
}

/// Stark's build channel for flag defaults: debug builds are upstream
/// "dev"; packaged releases are any other channel, which keeps flags off
/// so none turns on by accident.
pub fn channel() -> &'static str {
    if cfg!(debug_assertions) {
        "dev"
    } else {
        "release"
    }
}

fn on_by_default(channel: &str) -> bool {
    channel == "local" || channel == "dev"
}

/// Port of upstream `FlagResolve.resolve`.
///
/// `overrides` is the `OPENCODE_FLAGS` value: a comma-separated list such
/// as `artifacts,-media_blob`; a leading `-` turns a flag off, and `all`
/// enables all flags except opt-in-only ones and any disabled in the same
/// list. `experimental` is the `experimental.<key>` layer; `all_flags` is
/// the global config switch in the same layer (an explicit per-key value
/// wins over it; `all_flags: false` falls through rather than forcing off).
pub fn resolve(
    overrides: Option<&str>,
    experimental: &BTreeMap<String, bool>,
    channel: &str,
) -> BTreeMap<String, State> {
    let mut env: BTreeMap<&str, bool> = BTreeMap::new();
    for item in overrides.unwrap_or_default().split(',') {
        let item = item.trim();
        if item.is_empty() {
            continue;
        }
        match item.strip_prefix('-') {
            Some(key) => {
                env.insert(key, false);
            }
            None => {
                env.insert(item, true);
            }
        }
    }
    let all = env.get(WILDCARD) == Some(&true);
    let all_flags = experimental.get("all_flags") == Some(&true);
    let mut out = BTreeMap::new();
    for key in REGISTRY {
        if LOCAL_ONLY.contains(key) && !on_by_default(channel) {
            out.insert(
                key.to_string(),
                State {
                    enabled: false,
                    source: Source::Default,
                },
            );
            continue;
        }
        let opt_in_only = OPT_IN_ONLY.contains(key);
        let override_value = env
            .get(key)
            .copied()
            .or_else(|| (all && !opt_in_only).then_some(true));
        let configured = experimental
            .get(*key)
            .copied()
            .or_else(|| (all_flags && !opt_in_only).then_some(true));
        let (enabled, source) = if let Some(value) = override_value {
            (value, Source::Env)
        } else if let Some(value) = configured {
            (value, Source::Config)
        } else {
            (!opt_in_only && on_by_default(channel), Source::Default)
        };
        out.insert(key.to_string(), State { enabled, source });
    }
    out
}

static GLOBAL_EXPERIMENTAL: std::sync::OnceLock<std::sync::RwLock<BTreeMap<String, bool>>> =
    std::sync::OnceLock::new();

/// Replaces the process-global `experimental.*` layer (set by
/// `document::refresh_global` at config-store open/reload).
pub fn set_global_experimental(map: BTreeMap<String, bool>) {
    let cell = GLOBAL_EXPERIMENTAL.get_or_init(|| std::sync::RwLock::new(BTreeMap::new()));
    if let Ok(mut guard) = cell.write() {
        *guard = map;
    }
}

static GLOBAL_INTEGRATION: std::sync::OnceLock<std::sync::RwLock<Vec<serde_json::Value>>> =
    std::sync::OnceLock::new();

/// Replaces the process-global integration documents (Console
/// remote config snapshots applied by the server poll loop). These
/// load right after the global layer in `document::load_documents`.
pub fn set_global_integration(documents: Vec<serde_json::Value>) {
    let cell = GLOBAL_INTEGRATION.get_or_init(|| std::sync::RwLock::new(Vec::new()));
    if let Ok(mut guard) = cell.write() {
        *guard = documents;
    }
}

pub fn global_integration() -> Vec<serde_json::Value> {
    GLOBAL_INTEGRATION
        .get()
        .and_then(|cell| cell.read().ok().map(|guard| guard.clone()))
        .unwrap_or_default()
}

pub fn global_experimental() -> BTreeMap<String, bool> {
    GLOBAL_EXPERIMENTAL
        .get()
        .and_then(|cell| cell.read().ok().map(|guard| guard.clone()))
        .unwrap_or_default()
}

/// Resolve from the process environment on Stark's build channel.
pub fn resolve_env() -> BTreeMap<String, State> {
    let overrides = std::env::var("OPENCODE_FLAGS").ok();
    resolve(overrides.as_deref(), &global_experimental(), channel())
}

/// Whether one flag is enabled in the process environment right now.
/// Unregistered keys are always false (upstream map access by key).
pub fn enabled(key: &str) -> bool {
    resolve_env().get(key).is_some_and(|state| state.enabled)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state(map: &BTreeMap<String, State>, key: &str) -> (bool, Source) {
        let state = map.get(key).unwrap();
        (state.enabled, state.source)
    }

    #[test]
    fn local_and_dev_default_on_release_default_off() {
        for channel in ["local", "dev"] {
            let map = resolve(None, &BTreeMap::new(), channel);
            assert_eq!(state(&map, "full_codemode"), (true, Source::Default));
            assert_eq!(state(&map, "todo"), (false, Source::Default));
        }
        let map = resolve(None, &BTreeMap::new(), "release");
        assert_eq!(state(&map, "full_codemode"), (false, Source::Default));
        assert_eq!(state(&map, "opencode_api"), (false, Source::Default));
    }

    #[test]
    fn env_overrides_win_and_minus_turns_off() {
        let map = resolve(Some("all,-media_blob"), &BTreeMap::new(), "release");
        assert_eq!(state(&map, "artifacts"), (true, Source::Env));
        assert_eq!(state(&map, "media_blob"), (false, Source::Env));
        // Opt-in-only skips the wildcard.
        assert_eq!(state(&map, "todo"), (false, Source::Default));
        let map = resolve(Some("todo"), &BTreeMap::new(), "release");
        assert_eq!(state(&map, "todo"), (true, Source::Env));
    }

    #[test]
    fn explicit_env_beats_wildcard_regardless_of_order() {
        let map = resolve(Some("-full_codemode,all"), &BTreeMap::new(), "local");
        // Upstream builds the map first (last wins for a repeated key) and
        // the wildcard only fills keys the env never named.
        assert_eq!(state(&map, "full_codemode"), (false, Source::Env));
        let map = resolve(Some("all,-full_codemode"), &BTreeMap::new(), "local");
        assert_eq!(state(&map, "full_codemode"), (false, Source::Env));
    }

    #[test]
    fn local_only_flags_stay_off_outside_local_dev_even_when_named() {
        let map = resolve(
            Some("opencode_api"),
            &BTreeMap::from([("opencode_api".to_string(), true)]),
            "release",
        );
        assert_eq!(state(&map, "opencode_api"), (false, Source::Default));
        let map = resolve(Some("opencode_api"), &BTreeMap::new(), "dev");
        assert_eq!(state(&map, "opencode_api"), (true, Source::Env));
    }

    #[test]
    fn registry_matches_upstream_flag_registry() {
        // Exact upstream ConfigFlag.registry order/count at pin 1b0a3af3.
        assert_eq!(REGISTRY.len(), 29);
        let expected = [
            "todo",
            "media_blob",
            "session_asset",
            "artifacts",
            "console_watches",
            "model_promotions",
            "model_speeds",
            "full_codemode",
            "codemode_wait",
            "subagent_join",
            "codemode_repl",
            "codemode_shell_timeout",
            "codemode_agents",
            "machines",
            "home_memory",
            "project_overlay",
            "opencode_api",
            "idle_compaction",
            "compaction_jobs",
            "sqlite_fts",
            "portkey",
            "bifrost",
            "identity_status",
            "browser_stream_tunnel",
            "rich_media",
            "mcp_apps",
            "no_project",
            "sidebar_multi_select",
            "env_secrets",
        ];
        assert_eq!(REGISTRY, &expected);
        assert_eq!(
            UI_FLAGS,
            &[
                "full_codemode",
                "mcp_apps",
                "env_secrets",
                "sidebar_multi_select",
                "no_project"
            ]
        );
        assert_eq!(
            OPT_IN_ONLY,
            &[
                "todo",
                "codemode_wait",
                "env_secrets",
                "model_speeds",
                "idle_compaction"
            ]
        );
        assert_eq!(LOCAL_ONLY, &["opencode_api"]);

        // Opt-in-only keys skip the wildcard in every channel.
        let map = resolve(Some("all"), &BTreeMap::new(), "local");
        assert_eq!(state(&map, "env_secrets"), (false, Source::Default));
        assert_eq!(state(&map, "codemode_wait"), (false, Source::Default));
        assert_eq!(state(&map, "idle_compaction"), (false, Source::Default));
        assert_eq!(state(&map, "model_speeds"), (false, Source::Default));
        let map = resolve(
            Some("env_secrets,model_speeds,codemode_wait,idle_compaction"),
            &BTreeMap::new(),
            "release",
        );
        assert_eq!(state(&map, "env_secrets"), (true, Source::Env));
        assert_eq!(state(&map, "model_speeds"), (true, Source::Env));
        assert_eq!(state(&map, "codemode_wait"), (true, Source::Env));
        assert_eq!(state(&map, "idle_compaction"), (true, Source::Env));
        // New default-on keys follow the channel.
        let map = resolve(None, &BTreeMap::new(), "dev");
        for key in [
            "session_asset",
            "subagent_join",
            "bifrost",
            "identity_status",
            "no_project",
        ] {
            assert_eq!(state(&map, key), (true, Source::Default), "{key}");
        }
        let map = resolve(None, &BTreeMap::new(), "release");
        for key in [
            "session_asset",
            "subagent_join",
            "bifrost",
            "identity_status",
            "no_project",
        ] {
            assert_eq!(state(&map, key), (false, Source::Default), "{key}");
        }
    }

    #[test]
    fn config_layer_and_all_flags_match_upstream() {
        let experimental = BTreeMap::from([
            ("full_codemode".to_string(), false),
            ("all_flags".to_string(), true),
        ]);
        let map = resolve(None, &experimental, "local");
        // Explicit per-key config beats all_flags.
        assert_eq!(state(&map, "full_codemode"), (false, Source::Config));
        assert_eq!(state(&map, "artifacts"), (true, Source::Config));
        // Env beats config.
        let map = resolve(Some("-artifacts"), &experimental, "local");
        assert_eq!(state(&map, "artifacts"), (false, Source::Env));
        // all_flags: false falls through to the channel default.
        let experimental = BTreeMap::from([("all_flags".to_string(), false)]);
        let map = resolve(None, &experimental, "local");
        assert_eq!(state(&map, "artifacts"), (true, Source::Default));
    }
}
