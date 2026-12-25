//! Bounded out-of-order video frame reassembly with PLI signaling on gaps or timeouts.

use bytes::{Bytes, BytesMut};
use protocol::{CursorPosition, MediaDatagram, MediaFlags, MediaPayloadType};

use crate::TransportError;

/// Default maximum number of incomplete frames buffered simultaneously.
pub const DEFAULT_MAX_IN_FLIGHT_FRAMES: usize = 4;

/// Hard upper bound for in-flight incomplete frames.
pub const MAX_IN_FLIGHT_FRAMES: usize = 8;

/// Fully reassembled encoded video frame ready for hardware decoding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReassembledFrame {
    /// Logical frame identifier.
    pub frame_id: u32,
    /// Video payload type carried by the frame shards.
    pub payload_type: MediaPayloadType,
    /// Aggregated frame flags from the shards.
    pub flags: MediaFlags,
    /// Host monotonic capture timestamp in microseconds.
    pub capture_ts_us: u64,
    /// Client monotonic receive timestamp of the completing shard in microseconds.
    pub recv_ts_us: u64,
    /// Contiguous encoded frame bitstream bytes.
    pub payload: Bytes,
}

/// Outcome returned when feeding a datagram into [`FrameReassembler::push_datagram`].
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ReassembleOutcome {
    /// Completed frame when the final missing shard arrived.
    pub frame: Option<ReassembledFrame>,
    /// `true` when packet loss or eviction broke reference continuity and a PLI is needed.
    pub needs_pli: bool,
    /// Number of incomplete frames discarded during this call.
    pub dropped_frames: u64,
}

/// Decodes a [`CursorPosition`] from a cursor-position [`MediaDatagram`].
///
/// # Errors
/// Returns [`TransportError`] if the datagram has the wrong payload type or malformed bytes.
pub fn decode_cursor_datagram(datagram: &MediaDatagram) -> Result<CursorPosition, TransportError> {
    if datagram.header().payload_type != MediaPayloadType::CursorPosition {
        return Err(TransportError::UnexpectedMessage {
            expected: "MediaPayloadType::CursorPosition",
        });
    }
    Ok(CursorPosition::decode(datagram.payload())?)
}

struct InFlightFrame {
    frame_id: u32,
    payload_type: MediaPayloadType,
    flags: MediaFlags,
    capture_ts_us: u64,
    first_recv_ts_us: u64,
    data_shards: usize,
    received_count: usize,
    total_bytes: usize,
    shards: Vec<Option<Bytes>>,
}

impl InFlightFrame {
    fn from_datagram(datagram: MediaDatagram, recv_ts_us: u64) -> Self {
        let header = *datagram.header();
        let data_shards = usize::from(header.data_shards);
        let shard_idx = usize::from(header.shard_index);
        let payload = datagram.payload().clone();
        let total_bytes = payload.len();
        let mut shards = vec![None; data_shards];
        shards[shard_idx] = Some(payload);
        Self {
            frame_id: header.frame_id,
            payload_type: header.payload_type,
            flags: header.flags,
            capture_ts_us: header.capture_ts_us,
            first_recv_ts_us: recv_ts_us,
            data_shards,
            received_count: 1,
            total_bytes,
            shards,
        }
    }

    fn insert_shard(&mut self, datagram: MediaDatagram) {
        let header = *datagram.header();
        let shard_idx = usize::from(header.shard_index);
        if header.data_shards as usize != self.data_shards
            || shard_idx >= self.data_shards
            || self.shards[shard_idx].is_some()
        {
            return;
        }
        let payload = datagram.payload().clone();
        self.total_bytes = self.total_bytes.saturating_add(payload.len());
        self.flags = self.flags.union(header.flags);
        self.shards[shard_idx] = Some(payload);
        self.received_count += 1;
    }

    fn is_complete(&self) -> bool {
        self.received_count == self.data_shards
    }

