use std::ffi::{CStr, CString, c_char, c_double, c_int, c_void};
use std::fs::{self, File};
use std::io::{Read, Write};
use std::panic::AssertUnwindSafe;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use eframe::egui;
use eframe::glow::{self, HasContext as _};
use libloading::Library;
use reqwest::blocking::Client;
use url::Url;
use uuid::Uuid;

use crate::APP_VERSION;
use crate::ffmpeg::{
    DIALOGUE_DOWNMIX_AF, Sha256, SubtitleBgStyle, SubtitleStyle, clean_abs_path,
    create_private_temp_dir, detect_os_and_arch, get_ffmpeg_install_dir,
    get_ffmpeg_user_fallback_dir, parse_sha256_hex,
};
use crate::upscale::{GpuCapabilities, GpuTier, LocalUpscaleSettings, UpscalePreset, stage_mpv_shaders};
use serde::{Deserialize, Serialize};

// =============================================================================
// libmpv v2 C ABI definitions (loaded dynamically at runtime via `libloading`)
// =============================================================================

const MPV_FORMAT_FLAG: c_int = 3;
const MPV_FORMAT_INT64: c_int = 4;
const MPV_FORMAT_DOUBLE: c_int = 5;

const MPV_RENDER_PARAM_INVALID: c_int = 0;
const MPV_RENDER_PARAM_API_TYPE: c_int = 1;
const MPV_RENDER_PARAM_OPENGL_INIT_PARAMS: c_int = 2;
const MPV_RENDER_PARAM_OPENGL_FBO: c_int = 3;
const MPV_RENDER_PARAM_FLIP_Y: c_int = 4;
const MPV_RENDER_PARAM_ICC_PROFILE: c_int = 9;
const MPV_RENDER_PARAM_BLOCK_FOR_TARGET_TIME: c_int = 12;

const MPV_RENDER_UPDATE_FRAME: u64 = 1;
const MPV_EVENT_END_FILE: c_int = 7;
const MPV_END_FILE_REASON_ERROR: c_int = 4;

#[repr(C)]
struct MpvByteArray {
    data: *mut c_void,
    size: usize,
}

#[repr(C)]
struct MpvEventHeader {
    event_id: c_int,
    error: c_int,
    reply_userdata: u64,
    data: *mut c_void,
}

#[repr(C)]
struct MpvEventEndFile {
    reason: c_int,
    error: c_int,
}

#[repr(C)]
struct MpvRenderParam {
    param_type: c_int,
    data: *mut c_void,
}

#[repr(C)]
struct MpvOpenglInitParams {
    get_proc_address: unsafe extern "C" fn(ctx: *mut c_void, name: *const c_char) -> *mut c_void,
    get_proc_address_ctx: *mut c_void,
}

#[repr(C)]
struct MpvOpenglFbo {
    fbo: c_int,
    w: c_int,
    h: c_int,
    internal_format: c_int,
}

type FnMpvClientApiVersion = unsafe extern "C" fn() -> u64;
type FnMpvErrorString = unsafe extern "C" fn(c_int) -> *const c_char;
type FnMpvCreate = unsafe extern "C" fn() -> *mut c_void;
type FnMpvInitialize = unsafe extern "C" fn(*mut c_void) -> c_int;
type FnMpvTerminateDestroy = unsafe extern "C" fn(*mut c_void);
type FnMpvSetOptionString = unsafe extern "C" fn(*mut c_void, *const c_char, *const c_char) -> c_int;
type FnMpvSetPropertyString = unsafe extern "C" fn(*mut c_void, *const c_char, *const c_char) -> c_int;
type FnMpvSetProperty = unsafe extern "C" fn(*mut c_void, *const c_char, c_int, *mut c_void) -> c_int;
type FnMpvGetProperty = unsafe extern "C" fn(*mut c_void, *const c_char, c_int, *mut c_void) -> c_int;
type FnMpvGetPropertyString = unsafe extern "C" fn(*mut c_void, *const c_char) -> *mut c_char;
type FnMpvFree = unsafe extern "C" fn(*mut c_void);
type FnMpvCommand = unsafe extern "C" fn(*mut c_void, *const *const c_char) -> c_int;
type FnMpvCommandAsync = unsafe extern "C" fn(*mut c_void, u64, *const *const c_char) -> c_int;
type FnMpvWaitEvent = unsafe extern "C" fn(*mut c_void, c_double) -> *const c_void;
type FnMpvRenderContextCreate =
    unsafe extern "C" fn(*mut *mut c_void, *mut c_void, *const MpvRenderParam) -> c_int;
type FnMpvRenderContextSetParameter =
    unsafe extern "C" fn(*mut c_void, MpvRenderParam) -> c_int;
type FnMpvRenderContextSetUpdateCb =
    unsafe extern "C" fn(*mut c_void, Option<unsafe extern "C" fn(*mut c_void)>, *mut c_void);
type FnMpvRenderContextUpdate = unsafe extern "C" fn(*mut c_void) -> u64;
type FnMpvRenderContextRender = unsafe extern "C" fn(*mut c_void, *const MpvRenderParam) -> c_int;
type FnMpvRenderContextReportSwap = unsafe extern "C" fn(*mut c_void);
type FnMpvRenderContextFree = unsafe extern "C" fn(*mut c_void);

struct MpvApi {
    error_string: Option<FnMpvErrorString>,
    create: FnMpvCreate,
    initialize: FnMpvInitialize,
    terminate_destroy: FnMpvTerminateDestroy,
    set_option_string: FnMpvSetOptionString,
    set_property_string: FnMpvSetPropertyString,
    set_property: FnMpvSetProperty,
    get_property: FnMpvGetProperty,
    get_property_string: FnMpvGetPropertyString,
    free: FnMpvFree,
    command: FnMpvCommand,
    command_async: FnMpvCommandAsync,
    wait_event: FnMpvWaitEvent,
    render_context_create: FnMpvRenderContextCreate,
    render_context_set_parameter: Option<FnMpvRenderContextSetParameter>,
    render_context_set_update_callback: FnMpvRenderContextSetUpdateCb,
    render_context_update: FnMpvRenderContextUpdate,
    render_context_render: FnMpvRenderContextRender,
    render_context_report_swap: FnMpvRenderContextReportSwap,
    render_context_free: FnMpvRenderContextFree,
    // Keep Library last so function pointers never outlive the dynamic library handle.
    _lib: Library,
}

impl MpvApi {
    fn load(path: &Path) -> Result<Self, String> {
        unsafe {
            let lib = Library::new(path)
                .map_err(|e| format!("Failed to load libmpv ({}): {e}", path.display()))?;
            macro_rules! sym {
                ($name:literal, $ty:ty) => {
                    *lib.get::<$ty>($name)
                        .map_err(|e| format!("Missing libmpv symbol {}: {e}", String::from_utf8_lossy($name)))?
                };
            }
            // Enforce libmpv API >= 2.0 to prevent MpvOpenglInitParams v1/v2 ABI stack OOB reads.
            let api_ver_fn = sym!(b"mpv_client_api_version\0", FnMpvClientApiVersion);
            let ver = api_ver_fn();
            let major = ver >> 16;
            if major < 2 {
                return Err(format!(
                    "Unsupported libmpv API v{major}.{} ({}) — TxCaster requires libmpv v2+.",
                    ver & 0xFFFF,
                    path.display()
                ));
            }
            let error_string = lib
                .get::<FnMpvErrorString>(b"mpv_error_string\0")
                .ok()
                .map(|s| *s);
            let render_context_set_parameter = lib
                .get::<FnMpvRenderContextSetParameter>(b"mpv_render_context_set_parameter\0")
                .ok()
                .map(|s| *s);
            Ok(Self {
                error_string,
                create: sym!(b"mpv_create\0", FnMpvCreate),
                initialize: sym!(b"mpv_initialize\0", FnMpvInitialize),
                terminate_destroy: sym!(b"mpv_terminate_destroy\0", FnMpvTerminateDestroy),
                set_option_string: sym!(b"mpv_set_option_string\0", FnMpvSetOptionString),
                set_property_string: sym!(b"mpv_set_property_string\0", FnMpvSetPropertyString),
                set_property: sym!(b"mpv_set_property\0", FnMpvSetProperty),
                get_property: sym!(b"mpv_get_property\0", FnMpvGetProperty),
                get_property_string: sym!(b"mpv_get_property_string\0", FnMpvGetPropertyString),
                free: sym!(b"mpv_free\0", FnMpvFree),
                command: sym!(b"mpv_command\0", FnMpvCommand),
                command_async: sym!(b"mpv_command_async\0", FnMpvCommandAsync),
                wait_event: sym!(b"mpv_wait_event\0", FnMpvWaitEvent),
                render_context_create: sym!(b"mpv_render_context_create\0", FnMpvRenderContextCreate),
                render_context_set_parameter,
                render_context_set_update_callback: sym!(
                    b"mpv_render_context_set_update_callback\0",
                    FnMpvRenderContextSetUpdateCb
                ),
                render_context_update: sym!(b"mpv_render_context_update\0", FnMpvRenderContextUpdate),
                render_context_render: sym!(b"mpv_render_context_render\0", FnMpvRenderContextRender),
                render_context_report_swap: sym!(
                    b"mpv_render_context_report_swap\0",
                    FnMpvRenderContextReportSwap
                ),
                render_context_free: sym!(b"mpv_render_context_free\0", FnMpvRenderContextFree),
                _lib: lib,
            })
        }
    }
}

// =============================================================================
// Cross-platform OpenGL GetProcAddress bridge for libmpv
// =============================================================================

/// Loads a Windows system DLL strictly from `%SystemRoot%\System32` (`LOAD_LIBRARY_SEARCH_SYSTEM32`),
/// preventing portable-directory or CWD DLL search-order hijacking (e.g. spoofed `opengl32.dll`).
#[cfg(windows)]
fn load_system32_dll(name: &str) -> Result<Library, libloading::Error> {
    const LOAD_LIBRARY_SEARCH_SYSTEM32: u32 = 0x0000_0800;
    unsafe {
        libloading::os::windows::Library::load_with_flags(name, LOAD_LIBRARY_SEARCH_SYSTEM32)
            .map(Library::from)
    }
}

#[cfg(windows)]
struct GlProcLoader {
    opengl32: Library,
    wgl_get_proc: unsafe extern "system" fn(*const c_char) -> *mut c_void,
}

#[cfg(windows)]
impl GlProcLoader {
    fn new() -> Option<Self> {
        unsafe {
            let opengl32 = load_system32_dll("opengl32.dll").ok()?;
            let wgl_get_proc = *opengl32
                .get::<unsafe extern "system" fn(*const c_char) -> *mut c_void>(
                    b"wglGetProcAddress\0",
                )
                .ok()?;
            Some(Self {
                opengl32,
                wgl_get_proc,
            })
        }
    }

    unsafe fn get(&self, name: *const c_char) -> *mut c_void {
        unsafe {
            let p = (self.wgl_get_proc)(name);
            let addr = p as usize;
            if addr != 0 && addr != 1 && addr != 2 && addr != 3 && addr != usize::MAX {
                return p;
            }
            let bytes = CStr::from_ptr(name).to_bytes_with_nul();
            self.opengl32
                .get::<unsafe extern "system" fn()>(bytes)
                .map(|sym| (*sym) as *mut c_void)
                .unwrap_or(std::ptr::null_mut())
        }
    }
}

#[cfg(target_os = "linux")]
struct GlProcLoader {
    egl: Option<Library>,
    gl: Option<Library>,
    opengl: Option<Library>,
    egl_get_proc: Option<unsafe extern "C" fn(*const c_char) -> *mut c_void>,
    glx_get_proc: Option<unsafe extern "C" fn(*const c_char) -> *mut c_void>,
    prefer_glx: bool,
}

#[cfg(target_os = "linux")]
impl GlProcLoader {
    fn new() -> Option<Self> {
        unsafe {
            let egl = Library::new("libEGL.so.1").or_else(|_| Library::new("libEGL.so")).ok();
            let egl_get_proc = egl
                .as_ref()
                .and_then(|l| l.get::<unsafe extern "C" fn(*const c_char) -> *mut c_void>(b"eglGetProcAddress\0").ok())
                .map(|s| *s);
            let egl_current = egl
                .as_ref()
                .and_then(|l| l.get::<unsafe extern "C" fn() -> *mut c_void>(b"eglGetCurrentContext\0").ok())
                .map(|f| !f().is_null())
                .unwrap_or(false);

            let gl = Library::new("libGL.so.1").or_else(|_| Library::new("libGL.so")).ok();
            let glx_get_proc = gl.as_ref().and_then(|l| {
                l.get::<unsafe extern "C" fn(*const c_char) -> *mut c_void>(b"glXGetProcAddressARB\0")
                    .or_else(|_| l.get(b"glXGetProcAddress\0"))
                    .ok()
                    .map(|s| *s)
            });
            let glx_current = gl
                .as_ref()
                .and_then(|l| l.get::<unsafe extern "C" fn() -> *mut c_void>(b"glXGetCurrentContext\0").ok())
                .map(|f| !f().is_null())
                .unwrap_or(false);

            let opengl = Library::new("libOpenGL.so.0")
                .or_else(|_| Library::new("libGLESv2.so.2"))
                .ok();

            if egl_get_proc.is_none() && glx_get_proc.is_none() {
                return None;
            }
            // Dispatch to the actually-current context API so X11+GLX never gets bogus EGL stubs.
            let prefer_glx = glx_current && !egl_current;
            Some(Self {
                egl,
                gl,
                opengl,
                egl_get_proc,
                glx_get_proc,
                prefer_glx,
            })
        }
    }

