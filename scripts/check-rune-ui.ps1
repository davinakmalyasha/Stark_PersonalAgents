# UI parity gate: the canonical OpenCode transcript must stay byte-identical.
#
# desktop-rune path-depends on the transcript crates inside the pinned
# vendor/opencode submodule (docs/ui-parity-ledger.md), so parity is:
#   1. the submodule gitlink is exactly the SHA recorded in vendor/VENDOR.md
#   2. every Rune rev in desktop-rune equals the reference workspace's rev
#   3. stark-rune-app's session-view/opencode-kit/opencode-ui path deps point
#      into that submodule (never a copied fork)
# Run from the repo root:  .\scripts\check-rune-ui.ps1
# Exits non-zero on any drift.

$ErrorActionPreference = "Stop"
$root = (Resolve-Path (Join-Path $PSScriptRoot "..")).Path
$fail = 0

function Fail([string]$msg) {
    Write-Host "FAIL: $msg" -ForegroundColor Red
    $script:fail++
}
function Ok([string]$msg) { Write-Host "OK:   $msg" -ForegroundColor Green }

# --- 1. gitlink == VENDOR.md pin -------------------------------------------
$vendorMd = Get-Content (Join-Path $root "vendor/VENDOR.md") -Raw
$pin = $null
if ($vendorMd -match '\| opencode \(agent backend/CLI \+ Rune desktop UI\) \| `vendor/opencode` \| `dev` \| `([0-9a-f]{40})` \|') {
    $pin = $Matches[1]
} else {
    Fail "could not read the vendor/opencode pin from vendor/VENDOR.md"
}
$head = (git -C $root ls-tree HEAD vendor/opencode 2>$null)
if ($head -match 'commit\s+([0-9a-f]{40})') { $gitlink = $Matches[1] } else { $gitlink = $null }
if (-not $gitlink) {
    Fail "vendor/opencode gitlink not found in HEAD"
} elseif ($pin -and $gitlink -ne $pin) {
    Fail "gitlink $gitlink != VENDOR.md pin $pin (run scripts/vendor-pull.ps1 and commit both)"
} else {
    Ok "vendor/opencode gitlink == pin $pin"
}
if (Test-Path (Join-Path $root "vendor/opencode/packages/desktop/crates/session-view")) {
    $subHead = (git -C (Join-Path $root "vendor/opencode") rev-parse HEAD 2>$null).Trim()
    if ($pin -and $subHead -ne $pin) {
        Fail "submodule checkout $subHead != pin $pin (git submodule update --init vendor/opencode)"
    } else {
        Ok "submodule checkout at pin"
    }
} else {
    Fail "vendor/opencode submodule not initialized (git submodule update --init vendor/opencode)"
}

# --- 2. Rune rev lockstep ---------------------------------------------------
$refCargo = Join-Path $root "vendor/opencode/packages/desktop/Cargo.toml"
$refRev = $null
if (Test-Path $refCargo) {
    $m = (Select-String -Path $refCargo -Pattern 'rune-theme-opencode = \{ git = "https://github.com/anomalyco/rune", rev = "([0-9a-f]{40})"' | Select-Object -First 1)
    if ($m) { $refRev = $m.Matches.Groups[1].Value }
}
if (-not $refRev) {
    Fail "could not read the reference Rune rev from $refCargo"
} else {
    $starkFiles = @(
        (Join-Path $root "desktop-rune/Cargo.toml"),
        (Join-Path $root "desktop-rune/crates/stark-rune-app/Cargo.toml"),
        (Join-Path $root "desktop-rune/crates/stark-rune-web/Cargo.toml")
    )
    foreach ($f in $starkFiles) {
        $hits = @(Select-String -Path $f -Pattern 'rev = "([0-9a-f]{40})"' -AllMatches)
        $revs = @($hits | ForEach-Object { $_.Matches } | ForEach-Object { $_.Groups[1].Value } | Sort-Object -Unique)
        foreach ($r in $revs) {
            if ($r -ne $refRev) {
                Fail "$(Split-Path $f -Leaf) pins rune $r, reference pins $refRev"
            }
        }
        if ($revs.Count -gt 0) {
            Ok "$(Split-Path $f -Leaf) rune rev == $refRev"
        } else {
            # Upstream dropped its crates.io [patch.crates-io] Rune forks at
            # 867889bac9, so the workspace manifest carries no Rune rev; the
            # member manifests hold every pin.
            Ok "$(Split-Path $f -Leaf) has no direct Rune rev pins"
        }
    }
    $mainRs = Join-Path $root "desktop-rune/crates/stark-rune-app/src/main.rs"
    if ((Select-String -Path $mainRs -Pattern 'pub const RUNE_REV: &str = "([0-9a-f]{40})"').Matches.Groups[1].Value -ne $refRev) {
        Fail "main.rs RUNE_REV != reference rune rev $refRev"
    } else {
        Ok "main.rs RUNE_REV == $refRev"
    }
}

# --- 3. Path deps point into the submodule ---------------------------------
$appCargo = Join-Path $root "desktop-rune/crates/stark-rune-app/Cargo.toml"
foreach ($crate in @("session-view", "opencode-kit", "opencode-ui", "opencode-kernel")) {
    $want = "../../../vendor/opencode/packages/desktop/crates/$crate"
    if ((Get-Content $appCargo -Raw) -match "path = `"$([regex]::Escape($want))`"") {
        Ok "$crate path dep -> vendor submodule"
    } else {
        Fail "stark-rune-app must path-dep $crate at $want (see docs/ui-parity-ledger.md)"
    }
}
foreach ($crate in @("opencode-feature-find", "opencode-feature-timeline-extras", "opencode-feature-history")) {
    $feat = $crate -replace "^opencode-feature-", ""
    $want = "../../../vendor/opencode/packages/desktop/features/$feat"
    if ((Get-Content $appCargo -Raw) -match "path = `"$([regex]::Escape($want))`"") {
        Ok "$crate path dep -> vendor submodule"
    } else {
        Fail "stark-rune-app must path-dep $crate at $want (see docs/ui-parity-ledger.md)"
    }
}

if ($fail -gt 0) {
    Write-Host ""
    Write-Host "$fail parity check(s) failed." -ForegroundColor Red
    exit 1
}
Write-Host ""
Write-Host "UI parity OK (canonical pin, Rune lockstep, in-place path deps)."
