//! GPU encoders: which ones can exist on this machine (a file-system check that loads no driver),
//! which ones this ffmpeg build lists, which ones actually work (each candidate encodes a short
//! synthetic clip once per process), which ones stop being used after failing a real encode, and
//! the ffmpeg options that give each vendor a quality comparable to the software CRF.

use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::Duration;

use lighter_plugin_sdk::CodecError;
use lighter_plugin_sdk::host::{self, ToolInvocation};

use crate::ffmpeg::{self, GIB, Job};
use crate::params::{Family, av1_crf};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Vendor {
    Nvenc,
    Qsv,
    Amf,
    VideoToolbox,
    Vaapi,
    MediaFoundation,
}

impl Vendor {
    fn suffix(self) -> &'static str {
        match self {
            Vendor::Nvenc => "nvenc",
            Vendor::Qsv => "qsv",
            Vendor::Amf => "amf",
            Vendor::VideoToolbox => "videotoolbox",
            Vendor::Vaapi => "vaapi",
            Vendor::MediaFoundation => "mf",
        }
    }

    pub(crate) fn label(self) -> &'static str {
        match self {
            Vendor::Nvenc => "NVENC",
            Vendor::Qsv => "Quick Sync",
            Vendor::Amf => "AMF",
            Vendor::VideoToolbox => "VideoToolbox",
            Vendor::Vaapi => "VA-API",
            Vendor::MediaFoundation => "Media Foundation",
        }
    }

    /// Option sets tried in order: the best one first, simpler ones for older hardware.
    fn variants(self) -> u8 {
        match self {
            Vendor::Nvenc | Vendor::Amf => 3,
            Vendor::Qsv | Vendor::Vaapi => 2,
            Vendor::VideoToolbox | Vendor::MediaFoundation => 1,
        }
    }

    fn supports(self, family: Family, ten_bit: bool) -> bool {
        match self {
            Vendor::VideoToolbox => family != Family::Av1,
            // Media Foundation encoders take 8-bit NV12/YUV420P only.
            Vendor::MediaFoundation => !ten_bit,
            _ => true,
        }
    }
}

/// Frame sizes every GPU encoder of the family accepts. Outside them software encodes directly
/// instead of failing a GPU run first: NVENC H.264 rejects 144×48 and HEVC 128×32, H.264
/// encoders stop at 4096 and HEVC/AV1 ones at 8192, and tiny clips encode as fast on the CPU.
pub(crate) fn fits(family: Family, width: u32, height: u32) -> bool {
    let max = if family == Family::H264 { 4096 } else { 8192 };
    width.min(height) >= 160 && width.max(height) <= max
}

/// stderr phrases meaning the vendor's device or driver is missing, so no other option set or
/// codec of that vendor needs a self-test. NVENC's plain "No capable devices found" is not one:
/// it also means this GPU lacks the codec (AV1 on an RTX 3090) while H.265 works.
const ABSENT_MARKERS: &[&str] = &[
    "cannot load nvcuda",
    "cannot load libcuda",
    "cannot load nvencodeapi",
    "cannot load libnvidia-encode",
    "no nvenc capable devices",
    "cuda_error_no_device",
    "driver does not support the required nvenc api",
    "error creating a mfx session",
    "failed to initialise vaapi",
    "amfrt64.dll failed to open",
    "amfrt32.dll failed to open",
    "libamfrt64.so",
];

fn vendor_absent(stderr: &[u8]) -> bool {
    let text = String::from_utf8_lossy(stderr).to_ascii_lowercase();
    ABSENT_MARKERS.iter().any(|m| text.contains(m))
}

/// What a self-test found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Outcome {
    Works,
    /// This option set is unusable; a simpler one may work.
    Fails,
    /// No device or driver for this vendor.
    Absent,
}

/// Candidates in preference order for this OS. Media Foundation is the last resort on Windows:
/// it wraps the same silicon with fewer quality controls.
pub(crate) fn platform_vendors() -> &'static [Vendor] {
    if cfg!(windows) {
        &[Vendor::Nvenc, Vendor::Qsv, Vendor::Amf, Vendor::MediaFoundation]
    } else if cfg!(target_os = "macos") {
        &[Vendor::VideoToolbox]
    } else if cfg!(target_os = "linux") {
        &[Vendor::Nvenc, Vendor::Qsv, Vendor::Vaapi, Vendor::Amf]
    } else {
        &[]
    }
}

/// PCI vendor ids: Quick Sync needs an Intel GPU, AMF an AMD one.
const INTEL: u32 = 0x8086;
const AMD: u32 = 0x1002;

/// What this machine offers GPU encoders, read once per process from the file system (and from
/// DXGI's adapter list on Windows) without loading any driver. It only rules vendors out: an
/// encoder that could exist still has to pass its self-test.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Machine {
    /// PCI vendor ids of the hardware GPUs (Windows: DXGI adapters other than software ones and
    /// Microsoft's virtual adapters; Linux: DRM render nodes); `None` when they cannot be listed.
    gpus: Option<Vec<u32>>,
    /// NVIDIA's driver is installed. Windows: nvcuda.dll and nvEncodeAPI64.dll where ffmpeg loads
    /// them (its own folder or System32), since DXGI does not list GPUs in TCC mode, which NVENC
    /// still drives. Linux: `/dev/nvidiactl`, or `/dev/dxg` under WSL.
    nvidia: bool,
    /// AMD's AMF runtime is installed. Windows: amfrt64.dll where ffmpeg loads it. Linux loads
    /// it from the library path, so only the self-test can tell.
    amf: bool,
}

impl Machine {
    /// Whether a GPU from `vendor` is present, or cannot be ruled out.
    fn has_gpu(&self, vendor: u32) -> bool {
        self.gpus.as_ref().is_none_or(|gpus| gpus.contains(&vendor))
    }

    fn any_gpu(&self) -> bool {
        self.gpus.as_ref().is_none_or(|gpus| !gpus.is_empty())
    }

