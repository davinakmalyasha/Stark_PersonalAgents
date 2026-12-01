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
StarkRune.exe                 stable GUI-subsystem launcher/supervisor
current.json                  atomic { version, previous }
app/<version>/                stark-rune.exe + stark-server.exe + runtime
models/                       shared voice models, not duplicated per version
  stt/parakeet-unified-en-0.6b/parakeet-unified-en-0.6b-Q8_0.gguf
                              Parakeet Unified English, 731 MB
updates/                      staged payloads
stark.ico                     shortcut/installer icon
set-appid.ps1                 installer helper for the taskbar identity
```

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

2. Generate a passwordless minisign keypair outside the repository:

   ```bash
   minisign -G -W -p minisign.pub -s minisign.key
   ```

   CI cannot unlock a password-protected key. Keep `minisign.key` in a
   password manager or another secure backup. If it is lost, existing installs
   can never verify another update.

3. Add these secrets to the source repo:

   - `MINISIGN_SECRET_KEY` — the `minisign.key` contents.
   - `STARK_UPDATE_PUBKEY` — the `minisign.pub` contents.
   - `RELEASES_TOKEN` — a fine-grained PAT scoped to `Stark_Rune_Releases`
     with **Contents: Read and write**.

   Optional Authenticode signing: `WINDOWS_CERT_BASE64` and
   `WINDOWS_CERT_PASSWORD`. Minisign is required regardless.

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
4. Signs the payload with minisign.
5. Publishes `latest-rune.json`, the payload, signature, checksum, portable
   zip, installer and `update.pub` to `Stark_Rune_Releases`.
6. Updates the rolling `rune-master` release on the main repo so the
   downloadable installer is always the newest master build.

The feed release is created as a draft and only marked latest after every
asset is uploaded. A cancelled or failed build never becomes the update target.

`.github/workflows/build-linux.yml` builds the server artifact for every master
push, and `deploy-vps.yml` deploys that exact artifact after validation. The
deploy script writes `STARK_BUILD_SHA` into the service environment, and
`verify-cloud.sh` checks that `/api/health` reports the same revision.

## How the desktop updates

`updater.rs` checks `latest-rune.json` ten seconds after launch and every ten
minutes, following opencode-rune's updater. A newer version is downloaded,
checked against its size and SHA-256, verified with the embedded minisign
public key, extracted under `updates/<version>.staged`, and validated before
`ready.json` is written. The app keeps checking while a build is ready, so a
newer master release replaces the older staged one.

The toast offers **Restart now** and **Later**; the titlebar keeps a small
Update pill after Later. Restart moves the staged build into `app/<version>`
and writes `pending.json`. The launcher then switches `current.json`, starts
the new server and UI, and rolls back to the previous version if the new UI
exits within 20 seconds. `blocked.json` records a version that failed to start
so it is not retried. Nothing auto-quits, and Later survives a normal quit
because the staged build sits under `updates/`, outside launcher cleanup.

The updater payload contains only the staged build and `app/<version>`.
Changes to the launcher, the installer icon or the shortcut identity need one
new Setup run; after that the normal ten-minute master updates continue.
`runtime/updater.log` records every check, download, verification, stage and
failure.

The update row in Settings shows the current version, status, **Check now**
and **Restart** when a build is ready. The browser build reports that web
updates arrive with the server deploy.

## Installing

Download the newest installer from the rolling `rune-master` release on the
main repo, or from `Stark_Rune_Releases`. Install per user; it runs
`StarkRune.exe` at the end.

Data lives in `%LOCALAPPDATA%\StarkRune\data` (override with
`STARK_HARNESS_ROOT`). The installer preserves it across updates and
uninstalls. The old Tauri app and `D:\StarkData` are not touched.

## Linux and macOS packages

Linux and macOS use the same `current.json` + `app/<version>` layout, so the
launcher and rollback rules are unchanged. The platform package scripts are
build gates today; neither platform has a master update feed yet.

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

For a scratch test without production keys:

```bash
STARK_UPDATE_URL=http://127.0.0.1:8765/latest-rune.json \
STARK_UPDATE_PUBKEY="$(sed -n '2p' test-minisign.pub)" \
STARK_INSTALL_ROOT=/tmp/stark-rune-test \
  ./StarkRune.exe
```

Build a staged tree with `bash desktop-rune/packaging/package.sh --stage-only`
and serve its `latest-rune.json` plus payload. To test rollback, stage a fake
newer `stark-rune.exe` that exits immediately; the launcher must return to the
previous version and write `blocked.json`.

## Key custody

- Never commit `minisign.key`.
- Keep one offline backup outside the repo.
- Rotating the key requires a full installer for every existing install; the
  embedded key cannot verify releases signed by a different key.