    fn assemble(&mut self, scratch: &mut BytesMut, recv_ts_us: u64) -> ReassembledFrame {
        scratch.clear();
        scratch.reserve(self.total_bytes);
        for shard in self.shards.iter().flatten() {
            scratch.extend_from_slice(shard);
        }
        let payload = scratch.split().freeze();
        ReassembledFrame {
            frame_id: self.frame_id,
            payload_type: self.payload_type,
            flags: self.flags,
            capture_ts_us: self.capture_ts_us,
            recv_ts_us,
            payload,
        }
    }
}

/// Wrapping-aware sequence check returning `true` when `candidate` is strictly newer than `base`.
#[must_use]
pub const fn is_newer_frame_id(candidate: u32, base: u32) -> bool {
    candidate != base && candidate.wrapping_sub(base) < (u32::MAX / 2)
}

/// Bounded reassembler turning unordered video [`MediaDatagram`] shards into contiguous frames.
pub struct FrameReassembler {
    max_in_flight: usize,
    last_completed_frame_id: Option<u32>,
    in_flight: Vec<InFlightFrame>,
    scratch: BytesMut,
}

impl Default for FrameReassembler {
    fn default() -> Self {
        Self::new(DEFAULT_MAX_IN_FLIGHT_FRAMES)
    }
}

impl FrameReassembler {
    /// Creates a reassembler retaining at most `max_in_flight` incomplete frames (`1..=8`).
    #[must_use]
    pub fn new(max_in_flight: usize) -> Self {
        let cap = max_in_flight.clamp(1, MAX_IN_FLIGHT_FRAMES);
        Self {
            max_in_flight: cap,
            last_completed_frame_id: None,
            in_flight: Vec::with_capacity(cap),
            scratch: BytesMut::with_capacity(64 * 1024),
        }
    }

    /// Processes an incoming media datagram and emits a frame once all data shards arrive.
    pub fn push_datagram(&mut self, datagram: MediaDatagram, recv_ts_us: u64) -> ReassembleOutcome {
        let header = *datagram.header();
        if header.payload_type == MediaPayloadType::CursorPosition || header.flags.is_fec_parity() {
            return ReassembleOutcome::default();
        }
        if let Some(last_id) = self.last_completed_frame_id
            && !is_newer_frame_id(header.frame_id, last_id)
        {
            return ReassembleOutcome::default();
        }

        let mut outcome = ReassembleOutcome::default();
        let slot_idx = match self
            .in_flight
            .iter()
            .position(|entry| entry.frame_id == header.frame_id)
        {
            Some(idx) => {
                self.in_flight[idx].insert_shard(datagram);
                idx
            }
            None => {
                if self.in_flight.len() >= self.max_in_flight {
                    self.evict_oldest();
                    outcome.needs_pli = true;
                    outcome.dropped_frames += 1;
                }
                self.in_flight
                    .push(InFlightFrame::from_datagram(datagram, recv_ts_us));
                self.in_flight.len() - 1
            }
        };

        if self.in_flight[slot_idx].is_complete() {
            let mut completed = self.in_flight.swap_remove(slot_idx);
            let frame = completed.assemble(&mut self.scratch, recv_ts_us);
            let dropped = self.discard_older_than(frame.frame_id);
            outcome.dropped_frames += dropped;
            if dropped > 0 && !frame.flags.is_keyframe() {
                outcome.needs_pli = true;
            }
            self.last_completed_frame_id = Some(frame.frame_id);
            outcome.frame = Some(frame);
        }
        outcome
    }

    /// Evicts incomplete frames older than `max_age_us`, returning `true` when PLI is advised.
    pub fn evict_expired(&mut self, now_us: u64, max_age_us: u64) -> bool {
        let before = self.in_flight.len();
        self.in_flight
            .retain(|entry| now_us.saturating_sub(entry.first_recv_ts_us) <= max_age_us);
        self.in_flight.len() < before
    }

    /// Returns the number of currently incomplete frames held in memory.
    #[must_use]
    pub fn in_flight_count(&self) -> usize {
        self.in_flight.len()
    }

    fn evict_oldest(&mut self) {
        if self.in_flight.is_empty() {
            return;
        }
        let mut oldest_idx = 0;
        for idx in 1..self.in_flight.len() {
            if is_newer_frame_id(
                self.in_flight[oldest_idx].frame_id,
                self.in_flight[idx].frame_id,
            ) {
                oldest_idx = idx;
            }
        }
        let _ = self.in_flight.swap_remove(oldest_idx);
    }

