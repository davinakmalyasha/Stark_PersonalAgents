# Format, lint and test both Stark workspaces, the shared protocol
# crate, and the Code Mode worker (mirrors CI: rust-validate.yml +
# rune-validate.yml).
param(
    [switch]$SkipBackend,
    [switch]$SkipWasm,
    [switch]$SkipWorker
)

$ErrorActionPreference = "Stop"
$root = (Resolve-Path (Join-Path $PSScriptRoot "..")).Path
$desktop = Join-Path $root "desktop-rune"
$backend = Join-Path $root "backend-rs"
$shared = Join-Path $root "shared/stark-protocol"
$worker = Join-Path $backend "codemode-worker"

function Invoke-Step([string]$label, [string[]]$arguments, [string]$workingDirectory) {
    Write-Host ""
    Write-Host "==> $label"
    Push-Location $workingDirectory
    try {
        & cargo @arguments
        if ($LASTEXITCODE -ne 0) {
            throw "$label failed with exit code $LASTEXITCODE"
        }
    } finally {
        Pop-Location
    }
}

function Invoke-Checked([string]$label, [string]$exe, [string[]]$arguments, [string]$workingDirectory) {
    Write-Host ""
    Write-Host "==> $label"
    Push-Location $workingDirectory
    try {
        & $exe @arguments
        if ($LASTEXITCODE -ne 0) {
            throw "$label failed with exit code $LASTEXITCODE"
        }
    } finally {
        Pop-Location
    }
}

Invoke-Step "rune fmt" @(
    "fmt", "-p", "stark-theme", "-p", "stark-kit", "-p", "stark-rune-app",
    "-p", "stark-rune-web", "-p", "stark-launcher", "-p", "stark-updater", "--", "--check"
) $desktop

Invoke-Step "rune clippy (app)" @(
    "clippy", "-p", "stark-rune-app", "--features", "rune-real",
    "--all-targets", "--", "-D", "warnings"
) $desktop

Invoke-Step "rune clippy (launcher)" @(
    "clippy", "-p", "stark-launcher", "--all-targets", "--", "-D", "warnings"
) $desktop

Invoke-Step "rune clippy (updater)" @(
    "clippy", "-p", "stark-updater", "--all-targets", "--", "-D", "warnings"
) $desktop

Invoke-Step "rune tests (app)" @(
    "test", "-p", "stark-rune-app", "--features", "rune-real"
) $desktop

Invoke-Step "rune tests (launcher)" @("test", "-p", "stark-launcher") $desktop

Invoke-Step "rune tests (updater)" @("test", "-p", "stark-updater") $desktop

Invoke-Step "rune tests (kit/theme)" @("test", "-p", "stark-theme", "-p", "stark-kit") $desktop

Invoke-Step "rune tests (app, no features)" @("test", "-p", "stark-rune-app") $desktop

if (-not $SkipWasm) {
    Invoke-Step "rune wasm check" @(
        "check", "-p", "stark-rune-web", "--target", "wasm32-unknown-unknown"
    ) $desktop
}

if (-not $SkipBackend) {
    if (-not $SkipWorker) {
        Invoke-Checked "worker install" "bun" @("install", "--frozen-lockfile") $worker
        Invoke-Checked "worker typecheck" "bun" @("run", "typecheck") $worker
        Invoke-Checked "worker tests" "bun" @("test") $worker
        Invoke-Checked "worker build" "bun" @("run", "build") $worker
    }
    Invoke-Step "backend fmt" @("fmt", "--all", "--check") $backend
    Invoke-Step "backend clippy" @(
        "clippy", "--workspace", "--all-targets", "--", "-D", "warnings"
    ) $backend
    Invoke-Step "backend tests" @("test", "--workspace") $backend
    Invoke-Step "voice stt check" @("check", "-p", "stark-voice", "--features", "stt") $backend
    Invoke-Step "shared fmt" @("fmt", "--all", "--check") $shared
    Invoke-Step "shared clippy" @("clippy", "--all-targets", "--", "-D", "warnings") $shared
    Invoke-Step "shared tests" @("test") $shared
}

Write-Host ""
Write-Host "All checks passed."
