use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::ffmpeg::{
    HwAccel, apply_no_window, detect_hw_accel, run_cmd_output_with_timeout,
    run_cmd_status_with_timeout, test_vaapi_encoder,
};
use crate::rtx_vsr::{HardwareVsrMode, probe_hardware_vsr};

/// Shared FFmpeg hardware device initialization flags for AMD AMF Super Resolution (`sr_amf`).
/// Used by both startup capability probing (`upscale.rs`) and production streaming (`ffmpeg.rs`)
/// so the probe and runtime filtergraph can never drift out of sync.
pub fn amd_amf_hw_device_args() -> &'static [&'static str] {
    &["-init_hw_device", "d3d11va=amf", "-filter_hw_device", "amf"]
}

// =============================================================================
// Bundled Curated Open-Source GLSL Neural Upscaling & Sharpening Shaders
// See `assets/shaders/LICENSES.txt` for full attribution & licenses.
// =============================================================================

pub const SHADER_FSRCNNX_8: &str = include_str!("../assets/shaders/FSRCNNX_x2_8-0-4-1.glsl");
pub const SHADER_FSRCNNX_16: &str = include_str!("../assets/shaders/FSRCNNX_x2_16-0-4-1.glsl");
pub const SHADER_ARTCNN_C4F16: &str = include_str!("../assets/shaders/ArtCNN_C4F16.glsl");
pub const SHADER_ARTCNN_C4F32: &str = include_str!("../assets/shaders/ArtCNN_C4F32.glsl");
pub const SHADER_ARTCNN_C4F32_DS: &str = include_str!("../assets/shaders/ArtCNN_C4F32_DS.glsl");
pub const SHADER_KRIG_BILATERAL: &str = include_str!("../assets/shaders/KrigBilateral.glsl");
pub const SHADER_ADAPTIVE_SHARPEN: &str = include_str!("../assets/shaders/adaptive-sharpen.glsl");

// =============================================================================
// Dynamic GPU & FFmpeg Capability Probing (Checked Every Launch)
// =============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default)]
pub enum GpuVendor {
    #[default]
    Unknown,
    Software,
    Intel,
    Amd,
    Apple,
    Nvidia,
}

#[allow(dead_code)]
impl GpuVendor {
    pub fn label(self) -> &'static str {
        match self {
            GpuVendor::Unknown => "Unknown GPU",
            GpuVendor::Software => "Software",
            GpuVendor::Intel => "Intel",
            GpuVendor::Amd => "AMD",
            GpuVendor::Apple => "Apple Silicon",
            GpuVendor::Nvidia => "NVIDIA",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default)]
pub enum GpuTier {
    #[default]
    Unknown,
    Software,
    Low,
    Mid,
    High,
    Ultra,
}

impl GpuTier {
    pub fn label(self) -> &'static str {
        match self {
            GpuTier::Unknown => "Auto",
            GpuTier::Software => "CPU",
            GpuTier::Low => "Entry",
            GpuTier::Mid => "Balanced",
            GpuTier::High => "High",
            GpuTier::Ultra => "Ultra",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TvUpscaleBackend {
    /// Native Windows Direct3D 11 Hardware Super Resolution (NVIDIA RTX VSR / Intel VSR).
    HardwareVsr,
    /// Vulkan `libplacebo` running real neural GLSL shaders (`FSRCNNX` / `ArtCNN` + `KrigBilateral`).
    VulkanLibplacebo,
    /// AMD AMF Hardware Video Super Resolution (`sr_amf` SR 1.1).
    AmdSrAmf,
    /// Intel Quick Sync VPP HQ scaling + detail enhancement (`vpp_qsv`).
    IntelQsvVpp,
    /// NVIDIA CUDA GPU Lanczos scaling (`scale_cuda`) + perceptual enhancement.
    CudaLanczos,
    /// High-precision `zscale` Lanczos + Contrast Adaptive Sharpening (`cas`) + deband.
    ZscaleLanczos,
    /// Universal FFmpeg software Lanczos fallback.
    SwscaleLanczos,
}

impl TvUpscaleBackend {
    pub fn label(self) -> &'static str {
        match self {
            TvUpscaleBackend::HardwareVsr => "Hardware VSR (Direct3D 11)",
            TvUpscaleBackend::VulkanLibplacebo => "Vulkan AI Shaders (libplacebo)",
            TvUpscaleBackend::AmdSrAmf => "AMD Video SR (AMF)",
            TvUpscaleBackend::IntelQsvVpp => "Intel QSV HQ VPP",
            TvUpscaleBackend::CudaLanczos => "NVIDIA CUDA Lanczos",
            TvUpscaleBackend::ZscaleLanczos => "ZScale Lanczos + CAS",
            TvUpscaleBackend::SwscaleLanczos => "CPU Lanczos",
        }
    }

    pub fn is_neural_or_hw_sr(self) -> bool {
        matches!(
            self,
            TvUpscaleBackend::HardwareVsr
                | TvUpscaleBackend::VulkanLibplacebo
                | TvUpscaleBackend::AmdSrAmf
                | TvUpscaleBackend::IntelQsvVpp
        )
    }
}

#[derive(Debug, Clone)]
pub struct GpuCapabilities {
    pub gl_vendor: String,
    pub gl_renderer: String,
    pub gl_version: String,
    /// True when OpenGL >= 4.3 (required for ArtCNN `//!COMPUTE` shaders in `vo=libmpv`).
    pub gl_supports_compute: bool,
    pub vendor: GpuVendor,
    pub tier: GpuTier,
    pub hw_accel: HwAccel,
    pub has_hevc_nvenc: bool,
    pub has_hevc_qsv: bool,
    pub has_hevc_amf: bool,
    pub has_hevc_vaapi: bool,
    pub has_hevc_videotoolbox: bool,
    pub hw_vsr_mode: HardwareVsrMode,
    pub hw_vsr_out_pix_fmt: &'static str,
    pub has_libplacebo: bool,
    pub vulkan_libplacebo_ok: bool,
    pub has_scale_cuda: bool,
    pub has_sr_amf: bool,
    pub has_vpp_qsv: bool,
    pub has_zscale: bool,
    pub has_cas: bool,
    pub has_hqdn3d: bool,
    pub has_gradfun: bool,
    pub has_deband: bool,
    pub has_bwdif: bool,
    pub probed: bool,
}

impl Default for GpuCapabilities {
    fn default() -> Self {
        Self {
            gl_vendor: String::new(),
            gl_renderer: String::new(),
            gl_version: String::new(),
            gl_supports_compute: false,
            vendor: GpuVendor::Unknown,
            tier: GpuTier::Unknown,
            hw_accel: HwAccel::Cpu,
            has_hevc_nvenc: false,
            has_hevc_qsv: false,
            has_hevc_amf: false,
            has_hevc_vaapi: false,
            has_hevc_videotoolbox: false,
            hw_vsr_mode: HardwareVsrMode::None,
            hw_vsr_out_pix_fmt: "nv12",
            has_libplacebo: false,
            vulkan_libplacebo_ok: false,
            has_scale_cuda: false,
            has_sr_amf: false,
            has_vpp_qsv: false,
            has_zscale: false,
            has_cas: false,
            has_hqdn3d: false,
            has_gradfun: false,
            has_deband: false,
            has_bwdif: false,
            probed: false,
        }
    }
}

impl GpuCapabilities {
    /// Creates an initial capability estimate from OpenGL context strings (0.1 ms, no subprocesses).
    pub fn from_gl_strings(
        vendor_str: String,
        renderer_str: String,
        version_str: String,
        has_compute_ext: bool,
    ) -> Self {
        let (vendor, tier) = classify_gpu(&vendor_str, &renderer_str);
        let gl_supports_compute = has_compute_ext || parse_gl_supports_compute(&version_str);
        Self {
            gl_vendor: vendor_str,
            gl_renderer: renderer_str,
            gl_version: version_str,
            gl_supports_compute,
            vendor,
            tier,
            ..Self::default()
        }
    }

