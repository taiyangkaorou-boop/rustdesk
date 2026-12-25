//! Rate-limited PLI / IDR recovery controller preserving smooth Intra-Refresh bandwidth.

use protocol::{KeyFrameRequest, PliReason};

/// Configuration controlling IDR cooldown and Intra-Refresh preference.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RecoveryConfig {
    /// Minimum spacing between non-immediate IDR keyframes in microseconds.
    pub min_pli_interval_us: u64,
    /// Prefer gradual Intra-Refresh for routine recovery when supported.
    pub intra_refresh_enabled: bool,
}

impl Default for RecoveryConfig {
    fn default() -> Self {
        Self {
            min_pli_interval_us: 250_000,
            intra_refresh_enabled: true,
        }
    }
}

/// Coalesces bursty client PLI requests so lossy networks do not trigger IDR bandwidth storms.
#[derive(Debug, Clone)]
pub struct RecoveryController {
    config: RecoveryConfig,
    pending_pli: bool,
    immediate: bool,
    last_idr_ts_us: Option<u64>,
    idr_count: u64,
    suppressed_pli_count: u64,
}

impl Default for RecoveryController {
    fn default() -> Self {
        Self::new(RecoveryConfig::default())
    }
}

impl RecoveryController {
    /// Creates a new controller with `config`.
    #[must_use]
    pub const fn new(config: RecoveryConfig) -> Self {
        Self {
            config,
            pending_pli: false,
            immediate: false,
            last_idr_ts_us: None,
            idr_count: 0,
            suppressed_pli_count: 0,
        }
    }

    /// Records a client [`KeyFrameRequest`], returning `true` when it will fire immediately.
    pub fn on_pli_request(&mut self, req: KeyFrameRequest, now_us: u64) -> bool {
        let urgent = matches!(req.reason, PliReason::Initial | PliReason::DisplayChanged);
        if urgent {
            self.pending_pli = true;
            self.immediate = true;
            return true;
        }
        if self.pending_pli {
            self.suppressed_pli_count = self.suppressed_pli_count.saturating_add(1);
        }
        self.pending_pli = true;
        self.cooldown_elapsed(now_us)
    }

    /// Marks an immediate host-initiated IDR (e.g. after `DXGI_ERROR_ACCESS_LOST` recovery).
    pub const fn force_immediate_idr(&mut self) {
        self.pending_pli = true;
        self.immediate = true;
    }

    /// Consumes the pending IDR decision when encoding the next frame.
    pub fn take_force_idr(&mut self, now_us: u64) -> bool {
        if !self.pending_pli {
            return false;
        }
        if !self.immediate && !self.cooldown_elapsed(now_us) {
            return false;
        }
        self.pending_pli = false;
        self.immediate = false;
        self.last_idr_ts_us = Some(now_us);
        self.idr_count = self.idr_count.saturating_add(1);
        true
    }

    /// Returns the total number of IDR keyframes granted.
    #[must_use]
    pub const fn idr_count(&self) -> u64 {
        self.idr_count
    }

    /// Returns the number of bursty PLI requests coalesced during cooldown.
    #[must_use]
    pub const fn suppressed_pli_count(&self) -> u64 {
        self.suppressed_pli_count
    }

    /// Returns whether gradual Intra-Refresh is enabled.
    #[must_use]
    pub const fn is_intra_refresh_enabled(&self) -> bool {
        self.config.intra_refresh_enabled
    }

    fn cooldown_elapsed(&self, now_us: u64) -> bool {
        self.last_idr_ts_us
            .is_none_or(|last| now_us.saturating_sub(last) >= self.config.min_pli_interval_us)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recovery_controller_coalesces_packet_loss_plis_and_honors_urgent_requests() {
        let mut ctrl = RecoveryController::new(RecoveryConfig {
            min_pli_interval_us: 250_000,
            intra_refresh_enabled: true,
        });
        assert!(ctrl.on_pli_request(
            KeyFrameRequest {
                reason: PliReason::Initial,
                last_good_frame_id: 0,
            },
            0
        ));
        assert!(ctrl.take_force_idr(0));

        // Burst of packet-loss PLIs inside cooldown coalesces to a single deferred IDR.
        assert!(!ctrl.on_pli_request(
            KeyFrameRequest {
                reason: PliReason::PacketLoss,
                last_good_frame_id: 1,
            },
            50_000
        ));
        assert!(!ctrl.on_pli_request(
            KeyFrameRequest {
                reason: PliReason::PacketLoss,
                last_good_frame_id: 2,
            },
            100_000
        ));
        assert!(!ctrl.take_force_idr(150_000));
        assert_eq!(ctrl.suppressed_pli_count(), 1);
        assert!(ctrl.take_force_idr(260_000));
        assert_eq!(ctrl.idr_count(), 2);

        // DisplayChanged bypasses cooldown immediately.
        assert!(ctrl.on_pli_request(
            KeyFrameRequest {
                reason: PliReason::DisplayChanged,
                last_good_frame_id: 3,
            },
            270_000
        ));
        assert!(ctrl.take_force_idr(270_000));
        assert_eq!(ctrl.idr_count(), 3);
    }
}