    /// False only when `vendor`'s encoders provably cannot exist here.
    fn could_have(&self, vendor: Vendor) -> bool {
        match vendor {
            Vendor::Nvenc => self.nvidia,
            Vendor::Amf => self.amf && self.has_gpu(AMD),
            Vendor::Qsv => self.has_gpu(INTEL),
            // Hardware MFTs and VA-API drivers come with a GPU of any make.
            Vendor::MediaFoundation | Vendor::Vaapi => self.any_gpu(),
            Vendor::VideoToolbox => true,
        }
    }

    /// The candidates of this OS that cannot exist here.
    fn ruled_out(&self) -> HashSet<Vendor> {
        platform_vendors().iter().copied().filter(|v| !self.could_have(*v)).collect()
    }

    #[cfg(windows)]
    fn read() -> Machine {
        let system = windows::system_dir();
        let tools = host::host().tool_path(ffmpeg::FFMPEG).and_then(|p| p.parent().map(Path::to_path_buf));
        // ffmpeg loads vendor runtimes from its own folder and System32 only (compat/w32dlfcn.h).
        let dll = |name: &str| [&tools, &system].into_iter().flatten().any(|dir| dir.join(name).is_file());
        Machine {
            gpus: windows::gpu_vendors(),
            nvidia: dll("nvcuda.dll") && dll("nvEncodeAPI64.dll"),
            amf: dll("amfrt64.dll"),
        }
    }

    #[cfg(target_os = "linux")]
    fn read() -> Machine {
        Machine {
            gpus: linux_render_nodes(),
            nvidia: ["/dev/nvidiactl", "/dev/dxg"].into_iter().any(|p| Path::new(p).exists()),
            amf: true,
        }
    }

    /// macOS: VideoToolbox is part of the OS and only its self-test can tell.
    #[cfg(not(any(windows, target_os = "linux")))]
    fn read() -> Machine {
        Machine { gpus: None, nvidia: true, amf: true }
    }
}

/// PCI vendor ids of the DRM render nodes; `None` when one of them has no readable vendor.
#[cfg(target_os = "linux")]
fn linux_render_nodes() -> Option<Vec<u32>> {
    let Ok(entries) = std::fs::read_dir("/dev/dri") else { return Some(Vec::new()) };
    let mut vendors = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str().filter(|n| n.starts_with("renderD")) else { continue };
        let text = std::fs::read_to_string(format!("/sys/class/drm/{name}/device/vendor")).ok()?;
        vendors.push(u32::from_str_radix(text.trim().trim_start_matches("0x"), 16).ok()?);
    }
    Some(vendors)
}

/// DXGI's adapter list and the System32 folder, through the OS's own entry points (no driver
/// is loaded: enumerating adapters only reads what the kernel already knows).
#[cfg(windows)]
mod windows {
    use std::ffi::{OsString, c_void};
    use std::os::windows::ffi::OsStringExt;
    use std::path::PathBuf;

    #[repr(C)]
    struct Guid {
        data1: u32,
        data2: u16,
        data3: u16,
        data4: [u8; 8],
    }

    /// `IID_IDXGIFactory1`.
    const FACTORY1: Guid = Guid {
        data1: 0x770a_ae78,
        data2: 0xf26f,
        data3: 0x4dba,
        data4: [0xa8, 0x29, 0x25, 0x3c, 0x83, 0xd1, 0xb3, 0x87],
    };
    const ADAPTER_FLAG_SOFTWARE: u32 = 2;
    /// Microsoft's PCI id: the Basic Render Driver and the virtual adapters of Hyper-V and remote
    /// sessions, none of which encode video.
    const MICROSOFT: u32 = 0x1414;
    const MAX_PATH: usize = 260;

    /// `DXGI_ADAPTER_DESC1`.
    #[repr(C)]
    struct AdapterDesc1 {
        description: [u16; 128],
        vendor_id: u32,
        device_id: u32,
        sub_sys_id: u32,
        revision: u32,
        dedicated_video_memory: usize,
        dedicated_system_memory: usize,
        shared_system_memory: usize,
        adapter_luid: [u32; 2],
        flags: u32,
    }

    /// The `IUnknown` slots every COM vtable starts with.
    #[repr(C)]
    struct Unknown {
        query_interface: usize,
        add_ref: usize,
        release: unsafe extern "system" fn(*mut c_void) -> u32,
    }

    /// `IDXGIFactory1` up to `EnumAdapters1`: `IDXGIObject`'s four slots and `IDXGIFactory`'s five
    /// come first.
    #[repr(C)]
    struct FactoryVtbl {
        unknown: Unknown,
        object_and_factory: [usize; 9],
        enum_adapters1: unsafe extern "system" fn(*mut c_void, u32, *mut *mut c_void) -> i32,
    }

    /// `IDXGIAdapter1` up to `GetDesc1`: `IDXGIObject`'s four slots and `IDXGIAdapter`'s three come
    /// first.
    #[repr(C)]
    struct AdapterVtbl {
        unknown: Unknown,
        object_and_adapter: [usize; 7],
        get_desc1: unsafe extern "system" fn(*mut c_void, *mut AdapterDesc1) -> i32,
    }

    #[link(name = "dxgi", kind = "raw-dylib")]
    unsafe extern "system" {
        fn CreateDXGIFactory1(riid: *const Guid, factory: *mut *mut c_void) -> i32;
    }

    #[link(name = "kernel32", kind = "raw-dylib")]
    unsafe extern "system" {
        fn GetSystemDirectoryW(buffer: *mut u16, size: u32) -> u32;
    }

    /// One reference to a COM object whose vtable starts like `V`, released on drop.
    struct Com<V> {
        object: *mut *const V,
    }

    impl<V> Com<V> {
        /// Takes over the reference an API call returned; `None` for a null pointer.
        fn new(object: *mut c_void) -> Option<Self> {
            (!object.is_null()).then(|| Com { object: object.cast() })
        }

