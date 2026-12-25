//! Verifies that embedded HLSL NV12 and cursor overlay shaders compile cleanly via `D3DCompile`.

#[cfg(target_os = "windows")]
#[test]
fn nv12_hlsl_shaders_compile_successfully() {
    render::verify_nv12_shaders_compile().expect("NV12 HLSL shaders should compile");
    render::verify_cursor_shaders_compile().expect("cursor HLSL shaders should compile");
}
