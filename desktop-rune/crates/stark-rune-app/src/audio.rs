//! Inline audio playback for transcript attachments.
//!
//! Native uses Rune's `AudioClipPlayer` (gapless decode, seek, volume, mute)
//! with one player per attachment. Web uses a hidden `HtmlAudioElement`,
//! fetching authenticated API URLs into a Blob URL first. The transcript keeps
//! the engine in its own state, so a virtual row can unmount and remount
//! without stopping playback. Leaving the thread stops its clips.

#[cfg(not(target_arch = "wasm32"))]
mod native {

    /// The transcript's audio service. Clones share one clip map; each clip
    /// owns Rune's gapless [`rune::AudioClipPlayer`] and default output.
    #[derive(Clone)]
    pub struct AudioEngine {
        inner: std::sync::Arc<std::sync::Mutex<Inner>>,
    }

    struct Inner {
        clips: std::collections::HashMap<String, Clip>,
        /// Bumped on asynchronous state changes so the shell repaints a
        /// finished/failed clip once without polling it forever.
        revision: u64,
    }

    struct Clip {
        player: Option<rune::AudioClipPlayer>,
    }

    impl std::fmt::Debug for AudioEngine {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            f.debug_struct("AudioEngine")
                .field("clips", &inner.clips.len())
                .finish()
        }
    }

    impl Default for AudioEngine {
        fn default() -> Self {
            Self::new()
        }
    }

    impl AudioEngine {
        pub fn new() -> Self {
            Self {
                inner: std::sync::Arc::new(std::sync::Mutex::new(Inner {
                    clips: std::collections::HashMap::new(),
                    revision: 0,
                })),
            }
        }

        pub fn stop_all(&self) {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            for (_, clip) in inner.clips.drain() {
                if let Some(player) = clip.player {
                    player.stop();
                }
            }
        }

        pub fn revision(&self) -> u64 {
            self.inner
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .revision
        }

        pub fn has_active(&self) -> bool {
            let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            !inner.clips.is_empty()
        }
    }

    #[cfg(test)]
    mod tests {
        fn wav_fixture() -> std::path::PathBuf {
            let path =
                std::env::temp_dir().join(format!("stark-audio-decode-{}.wav", std::process::id()));
            let sample_rate = 8_000u32;
            let samples: Vec<i16> = (0..800)
                .map(|i| ((i as f32 * 0.2).sin() * 4_000.0) as i16)
                .collect();
            let data_len = (samples.len() * 2) as u32;
            let mut bytes = Vec::new();
            bytes.extend_from_slice(b"RIFF");
            bytes.extend_from_slice(&(36 + data_len).to_le_bytes());
            bytes.extend_from_slice(b"WAVEfmt ");
            bytes.extend_from_slice(&16u32.to_le_bytes());
            bytes.extend_from_slice(&1u16.to_le_bytes());
            bytes.extend_from_slice(&1u16.to_le_bytes());
            bytes.extend_from_slice(&sample_rate.to_le_bytes());
            bytes.extend_from_slice(&(sample_rate * 2).to_le_bytes());
            bytes.extend_from_slice(&2u16.to_le_bytes());
            bytes.extend_from_slice(&16u16.to_le_bytes());
            bytes.extend_from_slice(b"data");
            bytes.extend_from_slice(&data_len.to_le_bytes());
            for sample in samples {
                bytes.extend_from_slice(&sample.to_le_bytes());
            }
            std::fs::write(&path, bytes).unwrap();
            path
        }

        #[test]
        fn wav_decodes_with_a_duration_without_an_output_device() {
            let path = wav_fixture();
            let clip = rune::AudioClip::from_file(&path).unwrap();
            let duration = clip.duration().as_secs_f64();
            assert!(duration > 0.09 && duration < 0.12, "{duration}");
            let _ = std::fs::remove_file(path);
        }
    }
}

#[cfg(target_arch = "wasm32")]
mod web {
    use std::cell::RefCell;
    use std::collections::HashMap;
    use std::rc::Rc;

    #[derive(Clone)]
    pub struct AudioEngine {
        inner: Rc<RefCell<Inner>>,
    }

    struct Inner {
        clips: HashMap<String, Clip>,
        revision: u64,
    }

    impl Drop for Inner {
        fn drop(&mut self) {
            for (_, clip) in self.clips.drain() {
                release_web(clip);
            }
        }
    }

    struct Clip {
        element: Option<web_sys::HtmlAudioElement>,
    }

    fn release_web(clip: Clip) {
        if let Some(element) = clip.element {
            let _ = element.pause();
        }
    }

    impl std::fmt::Debug for AudioEngine {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("AudioEngine")
                .field("clips", &self.inner.borrow().clips.len())
                .finish()
        }
    }

    impl Default for AudioEngine {
        fn default() -> Self {
            Self::new()
        }
    }

    impl AudioEngine {
        pub fn new() -> Self {
            Self {
                inner: Rc::new(RefCell::new(Inner {
                    clips: HashMap::new(),
                    revision: 0,
                })),
            }
        }

        pub fn stop_all(&self) {
            let clips: Vec<Clip> = self
                .inner
                .borrow_mut()
                .clips
                .drain()
                .map(|(_, c)| c)
                .collect();
            for clip in clips {
                release_web(clip);
            }
        }

        pub fn revision(&self) -> u64 {
            self.inner.borrow().revision
        }

        pub fn has_active(&self) -> bool {
            !self.inner.borrow().clips.is_empty()
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
pub use native::AudioEngine;
#[cfg(target_arch = "wasm32")]
pub use web::AudioEngine;