    unsafe fn get(&self, name: *const c_char) -> *mut c_void {
        unsafe {
            let (first, second) = if self.prefer_glx {
                (self.glx_get_proc, self.egl_get_proc)
            } else {
                (self.egl_get_proc, self.glx_get_proc)
            };
            if let Some(f) = first {
                let p = f(name);
                if !p.is_null() {
                    return p;
                }
            }
            // Fallback to dlsym on libOpenGL/libGL for core GL symbols on older EGL < 1.5
            let name_bytes = CStr::from_ptr(name).to_bytes_with_nul();
            for lib in [&self.opengl, &self.gl, &self.egl].into_iter().flatten() {
                if let Ok(sym) = lib.get::<unsafe extern "C" fn()>(name_bytes) {
                    let p = (*sym) as *mut c_void;
                    if !p.is_null() {
                        return p;
                    }
                }
            }
            if let Some(f) = second {
                let p = f(name);
                if !p.is_null() {
                    return p;
                }
            }
            std::ptr::null_mut()
        }
    }
}

#[cfg(target_os = "macos")]
struct GlProcLoader {
    gl: Library,
}

#[cfg(target_os = "macos")]
impl GlProcLoader {
    fn new() -> Option<Self> {
        unsafe {
            let gl = Library::new("/System/Library/Frameworks/OpenGL.framework/OpenGL").ok()?;
            Some(Self { gl })
        }
    }

    unsafe fn get(&self, name: *const c_char) -> *mut c_void {
        unsafe {
            let bytes = CStr::from_ptr(name).to_bytes_with_nul();
            self.gl
                .get::<unsafe extern "C" fn()>(bytes)
                .map(|sym| (*sym) as *mut c_void)
                .unwrap_or(std::ptr::null_mut())
        }
    }
}

unsafe extern "C" fn gl_get_proc_address_trampoline(
    ctx: *mut c_void,
    name: *const c_char,
) -> *mut c_void {
    if ctx.is_null() || name.is_null() {
        return std::ptr::null_mut();
    }
    std::panic::catch_unwind(AssertUnwindSafe(|| unsafe {
        let loader = &*(ctx as *const GlProcLoader);
        loader.get(name)
    }))
    .unwrap_or(std::ptr::null_mut())
}

// =============================================================================
// Render Update Callback Context
// =============================================================================

struct WakeCtx {
    needs_frame: AtomicBool,
    egui_ctx: egui::Context,
}

unsafe extern "C" fn mpv_update_trampoline(ctx: *mut c_void) {
    if ctx.is_null() {
        return;
    }
    let _ = std::panic::catch_unwind(AssertUnwindSafe(|| unsafe {
        let wake = &*(ctx as *const WakeCtx);
        wake.needs_frame.store(true, Ordering::Release);
        wake.egui_ctx.request_repaint();
    }));
}

// =============================================================================
// Local Playback State & Engine
// =============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum AudioMixMode {
    /// Automatically matches OS speaker layout (2.0 / 5.1 / 7.1) with clip-safe downmixing.
    #[default]
    Auto,
    /// Forces 2.0 stereo downmix with +3 dB Center dialogue boost & LFE bass preservation.
    StereoDialogue,
    /// Forces flat standard 2.0 stereo downmix.
    StereoFlat,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum HdrToneMapping {
    /// ITU-R BT.2390 EETF — cinema roll-off with clean golden-yellow highlights.
    #[default]
    Bt2390,
    /// Mobius curve — preserves linear hue in bright desert/sunlit scenes.
    Mobius,
    /// Hable filmic curve — rich contrast and deep cinema blacks.
    Hable,
    /// ITU-R BT.2446a — punchy high-contrast dynamic roll-off (warmer highlights).
    Bt2446a,
    /// Reinhard — bright, airy highlight preservation.
    Reinhard,
    /// Clip — un-compressed midtone hues, hard clip above peak.
    Clip,
}

impl HdrToneMapping {
    pub const ALL: &'static [HdrToneMapping] = &[
        HdrToneMapping::Bt2390,
        HdrToneMapping::Mobius,
        HdrToneMapping::Hable,
        HdrToneMapping::Bt2446a,
        HdrToneMapping::Reinhard,
        HdrToneMapping::Clip,
    ];

    pub fn mpv_value(self) -> &'static str {
        match self {
            HdrToneMapping::Bt2390 => "bt.2390",
            HdrToneMapping::Mobius => "mobius",
            HdrToneMapping::Hable => "hable",
            HdrToneMapping::Bt2446a => "bt.2446a",
            HdrToneMapping::Reinhard => "reinhard",
            HdrToneMapping::Clip => "clip",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            HdrToneMapping::Bt2390 => "BT.2390 (Cinema)",
            HdrToneMapping::Mobius => "Mobius (Hue-True)",
            HdrToneMapping::Hable => "Hable (Filmic)",
            HdrToneMapping::Bt2446a => "BT.2446a (Dynamic)",
            HdrToneMapping::Reinhard => "Reinhard (Bright)",
            HdrToneMapping::Clip => "Clip (Raw Hue)",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum TargetGamut {
    #[default]
    Auto,
    IccAuto,
    Srgb709,
    DciP3,
}

impl TargetGamut {
    pub const ALL: &'static [TargetGamut] = &[
        TargetGamut::Auto,
        TargetGamut::IccAuto,
        TargetGamut::Srgb709,
        TargetGamut::DciP3,
    ];

    pub fn label(self) -> &'static str {
        match self {
            TargetGamut::Auto => "Auto",
            TargetGamut::IccAuto => "OS ICC Profile",
            TargetGamut::Srgb709 => "sRGB / Rec.709",
            TargetGamut::DciP3 => "DCI-P3 (Wide)",
        }
    }
}

/// Real-time GPU HDR tone-mapping, monitor gamut, and picture equalizer controls for libmpv.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct VideoColorSettings {
    pub tone_mapping: HdrToneMapping,
    pub hdr_compute_peak: bool,
    /// `0` = Auto, or `100..=600` nits.
    pub target_peak: u16,
    /// `0.0..=1.0` highlight desaturation (higher = cleaner sunlit yellow/white, less orange clip).
    pub desaturate: f32,
    pub target_gamut: TargetGamut,
    pub brightness: i32,
    pub contrast: i32,
    pub saturation: i32,
    pub gamma: i32,
    pub hue: i32,
    pub sharpen: f32,
    pub deband: bool,
}

impl Default for VideoColorSettings {
    fn default() -> Self {
        Self {
            tone_mapping: HdrToneMapping::Bt2390,
            hdr_compute_peak: true,
            target_peak: 0,
            desaturate: 0.75,
            target_gamut: TargetGamut::Auto,
            brightness: 0,
            contrast: 0,
            saturation: 0,
            gamma: 0,
            hue: 0,
            sharpen: 0.0,
            deband: false,
        }
    }
}

impl VideoColorSettings {
    pub fn is_modified(&self) -> bool {
        let d = Self::default();
        self.tone_mapping != d.tone_mapping
            || self.hdr_compute_peak != d.hdr_compute_peak
            || self.target_peak != d.target_peak
            || (self.desaturate - d.desaturate).abs() > 0.01
            || self.target_gamut != d.target_gamut
            || self.brightness != 0
            || self.contrast != 0
            || self.saturation != 0
            || self.gamma != 0
            || self.hue != 0
            || self.sharpen.abs() > 0.01
            || self.deband
    }

    pub fn preset_reference() -> Self {
        Self::default()
    }

    /// Tames wide-gamut PC monitor orange overshoot so desert/sunlit HDR scenes match OLED TV gold/sand.
    pub fn preset_oled_match() -> Self {
        Self {
            tone_mapping: HdrToneMapping::Mobius,
            hdr_compute_peak: true,
            target_peak: 250,
            desaturate: 0.85,
            target_gamut: TargetGamut::IccAuto,
            brightness: 0,
            contrast: 2,
            saturation: -10,
            gamma: 0,
            hue: 3,
            sharpen: 0.0,
            deband: false,
        }
    }

    /// Enables OS ICC monitor color management while keeping neutral picture sliders.
    pub fn preset_wide_gamut_icc() -> Self {
        Self {
            target_gamut: TargetGamut::IccAuto,
            ..Self::default()
        }
    }

    /// Punchier HDR contrast & subtle clarity boost.
    pub fn preset_vivid() -> Self {
        Self {
            tone_mapping: HdrToneMapping::Bt2446a,
            hdr_compute_peak: true,
            target_peak: 0,
            desaturate: 0.50,
            target_gamut: TargetGamut::Auto,
            brightness: 0,
            contrast: 8,
            saturation: 10,
            gamma: 0,
            hue: 0,
            sharpen: 0.25,
            deband: false,
        }
    }

