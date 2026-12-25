//! Windows Service Session 0 supervisor, SCM installer, and active-desktop switching.

#[cfg(target_os = "windows")]
pub mod desktop;
pub mod supervisor;
#[cfg(target_os = "windows")]
pub mod win32_scm;
