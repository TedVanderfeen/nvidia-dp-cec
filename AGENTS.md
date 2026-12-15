# AGENTS.md

Guidance for anyone (human or AI agent) working in this repository.

## What this project is

HDMI-CEC for NVIDIA GPUs on Linux, through DisplayPort→HDMI adapters that
implement **CEC-Tunneling-over-AUX** (VESA DP 1.3+, DPCD `0x3000`–`0x30FF`).

The in-kernel implementation (`drivers/gpu/drm/display/drm_dp_cec.c`) needs a
`drm_dp_aux` from the display driver. amdgpu, i915 and nouveau provide one;
NVIDIA's driver (open or proprietary kernel modules) does not, so `/dev/cecN`
never appears. This project fills that gap using only the NVIDIA GPU. A
kernel module registers a real `/dev/cecN` and reaches the AUX channel through
the NVIDIA Resource Manager (RM) control API. Everything built on the kernel
CEC framework then works unchanged: SteamOS's CEC stack (steamos-manager,
cecd, cec-audio-control), `cec-ctl`, libcec/Kodi.

Primary user: SteamOS on NVIDIA (the test rig). Target: any NVIDIA GPU, driver
branch and distribution that meets the minimums below. Hardware-specific
findings belong in `docs/planning/implementation-tracker.md` under the test
rig they came from.

## Architecture

**Target (D18, milestone M5; not built yet):** a single kernel module,
`nvidia-dp-cec.ko`, written in Rust plus a thin C shim. It has two backends
and chooses one at load time:

- **In-kernel RM (open driver, 565+):** the module resolves
  `nvidia_get_rm_ops()` at runtime with `symbol_get()`. Then it does
  everything itself, with no userspace service:
  - Builds the RM object tree: client → device (`NV01_DEVICE_0`) → display
    common (`NV04_DISPLAY_COMMON`, class `0x73`, parent is the *device*), plus
    the subdevice.
  - DPCD access with `NV0073_CTRL_CMD_DP_AUXCH_CTRL` (`0x731341`).
  - Wakes on the `NV2080_NOTIFIERS_DP_IRQ` kernel callback.
  - Pumps the CEC tunneling registers, as `drm_dp_cec.c` does.
  - Tracker F17 covers the interface; F18 covers the Rust build.
- **Helper (closed driver, or open drivers older than 565):** the module
  exposes the control device `/dev/nvidia-dp-cec` (`include/uapi/`). The
  root helper in `src/` does the AUX I/O through the RM ioctls on
  `/dev/nvidiactl`.

Code split inside the module:
- **Rust:** the RM client, adapter discovery, the tunneling pump, adapter
  state and the helper protocol.
- **C shim:** only calls that take kernel C structs the prebuilt Rust bindings
  lack: the CEC framework, DRM connector lookup and `drm_client` hotplug,
  `symbol_get`/`symbol_put`, and checking nvidia.ko's taint.

**Current code (until M5 lands):** `kmod/` is the C module (helper backend
only), and `src/` is the helper for both drivers (D7).

The CEC protocol itself (logical-address claiming, core messages, retries,
timing) is the kernel CEC framework's job. No component reimplements it.

## Minimums

|Path|Driver|Kernel|
|---|---|---|
|In-kernel RM backend|Open kernel modules 565+ (D19)|6.17+ with `CONFIG_RUST=y` and Rust metadata in the headers (D20)|
|Helper backend|535+, open or closed (D15)|Same as the module|

## Layout

|Path|Contents|
|---|---|
|`src/`|Helper service (C11, libc only)|
|`kmod/`|Kernel module (`Dual MIT/GPL`, DKMS). C today; Rust plus C shim after M5|
|`include/uapi/`|Versioned module ↔ helper interface, shared by `src/` and `kmod/`|
|`include/nvrm/`|Minimal RM ABI declarations (ioctl numbers, NVOS structs, the 0x0073 controls we use), each citing its open-gpu-kernel-modules header|
|`packaging/`|DKMS config, systemd unit, install script, SteamOS extras script|
|`tools/`|Diagnostics and probes (`nvaux-probe.py`: read-only RM/AUX feasibility check)|
|`tests/`|Helper unit tests against a fake AUX/DPCD backend|
|`docs/`|User documentation; `docs/planning/` holds the implementation tracker|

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
4. **RM ABI comes from the headers of the driver it runs against.**
   - Every RM struct and control ID we declare cites its source header and
     the driver tags it was checked against. The ioctl ABI lives in
     `include/nvrm/`; the in-kernel ops are `nvidia_modeset_rm_ops_t` and
     `nvidia_kernel_rmapi_ops_t`. Each is guarded by a size assertion.
   - When adding a driver branch, diff the headers; do not guess.
   - The in-kernel backend runs only on driver branches in its allowlist.
     Nothing checks sizes on that path, so a wrong layout corrupts kernel
     memory. Select layouts by the running driver's version (F17: the
     `NVOS21`/`NVOS64` alloc change in 575, `open_gpu` in 595).
