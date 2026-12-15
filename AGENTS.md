# AGENTS.md

Guidance for anyone (human or AI agent) working in this repository.

## What this project is

HDMI-CEC for NVIDIA GPUs on Linux, through DisplayPort→HDMI adapters that
implement **CEC-Tunneling-over-AUX** (VESA DP 1.3+, DPCD `0x3000`–`0x30FF`).

The in-kernel implementation (`drivers/gpu/drm/display/drm_dp_cec.c`) needs a
`drm_dp_aux` from the display driver. amdgpu, i915 and nouveau provide one;
NVIDIA's driver (open or proprietary kernel modules) does not, so `/dev/cecN`
never appears. This project fills that gap using only the NVIDIA GPU: a small
kernel module registers a real `/dev/cecN`, and a helper service reaches the
AUX channel through the NVIDIA Resource Manager (RM) control API that the
driver already exposes to userspace. Everything built on the kernel CEC
framework then works unchanged: SteamOS's CEC stack (steamos-manager, cecd,
cec-audio-control), `cec-ctl`, libcec/Kodi.

Target: any NVIDIA GPU, driver branch and distribution where the RM API
below exists, not one particular machine. Hardware-specific findings belong in
`docs/planning/implementation-tracker.md` under the test rig they came from.

## Architecture

Two components (decision D7 in the tracker):

- **`nvidia-dp-cec.ko` (`kmod/`)**: registers one `cec_adapter` per tunneling
  adapter the helper reports, with DRM connector info and the physical address
  from the EDID the helper supplies. Implements `adap_enable`, `adap_log_addr`,
  `adap_monitor_all_enable` and `adap_transmit` by queueing requests to the
  helper, and feeds received messages and transmit results back into the CEC
  framework. Uses only upstream kernel APIs: no NVIDIA symbols or headers, so
  it rebuilds with the kernel (DKMS) and is unaffected by NVIDIA driver updates.
- **Helper (`src/`)**: root service. RM client → device (`NV01_DEVICE_0`) →
  display common (`NV04_DISPLAY_COMMON`, class `0x73`, parent is the
  *device*) on `/dev/nvidiactl`; DPCD access with
  `NV0073_CTRL_CMD_DP_AUXCH_CTRL` (`0x731341`). Discovers adapters, then pumps
  the CEC tunneling registers (as `drm_dp_cec.c` does) by polling and relays
  between the DPCD and the module's control device.

The CEC protocol itself (logical-address claiming, core messages, retries,
timing) is the kernel CEC framework's job. Neither component reimplements it.

## Layout

| Path | Contents |
|---|---|
| `src/` | Helper service (C11, libc only) |
| `kmod/` | Kernel module (`Dual MIT/GPL`, DKMS) |
| `include/uapi/` | Versioned module ↔ helper interface, shared by `src/` and `kmod/` |
| `include/nvrm/` | Minimal RM ABI declarations (ioctl numbers, NVOS structs, the 0x0073 controls we use), each citing its open-gpu-kernel-modules header; helper only |
| `packaging/` | DKMS config, systemd unit, install script, SteamOS extras script |
| `tools/` | Diagnostics and probes (`nvaux-probe.py`: read-only RM/AUX feasibility check) |
| `tests/` | Helper unit tests against a fake AUX/DPCD backend |
| `docs/` | User documentation; `docs/planning/` holds the implementation tracker |

## Hard rules

1. **AUX writes only to the CEC tunneling block (`0x3000`–`0x30FF`).** Never
   write link-training, link-config, power-state or MST registers; the NVIDIA
   DisplayPort library owns those. Reads elsewhere are fine (caps, OUI/ID).
2. **One RM call per AUX transaction, at most 16 data bytes.** Never hold
   anything across transactions; the driver interleaves its own AUX traffic
   (link training, IRQ_HPD handling) between ours.
3. **Never read-and-clear state the driver consumes.** In particular do not
   clear `DEVICE_SERVICE_IRQ_VECTOR(_ESI*)`; use `DP_CEC_TUNNELING_IRQ_FLAGS`
   (`0x3004`), which only we touch. Do not use RM controls that consume
   hotplug/IRQ state; event *notifications* (`NV2080_NOTIFIERS_DP_IRQ`) are
   broadcast and safe to subscribe to.
4. **RM ABI comes from the headers of the driver it runs against.** Every struct
   and control ID in `include/nvrm/` cites its source header and the driver
   tags it was checked against, and is guarded by a `static_assert` on size.
   When adding a driver branch, diff the headers; do not guess.
5. **Root is required** (`NV0073_CTRL_CMD_DP_AUXCH_CTRL` is
   `RMCTRL_FLAGS_PRIVILEGED`) for the helper. Open the RM and the control
   device, then drop all other privileges; never expose raw AUX access to
   other processes.
6. **No new runtime dependencies** for the helper beyond libc. Target
   environments include read-only-rootfs distros (SteamOS) without a toolchain.
7. **Keep the split clean.** The module never touches NVIDIA interfaces; the
   helper never makes CEC decisions (no address claiming, no replies, no
   retries beyond what `TX_MESSAGE_INFO` encodes). Interface changes bump the
   `include/uapi/` version.
8. **Testing on real hardware**: read-only probes are always fine; anything that
   writes DPCD, loads the module or starts the helper on someone's machine needs their
   go-ahead. Never reboot or restart a display session to test without asking.
9. **Commit every change.** Each completed change (code, docs, tracker
   updates) is committed on its own with a message describing what changed;
   never leave finished work uncommitted.

## Working practice

- Record findings with evidence (command, driver version, output) in
  `docs/planning/implementation-tracker.md` as you make them; update task
  status there in the same change as the code.
- Reference sources: NVIDIA open-gpu-kernel-modules (`src/common/sdk/nvidia/inc/`,
  `src/nvidia/generated/g_disp_objs_nvoc.c` for control flags), Linux
  `drm_dp_cec.c` / `include/drm/display/drm_dp.h`, VESA DisplayPort 1.3
  §5.3.3.3.1 (CEC-Tunneling-over-AUX), HDMI 1.4b CEC spec.
- Checks: `make test` (helper with `-Wall -Wextra -Werror`, unit tests, no GPU
  needed; also with `CC=clang`); `python3 tools/nvaux-probe.py --help` must run
  anywhere; the helper's `probe` on real hardware is read-only; the module builds with `W=1` against the
  running kernel's headers; unit tests run without a GPU. Integration testing
  uses `cec-ctl`, `cec-compliance` and, on SteamOS, cecd.