    /// Softer highlights & debanding for dark-room late-night viewing.
    pub fn preset_night_cinema() -> Self {
        Self {
            tone_mapping: HdrToneMapping::Bt2390,
            hdr_compute_peak: true,
            target_peak: 180,
            desaturate: 0.80,
            target_gamut: TargetGamut::Auto,
            brightness: -6,
            contrast: -4,
            saturation: -4,
            gamma: -6,
            hue: 0,
            sharpen: 0.0,
            deband: true,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct LocalPlaybackSnapshot {
    pub time_pos: f64,
    pub duration: f64,
    pub paused: bool,
    pub eof_reached: bool,
    pub fps: f64,
    pub dropped_frames: i64,
    pub hwdec_current: String,
    pub video_bitrate: f64,
    pub audio_bitrate: f64,
    pub primaries: String,
    pub video_width: i64,
    pub video_height: i64,
    pub audio_src_channels: i64,
    pub audio_out_channels: i64,
    pub volume: f64,
    pub muted: bool,
}

struct GlRenderState {
    render_ctx: *mut c_void,
    // Keep OpenGL/EGL/GLX `Library` handles alive until AFTER `mpv_render_context_free()`
    // completes so Linux never `dlclose`s libraries whose GL function pointers libmpv cached.
    _gl_loader: Option<GlProcLoader>,
    fbo: Option<glow::NativeFramebuffer>,
    tex: Option<glow::NativeTexture>,
    fbo_w: i32,
    fbo_h: i32,
    init_failed: bool,
    pending_icc_profile: Option<Option<Vec<u8>>>,
}

// Safety: `GlRenderState` is ONLY accessed inside the single OpenGL paint/exit thread via `Mutex`.
unsafe impl Send for GlRenderState {}

/// Reads the primary display's OS ICC color profile bytes when available (Windows `GetICMProfileW`).
#[cfg(windows)]
fn load_os_display_icc_profile() -> Option<Vec<u8>> {
    type FnGetDc = unsafe extern "system" fn(*mut c_void) -> *mut c_void;
    type FnReleaseDc = unsafe extern "system" fn(*mut c_void, *mut c_void) -> c_int;
    type FnGetIcmProfileW = unsafe extern "system" fn(*mut c_void, *mut u32, *mut u16) -> c_int;

    unsafe {
        let user32 = load_system32_dll("user32.dll").ok()?;
        let gdi32 = load_system32_dll("gdi32.dll").ok()?;
        let get_dc = *user32.get::<FnGetDc>(b"GetDC\0").ok()?;
        let release_dc = *user32.get::<FnReleaseDc>(b"ReleaseDC\0").ok()?;
        let get_icm = *gdi32.get::<FnGetIcmProfileW>(b"GetICMProfileW\0").ok()?;

        let hdc = get_dc(std::ptr::null_mut());
        if hdc.is_null() {
            return None;
        }
        let mut len: u32 = 512;
        let mut buf = vec![0u16; len as usize];
        let ok = get_icm(hdc, &mut len, buf.as_mut_ptr());
        release_dc(std::ptr::null_mut(), hdc);
        if ok == 0 {
            return None;
        }
        let nul = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        let path_str = String::from_utf16_lossy(&buf[..nul]);
        if path_str.is_empty() {
            return None;
        }
        fs::read(path_str).ok().filter(|b| !b.is_empty() && b.len() <= 8 * 1024 * 1024)
    }
}

#[cfg(not(windows))]
fn load_os_display_icc_profile() -> Option<Vec<u8>> {
    None
}

pub struct MpvShared {
    // Guarded `mpv_handle` pointer (`usize` representation of non-null `*mut c_void`):
    // FFI calls hold a read lock while `shutdown_gl()` acquires a write lock before calling
    // `mpv_terminate_destroy`, eliminating concurrent use-after-free races.
    handle: RwLock<Option<usize>>,
    // Serializes `mpv_wait_event` calls because libmpv returns a pointer to a static per-handle
    // event buffer that is overwritten on the next `mpv_wait_event` call.
    event_lock: Mutex<()>,
    // Shared ownership via `Arc` (not `Box`) avoids Stacked Borrows uniqueness UB with the raw
    // pointer registered on libmpv's update callback thread.
    wake: Arc<WakeCtx>,
    gl_state: Mutex<GlRenderState>,
    last_error: Mutex<Option<String>>,
    render_ready: AtomicBool,
    destroyed: AtomicBool,
    // Keep `api` (which owns the loaded `libmpv` dynamic library) strictly LAST so it drops
    // only AFTER `Drop for MpvShared` has destroyed the render context and `mpv_handle`.
    api: MpvApi,
}

// Safety: libmpv `mpv_handle` is explicitly documented thread-safe for concurrent property/command
// calls (and serialized against teardown via `RwLock`), and `gl_state` is guarded by a `Mutex`.
unsafe impl Send for MpvShared {}
unsafe impl Sync for MpvShared {}

impl Drop for MpvShared {
    fn drop(&mut self) {
        self.shutdown_gl(None);
    }
}

impl MpvShared {
    fn set_opt(&self, name: &str, val: &str) {
        let guard = self.handle.read().unwrap_or_else(|e| e.into_inner());
        let Some(h) = *guard else { return };
        if let (Ok(n), Ok(v)) = (CString::new(name), CString::new(val)) {
            unsafe {
                (self.api.set_option_string)(h as *mut c_void, n.as_ptr(), v.as_ptr());
            }
        }
    }

    pub fn set_prop_str(&self, name: &str, val: &str) {
        if self.destroyed.load(Ordering::Acquire) {
            return;
        }
        let guard = self.handle.read().unwrap_or_else(|e| e.into_inner());
        let Some(h) = *guard else { return };
        if let (Ok(n), Ok(v)) = (CString::new(name), CString::new(val)) {
            unsafe {
                (self.api.set_property_string)(h as *mut c_void, n.as_ptr(), v.as_ptr());
            }
        }
    }

    pub fn set_prop_bool(&self, name: &str, val: bool) {
        if self.destroyed.load(Ordering::Acquire) {
            return;
        }
        let guard = self.handle.read().unwrap_or_else(|e| e.into_inner());
        let Some(h) = *guard else { return };
        if let Ok(n) = CString::new(name) {
            let mut flag: c_int = if val { 1 } else { 0 };
            unsafe {
                (self.api.set_property)(
                    h as *mut c_void,
                    n.as_ptr(),
                    MPV_FORMAT_FLAG,
                    (&mut flag as *mut c_int).cast(),
                );
            }
        }
    }

    pub fn set_prop_f64(&self, name: &str, val: f64) {
        if self.destroyed.load(Ordering::Acquire) || !val.is_finite() {
            return;
        }
        let guard = self.handle.read().unwrap_or_else(|e| e.into_inner());
        let Some(h) = *guard else { return };
        if let Ok(n) = CString::new(name) {
            let mut v: c_double = val;
            unsafe {
                (self.api.set_property)(
                    h as *mut c_void,
                    n.as_ptr(),
                    MPV_FORMAT_DOUBLE,
                    (&mut v as *mut c_double).cast(),
                );
            }
        }
    }

    fn get_prop_f64_cstr(&self, name: &CStr) -> Option<f64> {
        if self.destroyed.load(Ordering::Acquire) {
            return None;
        }
        let guard = self.handle.read().unwrap_or_else(|e| e.into_inner());
        let h = (*guard)?;
        let mut out: c_double = 0.0;
        let rc = unsafe {
            (self.api.get_property)(
                h as *mut c_void,
                name.as_ptr(),
                MPV_FORMAT_DOUBLE,
                (&mut out as *mut c_double).cast(),
            )
        };
        if rc == 0 && out.is_finite() { Some(out) } else { None }
    }

    fn get_prop_i64_cstr(&self, name: &CStr) -> Option<i64> {
        if self.destroyed.load(Ordering::Acquire) {
            return None;
        }
        let guard = self.handle.read().unwrap_or_else(|e| e.into_inner());
        let h = (*guard)?;
        let mut out: i64 = 0;
        let rc = unsafe {
            (self.api.get_property)(
                h as *mut c_void,
                name.as_ptr(),
                MPV_FORMAT_INT64,
                (&mut out as *mut i64).cast(),
            )
        };
        if rc == 0 { Some(out) } else { None }
    }

    fn get_prop_bool_cstr(&self, name: &CStr) -> Option<bool> {
        if self.destroyed.load(Ordering::Acquire) {
            return None;
        }
        let guard = self.handle.read().unwrap_or_else(|e| e.into_inner());
        let h = (*guard)?;
        let mut out: c_int = 0;
        let rc = unsafe {
            (self.api.get_property)(
                h as *mut c_void,
                name.as_ptr(),
                MPV_FORMAT_FLAG,
                (&mut out as *mut c_int).cast(),
            )
        };
        if rc == 0 { Some(out != 0) } else { None }
    }

    fn get_prop_string_cstr(&self, name: &CStr) -> Option<String> {
        if self.destroyed.load(Ordering::Acquire) {
            return None;
        }
        let guard = self.handle.read().unwrap_or_else(|e| e.into_inner());
        let h = (*guard)?;
        unsafe {
            let ptr = (self.api.get_property_string)(h as *mut c_void, name.as_ptr());
            if ptr.is_null() {
                return None;
            }
            let s = CStr::from_ptr(ptr).to_string_lossy().into_owned();
            (self.api.free)(ptr.cast());
            Some(s)
        }
    }

    pub fn command(&self, args: &[&str]) -> bool {
        if self.destroyed.load(Ordering::Acquire) {
            return false;
        }
        let guard = self.handle.read().unwrap_or_else(|e| e.into_inner());
        let Some(h) = *guard else { return false };
        let Ok(cstrs): Result<Vec<CString>, _> = args.iter().map(|s| CString::new(*s)).collect() else {
            return false;
        };
        let mut ptrs: Vec<*const c_char> = cstrs.iter().map(|c| c.as_ptr()).collect();
        ptrs.push(std::ptr::null());
        unsafe { (self.api.command)(h as *mut c_void, ptrs.as_ptr()) == 0 }
    }

    pub fn command_async(&self, args: &[&str]) -> bool {
        if self.destroyed.load(Ordering::Acquire) {
            return false;
        }
        let guard = self.handle.read().unwrap_or_else(|e| e.into_inner());
        let Some(h) = *guard else { return false };
        let Ok(cstrs): Result<Vec<CString>, _> = args.iter().map(|s| CString::new(*s)).collect() else {
            return false;
        };
        let mut ptrs: Vec<*const c_char> = cstrs.iter().map(|c| c.as_ptr()).collect();
        ptrs.push(std::ptr::null());
        unsafe { (self.api.command_async)(h as *mut c_void, 0, ptrs.as_ptr()) == 0 }
    }

    pub fn set_icc_profile_bytes(&self, icc: Option<Vec<u8>>) {
        let mut st = self.gl_state.lock().unwrap_or_else(|e| e.into_inner());
        st.pending_icc_profile = Some(icc);
        self.wake.egui_ctx.request_repaint();
    }

    /// Drains pending mpv events non-blockingly so the internal event queue never fills up,
    /// recording any `MPV_EVENT_END_FILE` load/decode error for the UI to surface.
    pub fn drain_events(&self) {
        if self.destroyed.load(Ordering::Acquire) {
            return;
        }
        let _ev_guard = self.event_lock.lock().unwrap_or_else(|e| e.into_inner());
        let guard = self.handle.read().unwrap_or_else(|e| e.into_inner());
        let Some(h) = *guard else { return };
        for _ in 0..512 {
            let ev = unsafe { (self.api.wait_event)(h as *mut c_void, 0.0) };
            if ev.is_null() {
                break;
            }
            let hdr = unsafe { &*(ev as *const MpvEventHeader) };
            if hdr.event_id == 0 {
                break;
            }
            if hdr.event_id == MPV_EVENT_END_FILE && !hdr.data.is_null() {
                let ef = unsafe { &*(hdr.data as *const MpvEventEndFile) };
                if ef.reason == MPV_END_FILE_REASON_ERROR && ef.error < 0 {
                    let msg = self
                        .api
                        .error_string
                        .map(|f| unsafe {
                            let p = f(ef.error);
                            if p.is_null() {
                                format!("mpv error {}", ef.error)
                            } else {
                                CStr::from_ptr(p).to_string_lossy().into_owned()
                            }
                        })
                        .unwrap_or_else(|| format!("mpv error {}", ef.error));
                    *self.last_error.lock().unwrap_or_else(|e| e.into_inner()) = Some(msg);
                }
            }
        }
    }

    pub fn take_last_error(&self) -> Option<String> {
        self.last_error.lock().unwrap_or_else(|e| e.into_inner()).take()
    }

    /// Renders the current video frame into our OpenGL FBO and blits it cleanly into the
    /// `egui` viewport rect — zero CPU copies, VSync tear-free presentation.
    pub fn render_into_egui(&self, info: &egui::PaintCallbackInfo, gl: &glow::Context) {
        if self.destroyed.load(Ordering::Acquire) {
            return;
        }
        let vp = info.viewport_in_pixels();
        let clip = info.clip_rect_in_pixels();
        if vp.width_px <= 1 || vp.height_px <= 1 || clip.width_px <= 0 || clip.height_px <= 0 {
            return;
        }

        let mut st = self.gl_state.lock().unwrap_or_else(|e| e.into_inner());
        // Re-check `destroyed` AFTER acquiring `gl_state` to eliminate the shutdown() UAF race!
        if self.destroyed.load(Ordering::Acquire) || st.init_failed {
            return;
        }

        // Lazily initialize mpv OpenGL render context on the first paint when GL is current
        if st.render_ctx.is_null() {
            let handle_guard = self.handle.read().unwrap_or_else(|e| e.into_inner());
            let Some(h) = *handle_guard else {
                st.init_failed = true;
                return;
            };
            let Some(loader) = GlProcLoader::new() else {
                st.init_failed = true;
                return;
            };
            let mut init_params = MpvOpenglInitParams {
                get_proc_address: gl_get_proc_address_trampoline,
                get_proc_address_ctx: (&loader as *const GlProcLoader) as *mut c_void,
            };
            let api_type = c"opengl";
            let params = [
                MpvRenderParam {
                    param_type: MPV_RENDER_PARAM_API_TYPE,
                    data: api_type.as_ptr() as *mut c_void,
                },
                MpvRenderParam {
                    param_type: MPV_RENDER_PARAM_OPENGL_INIT_PARAMS,
                    data: (&mut init_params as *mut MpvOpenglInitParams).cast(),
                },
                MpvRenderParam {
                    param_type: MPV_RENDER_PARAM_INVALID,
                    data: std::ptr::null_mut(),
                },
            ];
            let mut rctx: *mut c_void = std::ptr::null_mut();
            let rc = unsafe {
                // libmpv calls `get_proc_address` synchronously inside `mpv_render_context_create`,
                // and we store `loader` in `st._gl_loader` so the loaded GL/EGL/GLX libraries stay
                // mapped in memory until after `mpv_render_context_free()` completes.
                (self.api.render_context_create)(&mut rctx, h as *mut c_void, params.as_ptr())
            };
            drop(handle_guard);
            if rc < 0 || rctx.is_null() {
                #[cfg(debug_assertions)]
                eprintln!("[mpv] mpv_render_context_create failed: rc={rc}");
                st.init_failed = true;
                return;
            }
            unsafe {
                let wake_ptr = Arc::as_ptr(&self.wake) as *mut c_void;
                (self.api.render_context_set_update_callback)(
                    rctx,
                    Some(mpv_update_trampoline),
                    wake_ptr,
                );
            }
            st.render_ctx = rctx;
            st._gl_loader = Some(loader);
            self.render_ready.store(true, Ordering::Release);
            self.wake.needs_frame.store(true, Ordering::Release);
            self.wake.egui_ctx.request_repaint();
        }

        // Apply any queued OS ICC profile via `mpv_render_context_set_parameter` while GL is current
        if let Some(icc_opt) = st.pending_icc_profile.take()
            && let Some(set_param) = self.api.render_context_set_parameter
        {
            let mut arr = match icc_opt {
                Some(ref bytes) if !bytes.is_empty() => MpvByteArray {
                    data: bytes.as_ptr() as *mut c_void,
                    size: bytes.len(),
                },
                _ => MpvByteArray {
                    data: std::ptr::null_mut(),
                    size: 0,
                },
            };
            unsafe {
                let _ = set_param(
                    st.render_ctx,
                    MpvRenderParam {
                        param_type: MPV_RENDER_PARAM_ICC_PROFILE,
                        data: (&mut arr as *mut MpvByteArray).cast(),
                    },
                );
            }
        }

        unsafe {
            // Save GL state that libmpv or our FBO setup modifies
            let prev_draw_fbo_id = gl.get_parameter_i32(glow::DRAW_FRAMEBUFFER_BINDING);
            let prev_read_fbo_id = gl.get_parameter_i32(glow::READ_FRAMEBUFFER_BINDING);
            let mut prev_vp = [0i32; 4];
            gl.get_parameter_i32_slice(glow::VIEWPORT, &mut prev_vp);
            let mut prev_scissor = [0i32; 4];
            gl.get_parameter_i32_slice(glow::SCISSOR_BOX, &mut prev_scissor);
            let prev_scissor_enabled = gl.is_enabled(glow::SCISSOR_TEST);
            let prev_srgb_enabled = gl.is_enabled(glow::FRAMEBUFFER_SRGB);
            let prev_active_tex = gl.get_parameter_i32(glow::ACTIVE_TEXTURE);
            let prev_tex_2d = gl.get_parameter_i32(glow::TEXTURE_BINDING_2D);
            let prev_unpack_align = gl.get_parameter_i32(glow::UNPACK_ALIGNMENT);
            let prev_unpack_row_len = gl.get_parameter_i32(glow::UNPACK_ROW_LENGTH);
            let prev_pixel_unpack_buf = gl.get_parameter_i32(glow::PIXEL_UNPACK_BUFFER_BINDING);

            // Resize offscreen FBO texture if viewport changed
            let size_changed = st.fbo.is_none() || st.fbo_w != vp.width_px || st.fbo_h != vp.height_px;
            if size_changed {
                if let Some(old_fbo) = st.fbo.take() {
                    gl.delete_framebuffer(old_fbo);
                }
                if let Some(old_tex) = st.tex.take() {
                    gl.delete_texture(old_tex);
                }
                if let Ok(fbo) = gl.create_framebuffer() {
                    if let Ok(tex) = gl.create_texture() {
                        gl.bind_texture(glow::TEXTURE_2D, Some(tex));
                        gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_MIN_FILTER, glow::LINEAR as i32);
                        gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_MAG_FILTER, glow::LINEAR as i32);
                        gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_WRAP_S, glow::CLAMP_TO_EDGE as i32);
                        gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_WRAP_T, glow::CLAMP_TO_EDGE as i32);
                        gl.tex_image_2d(
                            glow::TEXTURE_2D,
                            0,
                            glow::RGBA8 as i32,
                            vp.width_px,
                            vp.height_px,
                            0,
                            glow::RGBA,
                            glow::UNSIGNED_BYTE,
                            glow::PixelUnpackData::Slice(None),
                        );
                        gl.bind_framebuffer(glow::FRAMEBUFFER, Some(fbo));
                        gl.framebuffer_texture_2d(
                            glow::FRAMEBUFFER,
                            glow::COLOR_ATTACHMENT0,
                            glow::TEXTURE_2D,
                            Some(tex),
                            0,
                        );
                        if gl.check_framebuffer_status(glow::FRAMEBUFFER) == glow::FRAMEBUFFER_COMPLETE {
                            // Disable SCISSOR_TEST while clearing the entire offscreen FBO
                            gl.disable(glow::SCISSOR_TEST);
                            gl.clear_color(0.0, 0.0, 0.0, 1.0);
                            gl.clear(glow::COLOR_BUFFER_BIT);
                            st.fbo = Some(fbo);
                            st.tex = Some(tex);
                            st.fbo_w = vp.width_px;
                            st.fbo_h = vp.height_px;
                        } else {
                            gl.delete_texture(tex);
                            gl.delete_framebuffer(fbo);
                        }
                    } else {
                        gl.delete_framebuffer(fbo);
                    }
                }
            }

            if let Some(fbo) = st.fbo {
                let flags = (self.api.render_context_update)(st.render_ctx);
                let frame_updated = (flags & MPV_RENDER_UPDATE_FRAME) != 0;
                let has_new_frame = frame_updated
                    || self.wake.needs_frame.swap(false, Ordering::AcqRel)
                    || size_changed;

                if has_new_frame {
                    let mut mpv_fbo = MpvOpenglFbo {
                        fbo: fbo.0.get() as c_int,
                        w: st.fbo_w,
                        h: st.fbo_h,
                        internal_format: glow::RGBA8 as i32,
                    };
                    let mut flip_y: c_int = 1;
                    let mut block: c_int = 0;
                    let rparams = [
                        MpvRenderParam {
                            param_type: MPV_RENDER_PARAM_OPENGL_FBO,
                            data: (&mut mpv_fbo as *mut MpvOpenglFbo).cast(),
                        },
                        MpvRenderParam {
                            param_type: MPV_RENDER_PARAM_FLIP_Y,
                            data: (&mut flip_y as *mut c_int).cast(),
                        },
                        MpvRenderParam {
                            param_type: MPV_RENDER_PARAM_BLOCK_FOR_TARGET_TIME,
                            data: (&mut block as *mut c_int).cast(),
                        },
                        MpvRenderParam {
                            param_type: MPV_RENDER_PARAM_INVALID,
                            data: std::ptr::null_mut(),
                        },
                    ];
                    let rrc = (self.api.render_context_render)(st.render_ctx, rparams.as_ptr());
                    #[cfg(debug_assertions)]
                    if rrc < 0 {
                        eprintln!("[mpv] mpv_render_context_render failed: rc={rrc}");
                    }
                    if rrc == 0 && frame_updated {
                        (self.api.render_context_report_swap)(st.render_ctx);
                    }
                }

                // Blit our FBO onto the active egui framebuffer with exact scissor clip
                gl.color_mask(true, true, true, true);
                gl.bind_framebuffer(glow::READ_FRAMEBUFFER, Some(fbo));
                let draw_fbo = u32::try_from(prev_draw_fbo_id)
                    .ok()
                    .and_then(std::num::NonZeroU32::new)
                    .map(glow::NativeFramebuffer);
                gl.bind_framebuffer(glow::DRAW_FRAMEBUFFER, draw_fbo);
                gl.enable(glow::SCISSOR_TEST);
                gl.scissor(
                    clip.left_px,
                    clip.from_bottom_px,
                    clip.width_px,
                    clip.height_px,
                );
                gl.blit_framebuffer(
                    0,
                    0,
                    st.fbo_w,
                    st.fbo_h,
                    vp.left_px,
                    vp.from_bottom_px,
                    vp.left_px + vp.width_px,
                    vp.from_bottom_px + vp.height_px,
                    glow::COLOR_BUFFER_BIT,
                    glow::LINEAR,
                );
            }

            // Restore exact GL state for subsequent egui HUD layers
            let prev_draw_fbo = u32::try_from(prev_draw_fbo_id)
                .ok()
                .and_then(std::num::NonZeroU32::new)
                .map(glow::NativeFramebuffer);
            let prev_read_fbo = u32::try_from(prev_read_fbo_id)
                .ok()
                .and_then(std::num::NonZeroU32::new)
                .map(glow::NativeFramebuffer);
            gl.bind_framebuffer(glow::DRAW_FRAMEBUFFER, prev_draw_fbo);
            gl.bind_framebuffer(glow::READ_FRAMEBUFFER, prev_read_fbo);

            if let Ok(unit) = u32::try_from(prev_active_tex) {
                gl.active_texture(unit);
            }
            let prev_tex = u32::try_from(prev_tex_2d)
                .ok()
                .and_then(std::num::NonZeroU32::new)
                .map(glow::NativeTexture);
            gl.bind_texture(glow::TEXTURE_2D, prev_tex);
            let prev_pbo = u32::try_from(prev_pixel_unpack_buf)
                .ok()
                .and_then(std::num::NonZeroU32::new)
                .map(glow::NativeBuffer);
            gl.bind_buffer(glow::PIXEL_UNPACK_BUFFER, prev_pbo);
            if prev_unpack_align > 0 {
                gl.pixel_store_i32(glow::UNPACK_ALIGNMENT, prev_unpack_align);
            }
            if prev_unpack_row_len >= 0 {
                gl.pixel_store_i32(glow::UNPACK_ROW_LENGTH, prev_unpack_row_len);
            }
            if prev_srgb_enabled {
                gl.enable(glow::FRAMEBUFFER_SRGB);
            } else {
                gl.disable(glow::FRAMEBUFFER_SRGB);
            }
            gl.viewport(prev_vp[0], prev_vp[1], prev_vp[2], prev_vp[3]);
            gl.scissor(prev_scissor[0], prev_scissor[1], prev_scissor[2], prev_scissor[3]);
            if prev_scissor_enabled {
                gl.enable(glow::SCISSOR_TEST);
            } else {
                gl.disable(glow::SCISSOR_TEST);
            }
        }
    }

    pub fn is_render_ready(&self) -> bool {
        self.render_ready.load(Ordering::Acquire)
    }

    /// Tears down the mpv OpenGL render context (and FBO/texture when `gl` is current, e.g. from
    /// `eframe::App::on_exit`) and destroys the `mpv_handle` while holding an exclusive write lock
    /// so no concurrent FFI call can ever race with `mpv_terminate_destroy`.
    pub fn shutdown_gl(&self, gl: Option<&glow::Context>) {
        if self.destroyed.swap(true, Ordering::AcqRel) {
            return;
        }
        {
            let mut st = self.gl_state.lock().unwrap_or_else(|e| e.into_inner());
            st.init_failed = true;
            if let Some(gl) = gl {
                unsafe {
                    if let Some(fbo) = st.fbo.take() {
                        gl.delete_framebuffer(fbo);
                    }
                    if let Some(tex) = st.tex.take() {
                        gl.delete_texture(tex);
                    }
                }
            }
            if !st.render_ctx.is_null() {
                unsafe {
                    (self.api.render_context_set_update_callback)(
                        st.render_ctx,
                        None,
                        std::ptr::null_mut(),
                    );
                    (self.api.render_context_free)(st.render_ctx);
                }
                st.render_ctx = std::ptr::null_mut();
            }
            // Drop GL/EGL/GLX library handles ONLY AFTER `mpv_render_context_free()` finishes!
            st._gl_loader = None;
        }
        let handle_opt = self
            .handle
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if let Some(h) = handle_opt {
            unsafe {
                (self.api.terminate_destroy)(h as *mut c_void);
            }
        }
    }

    pub fn shutdown(&self) {
        self.shutdown_gl(None);
    }
}

