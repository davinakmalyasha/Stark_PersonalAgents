//! Stark-specific `rune_update` configuration: `StaticJsonFeed` over the canonical
//! `schema: 1` manifest published to the Stark releases repo, trust policies, and
//! host hooks. Mirrors upstream's `AnomalyFeed` ReleaseV1 feed settings.

use std::sync::Arc;
use std::time::Duration;

use rune_update::config::{
    DEFAULT_CHECK_INTERVAL, DEFAULT_INITIAL_DELAY, DEFAULT_MANIFEST_TIMEOUT,
    UpdaterConfig as RuneUpdaterConfig,
};
const DEFAULT_SERVICE_URL: &str = "https://github.com/davinakmalyasha/Stark_Rune_Releases/releases/latest/download/latest-rune.json";
use rune_update::feed::{
    Feed, StaticJsonFeed, VersionPolicy, allowed_update_url, is_loopback_http,
};
use rune_update::hooks::{ExternalOpen, ProfileLease, UpdateHooks};
use rune_update::model::BuildChannel;
use rune_update::trust::{MacTeamPolicy, SignatureMode, TrustPolicy, WindowsPublisherPolicy};

#[cfg(target_os = "linux")]
use crate::config_os::{linux_package_name, linux_wm_class};

/// Channel bundle IDs eligible for macOS team updates (`packages/desktop/src/main/identity.ts`).
pub const TEAM_BUNDLE_ID: &str = match option_env!("STARK_RUNE_BUILD_CHANNEL") {
    Some(ch) if matches!(ch.as_bytes(), b"stable") => "com.stark.rune",
    Some(ch) if matches!(ch.as_bytes(), b"beta") => "com.stark.rune.beta",
    _ => "com.stark.rune.dev",
};

const MAC_SIGNING_TEAM: &str = match option_env!("STARK_RUNE_MAC_TEAM") {
    Some(v) if !v.is_empty() => v,
    _ => "STARK_TEAM",
};
pub(crate) const LEGACY_ENV_PREFIX: &str = "STARK_UPDATE";
const HELPER_PREFIX: &str = "stark-update-helper-";

pub(crate) const GUI_EXE_NAMES: &[&str] = &["StarkRune", "stark-rune", "Stark Rune"];

pub(crate) const EXCLUDED_SIBLING_BINARIES: &[&str] = &["stark-server", "stark-launcher"];

#[cfg(any(target_os = "macos", target_os = "linux"))]
pub(crate) const PREWARM_DATA_FILES: &[&str] = &[
    ".deep_agents/desktop.json",
    ".deep_agents/servers.json",
    ".deep_agents/updater-kv.json",
];

/// A trimmed non-empty environment variable value.
#[allow(clippy::disallowed_methods)]
pub(crate) fn env(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty())
}

pub(crate) fn debug_feed() -> Option<String> {
    if !cfg!(debug_assertions) {
        return None;
    }
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    {
        env("STARK_RUNE_UPDATE_FEED").or_else(|| env("STARK_RUNE_RELEASE_URL"))
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        env("STARK_RUNE_UPDATE_FEED")
    }
}

#[cfg(target_os = "macos")]
pub(crate) fn debug_skip_gatekeeper() -> bool {
    cfg!(debug_assertions) && env("STARK_RUNE_SKIP_GATEKEEPER").as_deref() == Some("1")
}

pub(crate) fn harness_opt_in() -> bool {
    let update_feed = env("STARK_RUNE_UPDATE_FEED");
    let release_url = env("STARK_RUNE_RELEASE_URL");
    let allow = env("STARK_RUNE_ALLOW_HARNESS_UPDATES");
    rune_update::policy::opt_in_active(
        cfg!(debug_assertions),
        cfg!(any(target_os = "macos", target_os = "linux")),
        update_feed.as_deref(),
        release_url.as_deref(),
        allow.as_deref(),
    )
}

