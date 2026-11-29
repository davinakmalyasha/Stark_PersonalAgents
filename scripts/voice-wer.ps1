# Run the fixed dictation corpus through the bundled Parakeet model.
#
#   powershell -ExecutionPolicy Bypass -File scripts/voice-wer.ps1 `
#     -Corpus D:\Stark\dictation-corpus
#
# The corpus directory needs `manifest.json` (see
# `backend-rs/crates/stark-voice/tests/wer.rs`) and its WAV files.
param(
    [Parameter(Mandatory = $true)]
    [string]$Corpus,
    [string]$Models = $(if ($env:STARK_MODELS_DIR) { $env:STARK_MODELS_DIR } else { "D:\Stark\resources\models" })
)

$root = Split-Path -Parent $PSScriptRoot
$corpus = (Resolve-Path $Corpus).Path
$env:STARK_WER_CORPUS = $corpus
$env:STARK_MODELS_DIR = $Models

Write-Host "==> corpus: $corpus"
Write-Host "==> models: $Models"
cargo test --manifest-path (Join-Path $root "backend-rs\Cargo.toml") `
    -p stark-voice --features stt --test wer -- --ignored --nocapture
exit $LASTEXITCODE
