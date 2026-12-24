//! `winit` STA UI event loop driving [`D3d11Renderer`] from a capacity-1 [`LatestSlot`].

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use protocol::{LatencyWindow, LatestSlot};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use windows::Win32::Foundation::{HWND, RPC_E_CHANGED_MODE};
use windows::Win32::Graphics::Direct3D11::{ID3D11Device, ID3D11Texture2D};
use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize};
use winit::application::ApplicationHandler;
use winit::dpi::LogicalSize;
use winit::event::WindowEvent;
use winit::event_loop::{ActiveEventLoop, EventLoop, EventLoopProxy};
use winit::window::{Window, WindowId};

use crate::win32::D3d11Renderer;
use crate::{RenderConfig, RenderError, RenderFrame, VideoRenderer};

/// Configuration for creating the render window.
#[derive(Debug, Clone)]
pub struct RenderWindowConfig {
    /// Window title shown in the Windows title bar.
    pub title: String,
    /// Initial D3D11 renderer configuration.
    pub render: RenderConfig,
}

/// Cloneable handle used by the decoder thread to wake the UI thread on new frames.
#[derive(Clone)]
pub struct RenderWindowHandle {
    proxy: EventLoopProxy<()>,
}

impl RenderWindowHandle {
    /// Signals the UI thread that a new decoded frame is available in the `LatestSlot`.
    pub fn request_redraw(&self) {
        let _ = self.proxy.send_event(());
    }
}

struct ComStaGuard {
    should_uninit: bool,
}

impl ComStaGuard {
    fn new() -> Result<Self, RenderError> {
        // SAFETY: Initializes the UI thread COM apartment as STA.
        let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
        if hr.is_ok() {
            Ok(Self {
                should_uninit: true,
            })
        } else if hr == RPC_E_CHANGED_MODE {
            Ok(Self {
                should_uninit: false,
            })
        } else {
            Err(RenderError::Platform {
                code: hr.0,
                context: "CoInitializeEx(COINIT_APARTMENTTHREADED)",
            })
        }
    }
}

impl Drop for ComStaGuard {
    fn drop(&mut self) {
        if self.should_uninit {
            // SAFETY: Matches the successful `CoInitializeEx` call above.
            unsafe { CoUninitialize() };
        }
    }
}

struct RenderApp<T, F> {
    device: ID3D11Device,
    config: RenderWindowConfig,
    frame_slot: Arc<LatestSlot<RenderFrame<T>>>,
    shutdown: Arc<AtomicBool>,
    proxy: EventLoopProxy<()>,
    on_ready: Option<F>,
    window: Option<Window>,
    renderer: Option<D3d11Renderer>,
    e2e_window: LatencyWindow<120>,
    encode_window: LatencyWindow<120>,
    decode_window: LatencyWindow<120>,
    render_window: LatencyWindow<120>,
    last_report: Instant,
    init_error: Option<RenderError>,
}

impl<T, F> RenderApp<T, F>
where
    T: AsRef<ID3D11Texture2D> + Send + 'static,
    F: FnOnce(RenderWindowHandle) + 'static,
{
    fn present_latest(&mut self) {
        let Some(frame) = self.frame_slot.try_take() else {
            return;
        };
        let Some(renderer) = self.renderer.as_mut() else {
            return;
        };
        let render_frame = RenderFrame {
            frame_id: frame.frame_id,
            subresource_index: frame.subresource_index,
            color_space: frame.color_space,
            timings: frame.timings,
            texture: frame.texture.as_ref().clone(),
        };
        match renderer.render_frame(&render_frame) {
            Ok(stats) => {
                let mut timings = frame.timings;
                timings.present_ts_us = stats.present_ts_us;
                self.record_timings(&timings);
            }
            Err(RenderError::DeviceLost) => {
                tracing::error!("D3D11 device lost during render; requesting shutdown");
                self.shutdown.store(true, Ordering::Release);
            }
            Err(err) => {
                tracing::warn!(error = %err, "render_frame failed");
            }
        }
    }

    fn record_timings(&mut self, timings: &protocol::FrameTimings) {
        if let Some(v) = timings.encode_us() {
            self.encode_window.record(v);
        }
        if let Some(v) = timings.decode_us() {
            self.decode_window.record(v);
        }
        if let Some(v) = timings.render_us() {
            self.render_window.record(v);
        }
        if let Some(v) = timings.end_to_end_us() {
            self.e2e_window.record(v);
        }
        if self.last_report.elapsed() >= Duration::from_secs(2) {
            self.last_report = Instant::now();
            if let Some(e2e) = self.e2e_window.summary() {
                let enc = self.encode_window.summary().unwrap_or_default();
                let dec = self.decode_window.summary().unwrap_or_default();
                let ren = self.render_window.summary().unwrap_or_default();
                tracing::info!(
                    samples = e2e.count,
                    e2e_p50_us = e2e.p50_us,
                    e2e_p95_us = e2e.p95_us,
                    e2e_p99_us = e2e.p99_us,
                    enc_p50_us = enc.p50_us,
                    dec_p50_us = dec.p50_us,
                    ren_p50_us = ren.p50_us,
                    "loopback frame latency summary"
                );
            }
        }
    }
}