5. **The NVIDIA boundary.**
   - The module never links against NVIDIA symbols. It reaches RM only
     through `symbol_get("nvidia_get_rm_ops")` at runtime.
   - It uses that only when nvidia.ko is not proprietary-tainted. Never call
     into the closed driver from the module, and never work around the
     kernel's license and taint checks.
   - Only `op`, `alloc_stack`/`free_stack` and `open_gpu`/`close_gpu` are
     used. Never call `set_callbacks` (it is single-client and belongs to
     nvidia-modeset).
   - Release everything (RM objects, the GPU, `symbol_put`) on unload.
6. **Never expose raw AUX access** to userspace or to other modules. In helper
   mode, root is required (`NV0073_CTRL_CMD_DP_AUXCH_CTRL` is
   `RMCTRL_FLAGS_PRIVILEGED`). The helper opens the RM and the control
   device, then drops all other privileges.
7. **Dependencies.**
   - The helper needs nothing at runtime beyond libc; target environments
     include read-only-rootfs distros (SteamOS) without a toolchain.
   - The module uses only the kernel's own Rust crates (`kernel`,
     `pin_init`, `ffi`), with no external crates.
   - It must be built with the exact rustc build that built the kernel,
     taken from the headers' `CONFIG_RUSTC_VERSION_TEXT` (F18). The build
     tooling fetches that toolchain; never weaken the kernel's version check.
8. **Keep responsibilities clean.**
   - Neither backend makes CEC decisions: no address claiming, no replies,
     no retries beyond what `TX_MESSAGE_INFO` encodes.
   - The C shim holds no logic beyond marshalling to the kernel C APIs.
   - Any change to the module ↔ helper interface bumps the `include/uapi/`
     version.
9. **Testing on real hardware.**
   - Read-only probes are always fine.
   - Writing DPCD, loading the module or starting the helper on someone's
     machine needs their go-ahead.
   - Never reboot or restart a display session to test without asking.
   - If a local, untracked `STEAM-MACHINE.md` exists, it describes the
     primary test rig (SteamOS): how to connect, build for its kernel,
     deploy, check and undo. Use it for anything checked on that system, and
     never commit it.
10. **Commit every change.** Each completed change (code, docs, tracker
    updates) is committed on its own with a message describing what changed;
    never leave finished work uncommitted.

## Working practice

- Record findings with evidence (command, driver version, output) in
  `docs/planning/implementation-tracker.md` as you make them; update task
  status there in the same change as the code.
- Reference sources:
  - NVIDIA open-gpu-kernel-modules: `src/common/sdk/nvidia/inc/`,
    `src/nvidia/generated/g_disp_objs_nvoc.c` for control flags, and
    `kernel-open/common/inc/nv-modeset-interface.h` plus
    `src/nvidia/arch/nvalloc/unix/include/nv-kernel-rmapi-ops.h` for the
    in-kernel ops.
  - Linux: `drm_dp_cec.c`, `include/drm/display/drm_dp.h`, and `rust/kernel/`
    at the minimum kernel.
  - Specs: VESA DisplayPort 1.3 §5.3.3.3.1 (CEC-Tunneling-over-AUX) and the
    HDMI 1.4b CEC spec.
- Checks:
  - `make test`: the helper with `-Wall -Wextra -Werror` plus the unit tests,
    no GPU needed; also run it with `CC=clang`.
  - `python3 tools/nvaux-probe.py --help` must run anywhere.
  - The helper's `probe` on real hardware is read-only.
  - The module builds with `W=1` against the running kernel's headers
    (`LLVM=1` on clang-built kernels) and against the test rig's SteamOS
    headers (GCC).
  - Rust logic that doesn't touch `kernel::` types is unit-tested on the host
    with `cargo test`.
  - Integration testing uses `cec-ctl`, `cec-compliance` and, on SteamOS,
    cecd.
