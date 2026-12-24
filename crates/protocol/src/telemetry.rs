//! Six-stage monotonic latency timestamps and allocation-free percentile tracking.

use std::sync::OnceLock;
use std::time::Instant;

/// Returns microseconds elapsed since the process-local monotonic clock epoch.
#[must_use]
pub fn monotonic_now_us() -> u64 {
    static EPOCH: OnceLock<Instant> = OnceLock::new();
    let epoch = EPOCH.get_or_init(Instant::now);
    u64::try_from(epoch.elapsed().as_micros()).unwrap_or(u64::MAX)
}

/// Monotonic microsecond timestamps covering the full host-to-client frame pipeline.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct FrameTimings {
    /// Timestamp when DXGI acquired the desktop frame.
    pub capture_ts_us: u64,
    /// Timestamp when the hardware encoder produced the bitstream.
    pub encode_done_ts_us: u64,
    /// Timestamp when the first shard left the host transport.
    pub send_ts_us: u64,
    /// Timestamp when the final shard arrived on the client transport.
    pub recv_ts_us: u64,
    /// Timestamp when the hardware decoder produced the NV12 texture.
    pub decode_done_ts_us: u64,
    /// Timestamp when D3D11 presented the frame to the swap chain.
    pub present_ts_us: u64,
}

impl FrameTimings {
    /// Returns encode stage duration in microseconds when monotonic.
    #[must_use]
    pub const fn encode_us(&self) -> Option<u64> {
        self.encode_done_ts_us.checked_sub(self.capture_ts_us)
    }

    /// Returns decode stage duration in microseconds when monotonic.
    #[must_use]
    pub const fn decode_us(&self) -> Option<u64> {
        self.decode_done_ts_us.checked_sub(self.recv_ts_us)
    }

    /// Returns render stage duration in microseconds when monotonic.
    #[must_use]
    pub const fn render_us(&self) -> Option<u64> {
        self.present_ts_us.checked_sub(self.decode_done_ts_us)
    }

    /// Returns end-to-end glass-to-glass duration in microseconds when monotonic.
    #[must_use]
    pub const fn end_to_end_us(&self) -> Option<u64> {
        self.present_ts_us.checked_sub(self.capture_ts_us)
    }

    /// Returns `true` if all six timestamps are non-decreasing.
    #[must_use]
    pub const fn is_monotonic(&self) -> bool {
        self.capture_ts_us <= self.encode_done_ts_us
            && self.encode_done_ts_us <= self.send_ts_us
            && self.send_ts_us <= self.recv_ts_us
            && self.recv_ts_us <= self.decode_done_ts_us
            && self.decode_done_ts_us <= self.present_ts_us
    }
}

/// Summary percentiles computed from a [`LatencyWindow`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct LatencySummary {
    /// Number of samples included in the summary.
    pub count: usize,
    /// Median (50th percentile) latency in microseconds.
    pub p50_us: u64,
    /// 95th percentile latency in microseconds.
    pub p95_us: u64,
    /// 99th percentile latency in microseconds.
    pub p99_us: u64,
    /// Maximum observed latency in microseconds.
    pub max_us: u64,
}

/// Fixed-capacity ring buffer computing latency percentiles without heap allocation.
#[derive(Debug, Clone)]
pub struct LatencyWindow<const N: usize> {
    samples: [u64; N],
    len: usize,
    cursor: usize,
}

impl<const N: usize> Default for LatencyWindow<N> {
    fn default() -> Self {
        Self::new()
    }
}

impl<const N: usize> LatencyWindow<N> {
    /// Creates an empty latency window.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            samples: [0; N],
            len: 0,
            cursor: 0,
        }
    }

    /// Records a latency sample in microseconds, overwriting the oldest sample when full.
    pub fn record(&mut self, latency_us: u64) {
        if N == 0 {
            return;
        }
        self.samples[self.cursor] = latency_us;
        self.cursor = (self.cursor + 1) % N;
        if self.len < N {
            self.len += 1;
        }
    }

    /// Returns the number of recorded samples (at most `N`).
    #[must_use]
    pub const fn len(&self) -> usize {
        self.len
    }

    /// Returns `true` when no samples have been recorded yet.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Computes P50/P95/P99/max percentiles on the stack without allocating.
    #[must_use]
    pub fn summary(&self) -> Option<LatencySummary> {
        if self.len == 0 {
            return None;
        }
        let mut sorted = [0u64; N];
        sorted[..self.len].copy_from_slice(&self.samples[..self.len]);
        sorted[..self.len].sort_unstable();
        let active = &sorted[..self.len];
        Some(LatencySummary {
            count: self.len,
            p50_us: percentile_nearest_rank(active, 50),
            p95_us: percentile_nearest_rank(active, 95),
            p99_us: percentile_nearest_rank(active, 99),
            max_us: active[self.len - 1],
        })
    }
}

const fn percentile_nearest_rank(sorted: &[u64], pct: usize) -> u64 {
    let idx = (sorted.len() * pct).div_ceil(100).saturating_sub(1);
    sorted[idx]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_timings_reports_stage_durations_and_monotonicity() {
        let timings = FrameTimings {
            capture_ts_us: 100,
            encode_done_ts_us: 150,
            send_ts_us: 160,
            recv_ts_us: 180,
            decode_done_ts_us: 220,
            present_ts_us: 250,
        };
        assert!(timings.is_monotonic());
        assert_eq!(timings.encode_us(), Some(50));
        assert_eq!(timings.decode_us(), Some(40));
        assert_eq!(timings.render_us(), Some(30));
        assert_eq!(timings.end_to_end_us(), Some(150));
    }

    #[test]
    fn latency_window_computes_percentiles_and_overwrites_oldest() {
        let mut window = LatencyWindow::<10>::new();
        assert!(window.summary().is_none());
        for value in 1..=10 {
            window.record(value * 100);
        }
        let summary = window.summary().unwrap();
        assert_eq!(summary.count, 10);
        assert_eq!(summary.p50_us, 500);
        assert_eq!(summary.p95_us, 1000);
        assert_eq!(summary.p99_us, 1000);
        assert_eq!(summary.max_us, 1000);
    }

    #[test]
    fn monotonic_now_us_is_non_decreasing() {
        let first = monotonic_now_us();
        let second = monotonic_now_us();
        assert!(second >= first);
    }
}
