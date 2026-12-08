# Pull the vendored upstream references to latest dev.
# Usage: .\scripts\vendor-pull.ps1
# Updates vendor/opencode-rune and vendor/opencode in place (see vendor/VENDOR.md),
# prints the new SHAs, and prints the rune rev opencode-rune now pins so
# desktop-rune/Cargo.toml + Cargo.lock can be bumped in lockstep in the same commit.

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

$runeRef = Update-One "vendor/opencode-rune"
$opencodeRef = Update-One "vendor/opencode"

Write-Host ""
Write-Host "New pins (record in vendor/VENDOR.md):"
Write-Host "  opencode-rune: $runeRef"
Write-Host "  opencode:      $opencodeRef"

$refCargo = Join-Path $root "vendor/opencode-rune/Cargo.toml"
$runeRev = (Select-String -Path $refCargo -Pattern 'git = "https://github.com/anomalyco/rune", rev = "([0-9a-f]{40})"' |
    Select-Object -First 1).Matches.Groups[1].Value
Write-Host ""
Write-Host "opencode-rune now pins rune rev: $runeRev"

$ourCargo = Join-Path $root "desktop-rune/Cargo.toml"
$ourRev = (Select-String -Path $ourCargo -Pattern 'rev = "([0-9a-f]{40})"' |
    Select-Object -First 1).Matches.Groups[1].Value
Write-Host "desktop-rune currently pins:   $ourRev"
if ($runeRev -ne $ourRev) {
    Write-Host "ACTION: bump desktop-rune/Cargo.toml (+ lockfile) to $runeRev in the same commit." -ForegroundColor Yellow
} else {
    Write-Host "Rune revs already match."
}

Write-Host ""
Write-Host "Next: port any upstream behavior changes (see vendor/VENDOR.md), then run .\scripts\check-rune.ps1."