    pub fn short_gpu_name(&self) -> String {
        let raw = self.gl_renderer.trim();
        if raw.is_empty() {
            return self.hw_accel.label().to_string();
        }
        // Strip noisy suffixes like "/PCIe/SSE2" or "(R)" / "(TM)"
        let cleaned = raw
            .split('/')
            .next()
            .unwrap_or(raw)
            .replace("(R)", "")
            .replace("(TM)", "")
            .replace("NVIDIA GeForce ", "")
            .replace("AMD Radeon ", "Radeon ");
        let compact = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
        if compact.chars().count() > 28 {
            let prefix: String = compact.chars().take(27).collect();
            format!("{prefix}…")
        } else {
            compact
        }
    }

    pub fn hevc_encoder(&self) -> Option<&'static str> {
        match self.hw_accel {
            HwAccel::NvencCuda if self.has_hevc_nvenc => Some("hevc_nvenc"),
            HwAccel::Qsv if self.has_hevc_qsv => Some("hevc_qsv"),
            HwAccel::Amf if self.has_hevc_amf => Some("hevc_amf"),
            HwAccel::Vaapi if self.has_hevc_vaapi => Some("hevc_vaapi"),
            HwAccel::VideoToolbox if self.has_hevc_videotoolbox => Some("hevc_videotoolbox"),
            _ => None,
        }
    }

    pub fn recommended_local_preset(&self) -> UpscalePreset {
        match self.tier {
            GpuTier::Ultra | GpuTier::High => UpscalePreset::CinemaNeural,
            GpuTier::Mid | GpuTier::Unknown => UpscalePreset::FilmNatural,
            GpuTier::Low => UpscalePreset::CleanAnalytical,
            GpuTier::Software => UpscalePreset::Off,
        }
    }

    pub fn best_tv_backend(&self, quality: TvUpscaleQuality) -> TvUpscaleBackend {
        if quality != TvUpscaleQuality::FastClean {
            if self.hw_vsr_mode.is_available() {
                return TvUpscaleBackend::HardwareVsr;
            }
            if self.vulkan_libplacebo_ok {
                return TvUpscaleBackend::VulkanLibplacebo;
            }
            if self.has_sr_amf && self.hw_accel == HwAccel::Amf {
                return TvUpscaleBackend::AmdSrAmf;
            }
            if self.has_vpp_qsv && self.hw_accel == HwAccel::Qsv {
                return TvUpscaleBackend::IntelQsvVpp;
            }
        }
        if self.has_zscale {
            return TvUpscaleBackend::ZscaleLanczos;
        }
        if self.has_scale_cuda && self.hw_accel == HwAccel::NvencCuda {
            return TvUpscaleBackend::CudaLanczos;
        }
        TvUpscaleBackend::SwscaleLanczos
    }

    pub fn best_tv_backend_label(&self, quality: TvUpscaleQuality) -> &'static str {
        let b = self.best_tv_backend(quality);
        if b == TvUpscaleBackend::HardwareVsr {
            self.hw_vsr_mode.label()
        } else {
            b.label()
        }
    }

    /// True if the installed FFmpeg is a lightweight build missing `libplacebo` (Vulkan AI shaders)
    /// while the user has a capable GPU (and does NOT already have native Hardware VSR).
    pub fn can_upgrade_ffmpeg_for_vulkan_ai(&self) -> bool {
        self.probed
            && !self.hw_vsr_mode.is_available()
            && !self.has_libplacebo
            && matches!(self.tier, GpuTier::Mid | GpuTier::High | GpuTier::Ultra | GpuTier::Unknown)
            && self.vendor != GpuVendor::Software
    }

    pub fn log_summary(&self) -> String {
        let mut caps = Vec::new();
        caps.push(format!("Encoder: {}", self.hw_accel.label()));
        if let Some(hevc) = self.hevc_encoder() {
            caps.push(format!("HEVC: {hevc}"));
        }
        if self.hw_vsr_mode.is_available() {
            caps.push(format!("TV Upscale: {} (Direct3D 11 Tensor AI)", self.hw_vsr_mode.label()));
        } else if self.vulkan_libplacebo_ok {
            caps.push("TV Upscale: Vulkan libplacebo AI".to_string());
        } else if self.has_sr_amf && self.hw_accel == HwAccel::Amf {
            caps.push("TV Upscale: AMD SR".to_string());
        } else if self.has_vpp_qsv && self.hw_accel == HwAccel::Qsv {
            caps.push("TV Upscale: Intel QSV VPP".to_string());
        } else if self.has_zscale {
            caps.push("TV Upscale: ZScale+CAS (Full FFmpeg unlocks Vulkan AI)".to_string());
        }
        let compute = if self.gl_supports_compute {
            "GL Compute OK"
        } else {
            "GL Frag Only"
        };
        format!(
            "GPU: {} [{} · {}] | {}",
            self.short_gpu_name(),
            self.tier.label(),
            compute,
            caps.join(" · ")
        )
    }
}

