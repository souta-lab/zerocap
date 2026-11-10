# swayrtc-capture

Capture a Sway (wlroots) output and encode it to H.264. Split out of
[swayrtc](https://github.com/souta-lab/swayrtc), the WebRTC remote desktop
it was built for; swayrtc still drives this binary through the
`SWAYRTC_CAPTURE_BIN` seam.

The capture core (`src/main.rs`) implements the `wlr-screencopy` protocol
itself instead of shelling out to wf-recorder, converts XRGB → NV12, and
pipes raw frames to FFmpeg. Next to it sits the optional zero-copy pipeline
(`gpu/`) for multi-GPU machines, which moves frames compositor →
conversion → encoder without a CPU copy.

## Strategy model

Hardware differs per machine, so the binary does not assume a pipeline.
On startup it probes every DRM render node through VA-API directly
(libva FFI — entrypoints, profiles, PCI identity, `/sys` facts) and builds
a capability model. A planner then picks the first strategy that fits,
logging every rejection reason:

1. **zero-copy, single-device** — the capture device converts (VPP) and
   encodes on the same GPU (typical: Intel iGPU laptops, AMD APUs).
2. **zero-copy, cross-device** — the capture device converts, a second
   device encodes (the multi-GPU desktop the C pipeline was built for).
3. **CPU convert + VA-API encode** — frames are converted on the CPU and
   encoded on any device with an H.264 entrypoint.
4. **CPU convert + x264** — works anywhere; the universal fallback.

Watch out for one detection trap the probe is written around: on Intel,
the low-power encoder (`h264_vaapi`) appears **only** as the
`VAEntrypointEncSliceLP` entrypoint. Probing the classic `EncSlice` alone
misreports such hardware as "no encoder".

A strategy that is advertised but fails its startup validation (a
one-frame encode smoke test) falls down the fallback chain with the
reason logged; auto-selection never hard-crashes the capture.

## Components

| Path | What |
| --- | --- |
| `src/main.rs` | `swayrtc-capture` — screencopy client, CPU convert, FFmpeg encode; strategies 3–4, and it execs the C pipeline when the plan is zero-copy |
| `src/bin/swayrtc-probe.rs` | `swayrtc-probe` — prints the capability report and the chosen plan (`--format text\|env\|json`) |
| `src/caps.rs` | Shared capability probe + planner used by both binaries |
| `gpu/zerocopy-capture.c` | Zero-copy pipeline: wlr-screencopy-unstable-v1 client, VA VPP conversion on the render GPU, VA-API H.264 encode on the encoder GPU |
| `gpu/zerocopy-encode.c` | Encoder-library variant of the same pipeline (dma-buf fds over a Unix socket) |

## Build

```sh
./build.sh            # cargo build --release + gpu/build.sh
# or separately:
cargo build --release
./gpu/build.sh        # needs libva, libdrm, FFmpeg dev libraries, wayland-scanner
```

## Usage

```sh
# What would run on this machine, and why:
swayrtc-probe
swayrtc-capture --probe        # same report

# Capture (raw H.264 Annex-B on stdout, logs on stderr):
swayrtc-capture --output HEADLESS-1 --fps 30 --encoder auto > stream.h264

# Machine-readable plan for scripts:
swayrtc-probe --format env
```

`--encoder` accepts `auto` (default), `x264`, `vaapi`, `zerocopy`. With
`auto`, the planner decides; a zero-copy plan execs `gpu/zerocopy-capture`
(found next to the executable, in `../gpu/`, via `SWAYRTC_ZEROCOPY_BIN`,
or on `PATH`) and seeds its device roles from the plan.

Everything is also settable by environment — this is the interface the
swayrtc server uses: `SWAYRTC_OUTPUT`, `SWAYRTC_FPS`, `SWAYRTC_ENCODER`,
`SWAYRTC_VA_DEVICE`, `SWAYRTC_QP`, `SWAYRTC_RC`,
`SWAYRTC_GOP`, `SWAYRTC_BITRATE_KBPS`, `SWAYRTC_VBV_KB`,
`SWAYRTC_CAPTURE_DEVICE` (force the capture source),
`SWAYRTC_ZEROCOPY_CAPTURE_DEVICE` / `SWAYRTC_ZEROCOPY_ENCODE_DEVICE`
(zero-copy device roles; the reference machine's pair is the default).

The capture source (which GPU the compositor renders on) is picked as:
operator override → GPU behind the connected connector (DRM sysfs) →
`boot_vga` GPU → first render node. It is never inferred by scanning
`/proc/*/fd`, because wlroots opens every GPU in the system.

## Requirements

- A wlroots compositor with `zwlr_screencopy_manager_v1` (Sway).
- `ffmpeg` on `PATH` for the CPU strategies (`libx264` / `h264_vaapi`).
- The user needs read/write access to the chosen render nodes
  (typically the `render` group).
- Zero-copy additionally needs VA-API VPP on the render GPU and an
  H.264 VA-API encoder on some GPU.

## Non-goals

- NVIDIA zero-copy: proprietary EGL paths, a different pipeline.
- Non-wlroots compositors: no dma-buf screencopy equivalent.
- Audio, input, networking: that is the parent project's job.

## License

MIT — see [LICENSE](LICENSE).