        fn this(&self) -> *mut c_void {
            self.object.cast()
        }

        fn vtbl(&self) -> &V {
            // SAFETY: `object` is a live COM object (we hold a reference) whose first field is
            // its vtable pointer, and `V` describes a prefix of that vtable.
            unsafe { &**self.object }
        }
    }

    impl<V> Drop for Com<V> {
        fn drop(&mut self) {
            // SAFETY: every COM vtable starts with `IUnknown`, so the vtable pointer may be read as
            // one; this releases the reference `new` took over, exactly once.
            unsafe {
                let unknown = &**self.object.cast::<*const Unknown>();
                (unknown.release)(self.this());
            }
        }
    }

    pub(super) fn system_dir() -> Option<PathBuf> {
        let mut buffer = [0u16; MAX_PATH];
        // SAFETY: the buffer is writable for the length passed.
        let len = unsafe { GetSystemDirectoryW(buffer.as_mut_ptr(), MAX_PATH as u32) } as usize;
        (len > 0 && len < MAX_PATH).then(|| PathBuf::from(OsString::from_wide(&buffer[..len])))
    }

    /// PCI vendor ids of the hardware adapters; `None` when DXGI is unavailable.
    pub(super) fn gpu_vendors() -> Option<Vec<u32>> {
        let mut factory = std::ptr::null_mut();
        // SAFETY: a valid IID and a writable out pointer.
        let created = unsafe { CreateDXGIFactory1(&FACTORY1, &mut factory) };
        if created < 0 {
            return None;
        }
        let factory = Com::<FactoryVtbl>::new(factory)?;
        let mut vendors = Vec::new();
        for index in 0.. {
            let mut adapter = std::ptr::null_mut();
            // SAFETY: `factory` is a live IDXGIFactory1 and `adapter` a writable out pointer.
            let listed = unsafe { (factory.vtbl().enum_adapters1)(factory.this(), index, &mut adapter) };
            // DXGI_ERROR_NOT_FOUND ends the list.
            let Some(adapter) = Com::<AdapterVtbl>::new(adapter).filter(|_| listed >= 0) else { break };
            let mut desc = std::mem::MaybeUninit::<AdapterDesc1>::zeroed();
            // SAFETY: `adapter` is a live IDXGIAdapter1 and `desc` writable.
            let described = unsafe { (adapter.vtbl().get_desc1)(adapter.this(), desc.as_mut_ptr()) };
            if described < 0 {
                continue;
            }
            // SAFETY: zero-initialised, and GetDesc1 succeeded; every bit pattern is valid.
            let desc = unsafe { desc.assume_init() };
            if desc.flags & ADAPTER_FLAG_SOFTWARE == 0 && desc.vendor_id != MICROSOFT {
                vendors.push(desc.vendor_id);
            }
        }
        Some(vendors)
    }
}

/// How the encoder spends bits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Rate {
    /// Constant quality, expressed on the H.265 CRF scale.
    Quality(u8),
    /// Constrained VBR for a target size.
    Bitrate { average: u64, max: u64, buffer: u64 },
}

/// A GPU encoder that passed its self-test.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct HwEncoder {
    pub vendor: Vendor,
    pub family: Family,
    pub variant: u8,
    /// VA-API render node.
    pub device: Option<PathBuf>,
}

impl HwEncoder {
    pub(crate) fn name(&self) -> String {
        format!("{}_{}", self.family.codec_name(), self.vendor.suffix())
    }

    /// Options that go before `-i`.
    pub(crate) fn input_args(&self) -> Vec<OsString> {
        match (&self.device, self.vendor) {
            (Some(device), Vendor::Vaapi) => vec!["-vaapi_device".into(), device.clone().into_os_string()],
            _ => Vec::new(),
        }
    }

