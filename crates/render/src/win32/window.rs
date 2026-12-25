//! `winit` STA UI event loop driving [`D3d11Renderer`] from a capacity-1 [`LatestSlot`].

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use protocol::{CursorPosition, CursorShape, InputEvent, LatencyWindow, LatestSlot, MouseButton};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use windows::Win32::Foundation::{HWND, RPC_E_CHANGED_MODE};
use windows::Win32::Graphics::Direct3D11::{ID3D11Device, ID3D11Texture2D};
use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize};
use winit::application::ApplicationHandler;
use winit::dpi::LogicalSize;
use winit::event::{ElementState, MouseButton as WinitMouseButton, MouseScrollDelta, WindowEvent};
use winit::event_loop::{ActiveEventLoop, EventLoop, EventLoopProxy};
use winit::platform::scancode::PhysicalKeyExtScancode;
use winit::window::{Window, WindowId};

use crate::input_bridge::{
    MouseMoveCoalescer, keyboard_event_from_scancode, normalize_window_point,
    scale_line_wheel_delta, scale_pixel_wheel_delta,
};
use crate::layout::compute_letterbox_viewport;
use crate::win32::D3d11Renderer;
use crate::{RenderConfig, RenderError, RenderFrame, VideoRenderer};

/// Configuration for creating the render window.
#[derive(Debug, Clone)]
pub struct RenderWindowConfig {
    /// Window title shown in the Windows title bar.
    pub title: String,
    /// Initial D3D11 renderer configuration.
    pub render: RenderConfig,
    /// Hide the local OS pointer when rendering the remote cursor overlay independently.
    pub hide_local_cursor: bool,
}

/// Cross-thread command delivered to the STA `winit` event loop.
#[derive(Debug, Clone)]
enum WindowCommand {
    Redraw,
    CursorPosition(CursorPosition),
    CursorShape(CursorShape),
    RemoteFrameSize { width: u32, height: u32 },
}

/// Cloneable handle used by worker threads to wake or update the render window.
#[derive(Clone)]
pub struct RenderWindowHandle {
    proxy: EventLoopProxy<WindowCommand>,
}

impl RenderWindowHandle {
    /// Signals the UI thread that a new decoded frame is available in the `LatestSlot`.
    pub fn request_redraw(&self) {
        let _ = self.proxy.send_event(WindowCommand::Redraw);
    }

    /// Updates the remote cursor position without triggering desktop frame re-encoding.
    pub fn update_cursor_position(&self, pos: CursorPosition) {
        let _ = self.proxy.send_event(WindowCommand::CursorPosition(pos));
    }

    /// Uploads a deduplicated cursor shape bitmap into the renderer's cache.
    pub fn update_cursor_shape(&self, shape: CursorShape) {
        let _ = self.proxy.send_event(WindowCommand::CursorShape(shape));
    }

    /// Updates the remote video dimensions used for letterbox input coordinate normalization.
    pub fn set_remote_frame_size(&self, width: u32, height: u32) {
        let _ = self
            .proxy
            .send_event(WindowCommand::RemoteFrameSize { width, height });
    }
}