struct PendingLoad {
    path: PathBuf,
    start_sec: f64,
    audio_index_0based: usize,
    external_sub: Option<PathBuf>,
    embedded_sub_0based: Option<usize>,
    style: SubtitleStyle,
}

/// Computes the effective `(deband, sharpen)` post-processing parameters from Color settings,
/// Upscale Studio settings, and A/B bypass state so both panels compose deterministically.
pub fn compute_effective_post_process(
    color: &VideoColorSettings,
    upscale: &LocalUpscaleSettings,
    ab_bypass: bool,
) -> (bool, f32) {
    if ab_bypass {
        return (false, 0.0);
    }
    let upscale_active = upscale.is_active();
    let want_deband = color.deband || (upscale_active && upscale.deband);
    let color_sharpen = if color.sharpen.is_finite() {
        color.sharpen.clamp(0.0, 1.5)
    } else {
        0.0
    };
    let upscale_sharpen = if upscale_active && upscale.sharpen.is_finite() {
        upscale.sharpen.clamp(0.0, 1.0)
    } else {
        0.0
    };
    let total_sharpen = (color_sharpen + upscale_sharpen).clamp(0.0, 1.5);
    (want_deband, total_sharpen)
}

pub struct LocalMpvPlayer {
    shared: Arc<MpvShared>,
    pub loaded_path: Option<PathBuf>,
    pending_load: Option<PendingLoad>,
    pub volume: f64,
    pub muted: bool,
    pub speed: f64,
    pub audio_mix: AudioMixMode,
    pub night_mode: bool,
    pub audio_delay_ms: i32,
    pub sub_delay_ms: i32,
    pub aspect_override: String,
    pub deinterlace: bool,
    pub hwdec_enabled: bool,
    pub active_upscale_shaders: usize,
    pub upscale_auto_skipped_4k: bool,
    pub snapshot: LocalPlaybackSnapshot,
    // Unified post-processing state so `apply_color_settings` and `apply_upscale_settings`
    // compose `deband`/`sharpen` deterministically via `compute_effective_post_process`.
    last_color: VideoColorSettings,
    last_upscale_effective: LocalUpscaleSettings,
    last_ab_bypass: bool,
    // Track last external subtitle path and its mpv track `sid` so switching away/back
    // selects or removes ONLY our external track (never calling bare `sub-remove` on embedded subs).
    last_external_sub_added: Option<(PathBuf, Option<i64>)>,
}

/// Sets `LC_NUMERIC` to `"C"` ONCE during single-threaded startup in `main()` before spawning
/// worker threads (`setlocale` is POSIX MT-Unsafe), ensuring `libmpv`'s `mpv_create()` succeeds
/// on comma-decimal locales (`cs_CZ.UTF-8`, `de_DE.UTF-8`).
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub fn ensure_c_numeric_locale_startup() {
    #[cfg(target_os = "linux")]
    const LC_NUMERIC: c_int = 1;
    #[cfg(target_os = "macos")]
    const LC_NUMERIC: c_int = 4;

    unsafe extern "C" {
        fn setlocale(category: c_int, locale: *const c_char) -> *const c_char;
    }
    unsafe {
        setlocale(LC_NUMERIC, c"C".as_ptr());
    }
}

impl LocalMpvPlayer {
    pub fn new(lib_path: PathBuf, egui_ctx: egui::Context) -> Result<Self, String> {
        let api = MpvApi::load(&lib_path)?;
        let handle = unsafe { (api.create)() };
        if handle.is_null() {
            return Err("mpv_create() returned null.".to_string());
        }

        let shared = Arc::new(MpvShared {
            handle: RwLock::new(Some(handle as usize)),
            event_lock: Mutex::new(()),
            wake: Arc::new(WakeCtx {
                needs_frame: AtomicBool::new(false),
                egui_ctx,
            }),
            gl_state: Mutex::new(GlRenderState {
                render_ctx: std::ptr::null_mut(),
                _gl_loader: None,
                fbo: None,
                tex: None,
                fbo_w: 0,
                fbo_h: 0,
                init_failed: false,
                pending_icc_profile: None,
            }),
            last_error: Mutex::new(None),
            render_ready: AtomicBool::new(false),
            destroyed: AtomicBool::new(false),
            api,
        });

        // Reference-grade playback + tear-free VSync pacing + HDR tone-mapping
        shared.set_opt("vo", "libmpv");
        shared.set_opt("hwdec", "auto-safe");
        shared.set_opt("video-sync", "display-resample");
        shared.set_opt("interpolation", "yes");
        shared.set_opt("tscale", "oversample");
        shared.set_opt("tone-mapping", HdrToneMapping::Bt2390.mpv_value());
        shared.set_opt("tone-mapping-desaturate", "0.75");
        shared.set_opt("hdr-compute-peak", "yes");
        shared.set_opt("keep-open", "yes");
        shared.set_opt("osc", "no");
        shared.set_opt("osd-level", "0");
        shared.set_opt("sub-auto", "no");
        shared.set_opt("cache", "yes");
        shared.set_opt("demuxer-max-bytes", "128MiB");
        shared.set_opt("audio-pitch-correction", "yes");
        shared.set_opt("audio-channels", "auto-safe");
        shared.set_opt("audio-normalize-downmix", "yes");
        shared.set_opt("stop-screensaver", "yes");
        shared.set_opt("ytdl", "no");

        let rc = unsafe { (shared.api.initialize)(handle) };
        if rc < 0 {
            shared.shutdown();
            return Err(format!("mpv_initialize() failed with error code {rc}"));
        }

        Ok(Self {
            shared,
            loaded_path: None,
            pending_load: None,
            volume: 100.0,
            muted: false,
            speed: 1.0,
            audio_mix: AudioMixMode::Auto,
            night_mode: false,
            audio_delay_ms: 0,
            sub_delay_ms: 0,
            aspect_override: "-1".to_string(),
            deinterlace: false,
            hwdec_enabled: true,
            active_upscale_shaders: 0,
            upscale_auto_skipped_4k: false,
            snapshot: LocalPlaybackSnapshot {
                volume: 100.0,
                ..Default::default()
            },
            last_color: VideoColorSettings::default(),
            last_upscale_effective: LocalUpscaleSettings::default(),
            last_ab_bypass: false,
            last_external_sub_added: None,
        })
    }

