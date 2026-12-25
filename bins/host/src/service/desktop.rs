//! Active input-desktop attachment keeping capture and input alive across UAC and lock screens.

use windows::Win32::System::StationsAndDesktops::{
    CloseDesktop, DESKTOP_ACCESS_FLAGS, DESKTOP_CONTROL_FLAGS, DESKTOP_CREATEWINDOW,
    DESKTOP_ENUMERATE, DESKTOP_HOOKCONTROL, DESKTOP_READOBJECTS, DESKTOP_SWITCHDESKTOP,
    DESKTOP_WRITEOBJECTS, OpenInputDesktop, SetThreadDesktop,
};

/// Attaches the calling thread to the currently active Windows input desktop (Default, Winlogon,
/// or UAC secure desktop).
///
/// Returns `true` when the thread successfully attached to the active desktop.
pub fn attach_thread_to_active_input_desktop() -> bool {
    let access = DESKTOP_READOBJECTS.0
        | DESKTOP_WRITEOBJECTS.0
        | DESKTOP_CREATEWINDOW.0
        | DESKTOP_ENUMERATE.0
        | DESKTOP_HOOKCONTROL.0
        | DESKTOP_SWITCHDESKTOP.0;
    // SAFETY: Opens the active input desktop handle; falls back to minimal read/write access for
    // standard-user sessions and always closes the handle before returning.
    let Ok(desk) = (unsafe {
        OpenInputDesktop(
            DESKTOP_CONTROL_FLAGS(0),
            false,
            DESKTOP_ACCESS_FLAGS(access),
        )
        .or_else(|_| {
            OpenInputDesktop(
                DESKTOP_CONTROL_FLAGS(0),
                false,
                DESKTOP_ACCESS_FLAGS(DESKTOP_READOBJECTS.0 | DESKTOP_WRITEOBJECTS.0),
            )
        })
    }) else {
        return false;
    };
    // SAFETY: Switches the calling thread's desktop (succeeds when thread has no windows/hooks).
    let ok = unsafe { SetThreadDesktop(desk) }.is_ok();
    // SAFETY: Releases the desktop handle obtained from `OpenInputDesktop`.
    let _ = unsafe { CloseDesktop(desk) };
    ok
}
