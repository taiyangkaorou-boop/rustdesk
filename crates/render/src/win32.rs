//! Windows D3D11 Flip-Model renderer, HLSL dual-plane NV12 shader, cursor overlay, and `winit`.

mod cursor_overlay;
mod renderer;
mod shader;
mod window;

pub use renderer::D3d11Renderer;
pub use shader::{verify_cursor_shaders_compile, verify_nv12_shaders_compile};
pub use window::{
    RenderWindowConfig, RenderWindowHandle, RenderWindowHooks, run_render_window,
    run_render_window_with_input,
};
