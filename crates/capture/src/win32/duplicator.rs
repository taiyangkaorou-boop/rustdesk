//! DXGI Desktop Duplication capturer with GPU-only texture pooling and independent cursor.

use std::mem::size_of;

use bytes::Bytes;
use protocol::{
    CursorPosition, CursorShape, CursorShapeDescriptor, compute_cursor_shape_hash, monotonic_now_us,
};
use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_TEXTURE2D_DESC,
    D3D11_USAGE_DEFAULT, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::{
    DXGI_ERROR_ACCESS_LOST, DXGI_ERROR_DEVICE_REMOVED, DXGI_ERROR_DEVICE_RESET,
    DXGI_ERROR_MORE_DATA, DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO, DXGI_OUTDUPL_MOVE_RECT,
    DXGI_OUTDUPL_POINTER_SHAPE_INFO, IDXGIAdapter1, IDXGIDevice, IDXGIOutput1,
    IDXGIOutputDuplication, IDXGIResource,
};
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
use windows_core::{HRESULT, Interface};

use crate::cursor_math::{map_dxgi_pointer_type, normalize_cursor_coord};
use crate::{
    CaptureError, CaptureEvent, CapturedFrame, CursorUpdate, DirtyRect, MonitorOutput, OutputInfo,
    ScreenCapturer,
};

/// Configuration for [`DxgiCapturer`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DxgiCapturerConfig {
    /// Zero-based DXGI output index to duplicate.
    pub output_index: u32,
    /// Number of reusable GPU textures in the capture ring (minimum 2).
    pub pool_size: usize,
}

impl Default for DxgiCapturerConfig {
    fn default() -> Self {
        Self {
            output_index: 0,
            pool_size: 3,
        }
    }
}

struct AcquiredFrameGuard {
    duplication: IDXGIOutputDuplication,
}

impl Drop for AcquiredFrameGuard {
    fn drop(&mut self) {
        // SAFETY: Constructed only after a successful `AcquireNextFrame` on `self.duplication`.
        let _ = unsafe { self.duplication.ReleaseFrame() };
    }
}

/// GPU-only DXGI Desktop Duplication capturer sharing the caller's `ID3D11Device`.
pub struct DxgiCapturer {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    config: DxgiCapturerConfig,
    duplication: IDXGIOutputDuplication,
    output_info: OutputInfo,
    desktop_origin: (i32, i32),
    pool: Vec<ID3D11Texture2D>,
    next_pool_idx: usize,
    dirty_rects_buf: Vec<RECT>,
    move_rects_buf: Vec<DXGI_OUTDUPL_MOVE_RECT>,
    pointer_shape_buf: Vec<u8>,
    last_cursor_hash: Option<u64>,
}

impl DxgiCapturer {
    /// Creates a new DXGI capturer bound to the shared `ID3D11Device`.
    ///
    /// # Errors
    /// Returns [`CaptureError`] if the output cannot be duplicated or textures cannot be allocated.
    pub fn new(device: ID3D11Device, config: DxgiCapturerConfig) -> Result<Self, CaptureError> {
        let context = get_immediate_context(&device)?;
        let (duplication, output_info, desktop_origin) =
            create_duplication(&device, config.output_index)?;
        let pool_size = config.pool_size.max(2);
        let pool = create_texture_pool(&device, output_info.width, output_info.height, pool_size)?;

        Ok(Self {
            device,
            context,
            config: DxgiCapturerConfig {
                output_index: config.output_index,
                pool_size,
            },
            duplication,
            output_info,
            desktop_origin,
            pool,
            next_pool_idx: 0,
            dirty_rects_buf: Vec::with_capacity(64),
            move_rects_buf: Vec::with_capacity(16),
            pointer_shape_buf: Vec::with_capacity(16 * 1024),
            last_cursor_hash: None,
        })
    }

    /// Recreates the DXGI output duplication after [`CaptureError::AccessLost`].
    ///
    /// # Errors
    /// Returns [`CaptureError`] if duplication or texture pool recreation fails.
    pub fn recreate(&mut self) -> Result<(), CaptureError> {
        let (duplication, info, origin) =
            create_duplication(&self.device, self.config.output_index)?;
        if info.width != self.output_info.width || info.height != self.output_info.height {
            self.pool =
                create_texture_pool(&self.device, info.width, info.height, self.config.pool_size)?;
            self.next_pool_idx = 0;
        }
        self.duplication = duplication;
        self.output_info = info;
        self.desktop_origin = origin;
        self.last_cursor_hash = None;
        Ok(())
    }

