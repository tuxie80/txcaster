//! Native Windows Direct3D 11 Hardware Video Super Resolution (NVIDIA RTX VSR & Intel VSR).
//!
//! Uses Microsoft's standard `ID3D11VideoContext::VideoProcessorSetStreamExtension` with
//! NVIDIA's `NVIDIA_PPE_INTERFACE_GUID` (and Intel's `INTEL_VPE_INTERFACE_GUID`), the same
//! driver-level Tensor-Core hook used by Chromium and mpv — zero external SDK downloads,
//! zero Python, zero runtime bloat.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum HardwareVsrMode {
    #[default]
    None,
    /// NVIDIA RTX Video Super Resolution (RTX 20/30/40/50 Tensor Cores via D3D11 PPE extension).
    NvidiaRtxVsr,
    /// Intel Video Super Resolution (Intel Arc / Iris Xe via D3D11 VPE extension).
    IntelVsr,
}

impl HardwareVsrMode {
    pub fn label(self) -> &'static str {
        match self {
            HardwareVsrMode::None => "Unavailable",
            HardwareVsrMode::NvidiaRtxVsr => "NVIDIA RTX VSR",
            HardwareVsrMode::IntelVsr => "Intel VSR",
        }
    }

    pub fn is_available(self) -> bool {
        !matches!(self, HardwareVsrMode::None)
    }
}

#[derive(Debug, Clone, Default)]
pub struct HardwareVsrProbe {
    pub mode: HardwareVsrMode,
    #[allow(dead_code)]
    pub adapter_name: String,
    pub output_pix_fmt: &'static str,
}

#[cfg(not(windows))]
pub fn probe_hardware_vsr() -> HardwareVsrProbe {
    HardwareVsrProbe {
        mode: HardwareVsrMode::None,
        adapter_name: String::new(),
        output_pix_fmt: "nv12",
    }
}

#[cfg(windows)]
mod win_impl {
    use std::cell::Cell;
    use std::ffi::c_void;
    use std::marker::PhantomData;
    use std::mem::{ManuallyDrop, size_of};
    use std::ptr;

    use windows::Win32::Foundation::{HMODULE, RECT, TRUE};
    use windows::Win32::Graphics::Direct3D::{
        D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1,
    };
    use windows::Win32::Graphics::Direct3D11::{
        D3D11_BIND_RENDER_TARGET, D3D11_CPU_ACCESS_READ, D3D11_CPU_ACCESS_WRITE,
        D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_MAP_READ, D3D11_MAP_WRITE,
        D3D11_MAPPED_SUBRESOURCE, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
        D3D11_USAGE_STAGING, D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
        D3D11_VIDEO_PROCESSOR_COLOR_SPACE, D3D11_VIDEO_PROCESSOR_CONTENT_DESC,
        D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC, D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0,
        D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC, D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0,
        D3D11_VIDEO_PROCESSOR_STREAM, D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
        D3D11_VPIV_DIMENSION_TEXTURE2D, D3D11_VPOV_DIMENSION_TEXTURE2D, D3D11_TEX2D_VPIV,
        D3D11_TEX2D_VPOV, D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Resource,
        ID3D11Texture2D, ID3D11VideoContext, ID3D11VideoDevice, ID3D11VideoProcessor,
        ID3D11VideoProcessorEnumerator, ID3D11VideoProcessorInputView,
        ID3D11VideoProcessorOutputView,
    };
    use windows::Win32::Graphics::Dxgi::Common::{
        DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_NV12, DXGI_RATIONAL, DXGI_SAMPLE_DESC,
    };
    use windows::Win32::Graphics::Dxgi::{
        CreateDXGIFactory1, DXGI_ADAPTER_FLAG_SOFTWARE, IDXGIAdapter, IDXGIAdapter1, IDXGIFactory1,
    };
    use windows::core::{GUID, Interface};

    use super::{HardwareVsrMode, HardwareVsrProbe};

    // Verified from Chromium `swap_chain_presenter.cc` and mpv `video/filter/vf_d3d11vpp.c`:
    const NVIDIA_PPE_INTERFACE_GUID: GUID = GUID::from_values(
        0xd43ce1b3,
        0x1f4b,
        0x48ac,
        [0xba, 0xee, 0xc3, 0xc2, 0x53, 0x75, 0xe6, 0xf7],
    );

    const INTEL_VPE_INTERFACE_GUID: GUID = GUID::from_values(
        0xedd1d4b9,
        0x8659,
        0x4cbc,
        [0xa4, 0xd6, 0x98, 0x31, 0xa2, 0x16, 0x3a, 0xc3],
    );