pub fn parse_gl_supports_compute(gl_version: &str) -> bool {
    // Examples: "4.6.0 NVIDIA 566.03", "OpenGL ES 3.2 ...", "4.1 Metal - 88", "3.3 (Core Profile) Mesa 24.1"
    let lower = gl_version.to_ascii_lowercase();
    if let Some(rest) = lower.strip_prefix("opengl es ") {
        let token = rest.split_whitespace().next().unwrap_or("");
        let mut parts = token.split('.');
        let major = parts.next().and_then(|s| s.parse::<u32>().ok()).unwrap_or(0);
        let minor = parts.next().and_then(|s| s.parse::<u32>().ok()).unwrap_or(0);
        return major > 3 || (major == 3 && minor >= 1);
    }
    let token = gl_version.split_whitespace().next().unwrap_or("");
    let mut parts = token.split('.');
    let major = parts.next().and_then(|s| s.parse::<u32>().ok()).unwrap_or(0);
    let minor = parts.next().and_then(|s| s.parse::<u32>().ok()).unwrap_or(0);
    major > 4 || (major == 4 && minor >= 3)
}

fn contains_word_token(haystack: &str, needle: &str) -> bool {
    haystack
        .split(|c: char| !c.is_ascii_alphanumeric())
        .any(|w| w == needle)
}

pub fn classify_gpu(vendor_str: &str, renderer_str: &str) -> (GpuVendor, GpuTier) {
    let v = vendor_str.to_ascii_lowercase();
    let r = renderer_str.to_ascii_lowercase();
    let combined = format!("{v} {r}");

    if combined.contains("llvmpipe")
        || combined.contains("lavapipe")
        || combined.contains("swiftshader")
        || combined.contains("microsoft basic render")
        || combined.contains("software rasterizer")
        || combined.contains("gdi generic")
    {
        return (GpuVendor::Software, GpuTier::Software);
    }

    if combined.contains("nvidia") || r.contains("geforce") || r.contains("rtx") || r.contains("gtx") || r.contains("quadro") {
        let tier = if r.contains("rtx 50")
            || r.contains("rtx 4090")
            || r.contains("rtx 4080")
            || r.contains("rtx 4070")
            || r.contains("rtx 3090")
            || r.contains("rtx 3080")
            || r.contains("rtx a5000")
            || r.contains("rtx a6000")
            || r.contains("rtx 5000")
            || r.contains("rtx 6000")
        {
            GpuTier::Ultra
        } else if r.contains("rtx") || r.contains("gtx 1080") || r.contains("gtx 1070") || r.contains("titan") {
            GpuTier::High
        } else if r.contains("gtx 16") || r.contains("gtx 10") || r.contains("gtx 9") || r.contains("mx") {
            GpuTier::Mid
        } else {
            GpuTier::Low
        };
        return (GpuVendor::Nvidia, tier);
    }

    if combined.contains("apple") {
        let tier = if r.contains("max") || r.contains("ultra") {
            GpuTier::Ultra
        } else if r.contains("pro") || r.contains("m3") || r.contains("m4") {
            GpuTier::High
        } else {
            GpuTier::Mid
        };
        return (GpuVendor::Apple, tier);
    }

    // Match `"amd"` / `"ati"` on word boundaries only so `"Intel Corporation"` never matches `"ati"`.
    if contains_word_token(&combined, "amd")
        || contains_word_token(&combined, "ati")
        || r.contains("radeon")
    {
        let tier = if r.contains("7900") || r.contains("7800") || r.contains("9070") || r.contains("6900") || r.contains("6950") || r.contains("6800") {
            GpuTier::Ultra
        } else if r.contains("7700") || r.contains("7600") || r.contains("6700") || r.contains("6600") || r.contains("rx 7") || r.contains("rx 6") || r.contains("rx 9") || r.contains("890m") || r.contains("780m") {
            GpuTier::High
        } else if r.contains("rx 5") || r.contains("vega") || r.contains("680m") || r.contains("rx 4") {
            GpuTier::Mid
        } else {
            GpuTier::Low
        };
        return (GpuVendor::Amd, tier);
    }

    if combined.contains("intel") {
        let tier = if r.contains("arc") || r.contains("b580") || r.contains("b570") || r.contains("a770") || r.contains("a750") || r.contains("a580") {
            GpuTier::High
        } else if r.contains("iris") || r.contains("xe") {
            GpuTier::Mid
        } else {
            GpuTier::Low
        };
        return (GpuVendor::Intel, tier);
    }

    (GpuVendor::Unknown, GpuTier::Unknown)
}

fn test_ffmpeg_encoder(ffmpeg_bin: &Path, encoder: &str) -> bool {
    let mut cmd = Command::new(ffmpeg_bin);
    cmd.args([
        "-hide_banner",
        "-loglevel",
        "error",
        "-f",
        "lavfi",
        "-i",
        "color=c=black:s=320x180:d=0.1",
        "-c:v",
        encoder,
        "-f",
        "null",
        "-",
    ])
    .stdout(Stdio::null())
    .stderr(Stdio::null());
    apply_no_window(&mut cmd);
    run_cmd_status_with_timeout(&mut cmd, Duration::from_secs(6))
}

fn test_ffmpeg_vulkan_libplacebo(ffmpeg_bin: &Path) -> bool {
    let mut cmd = Command::new(ffmpeg_bin);
    cmd.args([
        "-hide_banner",
        "-loglevel",
        "error",
        "-init_hw_device",
        "vulkan=vk:0",
        "-f",
        "lavfi",
        "-i",
        "color=c=black:s=160x90:d=0.1",
        "-vf",
        "format=yuv420p,hwupload,libplacebo=w=320:h=180:upscaler=ewa_lanczossharp,hwdownload,format=yuv420p",
        "-f",
        "null",
        "-",
    ])
    .stdout(Stdio::null())
    .stderr(Stdio::null());
    apply_no_window(&mut cmd);
    run_cmd_status_with_timeout(&mut cmd, Duration::from_secs(6))
}

