//! Windows publisher constant (checked by release verification), Stark's per-channel
//! Windows install identity, and thin `rune_update::windows` platform / supervisor
//! builders. Mirrors `vendor/opencode/packages/desktop/features/updater/src/windows.rs`
//! and `vendor/opencode/packages/desktop/crates/win-install/src/product.rs` with Stark
//! identity constants only.

/// Who signs every program of a release: the signing certificate's subject name as
/// `CertGetNameStringW` reads it (`CERT_NAME_SIMPLE_DISPLAY_TYPE`: the CN). The release
/// workflow's publisher check reads it from here. Set it to the code-signing
/// certificate's CN when Stark's Authenticode certificate is provisioned; until then
/// packaged builds correctly keep the updater off, exactly like an unsigned upstream
/// build.
pub const EXPECTED_PUBLISHER: &str = "Stark";

#[cfg(windows)]
pub const ACCEPTED_PUBLISHERS: &[&str] = &[EXPECTED_PUBLISHER];

/// The app's executable in the install root (the supervised launcher).
pub const EXE: &str = "StarkRune.exe";
/// Display publisher name shown in Apps & features and PE `CompanyName`.
pub const PUBLISHER: &str = "Stark";
/// The URL scheme registered for deep links.
pub const STARK_SCHEME: &str = "stark-rune";
pub const STABLE_ID: &str = "com.stark.rune";
pub const BETA_ID: &str = "com.stark.rune.beta";
pub const DEV_ID: &str = "com.stark.rune.dev";
pub const LOCAL_ID: &str = "com.stark.rune.local";
/// Internal single-instance lock namespace shared across upgrades.
pub(crate) const FAMILY: &str = "com.stark.rune";

/// The name a build of `channel` shows when its title isn't set.
pub fn default_name(channel: Option<&str>) -> &'static str {
    match channel {
        Some("stable") => "Stark Rune",
        Some("beta") => "Stark Rune Beta",
        _ => "Stark Rune Dev",
    }
}

fn default_id(channel: Option<&str>) -> &'static str {
    match channel {
        Some("stable") => STABLE_ID,
        Some("beta") => BETA_ID,
        Some("dev") => DEV_ID,
        _ => LOCAL_ID,
    }
}

fn default_scheme(channel: Option<&str>) -> String {
    match channel {
        Some("stable" | "dev") => STARK_SCHEME.to_owned(),
        Some("beta") => "stark-rune-beta".to_owned(),
        _ => "stark-rune-local".to_owned(),
    }
}

/// One build's identity: its name, its AppUserModelID and its own URL scheme.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Product {
    name: String,
    folder: String,
    id: String,
    scheme: String,
    version: String,
}

impl Product {
    /// Stark's single production identity for a build `channel`: every
    /// non-local channel installs under the stable app id (the NSIS
    /// `com.stark.rune` uninstall entry and shortcut AppUserModelID), while
    /// the feed/build channel still distinguishes dev/beta/stable releases.
    /// Local builds keep the local identity.
    pub fn for_channel(channel: &str, version: &str) -> Product {
        let bundle = if channel == "local" {
            None
        } else {
            Some(STABLE_ID)
        };
        Self::from_build(Some("Stark Rune"), bundle, Some(channel), None, version)
    }

    /// This build's production identity from the compile-time channel env.
    pub fn current(version: &str) -> Product {
        let channel = option_env!("STARK_RUNE_BUILD_CHANNEL")
            .filter(|s| !s.is_empty())
            .unwrap_or("local");
        Self::for_channel(channel, version)
    }

