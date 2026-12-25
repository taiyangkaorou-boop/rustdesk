//! Windows `SendInput` + hardware ScanCode injector isolated behind the [`InputInjector`] trait.

use std::mem::size_of;

use protocol::{InputEvent, MouseButton};
use windows::Win32::Foundation::GetLastError;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT, KEYEVENTF_EXTENDEDKEY,
    KEYEVENTF_KEYUP, KEYEVENTF_SCANCODE, MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_HWHEEL,
    MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP,
    MOUSEEVENTF_MOVE, MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_VIRTUALDESK,
    MOUSEEVENTF_WHEEL, MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, MOUSEINPUT, SendInput, VIRTUAL_KEY,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetSystemMetrics, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
};

use crate::mapping::{VirtualDesktopRect, map_norm_to_virtual_desktop_abs};
use crate::tracker::InputStateTracker;
use crate::{InputError, InputInjector, ViewportRect};

/// Injects remote mouse and scan-code keyboard events via Windows `SendInput`.
pub struct Win32InputInjector {
    monitor: ViewportRect,
    tracker: InputStateTracker,
}

impl Win32InputInjector {
    /// Creates an injector targeting the physical pixel rectangle of `monitor`.
    ///
    /// # Errors
    /// Returns [`InputError::InvalidViewport`] if `monitor` has zero width or height.
    pub fn new(monitor: ViewportRect) -> Result<Self, InputError> {
        if !monitor.is_valid() {
            return Err(InputError::InvalidViewport {
                width: monitor.width,
                height: monitor.height,
            });
        }
        Ok(Self {
            monitor,
            tracker: InputStateTracker::new(),
        })
    }

    /// Updates the target monitor rectangle (e.g. after resolution or DPI change).
    ///
    /// # Errors
    /// Returns [`InputError::InvalidViewport`] if `monitor` has zero width or height.
    pub fn set_monitor(&mut self, monitor: ViewportRect) -> Result<(), InputError> {
        if !monitor.is_valid() {
            return Err(InputError::InvalidViewport {
                width: monitor.width,
                height: monitor.height,
            });
        }
        self.monitor = monitor;
        Ok(())
    }

    fn send_batch(&self, inputs: &[INPUT]) -> Result<(), InputError> {
        if inputs.is_empty() {
            return Ok(());
        }
        // SAFETY: `inputs` points to a contiguous slice of initialized Win32 `INPUT` structs and
        // `size_of::<INPUT>()` matches the exact ABI stride expected by `SendInput`.
        let sent = unsafe { SendInput(inputs, size_of::<INPUT>() as i32) };
        if sent as usize != inputs.len() {
            // SAFETY: Reads the calling thread's last Win32 error code immediately after failure.
            let code = unsafe { GetLastError() }.0 as i32;
            return Err(InputError::InjectionFailed {
                code,
                context: "SendInput",
            });
        }
        Ok(())
    }
}

impl InputInjector for Win32InputInjector {
    fn inject(&mut self, event: InputEvent) -> Result<(), InputError> {
        if matches!(event, InputEvent::ReleaseAllInputs) {
            return self.release_all();
        }
        let desktop = query_virtual_desktop(self.monitor);
        let inputs = build_win32_inputs(event, self.monitor, desktop)?;
        self.tracker.record(event);
        self.send_batch(&inputs)
    }

    fn release_all(&mut self) -> Result<(), InputError> {
        let releases = self.tracker.drain_release_events();
        if releases.is_empty() {
            return Ok(());
        }
        let desktop = query_virtual_desktop(self.monitor);
        let mut batch = Vec::with_capacity(releases.len());
        for event in releases {
            batch.extend(build_win32_inputs(event, self.monitor, desktop)?);
        }
        self.send_batch(&batch)
    }
}

impl Drop for Win32InputInjector {
    fn drop(&mut self) {
        let _ = self.release_all();
    }
}

fn query_virtual_desktop(fallback: ViewportRect) -> VirtualDesktopRect {
    // SAFETY: `GetSystemMetrics` is a pure query accepting standard system metric constants.
    let (left, top, width, height) = unsafe {
        (
            GetSystemMetrics(SM_XVIRTUALSCREEN),
            GetSystemMetrics(SM_YVIRTUALSCREEN),
            GetSystemMetrics(SM_CXVIRTUALSCREEN),
            GetSystemMetrics(SM_CYVIRTUALSCREEN),
        )
    };
    if width > 0 && height > 0 {
        VirtualDesktopRect {
            left,
            top,
            width: width as u32,
            height: height as u32,
        }
    } else {
        VirtualDesktopRect {
            left: fallback.left,
            top: fallback.top,
            width: fallback.width,
            height: fallback.height,
        }
    }
}

