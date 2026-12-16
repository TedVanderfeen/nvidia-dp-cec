# AGENTS.md

Rules and facts for AI agents working in this repository. Human
documentation: [`README.md`](README.md) (overview, requirements, status),
[`docs/install.md`](docs/install.md) (everything a user does) and
[`docs/development.md`](docs/development.md) (architecture, layout, building,
tests, packaging). Read `docs/development.md` before changing code; keep
human-facing material in those files, not here. The design behind the
current layout is [`docs/reports/userspace-only-option.md`](docs/reports/userspace-only-option.md)
(D27–D37).

## Scope

- HDMI-CEC for NVIDIA GPUs on Linux through DisplayPort→HDMI adapters that
  implement CEC-Tunneling-over-AUX (VESA DP 1.3+, DPCD `0x3000`–`0x30FF`).
- A real `/dev/cecN` per adapter, which the kernel's `drm_dp_cec.c` can't
  register without NVIDIA providing a `drm_dp_aux`: a small C module
  registers it, and a Rust helper does all GPU access and registration
  policy.
- Primary user: SteamOS on NVIDIA. Its cecd, steamos-manager and
  cec-audio-control need only a kernel `/dev/cecN` with DRM connector info
  (F9).

## Architecture

Described in [`docs/development.md`](docs/development.md#architecture). The
invariants:

- **`nvidia-dp-cec.ko`** (`kmod/nvidia-dp-cec.c`) is one C file. It
  registers the CEC adapters the helper asks for, under an auxiliary-bus
  parent below the GPU (F21), passes `drivers/media/cec`'s requests and the
  helper's events through `/dev/nvidia-dp-cec`, and keeps a closed helper's
  adapters for `NVDPCEC_ORPHAN_GRACE_MS` (10 s) for a restarted helper
  (D32). It never calls NVIDIA code and makes no policy decision.
- **`nvidia-dp-cec-helper`** (`helper/`) does everything else: RM access
  through `/dev/nvidiactl`, discovery, the engine (scan, pump, tunneling),
  and display registration (DRM connector lookup through `/sys/class/drm`,
  name, physical address, connector wait, unregister delay). Every install
  runs it. "RM" names only NVIDIA's Resource Manager API (`shared/rm/`,
  `helper/src/nvctl.rs`).
