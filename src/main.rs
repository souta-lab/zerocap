//! zerocap — portable wlroots capture + H.264 encode.
//!
//! A capture tool for wlroots compositors (see README.md). This process owns
//! the Wayland connection (wlr-screencopy, implemented directly — no
//! wf-recorder), converts XRGB -> NV12 on the CPU, and spawns FFmpeg
//! with its stdout inherited, so the H.264 Annex-B stream lands
//! directly on our stdout.
//!
//! Encoder selection is driven by the shared caps planner
//! (src/caps.rs): probe -> capability model -> plan -> run, with
//! logged rejection reasons and a fallback chain. With `--encoder
//! auto` (the default) a zero-copy plan execs the gpu/ C pipeline;
//! CPU strategies run in this process.
//!
//! CLI:
//!   zerocap [--output NAME] [--fps N]
//!                   [--encoder auto|x264|vaapi|zerocopy] [--probe [--json]]
//!   zerocap diagnose [--json] [--verbose|-v]
//!
//! Environment (how a host application drives it):
//!   ZEROCAP_OUTPUT / ZEROCAP_FPS / ZEROCAP_ENCODER
//!   ZEROCAP_VA_DEVICE  explicit VA-API render node for vaapi
//!   ZEROCAP_QP / ZEROCAP_RC / ZEROCAP_GOP  encoder tuning
//!   ZEROCAP_BITRATE  FFmpeg-style string (e.g. 6M) for CPU encode paths (default 6M)
//!   ZEROCAP_BITRATE_KBPS  bitrate for the zero-copy pipeline only
//!   ZEROCAP_VBV  integer VBV buffer / max frame size for zero-copy (default 500000)
//!   ZEROCAP_TIMING  any value logs zero-copy per-packet/timing lines to stderr
//!   ZEROCAP_CAPTURE_LOG  1 logs CPU per-frame conversion/frame stats to stderr
//!   ZEROCAP_CAPTURE_DEVICE  force the capture-source render node
//!   ZEROCAP_ZEROCOPY_BIN    path to the zerocopy-capture C binary
//!   ZEROCAP_ZEROCOPY_CAPTURE_DEVICE / ZEROCAP_ZEROCOPY_ENCODE_DEVICE
//!                           device roles for the zero-copy pipeline

use anyhow::{bail, Context, Result};
use std::io::Write;
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use wayland_client::{
    globals::{registry_queue_init, GlobalListContents},
    protocol::{wl_buffer, wl_output, wl_registry, wl_shm, wl_shm_pool},
    Connection, Dispatch, QueueHandle, WEnum,
};
use wayland_protocols_wlr::screencopy::v1::client::{
    zwlr_screencopy_frame_v1 as frame, zwlr_screencopy_manager_v1 as manager,
};