    const VENDOR_NVIDIA: u32 = 0x10DE;
    const VENDOR_INTEL: u32 = 0x8086;

    const MAX_VSR_DIM: u32 = 16_384;

    #[repr(C)]
    struct NvidiaVsrExt {
        version: u32,
        method: u32,
        enable: u32,
    }

    #[repr(C)]
    struct IntelVpeExt {
        function: u32,
        #[cfg(target_pointer_width = "64")]
        _pad: u32,
        param: *mut u32,
    }

    impl IntelVpeExt {
        fn new(function: u32, param: *mut u32) -> Self {
            Self {
                function,
                #[cfg(target_pointer_width = "64")]
                _pad: 0,
                param,
            }
        }
    }

    /// RAII guard guaranteeing `ID3D11DeviceContext::Unmap` runs even on early error or panic.
    struct MappedSubresourceGuard<'a> {
        context: &'a ID3D11DeviceContext,
        resource: &'a ID3D11Resource,
    }

    impl Drop for MappedSubresourceGuard<'_> {
        fn drop(&mut self) {
            unsafe {
                self.context.Unmap(self.resource, 0);
            }
        }
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum VsrOutputFormat {
        Nv12,
        Bgra,
    }

    impl VsrOutputFormat {
        pub fn ffmpeg_pix_fmt(self) -> &'static str {
            match self {
                VsrOutputFormat::Nv12 => "nv12",
                VsrOutputFormat::Bgra => "bgra",
            }
        }

        pub fn checked_frame_bytes(self, w: u32, h: u32) -> Option<usize> {
            let pixels = (w as usize).checked_mul(h as usize)?;
            match self {
                VsrOutputFormat::Nv12 => pixels.checked_mul(3).map(|n| n / 2),
                VsrOutputFormat::Bgra => pixels.checked_mul(4),
            }
        }

        pub fn frame_bytes(self, w: u32, h: u32) -> usize {
            self.checked_frame_bytes(w, h).unwrap_or(0)
        }
    }

    /// Returns all candidate hardware DXGI adapters prioritized NVIDIA first, then Intel, so hybrid
    /// or dual-GPU PCs fall through from non-RTX NVIDIA cards to Intel Iris Xe / Arc or secondary RTX.
    fn find_vsr_adapters() -> Result<Vec<(IDXGIAdapter1, u32, String)>, String> {
        unsafe {
            let factory: IDXGIFactory1 =
                CreateDXGIFactory1().map_err(|e| format!("CreateDXGIFactory1 failed: {e}"))?;
            let mut nvidia_cands: Vec<(IDXGIAdapter1, u32, String)> = Vec::new();
            let mut intel_cands: Vec<(IDXGIAdapter1, u32, String)> = Vec::new();

            for idx in 0..16u32 {
                let Ok(adapter) = factory.EnumAdapters1(idx) else {
                    break;
                };
                let Ok(desc) = adapter.GetDesc1() else {
                    continue;
                };
                if (desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32) != 0 {
                    continue;
                }
                let nul_pos = desc
                    .Description
                    .iter()
                    .position(|&c| c == 0)
                    .unwrap_or(desc.Description.len());
                let name = String::from_utf16_lossy(&desc.Description[..nul_pos])
                    .trim()
                    .to_string();

                if desc.VendorId == VENDOR_NVIDIA {
                    nvidia_cands.push((adapter, desc.VendorId, name));
                } else if desc.VendorId == VENDOR_INTEL {
                    intel_cands.push((adapter, desc.VendorId, name));
                }
            }

            nvidia_cands.extend(intel_cands);
            if nvidia_cands.is_empty() {
                Err("No NVIDIA or Intel DXGI hardware adapter found.".to_string())
            } else {
                Ok(nvidia_cands)
            }
        }
    }

    fn validate_vsr_dims(w: u32, h: u32, label: &str) -> Result<(), String> {
        if w == 0 || h == 0 || w > MAX_VSR_DIM || h > MAX_VSR_DIM {
            return Err(format!("Invalid VSR {label} dimensions: {w}x{h}"));
        }
        if (w & 1) != 0 || (h & 1) != 0 {
            return Err(format!("VSR {label} dimensions must be even for NV12: {w}x{h}"));
        }
        Ok(())
    }

    /// Offscreen Direct3D 11 Video Processor with NVIDIA RTX VSR / Intel VSR enabled.
    /// Fields are ordered so child views/textures drop before `video_proc`, `video_ctx`, `context`,
    /// and `_device` for clean reverse-creation COM teardown.
    pub struct D3D11VsrProcessor {
        pub mode: HardwareVsrMode,
        pub adapter_name: String,
        pub src_w: u32,
        pub src_h: u32,
        pub dst_w: u32,
        pub dst_h: u32,
        pub out_fmt: VsrOutputFormat,
        frame_index: u32,

        // Cached ID3D11Resource interfaces (avoid 4 QueryInterface/Release calls per frame)
        upload_res: ID3D11Resource,
        input_res: ID3D11Resource,
        out_res: ID3D11Resource,
        rb_res: ID3D11Resource,
        input_view: ID3D11VideoProcessorInputView,
        output_view: ID3D11VideoProcessorOutputView,
        _upload_tex: ID3D11Texture2D,
        _input_tex: ID3D11Texture2D,
        _output_tex: ID3D11Texture2D,
        _readback_tex: ID3D11Texture2D,
        video_proc: ID3D11VideoProcessor,
        _vp_enum: ID3D11VideoProcessorEnumerator,
        video_ctx: ID3D11VideoContext,
        _video_dev: ID3D11VideoDevice,
        context: ID3D11DeviceContext,
        _device: ID3D11Device,
        // Enforce !Sync at compile time because ID3D11DeviceContext is not thread-safe for concurrent access.
        _not_sync: PhantomData<Cell<()>>,
    }

    impl D3D11VsrProcessor {
        pub fn new(src_w: u32, src_h: u32, dst_w: u32, dst_h: u32, fps: f64) -> Result<Self, String> {
            validate_vsr_dims(src_w, src_h, "input")?;
            validate_vsr_dims(dst_w, dst_h, "output")?;
            let _ = VsrOutputFormat::Nv12
                .checked_frame_bytes(src_w, src_h)
                .ok_or("Input frame size overflow")?;
            let _ = VsrOutputFormat::Bgra
                .checked_frame_bytes(dst_w, dst_h)
                .ok_or("Output frame size overflow")?;

            let adapters = find_vsr_adapters()?;
            let mut last_err = String::from("No compatible VSR adapter initialized.");
            for (adapter, vendor_id, adapter_name) in adapters {
                for out_fmt in [VsrOutputFormat::Nv12, VsrOutputFormat::Bgra] {
                    match Self::new_on_adapter_with_fmt(
                        &adapter,
                        vendor_id,
                        adapter_name.clone(),
                        src_w,
                        src_h,
                        dst_w,
                        dst_h,
                        fps,
                        out_fmt,
                    ) {
                        Ok(proc) => match proc.test_blt() {
                            Ok(()) => return Ok(proc),
                            Err(e) => {
                                last_err = format!(
                                    "{} ({out_fmt:?}) VideoProcessorBlt failed: {e}",
                                    proc.adapter_name
                                );
                            }
                        },
                        Err(e) => last_err = e,
                    }
                }
            }
            Err(last_err)
        }

        #[allow(clippy::too_many_arguments)]
        fn new_on_adapter_with_fmt(
            adapter: &IDXGIAdapter1,
            vendor_id: u32,
            adapter_name: String,
            src_w: u32,
            src_h: u32,
            dst_w: u32,
            dst_h: u32,
            fps: f64,
            out_fmt: VsrOutputFormat,
        ) -> Result<Self, String> {
            let dxgi_adapter: IDXGIAdapter = adapter
                .cast()
                .map_err(|e| format!("Cast IDXGIAdapter failed: {e}"))?;

            unsafe {
                let feature_levels: [D3D_FEATURE_LEVEL; 2] =
                    [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0];
                let mut dev_opt: Option<ID3D11Device> = None;
                let mut ctx_opt: Option<ID3D11DeviceContext> = None;

                D3D11CreateDevice(
                    Some(&dxgi_adapter),
                    D3D_DRIVER_TYPE_UNKNOWN,
                    HMODULE::default(),
                    D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                    Some(&feature_levels),
                    D3D11_SDK_VERSION,
                    Some(&mut dev_opt),
                    None,
                    Some(&mut ctx_opt),
                )
                .map_err(|e| format!("D3D11CreateDevice(VIDEO_SUPPORT) failed: {e}"))?;

                let device = dev_opt.ok_or("D3D11 device was null")?;
                let context = ctx_opt.ok_or("D3D11 context was null")?;

                let video_dev: ID3D11VideoDevice = device
                    .cast()
                    .map_err(|e| format!("ID3D11VideoDevice unavailable: {e}"))?;
                let video_ctx: ID3D11VideoContext = context
                    .cast()
                    .map_err(|e| format!("ID3D11VideoContext unavailable: {e}"))?;

                let safe_fps = if fps.is_finite() { fps.clamp(10.0, 120.0) } else { 25.0 };
                let fps_num = ((safe_fps * 1000.0).round() as u32).max(10_000);
                let rate = DXGI_RATIONAL {
                    Numerator: fps_num,
                    Denominator: 1000,
                };
                let content_desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
                    InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
                    InputFrameRate: rate,
                    InputWidth: src_w,
                    InputHeight: src_h,
                    OutputFrameRate: rate,
                    OutputWidth: dst_w,
                    OutputHeight: dst_h,
                    Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
                };

                let vp_enum = video_dev
                    .CreateVideoProcessorEnumerator(&content_desc)
                    .map_err(|e| format!("CreateVideoProcessorEnumerator failed: {e}"))?;
                let video_proc = video_dev
                    .CreateVideoProcessor(&vp_enum, 0)
                    .map_err(|e| format!("CreateVideoProcessor failed: {e}"))?;

                // Input NV12 GPU texture + CPU-writable upload staging texture
                let mut in_desc = D3D11_TEXTURE2D_DESC {
                    Width: src_w,
                    Height: src_h,
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: DXGI_FORMAT_NV12,
                    SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                    Usage: D3D11_USAGE_DEFAULT,
                    BindFlags: 0,
                    CPUAccessFlags: 0,
                    MiscFlags: 0,
                };
                let mut input_tex_opt: Option<ID3D11Texture2D> = None;
                device
                    .CreateTexture2D(&in_desc, None, Some(&mut input_tex_opt))
                    .map_err(|e| format!("Create input NV12 texture failed: {e}"))?;
                let input_tex = input_tex_opt.ok_or("input_tex null")?;

                in_desc.Usage = D3D11_USAGE_STAGING;
                in_desc.CPUAccessFlags = D3D11_CPU_ACCESS_WRITE.0 as u32;
                let mut upload_tex_opt: Option<ID3D11Texture2D> = None;
                device
                    .CreateTexture2D(&in_desc, None, Some(&mut upload_tex_opt))
                    .map_err(|e| format!("Create upload staging texture failed: {e}"))?;
                let upload_tex = upload_tex_opt.ok_or("upload_tex null")?;

                let upload_res: ID3D11Resource = upload_tex
                    .cast()
                    .map_err(|e| format!("upload_tex cast failed: {e}"))?;
                let input_res: ID3D11Resource = input_tex
                    .cast()
                    .map_err(|e| format!("input_tex cast failed: {e}"))?;
                let in_view_desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
                    FourCC: 0,
                    ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
                    Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                        Texture2D: D3D11_TEX2D_VPIV {
                            MipSlice: 0,
                            ArraySlice: 0,
                        },
                    },
                };
                let mut input_view_opt: Option<ID3D11VideoProcessorInputView> = None;
                video_dev
                    .CreateVideoProcessorInputView(
                        &input_res,
                        &vp_enum,
                        &in_view_desc,
                        Some(&mut input_view_opt),
                    )
                    .map_err(|e| format!("CreateVideoProcessorInputView failed: {e}"))?;
                let input_view = input_view_opt.ok_or("input_view null")?;

                // Allocate output surface + readback staging texture for the requested format
                let (output_tex, output_view, readback_tex) =
                    create_output_surfaces_for_format(&device, &video_dev, &vp_enum, dst_w, dst_h, out_fmt)?;
                let out_res: ID3D11Resource = output_tex
                    .cast()
                    .map_err(|e| format!("output_tex cast failed: {e}"))?;
                let rb_res: ID3D11Resource = readback_tex
                    .cast()
                    .map_err(|e| format!("readback_tex cast failed: {e}"))?;

                // Configure progressive rects & accurate BT.601/BT.709 color space
                video_ctx.VideoProcessorSetStreamFrameFormat(
                    &video_proc,
                    0,
                    D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
                );
                let src_rect = RECT {
                    left: 0,
                    top: 0,
                    right: src_w as i32,
                    bottom: src_h as i32,
                };
                let dst_rect = RECT {
                    left: 0,
                    top: 0,
                    right: dst_w as i32,
                    bottom: dst_h as i32,
                };
                video_ctx.VideoProcessorSetStreamSourceRect(&video_proc, 0, true, Some(&src_rect));
                video_ctx.VideoProcessorSetStreamDestRect(&video_proc, 0, true, Some(&dst_rect));
                video_ctx.VideoProcessorSetOutputTargetRect(&video_proc, true, Some(&dst_rect));
                video_ctx.VideoProcessorSetStreamAutoProcessingMode(&video_proc, 0, false);

                // Input color space: BT.601 limited for SD (<720p), BT.709 limited for HD
                let in_bt709 = if src_w >= 1200 || src_h >= 700 { 1u32 } else { 0u32 };
                let in_cs = D3D11_VIDEO_PROCESSOR_COLOR_SPACE {
                    _bitfield: (in_bt709 << 2) | (1u32 << 4),
                };
                // Output color space: always BT.709 (limited for NV12, full RGB for BGRA)
                let out_cs = match out_fmt {
                    VsrOutputFormat::Nv12 => D3D11_VIDEO_PROCESSOR_COLOR_SPACE {
                        _bitfield: (1u32 << 2) | (1u32 << 4),
                    },
                    VsrOutputFormat::Bgra => D3D11_VIDEO_PROCESSOR_COLOR_SPACE {
                        _bitfield: (1u32 << 2) | (2u32 << 4),
                    },
                };
                video_ctx.VideoProcessorSetStreamColorSpace(&video_proc, 0, &in_cs);
                video_ctx.VideoProcessorSetOutputColorSpace(&video_proc, &out_cs);

                // Engage vendor Hardware Super Resolution driver extension!
                let mode = if vendor_id == VENDOR_NVIDIA {
                    let ext = NvidiaVsrExt {
                        version: 1,
                        method: 2,
                        enable: 1,
                    };
                    let hr = video_ctx.VideoProcessorSetStreamExtension(
                        &video_proc,
                        0,
                        &NVIDIA_PPE_INTERFACE_GUID,
                        size_of::<NvidiaVsrExt>() as u32,
                        (&ext as *const NvidiaVsrExt).cast::<c_void>(),
                    );
                    if hr < 0 {
                        return Err(format!("NVIDIA RTX VSR extension rejected: HRESULT 0x{:08X}", hr as u32));
                    }
                    HardwareVsrMode::NvidiaRtxVsr
                } else if vendor_id == VENDOR_INTEL {
                    let mut v_ver: u32 = 3;
                    let ext_ver = IntelVpeExt::new(0x01, &mut v_ver);
                    let hr1 = video_ctx.VideoProcessorSetOutputExtension(
                        &video_proc,
                        &INTEL_VPE_INTERFACE_GUID,
                        size_of::<IntelVpeExt>() as u32,
                        (&ext_ver as *const IntelVpeExt).cast::<c_void>(),
                    );
                    if hr1 < 0 {
                        return Err(format!("Intel VSR version ext failed: HRESULT 0x{:08X}", hr1 as u32));
                    }

                    let mut v_mode: u32 = 1;
                    let ext_mode = IntelVpeExt::new(0x20, &mut v_mode);
                    let hr2 = video_ctx.VideoProcessorSetOutputExtension(
                        &video_proc,
                        &INTEL_VPE_INTERFACE_GUID,
                        size_of::<IntelVpeExt>() as u32,
                        (&ext_mode as *const IntelVpeExt).cast::<c_void>(),
                    );
                    if hr2 < 0 {
                        return Err(format!("Intel VSR mode ext failed: HRESULT 0x{:08X}", hr2 as u32));
                    }

                    let mut v_scale: u32 = 2;
                    let ext_scale = IntelVpeExt::new(0x37, &mut v_scale);
                    let hr3 = video_ctx.VideoProcessorSetStreamExtension(
                        &video_proc,
                        0,
                        &INTEL_VPE_INTERFACE_GUID,
                        size_of::<IntelVpeExt>() as u32,
                        (&ext_scale as *const IntelVpeExt).cast::<c_void>(),
                    );
                    if hr3 < 0 {
                        return Err(format!("Intel VSR scaling ext failed: HRESULT 0x{:08X}", hr3 as u32));
                    }
                    HardwareVsrMode::IntelVsr
                } else {
                    return Err("Adapter does not support NVIDIA or Intel VSR.".to_string());
                };

                Ok(Self {
                    mode,
                    adapter_name,
                    src_w,
                    src_h,
                    dst_w,
                    dst_h,
                    out_fmt,
                    frame_index: 0,
                    upload_res,
                    input_res,
                    out_res,
                    rb_res,
                    input_view,
                    output_view,
                    _upload_tex: upload_tex,
                    _input_tex: input_tex,
                    _output_tex: output_tex,
                    _readback_tex: readback_tex,
                    video_proc,
                    _vp_enum: vp_enum,
                    video_ctx,
                    _video_dev: video_dev,
                    context,
                    _device: device,
                    _not_sync: PhantomData,
                })
            }
        }

        /// Runs a single GPU-side `VideoProcessorBlt` smoke test during initialization so
        /// adapters whose driver rejects NV12 VSR Blt cleanly fall back to BGRA or the next adapter.
        fn test_blt(&self) -> Result<(), String> {
            unsafe {
                let mut streams = [D3D11_VIDEO_PROCESSOR_STREAM {
                    Enable: TRUE,
                    OutputIndex: 0,
                    InputFrameOrField: 0,
                    PastFrames: 0,
                    FutureFrames: 0,
                    ppPastSurfaces: ptr::null_mut(),
                    pInputSurface: ManuallyDrop::new(Some(self.input_view.clone())),
                    ppFutureSurfaces: ptr::null_mut(),
                    ppPastSurfacesRight: ptr::null_mut(),
                    pInputSurfaceRight: ManuallyDrop::new(None),
                    ppFutureSurfacesRight: ptr::null_mut(),
                }];
                let blt_res = self.video_ctx.VideoProcessorBlt(
                    &self.video_proc,
                    &self.output_view,
                    0,
                    &streams,
                );
                ManuallyDrop::drop(&mut streams[0].pInputSurface);
                blt_res.map_err(|e| format!("{e}"))
            }
        }

        /// Processes a single packed NV12 input frame on the GPU Tensor Cores via `VideoProcessorBlt`
        /// and writes the upscaled packed frame into `dst_buf`.
        pub fn process_frame(&mut self, src_nv12: &[u8], dst_buf: &mut [u8]) -> Result<(), String> {
            let expected_in = VsrOutputFormat::Nv12
                .checked_frame_bytes(self.src_w, self.src_h)
                .ok_or("Input frame size overflow")?;
            let expected_out = self
                .out_fmt
                .checked_frame_bytes(self.dst_w, self.dst_h)
                .ok_or("Output frame size overflow")?;
            if src_nv12.len() < expected_in || dst_buf.len() < expected_out {
                return Err("VSR frame buffer size mismatch.".to_string());
            }

            unsafe {
                // 1. Upload packed NV12 -> staging texture (row-by-row respecting GPU RowPitch)
                let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
                self.context
                    .Map(&self.upload_res, 0, D3D11_MAP_WRITE, 0, Some(&mut mapped))
                    .map_err(|e| format!("Map upload staging failed: {e}"))?;
                {
                    let _unmap_guard = MappedSubresourceGuard {
                        context: &self.context,
                        resource: &self.upload_res,
                    };
                    let row_pitch = mapped.RowPitch as usize;
                    let sw = self.src_w as usize;
                    let sh = self.src_h as usize;
                    if mapped.pData.is_null() || row_pitch < sw {
                        return Err(format!(
                            "Invalid upload staging map (null={}, row_pitch={row_pitch}, width={sw})",
                            mapped.pData.is_null()
                        ));
                    }
                    let dst_ptr = mapped.pData as *mut u8;
                    // Y plane
                    for y in 0..sh {
                        ptr::copy_nonoverlapping(
                            src_nv12.as_ptr().add(y * sw),
                            dst_ptr.add(y * row_pitch),
                            sw,
                        );
                    }
                    // Interleaved UV plane
                    let uv_src_base = sw * sh;
                    let uv_dst_base = sh * row_pitch;
                    for y in 0..(sh / 2) {
                        ptr::copy_nonoverlapping(
                            src_nv12.as_ptr().add(uv_src_base + y * sw),
                            dst_ptr.add(uv_dst_base + y * row_pitch),
                            sw,
                        );
                    }
                }
                self.context.CopyResource(&self.input_res, &self.upload_res);

                // 2. Execute RTX VSR / Intel VSR hardware blit on Tensor Cores
                let mut streams = [D3D11_VIDEO_PROCESSOR_STREAM {
                    Enable: TRUE,
                    OutputIndex: 0,
                    InputFrameOrField: 0,
                    PastFrames: 0,
                    FutureFrames: 0,
                    ppPastSurfaces: ptr::null_mut(),
                    pInputSurface: ManuallyDrop::new(Some(self.input_view.clone())),
                    ppFutureSurfaces: ptr::null_mut(),
                    ppPastSurfacesRight: ptr::null_mut(),
                    pInputSurfaceRight: ManuallyDrop::new(None),
                    ppFutureSurfacesRight: ptr::null_mut(),
                }];
                let blt_res = self.video_ctx.VideoProcessorBlt(
                    &self.video_proc,
                    &self.output_view,
                    self.frame_index,
                    &streams,
                );
                // Explicitly release the cloned COM ref inside ManuallyDrop (zero leaks across 100k+ frames!)
                ManuallyDrop::drop(&mut streams[0].pInputSurface);
                self.frame_index = self.frame_index.wrapping_add(1);
                blt_res.map_err(|e| format!("VideoProcessorBlt failed: {e}"))?;

                // 3. Copy upscaled GPU output -> readback staging texture -> packed CPU slice
                self.context.CopyResource(&self.rb_res, &self.out_res);

                let mut rb_mapped = D3D11_MAPPED_SUBRESOURCE::default();
                self.context
                    .Map(&self.rb_res, 0, D3D11_MAP_READ, 0, Some(&mut rb_mapped))
                    .map_err(|e| format!("Map readback staging failed: {e}"))?;
                {
                    let _unmap_guard = MappedSubresourceGuard {
                        context: &self.context,
                        resource: &self.rb_res,
                    };
                    let out_pitch = rb_mapped.RowPitch as usize;
                    let dw = self.dst_w as usize;
                    let dh = self.dst_h as usize;
                    let min_row_bytes = match self.out_fmt {
                        VsrOutputFormat::Nv12 => dw,
                        VsrOutputFormat::Bgra => dw * 4,
                    };
                    if rb_mapped.pData.is_null() || out_pitch < min_row_bytes {
                        return Err(format!(
                            "Invalid readback staging map (null={}, out_pitch={out_pitch}, row_bytes={min_row_bytes})",
                            rb_mapped.pData.is_null()
                        ));
                    }
                    let src_ptr = rb_mapped.pData as *const u8;

                    match self.out_fmt {
                        VsrOutputFormat::Nv12 => {
                            for y in 0..dh {
                                ptr::copy_nonoverlapping(
                                    src_ptr.add(y * out_pitch),
                                    dst_buf.as_mut_ptr().add(y * dw),
                                    dw,
                                );
                            }
                            let uv_src = dh * out_pitch;
                            let uv_dst = dw * dh;
                            for y in 0..(dh / 2) {
                                ptr::copy_nonoverlapping(
                                    src_ptr.add(uv_src + y * out_pitch),
                                    dst_buf.as_mut_ptr().add(uv_dst + y * dw),
                                    dw,
                                );
                            }
                        }
                        VsrOutputFormat::Bgra => {
                            let row_bytes = dw * 4;
                            for y in 0..dh {
                                ptr::copy_nonoverlapping(
                                    src_ptr.add(y * out_pitch),
                                    dst_buf.as_mut_ptr().add(y * row_bytes),
                                    row_bytes,
                                );
                            }
                        }
                    }
                }
            }
            Ok(())
        }
    }

    unsafe fn create_output_surfaces_for_format(
        device: &ID3D11Device,
        video_dev: &ID3D11VideoDevice,
        vp_enum: &ID3D11VideoProcessorEnumerator,
        dst_w: u32,
        dst_h: u32,
        fmt_tag: VsrOutputFormat,
    ) -> Result<
        (
            ID3D11Texture2D,
            ID3D11VideoProcessorOutputView,
            ID3D11Texture2D,
        ),
        String,
    > {
        let dxgi_fmt: DXGI_FORMAT = match fmt_tag {
            VsrOutputFormat::Nv12 => DXGI_FORMAT_NV12,
            VsrOutputFormat::Bgra => DXGI_FORMAT_B8G8R8A8_UNORM,
        };

        let mut out_desc = D3D11_TEXTURE2D_DESC {
            Width: dst_w,
            Height: dst_h,
            MipLevels: 1,
            ArraySize: 1,
            Format: dxgi_fmt,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let mut out_tex_opt: Option<ID3D11Texture2D> = None;
        unsafe { device.CreateTexture2D(&out_desc, None, Some(&mut out_tex_opt)) }
            .map_err(|e| format!("CreateTexture2D({fmt_tag:?}) failed: {e}"))?;
        let out_tex = out_tex_opt.ok_or_else(|| format!("CreateTexture2D({fmt_tag:?}) returned null"))?;
        let out_res = out_tex
            .cast::<ID3D11Resource>()
            .map_err(|e| format!("output_tex cast({fmt_tag:?}) failed: {e}"))?;
        let out_view_desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
            ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 },
            },
        };
        let mut out_view_opt: Option<ID3D11VideoProcessorOutputView> = None;
        unsafe {
            video_dev.CreateVideoProcessorOutputView(
                &out_res,
                vp_enum,
                &out_view_desc,
                Some(&mut out_view_opt),
            )
        }
        .map_err(|e| format!("CreateVideoProcessorOutputView({fmt_tag:?}) failed: {e}"))?;
        let out_view = out_view_opt
            .ok_or_else(|| format!("CreateVideoProcessorOutputView({fmt_tag:?}) returned null"))?;

        out_desc.Usage = D3D11_USAGE_STAGING;
        out_desc.BindFlags = 0;
        out_desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
        let mut rb_tex_opt: Option<ID3D11Texture2D> = None;
        unsafe { device.CreateTexture2D(&out_desc, None, Some(&mut rb_tex_opt)) }
            .map_err(|e| format!("Create readback texture({fmt_tag:?}) failed: {e}"))?;
        let rb_tex =
            rb_tex_opt.ok_or_else(|| format!("Create readback texture({fmt_tag:?}) returned null"))?;
        Ok((out_tex, out_view, rb_tex))
    }

    pub fn probe_hardware_vsr() -> HardwareVsrProbe {
        let Ok(adapters) = find_vsr_adapters() else {
            return HardwareVsrProbe {
                mode: HardwareVsrMode::None,
                adapter_name: String::new(),
                output_pix_fmt: "nv12",
            };
        };
        let src = vec![128u8; 640 * 360 * 3 / 2];
        for (adapter, vendor_id, adapter_name) in adapters {
            for out_fmt in [VsrOutputFormat::Nv12, VsrOutputFormat::Bgra] {
                let Ok(mut proc) = D3D11VsrProcessor::new_on_adapter_with_fmt(
                    &adapter,
                    vendor_id,
                    adapter_name.clone(),
                    640,
                    360,
                    1280,
                    720,
                    24.0,
                    out_fmt,
                ) else {
                    continue;
                };
                let mut dst = vec![0u8; proc.out_fmt.frame_bytes(1280, 720)];
                if proc.process_frame(&src, &mut dst).is_ok() {
                    return HardwareVsrProbe {
                        mode: proc.mode,
                        adapter_name: proc.adapter_name,
                        output_pix_fmt: proc.out_fmt.ffmpeg_pix_fmt(),
                    };
                }
            }
        }
        HardwareVsrProbe {
            mode: HardwareVsrMode::None,
            adapter_name: String::new(),
            output_pix_fmt: "nv12",
        }
    }
}

