//! GPU VA-API capability probe + capture planner (DESIGN.md §2).
//!
//! Shared by zerocap-probe (the doctor surface) and zerocap
//! (ZEROCAP_ENCODER=auto). The probe talks to libva directly
//! (vaGetDisplayDRM + vaQueryConfigProfiles/Entrypoints); it never parses
//! vainfo output. It changes nothing: no device state, no config files,
//! no services.

use std::collections::BTreeMap;
use std::ffi::{CStr, CString};
use std::fs;
use std::os::raw::{c_char, c_int, c_void};
use std::path::{Path, PathBuf};

// ---------------------------------------------------------------------------
// libva FFI (constants verified against /usr/include/va/va.h, libva 2.23)
// ---------------------------------------------------------------------------

pub type VaDisplay = *mut c_void;
pub type VaStatus = c_int;
pub type VaProfile = c_int;
pub type VaEntrypoint = c_int;

const VA_STATUS_SUCCESS: VaStatus = 0;
pub const VA_PROFILE_NONE: VaProfile = -1;
pub const VA_PROFILE_H264_MAIN: VaProfile = 6;
pub const VA_PROFILE_H264_HIGH: VaProfile = 7;
pub const VA_PROFILE_H264_CONSTRAINED_BASELINE: VaProfile = 13;
pub const VA_ENTRYPOINT_ENC_SLICE: VaEntrypoint = 6;
// VAEntrypointEncPicture (7) exists but is a picture/JPEG encoder entrypoint,
// not an H.264 slice encoder; the probe deliberately never counts it.
pub const VA_ENTRYPOINT_ENC_SLICE_LP: VaEntrypoint = 8;
pub const VA_ENTRYPOINT_VIDEO_PROC: VaEntrypoint = 10;

#[link(name = "va")]
extern "C" {
    fn vaInitialize(dpy: VaDisplay, major: *mut c_int, minor: *mut c_int) -> VaStatus;
    fn vaTerminate(dpy: VaDisplay) -> VaStatus;
    fn vaQueryConfigProfiles(
        dpy: VaDisplay,
        profiles: *mut VaProfile,
        num_profiles: *mut c_int,
    ) -> VaStatus;
    fn vaQueryConfigEntrypoints(
        dpy: VaDisplay,
        profile: VaProfile,
        entrypoints: *mut VaEntrypoint,
        num_entrypoints: *mut c_int,
    ) -> VaStatus;
    fn vaQueryVendorString(dpy: VaDisplay) -> *const c_char;
}

#[link(name = "va-drm")]
extern "C" {
    fn vaGetDisplayDRM(fd: c_int) -> VaDisplay;
}

pub fn profile_name(p: VaProfile) -> String {
    match p {
        -1 => "None".into(),
        0 => "MPEG2Simple".into(),
        1 => "MPEG2Main".into(),
        2 => "MPEG4Simple".into(),
        3 => "MPEG4AdvancedSimple".into(),
        4 => "MPEG4Main".into(),
        5 => "H264Baseline".into(),
        6 => "H264Main".into(),
        7 => "H264High".into(),
        8 => "VC1Simple".into(),
        9 => "VC1Main".into(),
        10 => "VC1Advanced".into(),
        11 => "H263Baseline".into(),
        12 => "JPEGBaseline".into(),
        13 => "H264ConstrainedBaseline".into(),
        14 => "VP8Version0_3".into(),
        15 => "H264MultiviewHigh".into(),
        16 => "H264StereoHigh".into(),
        17 => "HEVCMain".into(),
        18 => "HEVCMain10".into(),
        19 => "VP9Profile0".into(),
        20 => "VP9Profile1".into(),
        21 => "VP9Profile2".into(),
        22 => "VP9Profile3".into(),
        23 => "HEVCMain12".into(),
        24 => "HEVCMain422_10".into(),
        25 => "HEVCMain422_12".into(),
        26 => "HEVCMain444".into(),
        27 => "HEVCMain444_10".into(),
        28 => "HEVCMain444_12".into(),
        29 => "AV1Profile0".into(),
        30 => "AV1Profile1".into(),
        other => format!("Profile({other})"),
    }
}

pub fn entrypoint_name(e: VaEntrypoint) -> String {
    match e {
        1 => "VLD".into(),
        2 => "IZZ".into(),
        3 => "IDCT".into(),
        4 => "MoComp".into(),
        5 => "Deblocking".into(),
        6 => "EncSlice".into(),
        7 => "EncPicture".into(),
        8 => "EncSliceLP".into(),
        10 => "VideoProc".into(),
        11 => "FEI".into(),
        other => format!("Entrypoint({other})"),
    }
}

// ---------------------------------------------------------------------------
// Capability model (DESIGN.md §2.2)
// ---------------------------------------------------------------------------

#[derive(Default)]
pub struct VaCaps {
    pub vendor_string: String,
    pub version: (c_int, c_int),
    /// VAProfileNone entrypoints contain VideoProc.
    pub vpp: bool,
    /// H.264 profile -> encode entrypoints found (EncSlice / EncSliceLP).
    /// EncPicture is not an H.264 slice encoder and is deliberately ignored.
    pub h264_encode: BTreeMap<VaProfile, Vec<VaEntrypoint>>,
    /// Every profile -> entrypoints, for --verbose.
    pub all: Vec<(VaProfile, Vec<VaEntrypoint>)>,
}

impl VaCaps {
    pub fn has_h264_encode(&self) -> bool {
        !self.h264_encode.is_empty()
    }
    /// The entrypoint we would encode ConstrainedBaseline with, if any.
    pub fn baseline_entrypoint(&self) -> Option<VaEntrypoint> {
        self.h264_encode
            .get(&VA_PROFILE_H264_CONSTRAINED_BASELINE)
            .and_then(|eps| eps.first().copied())
    }
}

pub struct Device {
    pub name: String, // renderD128
    pub node: PathBuf,
    pub pci_vendor: u32,
    pub pci_device: u32,
    pub vendor_name: String,
    pub kernel_driver: String,
    pub card: Option<String>,              // card1
    pub connectors: Vec<(String, String)>, // (HDMI-A-4, connected|disconnected|unknown)
    pub boot_vga: bool,
    pub va: Result<VaCaps, String>,
}

impl Device {
    pub fn caps(&self) -> Option<&VaCaps> {
        self.va.as_ref().ok()
    }
    pub fn vpp(&self) -> bool {
        self.caps().map(|c| c.vpp).unwrap_or(false)
    }
    pub fn has_h264_encode(&self) -> bool {
        self.caps().map(|c| c.has_h264_encode()).unwrap_or(false)
    }
    pub fn connected_connector(&self) -> Option<&str> {
        self.connectors
            .iter()
            .find(|(_, status)| status == "connected")
            .map(|(name, _)| name.as_str())
    }
    pub fn short(&self) -> String {
        format!("{} ({})", self.node.display(), self.vendor_name)
    }
}

// ---------------------------------------------------------------------------
// sysfs enumeration
// ---------------------------------------------------------------------------

fn read_trim(path: &PathBuf) -> Option<String> {
    fs::read_to_string(path).ok().map(|s| s.trim().to_string())
}

fn parse_hex(s: &str) -> u32 {
    u32::from_str_radix(s.trim_start_matches("0x"), 16).unwrap_or(0)
}

fn vendor_name(id: u32) -> String {
    match id {
        0x8086 => "Intel".into(),
        0x1002 => "AMD".into(),
        0x10de => "NVIDIA".into(),
        other => format!("vendor {other:#06x}"),
    }
}

