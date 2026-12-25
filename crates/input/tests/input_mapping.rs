//! Integration tests covering client-to-host coordinate mapping and stuck-key release.

use input::{
    ClientViewport, InputStateTracker, ViewportRect, VirtualDesktopRect, map_norm_to_monitor_pixel,
    map_norm_to_virtual_desktop_abs, normalize_client_coords,
};
use protocol::{ControlMessage, InputEvent, MouseButton};

#[test]
fn input_round_trip_preserves_normalized_coordinates_across_dpi_and_monitors() {
    // 150% DPI client window showing a letterboxed 1920x1080 remote stream.
    let client_vp = ClientViewport {
        x: 0.0,
        y: 120.0,
        width: 1440.0,
        height: 810.0,
    };
    let (x_norm, y_norm) = normalize_client_coords(720.0, 525.0, client_vp).unwrap();
    let msg = ControlMessage::Input(InputEvent::MouseMove { x_norm, y_norm });
    let wire = msg.encode().unwrap();
    let decoded = ControlMessage::decode(&wire).unwrap();

    let ControlMessage::Input(InputEvent::MouseMove {
        x_norm: rx,
        y_norm: ry,
    }) = decoded
    else {
        panic!("expected MouseMove");
    };

    let host_monitor = ViewportRect {
        left: 0,
        top: 0,
        width: 1920,
        height: 1080,
    };
    let desktop = VirtualDesktopRect {
        left: 0,
        top: 0,
        width: 3840,
        height: 1080,
    };
    let (px, py) = map_norm_to_monitor_pixel(rx, ry, host_monitor).unwrap();
    assert!((px - 960).abs() <= 1);
    assert!((py - 540).abs() <= 1);

    let (abs_x, abs_y) = map_norm_to_virtual_desktop_abs(rx, ry, host_monitor, desktop).unwrap();
    assert!((abs_x - 16_384).abs() <= 40);
    assert!((abs_y - 32_768).abs() <= 60);
}

#[test]
fn input_state_tracker_releases_all_on_focus_loss() {
    let mut tracker = InputStateTracker::new();
    tracker.record(InputEvent::Keyboard {
        scancode: 0x38,
        extended: false,
        pressed: true,
    });
    tracker.record(InputEvent::MouseButton {
        button: MouseButton::Right,
        pressed: true,
    });
    let releases = tracker.drain_release_events();
    assert_eq!(releases.len(), 2);
    assert!(releases.iter().all(|e| matches!(
        e,
        InputEvent::Keyboard { pressed: false, .. }
            | InputEvent::MouseButton { pressed: false, .. }
    )));
}