    pub fn shared(&self) -> Arc<MpvShared> {
        Arc::clone(&self.shared)
    }

    fn reset_per_file_snapshot(&mut self) {
        self.snapshot.time_pos = 0.0;
        self.snapshot.duration = 0.0;
        self.snapshot.eof_reached = false;
        self.snapshot.fps = 0.0;
        self.snapshot.dropped_frames = 0;
        self.snapshot.video_bitrate = 0.0;
        self.snapshot.audio_bitrate = 0.0;
        self.snapshot.primaries.clear();
        self.snapshot.video_width = 0;
        self.snapshot.video_height = 0;
        self.snapshot.audio_src_channels = 0;
        self.snapshot.audio_out_channels = 0;
        self.last_external_sub_added = None;
    }

    pub fn load_file(
        &mut self,
        path: &Path,
        start_sec: f64,
        audio_index_0based: usize,
        external_sub: Option<&Path>,
        embedded_sub_0based: Option<usize>,
        style: &SubtitleStyle,
    ) {
        self.reset_per_file_snapshot();
        self.loaded_path = Some(path.to_path_buf());
        let safe_start = if start_sec.is_finite() { start_sec.max(0.0) } else { 0.0 };
        let req = PendingLoad {
            path: path.to_path_buf(),
            start_sec: safe_start,
            audio_index_0based,
            external_sub: external_sub.map(Path::to_path_buf),
            embedded_sub_0based,
            style: style.clone(),
        };
        if self.shared.is_render_ready() {
            self.pending_load = None;
            self.execute_load(&req);
        } else {
            self.pending_load = Some(req);
            self.shared.wake.egui_ctx.request_repaint();
        }
    }

    pub fn flush_pending_load(&mut self) {
        if self.shared.is_render_ready()
            && let Some(req) = self.pending_load.take()
        {
            self.execute_load(&req);
        }
    }

    fn execute_load(&mut self, req: &PendingLoad) {
        self.apply_subtitle_style(&req.style);
        self.shared.set_prop_f64("volume", self.volume);
        self.shared.set_prop_bool("mute", self.muted);
        self.shared.set_prop_f64("speed", self.speed);
        self.shared.set_prop_f64("audio-delay", self.audio_delay_ms as f64 / 1000.0);
        self.shared.set_prop_f64("sub-delay", self.sub_delay_ms as f64 / 1000.0);
        self.shared
            .set_prop_str("aid", &(req.audio_index_0based + 1).to_string());
        self.shared.command(&["change-list", "sub-files", "clr", ""]);
        if let Some(ext) = &req.external_sub {
            // Use `change-list sub-files append` (immune to `:`/`:` path splitting on Unix/Windows!)
            // and prefer external subtitle cleanly via `sub-file-paths` / `sid=auto` (falling back
            // to `sub-add` if needed via `set_subtitle_external`).
            let ext_str = ext.to_string_lossy().into_owned();
            self.shared.command(&["change-list", "sub-files", "append", &ext_str]);
            self.shared.set_prop_str("sid", "auto");
            self.last_external_sub_added = Some((ext.clone(), None));
        } else if let Some(sub_idx) = req.embedded_sub_0based {
            self.shared.set_prop_str("sid", &(sub_idx + 1).to_string());
            self.last_external_sub_added = None;
        } else {
            self.shared.set_prop_str("sid", "no");
            self.last_external_sub_added = None;
        }
        if req.start_sec.is_finite() && req.start_sec > 0.5 {
            self.shared.set_prop_str("start", &format!("{:.2}", req.start_sec));
        } else {
            self.shared.set_prop_str("start", "0");
        }
        self.shared.set_prop_bool("pause", false);
        let p_str = req.path.to_string_lossy().into_owned();
        self.shared.command(&["loadfile", &p_str, "replace"]);
    }

    pub fn toggle_pause(&self) {
        let paused = self
            .shared
            .get_prop_bool_cstr(c"pause")
            .unwrap_or(self.snapshot.paused);
        self.shared.set_prop_bool("pause", !paused);
    }

    pub fn set_paused(&self, paused: bool) {
        self.shared.set_prop_bool("pause", paused);
    }

    pub fn stop(&mut self) {
        self.pending_load = None;
        self.shared.command(&["stop"]);
        self.loaded_path = None;
        self.snapshot.paused = true;
        self.reset_per_file_snapshot();
    }

    pub fn seek_absolute(&self, sec: f64) {
        if !sec.is_finite() {
            return;
        }
        let s = format!("{:.2}", sec.max(0.0));
        self.shared.command_async(&["seek", &s, "absolute"]);
    }

    pub fn seek_relative(&self, delta_sec: f64) {
        if !delta_sec.is_finite() {
            return;
        }
        let s = format!("{delta_sec:.2}");
        self.shared.command_async(&["seek", &s, "relative"]);
    }

    pub fn frame_step(&self) {
        self.shared.command_async(&["frame-step"]);
    }

    pub fn frame_back_step(&self) {
        self.shared.command_async(&["frame-back-step"]);
    }

    pub fn set_volume(&mut self, vol: f64) {
        if !vol.is_finite() {
            return;
        }
        self.volume = vol.clamp(0.0, 150.0);
        self.shared.set_prop_f64("volume", self.volume);
    }

    pub fn set_muted(&mut self, muted: bool) {
        self.muted = muted;
        self.shared.set_prop_bool("mute", muted);
    }

    pub fn set_speed(&mut self, speed: f64) {
        if !speed.is_finite() {
            return;
        }
        self.speed = speed.clamp(0.5, 2.5);
        self.shared.set_prop_f64("speed", self.speed);
    }

    pub fn set_audio_track(&self, audio_index_0based: usize) {
        self.shared.set_prop_str("aid", &(audio_index_0based + 1).to_string());
    }

    pub fn set_subtitle_off(&self) {
        self.shared.set_prop_str("sid", "no");
    }

    pub fn set_subtitle_embedded(&self, sub_index_0based: usize) {
        self.shared.set_prop_str("sid", &(sub_index_0based + 1).to_string());
    }

    /// Looks up an already-loaded external subtitle track in mpv's `track-list` by path,
    /// returning its exact numeric `sid` so we never confuse external tracks with embedded tracks.
    fn find_external_sub_sid(&self, target_path: &Path) -> Option<i64> {
        let count = self.shared.get_prop_i64_cstr(c"track-list/count")?;
        let target_norm = clean_abs_path(target_path.to_path_buf());
        for i in 0..count.clamp(0, 128) {
            let Ok(ty_key) = CString::new(format!("track-list/{i}/type")) else {
                continue;
            };
            if self.shared.get_prop_string_cstr(&ty_key).as_deref() != Some("sub") {
                continue;
            }
            let Ok(ext_key) = CString::new(format!("track-list/{i}/external")) else {
                continue;
            };
            if !self.shared.get_prop_bool_cstr(&ext_key).unwrap_or(false) {
                continue;
            }
            let Ok(fn_key) = CString::new(format!("track-list/{i}/external-filename")) else {
                continue;
            };
            let Some(ext_fn) = self.shared.get_prop_string_cstr(&fn_key) else {
                continue;
            };
            let ext_norm = clean_abs_path(PathBuf::from(&ext_fn));
            let matches = ext_norm == target_norm
                || Path::new(&ext_fn) == target_path
                || (cfg!(windows)
                    && ext_norm
                        .to_string_lossy()
                        .eq_ignore_ascii_case(&target_norm.to_string_lossy()));
            if matches
                && let Ok(id_key) = CString::new(format!("track-list/{i}/id"))
                && let Some(id) = self.shared.get_prop_i64_cstr(&id_key)
                && id > 0
            {
                return Some(id);
            }
        }
        None
    }

    pub fn set_subtitle_external(&mut self, utf8_srt_path: &Path) {
        // 1. If this exact external subtitle is already loaded in mpv, explicitly select its
        //    exact external `sid` (never `sid=auto`, which could pick an embedded track!).
        if let Some((ref prev_path, prev_sid)) = self.last_external_sub_added
            && prev_path == utf8_srt_path
            && let Some(sid) = prev_sid.or_else(|| self.find_external_sub_sid(utf8_srt_path))
        {
            self.shared.set_prop_str("sid", &sid.to_string());
            if self.shared.get_prop_i64_cstr(c"sid") == Some(sid) {
                self.last_external_sub_added = Some((utf8_srt_path.to_path_buf(), Some(sid)));
                return;
            }
        } else if let Some(existing_sid) = self.find_external_sub_sid(utf8_srt_path) {
            self.shared.set_prop_str("sid", &existing_sid.to_string());
            if self.shared.get_prop_i64_cstr(c"sid") == Some(existing_sid) {
                self.last_external_sub_added =
                    Some((utf8_srt_path.to_path_buf(), Some(existing_sid)));
                return;
            }
        }

        // 2. Remove ONLY the previously added external subtitle track by its explicit numeric ID
        //    (never bare `sub-remove`, which would delete a currently selected embedded track!).
        if let Some((ref prev_path, prev_sid)) = self.last_external_sub_added
            && let Some(old_sid) = prev_sid.or_else(|| self.find_external_sub_sid(prev_path))
        {
            self.shared
                .command(&["sub-remove", &old_sid.to_string()]);
        }

        // 3. Load and immediately select the new UTF-8 `.srt` track, recording its exact `sid`.
        let p_str = utf8_srt_path.to_string_lossy().into_owned();
        if self.shared.command(&["sub-add", &p_str, "select"]) {
            let new_sid = self
                .find_external_sub_sid(utf8_srt_path)
                .or_else(|| self.shared.get_prop_i64_cstr(c"sid").filter(|&id| id > 0));
            self.last_external_sub_added = Some((utf8_srt_path.to_path_buf(), new_sid));
        }
    }

    fn sync_deband_and_sharpen(&self) {
        let (want_deband, total_sharpen) = compute_effective_post_process(
            &self.last_color,
            &self.last_upscale_effective,
            self.last_ab_bypass,
        );
        self.shared.set_prop_bool("deband", want_deband);
        if want_deband {
            self.shared.set_prop_str("deband-iterations", "2");
            self.shared.set_prop_str("deband-threshold", "35");
            self.shared.set_prop_str("deband-range", "20");
            self.shared.set_prop_str("deband-grain", "6");
        }
        self.shared.set_prop_f64("sharpen", total_sharpen as f64);
    }

    pub fn set_audio_delay_ms(&mut self, ms: i32) {
        self.audio_delay_ms = ms.clamp(-5000, 5000);
        self.shared.set_prop_f64("audio-delay", self.audio_delay_ms as f64 / 1000.0);
    }

    pub fn set_sub_delay_ms(&mut self, ms: i32) {
        self.sub_delay_ms = ms.clamp(-10000, 10000);
        self.shared.set_prop_f64("sub-delay", self.sub_delay_ms as f64 / 1000.0);
    }

    /// Rebuilds the combined `audio-channels` + `af` chain so Speaker Mix (5.1->2.0 Dialogue+)
    /// and Night Mode (`dynaudnorm`) compose cleanly without overwriting each other.
    fn rebuild_audio_chain(&self) {
        let ch_opt = match self.audio_mix {
            AudioMixMode::Auto => "auto-safe",
            AudioMixMode::StereoDialogue | AudioMixMode::StereoFlat => "stereo",
        };
        self.shared.set_prop_str("audio-channels", ch_opt);

        let mut filters: Vec<&str> = Vec::new();
        if self.audio_mix == AudioMixMode::StereoDialogue {
            filters.push(DIALOGUE_DOWNMIX_AF);
        }
        if self.night_mode {
            filters.push("dynaudnorm=f=150:g=15:p=0.9");
        }
        if filters.is_empty() {
            self.shared.set_prop_str("af", "");
        } else {
            let chain = format!("lavfi=[{}]", filters.join(","));
            self.shared.set_prop_str("af", &chain);
        }
    }

    pub fn set_audio_mix(&mut self, mode: AudioMixMode) {
        self.audio_mix = mode;
        self.rebuild_audio_chain();
    }

    /// Toggles Night Mode (FFmpeg dynamic audio normalization — tames loud explosions, boosts dialogue).
    pub fn set_night_mode(&mut self, enabled: bool) {
        self.night_mode = enabled;
        self.rebuild_audio_chain();
    }

    pub fn set_aspect_override(&mut self, aspect: &str) {
        self.aspect_override = aspect.to_string();
        self.shared.set_prop_str("video-aspect-override", aspect);
    }

