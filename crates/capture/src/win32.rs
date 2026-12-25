//! Windows DXGI Desktop Duplication backend isolated from platform-neutral traits.

mod com;
mod duplicator;

pub use com::{ComMtaGuard, MmcssGuard};
pub use duplicator::{DxgiCapturer, DxgiCapturerConfig, enumerate_outputs};
