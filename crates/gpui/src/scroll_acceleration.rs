#[cfg(target_family = "wasm")]
use scheduler::Instant;
use std::time::Duration;
#[cfg(not(target_family = "wasm"))]
use std::time::Instant;

const RESET_GAP: Duration = Duration::from_millis(100);
const MAX_GAIN_GAP: Duration = Duration::from_millis(35);
const MAX_GAIN: f32 = 0.2;

#[derive(Default)]
pub(crate) struct WheelAcceleration {
    last_tick: Option<WheelTick>,
}

struct WheelTick {
    at: Instant,
    positive: bool,
    multiplier: f32,
}

impl WheelAcceleration {
    pub(crate) fn observe(&mut self, now: Instant, vertical_lines: Option<f32>) {
        let Some(lines) = vertical_lines.filter(|lines| lines.is_finite() && *lines != 0.0) else {
            self.last_tick = None;
            return;
        };

        let positive = lines.is_sign_positive();
        let multiplier = self
            .last_tick
            .as_ref()
            .filter(|tick| tick.positive == positive)
            .and_then(|tick| now.checked_duration_since(tick.at))
            .map_or(1.0, |gap| {
                let gain = RESET_GAP.saturating_sub(gap).as_secs_f32()
                    / (RESET_GAP - MAX_GAIN_GAP).as_secs_f32();
                1.0 + MAX_GAIN * gain.min(1.0)
            });
        self.last_tick = Some(WheelTick {
            at: now,
            positive,
            multiplier,
        });
    }

    pub(crate) fn multiplier(&self) -> f32 {
        self.last_tick.as_ref().map_or(1.0, |tick| tick.multiplier)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn starts_at_normal_speed_and_resets_after_a_pause() {
        let mut acceleration = WheelAcceleration::default();
        let start = Instant::now();
        assert_eq!(acceleration.multiplier(), 1.0);

        acceleration.observe(start, Some(1.0));
        assert_eq!(acceleration.multiplier(), 1.0);
        acceleration.observe(start + Duration::from_millis(30), Some(1.0));
        assert_eq!(acceleration.multiplier(), 1.2);
        acceleration.observe(start + Duration::from_millis(130), Some(1.0));
        assert_eq!(acceleration.multiplier(), 1.0);
        acceleration.observe(start + Duration::from_millis(300), Some(1.0));
        assert_eq!(acceleration.multiplier(), 1.0);
    }

    #[test]
    fn scales_with_the_latest_gap_and_caps_rapid_ticks() {
        let mut acceleration = WheelAcceleration::default();
        let start = Instant::now();

        acceleration.observe(start, Some(1.0));
        acceleration.observe(start + Duration::from_micros(67_500), Some(3.0));
        assert_eq!(acceleration.multiplier(), 1.1);
        acceleration.observe(start + Duration::from_micros(102_500), Some(1.0));
        assert_eq!(acceleration.multiplier(), 1.2);
        acceleration.observe(start + Duration::from_micros(102_500), Some(1.0));
        assert_eq!(acceleration.multiplier(), 1.2);
        acceleration.observe(start + Duration::from_millis(170), Some(1.0));
        assert_eq!(acceleration.multiplier(), 1.1);
    }

    #[test]
    fn reversing_direction_starts_a_new_sequence() {
        let mut acceleration = WheelAcceleration::default();
        let start = Instant::now();

        acceleration.observe(start, Some(1.0));
        acceleration.observe(start + Duration::from_millis(10), Some(1.0));
        assert_eq!(acceleration.multiplier(), 1.2);
        acceleration.observe(start + Duration::from_millis(20), Some(-1.0));
        assert_eq!(acceleration.multiplier(), 1.0);
        acceleration.observe(start + Duration::from_millis(30), Some(-1.0));
        assert_eq!(acceleration.multiplier(), 1.2);
    }

    #[test]
    fn missing_or_invalid_vertical_ticks_clear_the_sequence() {
        for sample in [
            None,
            Some(0.0),
            Some(-0.0),
            Some(f32::NAN),
            Some(f32::INFINITY),
        ] {
            let mut acceleration = WheelAcceleration::default();
            let start = Instant::now();

            acceleration.observe(start, Some(1.0));
            acceleration.observe(start + Duration::from_millis(10), Some(1.0));
            assert_eq!(acceleration.multiplier(), 1.2);
            acceleration.observe(start + Duration::from_millis(20), sample);
            assert_eq!(acceleration.multiplier(), 1.0);
            acceleration.observe(start + Duration::from_millis(30), Some(1.0));
            assert_eq!(acceleration.multiplier(), 1.0);
        }
    }
}
