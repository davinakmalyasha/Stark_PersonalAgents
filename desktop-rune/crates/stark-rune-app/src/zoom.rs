//! Pinch to zoom (upstream `shell/nav/pinch.rs`): Settings › Preferences ›
//! Pinch to zoom. With it on, a trackpad pinch or Ctrl + mouse wheel zooms
//! the window; a gesture's deltas gather until they pass 20 px, then the zoom
//! follows from where it stood by 0.2 for each 20 px, between 20% and 1000%,
//! and 160 ms without a delta ends the gesture.

use rune::{MagnifyEvent, Tx};

const THRESHOLD: f32 = 20.0;
const STEP: f32 = 0.2;
const END_S: f64 = 0.16;
pub const MIN: f32 = 0.2;
pub const MAX: f32 = 10.0;
const SYSTEM_TEXT_SCALE_MIN: f32 = 0.5;
const SYSTEM_TEXT_SCALE_MAX: f32 = 3.0;
const EFFECTIVE_ZOOM_MIN: f32 = 0.25;
const EFFECTIVE_ZOOM_MAX: f32 = 4.0;

#[derive(Clone, Copy, Debug, Default, PartialEq)]
enum Gesture {
    #[default]
    Idle,
    Gathering {
        total: f32,
    },
    Pinching {
        start: f32,
        total: f32,
    },
}

#[derive(Debug, Default)]
pub struct Pinch {
    gesture: Gesture,
    last: f64,
    /// The saved level a pinch moved the window off, until a level is set again.
    level: Option<f32>,
}

impl Pinch {
    /// A wheel delta in Chromium's pixels (positive zooms out) at clock
    /// `now`, with the window at `zoom`: the zoom it moves the window to.
    pub fn wheel(&mut self, zoom: f32, delta: f32, now: f64) -> Option<f32> {
        if now - self.last > END_S {
            self.gesture = Gesture::Idle;
        }
        self.last = now;
        match self.gesture {
            Gesture::Idle => {
                self.gesture = if delta.abs() < THRESHOLD {
                    Gesture::Gathering { total: delta }
                } else {
                    Gesture::Pinching {
                        start: zoom,
                        total: 0.0,
                    }
                };
                None
            }
            _ if delta == 0.0 => None,
            Gesture::Gathering { total } => {
                let total = total + delta;
                self.gesture = if total.abs() < THRESHOLD {
                    Gesture::Gathering { total }
                } else {
                    Gesture::Pinching {
                        start: zoom,
                        total: 0.0,
                    }
                };
                None
            }
            Gesture::Pinching { start, total } => {
                let total = total + delta;
                self.gesture = Gesture::Pinching { start, total };
                let target = (start - total / THRESHOLD * STEP).clamp(MIN, MAX);
                (target != zoom).then_some(target)
            }
        }
    }

    pub fn save_level(&mut self, zoom: f32) {
        self.level.get_or_insert(zoom);
    }

    /// Restores the saved level a pinch moved off (turning the setting off).
    pub fn restore_level(&mut self, zoom: &mut f32) {
        if let Some(level) = self.level.take() {
            *zoom = level;
        }
        self.gesture = Gesture::Idle;
    }
}

fn sanitize_system_text_scale(raw: f32) -> f32 {
    if raw.is_finite() && raw > 0.0 {
        raw.clamp(SYSTEM_TEXT_SCALE_MIN, SYSTEM_TEXT_SCALE_MAX)
    } else {
        1.0
    }
}

/// Composites user zoom with the OS accessibility text scale.
pub fn effective_zoom(user_zoom: f32, system_text_scale: f32) -> f32 {
    let text_scale = sanitize_system_text_scale(system_text_scale);
    if (text_scale - 1.0).abs() < 1e-4 {
        return user_zoom;
    }
    (user_zoom * text_scale).clamp(EFFECTIVE_ZOOM_MIN, EFFECTIVE_ZOOM_MAX)
}

/// A pinch as the wheel pixels Desktop's window sees for it.
fn wheel_pixels(ev: &MagnifyEvent, zoom: f32) -> f32 {
    let pixels = if cfg!(target_os = "macos") && !ev.wheel {
        -100.0 * (1.0 + ev.delta).max(0.01).ln()
    } else {
        -ev.delta * 200.0
    };
    pixels / zoom
}

/// Shared shell pinch handler; returns whether the gesture was taken.
pub fn handle_pinch(
    zoom: &mut f32,
    pinch: &mut Pinch,
    enabled: bool,
    ev: MagnifyEvent,
    now: f64,
    tx: &mut Tx,
) -> bool {
    if !enabled {
        return false;
    }
    let delta = wheel_pixels(&ev, *zoom);
    if let Some(next) = pinch.wheel(*zoom, delta, now) {
        tx.instant();
        pinch.save_level(*zoom);
        *zoom = next;
    }
    true
}

#[cfg(test)]
mod tests {
    use super::{effective_zoom, Pinch, MAX, MIN};

    #[test]
    fn pinch_wheel_gathers_threshold_and_steps_zoom() {
        let mut pinch = Pinch::default();
        assert_eq!(pinch.wheel(1.0, 10.0, 0.0), None);
        assert_eq!(pinch.wheel(1.0, 10.0, 0.01), None);
        assert_eq!(pinch.wheel(1.0, 20.0, 0.02), Some(0.8));
        // A long pause ends the gesture; a fresh large delta starts pinching
        // only after the same delta crosses the threshold.
        assert_eq!(pinch.wheel(0.8, 20.0, 1.0), None);
        assert_eq!(pinch.wheel(0.8, -20.0, 1.01), Some(1.0));
        // Zoom clamps to the upstream 20%..1000% range.
        let mut pinch = Pinch::default();
        assert_eq!(pinch.wheel(1.0, 200.0, 0.0), None);
        assert_eq!(pinch.wheel(1.0, 2000.0, 0.01), Some(MIN));
        let mut pinch = Pinch::default();
        assert_eq!(pinch.wheel(1.0, 20.0, 0.0), None);
        assert_eq!(pinch.wheel(1.0, 20.0, 0.01), Some(0.8));
        let mut pinch = Pinch::default();
        assert_eq!(pinch.wheel(1.0, -100000.0, 0.0), None);
        assert_eq!(pinch.wheel(1.0, -100000.0, 0.01), Some(MAX));
    }

    #[test]
    fn pinch_level_restores_the_saved_zoom() {
        let mut pinch = Pinch::default();
        let mut zoom = 1.0;
        pinch.save_level(zoom);
        zoom = 0.8;
        pinch.restore_level(&mut zoom);
        assert_eq!(zoom, 1.0);
        // Nothing to restore after a clean level.
        zoom = 1.5;
        pinch.restore_level(&mut zoom);
        assert_eq!(zoom, 1.5);
    }

    #[test]
    fn effective_zoom_composes_system_text_scale() {
        assert_eq!(effective_zoom(1.0, 1.0), 1.0);
        assert_eq!(effective_zoom(1.25, 1.0), 1.25);
        assert_eq!(effective_zoom(1.0, 2.0), 2.0);
        assert_eq!(effective_zoom(2.0, 3.0), 4.0);
        assert_eq!(effective_zoom(0.1, 0.5), 0.25);
        // Non-finite or non-positive system scale is a no-op.
        assert_eq!(effective_zoom(1.25, f32::NAN), 1.25);
        assert_eq!(effective_zoom(1.25, 0.0), 1.25);
    }
}
