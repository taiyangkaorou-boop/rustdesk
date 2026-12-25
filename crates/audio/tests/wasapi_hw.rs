//! Hardware WASAPI loopback capture & render verification (requires interactive audio session).

#[cfg(target_os = "windows")]
#[test]
#[ignore = "requires Windows audio endpoint and interactive desktop session"]
fn wasapi_loopback_and_player_initialize() {
    use audio::{OpusEncoderConfig, WasapiAudioPlayer, WasapiLoopbackCapturer};

    let _capturer = WasapiLoopbackCapturer::new(OpusEncoderConfig::default()).unwrap();
    let _player = WasapiAudioPlayer::new().unwrap();
}