    pub fn set_deinterlace(&mut self, enabled: bool) {
        self.deinterlace = enabled;
        self.shared.set_prop_bool("deinterlace", enabled);
    }

    pub fn set_hwdec_enabled(&mut self, enabled: bool) {
        self.hwdec_enabled = enabled;
        self.shared
            .set_prop_str("hwdec", if enabled { "auto-safe" } else { "no" });
    }

    /// Applies real-time GPU HDR tone-mapping, monitor gamut/ICC management, and picture EQ filters
    /// directly via libmpv OpenGL shaders (zero restart, zero CPU overhead).
    pub fn apply_color_settings(&mut self, cfg: &VideoColorSettings) {
        self.shared
            .set_prop_str("tone-mapping", cfg.tone_mapping.mpv_value());
        self.shared
            .set_prop_bool("hdr-compute-peak", cfg.hdr_compute_peak);
        if cfg.target_peak == 0 {
            self.shared.set_prop_str("target-peak", "auto");
        } else {
            self.shared
                .set_prop_str("target-peak", &cfg.target_peak.clamp(100, 600).to_string());
        }
        self.shared
            .set_prop_f64("tone-mapping-desaturate", cfg.desaturate.clamp(0.0, 1.0) as f64);

        match cfg.target_gamut {
            TargetGamut::Auto => {
                self.shared.set_icc_profile_bytes(None);
                self.shared.set_prop_str("target-prim", "auto");
            }
            TargetGamut::IccAuto => {
                // Under `vo=libmpv`, `icc-profile-auto` is a no-op; pass the OS display ICC
                // profile bytes via `MPV_RENDER_PARAM_ICC_PROFILE`, falling back cleanly to
                // Rec.709/sRGB gamut clamping when no OS ICC file is available.
                if let Some(icc_bytes) = load_os_display_icc_profile() {
                    self.shared.set_prop_str("target-prim", "auto");
                    self.shared.set_icc_profile_bytes(Some(icc_bytes));
                } else {
                    self.shared.set_icc_profile_bytes(None);
                    self.shared.set_prop_str("target-prim", "bt.709");
                }
            }
            TargetGamut::Srgb709 => {
                self.shared.set_icc_profile_bytes(None);
                self.shared.set_prop_str("target-prim", "bt.709");
            }
            TargetGamut::DciP3 => {
                self.shared.set_icc_profile_bytes(None);
                self.shared.set_prop_str("target-prim", "dci-p3");
            }
        }

        self.shared
            .set_prop_f64("brightness", cfg.brightness.clamp(-100, 100) as f64);
        self.shared
            .set_prop_f64("contrast", cfg.contrast.clamp(-100, 100) as f64);
        self.shared
            .set_prop_f64("saturation", cfg.saturation.clamp(-100, 100) as f64);
        self.shared
            .set_prop_f64("gamma", cfg.gamma.clamp(-100, 100) as f64);
        self.shared
            .set_prop_f64("hue", cfg.hue.clamp(-100, 100) as f64);
        self.last_color = cfg.clone();
        self.sync_deband_and_sharpen();
    }

    /// Applies real-time GPU neural/analytical upscaling (`glsl-shaders`, EWA Lanczos, sigmoid,
    /// deband, auto-deinterlace) directly via `libmpv` OpenGL shaders — zero playback restart!
    ///
    /// When `ab_bypass` is true (user holding/toggling `U` for A/B comparison), all enhancement
    /// shaders are temporarily bypassed to raw bilinear scaling so the improvement can be verified live.
    #[allow(clippy::too_many_arguments)]
    pub fn apply_upscale_settings(
        &mut self,
        cfg: &LocalUpscaleSettings,
        color: &VideoColorSettings,
        caps: &GpuCapabilities,
        temp_dir: &Path,
        ab_bypass: bool,
        src_w: u32,
        src_h: u32,
    ) {
        self.last_color = color.clone();
        self.last_ab_bypass = ab_bypass;

        let effective_w = if src_w > 0 {
            src_w
        } else {
            self.snapshot.video_width.max(0) as u32
        };
        let effective_h = if src_h > 0 {
            src_h
        } else {
            self.snapshot.video_height.max(0) as u32
        };
        let is_native_4k = effective_w >= 3760 || effective_h >= 2080;
        let auto_skip = cfg.smart_auto_skip_4k && is_native_4k && cfg.preset != UpscalePreset::Off;
        self.upscale_auto_skipped_4k = auto_skip && !ab_bypass;

        // Always clear existing shader chain cleanly via `change-list` (safe with Windows paths)
        self.shared.command(&["change-list", "glsl-shaders", "clr", ""]);
        self.active_upscale_shaders = 0;

        if ab_bypass {
            self.last_upscale_effective = LocalUpscaleSettings::for_preset(UpscalePreset::Off);
            self.shared.set_prop_str("scale", "bilinear");
            self.shared.set_prop_str("cscale", "bilinear");
            self.shared.set_prop_str("dscale", "bilinear");
            self.shared.set_prop_bool("sigmoid-upscaling", false);
            self.shared.set_prop_bool("correct-downscaling", false);
            self.shared.set_prop_bool("linear-downscaling", false);
            self.sync_deband_and_sharpen();
            return;
        }

        if cfg.preset == UpscalePreset::Off || auto_skip {
            self.last_upscale_effective = LocalUpscaleSettings::for_preset(UpscalePreset::Off);
            self.shared.set_prop_str("scale", "spline36");
            self.shared.set_prop_str("cscale", "spline36");
            self.shared.set_prop_str("dscale", "mitchell");
            self.shared.set_prop_bool("sigmoid-upscaling", false);
            self.shared.set_prop_bool("correct-downscaling", true);
            self.shared.set_prop_bool("linear-downscaling", false);
            self.sync_deband_and_sharpen();
            if !self.deinterlace {
                self.shared.set_prop_str("deinterlace", "no");
            }
            return;
        }

        self.last_upscale_effective = cfg.clone();
        // High-precision analytical base (also serves as post-scaler after 2x neural shaders)
        self.shared.set_prop_str("scale", "ewa_lanczossharp");
        self.shared.set_prop_str(
            "cscale",
            if caps.tier == GpuTier::Low {
                "spline36"
            } else {
                "ewa_lanczos"
            },
        );
        self.shared.set_prop_str("dscale", "mitchell");
        self.shared.set_prop_bool("correct-downscaling", true);
        self.shared.set_prop_bool("linear-downscaling", true);
        self.shared.set_prop_bool("sigmoid-upscaling", true);

        // Stage & append curated neural GLSL shaders (`FSRCNNX` / `ArtCNN` / `KrigBilateral`)
        let shaders = stage_mpv_shaders(temp_dir, cfg, caps);
        for shader_path in &shaders {
            let p_str = shader_path.to_string_lossy().into_owned();
            if self
                .shared
                .command(&["change-list", "glsl-shaders", "append", &p_str])
            {
                self.active_upscale_shaders += 1;
            }
        }

        self.sync_deband_and_sharpen();

        if !self.deinterlace {
            self.shared
                .set_prop_str("deinterlace", if cfg.auto_deinterlace { "auto" } else { "no" });
        }
    }

    pub fn apply_subtitle_style(&self, style: &SubtitleStyle) {
        if let Some(parent) = style.custom_font_path.as_ref().and_then(|p| p.parent()) {
            self.shared.set_prop_str("sub-fonts-dir", &parent.to_string_lossy());
        } else {
            self.shared.set_prop_str("sub-fonts-dir", "");
        }
        let font = style.sanitized_font_name();
        if !font.is_empty() {
            self.shared.set_prop_str("sub-font", &font);
        }
        // Scale ASS/mpv sub-font-size proportionally (mpv default 55 ≈ 22pt cinema)
        let mpv_sz = ((style.font_size.clamp(12, 48) as f64) * 2.25).round();
        self.shared.set_prop_f64("sub-font-size", mpv_sz);
        self.shared.set_prop_bool("sub-bold", style.bold);
        let [r, g, b] = style.color_rgb;
        self.shared
            .set_prop_str("sub-color", &format!("#{r:02X}{g:02X}{b:02X}"));
        match style.bg_style {
            SubtitleBgStyle::OutlineShadow => {
                self.shared.set_prop_str("sub-border-style", "outline-and-shadow");
                self.shared.set_prop_str("sub-shadow-color", "#A0000000");
                self.shared.set_prop_str("sub-back-color", "#A0000000");
                self.shared.set_prop_f64("sub-border-size", (style.outline as f64) * 1.4);
                self.shared.set_prop_f64("sub-shadow-offset", 1.5);
            }
            SubtitleBgStyle::OpaqueBox => {
                self.shared.set_prop_str("sub-border-style", "background-box");
                self.shared.set_prop_str("sub-back-color", "#B8000000");
                self.shared.set_prop_f64("sub-border-size", (style.outline as f64).max(1.0) * 1.2);
                self.shared.set_prop_f64("sub-shadow-offset", 0.0);
            }
        }
        let pos_pct = (100.0 - (style.margin_v.clamp(8, 90) as f64 * 0.22)).clamp(75.0, 98.0);
        self.shared.set_prop_f64("sub-pos", pos_pct);
    }

    pub fn screenshot_to_file(&self, out_path: &Path) -> bool {
        let s = out_path.to_string_lossy().into_owned();
        self.shared.command(&["screenshot-to-file", &s, "subtitles"])
    }

    pub fn take_last_error(&self) -> Option<String> {
        self.shared.take_last_error()
    }

    pub fn drain_events(&self) {
        self.shared.drain_events();
    }

    pub fn poll_snapshot(&mut self) -> &LocalPlaybackSnapshot {
        self.shared.drain_events();
        if let Some(t) = self.shared.get_prop_f64_cstr(c"time-pos") {
            self.snapshot.time_pos = t.max(0.0);
        }
        if let Some(d) = self.shared.get_prop_f64_cstr(c"duration") {
            self.snapshot.duration = d.max(0.0);
        }
        if let Some(p) = self.shared.get_prop_bool_cstr(c"pause") {
            self.snapshot.paused = p;
        }
        self.snapshot.eof_reached = self.shared.get_prop_bool_cstr(c"eof-reached").unwrap_or(false);
        if let Some(fps) = self
            .shared
            .get_prop_f64_cstr(c"estimated-vf-fps")
            .or_else(|| self.shared.get_prop_f64_cstr(c"container-fps"))
        {
            self.snapshot.fps = fps;
        }
        self.snapshot.dropped_frames = self
            .shared
            .get_prop_i64_cstr(c"frame-drop-count")
            .unwrap_or(0);
        self.snapshot.hwdec_current = self
            .shared
            .get_prop_string_cstr(c"hwdec-current")
            .unwrap_or_default();
        self.snapshot.video_bitrate = self.shared.get_prop_f64_cstr(c"video-bitrate").unwrap_or(0.0);
        self.snapshot.audio_bitrate = self.shared.get_prop_f64_cstr(c"audio-bitrate").unwrap_or(0.0);
        self.snapshot.primaries = self
            .shared
            .get_prop_string_cstr(c"video-params/primaries")
            .unwrap_or_default();
        self.snapshot.video_width = self
            .shared
            .get_prop_i64_cstr(c"video-params/w")
            .unwrap_or(self.snapshot.video_width);
        self.snapshot.video_height = self
            .shared
            .get_prop_i64_cstr(c"video-params/h")
            .unwrap_or(self.snapshot.video_height);
        self.snapshot.audio_src_channels = self
            .shared
            .get_prop_i64_cstr(c"audio-params/channel-count")
            .unwrap_or(0);
        self.snapshot.audio_out_channels = self
            .shared
            .get_prop_i64_cstr(c"audio-out-params/channel-count")
            .unwrap_or(0);
        self.snapshot.volume = self.volume;
        self.snapshot.muted = self.muted;
        &self.snapshot
    }

    pub fn shutdown_gl(&self, gl: Option<&glow::Context>) {
        self.shared.shutdown_gl(gl);
    }

    pub fn shutdown(&self) {
        self.shared.shutdown();
    }
}

impl Drop for LocalMpvPlayer {
    fn drop(&mut self) {
        self.shared.shutdown();
    }
}

// =============================================================================
// Portable libmpv discovery & 1-click Windows downloader
// =============================================================================

fn is_same_dir_as_cwd(dir: &Path, cwd_canon: Option<&Path>) -> bool {
    let Some(cwd) = cwd_canon else {
        return false;
    };
    let dir_canon = fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
    #[cfg(windows)]
    {
        dir_canon
            .to_string_lossy()
            .eq_ignore_ascii_case(&cwd.to_string_lossy())
    }
    #[cfg(not(windows))]
    {
        dir_canon == cwd
    }
}