    fn discard_older_than(&mut self, frame_id: u32) -> u64 {
        let before = self.in_flight.len();
        self.in_flight
            .retain(|entry| is_newer_frame_id(entry.frame_id, frame_id));
        (before - self.in_flight.len()) as u64
    }
}

#[cfg(test)]
mod tests {
    use protocol::VideoCodec;

    use super::*;
    use crate::packetizer::{MediaPacketizer, VideoPacketMetadata};

    fn make_shards(frame_id: u32, payload: &'static [u8], keyframe: bool) -> Vec<MediaDatagram> {
        let packetizer = MediaPacketizer::new(4);
        let mut out = Vec::new();
        packetizer
            .packetize_video(
                VideoPacketMetadata {
                    codec: VideoCodec::Hevc,
                    frame_id,
                    capture_ts_us: u64::from(frame_id) * 1000,
                    is_keyframe: keyframe,
                    is_intra_refresh: !keyframe,
                },
                Bytes::from_static(payload),
                &mut out,
            )
            .unwrap();
        out
    }

    #[test]
    fn reassembler_handles_out_of_order_and_duplicate_shards() {
        let mut reassembler = FrameReassembler::default();
        let shards = make_shards(1, b"0123456789", true);

        assert!(
            reassembler
                .push_datagram(shards[2].clone(), 10)
                .frame
                .is_none()
        );
        assert!(
            reassembler
                .push_datagram(shards[2].clone(), 11)
                .frame
                .is_none()
        );
        assert!(
            reassembler
                .push_datagram(shards[0].clone(), 12)
                .frame
                .is_none()
        );
        let outcome = reassembler.push_datagram(shards[1].clone(), 13);
        let frame = outcome.frame.unwrap();
        assert!(!outcome.needs_pli);
        assert_eq!(frame.frame_id, 1);
        assert_eq!(frame.payload.as_ref(), b"0123456789");
        assert_eq!(frame.recv_ts_us, 13);
    }

    #[test]
    fn reassembler_eviction_and_keyframe_recovery_signal_pli_accurately() {
        let mut reassembler = FrameReassembler::new(2);
        let f1 = make_shards(1, b"abcdefgh", false);
        let f2 = make_shards(2, b"ijklmnop", false);
        let f3 = make_shards(3, b"qrst", false);

        assert!(reassembler.push_datagram(f1[0].clone(), 10).frame.is_none());
        assert!(reassembler.push_datagram(f2[0].clone(), 20).frame.is_none());
        let out = reassembler.push_datagram(f3[0].clone(), 30);
        assert!(out.needs_pli);
        assert_eq!(out.dropped_frames, 2); // f1 evicted for cap, then f2 discarded on f3 complete
        assert_eq!(out.frame.unwrap().frame_id, 3);

        // Stale frame 2 shard is ignored.
        assert!(reassembler.push_datagram(f2[1].clone(), 35).frame.is_none());
        assert_eq!(reassembler.in_flight_count(), 0);

        // Incomplete frame 4 cleared by keyframe 5 without triggering PLI on completion.
        let f4 = make_shards(4, b"abcdefgh", false);
        let f5 = make_shards(5, b"ok", true);
        let _ = reassembler.push_datagram(f4[0].clone(), 40);
        let rec = reassembler.push_datagram(f5[0].clone(), 50);
        assert!(!rec.needs_pli);
        assert_eq!(rec.dropped_frames, 1);
        assert_eq!(rec.frame.unwrap().frame_id, 5);
    }

    #[test]
    fn reassembler_evict_expired_signals_pli() {
        let mut reassembler = FrameReassembler::default();
        let f1 = make_shards(1, b"abcdefgh", false);
        let _ = reassembler.push_datagram(f1[0].clone(), 1_000);
        assert!(!reassembler.evict_expired(1_500, 1_000));
        assert!(reassembler.evict_expired(3_000, 1_000));
        assert_eq!(reassembler.in_flight_count(), 0);
    }
}
