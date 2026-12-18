# Master release and update feed

The Rune desktop follows `master` directly. Every push to master builds a
signed Windows payload, publishes it to a dedicated feed repo, and the
installed app picks it up on its own. There is no nightly schedule, release
tag, or manual check step.

The same push also triggers `build-linux` and `deploy-vps`, so the VPS runs the
same commit as the desktop. `/api/health` reports the deployed commit in
`build`.

## Layout

```text
StarkRune.exe                 stable GUI-subsystem launcher/supervisor (product exe)
stark-rune.exe                the Rune UI
stark-server.exe              bundled backend
install.json                  rune-update ownership receipt (written/backfilled on first run)
models/                       shared voice models, shipped inside the update bundle
  stt/parakeet-unified-en-0.6b/parakeet-unified-en-0.6b-Q8_0.gguf
                              Parakeet Unified English, 731 MB
stark.ico                     shortcut/installer icon
set-appid.ps1                 installer helper for the taskbar identity
```

Updates staging lives outside the install root in the sibling
`.StarkRune-updates/` directory (the supervisor refuses a staging dir inside
the root it swaps).

The launcher, UI and bundled server all embed `stark.ico`. The launcher is a
Windows GUI binary, so a shortcut never opens a console window. The shortcuts
carry `com.stark.rune` as their AppUserModelID and the UI sets the same ID, so
the pinned shortcut groups with the running Rune window.

The version is computed per master build:

```text
<next-patch>-master.<run_number>.<run_attempt>
```

With `desktop-rune/Cargo.toml` at `2.7.0`, the first build is
`2.7.1-master.1.1`; the next is `2.7.1-master.2.1`, and so on. Numeric
pre-release identifiers compare numerically, so `master.10` is newer than
`master.9`.

## One-time setup

1. Create the public feed repo:

   ```text
   davinakmalyasha/Stark_Rune_Releases
   ```

2. Add this secret to the source repo:

   - `RELEASES_TOKEN` — a fine-grained PAT scoped to `Stark_Rune_Releases`
     with **Contents: Read and write**.

   Authenticode signing is configured exactly like upstream (`rune-update`
   trust policy): program trust comes from the embedded Authenticode publisher
   CN in `crates/stark-updater/src/windows.rs` (`EXPECTED_PUBLISHER`), verified
   by the workflow when `WINDOWS_CERT_BASE64` / `WINDOWS_CERT_PASSWORD` are
   set. Ed25519 manifest signing stays disabled upstream-style until Stark
   embeds a verifying key. Without a certificate, packaged builds keep the
   updater off (the same fail-closed state as an unsigned upstream build).

4. Add a `models` junction in the install root and install the shared
   Parakeet model (731 MB, SHA-256 below):

   ```powershell
   powershell -ExecutionPolicy Bypass -File scripts/install-parakeet.ps1
   ```

   Or use the existing junction:

   ```powershell
   New-Item -ItemType Junction `
     -Path "$env:LOCALAPPDATA\Programs\StarkRune\models" `
     -Target "D:\Stark\resources\models"
   ```

   Parakeet SHA-256:
   `4b50b6dd862bf6e346929aaf4f5eaacec003bfa3f56462d6c874b41ef2f38795`

## What a master push does

`.github/workflows/rune-master.yml`:

1. Waits for the commit's `rune-validate` / `rust-validate` checks when those
   workflows were triggered.
2. Edits the workspace version to the next-patch master version.
3. Builds the UI, launcher and bundled server.
4. Packages the flat install tree as a `.tar.zst` (`windows-x64-zst`)
   and, when a certificate is configured, Authenticode-signs the binaries.
5. Publishes the canonical `schema: 1` `latest-rune.json`, the payload and
   its checksum, the portable zip and the installer to `Stark_Rune_Releases`.
6. Updates the rolling `rune-master` release on the main repo so the
   downloadable installer is always the newest master build.

The feed release is created as a draft and only marked latest after every
asset is uploaded. A cancelled or failed build never becomes the update target.

`.github/workflows/build-linux.yml` builds the server artifact for every master
push, and `deploy-vps.yml` deploys that exact artifact after validation. The
deploy script writes `STARK_BUILD_SHA` into the service environment, and
`verify-cloud.sh` checks that `/api/health` reports the same revision.

## How the desktop updates

The updater is the shared `rune-update` crate at the pinned Rune rev,
one-to-one with upstream's desktop adapter (`crates/stark-updater` mirrors
`vendor/opencode/packages/desktop/features/updater`). It checks the canonical
`schema: 1` manifest in `latest-rune.json` (`StaticJsonFeed`, app `stark`,
artifact `desktop-rune`, channel `dev`, monotonic `sequence`, rollout 100)
ten seconds after launch and every ten minutes, with focus deferral and
stage backoff. A newer version downloads the `windows-x64-zst` payload,
verifies size/SHA-256 and the Authenticode publisher, stages it outside the
install root, and warms its binaries. The app keeps checking while a build is
ready, so a newer master release replaces the older staged one.

**Restart now** hands off to the out-of-process `--apply-update` supervisor
(quit consent via `QuitReason::Update`): it waits for the UI and bundled
server to exit, swaps the whole install root, refreshes Apps & features,
relaunches `StarkRune.exe`, and rolls back if the new build fails its
readiness check. Two failed applies quarantine that version. Nothing
auto-quits except the optional install-on-quit preference, and Later survives
a normal quit because staging lives outside the install root.