/// Discovers an installed `libmpv` v2 shared library using ONLY explicit trusted directories and
/// filesystem `is_file()` checks — NEVER invoking `LoadLibrary`/`dlopen` on bare names or
/// searching `current_dir()`, eliminating Windows DLL search-order hijacking.
pub fn find_mpv_library() -> Option<PathBuf> {
    // Only load libmpv v2 libraries (libmpv v1 has a different `mpv_opengl_init_params` ABI!)
    #[cfg(windows)]
    let names: &[&str] = &["libmpv-2.dll", "mpv-2.dll"];
    #[cfg(target_os = "macos")]
    let names: &[&str] = &["libmpv.2.dylib", "libmpv.dylib"];
    #[cfg(all(not(windows), not(target_os = "macos")))]
    let names: &[&str] = &["libmpv.so.2", "libmpv.so"];

    let cwd_canon = std::env::current_dir()
        .ok()
        .map(|d| fs::canonicalize(&d).unwrap_or(d));

    // Trusted application directories (exe dir + user fallback dir)
    let mut search_dirs: Vec<PathBuf> = Vec::new();
    if let Ok(exe) = std::env::current_exe()
        && let Some(p) = exe.parent()
    {
        search_dirs.push(p.to_path_buf());
    }
    let fallback = get_ffmpeg_user_fallback_dir();
    if !search_dirs.contains(&fallback) {
        search_dirs.push(fallback);
    }

    #[cfg(target_os = "macos")]
    {
        search_dirs.push(PathBuf::from("/opt/homebrew/lib"));
        search_dirs.push(PathBuf::from("/usr/local/lib"));
    }
    #[cfg(all(not(windows), not(target_os = "macos")))]
    {
        search_dirs.push(PathBuf::from("/usr/lib/x86_64-linux-gnu"));
        search_dirs.push(PathBuf::from("/usr/lib/aarch64-linux-gnu"));
        search_dirs.push(PathBuf::from("/usr/lib64"));
        search_dirs.push(PathBuf::from("/usr/lib"));
        search_dirs.push(PathBuf::from("/lib/x86_64-linux-gnu"));
        search_dirs.push(PathBuf::from("/lib/aarch64-linux-gnu"));
    }

    for dir in &search_dirs {
        for &name in names {
            let cand = dir.join(name);
            if cand.is_file() {
                return Some(clean_abs_path(cand));
            }
        }
    }

    // Search explicit absolute directories from PATH (Windows) or {DY,}LD_LIBRARY_PATH (Unix),
    // strictly skipping relative entries and `current_dir()` to prevent DLL/SO hijacking.
    #[cfg(windows)]
    let env_key = "PATH";
    #[cfg(target_os = "macos")]
    let env_key = "DYLD_LIBRARY_PATH";
    #[cfg(all(not(windows), not(target_os = "macos")))]
    let env_key = "LD_LIBRARY_PATH";

    if let Some(var_val) = std::env::var_os(env_key) {
        for dir in std::env::split_paths(&var_val) {
            if !dir.is_absolute() || is_same_dir_as_cwd(&dir, cwd_canon.as_deref()) {
                continue;
            }
            for &name in names {
                let cand = dir.join(name);
                if cand.is_file() {
                    return Some(clean_abs_path(cand));
                }
            }
        }
    }

    // On Linux, parse `ldconfig -p` to locate distro-specific multiarch library paths without
    // needlessly `dlopen`+`dlclose`ing libmpv during mere existence checks.
    #[cfg(all(not(windows), not(target_os = "macos")))]
    {
        use std::process::{Command, Stdio};
        let mut cmd = Command::new("ldconfig");
        cmd.arg("-p").stdout(Stdio::piped()).stderr(Stdio::null());
        if let Ok(out) =
            crate::ffmpeg::run_cmd_output_with_timeout(&mut cmd, Duration::from_secs(2), None)
            && out.status.success()
        {
            let listing = String::from_utf8_lossy(&out.stdout);
            for &name in names {
                for line in listing.lines() {
                    let trimmed = line.trim();
                    if !trimmed.starts_with(name) {
                        continue;
                    }
                    if let Some((_, rhs)) = trimmed.split_once("=>") {
                        let cand = PathBuf::from(rhs.trim());
                        if cand.is_absolute()
                            && cand.is_file()
                            && cand
                                .parent()
                                .is_none_or(|p| !is_same_dir_as_cwd(p, cwd_canon.as_deref()))
                        {
                            return Some(clean_abs_path(cand));
                        }
                    }
                }
            }
        }
    }

    None
}

pub fn mpv_install_hint_for_os() -> &'static str {
    #[cfg(windows)]
    {
        "1-click portable download (~30 MB, saves libmpv-2.dll next to txcaster.exe)"
    }
    #[cfg(target_os = "macos")]
    {
        "Install via Homebrew: brew install mpv"
    }
    #[cfg(all(not(windows), not(target_os = "macos")))]
    {
        "Install libmpv2: sudo apt install libmpv2  (or sudo dnf install mpv-libs / sudo pacman -S mpv)"
    }
}

pub fn can_auto_download_mpv() -> bool {
    cfg!(windows)
}

const MAX_MPV_DOWNLOAD_BYTES: u64 = 128 * 1024 * 1024;
const MAX_EXTRACTED_MPV_DLL_BYTES: u64 = 256 * 1024 * 1024;

/// Strict redirect & download host allowlist for Windows libmpv GitHub release assets.
pub(crate) fn is_allowed_mpv_download_host(host: &str) -> bool {
    let h = host.trim().trim_end_matches('.').to_ascii_lowercase();
    matches!(
        h.as_str(),
        "github.com"
            | "objects.githubusercontent.com"
            | "release-assets.githubusercontent.com"
            | "codeload.github.com"
    )
}

#[derive(serde::Deserialize)]
struct GhRelease {
    assets: Vec<GhAsset>,
}

#[derive(serde::Deserialize)]
struct GhAsset {
    name: String,
    browser_download_url: String,
    #[serde(default)]
    digest: Option<String>,
}

struct MpvDownloadCandidate {
    url: String,
    expected_sha256: Option<String>,
}

fn parse_github_asset_sha256(digest: Option<&str>) -> Option<String> {
    let raw = digest?.trim();
    let hex = raw.strip_prefix("sha256:")?;
    parse_sha256_hex(hex)
}

fn is_allowed_mpv_download_url(raw_url: &str) -> bool {
    Url::parse(raw_url)
        .ok()
        .is_some_and(|u| u.scheme() == "https" && u.host_str().is_some_and(is_allowed_mpv_download_host))
}

fn resolve_windows_mpv_download_urls(client: &Client, arch_key: &str) -> Vec<MpvDownloadCandidate> {
    let want_prefix = if arch_key == "arm64" {
        "mpv-dev-aarch64-"
    } else {
        "mpv-dev-x86_64-"
    };
    let lgpl_prefix = if arch_key == "arm64" {
        "mpv-dev-lgpl-aarch64-"
    } else {
        "mpv-dev-lgpl-x86_64-"
    };

    let mut out = Vec::new();
    for api_url in [
        "https://api.github.com/repos/shinchiro/mpv-winbuild-cmake/releases/latest",
        "https://api.github.com/repos/zhongfly/mpv-winbuild/releases/latest",
    ] {
        let Ok(resp) = client.get(api_url).send() else {
            continue;
        };
        if !resp.status().is_success() {
            continue;
        }
        let Ok(rel) = resp.json::<GhRelease>() else {
            continue;
        };
        // Prefer standard baseline build (avoid -v3 AVX2-only unless nothing else matches)
        let chosen = rel
            .assets
            .iter()
            .find(|a| {
                (a.name.starts_with(want_prefix) || a.name.starts_with(lgpl_prefix))
                    && !a.name.contains("-v3-")
                    && a.name.ends_with(".7z")
            })
            .or_else(|| {
                rel.assets.iter().find(|a| {
                    (a.name.starts_with(want_prefix) || a.name.starts_with(lgpl_prefix))
                        && a.name.ends_with(".7z")
                })
            });
        if let Some(a) = chosen
            && is_allowed_mpv_download_url(&a.browser_download_url)
        {
            out.push(MpvDownloadCandidate {
                url: a.browser_download_url.clone(),
                expected_sha256: parse_github_asset_sha256(a.digest.as_deref()),
            });
        }
    }
    out
}

/// Downloads and extracts `libmpv-2.dll` right next to `txcaster.exe` (100% portable, zero Registry).
pub fn download_and_install_mpv<F, L>(
    install_dir: &Path,
    cancel: &AtomicBool,
    mut progress_cb: F,
    mut log_cb: L,
) -> Result<PathBuf, String>
where
    F: FnMut(String, u64, u64),
    L: FnMut(String),
{
    let (os_key, arch_key, os_human) = detect_os_and_arch();
    if os_key != "windows" {
        return Err(format!(
            "Automatic libmpv download is for Windows; on {os_human}, please run: {}",
            mpv_install_hint_for_os()
        ));
    }

    fs::create_dir_all(install_dir)
        .map_err(|e| format!("Cannot create folder {}: {e}", install_dir.display()))?;

    let api_redirect_policy = reqwest::redirect::Policy::custom(|attempt| {
        if attempt.previous().len() >= 10 {
            return attempt.error("Too many HTTP redirects");
        }
        let next = attempt.url();
        if next.scheme() != "https" {
            return attempt.error("Blocked redirect to non-HTTPS URL");
        }
        let Some(host) = next.host_str().map(str::to_string) else {
            return attempt.error("Blocked redirect with missing host");
        };
        let lower = host.trim().trim_end_matches('.').to_ascii_lowercase();
        if lower != "api.github.com" && !is_allowed_mpv_download_host(&lower) {
            return attempt.error(format!("Blocked redirect to untrusted host: {host}"));
        }
        attempt.follow()
    });

    let dl_redirect_policy = reqwest::redirect::Policy::custom(|attempt| {
        if attempt.previous().len() >= 10 {
            return attempt.error("Too many HTTP redirects");
        }
        let next = attempt.url();
        if next.scheme() != "https" {
            return attempt.error("Blocked redirect to non-HTTPS URL");
        }
        let Some(host) = next.host_str().map(str::to_string) else {
            return attempt.error("Blocked redirect with missing host");
        };
        if !is_allowed_mpv_download_host(&host) {
            return attempt.error(format!("Blocked redirect to untrusted host: {host}"));
        }
        attempt.follow()
    });

    let api_client = Client::builder()
        .https_only(true)
        .redirect(api_redirect_policy)
        .connect_timeout(Duration::from_secs(15))
        .timeout(Duration::from_secs(30))
        .user_agent(format!("TxCaster/{APP_VERSION}"))
        .build()
        .map_err(|e| format!("HTTP client error: {e}"))?;

    let dl_client = Client::builder()
        .https_only(true)
        .redirect(dl_redirect_policy)
        .connect_timeout(Duration::from_secs(15))
        .timeout(Duration::from_secs(600))
        .user_agent(format!("TxCaster/{APP_VERSION}"))
        .build()
        .map_err(|e| format!("HTTP client error: {e}"))?;

    progress_cb("Resolving latest libmpv release...".to_string(), 0, 0);
    let candidates = resolve_windows_mpv_download_urls(&api_client, arch_key);
    if candidates.is_empty() {
        return Err("Could not locate latest Windows libmpv release on GitHub.".to_string());
    }

    let mut last_err = String::from("Unknown error");
    for (idx, cand) in candidates.iter().enumerate() {
        if cancel.load(Ordering::Relaxed) {
            return Err("Download cancelled by user.".to_string());
        }
        if !is_allowed_mpv_download_url(&cand.url) {
            last_err = format!("Blocked untrusted libmpv download URL: {}", cand.url);
            continue;
        }
        let tmp_dir = create_private_temp_dir("txcaster_mpv_dl")?;

        let attempt: Result<PathBuf, String> = (|| {
            log_cb(format!("Downloading libmpv: {}", cand.url));
            progress_cb("Connecting to GitHub...".to_string(), 0, 0);

            let mut resp = dl_client
                .get(&cand.url)
                .send()
                .map_err(|e| format!("Download failed: {e}"))?;
            if !resp.status().is_success() {
                return Err(format!("Server returned HTTP {}", resp.status()));
            }
            let total = resp.content_length().unwrap_or(0);
            if total > MAX_MPV_DOWNLOAD_BYTES {
                return Err(format!(
                    "libmpv archive size ({total} bytes) exceeds safety limit ({MAX_MPV_DOWNLOAD_BYTES} bytes)."
                ));
            }
            let archive_path = tmp_dir.join("mpv-dev.7z");
            let mut out = File::create(&archive_path)
                .map_err(|e| format!("Cannot save archive: {e}"))?;
            let mut hasher = Sha256::new();
            let mut downloaded = 0u64;
            let mut buf = vec![0u8; 131_072];
            loop {
                if cancel.load(Ordering::Relaxed) {
                    return Err("Download cancelled by user.".to_string());
                }
                let n = resp.read(&mut buf).map_err(|e| format!("Read error: {e}"))?;
                if n == 0 {
                    break;
                }
                downloaded = downloaded.saturating_add(n as u64);
                if downloaded > MAX_MPV_DOWNLOAD_BYTES {
                    return Err(format!(
                        "libmpv download exceeded safety limit ({MAX_MPV_DOWNLOAD_BYTES} bytes)."
                    ));
                }
                hasher.update(&buf[..n]);
                out.write_all(&buf[..n]).map_err(|e| format!("Disk write error: {e}"))?;
                progress_cb("Downloading libmpv...".to_string(), downloaded, total);
            }
            out.flush().map_err(|e| format!("Flush error: {e}"))?;
            drop(out);

            let computed_sha256 = hasher.finalize_hex();
            if let Some(ref expected) = cand.expected_sha256 {
                if &computed_sha256 != expected {
                    return Err(format!(
                        "libmpv archive SHA-256 mismatch: expected {expected}, got {computed_sha256}"
                    ));
                }
                log_cb(format!("SHA-256 verified for libmpv archive: {computed_sha256}"));
            }

            progress_cb("Extracting libmpv-2.dll...".to_string(), 100, 100);
            let target_dll = install_dir.join("libmpv-2.dll");
            let uid = Uuid::new_v4().simple().to_string();
            let staged_dll = install_dir.join(format!(".libmpv-2.dll.{uid}.part"));
            let backup_dll = install_dir.join(format!(".libmpv-2.dll.{uid}.old"));
            let mut extracted = false;

            let extract_res = sevenz_rust::decompress_file_with_extract_fn(
                &archive_path,
                &tmp_dir,
                |entry, reader, _| {
                    if cancel.load(Ordering::Relaxed) {
                        return Err(sevenz_rust::Error::other("Download cancelled by user."));
                    }
                    let fname = Path::new(entry.name())
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or("")
                        .to_ascii_lowercase();
                    if !entry.is_directory() && (fname == "libmpv-2.dll" || fname == "mpv-2.dll") {
                        if extracted {
                            return Err(sevenz_rust::Error::other(
                                "Archive contains duplicate libmpv DLL entry.",
                            ));
                        }
                        let copy_res = (|r: &mut dyn Read| -> std::io::Result<()> {
                            let mut f = File::create(&staged_dll)?;
                            let mut limited = r.take(MAX_EXTRACTED_MPV_DLL_BYTES + 1);
                            let mut total_written = 0u64;
                            let mut magic = [0u8; 2];
                            let mut magic_len = 0usize;
                            let mut chunk = [0u8; 65_536];
                            loop {
                                let n = limited.read(&mut chunk)?;
                                if n == 0 {
                                    break;
                                }
                                if magic_len < 2 {
                                    let take = (2 - magic_len).min(n);
                                    magic[magic_len..magic_len + take]
                                        .copy_from_slice(&chunk[..take]);
                                    magic_len += take;
                                }
                                total_written = total_written.saturating_add(n as u64);
                                if total_written > MAX_EXTRACTED_MPV_DLL_BYTES {
                                    return Err(std::io::Error::other(
                                        "Extracted libmpv DLL exceeded safety size limit",
                                    ));
                                }
                                f.write_all(&chunk[..n])?;
                            }
                            f.flush()?;
                            drop(f);
                            if magic_len < 2 || &magic != b"MZ" {
                                return Err(std::io::Error::other(
                                    "Extracted libmpv DLL failed PE MZ header verification",
                                ));
                            }
                            Ok(())
                        })(reader);
                        if let Err(e) = copy_res {
                            let _ = fs::remove_file(&staged_dll);
                            return Err(sevenz_rust::Error::io(e));
                        }
                        extracted = true;
                    }
                    Ok(true)
                },
            );
            if let Err(e) = extract_res {
                let _ = fs::remove_file(&staged_dll);
                return Err(format!("7z extraction failed: {e}"));
            }

            if !extracted || !staged_dll.is_file() {
                let _ = fs::remove_file(&staged_dll);
                return Err("Archive did not contain libmpv-2.dll.".to_string());
            }

            // Safe rename-aside install with automatic rollback if rename or DLL verification fails
            let moved_old = if target_dll.exists() {
                fs::rename(&target_dll, &backup_dll).map_err(|e| {
                    let _ = fs::remove_file(&staged_dll);
                    format!("Cannot move existing libmpv-2.dll aside: {e}")
                })?;
                true
            } else {
                false
            };

            if let Err(e) = fs::rename(&staged_dll, &target_dll) {
                let _ = fs::remove_file(&staged_dll);
                if moved_old {
                    let _ = fs::rename(&backup_dll, &target_dll);
                }
                return Err(format!("Cannot install libmpv-2.dll: {e}"));
            }

            // Verify installed DLL loads cleanly; restore previous working DLL on failure
            if let Err(e) = MpvApi::load(&target_dll) {
                let _ = fs::remove_file(&target_dll);
                if moved_old {
                    let _ = fs::rename(&backup_dll, &target_dll);
                }
                return Err(e);
            }
            if moved_old {
                let _ = fs::remove_file(&backup_dll);
            }
            Ok(clean_abs_path(target_dll))
        })();

        let _ = fs::remove_dir_all(&tmp_dir);
        match attempt {
            Ok(p) => return Ok(p),
            Err(e) => {
                if cancel.load(Ordering::Relaxed) {
                    return Err(e);
                }
                last_err = e;
                if idx + 1 < candidates.len() {
                    log_cb(format!("Primary libmpv mirror failed ({last_err}), trying fallback..."));
                }
            }
        }
    }

    Err(format!("Failed to download libmpv: {last_err}"))
}

