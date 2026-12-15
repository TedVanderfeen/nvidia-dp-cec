# AGENTS.md

Guidance for anyone (human or AI agent) working in this repository.

## What this project is

HDMI-CEC for NVIDIA GPUs on Linux, through DisplayPort→HDMI adapters that
implement **CEC-Tunneling-over-AUX** (VESA DP 1.3+, DPCD `0x3000`–`0x30FF`).

The in-kernel implementation (`drivers/gpu/drm/display/drm_dp_cec.c`) needs a
`drm_dp_aux` from the display driver. amdgpu, i915 and nouveau provide one;
NVIDIA's driver (open or proprietary kernel modules) does not, so `/dev/cecN`
never appears. This project fills that gap using only the NVIDIA GPU: it
reaches the AUX channel through the NVIDIA Resource Manager (RM) control API
that the driver already exposes to userspace.

Target: any NVIDIA GPU, driver branch and distribution where the RM API
below exists, not one particular machine. Hardware-specific findings belong in
`docs/planning/implementation-tracker.md` under the test rig they came from.

## Architecture

- **Phase 1: userspace daemon, no kernel code.**
  RM client → device (`NV01_DEVICE_0`) → display common (`NV04_DISPLAY_COMMON`,
  class `0x73`, parent is the *device*) on `/dev/nvidiactl`. DPCD access with
  `NV0073_CTRL_CMD_DP_AUXCH_CTRL` (`0x731341`). CEC tunneling driven by polling,
  mirroring `drm_dp_cec.c`. A CLI talks to the daemon over a Unix socket.
- **Phase 2 (optional): a `/dev/cecN` adapter** so `cec-ctl`, libcec and
  anything else built on the kernel CEC framework work unchanged. Two candidate
  designs are compared in the tracker.

## Layout

| Path | Contents |
|---|---|
| `src/` | Daemon and CLI (C11, libc only) |
| `include/nvrm/` | Minimal RM ABI declarations (ioctl numbers, NVOS structs, the 0x0073 controls we use), each citing its open-gpu-kernel-modules header |
| `kmod/` | Phase 2 kernel module (DKMS) |
| `packaging/` | systemd units, install script, distro/DKMS packaging |
| `tools/` | Diagnostics and probes (`nvaux-probe.py`: read-only RM/AUX feasibility check) |
| `tests/` | Unit tests for the CEC/DPCD state machine against a fake AUX backend |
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
   `RMCTRL_FLAGS_PRIVILEGED`). Open the RM, then drop everything except what the
   socket needs; never expose raw AUX access over the socket.
6. **No new runtime dependencies** for the daemon beyond libc. Target
   environments include read-only-rootfs distros (SteamOS) without a toolchain.
7. **Testing on real hardware**: read-only probes are always fine; anything that
   writes DPCD or changes daemon state on someone's machine needs their
   go-ahead. Never reboot or restart a display session to test without asking.
8. **Commit every change.** Each completed change (code, docs, tracker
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
- Checks: `python3 tools/nvaux-probe.py --help` must run anywhere; C code
  builds with `-Wall -Wextra -Werror`; unit tests run without a GPU.