pub fn enumerate_devices() -> Vec<Device> {
    let mut names: Vec<String> = Vec::new();
    if let Ok(rd) = fs::read_dir("/sys/class/drm") {
        for e in rd.flatten() {
            let n = e.file_name().to_string_lossy().into_owned();
            if n.starts_with("renderD") {
                names.push(n);
            }
        }
    }
    names.sort_by_key(|n| {
        n.trim_start_matches("renderD")
            .parse::<u32>()
            .unwrap_or(u32::MAX)
    });

    let mut devs = Vec::new();
    for name in names {
        let base = PathBuf::from("/sys/class/drm").join(&name).join("device");
        let pci_vendor = read_trim(&base.join("vendor"))
            .map(|s| parse_hex(&s))
            .unwrap_or(0);
        let pci_device = read_trim(&base.join("device"))
            .map(|s| parse_hex(&s))
            .unwrap_or(0);
        let kernel_driver = fs::read_link(base.join("driver"))
            .ok()
            .and_then(|p| p.file_name().map(|f| f.to_string_lossy().into_owned()))
            .unwrap_or_else(|| "?".into());
        let boot_vga = read_trim(&base.join("boot_vga")).as_deref() == Some("1");

        // The card this render node belongs to, and its connectors.
        let mut card = None;
        let mut connectors = Vec::new();
        if let Ok(rd) = fs::read_dir(base.join("drm")) {
            for e in rd.flatten() {
                let n = e.file_name().to_string_lossy().into_owned();
                if n.len() > 4
                    && n.starts_with("card")
                    && n[4..].chars().all(|c| c.is_ascii_digit())
                {
                    card = Some(n);
                }
            }
        }
        if let Some(card_name) = &card {
            let prefix = format!("{card_name}-");
            if let Ok(rd) = fs::read_dir("/sys/class/drm") {
                for e in rd.flatten() {
                    let n = e.file_name().to_string_lossy().into_owned();
                    if let Some(conn) = n.strip_prefix(&prefix) {
                        let status =
                            read_trim(&e.path().join("status")).unwrap_or_else(|| "?".into());
                        connectors.push((conn.to_string(), status));
                    }
                }
            }
            connectors.sort();
        }

        let node = PathBuf::from("/dev/dri").join(&name);
        let va = probe_va(&node);
        devs.push(Device {
            name,
            node,
            pci_vendor,
            pci_device,
            vendor_name: vendor_name(pci_vendor),
            kernel_driver,
            card,
            connectors,
            boot_vga,
            va,
        });
    }
    devs
}

// ---------------------------------------------------------------------------
// libva probing
// ---------------------------------------------------------------------------

fn probe_va(node: &Path) -> Result<VaCaps, String> {
    let cpath = CString::new(node.to_string_lossy().as_bytes())
        .map_err(|_| "node path contains NUL".to_string())?;
    let fd = unsafe { libc::open(cpath.as_ptr(), libc::O_RDWR) };
    if fd < 0 {
        let err = std::io::Error::last_os_error();
        return Err(format!("open {} failed: {err}", node.display()));
    }
    // libva logs driver-open chatter ("Trying to open ..._drv_video.so") to
    // stderr at its default messaging level. A doctor tool's output is its
    // interface, so stderr is parked at /dev/null for the probing section;
    // everything the probe itself has to say travels via the Result.
    let saved_stderr = unsafe { libc::dup(libc::STDERR_FILENO) };
    let devnull =
        unsafe { libc::open(CString::new("/dev/null").unwrap().as_ptr(), libc::O_WRONLY) };
    if saved_stderr >= 0 && devnull >= 0 {
        unsafe { libc::dup2(devnull, libc::STDERR_FILENO) };
    }
    let result = unsafe { probe_va_inner(fd) };
    if saved_stderr >= 0 {
        unsafe {
            libc::dup2(saved_stderr, libc::STDERR_FILENO);
            libc::close(saved_stderr);
        }
    }
    if devnull >= 0 {
        unsafe { libc::close(devnull) };
    }
    unsafe {
        libc::close(fd);
    }
    result
}

unsafe fn probe_va_inner(fd: c_int) -> Result<VaCaps, String> {
    let dpy = vaGetDisplayDRM(fd);
    if dpy.is_null() {
        return Err("vaGetDisplayDRM returned null".into());
    }
    let mut major: c_int = 0;
    let mut minor: c_int = 0;
    let st = vaInitialize(dpy, &mut major, &mut minor);
    if st != VA_STATUS_SUCCESS {
        vaTerminate(dpy);
        return Err(format!("vaInitialize failed (VAStatus {st})"));
    }

    let vendor_string = {
        let p = vaQueryVendorString(dpy);
        if p.is_null() {
            String::new()
        } else {
            CStr::from_ptr(p).to_string_lossy().into_owned()
        }
    };

    const MAX_PROFILES: usize = 128;
    const MAX_ENTRYPOINTS: usize = 32;
    let mut profiles = [0 as VaProfile; MAX_PROFILES];
    let mut num_profiles: c_int = MAX_PROFILES as c_int;
    let st = vaQueryConfigProfiles(dpy, profiles.as_mut_ptr(), &mut num_profiles);
    if st != VA_STATUS_SUCCESS {
        vaTerminate(dpy);
        return Err(format!("vaQueryConfigProfiles failed (VAStatus {st})"));
    }

    let mut caps = VaCaps {
        vendor_string,
        version: (major, minor),
        ..Default::default()
    };
    for &profile in &profiles[..num_profiles.max(0) as usize] {
        let mut eps = [0 as VaEntrypoint; MAX_ENTRYPOINTS];
        let mut num_eps: c_int = MAX_ENTRYPOINTS as c_int;
        let st = vaQueryConfigEntrypoints(dpy, profile, eps.as_mut_ptr(), &mut num_eps);
        if st != VA_STATUS_SUCCESS {
            continue; // profile listed but not queryable; skip it
        }
        let eps: Vec<VaEntrypoint> = eps[..num_eps.max(0) as usize].to_vec();
        if profile == VA_PROFILE_NONE && eps.contains(&VA_ENTRYPOINT_VIDEO_PROC) {
            caps.vpp = true;
        }
        if matches!(
            profile,
            VA_PROFILE_H264_MAIN | VA_PROFILE_H264_HIGH | VA_PROFILE_H264_CONSTRAINED_BASELINE
        ) {
            let enc: Vec<VaEntrypoint> = eps
                .iter()
                .copied()
                .filter(|e| *e == VA_ENTRYPOINT_ENC_SLICE || *e == VA_ENTRYPOINT_ENC_SLICE_LP)
                .collect();
            if !enc.is_empty() {
                caps.h264_encode.insert(profile, enc);
            }
        }
        caps.all.push((profile, eps));
    }

    vaTerminate(dpy);
    Ok(caps)
}

// ---------------------------------------------------------------------------
// Capture-source determination (DESIGN.md §2.3)
// ---------------------------------------------------------------------------

pub fn pick_capture_device(devs: &[Device]) -> (usize, String) {
    // 1. Explicit override.
    if let Ok(want) = std::env::var("ZEROCAP_CAPTURE_DEVICE") {
        if let Some((i, _)) = devs
            .iter()
            .enumerate()
            .find(|(_, d)| d.name == want || d.node.to_string_lossy() == want)
        {
            return (
                i,
                format!("ZEROCAP_CAPTURE_DEVICE={want} (operator override)"),
            );
        }
    }
    // 2. Device driving a connected connector.
    for (i, d) in devs.iter().enumerate() {
        if let Some(conn) = d.connected_connector() {
            return (i, format!("drives connected output {conn}"));
        }
    }
    // 3. boot_vga device.
    for (i, d) in devs.iter().enumerate() {
        if d.boot_vga {
            return (
                i,
                "boot_vga GPU (no connected connector found; headless session renders on the primary GPU)".into(),
            );
        }
    }
    // 4. First render node.
    (0, "first render node (fallback)".into())
}

