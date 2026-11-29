# Third-party voice notices

The release bundle contains or links the following components. Keep this file, the
`POCKET_TTS_LICENSE` file, and the model license with the installed application.

## Pocket TTS

- Source: https://github.com/kyutai-labs/pocket-tts
- Rust port license: MIT (see `backend-rs/crates/stark-voice/POCKET_TTS_LICENSE`)
- Model: `kyutai/pocket-tts-without-voice-cloning`, `english_18m_2026-10`
- Model license: CC-BY-4.0
- Attribution: Kyutai Pocket TTS, 18.2M English model

## ptts / xn-ptts

- Source: https://github.com/gradium-ai/xn-ptts
- Fork used: https://github.com/gabrieldemarmiesse/xn-ptts at
  `7efa26973f81bba42cf2ace8da2c1eb9b605d54d`
- Distributed under the upstream repository's license.

## transcribe.cpp / Parakeet Unified English

- Engine: https://github.com/handy-computer/transcribe.cpp
  (Anomaly's pinned fork `762cd9f9df42975a91a2690012fa12c3f34d2528`)
- Engine license: MIT
- Model: NVIDIA `parakeet-unified-en-0.6b`, Q8_0 GGUF conversion by
  handy-computer, 731,357,568 bytes
- Model license: NVIDIA Open Model License
  https://www.nvidia.com/en-us/agreements/enterprise-software/nvidia-open-model-license/
- SHA-256: `4b50b6dd862bf6e346929aaf4f5eaacec003bfa3f56462d6c874b41ef2f38795`

## Silero VAD v6.2

- Source: https://github.com/snakers4/silero-vad
- GGUF conversion: https://huggingface.co/handy-computer/silero-vad-v6.2-gguf
  at `a9b2d61c20ae4ddf3644edb34969e8185a485448`
- License: MIT
- File: `silero-vad-v6.2-F32.gguf`, 1,241,056 bytes
- SHA-256: `0d871a800c420fdd5d1b17a3aea4296d1c39608f0ff4a9295eb76457eb1c88e6`

## JARVIS voice

- `jarvis.safetensors` is derived from a user-provided reference clip.
  Confirm that you have the rights to redistribute that voice before publishing an installer.