    /// The build's identity from its compile-time environment.
    pub fn from_build(
        title: Option<&str>,
        bundle_id: Option<&str>,
        channel: Option<&str>,
        scheme: Option<&str>,
        version: &str,
    ) -> Product {
        fn set(v: Option<&str>) -> Option<&str> {
            v.filter(|v| !v.is_empty())
        }
        let name = set(title).unwrap_or_else(|| default_name(channel));
        let id = set(bundle_id)
            .unwrap_or_else(|| default_id(channel))
            .to_owned();
        let scheme = match set(scheme) {
            Some(scheme) => scheme.to_ascii_lowercase(),
            None => default_scheme(channel),
        };
        Product {
            name: name.to_owned(),
            // The NSIS installer's `%LOCALAPPDATA%\Programs\StarkRune`.
            folder: "StarkRune".to_owned(),
            id,
            scheme,
            version: version.to_owned(),
        }
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn id(&self) -> &str {
        &self.id
    }

    pub fn scheme(&self) -> &str {
        &self.scheme
    }

    pub fn family(&self) -> &str {
        FAMILY
    }

    pub fn version(&self) -> &str {
        &self.version
    }

    pub fn folder(&self) -> String {
        self.folder.clone()
    }

    /// Converts this Stark channel identity into a generic
    /// `rune_update::win_install::ProductSpec`.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn to_spec(&self) -> rune_update::win_install::ProductSpec {
        let build_channel = option_env!("STARK_RUNE_BUILD_CHANNEL")
            .filter(|s| !s.is_empty())
            .unwrap_or("local");
        let feed_channel = if build_channel == "stable" {
            "stable"
        } else {
            "dev"
        };
        #[cfg(windows)]
        let protected_data_dirs = {
            let mut dirs = Vec::new();
            if let Some(local) = rune_update::win_install::folders::local_app_data() {
                dirs.push(local.join("StarkRune").join("data"));
            }
            if let Some(env_local) = std::env::var_os("LOCALAPPDATA")
                .map(std::path::PathBuf::from)
                .filter(|p| p.is_absolute())
            {
                dirs.push(env_local.join("StarkRune").join("data"));
            }
            dirs
        };
        #[cfg(not(windows))]
        let protected_data_dirs = Vec::new();
        let mut spec =
            rune_update::win_install::ProductSpec::new(&self.name, &self.id, EXE, &self.version)
                .with_folder(&self.folder)
                .with_family(
                    STABLE_ID,
                    vec![BETA_ID.to_owned(), DEV_ID.to_owned(), LOCAL_ID.to_owned()],
                )
                .with_scheme(&self.scheme)
                .with_app_artifact("stark", "desktop-rune")
                .with_channels(build_channel, feed_channel)
                .with_publisher(PUBLISHER)
                .with_accepted_artifacts(vec!["stark-rune".to_owned()])
                .with_allowed_existing_exes(vec!["stark-rune.exe".to_owned()])
                .with_protected_data_dirs(protected_data_dirs);
        if self.id == LOCAL_ID {
            spec = spec.with_shortcut_basename(format!("{} (Local)", self.name));
        }
        spec
    }
}

#[cfg(windows)]
pub(crate) const POLICY_KEY: &str = r"SOFTWARE\Policies\Stark\StarkRune";

#[cfg(windows)]
pub(crate) struct WindowsBuildArgs<'a> {
    pub exe: &'a std::path::Path,
    pub config: rune_update::config::UpdaterConfig,
    pub feed: std::sync::Arc<dyn rune_update::feed::Feed>,
    pub transport: std::sync::Arc<dyn rune_update::transport::Transport>,
    pub store: std::sync::Arc<dyn rune_update::store::UpdateStore>,
    pub hooks: std::sync::Arc<dyn rune_update::hooks::UpdateHooks>,
    pub product: Option<Product>,
    pub force_owned: bool,
}

#[cfg(windows)]
pub(crate) fn build_platform(
    args: WindowsBuildArgs<'_>,
) -> Option<std::sync::Arc<rune_update::windows::WindowsPlatform>> {
    let preferred_targets = if cfg!(target_arch = "aarch64") {
        vec!["windows-arm64-zst".to_owned(), "windows-arm64".to_owned()]
    } else {
        vec!["windows-x64-zst".to_owned(), "windows-x64".to_owned()]
    };
    let opts = rune_update::windows::WindowsOptions {
        policy_key: Some(POLICY_KEY.to_owned()),
        product: args.product.map(|p| p.to_spec()),
        preferred_targets,
        relaunch_args: None,
        external_installer_url: None,
        force_owned: args.force_owned,
    };
    rune_update::windows::WindowsPlatform::build(
        args.exe,
        args.config,
        args.feed,
        args.transport,
        Some(args.store),
        Some(args.hooks),
        opts,
    )
}

#[cfg(windows)]
pub(crate) fn supervisor_config(
    product: &Product,
) -> rune_update::windows::supervisor::SupervisorConfig {
    // `--apply-update` exits before storage opens, so pass `store: None` instead of an
    // unconfigured `StarkUpdateStore`.
    let spec = product.to_spec();
    rune_update::windows::supervisor::SupervisorConfig {
        companion_dll: None,
        product: Some(spec.clone()),
        registry_base: None,
        on_post_publish_refresh: Some(std::sync::Arc::new(move |root: &std::path::Path| {
            rune_update::win_install::refresh(&spec, root)
        })),
        store: None,
        exit_wait_ms: None,
        ready_timeout: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn production_channels_install_under_the_stable_identity() {
        for channel in ["dev", "beta", "stable"] {
            let product = Product::for_channel(channel, "2.7.1-master.1.1");
            assert_eq!(product.id(), STABLE_ID, "{channel}");
            assert_eq!(product.name(), "Stark Rune", "{channel}");
            assert_eq!(product.folder(), "StarkRune", "{channel}");
            let spec = product.to_spec();
            assert_eq!(spec.app_id, STABLE_ID);
            assert_eq!(spec.folder, "StarkRune");
            assert_eq!(spec.exe, EXE);
        }
        let local = Product::for_channel("local", "2.7.0");
        assert_eq!(local.id(), LOCAL_ID);
    }
}
