//! DPI-independent coordinate mapping and remote input injection abstractions.
//!
//! Exposes pure coordinate normalization, held-key tracking for stuck-modifier safety, and
//! Windows `SendInput` + hardware ScanCode injection.
//!
//! # Examples
//! ```
//! use input::{
//!     ClientViewport, ViewportRect, VirtualDesktopRect,
//!     map_norm_to_virtual_desktop_abs, normalize_client_coords,
//! };
//!
//! let vp = ClientViewport { x: 0.0, y: 0.0, width: 1000.0, height: 500.0 };
//! let (x_norm, y_norm) = normalize_client_coords(500.0, 250.0, vp)?;
//! let monitor = ViewportRect { left: 0, top: 0, width: 1920, height: 1080 };
//! let desktop = VirtualDesktopRect { left: 0, top: 0, width: 1920, height: 1080 };
//! let (abs_x, abs_y) = map_norm_to_virtual_desktop_abs(x_norm, y_norm, monitor, desktop)?;
//! assert!((abs_x - 32_768).abs() <= 40);
//! assert!((abs_y - 32_768).abs() <= 60);
//! # Ok::<(), input::InputError>(())
//! ```

mod error;
mod mapping;
mod tracker;
#[cfg(target_os = "windows")]
mod win32;

pub use error::InputError;
pub use mapping::{
    ClientViewport, VirtualDesktopRect, map_norm_to_monitor_pixel, map_norm_to_virtual_desktop_abs,
    normalize_client_coords, split_windows_scancode,
};
use protocol::InputEvent;
pub use tracker::{HeldKey, InputStateTracker};
#[cfg(target_os = "windows")]
pub use win32::Win32InputInjector;

/// Physical-pixel rectangle describing a target monitor or video viewport.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ViewportRect {
    /// Left coordinate in virtual-desktop pixels.
    pub left: i32,
    /// Top coordinate in virtual-desktop pixels.
    pub top: i32,
    /// Width in physical pixels.
    pub width: u32,
    /// Height in physical pixels.
    pub height: u32,
}

impl ViewportRect {
    /// Returns `true` when both width and height are non-zero.
    #[must_use]
    pub const fn is_valid(&self) -> bool {
        self.width > 0 && self.height > 0
    }
}

/// Boundary trait for injecting normalized mouse and scan-code keyboard events.
pub trait InputInjector {
    /// Injects a single remote input event.
    ///
    /// # Errors
    /// Returns [`InputError`] if the viewport is invalid or the platform API rejects the event.
    fn inject(&mut self, event: InputEvent) -> Result<(), InputError>;

    /// Releases all currently pressed keys and mouse buttons to prevent stuck modifiers.
    ///
    /// # Errors
    /// Returns [`InputError`] if releasing held inputs fails.
    fn release_all(&mut self) -> Result<(), InputError>;
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;

    #[derive(Default)]
    struct MockInputInjector {
        pressed_keys: BTreeSet<u16>,
    }

    impl InputInjector for MockInputInjector {
        fn inject(&mut self, event: InputEvent) -> Result<(), InputError> {
            if let InputEvent::Keyboard {
                scancode, pressed, ..
            } = event
            {
                if pressed {
                    self.pressed_keys.insert(scancode);
                } else {
                    self.pressed_keys.remove(&scancode);
                }
            }
            Ok(())
        }

        fn release_all(&mut self) -> Result<(), InputError> {
            self.pressed_keys.clear();
            Ok(())
        }
    }

    #[test]
    fn mock_input_injector_releases_all_pressed_keys() {
        let mut injector = MockInputInjector::default();
        injector
            .inject(InputEvent::Keyboard {
                scancode: 0x1D,
                extended: false,
                pressed: true,
            })
            .unwrap();
        assert_eq!(injector.pressed_keys.len(), 1);
        injector.release_all().unwrap();
        assert!(injector.pressed_keys.is_empty());
    }
}