    /// Returns the monitor's `(left, top)` origin in Windows virtual-desktop pixel coordinates.
    #[must_use]
    pub const fn desktop_origin(&self) -> (i32, i32) {
        self.desktop_origin
    }

    /// Switches capture to a different DXGI monitor output index, resizing the texture pool if
    /// needed.
    ///
    /// # Errors
    /// Returns [`CaptureError`] if the requested output cannot be duplicated.
    pub fn switch_output(&mut self, output_index: u32) -> Result<OutputInfo, CaptureError> {
        let (duplication, info, origin) = create_duplication(&self.device, output_index)?;
        if info.width != self.output_info.width || info.height != self.output_info.height {
            self.pool =
                create_texture_pool(&self.device, info.width, info.height, self.config.pool_size)?;
            self.next_pool_idx = 0;
        }
        self.config.output_index = output_index;
        self.duplication = duplication;
        self.output_info = info;
        self.desktop_origin = origin;
        self.last_cursor_hash = None;
        tracing::info!(
            output_index,
            width = info.width,
            height = info.height,
            origin_x = origin.0,
            origin_y = origin.1,
            "switched DXGI capture output"
        );
        Ok(info)
    }

    fn acquire_frame(
        &self,
        timeout_ms: u32,
    ) -> Result<Option<(DXGI_OUTDUPL_FRAME_INFO, IDXGIResource)>, CaptureError> {
        let mut frame_info = DXGI_OUTDUPL_FRAME_INFO::default();
        let mut resource = None;
        // SAFETY: `frame_info` and `resource` are valid writable out-parameters.
        let res = unsafe {
            self.duplication
                .AcquireNextFrame(timeout_ms, &mut frame_info, &mut resource)
        };
        match res {
            Ok(()) => {
                let res_handle = resource.ok_or(CaptureError::Platform {
                    code: -1,
                    context: "AcquireNextFrame returned null resource",
                })?;
                Ok(Some((frame_info, res_handle)))
            }
            Err(err) if err.code() == DXGI_ERROR_WAIT_TIMEOUT => Ok(None),
            Err(err) => Err(map_dxgi_error(err.code(), "AcquireNextFrame")),
        }
    }

    fn read_cursor_update(&mut self, info: &DXGI_OUTDUPL_FRAME_INFO) -> Option<CursorUpdate> {
        if info.LastMouseUpdateTime == 0 && info.PointerShapeBufferSize == 0 {
            return None;
        }
        let shape = if info.PointerShapeBufferSize > 0 {
            self.read_cursor_shape_if_changed(info.PointerShapeBufferSize as usize)
        } else {
            None
        };
        let position = CursorPosition {
            x_norm: normalize_cursor_coord(info.PointerPosition.Position.x, self.output_info.width),
            y_norm: normalize_cursor_coord(
                info.PointerPosition.Position.y,
                self.output_info.height,
            ),
            visible: info.PointerPosition.Visible.as_bool(),
            shape_hash: self.last_cursor_hash.unwrap_or(0),
        };
        Some(CursorUpdate { position, shape })
    }

    fn read_cursor_shape_if_changed(&mut self, required_bytes: usize) -> Option<CursorShape> {
        if self.pointer_shape_buf.len() < required_bytes {
            self.pointer_shape_buf.resize(required_bytes, 0);
        }
        let mut shape_info = DXGI_OUTDUPL_POINTER_SHAPE_INFO::default();
        let mut out_size = 0u32;
        let buf_len = u32::try_from(self.pointer_shape_buf.len()).unwrap_or(u32::MAX);
        // SAFETY: `self.pointer_shape_buf` has at least `buf_len` writable bytes.
        let res = unsafe {
            self.duplication.GetFramePointerShape(
                buf_len,
                self.pointer_shape_buf.as_mut_ptr().cast(),
                &mut out_size,
                &mut shape_info,
            )
        };
        if res.is_err() {
            return None;
        }
        let format = map_dxgi_pointer_type(shape_info.Type)?;
        let bitmap_slice =
            &self.pointer_shape_buf[..usize::min(out_size as usize, self.pointer_shape_buf.len())];
        let descriptor = CursorShapeDescriptor {
            format,
            width: u16::try_from(shape_info.Width).ok()?,
            height: u16::try_from(shape_info.Height).ok()?,
            hotspot_x: u16::try_from(shape_info.HotSpot.x.max(0)).ok()?,
            hotspot_y: u16::try_from(shape_info.HotSpot.y.max(0)).ok()?,
        };
        let hash = compute_cursor_shape_hash(descriptor, bitmap_slice);
        if self.last_cursor_hash == Some(hash) {
            return None;
        }
        self.last_cursor_hash = Some(hash);
        Some(CursorShape {
            shape_hash: hash,
            descriptor,
            bitmap: Bytes::copy_from_slice(bitmap_slice),
        })
    }