pub fn get_mpv_install_dir() -> PathBuf {
    get_ffmpeg_install_dir()
}

/// Prevents display sleep / screensaver on Windows while local video is actively playing.
#[cfg(windows)]
pub fn set_prevent_display_sleep(prevent: bool) {
    use std::sync::OnceLock;
    type FnSetThreadExecState = unsafe extern "system" fn(u32) -> u32;
    const ES_CONTINUOUS: u32 = 0x8000_0000;
    const ES_SYSTEM_REQUIRED: u32 = 0x0000_0001;
    const ES_DISPLAY_REQUIRED: u32 = 0x0000_0002;

    static K32_FN: OnceLock<Option<(Library, FnSetThreadExecState)>> = OnceLock::new();
    let entry = K32_FN.get_or_init(|| unsafe {
        let lib = load_system32_dll("kernel32.dll").ok()?;
        let func = *lib.get::<FnSetThreadExecState>(b"SetThreadExecutionState\0").ok()?;
        Some((lib, func))
    });
    if let Some((_, func)) = entry {
        let flags = if prevent {
            ES_CONTINUOUS | ES_SYSTEM_REQUIRED | ES_DISPLAY_REQUIRED
        } else {
            ES_CONTINUOUS
        };
        unsafe {
            func(flags);
        }
    }
}

/// Prevents display sleep / screensaver on Linux (X11 & Wayland) while local video is actively
/// playing by holding a `systemd-inhibit --what=idle` lock tied to a piped `cat` child process.
/// When `prevent` becomes `false` (or if TxCaster exits), closing stdin terminates `cat` and
/// releases the inhibitor immediately with zero orphan processes.
#[cfg(target_os = "linux")]
pub fn set_prevent_display_sleep(prevent: bool) {
    use std::process::{Child, Command, Stdio};
    use std::sync::OnceLock;

    static INHIBIT_CHILD: OnceLock<Mutex<Option<Child>>> = OnceLock::new();
    let lock = INHIBIT_CHILD.get_or_init(|| Mutex::new(None));
    let Ok(mut guard) = lock.lock() else {
        return;
    };

    if prevent {
        if let Some(child) = guard.as_mut()
            && child.try_wait().ok().flatten().is_none()
        {
            return;
        }
        *guard = Command::new("systemd-inhibit")
            .args([
                "--what=idle",
                "--who=TxCaster",
                "--why=Playing local video",
                "--mode=block",
                "cat",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .ok();
    } else if let Some(mut child) = guard.take() {
        drop(child.stdin.take());
        let _ = child.kill();
        // Reap off the UI thread so exit/pause never stalls waiting on systemd-inhibit
        std::thread::spawn(move || {
            let _ = child.wait();
        });
    }
}

/// Prevents display sleep on macOS via `caffeinate -d -w <pid>` (automatically exits if TxCaster crashes).
#[cfg(target_os = "macos")]
pub fn set_prevent_display_sleep(prevent: bool) {
    use std::process::{Child, Command, Stdio};
    use std::sync::OnceLock;

    static INHIBIT_CHILD: OnceLock<Mutex<Option<Child>>> = OnceLock::new();
    let lock = INHIBIT_CHILD.get_or_init(|| Mutex::new(None));
    let Ok(mut guard) = lock.lock() else {
        return;
    };

    if prevent {
        if let Some(child) = guard.as_mut()
            && child.try_wait().ok().flatten().is_none()
        {
            return;
        }
        *guard = Command::new("caffeinate")
            .args(["-d", "-i", "-w", &std::process::id().to_string()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .ok();
    } else if let Some(mut child) = guard.take() {
        let _ = child.kill();
        std::thread::spawn(move || {
            let _ = child.wait();
        });
    }
}

#[cfg(all(not(windows), not(target_os = "linux"), not(target_os = "macos")))]
pub fn set_prevent_display_sleep(_prevent: bool) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_mpv_platform_hints() {
        assert!(!mpv_install_hint_for_os().is_empty());
        assert_eq!(can_auto_download_mpv(), cfg!(windows));
    }

    #[test]
    fn test_display_sleep_toggle_safe() {
        set_prevent_display_sleep(true);
        set_prevent_display_sleep(true);
        set_prevent_display_sleep(false);
        set_prevent_display_sleep(false);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn test_live_mpv_create_survives_non_c_locale() {
        let Some(lib_path) = find_mpv_library() else {
            return;
        };
        // Enforce C numeric locale (without calling MT-unsafe `setlocale(LC_ALL, "")` concurrently
        // with other unit tests) and verify libmpv v2 API check + create/initialize succeed.
        ensure_c_numeric_locale_startup();
        let api = MpvApi::load(&lib_path).expect("failed to load libmpv v2");
        let handle = unsafe { (api.create)() };
        assert!(!handle.is_null(), "mpv_create() returned null after ensure_c_numeric_locale_startup()");
        let rc = unsafe { (api.initialize)(handle) };
        unsafe { (api.terminate_destroy)(handle) };
        assert!(rc >= 0, "mpv_initialize() failed: rc={rc}");
    }

    #[test]
    fn test_video_color_settings_defaults_and_presets() {
        let def = VideoColorSettings::default();
        assert_eq!(def.tone_mapping, HdrToneMapping::Bt2390);
        assert_eq!(def.tone_mapping.mpv_value(), "bt.2390");
        assert!(!def.is_modified());

        let oled = VideoColorSettings::preset_oled_match();
        assert_eq!(oled.tone_mapping, HdrToneMapping::Mobius);
        assert_eq!(oled.target_gamut, TargetGamut::IccAuto);
        assert!(oled.is_modified());

        let json = serde_json::to_string(&oled).unwrap();
        let parsed: VideoColorSettings = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed, oled);

        // Verify all tone-mapping options have valid mpv identifiers
        for tm in HdrToneMapping::ALL {
            assert!(!tm.mpv_value().is_empty());
            assert!(!tm.label().is_empty());
        }
    }

    #[test]
    fn test_compute_effective_post_process() {
        let mut color = VideoColorSettings::default();
        let off = LocalUpscaleSettings::for_preset(UpscalePreset::Off);
        assert_eq!(compute_effective_post_process(&color, &off, false), (false, 0.0));

        // Color-only settings apply when upscale is Off
        color.deband = true;
        color.sharpen = 0.4;
        assert_eq!(compute_effective_post_process(&color, &off, false), (true, 0.4));

        // Upscale-only deband + sharpen apply when preset is active
        color.deband = false;
        color.sharpen = 0.0;
        let old_rip = LocalUpscaleSettings::for_preset(UpscalePreset::OldRipRescue);
        let (db, sh) = compute_effective_post_process(&color, &old_rip, false);
        assert!(db);
        assert!((sh - 0.15).abs() < 1e-6);

        // Combined sharpen clamps at 1.5
        color.sharpen = 1.45;
        let (db2, sh2) = compute_effective_post_process(&color, &old_rip, false);
        assert!(db2);
        assert!((sh2 - 1.5).abs() < 1e-6);

        // A/B bypass disables both deband and sharpen
        assert_eq!(compute_effective_post_process(&color, &old_rip, true), (false, 0.0));

        // Non-finite sharpen values degrade cleanly to 0.0
        color.sharpen = f32::NAN;
        let (_, sh_nan) = compute_effective_post_process(&color, &off, false);
        assert_eq!(sh_nan, 0.0);
    }

    #[test]
    fn test_mpv_download_redirect_host_allowlist_and_digest() {
        assert!(is_allowed_mpv_download_host("github.com"));
        assert!(is_allowed_mpv_download_host("OBJECTS.GITHUBUSERCONTENT.COM."));
        assert!(is_allowed_mpv_download_host("release-assets.githubusercontent.com"));
        assert!(is_allowed_mpv_download_host("codeload.github.com"));

        assert!(!is_allowed_mpv_download_host("api.github.com"));
        assert!(!is_allowed_mpv_download_host("github.com.attacker.invalid"));
        assert!(!is_allowed_mpv_download_host("evilgithub.com"));
        assert!(!is_allowed_mpv_download_host("127.0.0.1"));

        assert!(is_allowed_mpv_download_url(
            "https://github.com/shinchiro/mpv-winbuild-cmake/releases/download/20260101/mpv-dev-x86_64.7z"
        ));
        assert!(!is_allowed_mpv_download_url(
            "http://github.com/shinchiro/mpv-winbuild-cmake/releases/download/20260101/mpv-dev-x86_64.7z"
        ));
        assert!(!is_allowed_mpv_download_url(
            "https://evil.example/mpv-dev-x86_64.7z"
        ));

        let digest_abc = format!("sha256:{}", crate::ffmpeg::sha256_hex(b"abc"));
        assert_eq!(
            parse_github_asset_sha256(Some(&digest_abc)).as_deref(),
            Some("ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad")
        );
        assert_eq!(parse_github_asset_sha256(Some("md5:1234")), None);
        assert_eq!(parse_github_asset_sha256(Some("sha256:nothex")), None);
    }

    #[test]
    #[ignore]
    fn test_live_download_mpv() {
        let cancel = AtomicBool::new(false);
        let dir = std::env::temp_dir().join(format!("txcaster_mpv_dl_test_{}", std::process::id()));
        let res = download_and_install_mpv(
            &dir,
            &cancel,
            |stage, dl, tot| {
                if tot == 0 || dl == tot {
                    eprintln!("[mpv-dl] {stage} ({dl}/{tot})");
                }
            },
            |log| eprintln!("[mpv-log] {log}"),
        );
        let dll = res.expect("libmpv download & 7z extraction failed");
        eprintln!("Downloaded & verified: {}", dll.display());
        assert!(dll.is_file());
        let _ = fs::remove_dir_all(&dir);
    }
}