    pub(crate) fn pix_fmt(&self, ten_bit: bool) -> &'static str {
        match (self.vendor, ten_bit) {
            (_, true) => "p010le",
            (Vendor::Nvenc, false) => "yuv420p",
            (_, false) => "nv12",
        }
    }

    /// Filter appended after the pixel format conversion.
    pub(crate) fn upload_filter(&self) -> Option<&'static str> {
        (self.vendor == Vendor::Vaapi).then_some("hwupload")
    }

    /// Encoder options as `(key, value)`; the caller adds the output stream specifier.
    pub(crate) fn options(&self, ten_bit: bool, rate: Rate, gop: u32) -> Vec<(&'static str, String)> {
        let mut o: Vec<(&'static str, String)> = vec![("c", self.name())];
        let family = self.family;
        let bitrate = |o: &mut Vec<(&'static str, String)>, average: u64, max: u64, buffer: u64| {
            o.push(("b", average.to_string()));
            o.push(("maxrate", max.to_string()));
            o.push(("bufsize", buffer.to_string()));
        };
        match self.vendor {
            Vendor::Nvenc => {
                match self.variant {
                    0 => {
                        o.extend([
                            ("preset", "p7".into()),
                            ("tune", "hq".into()),
                            ("spatial-aq", "1".into()),
                            ("temporal-aq", "1".into()),
                            ("rc-lookahead", "32".into()),
                            ("multipass", "fullres".into()),
                        ]);
                        if family != Family::Av1 {
                            o.push(("b_ref_mode", "middle".into()));
                        }
                    }
                    1 => o.extend([
                        ("preset", "p6".into()),
                        ("tune", "hq".into()),
                        ("spatial-aq", "1".into()),
                        ("rc-lookahead", "20".into()),
                    ]),
                    _ => o.push(("preset", "p5".into())),
                }
                o.push(("rc", "vbr".into()));
                match rate {
                    Rate::Quality(crf) => {
                        o.extend([("cq", hw_qp(self.vendor, family, crf).to_string()), ("b", "0".into())])
                    }
                    Rate::Bitrate { average, max, buffer } => bitrate(&mut o, average, max, buffer),
                }
                match (family, ten_bit) {
                    (Family::Hevc, true) => o.push(("profile", "main10".into())),
                    (Family::H264, true) => o.push(("profile", "high10".into())),
                    _ => {}
                }
            }
            Vendor::Qsv => {
                o.push(("preset", if self.variant == 0 { "slower" } else { "medium" }.into()));
                match (rate, self.variant) {
                    // ICQ; older iGPUs lack it for some codecs and get constant QP instead.
                    (Rate::Quality(crf), 0) => o.push(("global_quality", hw_qp(self.vendor, family, crf).to_string())),
                    (Rate::Quality(crf), _) => o.push(("q", hw_qindex(self.vendor, family, crf).to_string())),
                    (Rate::Bitrate { average, max, buffer }, _) => bitrate(&mut o, average, max, buffer),
                }
                if family == Family::Hevc && ten_bit {
                    o.push(("profile", "main10".into()));
                }
            }
            Vendor::Amf => {
                o.push(("quality", "quality".into()));
                if self.variant == 0 {
                    o.push(("preanalysis", "1".into()));
                }
                match (rate, self.variant) {
                    (Rate::Quality(crf), 0 | 1) => {
                        // AMF's QVBR level runs 1-51 with higher meaning better.
                        o.extend([
                            ("rc", "qvbr".into()),
                            ("qvbr_quality_level", (52 - hw_qp(self.vendor, family, crf)).to_string()),
                        ]);
                    }
                    (Rate::Quality(crf), _) => {
                        let q = hw_qindex(self.vendor, family, crf).to_string();
                        o.extend([("rc", "cqp".into()), ("qp_i", q.clone()), ("qp_p", q)]);
                    }
                    (Rate::Bitrate { average, max, buffer }, _) => {
                        o.push(("rc", "vbr_peak".into()));
                        bitrate(&mut o, average, max, buffer);
                    }
                }
                if family == Family::Hevc && ten_bit {
                    o.push(("profile", "main10".into()));
                }
            }
            Vendor::VideoToolbox => {
                match rate {
                    Rate::Quality(crf) => o.push(("q", percent_quality(crf).to_string())),
                    Rate::Bitrate { average, max, .. } => {
                        o.push(("b", average.to_string()));
                        o.push(("maxrate", max.to_string()));
                    }
                }
                if family == Family::Hevc && ten_bit {
                    o.push(("profile", "main10".into()));
                }
            }
            Vendor::Vaapi => {
                // Both quality modes read global_quality. ICQ is Intel-only; other drivers get
                // constant QP.
                match (rate, self.variant) {
                    (Rate::Quality(crf), variant) => {
                        let mode = if variant == 0 { "ICQ" } else { "CQP" };
                        o.extend([
                            ("rc_mode", mode.into()),
                            ("global_quality", hw_qindex(self.vendor, family, crf).to_string()),
                        ]);
                    }
                    (Rate::Bitrate { average, max, buffer }, _) => {
                        o.push(("rc_mode", "VBR".into()));
                        bitrate(&mut o, average, max, buffer);
                    }
                }
                if family == Family::Hevc && ten_bit {
                    o.push(("profile", "main10".into()));
                }
            }
            Vendor::MediaFoundation => {
                o.push(("hw_encoding", "1".into()));
                match rate {
                    Rate::Quality(crf) => {
                        o.extend([("rate_control", "quality".into()), ("quality", percent_quality(crf).to_string())])
                    }
                    Rate::Bitrate { average, .. } => {
                        o.extend([("rate_control", "u_vbr".into()), ("b", average.to_string())]);
                    }
                }
            }
        }
        o.push(("g", gop.to_string()));
        o
    }
}

/// Hardware QP/CQ mapped from an H.265 CRF so hardware encodes match software compression ratios.
fn hw_qp(vendor: Vendor, family: Family, crf: u8) -> u8 {
    let base = match family {
        Family::Av1 => av1_crf(crf),
        Family::Hevc | Family::H264 => crf,
    };
    let offset = match (vendor, family) {
        (Vendor::Nvenc, Family::Hevc) => 8,
        (Vendor::Nvenc, Family::Av1) => 6,
        (Vendor::Nvenc, Family::H264) => 4,
        (Vendor::Amf, Family::Hevc) => 5,
        (Vendor::Amf, Family::Av1) => 4,
        (Vendor::Amf, Family::H264) => 3,
        (Vendor::Qsv | Vendor::Vaapi, Family::Hevc | Family::Av1) => 4,
        (Vendor::Qsv | Vendor::Vaapi, Family::H264) => 3,
        _ => 0,
    };
    base.saturating_add(offset).min(51)
}

/// Constant-QP modes take AV1's 0-255 quantizer index rather than a 0-51 QP.
fn hw_qindex(vendor: Vendor, family: Family, crf: u8) -> u32 {
    if family == Family::Av1 {
        (u32::from(hw_qp(vendor, family, crf)) * 4).min(255)
    } else {
        u32::from(hw_qp(vendor, family, crf))
    }
}

/// 0-100 quality scale (VideoToolbox, Media Foundation) for an H.265 CRF.
fn percent_quality(crf: u8) -> u8 {
    (98i32 - 2 * i32::from(crf)).clamp(1, 100) as u8
}

/// Detection result per (family, 10-bit), each behind its own lock so a slow self-test for one
/// key never holds up jobs that need another.
type Slot = Arc<Mutex<Option<Option<HwEncoder>>>>;

fn slots() -> &'static Mutex<HashMap<(Family, bool), Slot>> {
    static SLOTS: OnceLock<Mutex<HashMap<(Family, bool), Slot>>> = OnceLock::new();
    SLOTS.get_or_init(Mutex::default)
}

fn slot(family: Family, ten_bit: bool) -> Slot {
    let mut slots = slots().lock().unwrap_or_else(PoisonError::into_inner);
    Arc::clone(slots.entry((family, ten_bit)).or_default())
}