    fn read_metadata_rects(&mut self, total_bytes: u32) -> (bool, Vec<DirtyRect>) {
        if total_bytes == 0 {
            return (false, Vec::new());
        }
        self.read_dirty_rects();
        self.read_move_rects();
        let has_changes = !self.dirty_rects_buf.is_empty() || !self.move_rects_buf.is_empty();
        let rects = self
            .dirty_rects_buf
            .iter()
            .map(|r| DirtyRect {
                left: r.left,
                top: r.top,
                right: r.right,
                bottom: r.bottom,
            })
            .collect();
        (has_changes, rects)
    }

    fn read_dirty_rects(&mut self) {
        self.dirty_rects_buf.clear();
        let rect_bytes = size_of::<RECT>().max(1);
        let cap_bytes = u32::try_from(self.dirty_rects_buf.capacity() * rect_bytes).unwrap_or(0);
        let mut required = 0u32;
        if cap_bytes > 0 {
            self.dirty_rects_buf
                .resize(self.dirty_rects_buf.capacity(), RECT::default());
        }
        // SAFETY: `self.dirty_rects_buf` is resized to hold at least `cap_bytes` bytes.
        let res = unsafe {
            self.duplication.GetFrameDirtyRects(
                cap_bytes,
                self.dirty_rects_buf.as_mut_ptr(),
                &mut required,
            )
        };
        if let Err(err) = res {
            if err.code() == DXGI_ERROR_MORE_DATA {
                let count = (required as usize).div_ceil(rect_bytes);
                self.dirty_rects_buf.resize(count, RECT::default());
                // SAFETY: `self.dirty_rects_buf` was resized to fit `required` bytes.
                let retry = unsafe {
                    self.duplication.GetFrameDirtyRects(
                        required,
                        self.dirty_rects_buf.as_mut_ptr(),
                        &mut required,
                    )
                };
                if retry.is_err() {
                    self.dirty_rects_buf.clear();
                    return;
                }
            } else {
                self.dirty_rects_buf.clear();
                return;
            }
        }
        self.dirty_rects_buf
            .truncate(required as usize / rect_bytes);
    }

    fn read_move_rects(&mut self) {
        self.move_rects_buf.clear();
        let rect_bytes = size_of::<DXGI_OUTDUPL_MOVE_RECT>().max(1);
        let cap_bytes = u32::try_from(self.move_rects_buf.capacity() * rect_bytes).unwrap_or(0);
        let mut required = 0u32;
        if cap_bytes > 0 {
            self.move_rects_buf.resize(
                self.move_rects_buf.capacity(),
                DXGI_OUTDUPL_MOVE_RECT::default(),
            );
        }
        // SAFETY: `self.move_rects_buf` is resized to hold at least `cap_bytes` bytes.
        let res = unsafe {
            self.duplication.GetFrameMoveRects(
                cap_bytes,
                self.move_rects_buf.as_mut_ptr(),
                &mut required,
            )
        };
        if let Err(err) = res {
            if err.code() == DXGI_ERROR_MORE_DATA {
                let count = (required as usize).div_ceil(rect_bytes);
                self.move_rects_buf
                    .resize(count, DXGI_OUTDUPL_MOVE_RECT::default());
                // SAFETY: `self.move_rects_buf` was resized to fit `required` bytes.
                let retry = unsafe {
                    self.duplication.GetFrameMoveRects(
                        required,
                        self.move_rects_buf.as_mut_ptr(),
                        &mut required,
                    )
                };
                if retry.is_err() {
                    self.move_rects_buf.clear();
                    return;
                }
            } else {
                self.move_rects_buf.clear();
                return;
            }
        }
        self.move_rects_buf.truncate(required as usize / rect_bytes);
    }

    fn copy_to_pool(&mut self, resource: &IDXGIResource) -> Result<ID3D11Texture2D, CaptureError> {
        let src_texture: ID3D11Texture2D =
            resource.cast().map_err(|err| CaptureError::Platform {
                code: err.code().0,
                context: "IDXGIResource::cast::<ID3D11Texture2D>",
            })?;
        let dst = self.pool[self.next_pool_idx].clone();
        self.next_pool_idx = (self.next_pool_idx + 1) % self.pool.len();
        // SAFETY: Both `dst` and `src_texture` live on `self.device` with identical BGRA dimensions.
        unsafe { self.context.CopyResource(&dst, &src_texture) };
        Ok(dst)
    }
}

