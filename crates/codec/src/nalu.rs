//! Pure-Rust Annex-B NALU scanner and NV12 dimension alignment helpers.

use protocol::VideoCodec;

/// Borrowed slice representing one Annex-B NALU without its start-code prefix.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NaluSlice<'a> {
    /// Codec-specific NAL unit type extracted from the header byte.
    pub nal_type: u8,
    /// Raw NAL unit bytes beginning at the NAL header.
    pub payload: &'a [u8],
}

/// Rounds a dimension down to a positive even value required by NV12 chroma subsampling.
#[must_use]
pub const fn align_even_dimension(value: u32) -> u32 {
    let even = value & !1;
    if even < 2 { 2 } else { even }
}

/// Parses Annex-B start-code-delimited NAL units for HEVC or H.264 bitstreams.
#[must_use]
pub fn parse_annex_b_nalus(codec: VideoCodec, data: &[u8]) -> Vec<NaluSlice<'_>> {
    let mut nalus = Vec::new();
    let mut pos = 0;
    let Some((first_start, first_prefix)) = find_start_code(data, pos) else {
        return nalus;
    };
    let mut nal_start = first_start + first_prefix;
    pos = nal_start;

    while let Some((next_start, next_prefix)) = find_start_code(data, pos) {
        if let Some(nalu) = build_nalu(codec, &data[nal_start..next_start]) {
            nalus.push(nalu);
        }
        nal_start = next_start + next_prefix;
        pos = nal_start;
    }

    if let Some(nalu) = build_nalu(codec, &data[nal_start..]) {
        nalus.push(nalu);
    }
    nalus
}

/// Returns `true` when the Annex-B bitstream contains an IDR/CRA keyframe NAL unit.
#[must_use]
pub fn is_keyframe_bitstream(codec: VideoCodec, data: &[u8]) -> bool {
    parse_annex_b_nalus(codec, data)
        .iter()
        .any(|nalu| match codec {
            VideoCodec::Hevc => matches!(nalu.nal_type, 19..=21),
            VideoCodec::H264 => nalu.nal_type == 5,
            VideoCodec::Av1 => false,
        })
}

/// Returns `true` when inline parameter sets required for random-access decode are present.
#[must_use]
pub fn has_parameter_sets(codec: VideoCodec, data: &[u8]) -> bool {
    let nalus = parse_annex_b_nalus(codec, data);
    match codec {
        VideoCodec::Hevc => {
            let has_vps = nalus.iter().any(|n| n.nal_type == 32);
            let has_sps = nalus.iter().any(|n| n.nal_type == 33);
            let has_pps = nalus.iter().any(|n| n.nal_type == 34);
            has_vps && has_sps && has_pps
        }
        VideoCodec::H264 => {
            let has_sps = nalus.iter().any(|n| n.nal_type == 7);
            let has_pps = nalus.iter().any(|n| n.nal_type == 8);
            has_sps && has_pps
        }
        VideoCodec::Av1 => false,
    }
}

fn build_nalu(codec: VideoCodec, payload: &[u8]) -> Option<NaluSlice<'_>> {
    let header = *payload.first()?;
    let nal_type = match codec {
        VideoCodec::Hevc => (header >> 1) & 0x3F,
        VideoCodec::H264 => header & 0x1F,
        VideoCodec::Av1 => return None,
    };
    Some(NaluSlice { nal_type, payload })
}

fn find_start_code(data: &[u8], from: usize) -> Option<(usize, usize)> {
    let mut i = from;
    while i + 3 <= data.len() {
        if data[i] == 0 && data[i + 1] == 0 {
            if i + 4 <= data.len() && data[i + 2] == 0 && data[i + 3] == 1 {
                return Some((i, 4));
            }
            if data[i + 2] == 1 {
                return Some((i, 3));
            }
        }
        i += 1;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn align_even_dimension_rounds_down_and_enforces_minimum() {
        assert_eq!(align_even_dimension(0), 2);
        assert_eq!(align_even_dimension(1), 2);
        assert_eq!(align_even_dimension(1921), 1920);
        assert_eq!(align_even_dimension(1080), 1080);
    }

    #[test]
    fn annex_b_parser_detects_hevc_and_h264_keyframes() {
        let hevc = b"\x00\x00\x00\x01\x40\x01\x00\x00\x01\x42\x01\x00\x00\x01\x44\x01\x00\x00\x00\x01\x26\x01";
        assert!(has_parameter_sets(VideoCodec::Hevc, hevc));
        assert!(is_keyframe_bitstream(VideoCodec::Hevc, hevc));
        assert_eq!(parse_annex_b_nalus(VideoCodec::Hevc, hevc).len(), 4);

        let h264_p = b"\x00\x00\x01\x41\x9A";
        assert!(!is_keyframe_bitstream(VideoCodec::H264, h264_p));
        assert!(!has_parameter_sets(VideoCodec::H264, h264_p));
        assert!(parse_annex_b_nalus(VideoCodec::H264, b"").is_empty());
    }
}