impl<T, F> ApplicationHandler<()> for RenderApp<T, F>
where
    T: AsRef<ID3D11Texture2D> + Send + 'static,
    F: FnOnce(RenderWindowHandle) + 'static,
{
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.window.is_some() {
            return;
        }
        let attrs = Window::default_attributes()
            .with_title(self.config.title.clone())
            .with_inner_size(LogicalSize::new(
                self.config.render.width.min(1280),
                self.config.render.height.min(720),
            ));
        let window = match event_loop.create_window(attrs) {
            Ok(w) => w,
            Err(err) => {
                tracing::error!(error = %err, "failed to create winit window");
                self.init_error = Some(RenderError::Platform {
                    code: -1,
                    context: "winit create_window",
                });
                event_loop.exit();
                return;
            }
        };
        let hwnd = match extract_hwnd(&window) {
            Ok(h) => h,
            Err(err) => {
                self.init_error = Some(err);
                event_loop.exit();
                return;
            }
        };
        let size = window.inner_size();
        let mut render_cfg = self.config.render;
        render_cfg.width = size.width.max(1);
        render_cfg.height = size.height.max(1);

        match D3d11Renderer::new(self.device.clone(), hwnd, render_cfg) {
            Ok(renderer) => {
                self.renderer = Some(renderer);
                self.window = Some(window);
                if let Some(callback) = self.on_ready.take() {
                    callback(RenderWindowHandle {
                        proxy: self.proxy.clone(),
                    });
                }
            }
            Err(err) => {
                self.init_error = Some(err);
                event_loop.exit();
            }
        }
    }

    fn user_event(&mut self, event_loop: &ActiveEventLoop, _event: ()) {
        if self.shutdown.load(Ordering::Acquire) {
            event_loop.exit();
            return;
        }
        if let Some(window) = &self.window {
            window.request_redraw();
        }
    }

    fn window_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        _window_id: WindowId,
        event: WindowEvent,
    ) {
        match event {
            WindowEvent::CloseRequested => {
                self.shutdown.store(true, Ordering::Release);
                self.frame_slot.close();
                event_loop.exit();
            }
            WindowEvent::Resized(size) => {
                if size.width > 0
                    && size.height > 0
                    && let Some(renderer) = self.renderer.as_mut()
                {
                    let _ = renderer.resize(size.width, size.height);
                }
            }
            WindowEvent::RedrawRequested => {
                self.present_latest();
                if self.shutdown.load(Ordering::Acquire) {
                    event_loop.exit();
                }
            }
            _ => {}
        }
    }
}

/// Runs the STA `winit` render window event loop until closed or shutdown is requested.
///
/// # Errors
/// Returns [`RenderError`] if COM initialization, window creation, or swap-chain setup fails.
pub fn run_render_window<T, F>(
    device: ID3D11Device,
    config: RenderWindowConfig,
    frame_slot: Arc<LatestSlot<RenderFrame<T>>>,
    shutdown: Arc<AtomicBool>,
    on_ready: F,
) -> Result<(), RenderError>
where
    T: AsRef<ID3D11Texture2D> + Send + 'static,
    F: FnOnce(RenderWindowHandle) + 'static,
{
    let _com = ComStaGuard::new()?;
    let event_loop =
        EventLoop::<()>::with_user_event()
            .build()
            .map_err(|_| RenderError::Platform {
                code: -1,
                context: "winit EventLoop::build",
            })?;
    let proxy = event_loop.create_proxy();
    let mut app = RenderApp {
        device,
        config,
        frame_slot,
        shutdown,
        proxy,
        on_ready: Some(on_ready),
        window: None,
        renderer: None,
        e2e_window: LatencyWindow::new(),
        encode_window: LatencyWindow::new(),
        decode_window: LatencyWindow::new(),
        render_window: LatencyWindow::new(),
        last_report: Instant::now(),
        init_error: None,
    };
    let _ = event_loop.run_app(&mut app);
    if let Some(err) = app.init_error {
        return Err(err);
    }
    Ok(())
}

fn extract_hwnd(window: &Window) -> Result<HWND, RenderError> {
    let handle = window.window_handle().map_err(|_| RenderError::Platform {
        code: -1,
        context: "HasWindowHandle::window_handle",
    })?;
    match handle.as_raw() {
        RawWindowHandle::Win32(win32) => Ok(HWND(win32.hwnd.get() as *mut std::ffi::c_void)),
        _ => Err(RenderError::Platform {
            code: -1,
            context: "expected Win32 HWND window handle",
        }),
    }
}