impl ScreenCapturer for DxgiCapturer {
    type Texture = ID3D11Texture2D;

    fn capture_next_frame(
        &mut self,
        timeout_ms: u32,
        force_refresh: bool,
    ) -> Result<CaptureEvent<Self::Texture>, CaptureError> {
        let Some((frame_info, resource)) = self.acquire_frame(timeout_ms)? else {
            return Ok(CaptureEvent::Timeout);
        };
        let _guard = AcquiredFrameGuard {
            duplication: self.duplication.clone(),
        };
        let cursor = self.read_cursor_update(&frame_info);
        let (has_changes, dirty_rects) =
            self.read_metadata_rects(frame_info.TotalMetadataBufferSize);

        let has_real_frame = frame_info.LastPresentTime != 0 || frame_info.AccumulatedFrames > 0;
        if !has_real_frame {
            return Ok(match cursor {
                Some(update) => CaptureEvent::CursorOnly(update),
                None => CaptureEvent::NoChange,
            });
        }
        let desktop_changed =
            has_changes || frame_info.TotalMetadataBufferSize == 0 || force_refresh;
        if !desktop_changed {
            return Ok(match cursor {
                Some(update) => CaptureEvent::CursorOnly(update),
                None => CaptureEvent::NoChange,
            });
        }

        let texture = self.copy_to_pool(&resource)?;
        let capture_ts_us = monotonic_now_us();
        Ok(CaptureEvent::Frame {
            frame: CapturedFrame {
                capture_ts_us,
                dirty_rects,
                texture,
            },
            cursor,
        })
    }

    fn output_info(&self) -> OutputInfo {
        self.output_info
    }
}

fn get_immediate_context(device: &ID3D11Device) -> Result<ID3D11DeviceContext, CaptureError> {
    // SAFETY: `device` is a valid initialized `ID3D11Device`.
    unsafe { device.GetImmediateContext() }.map_err(|err| CaptureError::Platform {
        code: err.code().0,
        context: "ID3D11Device::GetImmediateContext",
    })
}

/// Enumerates all active DXGI display outputs attached to `device`'s adapter.
///
/// # Errors
/// Returns [`CaptureError`] if adapter enumeration fails.
pub fn enumerate_outputs(device: &ID3D11Device) -> Result<Vec<MonitorOutput>, CaptureError> {
    let dxgi_device: IDXGIDevice = device.cast().map_err(|err| CaptureError::Platform {
        code: err.code().0,
        context: "cast IDXGIDevice",
    })?;
    // SAFETY: `dxgi_device` is valid and returns its owning adapter.
    let adapter: IDXGIAdapter1 = unsafe { dxgi_device.GetAdapter() }
        .map_err(|err| CaptureError::Platform {
            code: err.code().0,
            context: "IDXGIDevice::GetAdapter",
        })?
        .cast()
        .map_err(|err| CaptureError::Platform {
            code: err.code().0,
            context: "cast IDXGIAdapter1",
        })?;
    let mut outputs = Vec::new();
    for index in 0..16u32 {
        // SAFETY: Enumerates sequential output indices until `DXGI_ERROR_NOT_FOUND`.
        let Ok(output) = (unsafe { adapter.EnumOutputs(index) }) else {
            break;
        };
        // SAFETY: Queries monitor bounds, handle, and device name.
        let Ok(desc) = (unsafe { output.GetDesc() }) else {
            continue;
        };
        let left = desc.DesktopCoordinates.left;
        let top = desc.DesktopCoordinates.top;
        let width = u32::try_from((desc.DesktopCoordinates.right - left).max(1)).unwrap_or(1);
        let height = u32::try_from((desc.DesktopCoordinates.bottom - top).max(1)).unwrap_or(1);
        let (dpi_x, dpi_y) = query_monitor_dpi(desc.Monitor);
        let end = desc
            .DeviceName
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(desc.DeviceName.len());
        let name = String::from_utf16_lossy(&desc.DeviceName[..end]);
        outputs.push(MonitorOutput {
            info: OutputInfo {
                monitor_id: index,
                width,
                height,
                dpi_x,
                dpi_y,
                refresh_hz: 60,
            },
            left,
            top,
            is_primary: left == 0 && top == 0,
            name,
        });
    }
    Ok(outputs)
}