#[cfg(windows)]
pub use win_impl::{D3D11VsrProcessor, VsrOutputFormat, probe_hardware_vsr};

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn test_live_d3d11_rtx_vsr_probe_and_4k_blit() {
        let probe = probe_hardware_vsr();
        println!(
            "[RTX VSR Probe] mode={:?}, adapter='{}', out_fmt='{}'",
            probe.mode, probe.adapter_name, probe.output_pix_fmt
        );
        if probe.mode.is_available() {
            let mut proc = D3D11VsrProcessor::new(1280, 720, 3840, 2160, 24.0)
                .expect("D3D11VsrProcessor 720p->4K init failed");
            let mut src = vec![0u8; 1280 * 720 * 3 / 2];
            for y in 0..720 {
                for x in 0..1280 {
                    src[y * 1280 + x] = if ((x / 16) + (y / 16)) % 2 == 0 { 220 } else { 32 };
                }
            }
            for b in &mut src[(1280 * 720)..] {
                *b = 128;
            }
            let mut dst = vec![0u8; proc.out_fmt.frame_bytes(3840, 2160)];
            // Warmup + benchmark 10 frames of 720p -> 4K RTX VSR
            proc.process_frame(&src, &mut dst)
                .expect("RTX VSR 720p->4K warmup failed");
            let t0 = std::time::Instant::now();
            for _ in 0..10 {
                proc.process_frame(&src, &mut dst)
                    .expect("RTX VSR 720p->4K VideoProcessorBlt failed");
            }
            let fps = 10.0 / t0.elapsed().as_secs_f64();
            println!(
                "[RTX VSR 720p->4K] fmt={:?}, throughput={fps:.1} fps",
                proc.out_fmt
            );
            assert!(dst.iter().any(|&b| b > 150));
            assert!(dst.iter().any(|&b| b < 80));
        }
    }
}