fn test_ffmpeg_filter_probe(ffmpeg_bin: &Path, extra_args: &[&str], vf: &str) -> bool {
    let mut cmd = Command::new(ffmpeg_bin);
    cmd.args(["-hide_banner", "-loglevel", "error"]);
    cmd.args(extra_args);
    cmd.args([
        "-f",
        "lavfi",
        "-i",
        "color=c=black:s=320x180:d=0.1",
        "-vf",
        vf,
        "-f",
        "null",
        "-",
    ])
    .stdout(Stdio::null())
    .stderr(Stdio::null());
    apply_no_window(&mut cmd);
    run_cmd_status_with_timeout(&mut cmd, Duration::from_secs(6))
}

fn query_ffmpeg_filters(ffmpeg_bin: &Path) -> String {
    let mut cmd = Command::new(ffmpeg_bin);
    cmd.args(["-hide_banner", "-filters"])
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    apply_no_window(&mut cmd);
    run_cmd_output_with_timeout(&mut cmd, Duration::from_secs(6), None)
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
        .unwrap_or_default()
}

fn filter_list_contains(filter_text: &str, name: &str) -> bool {
    filter_text.lines().any(|line| {
        let mut cols = line.split_whitespace();
        // Format: " T.. filter_name  V->V  Description"
        let _flags = cols.next();
        cols.next().is_some_and(|fname| fname == name)
    })
}

/// Runs a complete, non-cached hardware & FFmpeg capability probe (~200–450 ms on a background thread).
pub fn probe_gpu_capabilities(
    ffmpeg_bin: Option<&Path>,
    gl_vendor: String,
    gl_renderer: String,
    gl_version: String,
    gl_has_compute_ext: bool,
) -> GpuCapabilities {
    let mut caps = GpuCapabilities::from_gl_strings(
        gl_vendor,
        gl_renderer,
        gl_version,
        gl_has_compute_ext,
    );

    // 0. Probe native Direct3D 11 Hardware VSR (NVIDIA RTX VSR / Intel VSR) on Windows
    let vsr_probe = probe_hardware_vsr();
    caps.hw_vsr_mode = vsr_probe.mode;
    caps.hw_vsr_out_pix_fmt = vsr_probe.output_pix_fmt;

    let Some(ff) = ffmpeg_bin else {
        caps.probed = true;
        return caps;
    };

    // 1. Probe H.264 hardware encoder (existing fast probe)
    caps.hw_accel = detect_hw_accel(ff);

    // If GL strings were unavailable (e.g. headless test), infer vendor/tier from hw_accel
    if caps.vendor == GpuVendor::Unknown {
        match caps.hw_accel {
            HwAccel::NvencCuda => {
                caps.vendor = GpuVendor::Nvidia;
                caps.tier = GpuTier::High;
            }
            HwAccel::Amf => {
                caps.vendor = GpuVendor::Amd;
                caps.tier = GpuTier::Mid;
            }
            HwAccel::Qsv => {
                caps.vendor = GpuVendor::Intel;
                caps.tier = GpuTier::Mid;
            }
            HwAccel::Vaapi => {
                caps.tier = GpuTier::Mid;
            }
            HwAccel::VideoToolbox => {
                caps.vendor = GpuVendor::Apple;
                caps.tier = GpuTier::High;
            }
            HwAccel::Cpu => {}
        }
    }

    // 2. Probe matching HEVC hardware encoder (crucial for crisp 4K upscaled TV streaming)
    match caps.hw_accel {
        HwAccel::NvencCuda => caps.has_hevc_nvenc = test_ffmpeg_encoder(ff, "hevc_nvenc"),
        HwAccel::Qsv => caps.has_hevc_qsv = test_ffmpeg_encoder(ff, "hevc_qsv"),
        HwAccel::Amf => caps.has_hevc_amf = test_ffmpeg_encoder(ff, "hevc_amf"),
        HwAccel::Vaapi => caps.has_hevc_vaapi = test_vaapi_encoder(ff, "hevc_vaapi"),
        HwAccel::VideoToolbox => caps.has_hevc_videotoolbox = test_ffmpeg_encoder(ff, "hevc_videotoolbox"),
        HwAccel::Cpu => {}
    }

    // 3. Inspect compiled FFmpeg filter matrix
    let filters = query_ffmpeg_filters(ff);
    caps.has_libplacebo = filter_list_contains(&filters, "libplacebo");
    caps.has_zscale = filter_list_contains(&filters, "zscale");
    caps.has_cas = filter_list_contains(&filters, "cas");
    caps.has_hqdn3d = filter_list_contains(&filters, "hqdn3d");
    caps.has_gradfun = filter_list_contains(&filters, "gradfun");
    caps.has_deband = filter_list_contains(&filters, "deband");
    caps.has_bwdif = filter_list_contains(&filters, "bwdif");

    if caps.has_libplacebo && caps.vendor != GpuVendor::Software {
        caps.vulkan_libplacebo_ok = test_ffmpeg_vulkan_libplacebo(ff);
    }
    // Check filter presence without triggering a 6s CUDA PTX JIT warmup during app startup
    if caps.hw_accel == HwAccel::NvencCuda {
        caps.has_scale_cuda = filter_list_contains(&filters, "scale_cuda");
    }
    if caps.hw_accel == HwAccel::Amf && filter_list_contains(&filters, "sr_amf") {
        caps.has_sr_amf = test_ffmpeg_filter_probe(
            ff,
            amd_amf_hw_device_args(),
            "format=nv12,hwupload,sr_amf=w=640:h=360:algorithm=sr1-1:sharpness=0.35,hwdownload,format=nv12",
        );
    }
    if caps.hw_accel == HwAccel::Qsv && filter_list_contains(&filters, "vpp_qsv") {
        caps.has_vpp_qsv = test_ffmpeg_filter_probe(
            ff,
            &["-init_hw_device", "qsv=qsv:hw", "-filter_hw_device", "qsv"],
            "format=nv12,hwupload=extra_hw_frames=16,vpp_qsv=w=640:h=360:scale_mode=hq:detail=20,hwdownload,format=nv12",
        );
    }

    caps.probed = true;
    caps
}