/// Lifecycle and input callbacks passed to [`run_render_window_with_input`].
pub struct RenderWindowHooks<F, I> {
    /// Invoked once the window and D3D11 renderer are ready.
    pub on_ready: F,
    /// Invoked synchronously on the UI thread for captured mouse and keyboard events.
    pub on_input: I,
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

struct RenderApp<T, F, I> {
    device: ID3D11Device,
    config: RenderWindowConfig,
    frame_slot: Arc<LatestSlot<RenderFrame<T>>>,
    shutdown: Arc<AtomicBool>,
    proxy: EventLoopProxy<WindowCommand>,
    on_ready: Option<F>,
    on_input: I,
    window: Option<Window>,
    renderer: Option<D3d11Renderer>,
    surface_size: (u32, u32),
    remote_size: (u32, u32),
    mouse_coalescer: MouseMoveCoalescer,
    local_cursor_hidden: bool,
    e2e_window: LatencyWindow<120>,
    encode_window: LatencyWindow<120>,
    decode_window: LatencyWindow<120>,
    render_window: LatencyWindow<120>,
    last_report: Instant,
    init_error: Option<RenderError>,
}

impl<T, F, I> RenderApp<T, F, I>
where
    T: AsRef<ID3D11Texture2D> + Send + 'static,
    F: FnOnce(RenderWindowHandle) + 'static,
    I: FnMut(InputEvent) + 'static,
{
    fn present_latest(&mut self) {
        let Some(renderer) = self.renderer.as_mut() else {
            return;
        };
        let Some(frame) = self.frame_slot.try_take() else {
            if let Err(RenderError::DeviceLost) = renderer.present_cursor_only() {
                tracing::error!("D3D11 device lost during cursor redraw; requesting shutdown");
                self.shutdown.store(true, Ordering::Release);
            }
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
                    "frame latency summary"
                );
            }
        }
    }

    fn sync_cursor_visibility(&mut self) {
        let should_hide = self.config.hide_local_cursor
            && self
                .renderer
                .as_ref()
                .is_some_and(D3d11Renderer::is_remote_cursor_visible);
        if should_hide != self.local_cursor_hidden
            && let Some(window) = &self.window
        {
            window.set_cursor_visible(!should_hide);
            self.local_cursor_hidden = should_hide;
        }
    }

    fn forward_input_event(&mut self, event: &WindowEvent) {
        match event {
            WindowEvent::CursorMoved { position, .. } => {
                let vp = compute_letterbox_viewport(
                    self.surface_size.0,
                    self.surface_size.1,
                    self.remote_size.0,
                    self.remote_size.1,
                );
                let (x_norm, y_norm) = normalize_window_point(position.x, position.y, vp);
                if let Some(ev) =
                    self.mouse_coalescer
                        .on_move(x_norm, y_norm, protocol::monotonic_now_us())
                {
                    (self.on_input)(ev);
                }
            }
            WindowEvent::MouseInput { state, button, .. } => {
                if let Some(mv) = self
                    .mouse_coalescer
                    .flush_pending(protocol::monotonic_now_us())
                {
                    (self.on_input)(mv);
                }
                if let Some(mapped) = map_mouse_button(*button) {
                    (self.on_input)(InputEvent::MouseButton {
                        button: mapped,
                        pressed: *state == ElementState::Pressed,
                    });
                }
            }
            WindowEvent::MouseWheel { delta, .. } => {
                if let Some(mv) = self
                    .mouse_coalescer
                    .flush_pending(protocol::monotonic_now_us())
                {
                    (self.on_input)(mv);
                }
                let (delta_x, delta_y) = match delta {
                    MouseScrollDelta::LineDelta(x, y) => {
                        (scale_line_wheel_delta(*x), scale_line_wheel_delta(*y))
                    }
                    MouseScrollDelta::PixelDelta(pos) => (
                        scale_pixel_wheel_delta(pos.x),
                        scale_pixel_wheel_delta(pos.y),
                    ),
                };
                if delta_x != 0 || delta_y != 0 {
                    (self.on_input)(InputEvent::MouseWheel { delta_x, delta_y });
                }
            }
            WindowEvent::KeyboardInput { event: key, .. } => {
                if let Some(raw_sc) = key.physical_key.to_scancode()
                    && let Some(input_ev) =
                        keyboard_event_from_scancode(raw_sc, key.state == ElementState::Pressed)
                {
                    (self.on_input)(input_ev);
                }
            }
            WindowEvent::Focused(false) => {
                (self.on_input)(InputEvent::ReleaseAllInputs);
            }
            _ => {}
        }
    }
}

