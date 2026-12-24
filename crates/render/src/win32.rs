//! Windows D3D11 Flip-Model renderer, HLSL dual-plane NV12 shader, and `winit` window loop.

mod renderer;
mod shader;
mod window;

pub use renderer::D3d11Renderer;
pub use shader::verify_nv12_shaders_compile;
pub use window::{RenderWindowConfig, RenderWindowHandle, run_render_window};
