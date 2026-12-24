//! File-based Annex-B NALU fixture tests for HEVC and H.264 bitstreams.

use std::fs;
use std::path::PathBuf;

use codec::{has_parameter_sets, is_keyframe_bitstream, parse_annex_b_nalus};
use protocol::VideoCodec;

fn fixture_path(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../testdata/codec")
        .join(name)
}

#[test]
fn hevc_annexb_fixture_contains_parameter_sets_and_idr() {
    let data = fs::read(fixture_path("sample_hevc_idr_annexb.bin")).expect("read HEVC fixture");
    let nalus = parse_annex_b_nalus(VideoCodec::Hevc, &data);
    let types: Vec<u8> = nalus.iter().map(|n| n.nal_type).collect();
    assert_eq!(types, vec![32, 33, 34, 19]);
    assert!(has_parameter_sets(VideoCodec::Hevc, &data));
    assert!(is_keyframe_bitstream(VideoCodec::Hevc, &data));
}

#[test]
fn h264_annexb_fixture_contains_parameter_sets_and_idr() {
    let data = fs::read(fixture_path("sample_h264_idr_annexb.bin")).expect("read H.264 fixture");
    let nalus = parse_annex_b_nalus(VideoCodec::H264, &data);
    let types: Vec<u8> = nalus.iter().map(|n| n.nal_type).collect();
    assert_eq!(types, vec![7, 8, 5]);
    assert!(has_parameter_sets(VideoCodec::H264, &data));
    assert!(is_keyframe_bitstream(VideoCodec::H264, &data));
}
