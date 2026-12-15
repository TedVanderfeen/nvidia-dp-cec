# AGENTS.md

Rules and facts for AI agents working in this repository. Human
documentation: [`README.md`](README.md) (overview, requirements, status),
[`docs/install.md`](docs/install.md) (everything a user does) and
[`docs/development.md`](docs/development.md) (architecture, layout, building,
tests, packaging). Read `docs/development.md` before changing code; keep
human-facing material in those files, not here. The design behind the
current layout is [`docs/reports/oo-design-76859d7.md`](docs/reports/oo-design-76859d7.md)
(D23–D26).

## Scope

- HDMI-CEC for NVIDIA GPUs on Linux through DisplayPort→HDMI adapters that
  implement CEC-Tunneling-over-AUX (VESA DP 1.3+, DPCD `0x3000`–`0x30FF`).
- `nvidia-dp-cec.ko` registers a real `/dev/cecN` per adapter, which the
  kernel's `drm_dp_cec.c` can't do without NVIDIA providing a `drm_dp_aux`.
- Primary user: SteamOS on NVIDIA. Its CEC stack (cecd, steamos-manager,
  cec-audio-control) needs only a kernel `/dev/cecN` with DRM connector info
  (F9).

## Architecture

Described in [`docs/development.md`](docs/development.md#architecture). The
invariants:

- One module, Rust plus a thin C shim (D18), with two GPU access paths
  (D26): kernel GPU access (`kmod/kernel_gpu.rs`: the module calls RM
  itself) and userspace GPU access (`kmod/userspace_gpu.rs`: the module
  exposes `/dev/nvidia-dp-cec`; the Rust helper in `helper/` does RM access
  through `/dev/nvidiactl`). "RM" names only NVIDIA's Resource Manager API
  (`kmod/rm/`, `shared/rm/`), never a path.
- One path per machine, chosen once at install time by
  `decide_gpu_access` in `packaging/lib/gpu_access.sh` (D21, D22, D25). The
  module never switches at run time and never falls back from kernel to
  userspace GPU access.
  - The `gpu_access` parameter (`kmod/logic/gpu_access.rs`) accepts only
    `kernel` (default) and `userspace`; anything else fails with `-EINVAL`.
    There is no `backend=` alias.
  - `gpu_access=kernel` refuses to load when RM can't be used, naming the cause and
    saying to re-run `packaging/steamos/install.sh` (SteamOS) or
    `nvidia-dp-cec-check` (Arch): proprietary taint `-EPERM`;
    `nvidia_get_rm_ops` missing or not GPL-only `-ENOENT`; branch not
    allowlisted or a kCFI kernel `-EOPNOTSUPP`. No GPU attached yet is not a
    refusal: the module waits and re-checks at every scan.
  - `gpu_access=userspace` never touches RM (no `symbol_get`).
  - The allowlist exists once, `ALLOWED_BRANCHES` in `kmod/rm/abi.rs`; the
    `nvidia_branches` modinfo field is generated from it.
- One implementation per behaviour (D23):
  - AUX, tunneling, EDID, pump, scan, RM display logic and the engine live
    once in `shared/`, which the module, the helper and the host tests
    include by `#[path]`. Its rules (core-only, `super::` only, rustc level,
    stack, dead code): [`docs/development.md`](docs/development.md#the-shared-engine).
  - The helper holds only what the module can't do on that system (RM access,
    scan, pump, adapter I/O). Display registration (connector lookup,
    physical address, naming, connector wait, unregister delay, `/dev/cecN`)
    is the module's, once, for both paths (D24): `kmod/logic/registry.rs`
    and `kmod/registry.rs`.
  - A trait only where there are two real implementations (module/helper, or
    real/test fake).
- The module ↔ helper interface is uapi v2 (`include/uapi/`, mirrored in
  `shared/uapi.rs`): the helper sends raw display facts, the module answers
  with adapter ids and requests.

## Minimums

|Path|Driver|Kernel|
|---|---|---|
|Kernel GPU access (`gpu_access=kernel`)|Open kernel modules, no proprietary taint, allowlisted branches 565, 570, 575, 580, 590, 595, 610, 615, 620, 621 (D19, `modinfo -F nvidia_branches`)|6.17+ with `CONFIG_RUST=y` and Rust metadata in the headers (D20), without kCFI (`CONFIG_CFI`/`CONFIG_CFI_CLANG`)|
|Userspace GPU access (`gpu_access=userspace`)|535+, open or closed (D15); 535–550 select other discovery control ids (F64)|6.17+ as above; kCFI is fine|

## Layout

|Path|Contents|
|---|---|
|`shared/`|`core`-only Rust used by the module and the helper: engine, RM display logic, AUX/tunneling/EDID/pump/scan, uapi mirror|
|`kmod/`|Kernel module: `kernel_gpu.rs` and `userspace_gpu.rs` (the two paths' shells), `registry.rs` (display registry shell, CEC callbacks), `rm/` (in-kernel RM ABI), `logic/` (host-tested module-only logic), C shim|
|`helper/`|Userspace helper, cargo crate `nvidia-dp-cec-helper`|
|`include/uapi/`|Module ↔ helper interface, version 2|
|`tests/host/`|The one host test crate, with every fake|
|`packaging/`|`PKGBUILD` for both systems, `lib/` (install logic shared by Arch and SteamOS), `arch/`, `steamos/`|
|`tools/`|`kernel-rustc.sh` (rule 7), `nvaux-probe.py`|
|`docs/`|Human documentation; `planning/` holds the implementation tracker, `reports/` the designs and reviews|

File-level detail: [`docs/development.md`](docs/development.md#layout).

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
     the driver tags it was checked against, and is guarded by a size
     assertion. The ABI both paths use lives in `shared/rm/abi.rs`, the
     ioctl-only ABI in `helper/src/nvctl.rs`, and the in-kernel ops
     (`nvidia_modeset_rm_ops_t`, `nvidia_kernel_rmapi_ops_t`) in
     `kmod/rm/abi.rs`.
   - When adding a driver branch, diff the headers; do not guess.
     Branch-dependent ids and layouts are selected by the running driver's
     major (F17: the `NVOS21`/`NVOS64` alloc change in 575, `open_gpu` in
     595; F64: `GET_SUPPORTED`/`GET_CONNECT_STATE` before 555,
     `SystemCtrl::for_major`).
   - Kernel GPU access runs only on driver branches in its allowlist. RM
     checks each control's `paramsSize` against its control table on both
     paths (`rs_resource.c`), but on the in-kernel path nothing checks the
     top-level `NVOS*` structs, the ops table layout, or controls whose
     table size is 0, so a wrong layout there corrupts kernel memory.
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
6. **Never expose raw AUX access** to userspace or to other modules. With
   userspace GPU access, root is required (`NV0073_CTRL_CMD_DP_AUXCH_CTRL` is
   `RMCTRL_FLAGS_PRIVILEGED`). The helper doesn't drop privileges itself;
   its unit (`packaging/nvidia-dp-cec-helper.service`) confines it
   (`CapabilityBoundingSet=CAP_SYS_ADMIN`, `NoNewPrivileges=yes`,
   `DevicePolicy=closed`): keep it that way.
7. **Dependencies.**
   - The helper is Rust built with cargo on stable, with no external crates
     (the FFI `std` lacks is hand-written in `helper/src/sys.rs`), and needs
     nothing at runtime beyond the C library (glibc and `libgcc_s`
     dynamically). SteamOS gets a static musl binary; target environments
     include read-only-rootfs distros without a toolchain.
   - The module uses only the kernel's own Rust crates (`kernel`,
     `pin_init`, `ffi`), with no external crates.
   - It must be built with the exact rustc build that built the kernel,
     taken from the headers' `CONFIG_RUSTC_VERSION_TEXT` (F18).
     `tools/kernel-rustc.sh` fetches that toolchain; never weaken the
     kernel's version check.
8. **Keep responsibilities clean.**
   - The CEC protocol (logical-address claiming, core messages, retries,
     timing) belongs to the kernel CEC framework. Neither path makes CEC
     decisions: no address claiming, no replies, no retries beyond what
     `TX_MESSAGE_INFO` encodes.
   - The C shim holds no logic beyond marshalling to the kernel C APIs.
   - A line belongs in a shell (`kmod/` outside `logic/`, `helper/src/`) only
     if it uses a platform API or a platform concurrency rule; the helper
     never grows registration logic (D23).
   - Any change to the module ↔ helper interface bumps the `include/uapi/`
     version and updates `shared/uapi.rs` and its assertions.
9. **Testing on real hardware.**
   - Read-only probes are always fine.
   - Writing DPCD, loading the module, starting the helper or installing
     packages on someone's machine needs their go-ahead.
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
  `docs/planning/implementation-tracker.md` as you make them, under the test
  rig they came from; update task status there in the same change as the
  code.
- When behaviour, requirements or status change in a way users see, update
  the docs in the same change. Each fact has one owner and every other place
  links to it: requirements and status in `README.md`, user steps in
  `docs/install.md`, internals in `docs/development.md`, agent rules here.
  `README.md` and `docs/install.md` describe the code as it is, in the
  present tense: no history, earlier builds, re-verification or protocol
  versions. `docs/development.md` may use the past for design rationale
  ("we tried X; it failed because Y, so Z"), not as a changelog. History
  lives in the tracker and `docs/reports/`.
- Name the concrete thing, never a broad label: not "the framework does the
  protocol" but which component (`drivers/media/cec`, cecd, the adapter's
  firmware, RM's `NV0073_CTRL_CMD_DP_AUXCH_CTRL`) does which job
  (logical-address claiming, retransmission, ...). The same applies to
  "the driver", "the stack", "the registers", "the state".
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
- Checks (commands and details:
  [`docs/development.md`](docs/development.md#tests)):
  - `make test`: every host test through cargo, warnings as errors, no GPU
    needed.
  - `make` (and `make static`, with the musl target) builds the helper
    warning-free.
  - `make -C kmod [KDIR=…] W=1` builds the module warning-free against the
    running kernel's headers and against the test rig's SteamOS headers
    (GCC). The kmod build is also the dead-code check for `shared/`.
    `nm -u kmod/nvidia-dp-cec.ko` lists only kernel exports (rule 5).
  - `git grep -nP '^(?!\s*//).*(?<![\w.])(std|alloc|kernel|crate)::' -- shared/`
    finds nothing: no `std`, `alloc`, `kernel` or `crate` paths in shared
    code outside comments (method calls such as `.alloc::<T>()` don't
    count).
  - `python3 tools/nvaux-probe.py --help` must run anywhere.
  - Packaging changes: `shellcheck` as in the development guide; in
    `packaging/`, `makepkg -f` and `namcap`; `packaging/steamos/install.sh
    --dry-run`.
  - Integration testing uses `cec-ctl`, `cec-compliance` and, on SteamOS,
    cecd.