fn create_duplication(
    device: &ID3D11Device,
    output_index: u32,
) -> Result<(IDXGIOutputDuplication, OutputInfo, (i32, i32)), CaptureError> {
    let dxgi_device: IDXGIDevice = device.cast().map_err(|err| CaptureError::Platform {
        code: err.code().0,
        context: "cast IDXGIDevice",
    })?;
    // SAFETY: `dxgi_device` is valid and returns its owning adapter.
    let adapter: IDXGIAdapter1 = unsafe { dxgi_device.GetAdapter() }
        .map_err(|err| CaptureError::Platform {
            code: err.code().0,
            context: "IDXGIDevice::GetAdapter",
        })?
        .cast()
        .map_err(|err| CaptureError::Platform {
            code: err.code().0,
            context: "cast IDXGIAdapter1",
        })?;
    // SAFETY: Enumerates the requested output index.
    let output = unsafe { adapter.EnumOutputs(output_index) }.map_err(|_| {
        CaptureError::UnsupportedOutput {
            index: output_index,
        }
    })?;
    // SAFETY: Queries monitor bounds and handle.
    let desc = unsafe { output.GetDesc() }.map_err(|err| CaptureError::Platform {
        code: err.code().0,
        context: "IDXGIOutput::GetDesc",
    })?;
    let output1: IDXGIOutput1 = output.cast().map_err(|err| CaptureError::Platform {
        code: err.code().0,
        context: "cast IDXGIOutput1",
    })?;
    // SAFETY: `device` matches the adapter that owns `output1`.
    let duplication = unsafe { output1.DuplicateOutput(device) }
        .map_err(|err| map_dxgi_error(err.code(), "IDXGIOutput1::DuplicateOutput"))?;

    let width =
        u32::try_from((desc.DesktopCoordinates.right - desc.DesktopCoordinates.left).max(1))
            .unwrap_or(1);
    let height =
        u32::try_from((desc.DesktopCoordinates.bottom - desc.DesktopCoordinates.top).max(1))
            .unwrap_or(1);
    let (dpi_x, dpi_y) = query_monitor_dpi(desc.Monitor);
    let info = OutputInfo {
        monitor_id: output_index,
        width,
        height,
        dpi_x,
        dpi_y,
        refresh_hz: 60,
    };
    let origin = (desc.DesktopCoordinates.left, desc.DesktopCoordinates.top);
    Ok((duplication, info, origin))
}

fn query_monitor_dpi(hmonitor: windows::Win32::Graphics::Gdi::HMONITOR) -> (u16, u16) {
    let mut dpi_x = 96u32;
    let mut dpi_y = 96u32;
    // SAFETY: `hmonitor` comes from `DXGI_OUTPUT_DESC` and output pointers are valid stack locals.
    let res = unsafe { GetDpiForMonitor(hmonitor, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y) };
    if res.is_ok() {
        (
            u16::try_from(dpi_x).unwrap_or(96),
            u16::try_from(dpi_y).unwrap_or(96),
        )
    } else {
        (96, 96)
    }
}

fn create_texture_pool(
    device: &ID3D11Device,
    width: u32,
    height: u32,
    pool_size: usize,
) -> Result<Vec<ID3D11Texture2D>, CaptureError> {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: width,
        Height: height,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: (D3D11_BIND_SHADER_RESOURCE.0 | D3D11_BIND_RENDER_TARGET.0) as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };
    let mut pool = Vec::with_capacity(pool_size);
    for _ in 0..pool_size {
        let mut tex = None;
        // SAFETY: `desc` is a valid default-usage GPU texture descriptor.
        unsafe { device.CreateTexture2D(&desc, None, Some(&mut tex)) }.map_err(|err| {
            CaptureError::Platform {
                code: err.code().0,
                context: "ID3D11Device::CreateTexture2D(capture_pool)",
            }
        })?;
        let created = tex.ok_or(CaptureError::Platform {
            code: -1,
            context: "CreateTexture2D returned null",
        })?;
        pool.push(created);
    }
    Ok(pool)
}

fn map_dxgi_error(code: HRESULT, context: &'static str) -> CaptureError {
    if code == DXGI_ERROR_ACCESS_LOST {
        CaptureError::AccessLost
    } else if code == DXGI_ERROR_DEVICE_REMOVED || code == DXGI_ERROR_DEVICE_RESET {
        CaptureError::DeviceLost
    } else {
        CaptureError::Platform {
            code: code.0,
            context,
        }
    }
}