fn build_win32_inputs(
    event: InputEvent,
    monitor: ViewportRect,
    desktop: VirtualDesktopRect,
) -> Result<Vec<INPUT>, InputError> {
    match event {
        InputEvent::MouseMove { x_norm, y_norm } => {
            let (dx, dy) = map_norm_to_virtual_desktop_abs(x_norm, y_norm, monitor, desktop)?;
            Ok(vec![make_mouse_input(
                dx,
                dy,
                0,
                MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
            )])
        }
        InputEvent::MouseButton { button, pressed } => {
            let (flags, data) = mouse_button_flags(button, pressed);
            Ok(vec![make_mouse_input(0, 0, data, flags)])
        }
        InputEvent::MouseWheel { delta_x, delta_y } => {
            let mut out = Vec::with_capacity(2);
            if delta_y != 0 {
                out.push(make_mouse_input(
                    0,
                    0,
                    i32::from(delta_y) as u32,
                    MOUSEEVENTF_WHEEL,
                ));
            }
            if delta_x != 0 {
                out.push(make_mouse_input(
                    0,
                    0,
                    i32::from(delta_x) as u32,
                    MOUSEEVENTF_HWHEEL,
                ));
            }
            Ok(out)
        }
        InputEvent::Keyboard {
            scancode,
            extended,
            pressed,
        } => {
            let mut flags = KEYEVENTF_SCANCODE;
            if extended {
                flags |= KEYEVENTF_EXTENDEDKEY;
            }
            if !pressed {
                flags |= KEYEVENTF_KEYUP;
            }
            Ok(vec![INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 {
                    ki: KEYBDINPUT {
                        wVk: VIRTUAL_KEY(0),
                        wScan: scancode,
                        dwFlags: flags,
                        time: 0,
                        dwExtraInfo: 0,
                    },
                },
            }])
        }
        InputEvent::ReleaseAllInputs => Ok(Vec::new()),
    }
}

fn make_mouse_input(
    dx: i32,
    dy: i32,
    mouse_data: u32,
    flags: windows::Win32::UI::Input::KeyboardAndMouse::MOUSE_EVENT_FLAGS,
) -> INPUT {
    INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx,
                dy,
                mouseData: mouse_data,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}

const fn mouse_button_flags(
    button: MouseButton,
    pressed: bool,
) -> (
    windows::Win32::UI::Input::KeyboardAndMouse::MOUSE_EVENT_FLAGS,
    u32,
) {
    match (button, pressed) {
        (MouseButton::Left, true) => (MOUSEEVENTF_LEFTDOWN, 0),
        (MouseButton::Left, false) => (MOUSEEVENTF_LEFTUP, 0),
        (MouseButton::Right, true) => (MOUSEEVENTF_RIGHTDOWN, 0),
        (MouseButton::Right, false) => (MOUSEEVENTF_RIGHTUP, 0),
        (MouseButton::Middle, true) => (MOUSEEVENTF_MIDDLEDOWN, 0),
        (MouseButton::Middle, false) => (MOUSEEVENTF_MIDDLEUP, 0),
        (MouseButton::X1, true) => (MOUSEEVENTF_XDOWN, 1),
        (MouseButton::X1, false) => (MOUSEEVENTF_XUP, 1),
        (MouseButton::X2, true) => (MOUSEEVENTF_XDOWN, 2),
        (MouseButton::X2, false) => (MOUSEEVENTF_XUP, 2),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_monitor() -> ViewportRect {
        ViewportRect {
            left: 0,
            top: 0,
            width: 1920,
            height: 1080,
        }
    }

    fn sample_desktop() -> VirtualDesktopRect {
        VirtualDesktopRect {
            left: 0,
            top: 0,
            width: 1920,
            height: 1080,
        }
    }

    #[test]
    fn build_win32_inputs_encodes_scancode_and_mouse_flags() {
        let kb = build_win32_inputs(
            InputEvent::Keyboard {
                scancode: 0x48,
                extended: true,
                pressed: false,
            },
            sample_monitor(),
            sample_desktop(),
        )
        .unwrap();
        assert_eq!(kb.len(), 1);
        assert_eq!(kb[0].r#type, INPUT_KEYBOARD);
        // SAFETY: Variant verified via `r#type == INPUT_KEYBOARD`.
        let ki = unsafe { kb[0].Anonymous.ki };
        assert_eq!(ki.wVk, VIRTUAL_KEY(0));
        assert_eq!(ki.wScan, 0x48);
        assert!(ki.dwFlags.contains(KEYEVENTF_SCANCODE));
        assert!(ki.dwFlags.contains(KEYEVENTF_EXTENDEDKEY));
        assert!(ki.dwFlags.contains(KEYEVENTF_KEYUP));

        let mv = build_win32_inputs(
            InputEvent::MouseMove {
                x_norm: 65_535,
                y_norm: 0,
            },
            sample_monitor(),
            sample_desktop(),
        )
        .unwrap();
        assert_eq!(mv[0].r#type, INPUT_MOUSE);
        // SAFETY: Variant verified via `r#type == INPUT_MOUSE`.
        let mi = unsafe { mv[0].Anonymous.mi };
        assert_eq!(mi.dx, 65_535);
        assert_eq!(mi.dy, 0);
        assert!(mi.dwFlags.contains(MOUSEEVENTF_VIRTUALDESK));
    }

    #[test]
    #[ignore = "requires Windows GPU and interactive desktop session"]
    fn send_input_zero_delta_move_succeeds_on_interactive_desktop() {
        let input = make_mouse_input(0, 0, 0, MOUSEEVENTF_MOVE);
        // SAFETY: Single valid zero-delta relative mouse move does not move the cursor.
        let sent = unsafe { SendInput(&[input], size_of::<INPUT>() as i32) };
        // SAFETY: Reads last error code immediately after `SendInput`.
        let err = unsafe { GetLastError() };
        assert_eq!(sent, 1, "SendInput failed with last error {err:?}");
    }
}
