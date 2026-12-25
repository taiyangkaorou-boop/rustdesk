//! Hardware integration tests for D3D11 NV12 conversion and Media Foundation codec loopback.

#[cfg(target_os = "windows")]
#[test]
#[ignore = "requires Windows GPU and interactive desktop session"]
fn mf_hardware_encoder_and_decoder_probe_runs() {
    let encoders = codec::probe_hardware_encoders();
    let decoders = codec::probe_hardware_decoders();
    assert!(
        !encoders.is_empty() && !decoders.is_empty(),
        "expected both hardware encoders and DXVA decoders: encoders={encoders:?}, decoders={decoders:?}"
    );
}