/// Vendors without a device or driver, shared by every codec and depth: those the machine rules
/// out before anything runs, then those a self-test found missing.
fn absent_vendors() -> &'static Mutex<HashSet<Vendor>> {
    static ABSENT: OnceLock<Mutex<HashSet<Vendor>>> = OnceLock::new();
    ABSENT.get_or_init(|| {
        let machine = Machine::read();
        let ruled_out = machine.ruled_out();
        tracing::debug!("GPU encoder vendors ruled out on this machine: {ruled_out:?} ({machine:?})");
        Mutex::new(ruled_out)
    })
}

/// The best working GPU encoder for `family` at the given bit depth, detected once per process.
/// `Ok(None)` when none works; errors only for cancellation, which leaves nothing cached.
pub(crate) fn select(family: Family, ten_bit: bool, job: &Job<'_>) -> Result<Option<HwEncoder>, CodecError> {
    let slot = slot(family, ten_bit);
    // Held across detection so concurrent jobs wait for one self-test instead of racing the GPU.
    let mut known = slot.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(found) = known.as_ref() {
        return Ok(found.clone());
    }
    let mut absent = absent_vendors().lock().unwrap_or_else(PoisonError::into_inner).clone();
    let vaapi = vaapi_device();
    if candidates(family, ten_bit, vaapi.as_deref(), &absent).is_empty() {
        // Nothing that could exist here: not even ffmpeg's encoder list is read.
        tracing::info!("no GPU encoder for {} ({}-bit) can exist on this machine", family.label(), depth(ten_bit));
        *known = Some(None);
        return Ok(None);
    }
    let listed = match listed_encoders(job) {
        Ok(listed) => listed,
        Err(CodecError::Cancelled) => return Err(CodecError::Cancelled),
        Err(e) => {
            // Not cached: a later job asks again rather than losing the GPU for the session.
            tracing::warn!("cannot list ffmpeg encoders, using software: {e}");
            return Ok(None);
        }
    };
    let found =
        detect(family, ten_bit, &listed, vaapi, &mut absent, &mut |candidate| self_test(candidate, ten_bit, job));
    absent_vendors().lock().unwrap_or_else(PoisonError::into_inner).extend(absent);
    let found = found?;
    match &found {
        Some(enc) => tracing::info!("hardware encoder for {} ({}-bit): {}", family.label(), depth(ten_bit), enc.name()),
        None => tracing::info!("no working hardware encoder for {} ({}-bit)", family.label(), depth(ten_bit)),
    }
    *known = Some(found.clone());
    Ok(found)
}

/// Stops using `encoder` at this bit depth for the rest of the process after it failed a real
/// encode, so later files start in software instead of failing on the GPU first.
pub(crate) fn demote(encoder: &HwEncoder, ten_bit: bool) {
    let slot = slot(encoder.family, ten_bit);
    let mut known = slot.lock().unwrap_or_else(PoisonError::into_inner);
    if *known != Some(None) {
        tracing::warn!(
            "{} stops being used for {} ({}-bit) until Lighter restarts; those files encode in software",
            encoder.name(),
            encoder.family.label(),
            depth(ten_bit)
        );
        *known = Some(None);
    }
}

fn depth(ten_bit: bool) -> u8 {
    if ten_bit { 10 } else { 8 }
}

/// The encoders worth asking ffmpeg about, in preference order, before knowing which ones this
/// build lists.
fn candidates(family: Family, ten_bit: bool, vaapi: Option<&Path>, absent: &HashSet<Vendor>) -> Vec<HwEncoder> {
    platform_vendors()
        .iter()
        .filter(|v| v.supports(family, ten_bit) && !absent.contains(v))
        .filter_map(|&vendor| {
            let device = match vendor {
                Vendor::Vaapi => Some(vaapi?.to_path_buf()),
                _ => None,
            };
            Some(HwEncoder { vendor, family, variant: 0, device })
        })
        .collect()
}

/// Walks the candidates in preference order and returns the first one whose self-test passes.
/// Vendors found absent are added to `absent` and skipped from then on.
pub(crate) fn detect(
    family: Family,
    ten_bit: bool,
    listed: &HashSet<String>,
    vaapi: Option<PathBuf>,
    absent: &mut HashSet<Vendor>,
    test: &mut dyn FnMut(&HwEncoder) -> Result<Outcome, CodecError>,
) -> Result<Option<HwEncoder>, CodecError> {
    for mut candidate in candidates(family, ten_bit, vaapi.as_deref(), absent) {
        if !listed.contains(&candidate.name()) {
            continue;
        }
        for variant in 0..candidate.vendor.variants() {
            candidate.variant = variant;
            match test(&candidate)? {
                Outcome::Works => return Ok(Some(candidate)),
                Outcome::Fails => {}
                Outcome::Absent => {
                    absent.insert(candidate.vendor);
                    break;
                }
            }
        }
    }
    Ok(None)
}

/// Encoder names this ffmpeg build contains, read once per process.
fn listed_encoders(job: &Job<'_>) -> Result<HashSet<String>, CodecError> {
    let mut known = listed().lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(listed) = known.as_ref() {
        return Ok(listed.clone());
    }
    let mut invocation = ToolInvocation::new(ffmpeg::FFMPEG).args(["-hide_banner", "-nostdin", "-encoders"]);
    invocation.total_timeout = Some(Duration::from_secs(30));
    invocation.memory_limit = Some(GIB);
    let out = ffmpeg::run_quiet(&invocation, job)?;
    if out.exit_code != 0 {
        return Err(ffmpeg::classify(ffmpeg::FFMPEG, &out));
    }
    let listed = parse_encoder_list(&String::from_utf8_lossy(&out.stdout));
    *known = Some(listed.clone());
    Ok(listed)
}

fn listed() -> &'static Mutex<Option<HashSet<String>>> {
    static LISTED: Mutex<Option<HashSet<String>>> = Mutex::new(None);
    &LISTED
}

