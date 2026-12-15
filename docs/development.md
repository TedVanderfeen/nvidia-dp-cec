# Development

For contributors. What users do is in [`install.md`](install.md); what is
built and verified is in the README's
[Status](../README.md#status).

## Architecture

### The gap

DisplayPort→HDMI adapters that implement **CEC-Tunneling-over-AUX** (VESA
DisplayPort 1.3+, §5.3.3.3.1) expose the HDMI CEC line as a block of DPCD
registers, `0x3000`–`0x30FF`, reachable over the DP AUX channel. Linux drives
them with `drivers/gpu/drm/display/drm_dp_cec.c`, which needs the display
driver's `drm_dp_aux`. amdgpu, i915 and nouveau provide one. NVIDIA's driver,
open or closed, does not, and the only in-kernel NVIDIA interface that offers
DP AUX access is the Resource Manager (RM) entry point `nvidia_get_rm_ops()`.
So `/dev/cecN` never appears on NVIDIA GPUs.

`nvidia-dp-cec.ko` registers a `cec_adapter` with the kernel CEC framework
for every adapter that reports CEC tunneling:

- parent: an auxiliary device `nvidia_dp_cec.cec.N` under the GPU's PCI
  device, so an open `/dev/cecN` keeps the module loaded;
- capabilities as `drm_dp_cec_attach()` sets them, including monitor-all when
  the adapter supports snooping and several logical addresses when it
  supports them;
- name and connector info from the nvidia-drm DRM connector whose EDID
  matches (`NVIDIA DP-1`);
- physical address from the EDID, invalidated while the display is gone.

`drivers/media/cec` claims logical addresses, answers core messages and
provides `/dev/cecN`. The adapter's firmware does the bit timing and
retransmits up to the retry count the module writes to
`DP_CEC_TX_MESSAGE_INFO` (`0x3003`, at most 5); the module reports a failed
transmit with `CEC_TX_STATUS_MAX_RETRIES`. As `drm_dp_cec.c` does for other
drivers, the module writes outgoing messages to `DP_CEC_TX_MESSAGE_BUFFER`
(`0x3020`) and reads incoming ones from `DP_CEC_RX_MESSAGE_BUFFER`
(`0x3010`). Userspace sees an ordinary CEC device, so SteamOS's cecd,
`cec-ctl`, `cec-compliance` and libcec need no changes.

### Two GPU access paths

The module reaches the AUX channel in one of two ways. The `gpu_access`
parameter (string, read-only) picks one at load time, and the module never
switches at run time or falls back from one to the other:

- **`kernel`**, kernel GPU access (the default, also for a manual
  `insmod`): the module calls RM itself. It looks up `nvidia_get_rm_ops()`
  with `symbol_get()` (no build- or load-time dependency on nvidia.ko),
  reads the running driver's version through it, allocates its own RM client
  (`NV01_ROOT`) and per GPU `NV01_DEVICE_0`, `NV20_SUBDEVICE_0` and
  `NV04_DISPLAY_COMMON`, and does DPCD access with
  `NV0073_CTRL_CMD_DP_AUXCH_CTRL`, the path nvidia-modeset uses. It refuses
  to load, with a log line naming the cause, on a proprietary-tainted kernel
  (`EPERM`), without a GPL-only `nvidia_get_rm_ops` (`ENOENT`), and on a
  driver branch outside `ALLOWED_BRANCHES` (`kmod/rm/abi.rs`) or a kCFI
  kernel (`EOPNOTSUPP`). RM lists a GPU only once a driver client (normally
  nvidia-drm) has opened it; until then (at boot) the module stays loaded,
  logs once that it waits, and
  sets GPUs up as they appear. It holds a reference on nvidia.ko, so it must
  be unloaded first.
- **`userspace`**, userspace GPU access: the module never touches RM. It
  exposes `/dev/nvidia-dp-cec` ([uapi v2](#uapi-v2)), and the root helper
  does the RM access with `NV_ESC_RM_ALLOC` and `NV_ESC_RM_CONTROL` ioctls on
  `/dev/nvidiactl`. That works with the closed driver too, because the
  module never calls into it.

Any other value fails the load with `EINVAL`. `modinfo` shows
`parm: gpu_access`, `softdep: pre: nvidia nvidia-drm` and
`nvidia_branches`, the allowlist generated from `ALLOWED_BRANCHES`. The
installers decide with `decide_gpu_access` in `packaging/lib/gpu_access.sh`,
from that field, the NVIDIA driver's licence and version, and the kernel's
`CONFIG_CFI` ([packaging](#packaging)).

Both paths run the same engine (below); they differ only in who calls it.
Which side does what:

|Piece|Kernel GPU access|Userspace GPU access|
|---|---|---|
|RM access: GPUs, displays, RM-cached EDID, AUX, events|module|helper|
|Scan and its cache, CEC probe, pump, re-arm, block reads, IRQ filter|module|helper|
|DRM connector lookup, physical address, naming, connector wait, unregister delay, `/dev/cecN`|module|module|
|Replay on helper restart, orphan grace|—|module|

The rule behind the split: the helper holds only what the module can't do
on that system. Where kernel GPU access can't run (closed driver, branch
outside `ALLOWED_BRANCHES`, kCFI kernel), everything that needs RM runs in
the helper; everything about registering a CEC adapter runs in the module,
once, for both paths.

### The shared engine

`shared/` is one tree of `core`-only Rust that the module, the helper and
the host tests all include as source (`#[path = "…/shared/mod.rs"] mod
shared;`). Every behaviour is implemented once:

|File|Contents|
|---|---|
|`dpcd.rs`|The DPCD addresses and bits (names as in `drm_dp.h`) and `writable()`, the rule-1 window|
|`aux.rs`|Chunked AUX (≤16 bytes per transaction) over the `AuxBackend` trait. Per chunk, when the sink replies DEFER or RM returns `NV_ERR_TIMEOUT(_RETRY)`, it retries 16 times, 500 µs apart; a reply TIMEOUT ends the transfer at the third unless the sink replied DEFER first in that chunk; a NACK ends it at once. When RM returns a retry hint with any failing status, it waits the hint, at most 50 ms, up to 3 times per transfer. A failed transfer carries the first and last RM status or reply type, the attempts, the RM hints and the time slept, and the first poll error of a run logs them|
|`tunnel.rs`|The tunneling registers: enable, monitor-all, logical-address mask, transmit, receive, the block read of `0x3001`–`0x300F`, re-arm (rewrite the tunneling control `0x3001` and the mask `0x300E` when the adapter reset them), idle (tunneling off, mask broadcast-only), and the capability probe|
|`edid.rs`|Physical address and manufacturer from the EDID|
|`pump.rs`|Timing: 20 ms polling only while a transmit is pending or IRQ events are missing, a 1 s safety poll that also checks the tunneling control and mask, a 5 s rescan, a 2 s transmit timeout, IRQ filtering and coalescing|
|`scan.rs`|The per-GPU display cache: `0x3000` read first, no AUX to known displays, re-probe on an EDID change and when a dropped display is listed again|
|`attach.rs`|Which of the GPUs RM lists (`NV0000_CTRL_CMD_GPU_GET_ATTACHED_IDS`) to set up, each tried once, and what to log while none has a display|
|`uapi.rs`|The Rust mirror of `include/uapi/nvidia-dp-cec.h`|
|`host.rs`|`Clock`, `Host` (logging), `PciAddr`|
|`rm/`|`RmCall`, `RmClient`, the RM ABI both paths use (`abi.rs`), `Gpu` (object tree, display discovery, EDID, `GpuAux`), `Session` (the client and its GPUs)|
|`engine.rs`|`Engine`: one run of scan, pump and adapter I/O; `adapter_request`/`adapter_release` for the CEC side; `Signals`, the lock-free inputs from event context|

The engine reports raw facts to a `CecPort`: each CEC-capable display it
sees, the end of each scan, received messages and transmit results. It
makes no registration decisions and knows no adapter names, so its log lines
name the GPU and display ([troubleshooting](install.md#troubleshooting)).

Traits exist only where there are two real implementations, the module's and
the helper's, or the real one and a test fake:

|Trait|Implementations|
|---|---|
|`RmCall`, `RmClient: RmCall`|`KernelRm` (`kmod/rm/`), `IoctlRm` (`helper/src/nvctl.rs`), `FakeRm`|
|`AuxBackend`|`GpuAux`, the DPCD fake|
|`Clock`, `Host`|kernel, helper, test|
|`CecPort`|`KernelPort` (module), `CtlDevice` (helper), `FakePort`|
|`Registrar`|`ShimRegistrar` (module), `FakeRegistrar`|

Shared code is generic, not `dyn`: each binary instantiates the engine once.

Rules for `shared/`:

- `core` only: no `std`, `alloc` or `kernel::`. Items are `pub(crate)`.
  Modules refer to each other through `super::`, never `crate::`, so they
  compile under any crate root. No file is named after a built-in crate
  (`core.rs`, `alloc.rs`, `std.rs`, `kernel.rs`, `test.rs`).
- Nothing newer than the kernel's minimum rustc for 6.17, 1.78 (the
  `rust-version` of `tests/host`): no inline `const` blocks, `&raw` or
  `unsafe extern`.
- What only the helper uses lives in `helper/src/`. The module uses
  everything else in `shared/`, so its `W=1` build is the dead-code check
  (the helper allows dead code in `shared`).
- Large types (`Engine` about 15 KiB, `Session` about 3 KiB, the registry
  about 4 KiB) are built in place with `init_at` into a `KBox::new_uninit`
  (kernel) or `Box::new_uninit` (helper, tests), never on the stack.
- No panics in normal paths: slices are bounded and indexes checked with
  `get`. Every `unsafe` has a `// SAFETY:` comment.

### The kernel module

`kmod/nvidia_dp_cec.rs` is the crate root: the GPU access choice and module
init and exit. Module-only logic that needs no kernel types sits in
`kmod/logic/` and is host-tested: the `gpu_access` parameter
(`gpu_access.rs`), the control-device protocol (`ctl.rs`), and display
registration (`discover.rs`, `registry.rs`, with the `unregister_delay`
parameter's meaning).

**Registration** is one `DisplayRegistry`, used by both paths. For each
display the engine reports, it looks up the DRM connector by EDID, derives
the name and the physical address, and registers `/dev/cecN`. A new display
waits up to 10 s, rescanning every 500 ms, for nvidia-drm to show its EDID,
then registers without connector info and registers again once the connector
appears (`cec_allocate_adapter()` fixes name and capabilities). It
also waits while the GPU has no DRM card, re-registers when the CEC
capabilities change, and unregisters the adapter of a display that the scans
have missed for the `unregister_delay` parameter's time
([install guide](install.md#keeping-devcecn-while-the-display-is-gone)).
`scan_done` returns the earliest pending deadline, the connector wait's
next rescan or a missing display's unregister time, so the pump (kernel GPU
access) or the helper (through `rescan_ms`) scans exactly then instead of
at the next 5 s rescan. Its kernel calls (connector lookup, register,
unregister, physical address, received messages, transmit results) go
through `Registrar`; the kernel side is `ShimRegistrar` in
`kmod/registry.rs`. Each adapter's callback data there is a `KAdapter`
holding the adapter's name, a `Link`, `Link::Kernel` (`KernelLink`) or
`Link::Userspace` (`UserspaceLink`), and the `DisplayFacts` it was registered
with; the CEC callbacks (`nvdpcec_rs_adap_*`) dispatch on it in one place,
which also decides which errors `drivers/media/cec` sees, as `drm_dp_cec.c`
does: enable and monitor-all report them only when enabling, the
logical-address mask only for a valid address, transmit always.
`adap_status` (debugfs `/sys/kernel/debug/cec/cecN/status`) formats those
facts in Rust
(`discover::adapter_status`: OUI, ID, HW and FW revision as
`drm_dp_cec.c` prints them, DPCD revision, CEC capabilities), with no AUX
transaction and no lock; the shim's callback only passes the text to
`seq_write`.

**MST:** CEC over DisplayPort MST hubs is not supported. The DisplayPort
standard defines no way to carry CEC interrupts through an MST branch
(`drm_dp_cec.c`), and amdgpu, i915 and nouveau register CEC adapters only
on SST connectors. The scan probes only the display ids RM reports in
`GET_SUPPORTED`. Displays behind an MST hub should get other, dynamic ids,
so the scan would read DPCD `0x3000` only on the hub itself; no hub has been
tested.

**Kernel GPU access** (`kmod/kernel_gpu.rs`, `kmod/rm/`): `KernelGpuAccess`
owns the RM session, `Signals` and `KernelState` (the engine and the
registry, one box built in place); a delayed work item on the module's own
workqueue runs the engine. Scans happen at load, on RM
hotplug events and every 5 s. The RM event callbacks
(`NV2080_NOTIFIERS_DP_IRQ`, `NV2080_NOTIFIERS_HOTPLUG`) only set atomics in
`Signals` and queue work: no locks, no RM calls. The CEC
callbacks do their AUX I/O synchronously, as `drm_dp_cec.c` does. Lock
order: the state mutex (engine and registry) → the adapter's I/O mutex → the
GPU's RM stack mutex; the CEC callbacks take only the adapter's I/O mutex.
Unload stops the work, unregisters every adapter (idling it), drops the
session and cancels the work once more. `kmod/rm/` holds `KernelRm`, the
in-kernel ops ABI (`nvidia_modeset_rm_ops_t`, NVOS21, the event callback),
per-branch layouts and `ALLOWED_BRANCHES`.

**Userspace GPU access** (`kmod/userspace_gpu.rs`): `UserspaceGpuAccess`
feeds the control device's records ([uapi v2](#uapi-v2)) into the same
registry; the CEC callbacks queue requests for the helper in a 64-entry
queue. Lock order: the state mutex (registry, EDID buffer) → the queue
spinlock; the CEC callbacks take only the spinlock.

**The C shim** (`kmod/shim.c`, `kmod/shim.h`, Rust side `kmod/shim.rs`)
makes the kernel C calls the prebuilt Rust bindings lack: the CEC framework
(`cec_allocate_adapter`, `cec_register_adapter`, `cec_s_phys_addr`,
`cec_received_msg`, `cec_transmit_attempt_done`, …) and the adapters'
auxiliary parent devices, the DRM connector lookup,
`symbol_get`/`symbol_put` and the taint check, the control device's file
operations and `copy_from_user`, the `gpu_access` parameter and the softdep. It
holds no logic beyond marshalling. `shim.h` is the C ↔ Rust ABI.

### The helper

`helper/` is a cargo crate, `nvidia-dp-cec-helper`: stable Rust, edition
2021, no dependencies. The five calls `std` lacks (`ioctl`, `poll`,
`sigaction`, `geteuid`, `getrusage`) are hand-written FFI in
`helper/src/sys.rs`, the crate's only `extern "C"` block, with layouts
checked against glibc and musl.

- `nvctl.rs`: `/dev/nvidiactl`, `IoctlRm`, the `NV_ESC_*` ABI, RM events on
  a file descriptor (`NV_ESC_ALLOC_OS_EVENT`, `NV01_EVENT_OS_EVENT`).
  It refuses drivers older than 535.
- `ctl_dev.rs`: the `/dev/nvidia-dp-cec` client, `CtlDevice` (`CecPort`),
  with a table of the adapter ids the module returned; an id leaves it at
  `RELEASE`.
- `run.rs`: the service loop. It attaches the GPUs first and exits 2 if none
  is usable, before opening the control device, so systemd's restarts while
  the NVIDIA modules load don't open and close `/dev/nvidia-dp-cec` each
  time. Then it sends HELLO and `poll()`s the control device and the RM event
  fd, running the engine when due. On SIGTERM it idles every adapter and
  exits; the module then orphans them.
- `cmd.rs`: `probe` and `test-tx`.
- `main.rs`: the command line ([below](#helper-commands)).

It needs root, because `NV0073_CTRL_CMD_DP_AUXCH_CTRL` is a privileged RM
control.

### uapi v2

`include/uapi/nvidia-dp-cec.h` (`NVDPCEC_UAPI_VERSION 2`) defines the control
device. The helper sends raw display facts; the module decides everything
about registration. There are no v1 records.

|Call|Direction|Purpose|
|---|---|---|
|`NVDPCEC_IOC_HELLO` (`0x40044E01`)|helper → module|Interface version; a mismatch fails with `EPROTONOSUPPORT`. Anything before it fails with `EPROTO`|
|`NVDPCEC_IOC_DISPLAY` (`0xC0304E05`, `struct nvdpcec_display`, 48 bytes, align 8)|helper ↔ module|One CEC-capable display per call, every scan: PCI address, RM display id, DPCD `0x3000` and `0x0000`, whether it is an HDMI branch, the branch (or sink) OUI, ID, HW and SW revision (`ident`), and the RM-cached EDID by `edid_ptr` and `edid_len` (≤ `NVDPCEC_EDID_MAX`, 2048). Returns the adapter id, or 0 while the module waits|
|`NVDPCEC_IOC_SCAN_DONE` (`0xC0084E06`, `struct nvdpcec_scan_done`, 8 bytes)|helper ↔ module|End of a scan; displays not reported since the last one are missing. Returns `rescan_ms`, relative (the clocks differ): 0 for no request, else scan again within that many ms, while a display waits for its connector or a missing display's adapter awaits its unregister|
|`read()`|module → helper|32-byte requests: `ENABLE`, `MONITOR_ALL`, `LOG_ADDR_MASK`, `TRANSMIT`, `RELEASE` (5: the adapter is gone; `value` 1 means its display is still there, so leave the hardware idle)|
|`write()`|helper → module|32-byte events: `RX`, `TX_DONE`|

Ioctl numbers `0x02`–`0x04` are retired and not reused.

- **Validation:** `IOC_DISPLAY` fails with `EINVAL` unless `display_id` has
  exactly one bit set, `cec_cap` has `DP_CEC_TUNNELING_CAPABLE`, `edid_len`
  ≤ 2048 and `reserved0` is 0; an unreadable EDID pointer fails with
  `EFAULT`. `IOC_SCAN_DONE` fails with `EINVAL` unless `reserved` is 0.
- **Ids:** every registration gets a fresh id, including a re-registration
  for a late connector or changed capabilities. Requests are read in queue
  order, so `RELEASE` of the old id comes before any request for the new one;
  the id is invalid after its `RELEASE`.
- **Helper restart:** when the helper closes the device, pending transmits
  fail and its adapters are orphaned. They are removed after
  `NVDPCEC_ORPHAN_GRACE_MS` (5 s) unless a restarted helper reports the same
  (PCI address, display id), which keeps its id and gets the last
  `ENABLE`, `MONITOR_ALL` and `LOG_ADDR_MASK` replayed.

The sizes, offsets and ioctl numbers are pinned by assertions in `shim.c`,
the header and `shared/uapi.rs`, and by `tests/host/test_uapi.rs`. Any
change bumps the version.

## Sharing the AUX channel with NVIDIA's DisplayPort library

NVIDIA's DisplayPort library runs link training and IRQ_HPD handling on the
same AUX channel, so the module and the helper write only to the CEC
tunneling block, `0x3000`–`0x30FF`, and never to link, power-state or MST
registers; elsewhere they only read the receiver capabilities
(`0x0000`–`0x000E`), downstream port 0 (`0x0080`) and the sink or branch OUI
and ID (`0x0400` or `0x0500`, 12 bytes). Each AUX
transaction is a single `NV0073_CTRL_CMD_DP_AUXCH_CTRL` call of at most 16
bytes, and nothing is held between transactions, so the library's own AUX
traffic interleaves freely. They never clear interrupt bits the library
consumes: instead of the sink's `DEVICE_SERVICE_IRQ_VECTOR(_ESI*)` they use
the tunneling block's own `DP_CEC_TUNNELING_IRQ_FLAGS` (`0x3004`), and they
subscribe to RM's `NV2080_NOTIFIERS_DP_IRQ` and `NV2080_NOTIFIERS_HOTPLUG`,
which are broadcast, rather than using RM controls that consume them. Raw
AUX access is never exposed to userspace or other modules. RM structure
layouts come from the headers of each NVIDIA driver branch they are used
with, and kernel GPU access refuses branches it has not been checked
against. The hard rules behind this
are in [`AGENTS.md`](../AGENTS.md#hard-rules).

## Layout

|Path|Contents|
|---|---|
|`shared/`|The engine and everything both binaries use ([above](#the-shared-engine))|
|`kmod/`|Kernel module (`Dual MIT/GPL`): `nvidia_dp_cec.rs` (crate root, GPU access choice), `kernel_gpu.rs`, `userspace_gpu.rs`, `registry.rs`, `wq.rs` (workqueue), `shim.rs`, `rm/` (in-kernel RM ABI and `KernelRm`), `logic/` (host-tested module-only logic: `gpu_access.rs`, `ctl.rs`, `discover.rs`, `registry.rs`), `shim.c`, `shim.h`, `Kbuild`, `Makefile`|
|`helper/`|The helper crate ([above](#the-helper)), plus `version.rs` (driver version parsing) and `host.rs` (clock and stderr logging)|
|`include/uapi/`|The module ↔ helper interface, version 2|
|`tests/host/`|The host test crate|
|`packaging/`|`PKGBUILD`, `lib/`, `arch/`, `steamos/` and the shared units ([packaging](#packaging))|
|`tools/`|`kernel-rustc.sh` (the kernel's exact rustc), `nvaux-probe.py` (read-only RM/AUX check in Python, no build needed)|
|`Cargo.toml`, `Cargo.lock`|Workspace of `helper` and `tests/host`; `panic = "abort"`; lints `unreachable_pub`, `rust_2018_idioms`, `unsafe_op_in_unsafe_fn`|
|`docs/`|`install.md`, this file, `planning/` (the tracker), `reports/` (designs and reviews)|

## Building

```bash
make                  # helper: build/nvidia-dp-cec-helper
make static           # the same, statically linked (musl)
make test             # host tests
make -C kmod W=1      # module: kmod/nvidia-dp-cec.ko for the running kernel
make clean            # build/ and target/
make -C kmod clean
```

The top-level `make` targets run cargo only (`CARGO` and `CARGO_TARGET_DIR`
are honoured); the module's C shim is built by kbuild.

### The helper

`make` runs `cargo build --release --locked --offline -p
nvidia-dp-cec-helper` and copies the binary to `build/`. It needs the
toolchain in the README's [requirements](../README.md#requirements) (the
crate's `rust-version`) and no network: there are no dependencies.
`make static` builds for `$(uname -m)-unknown-linux-musl`, which links
statically by default; it needs the musl target (Arch: `rust-musl`; rustup:
`rustup target add "$(uname -m)-unknown-linux-musl"`). The static binary
copies to any distribution as a single file. SteamOS gets it; Arch's package
uses the dynamic one (glibc and `libgcc_s`).

### The module

```bash
make -C kmod [KDIR=/lib/modules/<release>/build] [W=1] [RUSTC=/path/to/rustc]
```

`KDIR` defaults to the running kernel's headers. They must come from a 6.17
or newer kernel built with `CONFIG_RUST=y` and include its Rust metadata:
`$KDIR/rust/` must contain `.rmeta` files. SteamOS's and CachyOS's header
packages do, and so do Ubuntu's (26.04) with `linux-lib-rust-<release>`
installed. Clang-built kernels (`CONFIG_CC_IS_CLANG=y`) get `LLVM=1`
automatically. The module uses only the kernel's own crates (`kernel`,
`pin_init`, `ffi`).

A kernel's Rust metadata loads only with the identical rustc build that built
the kernel (`CONFIG_RUSTC_VERSION_TEXT`), down to the distribution's version
suffix; another release, or the same release from rustup, fails. The
Makefile runs `tools/kernel-rustc.sh KDIR` to find it:

- the system `rustc`, or a versioned `rustc-X.Y` of the kernel's release
  (Ubuntu's `rustc-1.93`), when it reports exactly that version;
- otherwise it fetches the kernel's toolchain into
  `${XDG_CACHE_HOME:-~/.cache}/nvidia-dp-cec/toolchains/`, with the LLVM
  library of the kernel's `CONFIG_RUSTC_LLVM_VERSION` when the system has a
  different one, and installs nothing system-wide:
  - kernels built with Arch Linux's rust package (Arch, CachyOS, SteamOS):
    the matching `rust` and `llvm-libs` packages from pacman's cache or
    archive.archlinux.org (needs `curl`, `zstd`, `tar`), signatures checked
    against pacman's keyring;
  - kernels built with Fedora's rust package (Fedora, Bazzite): `rust` and
    `llvm-libs` from Fedora's Koji (needs `curl` and `bsdtar`, or `cpio` and
    `zstd`), RPM signatures checked with `gpgv` against the release's key;
  - kernels where apt offers `rustc-X.Y` of the kernel's release (Ubuntu):
    `rustc-X.Y`, `libstd-rust-X.Y` and `libllvmN` with `apt-get download`,
    checked against apt's signed lists, no root needed.

  Without `gpg` or the keyring (building for SteamOS on another
  distribution, say), or for a signing key missing from the keyring or not
  trusted, the check only warns: archived packages can be signed by retired
  keys. A key that expired after signing passes with a note. A bad
  signature, a revoked key, or a key already expired when it signed stops the
  build.
- Each run deletes the toolchains no kernel in `/usr/lib/modules` uses,
  except the two used last. DKMS builds with `XDG_CACHE_HOME=/var/cache`.
- On any other kernel it stops; pass the matching rustc with `RUSTC=`.

Every change builds warning-free with `W=1` against two kernels: the
running CachyOS kernel (clang, so `LLVM=1`) and SteamOS's (GCC). For SteamOS,
which has no headers in `/usr/lib/modules`, point `KDIR` at Valve's
`linux-neptune-*-headers` package for that kernel, extracted on the build
machine; any other kernel works the same way.

### Loading by hand

`insmod` doesn't load dependencies: load what `modinfo -F depends
kmod/nvidia-dp-cec.ko` lists with `modprobe` first, and the NVIDIA driver
(`nvidia`, `nvidia-drm`) for kernel GPU access. With module signatures
enforced, sign the module first ([Secure Boot](install.md#secure-boot)).

```bash
sudo insmod kmod/nvidia-dp-cec.ko                  # gpu_access=kernel
sudo insmod kmod/nvidia-dp-cec.ko gpu_access=userspace
sudo ./build/nvidia-dp-cec-helper run              # userspace GPU access only
cec-ctl -d0 --playback                             # claim a logical address
cec-ctl -d0 --to 0 --give-device-power-status      # ask the TV
sudo rmmod nvidia_dp_cec
```

On SteamOS, cecd configures the device itself, following Steam's HDMI-CEC
settings.

### Helper commands

All need root.

|Command|Purpose|
|---|---|
|`probe`|The default. List connected DisplayPort displays and whether their adapter supports CEC tunneling, with EDID manufacturer and physical address. Read-only|
|`run`|Service for userspace GPU access: report CEC-capable displays to the module and relay CEC traffic until SIGTERM|
|`bench [MS [S]]`|CPU cost of polling the adapter: one 1-byte read of `0x3004` per `MS` milliseconds for `S` seconds. Read-only|
|`test-tx`|Debug: ask the TV for its power status through the first CEC-capable adapter, then restore the adapter's tunneling control and logical-address mask|

`-v` turns on debug logging (tunneling on/off, logical-address mask, TX and
RX hex dumps, TX results), `-h` prints usage. Exit status:

|Status|Meaning|
|---|---|
|0|Success; `run`: stopped by SIGTERM or SIGINT|
|1|Failure while running: `run` lost the control device or `poll()` failed (`/dev/nvidia-dp-cec: POLLERR/POLLHUP`, `/dev/nvidiactl: POLLERR/POLLHUP`); `test-tx`: the TV didn't answer|
|2|Can't start, or bad usage: not root, no NVIDIA driver, `no usable NVIDIA GPU with a display`, no control device (`… (is nvidia-dp-cec.ko loaded?)`), `module rejected interface version 2`; `bench`, `test-tx`: `no CEC-capable adapter found`|

System errors carry Rust's ` (os error N)` suffix; AUX errors print the
`strerror` text.

## Tests

```bash
make test
```

`RUSTFLAGS=-Dwarnings cargo test --workspace --locked --offline`, no GPU
needed. `tests/host/` is the one test crate; it includes `shared/`,
`kmod/logic/`, `helper/src/version.rs` and `helper/src/cmd.rs` by
`#[path]`, and the fakes live only there: `fake.rs` (a DPCD that enforces
rule 1 and the 16-byte limit), `fake_rm.rs` (RM that panics on a second
call within one transaction), `fake_port.rs`, `fake_registrar.rs`. The
`test_*.rs` files cover the AUX layer, the tunneling registers, EDID, pump
timing, the scan cache, GPU attach, the `gpu_access` parameter, the
control-device protocol, the uapi layout, RM discovery (`test_rm_gpu.rs`),
whole engine runs (`test_engine.rs`), the registry's connector wait,
replug, orphan and replay sequences (`test_registry.rs`), the helper's
`probe` and `test-tx` against `FakeRm` (`test_cmd.rs`), and driver version
parsing.

Also:

- `python3 tools/nvaux-probe.py --help` must run anywhere.
- `shellcheck -x packaging/lib/*.sh packaging/nvidia-dp-cec-check
  packaging/steamos/*.sh packaging/PKGBUILD tools/kernel-rustc.sh` and
  `shellcheck -s bash packaging/arch/*.install`, from the repository root.
- In `packaging/`, `makepkg -f` (its `check()` runs `make test`) and
  `namcap` on the result.
- `packaging/steamos/install.sh --dry-run` builds the SteamOS package and
  changes nothing.
- On hardware: `cec-ctl`, `cec-compliance` and, on SteamOS, cecd.

## Packaging

One pipeline: `packaging/PKGBUILD` is the single build and install recipe.
All install logic lives in scripts the packages ship; pacman hooks and
scriptlets call them on Arch, and `packaging/steamos/install.sh` calls the
same files on SteamOS. `packaging/steamos/` keeps only what SteamOS forces:
fetching Valve's headers, running the PKGBUILD in a container against them,
unpacking the result into the persistent locations, and an insmod load unit
instead of `modules-load.d`/`modprobe.d`, which SteamOS doesn't keep.

**`packaging/lib/`** (installed to `@LIBDIR@`: `/usr/lib/nvidia-dp-cec` on
Arch, `/home/.nvidia-dp-cec/lib` on SteamOS):

|Script|Contents|
|---|---|
|`common.sh`|Output and dry run, privileged file operations, session users, `user_systemctl`, stopping and starting cecd and cec-audio-control, restarting WirePlumber|
|`gpu_access.sh`|`decide_gpu_access` (sets `GPU_ACCESS` and the reason), `modprobe_gpu_access` (the configured path), the signing abort (`signing_abort`) and the module signature checks|
|`swap.sh`|`unload`, `reload`, `reload-if-changed`, `start-cecd`, with `--dry-run`: stops the helper, cecd and cec-audio-control, swaps the module, starts them again. `reload-if-changed` swaps only a loaded module whose srcversion or `gpu_access` differs from the installed and configured one; otherwise it restarts a helper whose binary was replaced|
|`volume.sh`|`start USER`, `stop`, `disable-all`: the WirePlumber drop-in's lifecycle|

**`PKGBUILD` layouts.** One `prepare()` (`git archive HEAD`), one `check()`
(`make test`), one version (`r<count>.<hash>`):

- `NVDPCEC_LAYOUT=arch` (the default): `nvidia-dp-cec-dkms` and
  `nvidia-dp-cec-helper`. `build()` runs the Secure Boot abort for every
  installed Rust kernel, then `make`. `makedepends=(git rust)`; the helper
  depends on `glibc`, `libgcc` (`libgcc_s.so.1`; Arch split it out of
  `gcc-libs`) and the exact `nvidia-dp-cec-dkms` version.
- `NVDPCEC_LAYOUT=steamos`: one package, `nvidia-dp-cec-steamos`, for
  `NVDPCEC_KDIR`/`NVDPCEC_KVER`. `build()` runs `make -C kmod`, signs with
  `sign-file` when `NVDPCEC_SIGN_KEY`/`NVDPCEC_SIGN_CERT` are set, checks the
  vermagic against `NVDPCEC_KVER`, and runs `make static`; `makedepends`
  adds `rust-musl`. `package()` writes absolute SteamOS paths, so unpacking
  onto `/` is the whole install. The Secure Boot abort runs on the host
  instead, because the container can't see the EFI variables (`SecureBoot`,
  `MokListRT`).

|What|Arch|SteamOS|
|---|---|---|
|Module|DKMS source in `/usr/src/nvidia-dp-cec-<version>/` (`kmod/`, `shared/`, `include/`, `tools/kernel-rustc.sh`, `arch/dkms.conf`)|`/home/.nvidia-dp-cec/modules/<release>/nvidia-dp-cec.ko`|
|Helper|`/usr/bin/nvidia-dp-cec-helper` (dynamic)|`/home/.nvidia-dp-cec/bin/nvidia-dp-cec-helper` (static)|
|Helper unit (`nvidia-dp-cec-helper.service`)|`/usr/lib/systemd/system/`, started by `arch/90-nvidia-dp-cec-helper.rules`|`/etc/systemd/system/`, with `ProtectHome=tmpfs` and `BindReadOnlyPaths=/home/.nvidia-dp-cec`|
|Volume (`nvidia-dp-cec-volume@.service`, `90-nvidia-dp-cec-volume.conf`)|`/usr/lib/systemd/system/`, `/usr/share/nvidia-dp-cec/`|`/etc/systemd/system/`, `/home/.nvidia-dp-cec/share/`|
|Load at boot, GPU access path|`modules-load.d`; `modprobe.d` `gpu_access=userspace` from the helper package|`steamos/nvidia-dp-cec-load.service` (`insmod … gpu_access=${GPU_ACCESS}`, dependencies filled in from `modinfo`) with `/home/.nvidia-dp-cec/gpu_access.env` (`GPU_ACCESS=kernel\|userspace`)|
|GPU access decision|`nvidia-dp-cec-check` from `arch/90-nvidia-dp-cec-check.hook`; the user installs the helper package|`install.sh` (`--gpu-access` overrides) → `gpu_access.env`|
|Secure Boot abort|`PKGBUILD` `build()`|`install.sh`|
|In-place swap|`arch/95-nvidia-dp-cec-swap.hook` → `swap.sh reload-if-changed`|`install.sh` → `swap.sh unload` … `swap.sh reload`|
|Volume drop-in on removal|`arch/nvidia-dp-cec-dkms.install` `pre_remove` → `volume.sh disable-all`|`uninstall.sh` → `volume.sh disable-all`|

`steamos/install.sh` fetches the headers, sources `lib/gpu_access.sh` for
the Secure Boot abort, builds the image (`steamos/Containerfile`: Arch Linux
with `base-devel git rust rust-musl`), runs `makepkg` in it rootless
(`--userns=keep-id`, the checkout read-only), unpacks the package into a
staging directory and decides the GPU access path from the staged module;
`--dry-run` stops there. It then unloads with the staged `swap.sh`, copies
the staged `/home/.nvidia-dp-cec` tree and units into place, writes
`gpu_access.env`,
keeps the module of this kernel and one previous one, enables the units
(the helper's only for userspace GPU access), and runs `swap.sh reload`.
`steamos/uninstall.sh` undoes it.

The Arch package is not on the AUR, so there is no `.SRCINFO`; its version
follows `HEAD`.

## Further reading

- [`planning/implementation-tracker.md`](planning/implementation-tracker.md):
  findings (F*), decisions (D*), milestones and open items, with evidence.
- [`reports/oo-design-76859d7.md`](reports/oo-design-76859d7.md): the design
  of the shared engine, uapi v2, the packaging pipeline and the path names
  (D23–D26).
- [`reports/review-75bd5f9.md`](reports/review-75bd5f9.md): the review whose
  follow-ups the tracker lists.
- [`AGENTS.md`](../AGENTS.md): the rules for AI agents, including the hard
  rules.