// ---------------------------------------------------------------------------
// Planner (DESIGN.md §2.4)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Strategy {
    ZeroCopySingle,
    ZeroCopyCross,
    CpuVaapi,
    CpuX264,
}

impl Strategy {
    /// Human-readable plan name (the phase 1 doctor wording).
    pub fn name(&self) -> &'static str {
        match self {
            Strategy::ZeroCopySingle => "zero-copy, single-device",
            Strategy::ZeroCopyCross => "zero-copy, cross-device",
            Strategy::CpuVaapi => "cpu-convert + vaapi-encode",
            Strategy::CpuX264 => "cpu-convert + x264",
        }
    }
    /// Machine-readable slug for --format env / JSON.
    pub fn slug(&self) -> &'static str {
        match self {
            Strategy::ZeroCopySingle => "zerocopy-single-device",
            Strategy::ZeroCopyCross => "zerocopy-cross-device",
            Strategy::CpuVaapi => "cpu-vaapi",
            Strategy::CpuX264 => "cpu-x264",
        }
    }
    /// The pipeline family that executes this plan at the capture level:
    /// GPU zero-copy, CPU-convert + VA-API encode, or software x264.
    pub fn encoder(&self) -> &'static str {
        match self {
            Strategy::ZeroCopySingle | Strategy::ZeroCopyCross => "zerocopy",
            Strategy::CpuVaapi => "vaapi",
            Strategy::CpuX264 => "x264",
        }
    }
}

#[derive(Clone, Debug)]
pub enum ConvertLoc {
    /// Colour conversion on this device's VPP.
    Vpp(PathBuf),
    Cpu,
}

#[derive(Clone, Debug)]
pub enum EncodeLoc {
    Vaapi { node: PathBuf, entrypoint: String },
    X264,
}

/// A strategy the planner considered and rejected, with the reason.
/// The same reasons also appear as free-text `notes` in the human
/// report; this structured form is what the diagnostic JSON mode
/// (`zerocap-probe --diagnose`) emits, so fallback decisions are
/// machine-readable.
#[derive(Clone, Debug)]
pub struct Rejection {
    pub strategy: Strategy,
    pub reason: String,
}

pub struct Plan {
    pub strategy: Strategy,
    pub capture_node: PathBuf,
    pub capture_desc: String,
    pub convert: ConvertLoc,
    pub encode: EncodeLoc,
    pub lines: Vec<String>,
    pub notes: Vec<String>,
    pub fallback: Vec<Strategy>,
    pub rejected: Vec<Rejection>,
}

pub fn plan(devs: &[Device], capture_idx: usize) -> Plan {
    let cap = &devs[capture_idx];
    let mut notes: Vec<String> = Vec::new();
    let mut rejected: Vec<Rejection> = Vec::new();

    let encoders: Vec<&Device> = devs.iter().filter(|d| d.has_h264_encode()).collect();
    let other_encoder = encoders
        .iter()
        .copied()
        .find(|d| d.name != cap.name)
        // Prefer the lowest render node among the other encoders.
        .or_else(|| encoders.first().copied());

    // Strategy 1: zero-copy, single-device.
    if cap.vpp() && cap.has_h264_encode() {
        let ep = cap
            .caps()
            .and_then(|c| c.baseline_entrypoint())
            .map(entrypoint_name)
            .unwrap_or_else(|| "?".into());
        return Plan {
            strategy: Strategy::ZeroCopySingle,
            capture_node: cap.node.clone(),
            capture_desc: cap.short(),
            convert: ConvertLoc::Vpp(cap.node.clone()),
            encode: EncodeLoc::Vaapi {
                node: cap.node.clone(),
                entrypoint: ep.clone(),
            },
            lines: vec![
                format!("capture  {} — compositor dma-buf", cap.short()),
                format!("convert  {} — VPP", cap.short()),
                format!(
                    "encode   {} — h264_vaapi, ConstrainedBaseline via {ep}",
                    cap.short()
                ),
            ],
            notes,
            fallback: fallback_chain(devs),
            rejected,
        };
    }
    if cap.vpp() && !cap.has_h264_encode() {
        let reason = format!(
            "capture device {} has VPP but no H.264 encode entrypoint",
            cap.node.display()
        );
        notes.push(format!(
            "strategy 1 (zero-copy single-device) rejected: {reason}"
        ));
        rejected.push(Rejection {
            strategy: Strategy::ZeroCopySingle,
            reason,
        });
    } else if !cap.vpp() {
        let reason = format!(
            "capture device {} has no VideoProc entrypoint",
            cap.node.display()
        );
        notes.push(format!(
            "strategy 1 (zero-copy single-device) rejected: {reason}"
        ));
        rejected.push(Rejection {
            strategy: Strategy::ZeroCopySingle,
            reason,
        });
    }

    // Strategy 2: zero-copy, cross-device.
    if cap.vpp() {
        if let Some(enc) = other_encoder {
            if enc.name != cap.name {
                let ep = enc
                    .caps()
                    .and_then(|c| c.baseline_entrypoint())
                    .map(entrypoint_name)
                    .unwrap_or_else(|| "?".into());
                return Plan {
                    strategy: Strategy::ZeroCopyCross,
                    capture_node: cap.node.clone(),
                    capture_desc: cap.short(),
                    convert: ConvertLoc::Vpp(cap.node.clone()),
                    encode: EncodeLoc::Vaapi {
                        node: enc.node.clone(),
                        entrypoint: ep.clone(),
                    },
                    lines: vec![
                        format!("capture  {} — compositor dma-buf", cap.short()),
                        format!("convert  {} — VPP", cap.short()),
                        format!(
                            "encode   {} — h264_vaapi, ConstrainedBaseline via {ep}",
                            enc.short()
                        ),
                    ],
                    notes,
                    fallback: fallback_chain(devs),
                    rejected,
                };
            }
        }
        let reason = "no other device has an H.264 encode entrypoint".to_string();
        notes.push(format!(
            "strategy 2 (zero-copy cross-device) rejected: {reason}"
        ));
        rejected.push(Rejection {
            strategy: Strategy::ZeroCopyCross,
            reason,
        });
    } else {
        // No VPP on the capture device: cross-device zero-copy needs the
        // same VPP conversion as single-device, so it is out as well.
        // (No note: the strategy 1 note already states the missing VPP.)
        rejected.push(Rejection {
            strategy: Strategy::ZeroCopyCross,
            reason: format!(
                "capture device {} has no VideoProc entrypoint (zero-copy conversion requires VPP)",
                cap.node.display()
            ),
        });
    }

    // Strategy 3: CPU convert + VA-API encode (prefer encoder on capture device).
    let enc_dev = if cap.has_h264_encode() {
        Some(cap)
    } else {
        other_encoder
    };
    if let Some(enc) = enc_dev {
        let ep = enc
            .caps()
            .and_then(|c| c.baseline_entrypoint())
            .map(entrypoint_name)
            .unwrap_or_else(|| "?".into());
        notes.push(format!(
            "strategy 3 (CPU convert + VA-API encode) selected: encode on {}; capture device {} {}",
            enc.node.display(),
            cap.node.display(),
            if cap.vpp() {
                "conversion stays on the CPU in this phase (zero-copy needs an encoder the plan can pair)"
            } else {
                "has no VPP, so conversion is on the CPU"
            }
        ));
        return Plan {
            strategy: Strategy::CpuVaapi,
            capture_node: cap.node.clone(),
            capture_desc: cap.short(),
            convert: ConvertLoc::Cpu,
            encode: EncodeLoc::Vaapi {
                node: enc.node.clone(),
                entrypoint: ep,
            },
            lines: vec![
                format!("capture  {} — compositor dma-buf", cap.short()),
                "convert  CPU — XRGB -> NV12".into(),
                format!(
                    "encode   {} — h264_vaapi, ConstrainedBaseline via {}",
                    enc.short(),
                    enc.caps()
                        .and_then(|c| c.baseline_entrypoint())
                        .map(entrypoint_name)
                        .unwrap_or_else(|| "?".into())
                ),
            ],
            notes,
            fallback: vec![Strategy::CpuX264],
            rejected,
        };
    }

    // Strategy 4: software.
    let reason = "no device exposes an H.264 encode entrypoint".to_string();
    notes.push(format!(
        "strategy 3 rejected: {reason}; strategy 4 (software) selected"
    ));
    rejected.push(Rejection {
        strategy: Strategy::CpuVaapi,
        reason,
    });
    Plan {
        strategy: Strategy::CpuX264,
        capture_node: cap.node.clone(),
        capture_desc: cap.short(),
        convert: ConvertLoc::Cpu,
        encode: EncodeLoc::X264,
        lines: vec![
            format!("capture  {} — compositor dma-buf", cap.short()),
            "convert  CPU — XRGB -> NV12".into(),
            "encode   CPU — libx264".into(),
        ],
        notes,
        fallback: Vec::new(),
        rejected,
    }
}