/// Forgets everything detected so far and rules out `absent` instead of what this machine has,
/// so a test can stand in for any machine.
#[cfg(test)]
pub(crate) fn forget(absent: HashSet<Vendor>) {
    slots().lock().unwrap_or_else(PoisonError::into_inner).clear();
    *absent_vendors().lock().unwrap_or_else(PoisonError::into_inner) = absent;
    *listed().lock().unwrap_or_else(PoisonError::into_inner) = None;
}

/// Held by every test that changes the process-wide detection state.
#[cfg(test)]
pub(crate) fn exclusive() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: Mutex<()> = Mutex::new(());
    LOCK.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Lines look like ` V....D hevc_nvenc           NVIDIA NVENC hevc encoder (codec hevc)`.
fn parse_encoder_list(text: &str) -> HashSet<String> {
    text.lines()
        .filter_map(|line| {
            let mut parts = line.split_whitespace();
            let flags = parts.next()?;
            let name = parts.next()?;
            (flags.len() == 6 && flags.starts_with('V') && name != "=").then(|| name.to_owned())
        })
        .collect()
}

/// Encodes a fraction of a second of a synthetic clip with exactly the options real
/// constant-quality jobs use.
fn self_test(candidate: &HwEncoder, ten_bit: bool, job: &Job<'_>) -> Result<Outcome, CodecError> {
    let mut chain = format!("format={}", candidate.pix_fmt(ten_bit));
    if let Some(upload) = candidate.upload_filter() {
        chain.push(',');
        chain.push_str(upload);
    }
    let mut args: Vec<OsString> = ["-hide_banner", "-nostdin", "-nostats", "-v", "error"].map(OsString::from).to_vec();
    args.extend(candidate.input_args());
    args.extend(["-f", "lavfi", "-i", "testsrc2=size=640x360:rate=30:duration=0.3"].map(OsString::from));
    args.extend(["-frames:v", "8", "-map", "0:0", "-filter:0"].map(OsString::from));
    args.push(chain.into());
    for (key, value) in candidate.options(ten_bit, Rate::Quality(24), 30) {
        args.push(format!("-{key}:0").into());
        args.push(value.into());
    }
    args.extend(["-f", "null", "-"].map(OsString::from));

    let mut invocation = ToolInvocation::new(ffmpeg::FFMPEG).args(args);
    invocation.hardware_access = true;
    invocation.memory_limit = Some(2 * GIB);
    invocation.total_timeout = Some(Duration::from_secs(30));
    invocation.stall_timeout = Duration::from_secs(20);
    let _permit = host::host().acquire_hw_video();
    match ffmpeg::run_quiet(&invocation, job) {
        Ok(out) if out.exit_code == 0 => Ok(Outcome::Works),
        Ok(out) => {
            tracing::debug!(
                "{} variant {} unusable: {}",
                candidate.name(),
                candidate.variant,
                ffmpeg::classify(ffmpeg::FFMPEG, &out)
            );
            Ok(if vendor_absent(&out.stderr) { Outcome::Absent } else { Outcome::Fails })
        }
        Err(CodecError::Cancelled) => Err(CodecError::Cancelled),
        Err(e) => {
            tracing::debug!("{} self-test could not run: {e}", candidate.name());
            Ok(Outcome::Fails)
        }
    }
}