The updater payload is the whole flat install tree (launcher included), so
launcher, icon and shortcut changes ride along with normal updates; the NSIS
Setup is only needed for first install or repair, and its `com.stark.rune`
uninstall entry (with `InstallLocation`) is what makes a root an owned
install the updater may replace.

Settings > App updates shows the current version, the one action the
state offers (**Check now**, **Install and restart**, **Download Stark**,
**Updates unavailable**, …), status/progress lines, and the
auto-check / install-on-quit / release-notes switches backed by the shared
`plugin.updater` store. The browser build reports that web updates arrive
with the server deploy.

## Installing

Download the newest installer from the rolling `rune-master` release on the
main repo, or from `Stark_Rune_Releases`. Install per user; it runs
`StarkRune.exe` at the end.

Data lives in `%LOCALAPPDATA%\StarkRune\data` (override with
`STARK_HARNESS_ROOT`). The installer preserves it across updates and
uninstalls. The old Tauri app and `D:\StarkData` are not touched.

## Linux and macOS packages

Linux and macOS use the same flat layout and the same `rune-update`
supervisor, so install/rollback rules are unchanged. The platform package
scripts are build gates today; neither platform has a master update feed yet.

- **Linux:** `desktop-rune/packaging/package-linux.sh` builds the Rune UI with
  the `dbus` tray/theme feature and the CPU STT server. The tarball includes
  `install.sh` (per-user `~/.local` install) and `install-voice.sh` (pinned
  Parakeet + Silero models). Data lives in
  `$XDG_DATA_HOME/StarkRune/data`, or `~/.local/share/StarkRune/data`.
- **macOS:** `desktop-rune/packaging/package-macos.sh` builds `Stark.app` with
  the Metal backend, microphone usage text, hardened-runtime entitlements and
  a DMG. Set `MACOS_SIGN_IDENTITY` for Developer ID signing; notarization
  runs when `APPLE_ID`, `APPLE_TEAM_ID` and `APPLE_APP_PASSWORD` are present.
  Data lives in `~/Library/Application Support/StarkRune/data`.
- **Web/PWA:** the Linux server artifact includes `web/` beside the server.
  `stark-server` serves it same-origin; browser dictation needs the optional
  Parakeet/Silero models installed under `<harness_root>/models` (the deploy
  script prints the one-time command when they are missing).

## Verify a release

```bash
# The feed resolves to the newest master build.
curl -fsSL \
  https://github.com/davinakmalyasha/Stark_Rune_Releases/releases/latest/download/latest-rune.json

# The installer feed is public and the payload matches its checksum.
gh release view rune-master -R davinakmalyasha/Stark_PersonalAgents

# The VPS runs the same commit.
curl -fsS http://127.0.0.1:8123/api/health   # on the VPS
```

`scripts/verify-cloud.sh` runs the VPS-side health, backup/restore and
build-revision checks after every deploy.

## Local updater test

For a scratch test with a loopback feed (debug builds only, upstream-style):

```bash
STARK_RUNE_UPDATE_FEED=http://127.0.0.1:8765/latest-rune.json \
STARK_INSTALL_ROOT=/tmp/stark-rune-test \
STARK_RUNE_BUILD_CHANNEL=dev STARK_RUNE_VERSION=2.7.0-local \
  ./StarkRune.exe
```

Build a staged tree with `bash desktop-rune/packaging/package.sh --stage-only`
and serve its canonical `latest-rune.json` plus the `.tar.zst` payload.
Loopback debug feeds run with publisher policy disabled and `force_owned`,
so no receipt or certificate is needed to exercise check/stage/apply locally.
To test rollback, stage a fake newer build whose `--version` banner or first
frame fails; the supervisor must restore the previous root.

## Production activation (one time)

The updater engine is upstream's, and its trust rule is upstream's too:
packaged Windows builds verify the running and staged executables against
the Authenticode publisher CN in
`crates/stark-updater/src/windows.rs` (`EXPECTED_PUBLISHER`). Until a real
certificate is provisioned, the workflow's signing steps skip and installed
builds correctly show **Updates unavailable**. To activate:

1. Obtain a publicly trusted code-signing certificate (OV/EV `.pfx` export,
   or Azure Trusted Signing with an equivalent CI signing step) whose
   subject CN identifies Stark. A self-signed certificate only works on
   machines that trust its root — fine for a private smoke test, not for
   production users.
2. Set `EXPECTED_PUBLISHER` to that certificate's exact CN.
3. Add the repository secrets `WINDOWS_CERT_BASE64` (the `.pfx` bytes,
   base64) and `WINDOWS_CERT_PASSWORD`. The workflow signs
   `stark-rune.exe`, `stark-launcher.exe`, `stark-server.exe`, and the Setup
   installer, then fails the release unless every signature is `Valid` and
   its CN matches `EXPECTED_PUBLISHER`.
4. Cut a release and verify on a clean Windows machine: install via Setup,
   confirm Settings does not say unavailable and `install.json` appears,
   publish one newer build, then **Check now → Restart** and confirm the
   version advanced, data survived, and Apps & features shows the new
   version. Also smoke the failure path once (a build that dies before its
   first frame must roll back without a modal dialog).
5. Existing installs on the pre-`rune-update` updater cannot parse the
   canonical manifest; migrate them with one manual Setup install from the
   rolling release. After that, normal ten-minute updates apply.

macOS stays compile-wired only until a Developer ID identity is provisioned
(`STARK_RUNE_MAC_TEAM` at build time) and notarization is configured; Linux
has no update feed yet.
