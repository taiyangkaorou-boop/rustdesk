//! Windows Service Control Manager (SCM) installation and Session 0 worker supervision.

use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::Security::{
    DuplicateTokenEx, SecurityIdentification, SetTokenInformation, TOKEN_ALL_ACCESS,
    TOKEN_ASSIGN_PRIMARY, TOKEN_DUPLICATE, TOKEN_QUERY, TokenPrimary, TokenSessionId,
};
use windows::Win32::System::RemoteDesktop::WTSGetActiveConsoleSessionId;
use windows::Win32::System::Services::{
    CloseServiceHandle, CreateServiceW, DeleteService, OpenSCManagerW, OpenServiceW,
    RegisterServiceCtrlHandlerExW, SC_MANAGER_CREATE_SERVICE, SERVICE_AUTO_START,
    SERVICE_CONTROL_SESSIONCHANGE, SERVICE_CONTROL_SHUTDOWN, SERVICE_CONTROL_STOP,
    SERVICE_ERROR_NORMAL, SERVICE_RUNNING, SERVICE_START_PENDING, SERVICE_STATUS,
    SERVICE_STATUS_HANDLE, SERVICE_STOPPED, SERVICE_TABLE_ENTRYW, SERVICE_WIN32_OWN_PROCESS,
    SetServiceStatus, StartServiceCtrlDispatcherW,
};
use windows::Win32::System::Threading::{
    CREATE_NO_WINDOW, CreateProcessAsUserW, GetCurrentProcess, OpenProcessToken,
    PROCESS_INFORMATION, STARTUPINFOW, TerminateProcess, WaitForSingleObject,
};
use windows_core::{PCWSTR, PWSTR};

use crate::cli::HostOptions;
use crate::service::supervisor::{ServiceSupervisorState, SupervisorAction};

/// SCM service name used for install/uninstall/dispatch.
pub const SERVICE_NAME: &str = "RustDeskNextHost";

static SERVICE_STOP: AtomicBool = AtomicBool::new(false);
static SESSION_CHANGED: AtomicBool = AtomicBool::new(false);