/// First DRM render node, which VA-API encodes through.
fn vaapi_device() -> Option<PathBuf> {
    if !cfg!(target_os = "linux") {
        return None;
    }
    (128..136).map(|n| PathBuf::from(format!("/dev/dri/renderD{n}"))).find(|p| p.exists())
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use lighter_plugin_sdk::host::{EmbeddedRequest, EmbeddedResult, HostServices, HwVideoPermit, ToolOutput};
    use lighter_plugin_sdk::{NullSink, ProgressSink};

    use super::*;

    /// An ffmpeg that lists `listed` and passes every self-test, counting its runs.
    struct ScriptedFfmpeg {
        listed: Vec<String>,
        runs: AtomicUsize,
    }

    impl HostServices for ScriptedFfmpeg {
        fn compress_embedded(
            &self,
            _: EmbeddedRequest<'_>,
            _: &dyn ProgressSink,
        ) -> Result<Option<EmbeddedResult>, CodecError> {
            Ok(None)
        }

        fn run_tool(
            &self,
            invocation: &ToolInvocation,
            _: &dyn ProgressSink,
            _: Option<&(dyn Fn(&str) + Sync)>,
        ) -> Result<ToolOutput, CodecError> {
            self.runs.fetch_add(1, Ordering::Relaxed);
            let stdout = if invocation.args.iter().any(|a| a == "-encoders") {
                self.listed.iter().map(|name| format!(" V....D {name}  GPU encoder\n")).collect::<String>().into_bytes()
            } else {
                Vec::new()
            };
            Ok(ToolOutput { exit_code: 0, stdout, stderr: Vec::new() })
        }

        fn tool_path(&self, _: &str) -> Option<PathBuf> {
            None
        }

        fn scratch_dir(&self) -> PathBuf {
            std::env::temp_dir()
        }

        fn acquire_hw_video(&self) -> HwVideoPermit {
            HwVideoPermit::unlimited()
        }
    }

    fn scripted() -> Arc<ScriptedFfmpeg> {
        Arc::new(ScriptedFfmpeg { listed: all_listed().into_iter().collect(), runs: AtomicUsize::new(0) })
    }

    #[test]
    fn machines_rule_out_encoders_that_cannot_exist() {
        use Vendor::*;
        // No GPU (Basic Render Driver, a VM without GPU-P, a cloud server): nothing but the
        // OS-provided VideoToolbox.
        let bare = Machine { gpus: Some(Vec::new()), nvidia: false, amf: false };
        for vendor in [Nvenc, Qsv, Amf, MediaFoundation, Vaapi] {
            assert!(!bare.could_have(vendor), "{vendor:?}");
        }
        assert!(bare.could_have(VideoToolbox));
        let expected: HashSet<Vendor> = platform_vendors().iter().copied().filter(|v| *v != VideoToolbox).collect();
        assert_eq!(bare.ruled_out(), expected);

        // An NVIDIA GPU in TCC mode lists no display adapter but still has NVENC.
        let tcc = Machine { gpus: Some(Vec::new()), nvidia: true, amf: false };
        assert!(tcc.could_have(Nvenc));
        assert!(!tcc.could_have(MediaFoundation));

        // AMD's runtime left behind after a switch to NVIDIA.
        let leftover = Machine { gpus: Some(vec![0x10de]), nvidia: true, amf: true };
        assert!(!leftover.could_have(Amf) && !leftover.could_have(Qsv));
        assert!(leftover.could_have(Nvenc) && leftover.could_have(MediaFoundation) && leftover.could_have(Vaapi));

        let hybrid = Machine { gpus: Some(vec![INTEL, AMD]), nvidia: false, amf: true };
        assert!(hybrid.could_have(Qsv) && hybrid.could_have(Amf) && !hybrid.could_have(Nvenc));

        // Adapters that cannot be listed rule nothing out beyond the missing runtimes.
        let unknown = Machine { gpus: None, nvidia: false, amf: false };
        assert!(unknown.could_have(Qsv) && unknown.could_have(MediaFoundation) && unknown.could_have(Vaapi));
        assert!(!unknown.could_have(Nvenc) && !unknown.could_have(Amf));
    }

    #[test]
    fn a_machine_without_gpu_encoders_runs_no_ffmpeg() {
        let _serial = exclusive();
        forget(platform_vendors().iter().copied().collect());
        let host = scripted();
        host::with_host(host.clone(), || {
            let job = Job::new(&NullSink);
            for family in [Family::Hevc, Family::Av1, Family::H264] {
                for ten_bit in [false, true] {
                    assert_eq!(select(family, ten_bit, &job), Ok(None));
                }
            }
        });
        assert_eq!(host.runs.load(Ordering::Relaxed), 0, "no encoder list, no self-test");
    }

    #[test]
    fn a_demoted_encoder_is_not_used_again() {
        let Some(&first) = platform_vendors().first() else { return };
        let _serial = exclusive();
        forget(HashSet::new());
        let host = scripted();
        host::with_host(host.clone(), || {
            let job = Job::new(&NullSink);
            let found = select(Family::Hevc, false, &job).unwrap().expect("the first candidate passes");
            assert_eq!(found.vendor, first);
            let runs = host.runs.load(Ordering::Relaxed);
            assert_eq!(runs, 2, "the encoder list and one self-test");

            demote(&found, false);
            assert_eq!(select(Family::Hevc, false, &job), Ok(None));
            assert_eq!(host.runs.load(Ordering::Relaxed), runs, "a demoted slot asks nothing");
            // Demoting twice changes nothing.
            demote(&found, false);
            assert_eq!(select(Family::Hevc, false, &job), Ok(None));

            // Other bit depths and codecs keep their own selection.
            let other = select(Family::Hevc, true, &job).unwrap();
            assert_eq!(other.map(|e| e.vendor), Some(first));
        });
    }

    #[cfg(windows)]
    #[test]
    fn dxgi_lists_hardware_adapters_only() {
        let started = std::time::Instant::now();
        let machine = Machine::read();
        let took = started.elapsed();
        eprintln!("this machine ({took:.1?} to read): {machine:x?}, rules out {:?}", machine.ruled_out());
        let gpus = windows::gpu_vendors().expect("DXGI is part of every supported Windows");
        assert!(!gpus.contains(&0x1414), "{gpus:x?}");
        assert_eq!(machine.gpus.as_ref(), Some(&gpus));
        assert!(windows::system_dir().expect("System32").join("kernel32.dll").is_file());
    }

    fn all_listed() -> HashSet<String> {
        let mut set = HashSet::new();
        for v in [Vendor::Nvenc, Vendor::Qsv, Vendor::Amf, Vendor::VideoToolbox, Vendor::Vaapi, Vendor::MediaFoundation]
        {
            for p in ["hevc", "av1", "h264"] {
                set.insert(format!("{p}_{}", v.suffix()));
            }
        }
        set
    }

    const RENDER_NODE: &str = "/dev/dri/renderD128";

    #[test]
    fn nothing_works_means_software() {
        let mut tried = Vec::new();
        let mut absent = HashSet::new();
        let found = detect(Family::Hevc, false, &all_listed(), Some(RENDER_NODE.into()), &mut absent, &mut |c| {
            tried.push((c.name(), c.variant));
            Ok(Outcome::Fails)
        })
        .unwrap();
        assert_eq!(found, None);
        let expected: usize = platform_vendors().iter().map(|v| usize::from(v.variants())).sum();
        assert_eq!(tried.len(), expected);
        assert!(absent.is_empty());
    }

    #[test]
    fn first_working_variant_wins() {
        let Some(&first) = platform_vendors().first() else { return };
        let found =
            detect(Family::Hevc, true, &all_listed(), Some(RENDER_NODE.into()), &mut HashSet::new(), &mut |c| {
                Ok(if c.vendor == first && c.variant == first.variants() - 1 { Outcome::Works } else { Outcome::Fails })
            })
            .unwrap()
            .unwrap();
        assert_eq!(found.vendor, first);
        assert_eq!(found.variant, first.variants() - 1);
    }

    #[test]
    fn absent_vendors_are_tested_once() {
        let mut tried = Vec::new();
        let mut absent = HashSet::new();
        let found = detect(Family::Hevc, false, &all_listed(), Some(RENDER_NODE.into()), &mut absent, &mut |c| {
            tried.push(c.vendor);
            Ok(Outcome::Absent)
        })
        .unwrap();
        assert_eq!(found, None);
        assert_eq!(tried, platform_vendors());
        assert_eq!(absent.len(), platform_vendors().len());

        // Another codec or depth skips them without a single self-test.
        let found = detect(Family::Av1, true, &all_listed(), Some(RENDER_NODE.into()), &mut absent, &mut |_| {
            panic!("absent vendors must not be tested again")
        })
        .unwrap();
        assert_eq!(found, None);
    }

    #[test]
    fn missing_drivers_are_told_apart_from_missing_codecs() {
        let absent = [
            "[AMF @ 0x1] DLL amfrt64.dll failed to open\n[hevc_amf @ 0x2] Failed to create hardware device context",
            "[hevc_qsv @ 0x1] Error creating a MFX session: -9.\n",
            "[hevc_nvenc @ 0x1] Cannot load nvcuda.dll\n",
            "[AVHWDeviceContext @ 0x1] Failed to initialise VAAPI connection: -1 (unknown libva error).\n",
        ];
        for text in absent {
            assert!(vendor_absent(text.as_bytes()), "{text}");
        }
        // AV1 on a GPU without an AV1 encoder: H.265 on the same GPU still works.
        let codec_missing =
            "[av1_nvenc @ 0x1] No capable devices found\n[vost#0:0/av1_nvenc @ 0x2] Error while opening encoder";
        assert!(!vendor_absent(codec_missing.as_bytes()));
        assert!(!vendor_absent(b"[hevc_mf @ 0x1] failed processing input: 80004005"));
    }

    #[test]
    fn gpu_frame_size_limits() {
        assert!(fits(Family::Hevc, 1920, 1080));
        assert!(fits(Family::Hevc, 7680, 4320));
        assert!(!fits(Family::H264, 7680, 4320));
        assert!(fits(Family::H264, 4096, 2160));
        assert!(!fits(Family::Hevc, 128, 32));
        assert!(!fits(Family::H264, 144, 48));
        assert!(fits(Family::Av1, 160, 160));
    }

    #[test]
    fn unlisted_and_unsupported_are_skipped() {
        let mut tried = Vec::new();
        let found = detect(Family::H264, true, &HashSet::new(), None, &mut HashSet::new(), &mut |c| {
            tried.push(c.name());
            Ok(Outcome::Works)
        })
        .unwrap();
        assert_eq!(found, None);
        assert!(tried.is_empty());
        assert!(!Vendor::MediaFoundation.supports(Family::Hevc, true));
        assert!(!Vendor::VideoToolbox.supports(Family::Av1, false));
    }

    #[test]
    fn cancellation_stops_detection() {
        let r =
            detect(Family::Hevc, false, &all_listed(), None, &mut HashSet::new(), &mut |_| Err(CodecError::Cancelled));
        if !platform_vendors().is_empty() {
            assert_eq!(r, Err(CodecError::Cancelled));
        }
    }

    #[test]
    fn parses_encoder_list() {
        let text = "Encoders:\n V..... = Video\n ------\n V....D hevc_nvenc           NVIDIA NVENC hevc encoder (codec hevc)\n A....D aac                  AAC\n V..... libsvtav1            SVT-AV1\n";
        let set = parse_encoder_list(text);
        assert!(set.contains("hevc_nvenc") && set.contains("libsvtav1"));
        assert!(!set.contains("aac"));
        assert!(!set.contains("="));
    }

    #[test]
    fn option_mapping() {
        let nv = HwEncoder { vendor: Vendor::Nvenc, family: Family::Hevc, variant: 0, device: None };
        let o = nv.options(true, Rate::Quality(24), 150);
        let get = |k: &str| o.iter().find(|(key, _)| *key == k).map(|(_, v)| v.as_str());
        assert_eq!(get("c"), Some("hevc_nvenc"));
        assert_eq!(get("preset"), Some("p7"));
        assert_eq!(get("multipass"), Some("fullres"));
        assert_eq!(get("cq"), Some("32"));
        assert_eq!(get("b"), Some("0"));
        assert_eq!(get("profile"), Some("main10"));
        assert_eq!(get("g"), Some("150"));
        assert_eq!(nv.pix_fmt(true), "p010le");

        let amf = HwEncoder { vendor: Vendor::Amf, family: Family::Hevc, variant: 0, device: None };
        let o = amf.options(false, Rate::Quality(24), 60);
        assert!(o.contains(&("qvbr_quality_level", "23".into())));
        let o = amf.options(false, Rate::Bitrate { average: 1_000_000, max: 1_500_000, buffer: 2_000_000 }, 60);
        assert!(o.contains(&("rc", "vbr_peak".into())) && o.contains(&("maxrate", "1500000".into())));
        let amf_av1 = HwEncoder { vendor: Vendor::Amf, family: Family::Av1, variant: 2, device: None };
        let o = amf_av1.options(false, Rate::Quality(24), 60);
        assert!(o.contains(&("rc", "cqp".into())) && o.contains(&("qp_i", "140".into())));

        let qsv = HwEncoder { vendor: Vendor::Qsv, family: Family::Hevc, variant: 0, device: None };
        assert!(qsv.options(false, Rate::Quality(24), 60).contains(&("global_quality", "28".into())));
        let qsv = HwEncoder { variant: 1, ..qsv };
        let o = qsv.options(false, Rate::Quality(24), 60);
        assert!(o.contains(&("q", "28".into())) && !o.iter().any(|(k, _)| *k == "global_quality"));

        let vaapi = HwEncoder {
            vendor: Vendor::Vaapi,
            family: Family::Av1,
            variant: 0,
            device: Some("/dev/dri/renderD128".into()),
        };
        let o = vaapi.options(false, Rate::Quality(24), 60);
        assert!(o.contains(&("rc_mode", "ICQ".into())) && o.contains(&("global_quality", "140".into())));
        let cqp = HwEncoder { variant: 1, ..vaapi.clone() };
        let o = cqp.options(false, Rate::Quality(24), 60);
        assert!(o.contains(&("rc_mode", "CQP".into())) && o.contains(&("global_quality", "140".into())));
        assert_eq!(vaapi.input_args().len(), 2);
        assert_eq!(vaapi.upload_filter(), Some("hwupload"));
        assert_eq!(percent_quality(24), 50);
        assert_eq!(percent_quality(40), 18);
    }
}