- **One implementation per behaviour** (D23):
  - AUX, tunneling, EDID, pump, scan, RM display logic and the engine live
    once in `shared/`, which the helper and the host tests include by
    `#[path]`. It keeps its core-only rules for one release (D31):
    [`docs/development.md`](docs/development.md#the-shared-engine).
  - What needs `std` or the platform lives in `helper/src/`.
  - A trait only where there are two real implementations (real/test
    fake).
- **The module ↔ helper interface** is alpha 0.3 (`include/uapi/`, mirrored
  in `shared/uapi.rs`): the helper adds adapters by key with their facts,
  the module answers with ids and requests. While the major is 0, `HELLO`
  requires an exact version match (D37). Call it "interface alpha 0.3" or
  "interface 0.3", never "v3".

## Minimums

|Component|Minimum|
|---|---|
|Kernel|5.11 with `CONFIG_CEC_CORE` and `CONFIG_AUXILIARY_BUS` (the module, design §2.2); 6.5 for DRM connector info (`connector_id` in sysfs; below it adapters register without it)|
|NVIDIA driver|535+, open or closed (D15); 535–550 select other discovery control ids (F64)|
|Helper toolchain|Rust 1.82 (`helper/Cargo.toml`); `shared/` builds with rustc 1.78 (`tests/host`, D31)|

## Layout

|Path|Contents|
|---|---|
|`kmod/`|The C kernel module and its Kbuild `Makefile`|
|`include/uapi/`|Module ↔ helper interface, alpha 0.3|
|`helper/`|Userspace helper, cargo crate `nvidia-dp-cec-helper`|
|`shared/`|`core`-only Rust used by the helper and the host tests: engine, RM display logic, AUX/tunneling/EDID/pump/scan, uapi mirror|
|`tests/host/`|The one host test crate, with every fake|
|`tests/vm/`|The module's VM test (`make vmtest`) and the CEC core fix's before/after test|
|`packaging/`|`PKGBUILD` (Arch), `lib/` (install logic shared by Arch and SteamOS), `arch/`, `steamos/`|
|`tools/`|`nvaux-probe.py`|
|`docs/`|Human documentation; `planning/` holds the implementation tracker, `reports/` the designs, reviews and drafts|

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
     assertion. The RM ABI lives in `shared/rm/abi.rs`, the ioctl-only ABI
     in `helper/src/nvctl.rs`.
   - When adding a driver branch, diff the headers; do not guess.
     Branch-dependent ids and layouts are selected by the running driver's
     major (F17: the `NVOS21`/`NVOS64` alloc change in 575; F64:
     `GET_SUPPORTED`/`GET_CONNECT_STATE` before 555, `SystemCtrl::for_major`).
   - RM checks each control's `paramsSize` against its control table
     (`rs_resource.c`) and the ioctl path checks the top-level `NVOS*`
     structs, but nothing checks a same-size struct with a wrong layout, or
     controls whose table size is 0.
5. **The NVIDIA boundary.** The module never calls NVIDIA code or references
   NVIDIA symbols; only the helper talks to RM, through `/dev/nvidiactl`.
   Never work around the kernel's license and taint checks.
6. **Never expose raw AUX access** to other programs or modules. Root is
   required (`NV0073_CTRL_CMD_DP_AUXCH_CTRL` is `RMCTRL_FLAGS_PRIVILEGED`).
   The helper doesn't drop privileges itself; its unit
   (`packaging/nvidia-dp-cec-helper.service`) confines it
   (`CapabilityBoundingSet=CAP_SYS_ADMIN`, `NoNewPrivileges=yes`,
   `DevicePolicy=closed`): keep it that way.
7. **Dependencies.**
   - The module is plain C, built by kbuild with the kernel's own compiler
     (`LLVM=1` for clang-built kernels); it uses only upstream kernel APIs
     available since 5.11.
   - The helper is Rust built with cargo on stable, with no external crates
     (the FFI `std` lacks is hand-written in `helper/src/sys.rs`), and needs
     nothing at runtime beyond the C library (glibc and `libgcc_s`
     dynamically). SteamOS gets a static musl binary; target environments
     include read-only-rootfs distros without a toolchain.
8. **Keep responsibilities clean.**
   - The CEC protocol (logical-address claiming, core messages, retries,
     timing) belongs to `drivers/media/cec` and the adapter's firmware.
     Neither the module nor the helper makes CEC decisions: no address
     claiming, no replies, no retries beyond what `TX_MESSAGE_INFO` encodes.
   - The C module holds no logic beyond marshalling between
     `drivers/media/cec` and the control device, the orphan grace and the
     re-attach rule; registration policy is the helper's.
   - A line belongs in `helper/src/` rather than `shared/` only if it uses
     `std` or a platform API.
   - Any change to the module ↔ helper interface bumps the version in
     `include/uapi/` and updates `shared/uapi.rs`, its assertions and
     `tests/host/uapi_offsets.c`.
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
  versions (the interface name in a log line a user sees, such as
  `interface 0.3`, is fine). `docs/development.md` may use the past for
  design rationale ("we tried X; it failed because Y, so Z"), not as a
  changelog. History lives in the tracker and `docs/reports/`.
- Name the concrete thing, never a broad label: not "the framework does the
  protocol" but which component (`drivers/media/cec`, cecd, the adapter's
  firmware, RM's `NV0073_CTRL_CMD_DP_AUXCH_CTRL`) does which job
  (logical-address claiming, retransmission, ...). The same applies to
  "the driver", "the stack", "the registers", "the state".
- Reference sources:
  - NVIDIA open-gpu-kernel-modules: `src/common/sdk/nvidia/inc/`,
    `src/nvidia/generated/g_disp_objs_nvoc.c` for control flags, and
    `kernel-open/nvidia/nv.c` for the ioctl path and its PM lock.
  - Linux: `drm_dp_cec.c`, `include/drm/display/drm_dp.h`,
    `include/media/cec.h` and `include/linux/auxiliary_bus.h`, at 5.11 for
    the module's minimum.
  - Specs: VESA DisplayPort 1.3 §5.3.3.3.1 (CEC-Tunneling-over-AUX) and the
    HDMI 1.4b CEC spec.
- Checks (commands and details:
  [`docs/development.md`](docs/development.md#tests)):
  - `make test`: every host test through cargo, warnings as errors, no GPU
    needed; includes the uapi cross-check against the C header.
  - `make` (and `make static`, with the musl target) builds the helper
    warning-free; it is also the dead-code check for `shared/`.
  - `make -C kmod [KDIR=…] W=1` builds the module warning-free against the
    running kernel's headers and against the test rig's SteamOS headers
    (GCC). `nm -u kmod/nvidia-dp-cec.ko | grep -i nv` finds nothing
    (rule 5).
  - `make vmtest`: the module on Ubuntu 5.15, Debian 6.12, the host kernel
    and a debug kernel, no GPU needed ([`tests/vm/README.md`](tests/vm/README.md)).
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