fn to_wide(s: &str) -> Vec<u16> {
    OsStr::new(s)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

/// Installs `host.exe` as an auto-start Windows Service running in Session 0.
///
/// # Errors
/// Returns an error if administrator privileges are missing or SCM calls fail.
pub fn install_service(extra_args: &[String]) -> Result<()> {
    let exe = std::env::current_exe().context("resolve current executable path")?;
    let mut cmd = format!("\"{}\" --service", exe.display());
    for arg in extra_args {
        cmd.push(' ');
        cmd.push_str(arg);
    }
    let wide_cmd = to_wide(&cmd);
    let wide_name = to_wide(SERVICE_NAME);
    let wide_display = to_wide("RustDesk Next Low-Latency Host");

    // SAFETY: Opens the local SCM database to create the host service entry.
    let scm = unsafe { OpenSCManagerW(PCWSTR::null(), PCWSTR::null(), SC_MANAGER_CREATE_SERVICE) }
        .context("OpenSCManagerW failed (run as Administrator)")?;
    // SAFETY: Registers the Windows service with validated null-terminated UTF-16 strings.
    let service = unsafe {
        CreateServiceW(
            scm,
            PCWSTR(wide_name.as_ptr()),
            PCWSTR(wide_display.as_ptr()),
            0x000F_01FF,
            SERVICE_WIN32_OWN_PROCESS,
            SERVICE_AUTO_START,
            SERVICE_ERROR_NORMAL,
            PCWSTR(wide_cmd.as_ptr()),
            PCWSTR::null(),
            None,
            PCWSTR::null(),
            PCWSTR::null(),
            PCWSTR::null(),
        )
    };
    let res = match service {
        Ok(svc) => {
            // SAFETY: Closes created service handle.
            let _ = unsafe { CloseServiceHandle(svc) };
            Ok(())
        }
        Err(err) => Err(anyhow::anyhow!("CreateServiceW failed: {err}")),
    };
    // SAFETY: Closes SCM handle.
    let _ = unsafe { CloseServiceHandle(scm) };
    res
}

/// Removes the installed Windows Service from SCM.
///
/// # Errors
/// Returns an error if administrator privileges are missing or SCM calls fail.
pub fn uninstall_service() -> Result<()> {
    let wide_name = to_wide(SERVICE_NAME);
    // SAFETY: Opens the local SCM database with delete permission.
    let scm = unsafe { OpenSCManagerW(PCWSTR::null(), PCWSTR::null(), SC_MANAGER_CREATE_SERVICE) }
        .context("OpenSCManagerW failed (run as Administrator)")?;
    // SAFETY: Opens existing service handle by name.
    let svc = unsafe { OpenServiceW(scm, PCWSTR(wide_name.as_ptr()), 0x0001_0000) }
        .context("OpenServiceW failed")?;
    // SAFETY: Marks the service for deletion in SCM.
    let del = unsafe { DeleteService(svc) }.context("DeleteService failed");
    // SAFETY: Releases both SCM handles.
    unsafe {
        let _ = CloseServiceHandle(svc);
        let _ = CloseServiceHandle(scm);
    }
    del
}

/// Enters the Windows SCM service dispatcher loop.
///
/// # Errors
/// Returns an error if not invoked by the Windows Service Control Manager.
pub fn run_service_dispatcher(_options: HostOptions) -> Result<()> {
    let mut name = to_wide(SERVICE_NAME);
    let table = [
        SERVICE_TABLE_ENTRYW {
            lpServiceName: PWSTR(name.as_mut_ptr()),
            lpServiceProc: Some(service_main),
        },
        SERVICE_TABLE_ENTRYW::default(),
    ];
    // SAFETY: `table` is null-terminated and lives until `StartServiceCtrlDispatcherW` returns.
    unsafe { StartServiceCtrlDispatcherW(table.as_ptr()) }
        .context("StartServiceCtrlDispatcherW failed (must be launched by Windows SCM)")
}

unsafe extern "system" fn service_ctrl_handler(
    ctrl: u32,
    _event_type: u32,
    _event_data: *mut std::ffi::c_void,
    _context: *mut std::ffi::c_void,
) -> u32 {
    match ctrl {
        SERVICE_CONTROL_STOP | SERVICE_CONTROL_SHUTDOWN => {
            SERVICE_STOP.store(true, Ordering::Release);
            0
        }
        SERVICE_CONTROL_SESSIONCHANGE => {
            SESSION_CHANGED.store(true, Ordering::Release);
            0
        }
        _ => 0,
    }
}

unsafe extern "system" fn service_main(_argc: u32, _argv: *mut PWSTR) {
    let name = to_wide(SERVICE_NAME);
    // SAFETY: Registers control handler with SCM for this service name.
    let Ok(status_handle) = (unsafe {
        RegisterServiceCtrlHandlerExW(
            PCWSTR(name.as_ptr()),
            Some(service_ctrl_handler),
            Some(ptr::null()),
        )
    }) else {
        return;
    };
    report_status(status_handle, SERVICE_START_PENDING);
    report_status(status_handle, SERVICE_RUNNING);

    let mut supervisor = ServiceSupervisorState::new();
    let mut worker: Option<HANDLE> = None;

    while !SERVICE_STOP.load(Ordering::Acquire) {
        // SAFETY: Queries the active Windows console session ID.
        let session_id = unsafe { WTSGetActiveConsoleSessionId() };
        if SESSION_CHANGED.swap(false, Ordering::AcqRel) || worker.is_none() {
            match supervisor.on_console_session_changed(session_id) {
                SupervisorAction::SpawnWorker { session_id } => {
                    worker = spawn_worker_in_session(session_id).ok();
                }
                SupervisorAction::RestartWorker { new_session_id, .. } => {
                    terminate_worker(&mut worker);
                    worker = spawn_worker_in_session(new_session_id).ok();
                }
                SupervisorAction::StopWorker => terminate_worker(&mut worker),
                SupervisorAction::KeepRunning => {}
            }
        }
        if let Some(handle) = worker {
            // SAFETY: Polls worker exit state without blocking SCM responsiveness.
            let wait = unsafe { WaitForSingleObject(handle, 0) };
            if wait.0 == 0 {
                // SAFETY: Releases finished process handle.
                let _ = unsafe { CloseHandle(handle) };
                worker = None;
                let (action, backoff_ms) = supervisor.on_worker_exited(session_id);
                if matches!(action, SupervisorAction::SpawnWorker { .. }) {
                    std::thread::sleep(Duration::from_millis(backoff_ms));
                }
            }
        }
        std::thread::sleep(Duration::from_millis(250));
    }

    let _ = supervisor.on_stop_requested();
    terminate_worker(&mut worker);
    report_status(status_handle, SERVICE_STOPPED);
}

fn report_status(
    handle: SERVICE_STATUS_HANDLE,
    state: windows::Win32::System::Services::SERVICE_STATUS_CURRENT_STATE,
) {
    let status = SERVICE_STATUS {
        dwServiceType: SERVICE_WIN32_OWN_PROCESS,
        dwCurrentState: state,
        dwControlsAccepted: if state == SERVICE_RUNNING {
            0x0000_0005 | 0x0000_0080
        } else {
            0
        },
        ..Default::default()
    };
    // SAFETY: Reports service state to SCM using the registered handle.
    let _ = unsafe { SetServiceStatus(handle, &status) };
}

fn terminate_worker(worker: &mut Option<HANDLE>) {
    if let Some(handle) = worker.take() {
        // SAFETY: Requests termination and closes the owned process handle.
        unsafe {
            let _ = TerminateProcess(handle, 0);
            let _ = CloseHandle(handle);
        }
    }
}

fn spawn_worker_in_session(session_id: u32) -> Result<HANDLE> {
    let mut self_token = HANDLE::default();
    // SAFETY: Opens the SYSTEM service process token to duplicate into the target console session.
    unsafe {
        OpenProcessToken(
            GetCurrentProcess(),
            TOKEN_DUPLICATE | TOKEN_QUERY | TOKEN_ASSIGN_PRIMARY,
            &mut self_token,
        )
    }
    .context("OpenProcessToken failed")?;

    let mut dup_token = HANDLE::default();
    // SAFETY: Duplicates the primary token for `CreateProcessAsUserW`.
    let dup_res = unsafe {
        DuplicateTokenEx(
            self_token,
            TOKEN_ALL_ACCESS,
            None,
            SecurityIdentification,
            TokenPrimary,
            &mut dup_token,
        )
    };
    // SAFETY: Closes original process token handle.
    let _ = unsafe { CloseHandle(self_token) };
    dup_res.context("DuplicateTokenEx failed")?;

    // SAFETY: Retargets the duplicated token to the active console session ID.
    let set_res = unsafe {
        SetTokenInformation(
            dup_token,
            TokenSessionId,
            std::ptr::from_ref(&session_id).cast(),
            std::mem::size_of::<u32>() as u32,
        )
    };
    if let Err(err) = set_res {
        // SAFETY: Releases duplicated token on error.
        let _ = unsafe { CloseHandle(dup_token) };
        bail!("SetTokenInformation(TokenSessionId) failed: {err}");
    }

    let exe = std::env::current_exe().context("resolve host.exe path")?;
    let mut cmd = to_wide(&format!(
        "\"{}\" --session-worker --bind 0.0.0.0:9443",
        exe.display()
    ));
    let mut desktop = to_wide("winsta0\\default");
    let si = STARTUPINFOW {
        cb: std::mem::size_of::<STARTUPINFOW>() as u32,
        lpDesktop: PWSTR(desktop.as_mut_ptr()),
        ..Default::default()
    };
    let mut pi = PROCESS_INFORMATION::default();
    // SAFETY: Launches worker process in the active console session using the retargeted token.
    let launch_res = unsafe {
        CreateProcessAsUserW(
            Some(dup_token),
            PCWSTR::null(),
            Some(PWSTR(cmd.as_mut_ptr())),
            None,
            None,
            false,
            CREATE_NO_WINDOW,
            None,
            PCWSTR::null(),
            &si,
            &mut pi,
        )
    };
    // SAFETY: Releases duplicated token and thread handle.
    unsafe {
        let _ = CloseHandle(dup_token);
        if !pi.hThread.is_invalid() {
            let _ = CloseHandle(pi.hThread);
        }
    }
    launch_res.context("CreateProcessAsUserW failed")?;
    Ok(pi.hProcess)
}