// =============================================================================
// Local Player Upscale Studio Settings & Shader Staging
// =============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum UpscalePreset {
    /// Native mpv scaling (no extra shaders).
    #[default]
    Off,
    /// Analytical GPU scaling (`ewa_lanczossharp` + `sigmoid-upscaling` + `deband`). Works on every GPU.
    CleanAnalytical,
    /// Balanced live-action neural upscaling (`FSRCNNX 8-0-4-1` + `KrigBilateral`). Great for mid-range GPUs.
    FilmNatural,
    /// High-fidelity live-action neural upscaling (`FSRCNNX 16-0-4-1` + `KrigBilateral`). Best for 480p/720p movies.
    CinemaNeural,
    /// Old rip / DVD / XviD rescue (`ArtCNN C4F32 DN` denoise+upscale + `KrigBilateral` + `deband`).
    /// Automatically falls back to `FSRCNNX 16` on OpenGL < 4.3 GPUs without compute shaders.
    OldRipRescue,
    /// Animation & Anime crisp line reconstruction (`ArtCNN C4F32` / `C4F16` + `KrigBilateral`).
    AnimationNeural,
}

impl UpscalePreset {
    pub const ALL: &'static [UpscalePreset] = &[
        UpscalePreset::Off,
        UpscalePreset::CleanAnalytical,
        UpscalePreset::FilmNatural,
        UpscalePreset::CinemaNeural,
        UpscalePreset::OldRipRescue,
        UpscalePreset::AnimationNeural,
    ];

    pub fn label(self) -> &'static str {
        match self {
            UpscalePreset::Off => "Off (Native)",
            UpscalePreset::CleanAnalytical => "Clean Cinema (Analytical)",
            UpscalePreset::FilmNatural => "Film Natural (FSRCNNX 8)",
            UpscalePreset::CinemaNeural => "Cinema Neural (FSRCNNX 16)",
            UpscalePreset::OldRipRescue => "Old Rip / 90s TV Rescue (ArtCNN DS)",
            UpscalePreset::AnimationNeural => "Animation / Anime (ArtCNN)",
        }
    }

    pub fn short_badge(self) -> &'static str {
        match self {
            UpscalePreset::Off => "OFF",
            UpscalePreset::CleanAnalytical => "EWA",
            UpscalePreset::FilmNatural => "FSRCNNX-8",
            UpscalePreset::CinemaNeural => "FSRCNNX-16",
            UpscalePreset::OldRipRescue => "CRISP-AI",
            UpscalePreset::AnimationNeural => "ArtCNN",
        }
    }

    pub fn description(self) -> &'static str {
        match self {
            UpscalePreset::Off => "Default GPU scaling without extra shaders.",
            UpscalePreset::CleanAnalytical => "EWA Lanczos Sharp + Sigmoid scaling + Adaptive Sharpen. Zero AI artifacts, runs on any GPU.",
            UpscalePreset::FilmNatural => "Lightweight neural luma upscaler (FSRCNNX 8) + Crispness shader. Natural film grain.",
            UpscalePreset::CinemaNeural => "Live-action neural upscaler (FSRCNNX 16) + KrigBilateral Chroma + Adaptive Sharpen for crisp 480p/720p movies.",
            UpscalePreset::OldRipRescue => "Denoise+Sharpen CNN (ArtCNN C4F32 DS) + Adaptive Sharpen. Best for soft 90s TV shows, DVDs & XviD AVIs.",
            UpscalePreset::AnimationNeural => "Sharp neural CNN (ArtCNN) tuned for clean lines in anime & cartoons.",
        }
    }

    pub fn min_recommended_tier(self) -> GpuTier {
        match self {
            UpscalePreset::Off => GpuTier::Software,
            UpscalePreset::CleanAnalytical => GpuTier::Low,
            UpscalePreset::FilmNatural => GpuTier::Mid,
            UpscalePreset::CinemaNeural => GpuTier::Mid,
            UpscalePreset::OldRipRescue | UpscalePreset::AnimationNeural => GpuTier::High,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct LocalUpscaleSettings {
    pub preset: UpscalePreset,
    /// Luma-guided chroma upscaling (`KrigBilateral.glsl`) — eliminates blurry 4:2:0 color bleed.
    pub chroma_upscale: bool,
    /// Smooths 8-bit dark-scene gradient banding common in compressed movies.
    pub deband: bool,
    /// Halo-free post-resize Adaptive Sharpen shader (`adaptive-sharpen.glsl`, `0.0..=1.5`).
    /// Makes soft 90s TV shows, DVDs, and 720p rips look genuinely crisp without ugly ringing!
    pub adaptive_sharpen: f32,
    /// Additional subtle mpv unsharp (`0.0..=1.0`).
    pub sharpen: f32,
    /// Auto-deinterlace (`deinterlace=auto`) for old DVD/MPEG-2 interlaced movies.
    pub auto_deinterlace: bool,
    /// Skip heavy neural shaders on native 4K (`>= 3800x2100`) videos to save GPU power.
    pub smart_auto_skip_4k: bool,
}

impl Default for LocalUpscaleSettings {
    fn default() -> Self {
        Self {
            preset: UpscalePreset::Off,
            chroma_upscale: true,
            deband: true,
            adaptive_sharpen: 0.65,
            sharpen: 0.0,
            auto_deinterlace: true,
            smart_auto_skip_4k: true,
        }
    }
}

impl LocalUpscaleSettings {
    pub fn is_active(&self) -> bool {
        self.preset != UpscalePreset::Off
    }

    pub fn for_preset(preset: UpscalePreset) -> Self {
        match preset {
            UpscalePreset::Off => Self {
                preset,
                chroma_upscale: false,
                deband: false,
                adaptive_sharpen: 0.0,
                sharpen: 0.0,
                auto_deinterlace: false,
                smart_auto_skip_4k: true,
            },
            UpscalePreset::CleanAnalytical => Self {
                preset,
                chroma_upscale: false,
                deband: true,
                adaptive_sharpen: 0.45,
                sharpen: 0.0,
                auto_deinterlace: true,
                smart_auto_skip_4k: true,
            },
            UpscalePreset::FilmNatural => Self {
                preset,
                chroma_upscale: true,
                deband: true,
                adaptive_sharpen: 0.50,
                sharpen: 0.0,
                auto_deinterlace: true,
                smart_auto_skip_4k: true,
            },
            UpscalePreset::CinemaNeural => Self {
                preset,
                chroma_upscale: true,
                deband: true,
                adaptive_sharpen: 0.65,
                sharpen: 0.0,
                auto_deinterlace: true,
                smart_auto_skip_4k: true,
            },
            UpscalePreset::OldRipRescue => Self {
                preset,
                chroma_upscale: true,
                deband: true,
                adaptive_sharpen: 0.90,
                sharpen: 0.15,
                auto_deinterlace: true,
                smart_auto_skip_4k: true,
            },
            UpscalePreset::AnimationNeural => Self {
                preset,
                chroma_upscale: true,
                deband: true,
                adaptive_sharpen: 0.45,
                sharpen: 0.05,
                auto_deinterlace: false,
                smart_auto_skip_4k: true,
            },
        }
    }
}

fn write_shader_atomic(dst: &Path, bytes: &[u8]) -> bool {
    if let Ok(meta) = fs::metadata(dst)
        && meta.is_file()
        && meta.len() == bytes.len() as u64
        && let Ok(existing) = fs::read(dst)
        && existing == bytes
    {
        return true;
    }
    let Some(parent) = dst.parent() else {
        return false;
    };
    let tmp = parent.join(format!(".shader_{}.tmp", &Uuid::new_v4().simple().to_string()[..8]));
    if fs::write(&tmp, bytes).is_err() {
        let _ = fs::remove_file(&tmp);
        return false;
    }
    if fs::rename(&tmp, dst).is_err() {
        // Fallback on Windows when destination exists and rename doesn't replace
        if fs::write(dst, bytes).is_err() {
            let _ = fs::remove_file(&tmp);
            return false;
        }
        let _ = fs::remove_file(&tmp);
    }
    true
}

/// Stages individual `.glsl` files into `temp_dir/shaders/` and returns the ordered list of
/// shader file paths to load into `libmpv`'s `glsl-shaders` property.
pub fn stage_mpv_shaders(
    temp_dir: &Path,
    cfg: &LocalUpscaleSettings,
    caps: &GpuCapabilities,
) -> Vec<PathBuf> {
    if cfg.preset == UpscalePreset::Off {
        return Vec::new();
    }

    let shader_dir = temp_dir.join("shaders");
    if fs::create_dir_all(&shader_dir).is_err() {
        return Vec::new();
    }

    let mut files: Vec<(&'static str, &'static str)> = Vec::new();

    // Primary neural luma upscaler (respecting OpenGL compute shader capability!)
    match cfg.preset {
        UpscalePreset::Off | UpscalePreset::CleanAnalytical => {}
        UpscalePreset::FilmNatural => {
            files.push(("FSRCNNX_x2_8-0-4-1.glsl", SHADER_FSRCNNX_8));
        }
        UpscalePreset::CinemaNeural => {
            files.push(("FSRCNNX_x2_16-0-4-1.glsl", SHADER_FSRCNNX_16));
        }
        UpscalePreset::OldRipRescue => {
            if caps.gl_supports_compute {
                // ArtCNN C4F32 DS = Denoise + Sharpen CNN (crisper on soft 90s TV & DVDs!)
                files.push(("ArtCNN_C4F32_DS.glsl", SHADER_ARTCNN_C4F32_DS));
            } else {
                // Safe fragment-shader fallback on OpenGL < 4.3 (e.g. macOS OpenGL 4.1)
                files.push(("FSRCNNX_x2_16-0-4-1.glsl", SHADER_FSRCNNX_16));
            }
        }
        UpscalePreset::AnimationNeural => {
            if caps.gl_supports_compute {
                if caps.tier >= GpuTier::High || caps.tier == GpuTier::Unknown {
                    files.push(("ArtCNN_C4F32.glsl", SHADER_ARTCNN_C4F32));
                } else {
                    files.push(("ArtCNN_C4F16.glsl", SHADER_ARTCNN_C4F16));
                }
            } else {
                files.push(("FSRCNNX_x2_16-0-4-1.glsl", SHADER_FSRCNNX_16));
            }
        }
    }

    // Companion luma-guided chroma upscaler
    if cfg.chroma_upscale && cfg.preset != UpscalePreset::CleanAnalytical {
        files.push(("KrigBilateral.glsl", SHADER_KRIG_BILATERAL));
    }

    let mut out = Vec::new();
    for (fname, content) in files {
        let dst = shader_dir.join(fname);
        if !write_shader_atomic(&dst, content.as_bytes()) {
            continue;
        }
        out.push(dst);
    }

    // Post-resize halo-free perceptual sharpening (`adaptive-sharpen.glsl`) tuned to user Crispness slider
    if cfg.adaptive_sharpen > 0.02 {
        let strength = cfg.adaptive_sharpen.clamp(0.05, 1.8);
        let tuned = SHADER_ADAPTIVE_SHARPEN.replace(
            "#define curve_height    1.0",
            &format!("#define curve_height    {strength:.2}"),
        );
        // Include quantized strength in filename so mpv always reloads when the slider moves live,
        // and prune older quantized files so slider drags do not accumulate hundreds of temp files.
        let q = (strength * 100.0).round() as u32;
        let current_name = format!("adaptive_sharpen_{q}.glsl");
        if let Ok(entries) = fs::read_dir(&shader_dir) {
            for entry in entries.flatten() {
                if let Some(name) = entry.file_name().to_str()
                    && name.starts_with("adaptive_sharpen_")
                    && name.ends_with(".glsl")
                    && name != current_name
                {
                    let _ = fs::remove_file(entry.path());
                }
            }
        }
        let dst = shader_dir.join(&current_name);
        if write_shader_atomic(&dst, tuned.as_bytes()) {
            out.push(dst);
        }
    }
    out
}

/// Stages a single combined `.glsl` shader file at `temp_dir/shaders/tv_upscale.glsl` for
/// FFmpeg's `libplacebo=custom_shader_path=shaders/tv_upscale.glsl` (which accepts one path).
pub fn stage_tv_libplacebo_shader(temp_dir: &Path, quality: TvUpscaleQuality, caps: &GpuCapabilities) -> Option<String> {
    let shader_dir = temp_dir.join("shaders");
    fs::create_dir_all(&shader_dir).ok()?;

    let (luma_shader, sharp_strength) = match quality {
        TvUpscaleQuality::FastClean => return None,
        TvUpscaleQuality::CinemaNeural => {
            let s = if caps.tier >= GpuTier::High || caps.tier == GpuTier::Unknown {
                SHADER_FSRCNNX_16
            } else {
                SHADER_FSRCNNX_8
            };
            (s, 0.55f32)
        }
        TvUpscaleQuality::OldRipRescue => {
            // Avoid stalling real-time 4K TV encoding on Low-tier GPUs with ArtCNN_C4F32_DS
            let s = if caps.tier == GpuTier::Low {
                SHADER_ARTCNN_C4F16
            } else {
                SHADER_ARTCNN_C4F32_DS
            };
            (s, 0.85f32)
        }
    };

    let adaptive = SHADER_ADAPTIVE_SHARPEN.replace(
        "#define curve_height    1.0",
        &format!("#define curve_height    {sharp_strength:.2}"),
    );

    // Combine luma neural upscaler + KrigBilateral chroma + Adaptive Sharpen into one hook file
    let combined = format!("{luma_shader}\n\n{SHADER_KRIG_BILATERAL}\n\n{adaptive}\n");
    let fname = match quality {
        TvUpscaleQuality::FastClean => return None,
        TvUpscaleQuality::CinemaNeural => "tv_cinema_neural.glsl",
        TvUpscaleQuality::OldRipRescue => "tv_old_rip_rescue.glsl",
    };
    let dst = shader_dir.join(fname);
    if !write_shader_atomic(&dst, combined.as_bytes()) {
        return None;
    }
    Some(format!("shaders/{fname}"))
}

// =============================================================================
// Smart TV Casting Upscaling Settings & Resolution Geometry
// =============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum TvUpscaleTarget {
    /// Let the Smart TV's built-in scaler handle upscaling (preserves Direct Play).
    #[default]
    Off,
    /// Smart Auto: upscale low-res videos (≤ 720p) to 1080p; leave 1080p & 4K untouched.
    AutoLowRes1080p,
    /// Smart Auto 4K: upscale low-res videos (≤ 720p) to 4K (3840×2160); leave 1080p & 4K untouched.
    AutoLowRes4K,
    /// Upscale anything under 1080p to 1080p.
    Target1080p,
    /// Upscale anything under 4K (480p / 720p / 1080p) to 4K (3840×2160).
    Target4K,
}

impl TvUpscaleTarget {
    pub const ALL: &'static [TvUpscaleTarget] = &[
        TvUpscaleTarget::Off,
        TvUpscaleTarget::AutoLowRes1080p,
        TvUpscaleTarget::AutoLowRes4K,
        TvUpscaleTarget::Target1080p,
        TvUpscaleTarget::Target4K,
    ];

    pub fn label(self) -> &'static str {
        match self {
            TvUpscaleTarget::Off => "Off (TV Native)",
            TvUpscaleTarget::AutoLowRes1080p => "Auto ≤720p → 1080p",
            TvUpscaleTarget::AutoLowRes4K => "Auto ≤720p → 4K",
            TvUpscaleTarget::Target1080p => "All <1080p → 1080p",
            TvUpscaleTarget::Target4K => "All <4K → 4K UHD",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum TvUpscaleQuality {
    /// Fast GPU scaling + subtle Contrast Adaptive Sharpening.
    FastClean,
    /// Neural AI upscaling (Vulkan libplacebo FSRCNNX / AMD SR / Intel VPP) + deband.
    #[default]
    CinemaNeural,
    /// Old Rip / DVD / XviD Rescue: deblock + Neural AI denoise/upscale (ArtCNN DN) + deband.
    OldRipRescue,
}

impl TvUpscaleQuality {
    pub const ALL: &'static [TvUpscaleQuality] = &[
        TvUpscaleQuality::FastClean,
        TvUpscaleQuality::CinemaNeural,
        TvUpscaleQuality::OldRipRescue,
    ];

    pub fn label(self) -> &'static str {
        match self {
            TvUpscaleQuality::FastClean => "Fast Clean (Lanczos + CAS)",
            TvUpscaleQuality::CinemaNeural => "Cinema Neural (AI)",
            TvUpscaleQuality::OldRipRescue => "Old Rip / DVD Rescue (AI Denoise)",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TvUpscaleSettings {
    pub target: TvUpscaleTarget,
    pub quality: TvUpscaleQuality,
    /// Prefer hardware HEVC (H.265) when encoding upscaled TV streams for noticeably cleaner 4K detail.
    pub prefer_hevc: bool,
}

impl Default for TvUpscaleSettings {
    fn default() -> Self {
        Self {
            target: TvUpscaleTarget::Off,
            quality: TvUpscaleQuality::CinemaNeural,
            prefer_hevc: true,
        }
    }
}

/// Computes aspect-preserving, even-numbered output dimensions `(dst_w, dst_h)` when TV upscaling
/// should engage, or returns `None` when the source already meets/exceeds the target threshold.
///
/// Accounts for CinemaScope (e.g. `1920x800` is already 1080p width, NOT 720p!).
pub fn compute_tv_upscale_dims(
    src_w: u32,
    src_h: u32,
    target: TvUpscaleTarget,
) -> Option<(u32, u32)> {
    if src_w < 160 || src_h < 120 {
        return None;
    }

    let is_low_res_720_or_less = src_w <= 1360 && src_h <= 768;
    let is_under_1080p = src_w < 1880 && src_h < 1040;
    let is_under_4k = src_w < 3760 && src_h < 2080;

    let (box_w, box_h) = match target {
        TvUpscaleTarget::Off => return None,
        TvUpscaleTarget::AutoLowRes1080p => {
            if !is_low_res_720_or_less {
                return None;
            }
            (1920u32, 1080u32)
        }
        TvUpscaleTarget::AutoLowRes4K => {
            if !is_low_res_720_or_less {
                return None;
            }
            (3840u32, 2160u32)
        }
        TvUpscaleTarget::Target1080p => {
            if !is_under_1080p {
                return None;
            }
            (1920u32, 1080u32)
        }
        TvUpscaleTarget::Target4K => {
            if !is_under_4k {
                return None;
            }
            (3840u32, 2160u32)
        }
    };

    // Fit cleanly inside (box_w, box_h) preserving exact source aspect ratio, divisible by 2
    let scale_x = box_w as f64 / src_w as f64;
    let scale_y = box_h as f64 / src_h as f64;
    let scale = scale_x.min(scale_y);
    if scale <= 1.05 {
        return None;
    }

    let dst_w = (((src_w as f64 * scale).round() as u32) & !1).max(320);
    let dst_h = (((src_h as f64 * scale).round() as u32) & !1).max(240);
    Some((dst_w, dst_h))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_classify_gpu_tiers() {
        assert_eq!(
            classify_gpu("NVIDIA Corporation", "NVIDIA GeForce RTX 4070 Ti SUPER/PCIe/SSE2"),
            (GpuVendor::Nvidia, GpuTier::Ultra)
        );
        assert_eq!(
            classify_gpu("NVIDIA Corporation", "NVIDIA GeForce RTX 3060/PCIe/SSE2"),
            (GpuVendor::Nvidia, GpuTier::High)
        );
        assert_eq!(
            classify_gpu("NVIDIA Corporation", "NVIDIA GeForce GTX 1660 SUPER/PCIe/SSE2"),
            (GpuVendor::Nvidia, GpuTier::Mid)
        );
        assert_eq!(
            classify_gpu("AMD", "AMD Radeon RX 7900 XTX"),
            (GpuVendor::Amd, GpuTier::Ultra)
        );
        assert_eq!(
            classify_gpu("Intel", "Intel(R) UHD Graphics 620"),
            (GpuVendor::Intel, GpuTier::Low)
        );
        assert_eq!(
            classify_gpu("Intel", "Intel(R) Arc(TM) A770 Graphics"),
            (GpuVendor::Intel, GpuTier::High)
        );
        // Regression: "Intel Corporation" contains substring "ati" and must NOT classify as AMD!
        assert_eq!(
            classify_gpu("Intel Corporation", "Intel(R) Arc(TM) A770 Graphics"),
            (GpuVendor::Intel, GpuTier::High)
        );
        assert_eq!(
            classify_gpu("Apple", "Apple M3 Max"),
            (GpuVendor::Apple, GpuTier::Ultra)
        );
        assert_eq!(
            classify_gpu("Mesa", "llvmpipe (LLVM 17.0.6, 256 bits)"),
            (GpuVendor::Software, GpuTier::Software)
        );
    }

    #[test]
    fn test_gl_compute_version_detection() {
        assert!(parse_gl_supports_compute("4.6.0 NVIDIA 566.03"));
        assert!(parse_gl_supports_compute("4.3 (Core Profile) Mesa 24.0"));
        assert!(!parse_gl_supports_compute("4.1 Metal - 88"));
        assert!(!parse_gl_supports_compute("3.3.0 Core"));
    }

    #[test]
    fn test_tv_upscale_dims_handles_cinemascope_and_low_res() {
        // 640x360 XviD AVI -> 1920x1080 or 3840x2160
        assert_eq!(
            compute_tv_upscale_dims(640, 360, TvUpscaleTarget::AutoLowRes1080p),
            Some((1920, 1080))
        );
        assert_eq!(
            compute_tv_upscale_dims(640, 360, TvUpscaleTarget::AutoLowRes4K),
            Some((3840, 2160))
        );

        // 720x576 4:3 PAL DVD -> fits inside 1080p preserving aspect
        assert_eq!(
            compute_tv_upscale_dims(720, 576, TvUpscaleTarget::AutoLowRes1080p),
            Some((1350, 1080))
        );

        // 1920x800 CinemaScope 1080p Blu-ray MUST NOT trigger AutoLowRes!
        assert_eq!(
            compute_tv_upscale_dims(1920, 800, TvUpscaleTarget::AutoLowRes1080p),
            None
        );
        assert_eq!(
            compute_tv_upscale_dims(1920, 800, TvUpscaleTarget::AutoLowRes4K),
            None
        );
        // But Target4K SHOULD upscale 1920x800 -> 3840x1600
        assert_eq!(
            compute_tv_upscale_dims(1920, 800, TvUpscaleTarget::Target4K),
            Some((3840, 1600))
        );

        // Native 4K is NEVER upscaled
        assert_eq!(
            compute_tv_upscale_dims(3840, 2160, TvUpscaleTarget::Target4K),
            None
        );
        assert_eq!(
            compute_tv_upscale_dims(3840, 1604, TvUpscaleTarget::Target4K),
            None
        );
    }

    #[test]
    fn test_stage_shaders_respects_compute_capability() {
        let dir = std::env::temp_dir().join(format!("txcaster_shader_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);

        let caps_compute = GpuCapabilities {
            gl_supports_compute: true,
            tier: GpuTier::Ultra,
            ..Default::default()
        };

        let cfg = LocalUpscaleSettings::for_preset(UpscalePreset::OldRipRescue);
        let list = stage_mpv_shaders(&dir, &cfg, &caps_compute);
        assert_eq!(list.len(), 3);
        assert!(list[0].ends_with("ArtCNN_C4F32_DS.glsl"));
        assert!(list[1].ends_with("KrigBilateral.glsl"));
        assert!(list[2].ends_with("adaptive_sharpen_90.glsl"));

        // On OpenGL < 4.3 (no compute), OldRipRescue must safely fall back to FSRCNNX 16
        let caps_no_compute = GpuCapabilities {
            gl_supports_compute: false,
            ..Default::default()
        };
        let list_fb = stage_mpv_shaders(&dir, &cfg, &caps_no_compute);
        assert_eq!(list_fb.len(), 3);
        assert!(list_fb[0].ends_with("FSRCNNX_x2_16-0-4-1.glsl"));

        let combined = stage_tv_libplacebo_shader(&dir, TvUpscaleQuality::CinemaNeural, &caps_compute);
        assert_eq!(combined.as_deref(), Some("shaders/tv_cinema_neural.glsl"));
        assert!(dir.join("shaders").join("tv_cinema_neural.glsl").is_file());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_amd_amf_hw_device_args_and_hqdn3d_default() {
        assert_eq!(
            amd_amf_hw_device_args(),
            &["-init_hw_device", "d3d11va=amf", "-filter_hw_device", "amf"]
        );
        let caps = GpuCapabilities::default();
        assert!(!caps.has_hqdn3d);
        let sample_filters = " TS. hqdn3d            V->V       Apply a High Quality 3D Denoiser.\n T.. zscale            V->V       Apply resizing.\n";
        assert!(filter_list_contains(sample_filters, "hqdn3d"));
        assert!(!filter_list_contains(sample_filters, "gradfun"));
    }

    #[test]
    fn test_live_gpu_probe_with_local_ffmpeg() {
        let (Some(ff), _) = crate::ffmpeg::find_ffmpeg_binaries() else {
            return;
        };
        let caps = probe_gpu_capabilities(
            Some(&ff),
            "NVIDIA Corporation".to_string(),
            "NVIDIA GeForce RTX 4070 Ti SUPER/PCIe/SSE2".to_string(),
            "4.6.0".to_string(),
            true,
        );
        assert!(caps.probed);
        assert!(caps.gl_supports_compute);
        assert_eq!(caps.tier, GpuTier::Ultra);
        assert!(caps.has_zscale || caps.has_libplacebo);
        let summary = caps.log_summary();
        assert!(summary.contains("GPU:"));
    }
}