fn fallback_chain(devs: &[Device]) -> Vec<Strategy> {
    let mut chain = Vec::new();
    if devs.iter().any(|d| d.has_h264_encode()) {
        chain.push(Strategy::CpuVaapi);
    }
    chain.push(Strategy::CpuX264);
    chain
}

// ---------------------------------------------------------------------------
// Doctor report (human-readable; the phase 1 zerocap-probe output)
// ---------------------------------------------------------------------------

pub fn doctor_report(devs: &[Device], verbose: bool) -> String {
    let mut out = String::new();
    out.push_str("zerocap-probe — GPU / VA-API capability scan\n\n");
    if devs.is_empty() {
        out.push_str("no render nodes found under /sys/class/drm\n");
        return out;
    }

    for d in devs {
        out.push_str(&format!(
            "{} — {} (PCI {:04x}:{:04x}), kernel driver {}\n",
            d.node.display(),
            d.vendor_name,
            d.pci_vendor,
            d.pci_device,
            d.kernel_driver
        ));
        match &d.va {
            Ok(caps) => {
                out.push_str(&format!(
                    "  VA driver : {} [VA-API {}.{}]\n",
                    caps.vendor_string, caps.version.0, caps.version.1
                ));
                out.push_str(&format!(
                    "  VPP       : {}\n",
                    if caps.vpp {
                        "yes (VideoProc on VAProfileNone)"
                    } else {
                        "no"
                    }
                ));
                if caps.has_h264_encode() {
                    let parts: Vec<String> = caps
                        .h264_encode
                        .iter()
                        .map(|(p, eps)| {
                            let names: Vec<String> =
                                eps.iter().map(|e| entrypoint_name(*e)).collect();
                            format!("{} [{}]", profile_name(*p), names.join(", "))
                        })
                        .collect();
                    out.push_str(&format!("  H.264 enc : {}\n", parts.join("; ")));
                } else {
                    out.push_str(
                        "  H.264 enc : none (H.264 profiles expose no encode entrypoint)\n",
                    );
                }
                if verbose {
                    for (p, eps) in &caps.all {
                        let names: Vec<String> = eps.iter().map(|e| entrypoint_name(*e)).collect();
                        out.push_str(&format!(
                            "    {:28} {}\n",
                            profile_name(*p),
                            names.join(", ")
                        ));
                    }
                }
            }
            Err(e) => out.push_str(&format!("  VA probe  : FAILED — {e}\n")),
        }
        let conns: Vec<String> = d
            .connectors
            .iter()
            .map(|(n, s)| format!("{n}={s}"))
            .collect();
        out.push_str(&format!(
            "  outputs   : {} {} (boot_vga: {})\n",
            d.card.as_deref().unwrap_or("card?"),
            if conns.is_empty() {
                "none".into()
            } else {
                conns.join(", ")
            },
            if d.boot_vga { "yes" } else { "no" }
        ));
        out.push('\n');
    }

    let (cap_idx, why) = pick_capture_device(devs);
    let cap = &devs[cap_idx];
    out.push_str(&format!("Capture source: {} — {why}\n", cap.short()));
    let p = plan(devs, cap_idx);
    out.push_str(&format!("Plan: {}\n", p.strategy.name()));
    for line in &p.lines {
        out.push_str(&format!("  {line}\n"));
    }
    for note in &p.notes {
        out.push_str(&format!("  note: {note}\n"));
    }
    if !p.fallback.is_empty() {
        let names: Vec<&str> = p.fallback.iter().map(|s| s.name()).collect();
        out.push_str(&format!("  fallback chain: {}\n", names.join(" -> ")));
    }
    out
}

// ---------------------------------------------------------------------------
// zerocopy-capture binary search (shared by zerocap's exec path in main.rs
// and the --diagnose report, so the two can never disagree)
// ---------------------------------------------------------------------------

/// One candidate location for the `zerocopy-capture` C binary, with the
/// outcome of probing it.
#[derive(Debug, Clone)]
pub struct ZerocopyBinaryCandidate {
    /// Candidate path as constructed (the last candidate is the bare
    /// name `zerocopy-capture`, resolved against the process CWD / PATH
    /// lookup rules of the OS, exactly as the exec path uses it).
    pub path: PathBuf,
    /// Where this candidate came from: `env:ZEROCAP_ZEROCOPY_BIN`,
    /// `exe-dir`, `exe-dir/../gpu`, `exe-dir/../../gpu`, or `path`.
    pub source: &'static str,
    /// Anything exists at this path.
    pub exists: bool,
    /// A regular file exists at this path (the exec path's criterion).
    pub is_file: bool,
    /// This is the candidate the exec path would use (first regular file).
    pub selected: bool,
}

/// Result of searching every candidate location for `zerocopy-capture`.
#[derive(Debug, Clone)]
pub struct ZerocopyBinarySearch {
    pub candidates: Vec<ZerocopyBinaryCandidate>,
    /// The candidate the exec path would run, if any.
    pub selected: Option<PathBuf>,
}

