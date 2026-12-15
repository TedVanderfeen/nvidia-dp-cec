# AGENTS.md

Rules and facts for AI agents working in this repository. The project
overview for humans is in [`README.md`](README.md) and `docs/`; read it once
for context, and keep human-facing material there, not here.

## Scope

- HDMI-CEC for NVIDIA GPUs on Linux through DisplayPort→HDMI adapters that
  implement CEC-Tunneling-over-AUX (VESA DP 1.3+, DPCD `0x3000`–`0x30FF`).
- The kernel's `drm_dp_cec.c` needs a `drm_dp_aux`, which NVIDIA's driver does
  not provide. `nvidia-dp-cec.ko` registers a real `/dev/cecN` per adapter
  and reaches the AUX channel through the NVIDIA Resource Manager (RM).
- Primary user: SteamOS on NVIDIA. Its CEC stack (cecd, steamos-manager,
  cec-audio-control) needs only a kernel `/dev/cecN` with DRM connector info
  (F9).
- The CEC protocol (logical-address claiming, core messages, retries, timing)
  belongs to the kernel CEC framework. Never reimplement it.
- Record hardware-specific findings in
  `docs/planning/implementation-tracker.md` under the test rig they came from.

## Architecture

One kernel module, `nvidia-dp-cec.ko`, in Rust plus a thin C shim (D18). It
picks one of two backends at load time; the `backend` module parameter
overrides the choice (`0` auto, `1` RM only, `2` helper only).

- **RM backend:** open NVIDIA driver 565+ on an allowlisted branch
  (565, 570, 575, 580, 590, 595, 610, 615, 620, 621). No userspace service.
  - Resolves `nvidia_get_rm_ops()` with `symbol_get()` and performs the
    version handshake (F17).
  - Builds the RM object tree: client → device (`NV01_DEVICE_0`) → display
    common (`NV04_DISPLAY_COMMON`, class `0x73`, parent is the *device*),
    plus the subdevice.
  - DPCD access with `NV0073_CTRL_CMD_DP_AUXCH_CTRL` (`0x731341`).
  - Wakes on the `NV2080_NOTIFIERS_DP_IRQ` kernel callback, with D17's
    polling fallback.
  - Pumps the CEC tunneling registers as `drm_dp_cec.c` does.
- **Helper backend:** the closed driver, open drivers older than 565, and
  kCFI kernels. The module exposes `/dev/nvidia-dp-cec` (uapi v1,
  `include/uapi/`). The root helper in `src/` does the AUX I/O through the RM
  ioctls on `/dev/nvidiactl`. Minimum driver 535 (D15).

Code split inside the module:
- **Rust:** the RM client, adapter discovery, the tunneling pump, adapter
  state and the helper protocol. Keep the pump logic free of `kernel::` types
  so it builds and tests on the host.
- **C shim:** only calls that take kernel C structs the prebuilt Rust bindings
  lack: the CEC framework, DRM connector lookup and `drm_client` hotplug,
  `symbol_get`/`symbol_put`, nvidia.ko's taint check, and the control
  device's file operations. `kmod/shim.h` is the C ↔ Rust ABI.

Project state: see the README's Status section and the tracker. M1–M2 (helper
and the former C module) ran on the test rig; M5 (the Rust module) has not
yet run on hardware; M4 (packaging) is not done.

## Minimums

|Path|Driver|Kernel|
|---|---|---|
|RM backend|Open kernel modules 565+, allowlisted branch (D19)|6.17+ with `CONFIG_RUST=y` and Rust metadata in the headers (D20)|
|Helper backend|535+, open or closed (D15)|Same as the module|

## Layout

|Path|Contents|
|---|---|
|`src/`|Helper service (C11, libc only)|
|`kmod/`|Kernel module (`Dual MIT/GPL`): Rust plus a thin C shim|
|`include/uapi/`|Versioned module ↔ helper interface, shared by `src/` and `kmod/`|
|`include/nvrm/`|Minimal RM ABI declarations (ioctl numbers, NVOS structs, the 0x0073 controls we use), each citing its open-gpu-kernel-modules header|
|`packaging/`|M4, not built yet: DKMS config, systemd unit, install script, SteamOS extras script|
|`tools/`|`kernel-rustc.sh` (finds or fetches the kernel's exact rustc), `nvaux-probe.py` (read-only RM/AUX feasibility check), `bench/`|
|`tests/`|Helper unit tests against a fake AUX/DPCD backend|
|`docs/`|Human documentation; `docs/planning/` holds the implementation tracker|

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
   - The RM backend runs only on driver branches in its allowlist. Nothing
     checks sizes on that path, so a wrong layout corrupts kernel memory.
     Select layouts by the running driver's version (F17: the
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
     taken from the headers' `CONFIG_RUSTC_VERSION_TEXT` (F18).
     `tools/kernel-rustc.sh` fetches that toolchain; never weaken the
     kernel's version check.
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
     never commit it or copy its contents (hosts, addresses) into tracked
     files.
10. **Commit every change.** Each completed change (code, docs, tracker
    updates) is committed on its own with a message describing what changed;
    never leave finished work uncommitted.

## Working practice

- Record findings with evidence (command, driver version, output) in
  `docs/planning/implementation-tracker.md` as you make them; update task
  status there in the same change as the code.
- When behaviour, requirements or status change in a way users see, update
  `README.md` and `docs/*.md` in the same change.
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
    no GPU needed; also run it with `CC=clang`. It also runs the host Rust
    tests of the module logic (`make test-rust`) when cargo is installed.
  - `python3 tools/nvaux-probe.py --help` must run anywhere.
  - The helper's `probe` on real hardware is read-only.
  - `make -C kmod [KDIR=…] W=1` builds the module cleanly against the running
    kernel's headers (`LLVM=1` is added automatically on clang-built kernels)
    and against the test rig's SteamOS headers (GCC).
  - Integration testing uses `cec-ctl`, `cec-compliance` and, on SteamOS,
    cecd.
