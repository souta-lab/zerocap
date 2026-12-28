# zerocap

[![CI](https://github.com/souta-lab/zerocap/actions/workflows/ci.yml/badge.svg?branch=main)](https://github.com/souta-lab/zerocap/actions/workflows/ci.yml)

Capture an output of a **wlroots compositor** and encode it to H.264.
zerocap implements the `wlr-screencopy` protocol itself instead of
shelling out to wf-recorder, converts XRGB → NV12, and pipes raw frames
to FFmpeg. Next to the CPU path sits an optional zero-copy pipeline
(`gpu/`) for multi-GPU machines, which moves frames compositor →
conversion → encoder without a CPU copy.

Outputs are enumerated through the Wayland registry (`wl_output` names
and current modes); no compositor IPC is involved. `--output <name>`
selects one explicitly; without it, the first enabled output is used
and the choice is logged with its reason.

## Strategy model

Hardware differs per machine, so the binary does not assume a pipeline.
On startup it probes every DRM render node through VA-API directly
(libva FFI: entrypoints, profiles, PCI identity, `/sys` facts) and
builds a capability model. A planner then picks the first strategy that
fits, logging every rejection reason:

1. **zero-copy, single-device**: the capture device converts (VPP) and
   encodes on the same GPU (typical: Intel iGPU laptops, AMD APUs).
2. **zero-copy, cross-device**: the capture device converts, a second
   device encodes (the multi-GPU desktop the C pipeline was built for).
3. **CPU convert + VA-API encode**: frames are converted on the CPU
   and encoded on any device with an H.264 entrypoint.
4. **CPU convert + x264**: works anywhere; the universal fallback.

Watch out for one detection trap the probe is written around: on Intel,
the low-power encoder (`h264_vaapi`) appears **only** as the
`VAEntrypointEncSliceLP` entrypoint. Probing the classic `EncSlice`
alone misreports such hardware as "no encoder".

A strategy that is advertised but fails its startup validation (a
one-frame encode smoke test) falls down the fallback chain with the
reason logged; auto-selection never hard-crashes the capture.

## Components

| Path | What |
| --- | --- |
| `src/main.rs` | `zerocap`: screencopy client, CPU convert, FFmpeg encode; strategies 3–4, and it execs the C pipeline when the plan is zero-copy |
| `src/bin/zerocap-probe.rs` | `zerocap-probe`: prints the capability report and the chosen plan (`--format text\|env\|json`) |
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
zerocap-probe
zerocap --probe        # same report

# Capture (raw H.264 Annex-B on stdout, logs on stderr):
zerocap --output HEADLESS-1 --fps 30 --encoder auto > stream.h264

# Machine-readable plan for scripts:
zerocap-probe --format env

# Machine-readable capability probe (JSON: per-device VA-API summary —
# vendor, version, VPP, H.264 encode profiles/entrypoints — plus the
# chosen encoder plan with its fallback chain):
zerocap-probe --json
zerocap --probe --json   # same probe JSON via the main binary
zerocap-probe --format json   # plan section only, as one JSON object

# Full diagnostic for bug reports (structured JSON: per-device VA-API
# encoder candidates, the plan, its fallback chain, the zerocopy-capture
# binary search (every candidate, the selection, and whether zero-copy
# can actually run), and the reason each
# ruled-out strategy was rejected):
zerocap-probe --diagnose
zerocap diagnose --json   # same structured JSON via the main binary
zerocap diagnose          # human-readable diagnostic report
```

`--encoder` accepts `auto` (default), `x264`, `vaapi`, `zerocopy`. With
`auto`, the planner decides; a zero-copy plan execs `gpu/zerocopy-capture`
(found next to the executable, in `../gpu/` or `../../gpu/`, via
`ZEROCAP_ZEROCOPY_BIN`, or on `PATH`) and seeds its device roles from
the plan.

Everything is also settable by environment: `ZEROCAP_OUTPUT`,
`ZEROCAP_FPS`, `ZEROCAP_ENCODER`, `ZEROCAP_VA_DEVICE`, `ZEROCAP_QP`,
`ZEROCAP_RC`, `ZEROCAP_GOP`, `ZEROCAP_BITRATE`, `ZEROCAP_BITRATE_KBPS`, `ZEROCAP_VBV`,
`ZEROCAP_CAPTURE_DEVICE` (force the capture source),
`ZEROCAP_ZEROCOPY_CAPTURE_DEVICE` / `ZEROCAP_ZEROCOPY_ENCODE_DEVICE`
(zero-copy device roles; the reference machine's pair is the default).
`ZEROCAP_BITRATE` is an FFmpeg-style string (e.g. `6M`) for the CPU encode
paths (default `6M`); `ZEROCAP_BITRATE_KBPS` applies only to the zero-copy
pipeline; `ZEROCAP_VBV` is an integer (default 500000) for the zero-copy
encoder's VBV buffer / max frame size. For debug logging to stderr, set
`ZEROCAP_TIMING` to any value for zero-copy per-packet/timing lines, or
`ZEROCAP_CAPTURE_LOG=1` for CPU per-frame conversion/frame stats.

The capture source (which GPU the compositor renders on) is picked as:
operator override → GPU behind the connected connector (DRM sysfs) →
`boot_vga` GPU → first render node. It is never inferred by scanning
`/proc/*/fd`, because wlroots opens every GPU in the system.

## Compatibility

Any wlroots-based compositor that exposes `zwlr_screencopy_manager_v1`
works: Sway, Hyprland, river, Wayfire, Labwc, and others. zerocap is
capture-only; input injection is out of scope.

It was originally developed as the capture component of a WebRTC remote
desktop running on Sway, then split out and generalized; the strategy
model and the EncSliceLP detection above come from that machine.

## Requirements

- A wlroots compositor with `zwlr_screencopy_manager_v1`.
- `ffmpeg` on `PATH` for the CPU strategies (`libx264` / `h264_vaapi`).
- Read/write access to the chosen render nodes (typically the `render`
  group).
- Zero-copy additionally needs VA-API VPP on the render GPU and an
  H.264 VA-API encoder on some GPU.

## Non-goals

- NVIDIA zero-copy: proprietary EGL paths, a different pipeline.
- Non-wlroots compositors: no dma-buf screencopy equivalent.
- Audio, input, networking: capture only.

## License

MIT. See [LICENSE](LICENSE).