/// The candidate list, in search order: the `ZEROCAP_ZEROCOPY_BIN`
/// override, next to the running executable, the `gpu/` subdir of the
/// source-tree layouts, then the bare name.
pub fn zerocopy_binary_candidates(
    env_override: Option<PathBuf>,
    exe_dir: Option<&Path>,
) -> Vec<(PathBuf, &'static str)> {
    let mut out: Vec<(PathBuf, &'static str)> = Vec::new();
    if let Some(p) = env_override {
        out.push((p, "env:ZEROCAP_ZEROCOPY_BIN"));
    }
    if let Some(dir) = exe_dir {
        out.push((dir.join("zerocopy-capture"), "exe-dir"));
        out.push((dir.join("../gpu/zerocopy-capture"), "exe-dir/../gpu"));
        out.push((dir.join("../../gpu/zerocopy-capture"), "exe-dir/../../gpu"));
    }
    out.push((PathBuf::from("zerocopy-capture"), "path"));
    out
}

/// Probe every candidate on disk. The selection rule matches the exec
/// path in main.rs: the first candidate that is a regular file wins.
pub fn search_zerocopy_binary(
    env_override: Option<PathBuf>,
    exe_dir: Option<&Path>,
) -> ZerocopyBinarySearch {
    let mut selected: Option<PathBuf> = None;
    let candidates = zerocopy_binary_candidates(env_override, exe_dir)
        .into_iter()
        .map(|(path, source)| {
            let md = fs::metadata(&path).ok();
            let exists = md.is_some();
            let is_file = md.map(|m| m.is_file()).unwrap_or(false);
            let sel = is_file && selected.is_none();
            if sel {
                selected = Some(path.clone());
            }
            ZerocopyBinaryCandidate {
                path,
                source,
                exists,
                is_file,
                selected: sel,
            }
        })
        .collect();
    ZerocopyBinarySearch {
        candidates,
        selected,
    }
}

/// Search using this process's real environment: the
/// `ZEROCAP_ZEROCOPY_BIN` variable and the running executable's
/// directory.
pub fn probe_zerocopy_binary() -> ZerocopyBinarySearch {
    let env_override = std::env::var_os("ZEROCAP_ZEROCOPY_BIN").map(PathBuf::from);
    let exe = std::env::current_exe().ok();
    let exe_dir = exe.as_deref().and_then(|e| e.parent());
    search_zerocopy_binary(env_override, exe_dir)
}

/// The `zerocopy_binary` section of the diagnostic report: every
/// candidate with its probe outcome, the selected binary, and whether
/// a zero-copy strategy can actually run end to end (a zero-copy plan
/// was chosen *and* the C binary was found).
pub fn zerocopy_binary_json(
    search: &ZerocopyBinarySearch,
    plan_is_zerocopy: bool,
) -> serde_json::Value {
    let found = search.selected.is_some();
    let can_run = found && plan_is_zerocopy;
    let reason = if can_run {
        "zerocopy-capture found and the plan selects a zero-copy strategy"
    } else if !found {
        "zerocopy-capture not found in any candidate location (build gpu/ or set ZEROCAP_ZEROCOPY_BIN); zero-copy strategies cannot run"
    } else {
        "zerocopy-capture found, but the plan does not select a zero-copy strategy"
    };
    serde_json::json!({
        "binary": "zerocopy-capture",
        "candidates": search.candidates.iter().map(|c| {
            serde_json::json!({
                "path": c.path.display().to_string(),
                "source": c.source,
                "exists": c.exists,
                "is_file": c.is_file,
                "selected": c.selected,
            })
        }).collect::<Vec<_>>(),
        "selected": search.selected.as_ref().map(|p| p.display().to_string()),
        "found": found,
        "plan_is_zerocopy": plan_is_zerocopy,
        "can_run_zerocopy": can_run,
        "reason": reason,
    })
}

// ---------------------------------------------------------------------------
// Diagnostic report (structured JSON; `zerocap-probe --diagnose`)
// ---------------------------------------------------------------------------

/// Full capability-planning diagnostic as one structured JSON value.
///
/// `--format json` on zerocap-probe prints only the chosen plan. This
/// diagnostic mode is the superset a bug report or a support script
/// needs: every device's VA-API state, the H.264 encoder candidates
/// (profile -> encode entrypoints) per device, the capture-source
/// choice and its reason, the chosen plan, its fallback chain, and the
/// structured rejection reason for every strategy the planner ruled
/// out on the way to that plan, plus the `zerocopy-capture` binary
/// search (every candidate, which one was selected, and whether a
/// zero-copy strategy can actually run).
pub fn diagnostic_json(devs: &[Device], verbose: bool) -> serde_json::Value {
    let devices: Vec<serde_json::Value> = devs
        .iter()
        .map(|d| {
            let va = match &d.va {
                Ok(caps) => {
                    let candidates: Vec<serde_json::Value> = caps
                        .h264_encode
                        .iter()
                        .map(|(p, eps)| {
                            serde_json::json!({
                                "profile": profile_name(*p),
                                "profile_id": p,
                                "entrypoints": eps.iter().map(|e| {
                                    serde_json::json!({
                                        "name": entrypoint_name(*e),
                                        "id": e,
                                    })
                                }).collect::<Vec<_>>(),
                            })
                        })
                        .collect();
                    let mut v = serde_json::json!({
                        "status": "ok",
                        "error": null,
                        "vendor_string": caps.vendor_string,
                        "version": [caps.version.0, caps.version.1],
                        "vpp": caps.vpp,
                        "h264_encode_candidates": candidates,
                    });
                    if verbose {
                        v["profiles"] = serde_json::json!(caps
                            .all
                            .iter()
                            .map(|(p, eps)| {
                                serde_json::json!({
                                    "profile": profile_name(*p),
                                    "profile_id": p,
                                    "entrypoints": eps
                                        .iter()
                                        .map(|e| entrypoint_name(*e))
                                        .collect::<Vec<_>>(),
                                })
                            })
                            .collect::<Vec<_>>());
                    }
                    v
                }
                Err(e) => serde_json::json!({
                    "status": "error",
                    "error": e,
                    "vendor_string": null,
                    "version": null,
                    "vpp": false,
                    "h264_encode_candidates": [],
                }),
            };
            serde_json::json!({
                "name": d.name,
                "node": d.node.display().to_string(),
                "pci_vendor": format!("{:#06x}", d.pci_vendor),
                "pci_vendor_name": d.vendor_name,
                "pci_device": format!("{:#06x}", d.pci_device),
                "kernel_driver": d.kernel_driver,
                "card": d.card,
                "boot_vga": d.boot_vga,
                "connectors": d.connectors.iter().map(|(n, s)| {
                    serde_json::json!({ "name": n, "status": s })
                }).collect::<Vec<_>>(),
                "va": va,
            })
        })
        .collect();

    let no_devices_rejected: Vec<serde_json::Value> = [
        Strategy::ZeroCopySingle,
        Strategy::ZeroCopyCross,
        Strategy::CpuVaapi,
    ]
    .iter()
    .map(|s| {
        serde_json::json!({
            "strategy": s.name(),
            "strategy_slug": s.slug(),
            "reason": "no render nodes found under /sys/class/drm",
        })
    })
    .collect();
    let (capture, plan) = if devs.is_empty() {
        (
            serde_json::Value::Null,
            serde_json::json!({
                "strategy": Strategy::CpuX264.name(),
                "strategy_slug": Strategy::CpuX264.slug(),
                "encoder": Strategy::CpuX264.encoder(),
                "capture_device": null,
                "convert": "cpu",
                "convert_device": null,
                "encode": { "kind": "x264" },
                "lines": [],
                "notes": ["no render nodes found under /sys/class/drm"],
                "fallback": [],
                "rejected": no_devices_rejected,
            }),
        )
    } else {
        let (cap_idx, why) = pick_capture_device(devs);
        let p = plan(devs, cap_idx);
        let (convert, convert_device) = match &p.convert {
            ConvertLoc::Vpp(node) => ("vpp", Some(node.display().to_string())),
            ConvertLoc::Cpu => ("cpu", None),
        };
        let encode = match &p.encode {
            EncodeLoc::Vaapi { node, entrypoint } => serde_json::json!({
                "kind": "vaapi",
                "device": node.display().to_string(),
                "entrypoint": entrypoint,
            }),
            EncodeLoc::X264 => serde_json::json!({ "kind": "x264" }),
        };
        (
            serde_json::json!({
                "device": p.capture_node.display().to_string(),
                "description": p.capture_desc,
                "reason": why,
            }),
            serde_json::json!({
                "strategy": p.strategy.name(),
                "strategy_slug": p.strategy.slug(),
                "encoder": p.strategy.encoder(),
                "capture_device": p.capture_node.display().to_string(),
                "convert": convert,
                "convert_device": convert_device,
                "encode": encode,
                "lines": p.lines,
                "notes": p.notes,
                "fallback": p.fallback.iter().map(|s| {
                    serde_json::json!({
                        "strategy": s.name(),
                        "strategy_slug": s.slug(),
                        "encoder": s.encoder(),
                    })
                }).collect::<Vec<_>>(),
                "rejected": p.rejected.iter().map(|r| {
                    serde_json::json!({
                        "strategy": r.strategy.name(),
                        "strategy_slug": r.strategy.slug(),
                        "reason": r.reason,
                    })
                }).collect::<Vec<_>>(),
            }),
        )
    };

    let plan_is_zerocopy = plan["encoder"].as_str() == Some("zerocopy");
    serde_json::json!({
        "schema_version": 1,
        "tool": "zerocap-probe --diagnose",
        "devices": devices,
        "capture": capture,
        "plan": plan,
        "zerocopy_binary": zerocopy_binary_json(&probe_zerocopy_binary(), plan_is_zerocopy),
    })
}

/// The capability probe as one machine-readable JSON value
/// (`zerocap --probe --json`, `zerocap-probe --json`).
///
/// This is the lightweight probe surface, deliberately smaller than
/// [`diagnostic_json`]: every device's VA-API state in summary form
/// (vendor, version, VPP, and the H.264 encoder plan inputs — which
/// profiles expose slice-encode entrypoints, and which entrypoint a
/// ConstrainedBaseline encode would use), the capture-source choice
/// and its reason, and the chosen encoder plan (strategy, convert and
/// encode locations, fallback slugs, planner notes). Scripts that
/// only need "what would zerocap do on this machine" should consume
/// this instead of parsing the human doctor report.
pub fn probe_json(devs: &[Device]) -> serde_json::Value {
    let devices: Vec<serde_json::Value> = devs
        .iter()
        .map(|d| {
            let vaapi = match &d.va {
                Ok(caps) => serde_json::json!({
                    "status": "ok",
                    "error": null,
                    "vendor_string": caps.vendor_string,
                    "version": [caps.version.0, caps.version.1],
                    "vpp": caps.vpp,
                    "h264_encode": caps.has_h264_encode(),
                    "h264_encode_profiles": caps
                        .h264_encode
                        .iter()
                        .map(|(p, eps)| {
                            serde_json::json!({
                                "profile": profile_name(*p),
                                "profile_id": p,
                                "entrypoints": eps
                                    .iter()
                                    .map(|e| entrypoint_name(*e))
                                    .collect::<Vec<_>>(),
                            })
                        })
                        .collect::<Vec<_>>(),
                    "baseline_entrypoint": caps
                        .baseline_entrypoint()
                        .map(entrypoint_name),
                }),
                Err(e) => serde_json::json!({
                    "status": "error",
                    "error": e,
                    "vendor_string": null,
                    "version": null,
                    "vpp": false,
                    "h264_encode": false,
                    "h264_encode_profiles": [],
                    "baseline_entrypoint": null,
                }),
            };
            serde_json::json!({
                "name": d.name,
                "node": d.node.display().to_string(),
                "pci_vendor": format!("{:#06x}", d.pci_vendor),
                "pci_vendor_name": d.vendor_name,
                "pci_device": format!("{:#06x}", d.pci_device),
                "kernel_driver": d.kernel_driver,
                "card": d.card,
                "boot_vga": d.boot_vga,
                "vaapi": vaapi,
            })
        })
        .collect();

    let plan = if devs.is_empty() {
        serde_json::json!({
            "strategy": Strategy::CpuX264.name(),
            "strategy_slug": Strategy::CpuX264.slug(),
            "capture_device": null,
            "capture_reason": "no render nodes found under /sys/class/drm",
            "convert": "cpu",
            "convert_device": null,
            "encoder": Strategy::CpuX264.encoder(),
            "encode": { "kind": "x264" },
            "encode_device": null,
            "fallback": [],
            "notes": [],
        })
    } else {
        let (cap_idx, why) = pick_capture_device(devs);
        let p = plan(devs, cap_idx);
        let (convert, convert_device) = match &p.convert {
            ConvertLoc::Vpp(node) => ("vpp", Some(node.display().to_string())),
            ConvertLoc::Cpu => ("cpu", None),
        };
        let (encode, encode_device) = match &p.encode {
            EncodeLoc::Vaapi { node, entrypoint } => (
                serde_json::json!({
                    "kind": "vaapi",
                    "device": node.display().to_string(),
                    "entrypoint": entrypoint,
                }),
                Some(node.display().to_string()),
            ),
            EncodeLoc::X264 => (serde_json::json!({ "kind": "x264" }), None),
        };
        serde_json::json!({
            "strategy": p.strategy.name(),
            "strategy_slug": p.strategy.slug(),
            "capture_device": p.capture_node.display().to_string(),
            "capture_reason": why,
            "convert": convert,
            "convert_device": convert_device,
            "encoder": p.strategy.encoder(),
            "encode": encode,
            "encode_device": encode_device,
            "fallback": p.fallback.iter().map(|s| s.slug()).collect::<Vec<_>>(),
            "notes": p.notes,
        })
    };

    serde_json::json!({
        "schema_version": 1,
        "tool": "zerocap-probe",
        "devices": devices,
        "plan": plan,
    })
}

// ---------------------------------------------------------------------------
// Unit tests (pure logic only: names, planner, capture-source choice)
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn caps(vpp: bool, encode_profiles: &[(VaProfile, VaEntrypoint)]) -> VaCaps {
        let mut h264_encode: BTreeMap<VaProfile, Vec<VaEntrypoint>> = BTreeMap::new();
        for &(p, e) in encode_profiles {
            h264_encode.entry(p).or_default().push(e);
        }
        VaCaps {
            vendor_string: "test".into(),
            version: (2, 20),
            vpp,
            h264_encode,
            all: Vec::new(),
        }
    }

    fn device(name: &str, va: Result<VaCaps, String>) -> Device {
        Device {
            name: name.into(),
            node: PathBuf::from(format!("/dev/dri/{name}")),
            pci_vendor: 0x8086,
            pci_device: 0,
            vendor_name: "Intel".into(),
            kernel_driver: "i915".into(),
            card: None,
            connectors: Vec::new(),
            boot_vga: false,
            va,
        }
    }

    const ENC: &[(VaProfile, VaEntrypoint)] = &[(
        VA_PROFILE_H264_CONSTRAINED_BASELINE,
        VA_ENTRYPOINT_ENC_SLICE_LP,
    )];

    #[test]
    fn profile_and_entrypoint_names() {
        assert_eq!(profile_name(VA_PROFILE_NONE), "None");
        assert_eq!(profile_name(VA_PROFILE_H264_HIGH), "H264High");
        assert_eq!(
            profile_name(VA_PROFILE_H264_CONSTRAINED_BASELINE),
            "H264ConstrainedBaseline"
        );
        assert_eq!(profile_name(999), "Profile(999)");
        assert_eq!(entrypoint_name(VA_ENTRYPOINT_ENC_SLICE), "EncSlice");
        // The low-power entrypoint is the one Intel iGPUs expose; it must
        // keep its own name (the detection trap in the module docs).
        assert_eq!(entrypoint_name(VA_ENTRYPOINT_ENC_SLICE_LP), "EncSliceLP");
        assert_eq!(entrypoint_name(VA_ENTRYPOINT_VIDEO_PROC), "VideoProc");
        assert_eq!(entrypoint_name(999), "Entrypoint(999)");
    }

    #[test]
    fn va_caps_encode_queries() {
        let c = caps(false, ENC);
        assert!(c.has_h264_encode());
        assert_eq!(c.baseline_entrypoint(), Some(VA_ENTRYPOINT_ENC_SLICE_LP));
        let empty = caps(true, &[]);
        assert!(!empty.has_h264_encode());
        assert_eq!(empty.baseline_entrypoint(), None);
        // Encode on a non-baseline profile still counts as H.264 encode,
        // but yields no baseline entrypoint.
        let main_only = caps(false, &[(VA_PROFILE_H264_MAIN, VA_ENTRYPOINT_ENC_SLICE)]);
        assert!(main_only.has_h264_encode());
        assert_eq!(main_only.baseline_entrypoint(), None);
    }

    #[test]
    fn strategy_metadata_is_consistent() {
        for s in [
            Strategy::ZeroCopySingle,
            Strategy::ZeroCopyCross,
            Strategy::CpuVaapi,
            Strategy::CpuX264,
        ] {
            assert!(!s.name().is_empty());
            assert!(!s.slug().is_empty());
            assert!(!s.encoder().is_empty());
        }
        assert_eq!(Strategy::ZeroCopySingle.encoder(), "zerocopy");
        assert_eq!(Strategy::ZeroCopyCross.encoder(), "zerocopy");
        assert_eq!(Strategy::CpuVaapi.encoder(), "vaapi");
        assert_eq!(Strategy::CpuX264.encoder(), "x264");
        assert_eq!(Strategy::CpuX264.slug(), "cpu-x264");
    }

    #[test]
    fn plan_zero_copy_single_device() {
        let devs = vec![device("renderD128", Ok(caps(true, ENC)))];
        let p = plan(&devs, 0);
        assert_eq!(p.strategy, Strategy::ZeroCopySingle);
        assert!(matches!(p.convert, ConvertLoc::Vpp(_)));
        assert!(matches!(p.encode, EncodeLoc::Vaapi { .. }));
        assert_eq!(p.fallback, vec![Strategy::CpuVaapi, Strategy::CpuX264]);
    }

    #[test]
    fn plan_zero_copy_cross_device() {
        let devs = vec![
            device("renderD128", Ok(caps(true, &[]))),
            device("renderD129", Ok(caps(false, ENC))),
        ];
        let p = plan(&devs, 0);
        assert_eq!(p.strategy, Strategy::ZeroCopyCross);
        assert!(matches!(p.convert, ConvertLoc::Vpp(_)));
        match &p.encode {
            EncodeLoc::Vaapi { node, .. } => {
                assert_eq!(node, &PathBuf::from("/dev/dri/renderD129"))
            }
            other => panic!("expected Vaapi encode, got {other:?}"),
        }
    }

    #[test]
    fn plan_cpu_vaapi_when_no_vpp() {
        let devs = vec![device("renderD128", Ok(caps(false, ENC)))];
        let p = plan(&devs, 0);
        assert_eq!(p.strategy, Strategy::CpuVaapi);
        assert!(matches!(p.convert, ConvertLoc::Cpu));
        assert_eq!(p.fallback, vec![Strategy::CpuX264]);
    }

    #[test]
    fn plan_cpu_x264_when_no_encoder_anywhere() {
        let devs = vec![
            device("renderD128", Ok(caps(true, &[]))),
            device("renderD129", Err("open failed".into())),
        ];
        let p = plan(&devs, 0);
        assert_eq!(p.strategy, Strategy::CpuX264);
        assert!(matches!(p.encode, EncodeLoc::X264));
        assert!(p.fallback.is_empty());
        assert!(!p.notes.is_empty());
    }

    #[test]
    fn plan_tolerates_failed_probe() {
        // A device whose VA probe failed must behave as "no caps",
        // never panic the planner.
        let devs = vec![device("renderD128", Err("vaInitialize failed".into()))];
        let p = plan(&devs, 0);
        assert_eq!(p.strategy, Strategy::CpuX264);
    }

    #[test]
    fn pick_capture_prefers_connected_then_boot_vga_then_first() {
        let mut a = device("renderD128", Err("x".into()));
        let mut b = device("renderD129", Err("x".into()));
        // Neither connected nor boot_vga: first node wins.
        let devs = vec![
            device("renderD128", Err("x".into())),
            device("renderD129", Err("x".into())),
        ];
        assert_eq!(pick_capture_device(&devs).0, 0);
        // boot_vga beats first.
        b.boot_vga = true;
        let devs = vec![device("renderD128", Err("x".into())), b];
        assert_eq!(pick_capture_device(&devs).0, 1);
        // A connected connector beats boot_vga.
        a.connectors = vec![("HDMI-A-1".into(), "connected".into())];
        let mut b2 = device("renderD129", Err("x".into()));
        b2.boot_vga = true;
        let devs = vec![a, b2];
        let (idx, why) = pick_capture_device(&devs);
        assert_eq!(idx, 0);
        assert!(why.contains("HDMI-A-1"), "why: {why}");
    }

    #[test]
    fn doctor_report_smoke_no_devices() {
        let out = doctor_report(&[], false);
        assert!(out.contains("no render nodes"), "report: {out}");
    }

    #[test]
    fn plan_records_structured_rejections() {
        // VPP but no encoder anywhere: strategies 1, 2 and 3 are all
        // rejected with reasons, in consideration order.
        let devs = vec![device("renderD128", Ok(caps(true, &[])))];
        let p = plan(&devs, 0);
        assert_eq!(p.strategy, Strategy::CpuX264);
        let rejected: Vec<Strategy> = p.rejected.iter().map(|r| r.strategy).collect();
        assert_eq!(
            rejected,
            vec![
                Strategy::ZeroCopySingle,
                Strategy::ZeroCopyCross,
                Strategy::CpuVaapi
            ]
        );
        assert!(p.rejected.iter().all(|r| !r.reason.is_empty()));
        // No VPP: single-device and cross-device both fall to the
        // missing VideoProc entrypoint, CPU+VA-API still wins.
        let devs = vec![device("renderD128", Ok(caps(false, ENC)))];
        let p = plan(&devs, 0);
        assert_eq!(p.strategy, Strategy::CpuVaapi);
        let rejected: Vec<Strategy> = p.rejected.iter().map(|r| r.strategy).collect();
        assert_eq!(
            rejected,
            vec![Strategy::ZeroCopySingle, Strategy::ZeroCopyCross]
        );
        // A winning first strategy rejects nothing.
        let devs = vec![device("renderD128", Ok(caps(true, ENC)))];
        assert!(plan(&devs, 0).rejected.is_empty());
    }

    #[test]
    fn diagnostic_json_includes_encoder_candidates() {
        let devs = vec![device("renderD128", Ok(caps(true, ENC)))];
        let v = diagnostic_json(&devs, false);
        assert_eq!(v["schema_version"], 1);
        let cands = &v["devices"][0]["va"]["h264_encode_candidates"];
        assert_eq!(cands[0]["profile"], "H264ConstrainedBaseline");
        assert_eq!(cands[0]["entrypoints"][0]["name"], "EncSliceLP");
        assert_eq!(v["devices"][0]["va"]["vpp"], true);
        assert_eq!(v["capture"]["device"], "/dev/dri/renderD128");
        assert_eq!(v["plan"]["strategy_slug"], "zerocopy-single-device");
        assert_eq!(v["plan"]["encode"]["kind"], "vaapi");
        let fb: Vec<&str> = v["plan"]["fallback"]
            .as_array()
            .unwrap()
            .iter()
            .map(|f| f["strategy_slug"].as_str().unwrap())
            .collect();
        assert_eq!(fb, vec!["cpu-vaapi", "cpu-x264"]);
        assert!(v["plan"]["rejected"].as_array().unwrap().is_empty());
        // Verbose adds the full profile table.
        let v = diagnostic_json(&devs, true);
        assert!(v["devices"][0]["va"]["profiles"].is_array());
    }

    #[test]
    fn diagnostic_json_includes_fallback_reasons() {
        let devs = vec![
            device("renderD128", Ok(caps(true, &[]))),
            device("renderD129", Err("open failed".into())),
        ];
        let v = diagnostic_json(&devs, false);
        assert_eq!(v["plan"]["strategy_slug"], "cpu-x264");
        let rejected = v["plan"]["rejected"].as_array().unwrap();
        assert_eq!(rejected.len(), 3);
        assert_eq!(rejected[0]["strategy_slug"], "zerocopy-single-device");
        assert!(rejected[0]["reason"]
            .as_str()
            .unwrap()
            .contains("no H.264 encode entrypoint"));
        assert_eq!(rejected[2]["strategy_slug"], "cpu-vaapi");
        // A failed probe is reported as an error, not as empty caps.
        assert_eq!(v["devices"][1]["va"]["status"], "error");
        assert_eq!(v["devices"][1]["va"]["error"], "open failed");
    }

    #[test]
    fn zerocopy_binary_search_selects_first_existing_file() {
        let dir = std::env::temp_dir().join(format!("zerocap-zc-search-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("bin")).unwrap();
        fs::create_dir_all(dir.join("gpu")).unwrap();
        // exe-dir candidate missing, ../gpu candidate present.
        let gpu_bin = dir.join("gpu/zerocopy-capture");
        fs::write(&gpu_bin, b"#!/bin/sh\n").unwrap();
        // A missing env override must not shadow the real binary.
        let search = search_zerocopy_binary(
            Some(dir.join("nope/zerocopy-capture")),
            Some(&dir.join("bin")),
        );
        assert_eq!(search.candidates.len(), 5);
        assert_eq!(search.candidates[0].source, "env:ZEROCAP_ZEROCOPY_BIN");
        assert!(!search.candidates[0].exists);
        assert!(!search.candidates[0].selected);
        assert_eq!(search.candidates[2].source, "exe-dir/../gpu");
        assert!(search.candidates[2].exists);
        assert!(search.candidates[2].is_file);
        assert!(search.candidates[2].selected);
        // The selected path keeps the constructed `../` form, as the
        // exec path uses it.
        assert_eq!(
            search.selected.as_deref(),
            Some(dir.join("bin/../gpu/zerocopy-capture").as_path())
        );
        // Nothing found anywhere: no selection, verdict says so.
        let empty = search_zerocopy_binary(None, Some(&dir.join("elsewhere/bin")));
        assert!(empty.selected.is_none());
        let v = zerocopy_binary_json(&empty, true);
        assert_eq!(v["found"], false);
        assert_eq!(v["can_run_zerocopy"], false);
        assert!(v["reason"].as_str().unwrap().contains("not found"));
        // Found + zero-copy plan: runnable.
        let v = zerocopy_binary_json(&search, true);
        assert_eq!(v["found"], true);
        assert_eq!(v["can_run_zerocopy"], true);
        assert_eq!(
            v["selected"],
            dir.join("bin/../gpu/zerocopy-capture")
                .display()
                .to_string()
        );
        // Found but CPU plan: not runnable as zero-copy.
        let v = zerocopy_binary_json(&search, false);
        assert_eq!(v["can_run_zerocopy"], false);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn diagnostic_json_includes_zerocopy_binary_search() {
        let devs = vec![device("renderD128", Ok(caps(true, ENC)))];
        let v = diagnostic_json(&devs, false);
        let zc = &v["zerocopy_binary"];
        assert_eq!(zc["binary"], "zerocopy-capture");
        let cands = zc["candidates"].as_array().unwrap();
        assert!(!cands.is_empty());
        // The bare-name fallback candidate is always present.
        assert_eq!(cands[cands.len() - 1]["source"], "path");
        // found/selected/can_run must be mutually consistent, whatever
        // this machine happens to have installed.
        let selected_count = cands.iter().filter(|c| c["selected"] == true).count();
        assert_eq!(zc["found"], selected_count == 1);
        assert_eq!(zc["selected"].is_null(), selected_count == 0);
        // This fixture's plan is zero-copy, so runnability == found.
        assert_eq!(zc["plan_is_zerocopy"], true);
        assert_eq!(zc["can_run_zerocopy"], zc["found"]);
    }

    #[test]
    fn diagnostic_json_no_devices() {
        let v = diagnostic_json(&[], false);
        assert!(v["devices"].as_array().unwrap().is_empty());
        assert!(v["capture"].is_null());
        assert_eq!(v["plan"]["strategy_slug"], "cpu-x264");
        assert_eq!(v["plan"]["rejected"].as_array().unwrap().len(), 3);
    }

    #[test]
    fn probe_json_no_devices() {
        let v = probe_json(&[]);
        assert_eq!(v["schema_version"], 1);
        assert!(v["devices"].as_array().unwrap().is_empty());
        assert_eq!(v["plan"]["strategy_slug"], "cpu-x264");
        assert_eq!(v["plan"]["encoder"], "x264");
        assert!(v["plan"]["capture_device"].is_null());
        assert_eq!(v["plan"]["encode"]["kind"], "x264");
    }

    #[test]
    fn probe_json_exposes_vaapi_and_encoder_plan() {
        let devs = vec![device("renderD128", Ok(caps(true, ENC)))];
        let v = probe_json(&devs);
        assert_eq!(v["schema_version"], 1);
        let d = &v["devices"][0];
        assert_eq!(d["name"], "renderD128");
        assert_eq!(d["vaapi"]["status"], "ok");
        assert_eq!(d["vaapi"]["vpp"], true);
        assert_eq!(d["vaapi"]["h264_encode"], true);
        assert_eq!(
            d["vaapi"]["h264_encode_profiles"][0]["profile"],
            "H264ConstrainedBaseline"
        );
        assert!(d["vaapi"]["baseline_entrypoint"].is_string());
        let p = &v["plan"];
        assert_eq!(p["strategy_slug"], "zerocopy-single-device");
        assert_eq!(p["encoder"], "zerocopy");
        assert_eq!(p["encode"]["kind"], "vaapi");
        assert_eq!(p["encode_device"], "/dev/dri/renderD128");
        assert!(p["capture_reason"].is_string());
    }

    #[test]
    fn probe_json_reports_vaapi_error_per_device() {
        let devs = vec![device("renderD128", Err("vaInitialize failed".into()))];
        let v = probe_json(&devs);
        let d = &v["devices"][0];
        assert_eq!(d["vaapi"]["status"], "error");
        assert_eq!(d["vaapi"]["error"], "vaInitialize failed");
        assert_eq!(d["vaapi"]["h264_encode"], false);
        assert_eq!(v["plan"]["strategy_slug"], "cpu-x264");
    }
}