#[cfg(target_os = "macos")]
const NIX_MACOS_BUNDLE_ID_TAG: &[u8] = b"<string>com.stark.rune.nix</string>";
#[cfg(target_os = "macos")]
const INFO_PLIST_MAX_BYTES: u64 = 16 * 1024;

/// True when `STARK_DISABLE_AUTOUPDATE` (or the upstream
/// `OPENCODE_DISABLE_AUTOUPDATE`) is set to `1` or `true` (case-insensitive),
/// matching `packages/cli/src/services/updater.ts`.
pub(crate) fn env_autoupdate_disabled() -> bool {
    env("STARK_DISABLE_AUTOUPDATE")
        .or_else(|| env("OPENCODE_DISABLE_AUTOUPDATE"))
        .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"))
}

#[cfg(unix)]
fn path_in_nix_store(path: &std::path::Path) -> bool {
    path.to_string_lossy().contains("/nix/store/")
}

#[cfg(target_os = "macos")]
fn has_nix_macos_bundle_id(exe: &std::path::Path) -> bool {
    use std::io::Read as _;

    let Some(plist) = exe
        .parent()
        .and_then(std::path::Path::parent)
        .map(|contents| contents.join("Info.plist"))
    else {
        return false;
    };
    let Ok(file) = std::fs::File::open(plist) else {
        return false;
    };
    let mut buf = Vec::new();
    if file
        .take(INFO_PLIST_MAX_BYTES)
        .read_to_end(&mut buf)
        .is_err()
    {
        return false;
    }
    buf.windows(NIX_MACOS_BUNDLE_ID_TAG.len())
        .any(|window| window == NIX_MACOS_BUNDLE_ID_TAG)
}

/// True when the running executable belongs to a Nix install: under `/nix/store/` directly or
/// after resolving symlinks, or on macOS inside a copied `.app` bundle with the Nix bundle ID.
pub(crate) fn is_nix_install() -> bool {
    #[cfg(unix)]
    {
        let Ok(exe) = std::env::current_exe() else {
            return false;
        };
        if path_in_nix_store(&exe) {
            return true;
        }
        let canonical = std::fs::canonicalize(&exe).ok();
        if canonical.as_deref().is_some_and(path_in_nix_store) {
            return true;
        }
        #[cfg(target_os = "macos")]
        if has_nix_macos_bundle_id(&exe)
            || canonical
                .as_deref()
                .is_some_and(|path| path != exe.as_path() && has_nix_macos_bundle_id(path))
        {
            return true;
        }
        false
    }
    #[cfg(not(unix))]
    {
        false
    }
}

pub(crate) fn active_service_url() -> String {
    debug_feed().unwrap_or_else(|| DEFAULT_SERVICE_URL.to_owned())
}

fn effective_build_channel() -> &'static str {
    let ch = crate::build_channel();
    if ch == "local" {
        option_env!("STARK_RUNE_BUILD_CHANNEL")
            .filter(|s| !s.is_empty())
            .unwrap_or(ch)
    } else {
        ch
    }
}

pub(crate) fn feed_channel_for(_service_base: &str, build_channel: &str) -> String {
    match build_channel {
        "stable" => "stable".to_owned(),
        _ => "dev".to_owned(),
    }
}

fn wire_channel_for<'a>(_service_base: &str, feed_channel: &'a str) -> &'a str {
    feed_channel
}

fn initial_delay() -> Duration {
    env("STARK_RUNE_UPDATE_INITIAL_DELAY_MS")
        .and_then(|v| v.parse::<u64>().ok())
        .map_or(DEFAULT_INITIAL_DELAY, Duration::from_millis)
}

fn manifest_timeout() -> Duration {
    #[cfg(debug_assertions)]
    if crate::build_channel() == "local"
        && let Some(ms) = env("STARK_RUNE_MANIFEST_TIMEOUT_MS").and_then(|s| s.parse::<u64>().ok())
    {
        return Duration::from_millis(ms.max(50));
    }
    DEFAULT_MANIFEST_TIMEOUT
}

