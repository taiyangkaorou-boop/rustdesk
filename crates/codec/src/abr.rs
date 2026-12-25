//! Closed-loop adaptive bitrate (ABR) controller driven by receiver [`QosFeedback`].

use protocol::QosFeedback;

use crate::CodecError;

/// Tuning bounds and congestion thresholds for [`AbrController`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AbrConfig {
    /// Floor target bitrate in kilobits per second.
    pub min_bitrate_kbps: u32,
    /// Ceiling target bitrate in kilobits per second.
    pub max_bitrate_kbps: u32,
    /// Starting target bitrate in kilobits per second.
    pub initial_bitrate_kbps: u32,
    /// Packet loss threshold (ppm) triggering gentle backoff (`20_000` = 2%).
    pub loss_reduce_threshold_ppm: u32,
    /// Severe packet loss threshold (ppm) triggering immediate backoff (`80_000` = 8%).
    pub loss_severe_threshold_ppm: u32,
    /// Absolute RTT ceiling in microseconds indicating network queueing.
    pub rtt_high_us: u32,
    /// Decode time ceiling in microseconds indicating client decoder saturation.
    pub decode_slow_us: u32,
    /// Multiplicative ramp-up percentage during healthy windows.
    pub increase_step_pct: u32,
    /// Cooldown between non-emergency bitrate adjustments in microseconds.
    pub min_update_interval_us: u64,
}

impl Default for AbrConfig {
    fn default() -> Self {
        Self {
            min_bitrate_kbps: 500,
            max_bitrate_kbps: 20_000,
            initial_bitrate_kbps: 8_000,
            loss_reduce_threshold_ppm: 20_000,
            loss_severe_threshold_ppm: 80_000,
            rtt_high_us: 80_000,
            decode_slow_us: 16_000,
            increase_step_pct: 10,
            min_update_interval_us: 500_000,
        }
    }
}

impl AbrConfig {
    /// Validates bitrate bounds (`0 < min <= initial <= max`).
    ///
    /// # Errors
    /// Returns [`CodecError::InvalidConfig`] when bounds are inconsistent.
    pub fn validate(&self) -> Result<(), CodecError> {
        if self.min_bitrate_kbps == 0
            || self.min_bitrate_kbps > self.max_bitrate_kbps
            || self.initial_bitrate_kbps < self.min_bitrate_kbps
            || self.initial_bitrate_kbps > self.max_bitrate_kbps
        {
            return Err(CodecError::InvalidConfig {
                reason: "ABR requires 0 < min_bitrate <= initial <= max_bitrate".to_owned(),
            });
        }
        Ok(())
    }
}

/// Decision emitted by [`AbrController::on_feedback`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AbrDecision {
    /// Recommended encoder target bitrate in kilobits per second.
    pub target_bitrate_kbps: u32,
    /// `true` when the caller should call `VideoEncoder::update_bitrate`.
    pub bitrate_changed: bool,
    /// EWMA-smoothed packet loss ratio in ppm.
    pub smoothed_loss_ppm: u32,
    /// `true` when congestion or decoder saturation was detected.
    pub congested: bool,
}

/// EWMA-based closed-loop bitrate controller responding to loss, RTT inflation, jitter, and decode
/// time reported by the remote client.
#[derive(Debug, Clone)]
pub struct AbrController {
    config: AbrConfig,
    current_bitrate_kbps: u32,
    baseline_rtt_us: Option<u32>,
    smoothed_rtt_us: u32,
    smoothed_loss_ppm: u32,
    last_update_ts_us: Option<u64>,
    healthy_streak: u32,
}

impl AbrController {
    /// Creates a validated controller initialized at `config.initial_bitrate_kbps`.
    ///
    /// # Errors
    /// Returns [`CodecError::InvalidConfig`] if `config` bounds are invalid.
    pub fn new(config: AbrConfig) -> Result<Self, CodecError> {
        config.validate()?;
        Ok(Self {
            config,
            current_bitrate_kbps: config.initial_bitrate_kbps,
            baseline_rtt_us: None,
            smoothed_rtt_us: 0,
            smoothed_loss_ppm: 0,
            last_update_ts_us: None,
            healthy_streak: 0,
        })
    }

