//! Separate unreliable media-plane and reliable control-plane transport abstractions.
//!
//! Provides zero-copy packetization, bounded out-of-order frame reassembly, protocol handshake
//! helpers, self-signed TLS fingerprint pinning, and a `quinn` QUIC dual-plane transport.
//!
//! # Examples
//! ```
//! use bytes::Bytes;
//! use protocol::VideoCodec;
//! use transport::{FrameReassembler, MediaPacketizer, VideoPacketMetadata};
//!
//! let packetizer = MediaPacketizer::new(4);
//! let mut shards = Vec::new();
//! packetizer.packetize_video(
//!     VideoPacketMetadata {
//!         codec: VideoCodec::Hevc,
//!         frame_id: 1,
//!         capture_ts_us: 1_000,
//!         is_keyframe: true,
//!         is_intra_refresh: false,
//!     },
//!     Bytes::from_static(b"abcdefgh"),
//!     &mut shards,
//! )?;
//! let mut reassembler = FrameReassembler::default();
//! assert!(reassembler.push_datagram(shards[1].clone(), 1_100).frame.is_none());
//! let completed = reassembler.push_datagram(shards[0].clone(), 1_200).frame.unwrap();
//! assert_eq!(completed.payload.as_ref(), b"abcdefgh");
//! # Ok::<(), transport::TransportError>(())
//! ```

mod error;
mod fec;
mod handshake;
mod nat;
mod packetizer;
mod qos;
mod quic;
mod quic_queue;
mod reassembler;
mod relay;
mod rendezvous;
mod stun;
mod tls;

pub use error::TransportError;
pub use fec::{
    FEC_PARITY_TRAILER_LEN, FecPolicy, MAX_FEC_TOTAL_SHARDS, fec_encode_parity,
    fec_reconstruct_data,
};
pub use handshake::{
    ClientHandshakeConfig, HostHandshakeConfig, NegotiatedSession, build_hello, evaluate_hello,
    validate_hello_ack,
};
pub use nat::{PunchConfig, punch_udp_hole};
pub use packetizer::{
    MediaPacketizer, VideoPacketMetadata, codec_to_payload_type, payload_type_to_codec,
};
use protocol::{ControlMessage, MediaDatagram};
pub use qos::QosTracker;
pub use quic::{
    QuicClientConfig, QuicControlSender, QuicMediaSender, QuicServerEndpoint, QuicTransport,
};
pub use reassembler::{
    DEFAULT_MAX_IN_FLIGHT_FRAMES, FrameReassembler, MAX_IN_FLIGHT_FRAMES, ReassembleOutcome,
    ReassembledFrame, decode_audio_datagram, decode_cursor_datagram, is_newer_frame_id,
};
pub use relay::{UdpRelayServer, register_relay_peer};
pub use rendezvous::{
    PeerMatch, RendezvousServer, rendezvous_lookup_peer, rendezvous_register_host,
};
pub use stun::{
    NatType, classify_nat, decode_binding_response, discover_reflexive_addr,
    encode_binding_request, encode_binding_response,
};
pub use tls::{
    ALPN_PROTOCOL, SelfSignedCert, TlsVerificationMode, format_fingerprint_hex,
    parse_fingerprint_hex,
};

/// Snapshot of transport-level counters for QoS and ABR reporting.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct TransportStats {
    /// Smoothed round-trip time in microseconds.
    pub rtt_us: u32,
    /// Total media datagrams transmitted.
    pub media_sent: u64,
    /// Total media datagrams received.
    pub media_received: u64,
    /// Total control messages transmitted.
    pub control_sent: u64,
    /// Total control messages received.
    pub control_received: u64,
}

/// Boundary trait separating unreliable media datagrams from reliable control messages.
pub trait PacketTransport {
    /// Sends an unreliable, low-latency media datagram.
    ///
    /// # Errors
    /// Returns [`TransportError`] if the connection is closed or the datagram is oversized.
    fn send_media(&mut self, datagram: MediaDatagram) -> Result<(), TransportError>;

    /// Attempts to receive the next media datagram without blocking.
    ///
    /// # Errors
    /// Returns [`TransportError`] if the connection is closed or a packet fails decoding.
    fn try_recv_media(&mut self) -> Result<Option<MediaDatagram>, TransportError>;

    /// Sends an ordered, reliable control message.
    ///
    /// # Errors
    /// Returns [`TransportError`] if the control stream is closed or encoding fails.
    fn send_control(&mut self, message: ControlMessage) -> Result<(), TransportError>;

    /// Attempts to receive the next reliable control message without blocking.
    ///
    /// # Errors
    /// Returns [`TransportError`] if the control stream is closed or decoding fails.
    fn try_recv_control(&mut self) -> Result<Option<ControlMessage>, TransportError>;

    /// Returns a snapshot of transport counters.
    fn stats(&self) -> TransportStats;
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use bytes::Bytes;
    use protocol::{CURRENT_PROTOCOL_VERSION, MediaFlags, MediaHeader, MediaPayloadType};

    use super::*;

    #[derive(Default)]
    struct MockTransport {
        media_queue: VecDeque<MediaDatagram>,
        control_queue: VecDeque<ControlMessage>,
        stats: TransportStats,
    }

    impl PacketTransport for MockTransport {
        fn send_media(&mut self, datagram: MediaDatagram) -> Result<(), TransportError> {
            self.stats.media_sent += 1;
            self.media_queue.push_back(datagram);
            Ok(())
        }

        fn try_recv_media(&mut self) -> Result<Option<MediaDatagram>, TransportError> {
            let item = self.media_queue.pop_front();
            if item.is_some() {
                self.stats.media_received += 1;
            }
            Ok(item)
        }

        fn send_control(&mut self, message: ControlMessage) -> Result<(), TransportError> {
            self.stats.control_sent += 1;
            self.control_queue.push_back(message);
            Ok(())
        }

        fn try_recv_control(&mut self) -> Result<Option<ControlMessage>, TransportError> {
            let item = self.control_queue.pop_front();
            if item.is_some() {
                self.stats.control_received += 1;
            }
            Ok(item)
        }

        fn stats(&self) -> TransportStats {
            self.stats
        }
    }

    #[test]
    fn mock_transport_keeps_media_and_control_channels_separate() {
        let mut transport = MockTransport::default();
        let payload = Bytes::from_static(b"shard");
        let datagram = MediaDatagram::new(
            MediaHeader {
                version_major: CURRENT_PROTOCOL_VERSION.major,
                flags: MediaFlags::END_OF_FRAME,
                payload_type: MediaPayloadType::VideoHevc,
                frame_id: 1,
                shard_index: 0,
                data_shards: 1,
                parity_shards: 0,
                payload_len: payload.len() as u16,
                capture_ts_us: 10,
            },
            payload,
        )
        .unwrap();

        transport.send_media(datagram.clone()).unwrap();
        transport.send_control(ControlMessage::Disconnect).unwrap();

        assert_eq!(transport.try_recv_media().unwrap(), Some(datagram));
        assert_eq!(
            transport.try_recv_control().unwrap(),
            Some(ControlMessage::Disconnect)
        );
        assert_eq!(transport.stats().media_received, 1);
        assert_eq!(transport.stats().control_received, 1);
    }
}
