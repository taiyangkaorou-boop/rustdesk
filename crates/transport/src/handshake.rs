//! Protocol handshake negotiation helpers for host and client sessions.

use protocol::{
    CURRENT_PROTOCOL_VERSION, DisplayConfig, FeatureFlags, HelloAckMessage, HelloMessage,
    ProtocolVersion, SessionErrorCode, VideoCodec, negotiate_video_codec,
};

use crate::TransportError;

/// Host-side parameters used to validate incoming [`HelloMessage`] handshakes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostHandshakeConfig {
    /// Expected authentication token required from clients.
    pub auth_token: String,
    /// Ordered list of video codecs supported by the host hardware encoder.
    pub supported_codecs: Vec<VideoCodec>,
    /// Optional feature flags enabled on the host.
    pub features: FeatureFlags,
    /// Authoritative initial display geometry reported to the client.
    pub display: DisplayConfig,
}

/// Client-side parameters sent inside [`HelloMessage`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientHandshakeConfig {
    /// Authentication token presented to the host.
    pub auth_token: String,
    /// Ordered list of client-preferred video codecs.
    pub preferred_codecs: Vec<VideoCodec>,
    /// Optional feature flags supported by the client.
    pub features: FeatureFlags,
    /// Initial display hint reported by the client.
    pub display_hint: DisplayConfig,
}

/// Mutually agreed session parameters produced after a successful handshake.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NegotiatedSession {
    /// Agreed protocol version.
    pub version: ProtocolVersion,
    /// Agreed video codec.
    pub codec: VideoCodec,
    /// Intersection of host and client feature flags.
    pub features: FeatureFlags,
    /// Authoritative host display configuration.
    pub display: DisplayConfig,
}

/// Builds a [`HelloMessage`] advertising [`CURRENT_PROTOCOL_VERSION`].
#[must_use]
pub fn build_hello(cfg: &ClientHandshakeConfig) -> HelloMessage {
    HelloMessage {
        min_version: CURRENT_PROTOCOL_VERSION,
        max_version: CURRENT_PROTOCOL_VERSION,
        preferred_codecs: cfg.preferred_codecs.clone(),
        features: cfg.features,
        display: cfg.display_hint,
        auth_token: cfg.auth_token.clone(),
    }
}

/// Evaluates a client [`HelloMessage`] on the host and produces either a [`HelloAckMessage`] or a
/// structured `(SessionErrorCode, reason)` rejection.
///
/// # Errors
/// Returns a `(SessionErrorCode, String)` pair when version, auth token, or codec negotiation
/// fails.
pub fn evaluate_hello(
    hello: &HelloMessage,
    cfg: &HostHandshakeConfig,
) -> Result<HelloAckMessage, (SessionErrorCode, String)> {
    let major_ok = hello.min_version.major <= CURRENT_PROTOCOL_VERSION.major
        && hello.max_version.major >= CURRENT_PROTOCOL_VERSION.major;
    if !major_ok {
        return Err((
            SessionErrorCode::VersionMismatch,
            format!(
                "incompatible protocol version range {}.{}..={}.{}",
                hello.min_version.major,
                hello.min_version.minor,
                hello.max_version.major,
                hello.max_version.minor
            ),
        ));
    }
    if hello.auth_token != cfg.auth_token {
        return Err((
            SessionErrorCode::Unauthorized,
            "invalid session auth token".to_owned(),
        ));
    }
    let Some(selected_codec) =
        negotiate_video_codec(&cfg.supported_codecs, &hello.preferred_codecs)
    else {
        return Err((
            SessionErrorCode::NoCommonCodec,
            "no mutually supported video codec".to_owned(),
        ));
    };
    Ok(HelloAckMessage {
        selected_version: CURRENT_PROTOCOL_VERSION,
        selected_codec,
        features: cfg.features.intersect(hello.features),
        display: cfg.display,
    })
}

/// Validates a host [`HelloAckMessage`] against the client's offered capabilities.
///
/// # Errors
/// Returns [`TransportError::HandshakeRejected`] if the selected version or codec is incompatible.
pub fn validate_hello_ack(
    ack: &HelloAckMessage,
    cfg: &ClientHandshakeConfig,
) -> Result<NegotiatedSession, TransportError> {
    if !ack
        .selected_version
        .is_compatible_with(CURRENT_PROTOCOL_VERSION)
    {
        return Err(TransportError::HandshakeRejected {
            code: SessionErrorCode::VersionMismatch,
            message: format!(
                "host selected incompatible version {}.{}",
                ack.selected_version.major, ack.selected_version.minor
            ),
        });
    }
    if !cfg.preferred_codecs.contains(&ack.selected_codec) {
        return Err(TransportError::HandshakeRejected {
            code: SessionErrorCode::NoCommonCodec,
            message: format!("host selected unoffered codec {:?}", ack.selected_codec),
        });
    }
    Ok(NegotiatedSession {
        version: ack.selected_version,
        codec: ack.selected_codec,
        features: ack.features,
        display: ack.display,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_display() -> DisplayConfig {
        DisplayConfig {
            monitor_id: 0,
            width: 1920,
            height: 1080,
            dpi_x: 96,
            dpi_y: 96,
            refresh_hz: 60,
        }
    }

    fn host_cfg() -> HostHandshakeConfig {
        HostHandshakeConfig {
            auth_token: "secret".to_owned(),
            supported_codecs: vec![VideoCodec::H264, VideoCodec::Hevc],
            features: FeatureFlags::INTRA_REFRESH.union(FeatureFlags::CURSOR_SHAPE),
            display: sample_display(),
        }
    }

    fn client_cfg() -> ClientHandshakeConfig {
        ClientHandshakeConfig {
            auth_token: "secret".to_owned(),
            preferred_codecs: vec![VideoCodec::Hevc, VideoCodec::H264],
            features: FeatureFlags::INTRA_REFRESH.union(FeatureFlags::FEC),
            display_hint: sample_display(),
        }
    }

    #[test]
    fn handshake_negotiates_preferred_codec_and_intersects_features() {
        let hello = build_hello(&client_cfg());
        let ack = evaluate_hello(&hello, &host_cfg()).unwrap();
        assert_eq!(ack.selected_codec, VideoCodec::Hevc);
        assert_eq!(ack.features, FeatureFlags::INTRA_REFRESH);
        let session = validate_hello_ack(&ack, &client_cfg()).unwrap();
        assert_eq!(session.codec, VideoCodec::Hevc);
    }

    #[test]
    fn handshake_rejects_bad_version_token_and_codec() {
        let mut hello = build_hello(&client_cfg());
        hello.min_version = ProtocolVersion::new(2, 0);
        hello.max_version = ProtocolVersion::new(2, 1);
        assert_eq!(
            evaluate_hello(&hello, &host_cfg()).unwrap_err().0,
            SessionErrorCode::VersionMismatch
        );

        let mut hello = build_hello(&client_cfg());
        hello.auth_token = "wrong".to_owned();
        assert_eq!(
            evaluate_hello(&hello, &host_cfg()).unwrap_err().0,
            SessionErrorCode::Unauthorized
        );

        let mut hello = build_hello(&client_cfg());
        hello.preferred_codecs = vec![VideoCodec::Av1];
        assert_eq!(
            evaluate_hello(&hello, &host_cfg()).unwrap_err().0,
            SessionErrorCode::NoCommonCodec
        );
    }
}