impl<T, F, I> ApplicationHandler<WindowCommand> for RenderApp<T, F, I>
where
    T: AsRef<ID3D11Texture2D> + Send + 'static,
    F: FnOnce(RenderWindowHandle) + 'static,
    I: FnMut(InputEvent) + 'static,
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
        self.surface_size = (size.width.max(1), size.height.max(1));
        let mut render_cfg = self.config.render;
        render_cfg.width = self.surface_size.0;
        render_cfg.height = self.surface_size.1;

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

    fn user_event(&mut self, event_loop: &ActiveEventLoop, event: WindowCommand) {
        if self.shutdown.load(Ordering::Acquire) {
            event_loop.exit();
            return;
        }
        match event {
            WindowCommand::Redraw => {
                if let Some(window) = &self.window {
                    window.request_redraw();
                }
            }
            WindowCommand::CursorPosition(pos) => {
                if let Some(renderer) = self.renderer.as_mut() {
                    let _ = renderer.update_cursor_position(pos);
                }
                self.sync_cursor_visibility();
                if let Some(window) = &self.window {
                    window.request_redraw();
                }
            }
            WindowCommand::CursorShape(shape) => {
                if let Some(renderer) = self.renderer.as_mut() {
                    let _ = renderer.update_cursor_shape(&shape);
                }
                self.sync_cursor_visibility();
                if let Some(window) = &self.window {
                    window.request_redraw();
                }
            }
            WindowCommand::RemoteFrameSize { width, height } => {
                if width > 0 && height > 0 {
                    self.remote_size = (width, height);
                }
            }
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
                (self.on_input)(InputEvent::ReleaseAllInputs);
                self.shutdown.store(true, Ordering::Release);
                self.frame_slot.close();
                event_loop.exit();
            }
            WindowEvent::Resized(size) => {
                if size.width > 0 && size.height > 0 {
                    self.surface_size = (size.width, size.height);
                    if let Some(renderer) = self.renderer.as_mut() {
                        let _ = renderer.resize(size.width, size.height);
                    }
                    if let Some(window) = &self.window {
                        window.request_redraw();
                    }
                }
            }
            WindowEvent::RedrawRequested => {
                self.present_latest();
                if self.shutdown.load(Ordering::Acquire) {
                    event_loop.exit();
                }
            }
            other => self.forward_input_event(&other),
        }
    }
}

/// Runs the STA `winit` render window event loop with input capture callbacks.
///
/// # Errors
/// Returns [`RenderError`] if COM initialization, window creation, or swap-chain setup fails.
pub fn run_render_window_with_input<T, F, I>(
    device: ID3D11Device,
    config: RenderWindowConfig,
    frame_slot: Arc<LatestSlot<RenderFrame<T>>>,
    shutdown: Arc<AtomicBool>,
    hooks: RenderWindowHooks<F, I>,
) -> Result<(), RenderError>
where
    T: AsRef<ID3D11Texture2D> + Send + 'static,
    F: FnOnce(RenderWindowHandle) + 'static,
    I: FnMut(InputEvent) + 'static,
{
    let _com = ComStaGuard::new()?;
    let event_loop = EventLoop::<WindowCommand>::with_user_event()
        .build()
        .map_err(|_| RenderError::Platform {
            code: -1,
            context: "winit EventLoop::build",
        })?;
    let proxy = event_loop.create_proxy();
    let initial_size = (config.render.width.max(1), config.render.height.max(1));
    let mut app = RenderApp {
        device,
        config,
        frame_slot,
        shutdown,
        proxy,
        on_ready: Some(hooks.on_ready),
        on_input: hooks.on_input,
        window: None,
        renderer: None,
        surface_size: initial_size,
        remote_size: initial_size,
        mouse_coalescer: MouseMoveCoalescer::default(),
        local_cursor_hidden: false,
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
    run_render_window_with_input(
        device,
        config,
        frame_slot,
        shutdown,
        RenderWindowHooks {
            on_ready,
            on_input: |_| {},
        },
    )
}

const fn map_mouse_button(button: WinitMouseButton) -> Option<MouseButton> {
    match button {
        WinitMouseButton::Left => Some(MouseButton::Left),
        WinitMouseButton::Right => Some(MouseButton::Right),
        WinitMouseButton::Middle => Some(MouseButton::Middle),
        WinitMouseButton::Back => Some(MouseButton::X1),
        WinitMouseButton::Forward => Some(MouseButton::X2),
        WinitMouseButton::Other(_) => None,
    }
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