fn bundle_id_for_os() -> String {
    #[cfg(target_os = "macos")]
    {
        TEAM_BUNDLE_ID.to_owned()
    }
    #[cfg(target_os = "linux")]
    {
        linux_wm_class().to_owned()
    }
    #[cfg(windows)]
    {
        crate::windows_product()
            .map(|p| p.id().to_owned())
            .unwrap_or_else(|| TEAM_BUNDLE_ID.to_owned())
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
    {
        TEAM_BUNDLE_ID.to_owned()
    }
}

/// Builds Stark's `rune_update::config::UpdaterConfig`.
pub(crate) fn build_updater_config() -> RuneUpdaterConfig {
    let service = active_service_url();
    let build_ch = BuildChannel::parse(crate::build_channel());
    let feed_ch = feed_channel_for(&service, effective_build_channel());
    let version = crate::build_version();
    let user_agent = format!(
        "stark/{}/{version}/desktop",
        wire_channel_for(&service, &feed_ch)
    );
    let loopback_debug = cfg!(debug_assertions) && is_loopback_http(&service);

    let mut cfg = RuneUpdaterConfig::new(crate::build_info().product_name, version)
        .with_channels(build_ch, feed_ch)
        .with_legacy_env_prefix(LEGACY_ENV_PREFIX)
        .with_helper_prefix(HELPER_PREFIX)
        .with_user_agent(user_agent)
        .with_manifest_timeout(manifest_timeout());

    cfg.app_slug = "stark-rune".to_owned();
    cfg.bundle_id = bundle_id_for_os();
    cfg.initial_delay = initial_delay();
    cfg.check_interval = DEFAULT_CHECK_INTERVAL;
    cfg.auto_check = crate::auto_check_enabled();
    cfg.auto_install_on_ready = env("STARK_RUNE_AUTO_INSTALL_ON_READY").as_deref() == Some("1");
    cfg.install_on_quit = crate::install_on_quit_enabled();
    cfg.updates_dir = crate::updates_dir();
    cfg.gui_exe_names = GUI_EXE_NAMES.iter().map(|s| (*s).to_owned()).collect();
    cfg.excluded_sibling_binaries = EXCLUDED_SIBLING_BINARIES
        .iter()
        .map(|s| (*s).to_owned())
        .collect();

    // DIVERGES FROM vendor/opencode: Stark ships a single-file executable, so there
    // is no thin-launcher companion DLL to warm or hand off.
    #[cfg(target_os = "macos")]
    {
        cfg.extra_warm_binaries = vec!["Contents/Resources/stark-server".to_owned()];
    }
    #[cfg(target_os = "linux")]
    {
        cfg.extra_warm_binaries = vec![format!("share/{}/stark-server", linux_package_name())];
    }

    let mac_team = {
        #[cfg(target_os = "macos")]
        {
            if loopback_debug && debug_skip_gatekeeper() {
                MacTeamPolicy::Disabled
            } else {
                MacTeamPolicy::TeamId(MAC_SIGNING_TEAM.to_owned())
            }
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = loopback_debug;
            MacTeamPolicy::TeamId(MAC_SIGNING_TEAM.to_owned())
        }
    };

    let windows_publisher = {
        #[cfg(windows)]
        {
            if loopback_debug {
                WindowsPublisherPolicy::Disabled
            } else {
                WindowsPublisherPolicy::AnyOf(
                    crate::windows::ACCEPTED_PUBLISHERS
                        .iter()
                        .map(|s| (*s).to_owned())
                        .collect(),
                )
            }
        }
        #[cfg(not(windows))]
        {
            WindowsPublisherPolicy::AnyOf(vec![crate::windows::EXPECTED_PUBLISHER.to_owned()])
        }
    };

    // Keep Ed25519 verification disabled until Stark embeds a real verifying public key so
    // enabling manifest signing server-side never bricks installed clients.
    cfg.trust = TrustPolicy {
        ed25519_public_keys: Vec::new(),
        signature_mode: SignatureMode::Disabled,
        enforce_monotonic_sequence: false,
        mac_team,
        windows_publisher,
    };
    cfg
}

pub(crate) fn build_feed(service: &str, feed_channel: &str) -> Arc<dyn Feed> {
    // The same settings upstream's `AnomalyFeed` ReleaseV1 mode uses for its nested
    // `StaticJsonFeed` (see `rune-update` feed/anomaly.rs).
    Arc::new(
        StaticJsonFeed::new(service.to_owned())
            .with_id("stark")
            .with_version_policy(VersionPolicy::Different)
            .with_allow_origin_absolute_paths(true)
            .with_require_rollout_percent(true)
            .with_expected_identity("stark", "desktop-rune", feed_channel),
    )
}

/// Parses a raw `rune-update` apply-failure string (`"Could not install <ver>: <why>"` on
/// macOS/Linux or `"Failed to install update <ver>: <why>"` on Windows) and formats it once
/// through the localized `rune.updater.applyFailed` template.
pub(crate) fn format_raw_apply_error(err: &str) -> Option<String> {
    let rest = err
        .strip_prefix("Could not install ")
        .or_else(|| err.strip_prefix("Failed to install update "))?;
    let (version, why) = rest.split_once(": ")?;
    Some(
        opencode_i18n::t!(
            "rune.updater.applyFailed",
            version = version,
            why = crate::default_plain_error(why)
        )
        .to_string(),
    )
}

/// Formats an apply-failure or updater error string once, preserving already-localized text.
pub(crate) fn format_apply_error(err: &str) -> String {
    format_raw_apply_error(err).unwrap_or_else(|| crate::plain_error(err))
}

/// Host hooks wiring profile lease, URL policy, `harness_log`, and user-facing error formatting.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct StarkUpdateHooks;

impl UpdateHooks for StarkUpdateHooks {
    fn holds_profile(&self) -> ProfileLease {
        match crate::holds_profile() {
            Some(true) => ProfileLease::Held,
            Some(false) => ProfileLease::NotHeld,
            None => ProfileLease::Unknown,
        }
    }

    fn preflight_external_url(&self, url: &str) -> Result<(), String> {
        if !browser_policy::is_safe_os_external_url(url) || !allowed_update_url(url) {
            return Err(format!("refusing unsafe external download URL: {url}"));
        }
        Ok(())
    }

    fn open_external_url(&self, url: &str) -> Result<ExternalOpen, String> {
        if harness_log::record("openExternal", &[("url", url)]) {
            Ok(ExternalOpen::Handled)
        } else {
            Ok(ExternalOpen::UseSystemDefault)
        }
    }

    fn format_error(&self, err: &str) -> String {
        format_apply_error(err)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rune_update::feed::{CheckCtx, FeedOutcome};
    use rune_update::model::{BuildChannel, InstallKind, TargetArch, TargetOs, TargetPlatform};
    use rune_update::transport::{HttpRequest, HttpResponse, Transport, TransportError};

    struct NoTransport;

    impl Transport for NoTransport {
        fn get(&self, _req: &HttpRequest) -> Result<HttpResponse, TransportError> {
            Err(TransportError::Network("unused in parse tests".to_owned()))
        }
    }

    fn ctx() -> CheckCtx<'static> {
        CheckCtx {
            transport: &NoTransport,
            platform: TargetPlatform {
                os: TargetOs::Windows,
                arch: TargetArch::X86_64,
                install: InstallKind::WindowsBundle,
            },
            current_version: "2.7.0",
            installed_sha256: None,
            build_channel: BuildChannel::Dev,
            feed_channel: "dev",
            rollout_bucket: 0,
            preferred_targets: &["windows-x64-zst", "windows-x64"],
            cache: None,
        }
    }

    fn manifest(version: &str) -> String {
        format!(
            r#"{{"schema":1,"app":"stark","artifact":"desktop-rune","channel":"dev","sequence":7,"release":{{"version":"{version}","rollout_percent":100,"targets":{{"windows-x64-zst":{{"url":"https://example.test/stark.zip","size":1234,"sha256":"{}"}}}}}}}}"#,
            "a".repeat(64)
        )
    }

    #[test]
    fn canonical_manifest_parses_as_available() {
        let feed = build_feed("https://example.test/latest-rune.json", "dev");
        let body = manifest("2.8.0");
        // `build_feed` wraps the canonical feed; parse through a fresh static feed
        // configured identically to assert the wire shape Stark's CI publishes.
        let static_feed = StaticJsonFeed::new("https://example.test/latest-rune.json")
            .with_version_policy(VersionPolicy::Different)
            .with_allow_origin_absolute_paths(true)
            .with_require_rollout_percent(true)
            .with_expected_identity("stark", "desktop-rune", "dev");
        let _ = feed;
        let outcome = static_feed.parse_body(&body, &ctx(), false).unwrap();
        match outcome {
            FeedOutcome::Available(candidate) => {
                assert_eq!(candidate.offer.version, "2.8.0");
                assert_eq!(candidate.target_key, "windows-x64-zst");
                assert_eq!(candidate.offer.sequence, Some(7));
            }
            other => panic!("expected Available, got {other:?}"),
        }
    }

    #[test]
    fn canonical_manifest_same_version_is_up_to_date() {
        let static_feed = StaticJsonFeed::new("https://example.test/latest-rune.json")
            .with_version_policy(VersionPolicy::Different)
            .with_require_rollout_percent(true)
            .with_expected_identity("stark", "desktop-rune", "dev");
        let outcome = static_feed
            .parse_body(&manifest("2.7.0"), &ctx(), false)
            .unwrap();
        assert!(matches!(outcome, FeedOutcome::UpToDate));
    }

    #[test]
    fn static_feed_fetches_canonical_manifest_over_loopback() {
        use std::io::{Read, Write};
        let body = manifest("2.8.0");
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server_body = body.clone();
        let server = std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut buf = [0u8; 4096];
                let _ = stream.read(&mut buf);
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    server_body.len(),
                    server_body
                );
                let _ = stream.write_all(resp.as_bytes());
            }
        });
        let url = format!("http://127.0.0.1:{port}/latest-rune.json");
        let feed = build_feed(&url, "dev");
        let transport = crate::transport::NetTrustTransport::new();
        let ctx = CheckCtx {
            transport: &transport,
            platform: TargetPlatform {
                os: TargetOs::Windows,
                arch: TargetArch::X86_64,
                install: InstallKind::WindowsBundle,
            },
            current_version: "2.7.0",
            installed_sha256: None,
            build_channel: BuildChannel::Dev,
            feed_channel: "dev",
            rollout_bucket: 0,
            preferred_targets: &["windows-x64-zst", "windows-x64"],
            cache: None,
        };
        let outcome = <dyn rune_update::feed::Feed>::check(feed.as_ref(), &ctx).unwrap();
        server.join().unwrap();
        match outcome {
            FeedOutcome::Available(candidate) => {
                assert_eq!(candidate.offer.version, "2.8.0");
                assert_eq!(candidate.target_key, "windows-x64-zst");
            }
            other => panic!("expected Available over loopback, got {other:?}"),
        }
    }

    #[test]
    fn feed_channel_mapping_matches_upstream_shape() {
        assert_eq!(
            feed_channel_for("https://example.test/x.json", "stable"),
            "stable"
        );
        assert_eq!(
            feed_channel_for("https://example.test/x.json", "beta"),
            "dev"
        );
        assert_eq!(
            feed_channel_for("https://example.test/x.json", "dev"),
            "dev"
        );
        assert_eq!(
            feed_channel_for("https://example.test/x.json", "local"),
            "dev"
        );
    }
}
