//! Client-side QoS telemetry accumulator generating periodic [`QosFeedback`] reports.

use protocol::QosFeedback;

/// Accumulates receive bitrate, packet loss, inter-arrival jitter, decode time, and RTT for ABR.
#[derive(Debug, Clone)]
pub struct QosTracker {
    report_interval_us: u64,
    window_start_us: Option<u64>,
    recv_bytes: u64,
    expected_shards: u64,
    missing_shards: u64,
    prev_transit_us: Option<i64>,
    jitter_us: f64,
    decode_sum_us: u64,
    decode_count: u64,
    last_rtt_us: u32,
    last_rendered_frame_id: u32,
    fec_recovered_total: u64,
}

impl Default for QosTracker {
    fn default() -> Self {
        Self::new(500_000)
    }
}

impl QosTracker {
    /// Creates a tracker emitting a [`QosFeedback`] snapshot at most every `report_interval_us`.
    #[must_use]
    pub const fn new(report_interval_us: u64) -> Self {
        Self {
            report_interval_us: if report_interval_us == 0 {
                100_000
            } else {
                report_interval_us
            },
            window_start_us: None,
            recv_bytes: 0,
            expected_shards: 0,
            missing_shards: 0,
            prev_transit_us: None,
            jitter_us: 0.0,
            decode_sum_us: 0,
            decode_count: 0,
            last_rtt_us: 0,
            last_rendered_frame_id: 0,
            fec_recovered_total: 0,
        }
    }

    /// Records receipt of a single video media datagram for bitrate and jitter estimation.
    pub fn on_datagram(&mut self, capture_ts_us: u64, recv_ts_us: u64, payload_bytes: usize) {
        if self.window_start_us.is_none() {
            self.window_start_us = Some(recv_ts_us);
        }
        self.recv_bytes = self.recv_bytes.saturating_add(payload_bytes as u64);
        let transit = (recv_ts_us as i128 - capture_ts_us as i128) as i64;
        if let Some(prev) = self.prev_transit_us {
            let delta = (transit.saturating_sub(prev)).unsigned_abs() as f64;
            self.jitter_us += (delta - self.jitter_us) / 16.0;
        }
        self.prev_transit_us = Some(transit);
    }

    /// Records shard-level outcome for a completed or expired frame.
    pub fn on_frame_outcome(
        &mut self,
        expected_shards: u16,
        missing_shards: u16,
        fec_recovered: bool,
    ) {
        self.expected_shards = self
            .expected_shards
            .saturating_add(u64::from(expected_shards));
        self.missing_shards = self
            .missing_shards
            .saturating_add(u64::from(missing_shards));
        if fec_recovered {
            self.fec_recovered_total = self.fec_recovered_total.saturating_add(1);
        }
    }

    /// Records one hardware decode duration sample in microseconds.
    pub fn on_decode_time(&mut self, decode_us: u32) {
        self.decode_sum_us = self.decode_sum_us.saturating_add(u64::from(decode_us));
        self.decode_count = self.decode_count.saturating_add(1);
    }

    /// Updates the most recently rendered frame identifier.
    pub const fn on_frame_rendered(&mut self, frame_id: u32) {
        self.last_rendered_frame_id = frame_id;
    }

    /// Updates the latest measured round-trip time in microseconds.
    pub const fn on_rtt_us(&mut self, rtt_us: u32) {
        self.last_rtt_us = rtt_us;
    }

    /// Returns the cumulative count of frames recovered via FEC.
    #[must_use]
    pub const fn fec_recovered_total(&self) -> u64 {
        self.fec_recovered_total
    }

    /// Returns a [`QosFeedback`] snapshot when the reporting interval has elapsed, resetting
    /// per-window counters.
    pub fn poll_feedback(&mut self, now_us: u64) -> Option<QosFeedback> {
        let start = self.window_start_us?;
        let elapsed_us = now_us.saturating_sub(start);
        if elapsed_us < self.report_interval_us {
            return None;
        }
        let loss_rate_ppm = self
            .missing_shards
            .saturating_mul(1_000_000)
            .checked_div(self.expected_shards)
            .map_or(0, |v| v.min(1_000_000) as u32);
        let recv_bitrate_kbps = self
            .recv_bytes
            .saturating_mul(8_000)
            .checked_div(elapsed_us)
            .map_or(0, |v| v.min(u64::from(u32::MAX)) as u32);
        let decode_time_us = self
            .decode_sum_us
            .checked_div(self.decode_count)
            .map_or(0, |v| v.min(u64::from(u32::MAX)) as u32);
        let feedback = QosFeedback {
            rtt_us: self.last_rtt_us,
            loss_rate_ppm,
            recv_bitrate_kbps,
            decode_time_us,
            jitter_us: self.jitter_us.round().clamp(0.0, f64::from(u32::MAX)) as u32,
            last_rendered_frame_id: self.last_rendered_frame_id,
        };
        self.window_start_us = Some(now_us);
        self.recv_bytes = 0;
        self.expected_shards = 0;
        self.missing_shards = 0;
        self.decode_sum_us = 0;
        self.decode_count = 0;
        Some(feedback)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn qos_tracker_computes_loss_bitrate_jitter_and_resets_window() {
        let mut tracker = QosTracker::new(100_000);
        tracker.on_rtt_us(5_000);
        tracker.on_datagram(0, 100_000, 1_000);
        tracker.on_datagram(10_000, 114_000, 1_000);
        tracker.on_frame_outcome(10, 1, true);
        tracker.on_decode_time(2_000);
        tracker.on_decode_time(4_000);
        tracker.on_frame_rendered(7);

        assert!(tracker.poll_feedback(150_000).is_none());
        let fb = tracker.poll_feedback(200_000).unwrap();
        assert_eq!(fb.rtt_us, 5_000);
        assert_eq!(fb.loss_rate_ppm, 100_000);
        assert_eq!(fb.recv_bitrate_kbps, 160); // 2000B * 8 / 0.1s
        assert_eq!(fb.decode_time_us, 3_000);
        assert!(fb.jitter_us > 0);
        assert_eq!(fb.last_rendered_frame_id, 7);
        assert_eq!(tracker.fec_recovered_total(), 1);

        // Next window counters start clean.
        let next = tracker.poll_feedback(300_000).unwrap();
        assert_eq!(next.loss_rate_ppm, 0);
        assert_eq!(next.recv_bitrate_kbps, 0);
    }
}