fn env_usize(key: &str, default: usize) -> usize {
    std::env::var(key)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

fn epoch_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

// ---------------------------------------------------------------------------
// Wayland state
// ---------------------------------------------------------------------------

#[derive(Default)]
struct State {
    /// Announced by the screencopy frame: format, width, height, stride.
    buffer_info: Option<(wl_shm::Format, u32, u32, u32)>,
    ready: bool,
    failed: Option<String>,
    y_invert: bool,
    outputs: Vec<OutputEntry>,
}

struct OutputEntry {
    output: wl_output::WlOutput,
    name: Option<String>,
    width: u32,
    height: u32,
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for State {
    fn event(
        _: &mut Self,
        _: &wl_registry::WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_shm::WlShm, ()> for State {
    fn event(
        _: &mut Self,
        _: &wl_shm::WlShm,
        event: wl_shm::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_shm::Event::Format { .. } = event {}
    }
}

impl Dispatch<wl_shm_pool::WlShmPool, ()> for State {
    fn event(
        _: &mut Self,
        _: &wl_shm_pool::WlShmPool,
        _: wl_shm_pool::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_buffer::WlBuffer, ()> for State {
    fn event(
        _: &mut Self,
        _: &wl_buffer::WlBuffer,
        _: wl_buffer::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_output::WlOutput, ()> for State {
    fn event(
        state: &mut Self,
        output: &wl_output::WlOutput,
        event: wl_output::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_output::Event::Name { name } => {
                if let Some(entry) = state.outputs.iter_mut().find(|e| e.output == *output) {
                    entry.name = Some(name);
                }
            }
            wl_output::Event::Mode { width, height, .. } => {
                if let Some(entry) = state.outputs.iter_mut().find(|e| e.output == *output) {
                    entry.width = width as u32;
                    entry.height = height as u32;
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<manager::ZwlrScreencopyManagerV1, ()> for State {
    fn event(
        _: &mut Self,
        _: &manager::ZwlrScreencopyManagerV1,
        _: manager::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<frame::ZwlrScreencopyFrameV1, ()> for State {
    fn event(
        state: &mut Self,
        _: &frame::ZwlrScreencopyFrameV1,
        event: frame::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            frame::Event::Buffer {
                format: WEnum::Value(fmt),
                width,
                height,
                stride,
            } => {
                state.buffer_info = Some((fmt, width, height, stride));
            }
            frame::Event::Flags {
                flags: WEnum::Value(f),
            } => {
                state.y_invert = f.contains(frame::Flags::YInvert);
            }
            frame::Event::Ready { .. } => state.ready = true,
            frame::Event::Failed => state.failed = Some("compositor reported failure".into()),
            _ => {}
        }
    }
}

// ---------------------------------------------------------------------------
// Shared memory buffer
// ---------------------------------------------------------------------------

struct Shm {
    map: *mut u8,
    len: usize,
    fd: OwnedFd,
    buffer: wl_buffer::WlBuffer,
}

// The mmap pointer is only touched from the capture thread.
unsafe impl Send for Shm {}

impl Shm {
    fn new<D>(
        shm: &wl_shm::WlShm,
        qh: &QueueHandle<D>,
        width: u32,
        height: u32,
        stride: u32,
        format: wl_shm::Format,
    ) -> Result<Self>
    where
        D: Dispatch<wl_shm_pool::WlShmPool, ()> + Dispatch<wl_buffer::WlBuffer, ()> + 'static,
    {
        let len = (stride as usize) * (height as usize);
        let name = c"zerocap";
        let fd = unsafe { libc::memfd_create(name.as_ptr(), libc::MFD_CLOEXEC) };
        if fd < 0 {
            bail!("memfd_create: {}", std::io::Error::last_os_error());
        }
        let fd = unsafe { OwnedFd::from_raw_fd(fd) };
        if unsafe { libc::ftruncate(fd.as_raw_fd(), len as libc::off_t) } != 0 {
            bail!("ftruncate: {}", std::io::Error::last_os_error());
        }
        let map = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                fd.as_raw_fd(),
                0,
            )
        };
        if map == libc::MAP_FAILED {
            bail!("mmap: {}", std::io::Error::last_os_error());
        }
        let pool = shm.create_pool(fd.as_fd(), len as i32, qh, ());
        let buffer = pool.create_buffer(
            0,
            width as i32,
            height as i32,
            stride as i32,
            format,
            qh,
            (),
        );
        pool.destroy();
        Ok(Self {
            map: map as *mut u8,
            len,
            fd,
            buffer,
        })
    }

    fn buffer(&self) -> &wl_buffer::WlBuffer {
        &self.buffer
    }

    fn bytes(&self) -> &[u8] {
        unsafe { std::slice::from_raw_parts(self.map, self.len) }
    }
}

impl Drop for Shm {
    fn drop(&mut self) {
        self.buffer.destroy();
        unsafe {
            libc::munmap(self.map as *mut libc::c_void, self.len);
        }
        let _ = self.fd.as_raw_fd();
    }
}

// ---------------------------------------------------------------------------
// XRGB -> NV12
// ---------------------------------------------------------------------------

/// Convert a packed 32 bit RGB buffer to NV12 (BT.709 limited range).
///
/// The capture buffers are XRGB/XBGR 8888: bytes are R,G,B,X or B,G,R,X on
/// little endian depending on the announced format. Chroma is averaged per 2x2
/// block, which is what the encoder expects.
///
/// 124 M pixels/s are needed to keep up with 1080p60, so the rows are split
/// across a few threads; each thread owns whole 2-row pairs so luma and chroma
/// stay consistent.
fn convert_rows(
    pixels: &[u8],
    width: usize,
    stride: usize,
    first_row: usize,
    y_out: &mut [u8],
    uv_out: &mut [u8],
    swap_rb: bool,
) {
    let rows = y_out.len() / width;
    let mut uv_index = 0;
    for r in 0..rows {
        let y = first_row + r;
        let row = &pixels[y * stride..y * stride + width * 4];
        let dst = &mut y_out[r * width..(r + 1) * width];
        for x in 0..width {
            let b = row[x * 4] as i32;
            let g = row[x * 4 + 1] as i32;
            let r_ = row[x * 4 + 2] as i32;
            let (r_, b) = if swap_rb { (b, r_) } else { (r_, b) };
            dst[x] = (((47 * r_ + 157 * g + 16 * b + 128) >> 8) + 16).clamp(0, 255) as u8;
        }
        // chroma once per 2-row pair, using this row and the next one
        if r % 2 == 0 {
            let y2 = (y + 1).min(first_row + rows - 1);
            let row2 = &pixels[y2 * stride..y2 * stride + width * 4];
            let target = &mut uv_out[uv_index * width..(uv_index + 1) * width];
            for x in (0..width).step_by(2) {
                let mut sr = 0i32;
                let mut sg = 0i32;
                let mut sb = 0i32;
                for (row_ref, xo) in [(row, x), (row, x + 1), (row2, x), (row2, x + 1)] {
                    let b = row_ref[xo * 4] as i32;
                    let g = row_ref[xo * 4 + 1] as i32;
                    let r_ = row_ref[xo * 4 + 2] as i32;
                    let (r_, b) = if swap_rb { (b, r_) } else { (r_, b) };
                    sr += r_;
                    sg += g;
                    sb += b;
                }
                let (r_, g, b) = (sr / 4, sg / 4, sb / 4);
                target[x] = (((-26 * r_ - 86 * g + 112 * b + 128) >> 8) + 128).clamp(0, 255) as u8;
                target[x + 1] =
                    (((112 * r_ - 102 * g - 10 * b + 128) >> 8) + 128).clamp(0, 255) as u8;
            }
            uv_index += 1;
        }
    }
}

fn to_nv12(
    pixels: &[u8],
    width: usize,
    height: usize,
    stride: usize,
    swap_rb: bool,
    out: &mut Vec<u8>,
) {
    out.resize(width * height * 3 / 2, 0);
    let threads = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4)
        .min(4);
    let mut rows_per = height.div_ceil(threads);
    rows_per = (rows_per + 1) & !1; // whole 2-row pairs
    let (y_plane, uv_plane) = out.split_at_mut(width * height);
    std::thread::scope(|scope| {
        let mut y_rest = y_plane;
        let mut uv_rest = uv_plane;
        let mut first_row = 0usize;
        while !y_rest.is_empty() {
            let rows = rows_per.min(y_rest.len() / width);
            let (y_chunk, y_tail) = y_rest.split_at_mut(rows * width);
            let uv_rows = rows.div_ceil(2);
            let (uv_chunk, uv_tail) =
                uv_rest.split_at_mut(uv_rows.min(uv_rest.len() / width) * width);
            scope.spawn(move || {
                convert_rows(pixels, width, stride, first_row, y_chunk, uv_chunk, swap_rb)
            });
            first_row += rows;
            y_rest = y_tail;
            uv_rest = uv_tail;
        }
    });
}

// ---------------------------------------------------------------------------
// Encoder
// ---------------------------------------------------------------------------

/// One-frame VA-API smoke test on a device. An advertised entrypoint is a
/// hypothesis, not a proof (DESIGN.md §2.1), so a device counts as usable
/// only once ffmpeg has actually opened h264_vaapi on it and encoded a
/// frame. This is the startup validation every VA attempt goes through;
/// failing it walks the plan down its fallback chain instead of dying.
fn vaapi_works(va_device: &str) -> bool {
    std::path::Path::new(va_device).exists()
        && Command::new("ffmpeg")
            .args([
                "-nostdin",
                "-hide_banner",
                "-loglevel",
                "error",
                "-init_hw_device",
                &format!("vaapi=qs:{va_device}"),
                "-filter_hw_device",
                "qs",
                "-f",
                "lavfi",
                "-i",
                "color=c=black:s=128x128:d=0.05",
                "-frames:v",
                "1",
                "-vf",
                "hwupload",
                "-c:v",
                "h264_vaapi",
                "-f",
                "null",
                "-",
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
}

/// Planner consultation for ZEROCAP_ENCODER unset / "auto" (DESIGN.md §2.4).
/// Returns the VA device to attempt, or None for software encoding. This
/// binary only executes the CPU-side strategies — a zero-copy plan is run
/// by the C pipeline via maybe_exec_zerocopy; here it maps to CPU convert +
/// VA-API encode on the plan's encode device. Never panics: any probe
/// failure degrades to the software strategy with the reason logged.
fn auto_va_device() -> Option<String> {
    use zerocap::caps;
    let devs = caps::enumerate_devices();
    if devs.is_empty() {
        eprintln!("zerocap: auto: no render nodes found; plan: cpu-convert + x264");
        return None;
    }
    let (idx, why) = caps::pick_capture_device(&devs);
    let plan = caps::plan(&devs, idx);
    eprintln!(
        "zerocap: auto: capture source {} — {why}",
        devs[idx].short()
    );
    eprintln!("zerocap: auto: plan: {}", plan.strategy.name());
    for line in &plan.lines {
        eprintln!("zerocap: auto:   {line}");
    }
    for note in &plan.notes {
        eprintln!("zerocap: auto:   note: {note}");
    }
    if !plan.fallback.is_empty() {
        let names: Vec<&str> = plan.fallback.iter().map(|s| s.name()).collect();
        eprintln!("zerocap: auto:   fallback chain: {}", names.join(" -> "));
    }
    match &plan.encode {
        caps::EncodeLoc::Vaapi { node, .. } => Some(
            // An explicit ZEROCAP_VA_DEVICE still wins over the plan.
            std::env::var("ZEROCAP_VA_DEVICE")
                .unwrap_or_else(|_| node.to_string_lossy().into_owned()),
        ),
        caps::EncodeLoc::X264 => None,
    }
}

fn encoder_command(width: u32, height: u32) -> (Command, &'static str) {
    let fps = std::env::var("ZEROCAP_FPS").unwrap_or_else(|_| "60".into());
    let bitrate = std::env::var("ZEROCAP_BITRATE").unwrap_or_else(|_| "6M".into());
    let qp = std::env::var("ZEROCAP_QP").unwrap_or_else(|_| "24".into());
    let gop = std::env::var("ZEROCAP_GOP").unwrap_or_else(|_| fps.clone());
    // Measured capture+encode latency on this host: x264 21 ms (7 ms floor),
    // VA-API 82 ms. The Intel LP encoder keeps too many frames in flight at
    // 60 fps, so latency wins as the default; ZEROCAP_ENCODER=qsv trades ~60 ms
    // of latency for roughly half the CPU.
    let force = std::env::var("ZEROCAP_ENCODER").unwrap_or_else(|_| "auto".into());
    let size = format!("{width}x{height}");
    let fps_arg = fps.clone();

    // Decide whether to attempt VA-API, and on which device.
    // - "x264": never (exactly the pre-planner behaviour).
    // - unset / "auto": the planner decides (DESIGN.md §2.4); the attempt is
    //   still gated by the one-frame smoke test below, and a failure walks
    //   down to x264 with the reason logged.
    // - anything else ("qsv", "zerocopy", ...): VA-API on ZEROCAP_VA_DEVICE
    //   (default renderD128), as before planner wiring.
    let attempt_va: Option<String> = match force.as_str() {
        "x264" => None,
        "auto" => auto_va_device(),
        _ => Some(
            std::env::var("ZEROCAP_VA_DEVICE").unwrap_or_else(|_| "/dev/dri/renderD128".into()),
        ),
    };
    let vaapi_ok = attempt_va.as_deref().map(vaapi_works).unwrap_or(false);
    if let Some(dev) = &attempt_va {
        if !vaapi_ok {
            eprintln!("zerocap: VA-API startup validation failed on {dev}; falling back to x264");
        }
    }
    let va_device = attempt_va.unwrap_or_default();

    let mut cmd = Command::new("ffmpeg");
    cmd.args(["-nostdin", "-y", "-hide_banner", "-loglevel", "error"]);
    if vaapi_ok {
        cmd.args([
            "-init_hw_device",
            &format!("vaapi=qs:{va_device}"),
            "-filter_hw_device",
            "qs",
        ]);
    }
    cmd.args([
        "-f",
        "rawvideo",
        "-pixel_format",
        "nv12",
        "-video_size",
        &size,
        "-framerate",
        &fps_arg,
        "-i",
        "pipe:0",
    ]);
    if vaapi_ok {
        cmd.args(["-filter_threads", "1", "-threads", "1"]);
        cmd.args(["-vf", "hwupload", "-c:v", "h264_vaapi"]);
        cmd.args(["-rc_mode", "CQP", "-qp", &qp, "-async_depth", "1"]);
        cmd.args(["-profile:v", "constrained_baseline"]);
        cmd.args(["-maxrate", &bitrate, "-bufsize", "1M"]);
    } else {
        cmd.args([
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
            "-tune",
            "zerolatency",
        ]);
        cmd.args(["-profile:v", "baseline", "-qp", "0", "-crf", &qp]);
        cmd.args(["-maxrate", &bitrate, "-bufsize", "1M"]);
    }
    cmd.args([
        "-bf", "0", "-g", &gop, "-pix_fmt", "yuv420p", "-f", "h264", "pipe:1",
    ]);
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit());
    (cmd, if vaapi_ok { "qsv" } else { "x264" })
}

// ---------------------------------------------------------------------------
// main
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// CLI (DESIGN.md §3) + zero-copy handoff
// ---------------------------------------------------------------------------

#[derive(Debug, Default, PartialEq, Eq)]
struct Cli {
    output: Option<String>,
    fps: Option<String>,
    encoder: Option<String>,
    probe: bool,
    diagnose: bool,
    json: bool,
    verbose: bool,
    help: bool,
}

fn print_usage() {
    println!(
        "usage: zerocap [--output NAME] [--fps N]\n                       [--encoder auto|x264|vaapi|zerocopy] [--probe [--json]]\n       zerocap diagnose [--json] [--verbose|-v]\nRaw H.264 (Annex-B) is written to stdout; logs go to stderr.\n--probe prints the capability report and chosen plan, then exits (--json for the machine-readable probe: per-device VA-API summary plus the encoder plan as JSON).\ndiagnose prints the capability diagnostic report (--json for machine-readable JSON)."
    );
}

fn parse_cli_from<I, S>(args: I) -> Cli
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let args: Vec<String> = args.into_iter().map(|s| s.as_ref().to_string()).collect();
    let mut cli = Cli::default();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "diagnose" | "--diagnose" => {
                cli.diagnose = true;
                i += 1;
            }
            "--json" => {
                cli.json = true;
                i += 1;
            }
            "--verbose" | "-v" => {
                cli.verbose = true;
                i += 1;
            }
            "--probe" => {
                cli.probe = true;
                i += 1;
            }
            "--output" if i + 1 < args.len() => {
                cli.output = Some(args[i + 1].clone());
                i += 2;
            }
            "--fps" if i + 1 < args.len() => {
                cli.fps = Some(args[i + 1].clone());
                i += 2;
            }
            "--encoder" if i + 1 < args.len() => {
                cli.encoder = Some(args[i + 1].clone());
                i += 2;
            }
            "-h" | "--help" => {
                cli.help = true;
                i += 1;
            }
            other => {
                eprintln!("zerocap: ignoring unknown argument {other}");
                i += 1;
            }
        }
    }
    cli
}

fn parse_cli() -> Cli {
    parse_cli_from(std::env::args().skip(1))
}

fn format_probe_output(devs: &[zerocap::caps::Device], json: bool, verbose: bool) -> String {
    if json {
        let value = zerocap::caps::probe_json(devs);
        format!("{}\n", serde_json::to_string_pretty(&value).unwrap())
    } else {
        zerocap::caps::doctor_report(devs, verbose)
    }
}

fn format_diagnose_output(devs: &[zerocap::caps::Device], json: bool, verbose: bool) -> String {
    if json {
        let value = zerocap::caps::diagnostic_json(devs, verbose);
        format!("{}\n", serde_json::to_string_pretty(&value).unwrap())
    } else {
        zerocap::caps::doctor_report(devs, verbose)
    }
}

/// When the requested strategy needs the zero-copy C pipeline, exec it —
/// this process is replaced. Returns only when zero-copy was not
/// requested, the plan is a CPU strategy, or the binary could not be
/// found (the caller then falls through to the CPU path, reason logged).
fn maybe_exec_zerocopy(requested: &str) {
    use zerocap::caps;
    if requested != "zerocopy" && requested != "auto" {
        return;
    }
    let devs = caps::enumerate_devices();
    if devs.is_empty() {
        return;
    }
    let (idx, _why) = caps::pick_capture_device(&devs);
    let plan = caps::plan(&devs, idx);
    if requested == "auto" && plan.strategy.encoder() != "zerocopy" {
        return; // the planner's CPU strategies are this process's job
    }
    // Locate the C binary with the shared search that
    // `zerocap-probe --diagnose` reports (caps::probe_zerocopy_binary):
    // env override, next to this executable, the gpu/ subdir of the
    // source-tree layout, then the bare name.
    let search = caps::probe_zerocopy_binary();
    let Some(bin) = search.selected else {
        eprintln!(
            "zerocap: zerocopy requested but no zerocopy-capture binary found (build gpu/ or set ZEROCAP_ZEROCOPY_BIN); falling back to the CPU path"
        );
        return;
    };
    // Seed the device roles from the plan when the operator did not set
    // them explicitly.
    let mut cmd = Command::new(&bin);
    if std::env::var_os("ZEROCAP_ZEROCOPY_CAPTURE_DEVICE").is_none() {
        if let caps::ConvertLoc::Vpp(node) = &plan.convert {
            cmd.env("ZEROCAP_ZEROCOPY_CAPTURE_DEVICE", node);
        }
    }
    if std::env::var_os("ZEROCAP_ZEROCOPY_ENCODE_DEVICE").is_none() {
        if let caps::EncodeLoc::Vaapi { node, .. } = &plan.encode {
            cmd.env("ZEROCAP_ZEROCOPY_ENCODE_DEVICE", node);
        }
    }
    eprintln!(
        "zerocap: exec zero-copy pipeline {} (plan: {})",
        bin.display(),
        plan.strategy.name()
    );
    let err = cmd.exec();
    eprintln!("zerocap: exec zerocopy-capture failed: {err}; falling back to the CPU path");
}

fn main() -> Result<()> {
    let cli = parse_cli();
    if cli.help {
        print_usage();
        return Ok(());
    }
    if cli.diagnose {
        let devs = zerocap::caps::enumerate_devices();
        print!("{}", format_diagnose_output(&devs, cli.json, cli.verbose));
        return Ok(());
    }
    if cli.probe {
        let devs = zerocap::caps::enumerate_devices();
        print!("{}", format_probe_output(&devs, cli.json, true));
        return Ok(());
    }
    // CLI options take precedence over the environment.
    if let Some(v) = &cli.output {
        std::env::set_var("ZEROCAP_OUTPUT", v);
    }
    if let Some(v) = &cli.fps {
        std::env::set_var("ZEROCAP_FPS", v);
    }
    let requested = cli
        .encoder
        .clone()
        .or_else(|| std::env::var("ZEROCAP_ENCODER").ok())
        .unwrap_or_else(|| "auto".to_string())
        .to_lowercase();
    // "vaapi" is the CLI spelling of the encoder labelled "qsv" inside.
    let internal = if requested == "vaapi" {
        "qsv".to_string()
    } else {
        requested.clone()
    };
    std::env::set_var("ZEROCAP_ENCODER", &internal);
    maybe_exec_zerocopy(&requested);

    let want = std::env::var("ZEROCAP_OUTPUT").ok();
    let conn = Connection::connect_to_env().context("connect to the Wayland session")?;
    let (globals, mut queue) = registry_queue_init::<State>(&conn).context("registry queue")?;
    let qh = queue.handle();

    let shm: wl_shm::WlShm = globals.bind(&qh, 1..=1, ()).context("wl_shm unavailable")?;
    let manager: manager::ZwlrScreencopyManagerV1 = globals
        .bind(&qh, 1..=3, ())
        .context("compositor does not support wlr-screencopy")?;
    let mut state = State::default();
    // Enumerate outputs; wait for their name events.
    let registry: wl_registry::WlRegistry = globals.registry().clone();
    let _ = &registry;
    for global in globals.contents().clone_list() {
        if global.interface == "wl_output" {
            let output: wl_output::WlOutput =
                registry.bind(global.name, 4u32.min(global.version), &qh, ());
            state.outputs.push(OutputEntry {
                output,
                name: None,
                width: 0,
                height: 0,
            });
        }
    }
    queue.roundtrip(&mut state).context("output enumeration")?;
    // Output selection: an explicitly requested name wins (any name the
    // compositor advertises is accepted, e.g. HEADLESS-1); otherwise the
    // first enumerated output — wlroots only advertises enabled outputs
    // as wl_output globals, so this is the first enabled output.
    let (entry, why) = match &want {
        Some(name) => match state
            .outputs
            .iter()
            .find(|e| e.name.as_deref() == Some(name.as_str()))
        {
            Some(e) => (e, format!("requested output {name}")),
            None => (
                state.outputs.first().context("no output to capture")?,
                format!("requested output {name} not found; fell back to the first enabled output"),
            ),
        },
        None => (
            state.outputs.first().context("no output to capture")?,
            "first enabled output (no --output given)".to_string(),
        ),
    };
    let output = entry.output.clone();
    eprintln!(
        "zerocap: output {} ({}x{}) \u{2014} {why}",
        entry.name.as_deref().unwrap_or("<unnamed>"),
        entry.width,
        entry.height
    );

    let mut encoder = {
        let (mut cmd, kind) = encoder_command(entry.width.max(1), entry.height.max(1));
        let child = cmd.spawn().context("spawning the encoder")?;
        eprintln!("zerocap: encoder {kind}");
        child
    };
    let mut sink = encoder.stdin.take().context("encoder stdin")?;

    let mut shm_frame: Option<Shm> = None;
    let mut dims = (0u32, 0u32);
    let mut nv12: Vec<u8> = Vec::new();
    let frames_total = std::cell::Cell::new(0u64);
    let started = std::time::Instant::now();

    loop {
        // overlay_cursor = 1: the remote view must match what the monitor shows,
        // cursor included (and pointer-lock mode hides the local one, so without
        // this the user would see no cursor at all).
        let frame_obj = manager.capture_output(1, &output, &qh, ());
        state.ready = false;
        state.failed = None;
        state.buffer_info = None;
        // 1) the compositor announces the buffer layout
        while state.buffer_info.is_none() {
            if let Some(err) = state.failed.take() {
                // A powered-down or unplugged output fails here; wait for it to
                // come back instead of tearing the pipeline down.
                eprintln!("zerocap: screencopy failed ({err}); retrying");
                std::thread::sleep(std::time::Duration::from_millis(250));
                continue;
            }
            queue
                .blocking_dispatch(&mut state)
                .context("waiting for the buffer layout")?;
        }
        let (format, width, height, stride) = state
            .buffer_info
            .context("screencopy did not announce a buffer")?;
        if shm_frame.is_none() || dims != (width, height) {
            shm_frame = Some(Shm::new(&shm, &qh, width, height, stride, format)?);
            dims = (width, height);
            nv12.resize((width as usize) * (height as usize) * 3 / 2, 0);
        }
        // 2) hand it a buffer and ask for the copy - without this the compositor
        //    never produces the frame and `ready` never arrives
        frame_obj.copy(shm_frame.as_ref().unwrap().buffer());
        // 3) wait until the pixels are in our shared memory
        while !state.ready {
            if let Some(err) = state.failed.take() {
                eprintln!("zerocap: screencopy failed ({err}); retrying");
                std::thread::sleep(std::time::Duration::from_millis(250));
                continue;
            }
            queue
                .blocking_dispatch(&mut state)
                .context("waiting for the captured frame")?;
        }
        let swap_rb = matches!(format, wl_shm::Format::Xbgr8888 | wl_shm::Format::Abgr8888);
        let convert_started = std::time::Instant::now();
        {
            let shm_buf = shm_frame.as_ref().unwrap();
            to_nv12(
                shm_buf.bytes(),
                width as usize,
                height as usize,
                stride as usize,
                swap_rb,
                &mut nv12,
            );
        }
        if env_usize("ZEROCAP_CAPTURE_LOG", 0) == 1 {
            eprintln!(
                "zerocap: convert {:.2} ms",
                convert_started.elapsed().as_secs_f64() * 1000.0
            );
        }
        frame_obj.destroy();
        queue.roundtrip(&mut state).context("flush")?;

        let written = sink.write_all(&nv12);
        if env_usize("ZEROCAP_CAPTURE_LOG", 0) == 1 {
            eprintln!(
                "zerocap: frame {} {}x{} stride={} write={:?}",
                frames_total.get() + 1,
                width,
                height,
                stride,
                written.as_ref().err().map(|e| e.to_string())
            );
        }
        if written.is_err() {
            break;
        }
        if sink.flush().is_err() {
            break;
        }
        let n = frames_total.get() + 1;
        frames_total.set(n);
        if env_usize("ZEROCAP_CAPTURE_LOG", 0) == 1 && n.is_multiple_of(60) {
            let secs = started.elapsed().as_secs_f64().max(0.001);
            eprintln!(
                "zerocap: frames={n} fps={:.1} ts={}",
                n as f64 / secs,
                epoch_ms()
            );
        }
    }
    drop(sink);
    let _ = encoder.wait();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_cli_diagnose_default_and_json() {
        let plain = parse_cli_from(["diagnose"]);
        assert!(plain.diagnose);
        assert!(!plain.json);
        assert!(!plain.verbose);

        let json = parse_cli_from(["diagnose", "--json"]);
        assert!(json.diagnose);
        assert!(json.json);
        assert!(!json.verbose);

        let verbose_json = parse_cli_from(["diagnose", "--json", "--verbose"]);
        assert!(verbose_json.diagnose);
        assert!(verbose_json.json);
        assert!(verbose_json.verbose);

        let flag_form = parse_cli_from(["--diagnose", "-v", "--json"]);
        assert!(flag_form.diagnose);
        assert!(flag_form.json);
        assert!(flag_form.verbose);
    }

    #[test]
    fn parse_cli_preserves_existing_flags() {
        let probe = parse_cli_from(["--probe"]);
        assert!(probe.probe);
        assert!(!probe.diagnose);
        assert!(!probe.json);

        let cap = parse_cli_from(["--output", "HEADLESS-1", "--fps", "30", "--encoder", "auto"]);
        assert_eq!(cap.output.as_deref(), Some("HEADLESS-1"));
        assert_eq!(cap.fps.as_deref(), Some("30"));
        assert_eq!(cap.encoder.as_deref(), Some("auto"));
        assert!(!cap.probe);
        assert!(!cap.diagnose);
    }

    #[test]
    fn format_diagnose_output_keeps_text_and_emits_valid_json() {
        let text = format_diagnose_output(&[], false, false);
        assert_eq!(text, zerocap::caps::doctor_report(&[], false));
        assert!(serde_json::from_str::<serde_json::Value>(&text).is_err());

        let raw_json = format_diagnose_output(&[], true, false);
        let parsed: serde_json::Value =
            serde_json::from_str(&raw_json).expect("diagnose --json must emit valid JSON");
        assert_eq!(parsed["schema_version"], 1);
        assert_eq!(parsed["plan"]["strategy_slug"], "cpu-x264");
        assert!(parsed["devices"].is_array());
        assert!(parsed["plan"]["rejected"].is_array());
        assert!(parsed["zerocopy_binary"].is_object());
    }

    #[test]
    fn parse_cli_probe_json() {
        let probe_json = parse_cli_from(["--probe", "--json"]);
        assert!(probe_json.probe);
        assert!(probe_json.json);
        assert!(!probe_json.diagnose);

        let json_first = parse_cli_from(["--json", "--probe"]);
        assert!(json_first.probe);
        assert!(json_first.json);
    }

    #[test]
    fn format_probe_output_keeps_text_and_emits_valid_json() {
        let text = format_probe_output(&[], false, true);
        assert_eq!(text, zerocap::caps::doctor_report(&[], true));
        assert!(serde_json::from_str::<serde_json::Value>(&text).is_err());

        let raw_json = format_probe_output(&[], true, true);
        let parsed: serde_json::Value =
            serde_json::from_str(&raw_json).expect("probe --json must emit valid JSON");
        assert_eq!(parsed["schema_version"], 1);
        assert!(parsed["devices"].is_array());
        assert_eq!(parsed["plan"]["strategy_slug"], "cpu-x264");
        assert_eq!(parsed["plan"]["encoder"], "x264");
        assert_eq!(parsed["plan"]["encode"]["kind"], "x264");
    }
}
