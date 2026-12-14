# Pull the vendored upstream reference to latest dev.
# Usage: .\scripts\vendor-pull.ps1
# Updates vendor/opencode in place (see vendor/VENDOR.md), prints the new SHA,
# and prints the rune rev packages/desktop now pins so desktop-rune/Cargo.toml
# + Cargo.lock can be bumped in lockstep when porting UI changes.

$ErrorActionPreference = "Stop"
$root = (Resolve-Path (Join-Path $PSScriptRoot "..")).Path

function Update-One([string]$path) {
    Write-Host ""
    Write-Host "==> updating $path"
    git -C "$root" submodule update --remote --merge -- "$path"
    $dir = Join-Path $root $path
    $sha = (git -C "$dir" rev-parse HEAD).Trim()
    $log = (git -C "$dir" log -1 --format='%h %ci %s')
    Write-Host "    $log"
    return $sha
}

$opencodeRef = Update-One "vendor/opencode"

Write-Host ""
Write-Host "New pin (record in vendor/VENDOR.md):"
Write-Host "  opencode: $opencodeRef"

$refCargo = Join-Path $root "vendor/opencode/packages/desktop/Cargo.toml"
$runeRev = (Select-String -Path $refCargo -Pattern 'git = "https://github.com/anomalyco/rune", rev = "([0-9a-f]{40})"' |
    Select-Object -First 1).Matches.Groups[1].Value
Write-Host ""
Write-Host "opencode packages/desktop now pins rune rev: $runeRev"

$ourCargo = Join-Path $root "desktop-rune/Cargo.toml"
$ourRev = (Select-String -Path $ourCargo -Pattern 'rev = "([0-9a-f]{40})"' |
    Select-Object -First 1).Matches.Groups[1].Value
Write-Host "desktop-rune currently pins:                $ourRev"
if ($runeRev -ne $ourRev) {
    Write-Host "ACTION: bump desktop-rune/Cargo.toml (+ lockfile) to $runeRev when porting UI changes." -ForegroundColor Yellow
} else {
    Write-Host "Rune revs already match."
}

Write-Host ""
Write-Host "Next: port any upstream behavior changes (see vendor/VENDOR.md), then run .\scripts\check-rune.ps1."