    /// Processes a receiver [`QosFeedback`] report and returns the updated bitrate target.
    pub fn on_feedback(&mut self, feedback: &QosFeedback, now_us: u64) -> AbrDecision {
        self.update_estimators(feedback);
        let severe_loss = feedback.loss_rate_ppm >= self.config.loss_severe_threshold_ppm
            || self.smoothed_loss_ppm >= self.config.loss_severe_threshold_ppm;
        let moderate_loss = feedback.loss_rate_ppm >= self.config.loss_reduce_threshold_ppm
            || self.smoothed_loss_ppm >= self.config.loss_reduce_threshold_ppm;
        let rtt_inflated = self.is_rtt_inflated(feedback.rtt_us);
        let jitter_high = feedback.jitter_us > 20_000;
        let decode_slow = feedback.decode_time_us > self.config.decode_slow_us;
        let congested = severe_loss || moderate_loss || rtt_inflated || jitter_high || decode_slow;

        let cooldown_elapsed = self
            .last_update_ts_us
            .is_none_or(|last| now_us.saturating_sub(last) >= self.config.min_update_interval_us);

        let prev = self.current_bitrate_kbps;
        if severe_loss {
            self.healthy_streak = 0;
            self.current_bitrate_kbps = self.clamp_bitrate((prev * 65) / 100);
            self.last_update_ts_us = Some(now_us);
        } else if congested {
            self.healthy_streak = 0;
            if cooldown_elapsed {
                let pct = if moderate_loss { 80 } else { 88 };
                self.current_bitrate_kbps = self.clamp_bitrate((prev * pct) / 100);
                self.last_update_ts_us = Some(now_us);
            }
        } else if feedback.loss_rate_ppm < 5_000 {
            self.healthy_streak = self.healthy_streak.saturating_add(1);
            if self.healthy_streak >= 2 && cooldown_elapsed {
                let step = ((prev * self.config.increase_step_pct) / 100).max(200);
                self.current_bitrate_kbps = self.clamp_bitrate(prev.saturating_add(step));
                self.last_update_ts_us = Some(now_us);
            }
        }

        let delta = self.current_bitrate_kbps.abs_diff(prev);
        let hit_bound = self.current_bitrate_kbps != prev
            && (self.current_bitrate_kbps == self.config.min_bitrate_kbps
                || self.current_bitrate_kbps == self.config.max_bitrate_kbps);
        let bitrate_changed = hit_bound || delta >= (prev / 20).max(100);

        AbrDecision {
            target_bitrate_kbps: self.current_bitrate_kbps,
            bitrate_changed,
            smoothed_loss_ppm: self.smoothed_loss_ppm,
            congested,
        }
    }

    /// Returns the active target bitrate in kilobits per second.
    #[must_use]
    pub const fn current_bitrate_kbps(&self) -> u32 {
        self.current_bitrate_kbps
    }

    /// Returns the EWMA-smoothed loss ratio in parts per million.
    #[must_use]
    pub const fn smoothed_loss_ppm(&self) -> u32 {
        self.smoothed_loss_ppm
    }

    fn update_estimators(&mut self, feedback: &QosFeedback) {
        if feedback.rtt_us > 0 {
            self.baseline_rtt_us = Some(
                self.baseline_rtt_us
                    .map_or(feedback.rtt_us, |base| base.min(feedback.rtt_us)),
            );
            self.smoothed_rtt_us = if self.smoothed_rtt_us == 0 {
                feedback.rtt_us
            } else {
                (self.smoothed_rtt_us * 3 + feedback.rtt_us) / 4
            };
        }
        self.smoothed_loss_ppm = (self.smoothed_loss_ppm * 3 + feedback.loss_rate_ppm * 2) / 5;
    }

    fn is_rtt_inflated(&self, rtt_us: u32) -> bool {
        if rtt_us == 0 {
            return false;
        }
        if rtt_us > self.config.rtt_high_us {
            return true;
        }
        self.baseline_rtt_us
            .is_some_and(|base| rtt_us > base.saturating_add(30_000))
    }

    const fn clamp_bitrate(&self, kbps: u32) -> u32 {
        if kbps < self.config.min_bitrate_kbps {
            self.config.min_bitrate_kbps
        } else if kbps > self.config.max_bitrate_kbps {
            self.config.max_bitrate_kbps
        } else {
            kbps
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn clean_feedback(frame_id: u32) -> QosFeedback {
        QosFeedback {
            rtt_us: 8_000,
            loss_rate_ppm: 0,
            recv_bitrate_kbps: 8_000,
            decode_time_us: 2_000,
            jitter_us: 500,
            last_rendered_frame_id: frame_id,
        }
    }

    #[test]
    fn abr_controller_under_high_loss_reduces_target_bitrate() {
        let mut abr = AbrController::new(AbrConfig::default()).unwrap();
        let initial = abr.current_bitrate_kbps();
        let mut high_loss = clean_feedback(10);
        high_loss.loss_rate_ppm = 120_000;
        let decision = abr.on_feedback(&high_loss, 1_000_000);
        assert!(decision.congested);
        assert!(decision.bitrate_changed);
        assert!(decision.target_bitrate_kbps < initial);
    }

    #[test]
    fn abr_controller_ramps_up_when_healthy_and_respects_bounds() {
        let cfg = AbrConfig {
            min_bitrate_kbps: 1_000,
            max_bitrate_kbps: 10_000,
            initial_bitrate_kbps: 8_000,
            ..AbrConfig::default()
        };
        let mut abr = AbrController::new(cfg).unwrap();
        let d1 = abr.on_feedback(&clean_feedback(1), 1_000_000);
        assert!(!d1.congested);
        let d2 = abr.on_feedback(&clean_feedback(2), 1_600_000);
        assert!(d2.bitrate_changed);
        assert!(d2.target_bitrate_kbps > 8_000);

        for i in 0..20u64 {
            let _ = abr.on_feedback(&clean_feedback(i as u32 + 3), 2_000_000 + i * 600_000);
        }
        assert_eq!(abr.current_bitrate_kbps(), 10_000);
    }

    #[test]
    fn abr_controller_backs_off_on_rtt_inflation_and_slow_decode() {
        let mut abr = AbrController::new(AbrConfig::default()).unwrap();
        let _ = abr.on_feedback(&clean_feedback(1), 0);
        let mut slow = clean_feedback(2);
        slow.decode_time_us = 25_000;
        let d = abr.on_feedback(&slow, 1_000_000);
        assert!(d.congested);
        assert!(d.target_bitrate_kbps < 8_000);
    }
}
