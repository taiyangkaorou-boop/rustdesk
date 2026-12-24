//! RAII guards for COM MTA initialization and Windows MMCSS real-time thread scheduling.

use windows::Win32::Foundation::{HANDLE, RPC_E_CHANGED_MODE};
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize};
use windows::Win32::System::Threading::{
    AvRevertMmThreadCharacteristics, AvSetMmThreadCharacteristicsW,
};
use windows_core::w;

use crate::CaptureError;

/// Ensures the current worker thread is initialized in COM MTA mode and uninitializes on drop.
pub struct ComMtaGuard {
    should_uninit: bool,
}

impl ComMtaGuard {
    /// Initializes COM with `COINIT_MULTITHREADED`.
    ///
    /// Succeeds without owning uninitialization when the thread is already initialized in
    /// another apartment mode (`RPC_E_CHANGED_MODE`).
    ///
    /// # Errors
    /// Returns [`CaptureError::Platform`] if `CoInitializeEx` fails with an unexpected HRESULT.
    pub fn new() -> Result<Self, CaptureError> {
        // SAFETY: `CoInitializeEx` accepts a null reserved pointer and initializes the calling
        // thread's COM apartment.
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        if hr.is_ok() {
            return Ok(Self {
                should_uninit: true,
            });
        }
        if hr == RPC_E_CHANGED_MODE {
            return Ok(Self {
                should_uninit: false,
            });
        }
        Err(CaptureError::Platform {
            code: hr.0,
            context: "CoInitializeEx(COINIT_MULTITHREADED)",
        })
    }
}

impl Drop for ComMtaGuard {
    fn drop(&mut self) {
        if self.should_uninit {
            // SAFETY: Matches the successful `CoInitializeEx` call performed on this thread.
            unsafe { CoUninitialize() };
        }
    }
}

/// Raises the calling OS thread's scheduling priority using Windows MMCSS and reverts on drop.
pub struct MmcssGuard {
    handle: HANDLE,
}

impl MmcssGuard {
    /// Attempts to join the low-latency `"Pro Audio"` MMCSS task group.
    ///
    /// Returns `None` if MMCSS is unavailable (e.g. restricted sandbox environments).
    #[must_use]
    pub fn register() -> Option<Self> {
        let mut task_index = 0u32;
        // SAFETY: `w!("Pro Audio")` is a static null-terminated UTF-16 string and `task_index`
        // points to valid mutable stack storage for the duration of the call.
        let handle =
            unsafe { AvSetMmThreadCharacteristicsW(w!("Pro Audio"), &mut task_index) }.ok()?;
        Some(Self { handle })
    }
}

impl Drop for MmcssGuard {
    fn drop(&mut self) {
        // SAFETY: `self.handle` was returned by a successful `AvSetMmThreadCharacteristicsW` call
        // and has not been reverted yet.
        let _ = unsafe { AvRevertMmThreadCharacteristics(self.handle) };
    }
}
