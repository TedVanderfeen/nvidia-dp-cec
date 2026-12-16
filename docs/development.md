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
open or closed, does not. Its AUX access is RM's
`NV0073_CTRL_CMD_DP_AUXCH_CTRL` control, which root can call from userspace
through `/dev/nvidiactl`. So `/dev/cecN` never appears on NVIDIA GPUs.

### The two parts

|Part|Job|
|---|---|
|`nvidia-dp-cec.ko` (`kmod/nvidia-dp-cec.c`, one C file)|Registers a `cec_adapter` with `drivers/media/cec` for each adapter the daemon adds, under an auxiliary-bus parent below the GPU; passes the CEC framework's requests to the daemon and the daemon's received messages and transmit results back, through `/dev/nvidia-dp-cec`; keeps a closed daemon's adapters for 10 s and hands them to a restarted daemon|
|`nvidia-dp-cecd` (`daemon/`, Rust, plus `shared/`)|All RM access through `/dev/nvidiactl`; GPU and display discovery; the CEC tunneling registers (scan, pump, transmit, receive, re-arm); display registration: DRM connector lookup through sysfs, name, physical address from the EDID, the connector wait and the unregister delay|

Who does the CEC protocol:

- `drivers/media/cec` claims logical addresses, answers core messages such
  as `<Give Physical Address>`, and provides `/dev/cecN`.
- The adapter's firmware does the bit timing on the HDMI CEC line and
  retransmits up to the retry count the daemon writes to
  `DP_CEC_TX_MESSAGE_INFO` (`0x3003`, at most 5); a failed transmit reaches
  `drivers/media/cec` as `CEC_TX_STATUS_MAX_RETRIES`.
- As `drm_dp_cec.c` does for other drivers, the daemon writes outgoing
  messages to `DP_CEC_TX_MESSAGE_BUFFER` (`0x3020`) and reads incoming ones
  from `DP_CEC_RX_MESSAGE_BUFFER` (`0x3010`), each AUX transaction one
  `NV0073_CTRL_CMD_DP_AUXCH_CTRL` call.

Userspace sees an ordinary CEC device, so SteamOS's cecd, `cec-ctl`,
`cec-compliance` and libcec need no changes.

### Why this split

The project went through two shapes before this one (history and
evidence: the [tracker](planning/implementation-tracker.md), D7, D18, D23,
D27):

- A C module and a C helper (M1–M3) worked (F31), but the C helper and the
  later Rust module duplicated the AUX, tunneling and scan logic.
- We then built a Rust kernel module that called RM itself through
  `nvidia_get_rm_ops()` (D18), with the helper kept for the closed driver.
  It worked on the test rig, but it needed Linux 6.17 with Rust support, the
  exact rustc that built the kernel and the kernel's Rust metadata, which
  ruled out Debian 13's and Ubuntu 24.04's kernels and Fedora's headers
  (design §2.4); it had to allowlist NVIDIA branches,
  because nothing checks the layout of the in-kernel RM ops table or of the
  top-level RM structures on that path, and refuse
  kCFI kernels; and a panic in it was a kernel bug. The two GPU access
  paths also needed an install-time decision and two packages.
- So we retired it (tag `rust-kmod-final`) and moved everything that needs
  RM into the daemon, which runs the same RM calls through the ioctl path,
  where nvidia.ko checks the top-level structures and fences the calls at
  suspend ([Suspend](#suspend)).

What stayed in the kernel is the registration of `/dev/cecN`. Linux has no
uinput-style API for CEC: nothing outside the kernel can create a device in
the `cec` subsystem directly. The one indirect route is to pose as a serial
CEC dongle: a root process attaches the in-tree `rainshadow-cec` or
`pulse8-cec` driver to a pseudo-terminal through `serport`, as `inputattach`
does. That loses `CEC_CAP_CONNECTOR_INFO`, allows one logical address,
leaves the physical address to userspace (`CEC_CAP_PHYS_ADDR`) and needs
those drivers in the distribution kernel. A prototype of that route is being
evaluated.

The module is plain C so that every distribution kernel from 5.11 builds it
with its own compiler. Registration policy (connector wait, unregister
delay, names) moved to the daemon, so it exists once and is
host-tested; the DRM connector lookup moved with it, through sysfs, to keep
DRM internals out of the module (D30).

### The kernel module

`kmod/nvidia-dp-cec.c` references no NVIDIA symbols; `modinfo` shows
`depends: cec` and `alias: auxiliary:nvidia_dp_cec.cec`.

- **Control device:** `/dev/nvidia-dp-cec`, a miscdevice, mode 0600, one
  opener at a time (`EBUSY`), a stream (`stream_open()`).
- **Adapters:** `cec_allocate_adapter()` with `CEC_CAP_DEFAULTS |
  CEC_CAP_NEEDS_HPD` as `drm_dp_cec_attach()` sets them, plus
  `CEC_CAP_MONITOR_ALL` when the adapter supports snooping, `CEC_MAX_LOG_ADDRS`
  logical addresses when it supports several (else 1), and
  `CEC_CAP_CONNECTOR_INFO` with `cec_s_conn_info()` when the daemon found the
  DRM connector. `cec_s_phys_addr()` on the daemon's request.
- **Parent device:** each adapter's parent is an auxiliary device
  `nvidia_dp_cec.cec.N` under the GPU's PCI device
  (`pci_get_domain_bus_and_slot()`), bound to the module's own auxiliary
  driver. `cec_register_adapter()` takes the owner from the parent's driver,
  so an open `/dev/cecN` pins this module and never nvidia.ko (F21). The
  parent is made with `auxiliary_device_init()` + `auxiliary_device_add()`
  on every kernel (D33), with the release callback in the module; the IDA id
  is freed there.
- **CEC callbacks:** `adap_enable`, `adap_monitor_all_enable`,
  `adap_log_addr` and `adap_transmit` record the value and queue a request
  record (64 at most) for the daemon's `read()`; with no daemon attached the
  enabling calls fail with `ENODEV` and the disabling ones succeed, and a
  full queue gives `EBUSY`. `adap_status` prints the daemon's status text
  (the adapter chip's OUI, ID, HW and FW revision, DPCD revision, CEC
  capabilities), the adapter's key and whether it is orphaned, in
  `/sys/kernel/debug/cec/cecN/status`. `adap_free` frees the adapter's state,
  because `drivers/media/cec` before 5.19 calls ops after
  `cec_unregister_adapter()`.
- **Orphan grace:** when the daemon closes the device, a pending transmit
  fails, the queue empties and every adapter becomes orphaned. Delayed work
  on the module's own ordered workqueue unregisters every adapter still
  orphaned `NVDPCEC_ORPHAN_GRACE_MS` (10 s) later, longer than the daemon
  unit's `RestartSec=5` plus start-up (D32). A restarted daemon that adds an
  orphan's key with the same facts takes it over (below).
- **Unload:** `misc_deregister()` first (an open control device pins the
  module, so no daemon is attached by then), cancel the orphan work,
  unregister every adapter and remove its parent, wait until every parent
  release and `adap_free` has run (they are module text;
  `CONFIG_DEBUG_KOBJECT_RELEASE` delays them), then
  `auxiliary_driver_unregister()` and `ida_destroy()`.

The kernel APIs it uses, by first release
([design §2.2](reports/userspace-only-option.md#22-every-kernel-api-the-module-needs-by-first-release)):

|API|Used for|First release|
|---|---|---|
|`auxiliary_device_init`/`_add`/`_delete`/`_uninit`, `auxiliary_driver_register`|the adapters' parent device|5.11|
|`CEC_CAP_CONNECTOR_INFO`, `cec_s_conn_info`, `CEC_CONNECTOR_TYPE_DRM`|connector info, which cecd needs (F9)|5.5|
|`stream_open`|the control device|5.1|
|`cec_allocate_adapter`, `cec_register_adapter`, `cec_unregister_adapter`, `cec_delete_adapter`, `cec_s_phys_addr`, `cec_received_msg`, `cec_transmit_attempt_done`, `CEC_CAP_NEEDS_HPD`, `adap_status`; `misc_register`, `poll_wait`, delayed work, `ida_alloc`/`ida_free`, `pci_get_domain_bus_and_slot`|the adapters, the control device, the orphan grace|4.19 or older|

So the module needs Linux 5.11, `CONFIG_CEC_CORE` and `CONFIG_AUXILIARY_BUS`
(a hidden option that drivers such as `MLX5_CORE` and `ICE` select). The DRM
connector's `connector_id` sysfs attribute, which the daemon reads, appeared
in 6.5.

### Interface alpha 0.3

`include/uapi/nvidia-dp-cec.h` defines the control device, mirrored in
`shared/uapi.rs`. `NVDPCEC_UAPI_VERSION` is `(major << 16) | minor`, now 0.3.
While the major is 0 the interface is pre-release and `HELLO` requires an
exact match; from 1.0 on, the same major is compatible and a higher minor
only adds things (D37). The module logs
`daemon attached (interface 0.3)` or `daemon speaks interface X.Y, module
speaks 0.3`.

|Call|Direction|Purpose|
|---|---|---|
|`NVDPCEC_IOC_HELLO` (`0x40044E01`, `struct nvdpcec_hello`, 4 bytes)|daemon → module|The interface version; another one fails with `EPROTONOSUPPORT`, any other call before it with `EPROTO`|
|`NVDPCEC_IOC_ADD_ADAPTER` (`0xC1004E07`, `struct nvdpcec_adapter_add`, 256 bytes)|daemon ↔ module|Register an adapter: `key` (`"0000:01:00.0/dp-0x00000200"`: PCI address and RM display id), `name`, `status` text, `caps` (`NVDPCEC_CAP_SNOOPING`, `NVDPCEC_CAP_MULTIPLE_LA`), `flags`, DRM card and connector id, the GPU's PCI address. Returns the adapter's `id`, never reused while the module is loaded|
|`NVDPCEC_IOC_REMOVE_ADAPTER` (`0x40044E08`, `struct nvdpcec_adapter_ref`, 4 bytes)|daemon → module|Unregister an adapter|
|`NVDPCEC_IOC_SET_PHYS_ADDR` (`0x40084E09`, `struct nvdpcec_phys_addr`, 8 bytes)|daemon → module|The physical address, `0xffff` while the display is gone|
|`read()`|module → daemon|32-byte `struct nvdpcec_request` records: `ENABLE` (1), `MONITOR_ALL` (2), `LOG_ADDR_MASK` (3, broadcast bit always set), `TRANSMIT` (4: attempts, length, message)|
|`write()`|daemon → module|32-byte `struct nvdpcec_event` records: `RX` (1: a received message), `TX_DONE` (2: `NVDPCEC_TX_OK`, `NVDPCEC_TX_NACK`; anything else is an error). Every `TRANSMIT` gets exactly one `TX_DONE`|

`ADD_ADAPTER` by key:

|Existing adapter with this key|Outcome|
|---|---|
|none|a new adapter with a new id|
|attached|`EEXIST`|
|orphaned, with equal `caps`, `flags`, DRM card, connector id and PCI address|**re-attach:** same id, same `/dev/cecN`, the new status text, then `ENABLE`, `MONITOR_ALL` and `LOG_ADDR_MASK` with `drivers/media/cec`'s last values|
|orphaned, anything else differs|the old adapter is unregistered and a new one registered, without replay|

With `NVDPCEC_ADD_REATTACH_ONLY` in `flags`, only the re-attach happens
(the bit itself is not compared), and every other case fails with `ENOENT`
and changes nothing (D36). A restarted daemon uses it for a display whose
DRM connector it can't find yet: without it, the daemon's 10 s connector
wait would outlast the module's 10 s grace, and the display would come back
as a new `/dev/cecN`.

Other errors: `EINVAL` for an empty key or an unknown `flags` bit, `ENODEV`
when no PCI device has the address or the parent can't bind, `ENOENT` for an
unknown id, `ENOTTY` for an unknown command; `read()` and `write()` take
whole records only (`EINVAL`), and a non-blocking `read()` of an empty queue
gives `EAGAIN`. `poll()` signals `EPOLLIN` while a request is queued. A
record for an unknown id is skipped.

Ioctl numbers `0x02`–`0x06` are retired and not reused. The sizes, offsets
and ioctl numbers are pinned by `_Static_assert` in the header and the
module, by `shared/uapi.rs`, and by `tests/host/test_uapi.rs`, which
compares them with `tests/host/uapi_offsets.c` compiled against the header.
Any change bumps the version.

### The daemon

`daemon/` is a cargo crate, `nvidia-dp-cecd`: stable Rust (1.82 or
newer, its `rust-version`), edition 2021, no dependencies. It needs root,
because `NV0073_CTRL_CMD_DP_AUXCH_CTRL` is a privileged RM control.

|File|Contents|
|---|---|
|`main.rs`|The command line ([below](#daemon-commands)); `#![deny(dead_code)]` over the whole crate, `shared/` included|
|`run.rs`|The service loop: `poll()` on the control device and the RM event fd, the module's requests, RM events, resume detection, the engine runs, the stop|
|`nvctl.rs`|`/dev/nvidiactl` and `/dev/nvidiaN`, `IoctlRm` (`NV_ESC_RM_ALLOC`, `NV_ESC_RM_CONTROL`, `NV_ESC_RM_FREE`), the ioctl-only RM ABI, RM events on a file descriptor (`NV_ESC_ALLOC_OS_EVENT`, `NV01_EVENT_OS_EVENT`) and which GPU each one is for; the wait for the device nodes; refuses drivers older than 535|
|`ctl_dev.rs`|The `/dev/nvidia-dp-cec` client `CtlDevice`, and `CtlRegistrar`, the registry's `Registrar` over it|
|`registry.rs`|`DisplayRegistry`: when to register, re-register and unregister each display's adapter|
|`discover.rs`|Names, physical address, the debugfs status text, the `ADD_ADAPTER` record, the connector-wait and unregister-delay rules and their constants|
|`drm.rs`|The DRM connector of a display through `/sys/class/drm`|
|`port.rs`|`DaemonPort`, the engine's `CecPort` over the registry, and the dispatch of the module's requests|
|`cmd.rs`|`probe` and `test-tx`, over any `RmClient`|
|`sys.rs`|The FFI `std` lacks (`ioctl`, `poll`, `sigaction`, `geteuid`, `getrusage`, `clock_gettime`), the crate's only `extern "C"` block, with layouts checked for glibc and musl; the `EINTR` rule|
|`host.rs`|Clock, sleep and stderr logging (`error: `, `warning: `, `debug: ` prefixes)|
|`version.rs`|The driver version from `/proc/driver/nvidia/version`|

**Start-up** (`run`): at boot the daemon can start before the NVIDIA driver
has created `/dev/nvidiactl` and `/dev/nvidiaN`. It retries a missing node
every 250 ms within one 30 s budget for all nodes, with one info line when it
starts waiting; any other open error fails at once, so that systemd's
restart re-resolves the unit's device rules. It then sets up the GPUs and
exits 2 if none has a display, before opening the control device, so
systemd's restarts don't churn `/dev/nvidia-dp-cec`. Then `HELLO`.

**Registration** (`registry.rs`, `discover.rs`): for each CEC-capable
display the engine reports, the daemon looks up the DRM connector whose
`edid` in `/sys/class/drm/cardN-*` equals RM's EDID byte for byte, on a card
whose `device` link is the GPU, and reads its `connector_id`. The adapter's
name comes from the connector (`NVIDIA DP-1`), the physical address from the
EDID's HDMI VSDB. `drivers/media/cec` fixes an adapter's name and
capabilities at allocation, so the connector must be known at registration:

- A new display waits up to 10 s for nvidia-drm to show its EDID, scanning
  every 500 ms, then registers without connector info and registers again
  once the connector appears. RM reports a replugged display about 0.6 s
  before nvidia-drm has read its EDID, and at boot the DRM card may still be
  probing its connectors.
- When the wait starts, the daemon first tries `ADD_ADAPTER` with
  `NVDPCEC_ADD_REATTACH_ONLY` and the connector-less facts, to take over an
  orphan a stopped daemon registered without connector info.
- It waits while the GPU has no DRM card, and registers at once without
  connector info on kernels without `connector_id` (before 6.5) or when
  several connectors have the EDID.
- It registers again when the CEC capabilities change, and unregisters the
  adapter of a display the scans have missed for the unregister delay
  (`run --unregister-delay`, 5 s by default;
  [install guide](install.md#keeping-devcecn-while-the-display-is-gone)).

**DP IRQ events:** each RM OS event carries the handle of the event object
it was posted for, and the daemon allocates one per GPU, so it polls only
the adapters of that GPU; an unknown handle polls every adapter. OS events
carry no display id (F16), so with several CEC displays on one GPU each IRQ
polls all of them.

**Stop:** on SIGTERM or SIGINT the daemon leaves every enabled adapter idle
(tunneling off, mask broadcast-only), closes the control device and exits 0;
the module keeps the adapters for the grace. Once a stop was requested, an
RM ioctl interrupted with `EINTR` is not retried, and every later one fails
at once (`sys::eintr_action`), so the stop never blocks on nvidia.ko's
suspend lock. Without a stop request `EINTR` is retried, which is the
freezer's case.

### Suspend

The module has no PM code, and the daemon needs no notifier. nvidia.ko takes
`nv_system_pm_lock` for read around every RM ioctl, `/dev/nvidiactl`
included, and for write around suspending and resuming the GPUs, through
both its kernel PM notifier (`NVreg_UseKernelSuspendNotifiers=1`) and
`nvidia-suspend.service`. An AUX call in flight finishes before the GPU
suspends; a later one waits, is interrupted by the freezer and retried after
thaw, against a resumed GPU. On the test rig a suspend logged no AUX errors
at entry (F85), where the retired in-kernel path, which took no such lock,
had logged 46 (F79).

The daemon detects the resume itself: `CLOCK_MONOTONIC` stops during
suspend, `CLOCK_BOOTTIME` doesn't. When their difference has grown by at
least 1 s since the last wake (`sys::RESUME_GAP_MS`), it logs
`system resumed (slept N s)`, and the engine rescans, forgets its scan
caches and polls at once (`Signals::resume`, `Pump::on_resume`). The
adapter loses its CEC state while unpowered; the next poll re-arms it.

### The shared engine

`shared/` is one tree of `core`-only Rust that the daemon and the host tests
include as source (`#[path = "../../shared/mod.rs"] mod shared;`):

|File|Contents|
|---|---|
|`dpcd.rs`|The DPCD addresses and bits (names as in `drm_dp.h`) and `writable()`, the rule-1 window|
|`aux.rs`|Chunked AUX (≤16 bytes per transaction) over the `AuxBackend` trait. Per chunk, when the sink replies DEFER or RM returns `NV_ERR_TIMEOUT(_RETRY)`, it retries 16 times, 500 µs apart; a reply TIMEOUT ends the transfer at the third unless the sink replied DEFER first in that chunk; a NACK ends it at once. When RM returns a retry hint with any failing status, it waits the hint, at most 50 ms, up to 3 times per transfer. A failed transfer carries the first and last RM status or reply type, the attempts, the RM hints and the time slept|
|`tunnel.rs`|The tunneling registers: enable, monitor-all, logical-address mask, transmit, receive, the block read of `0x3001`–`0x300F`, re-arm (rewrite the tunneling control `0x3001` and the mask `0x300E` when the adapter reset them), idle (tunneling off, mask broadcast-only), and the capability probe|
|`edid.rs`|Physical address and manufacturer from the EDID|
|`pump.rs`|Timing: 20 ms polling only while a transmit is pending or IRQ events are missing, a 1 s safety poll that also checks the tunneling control and mask, a 5 s rescan, a 2 s transmit timeout, the per-GPU IRQ filter and coalescing, the resume reset|
|`scan.rs`|The per-GPU display cache: `0x3000` read first, no AUX to known displays, re-probe on an EDID change and when a dropped display is listed again|
|`attach.rs`|Which of the GPUs RM lists (`NV0000_CTRL_CMD_GPU_GET_ATTACHED_IDS`) to set up, each tried once, and what to log while none has a display|
|`uapi.rs`|The Rust mirror of `include/uapi/nvidia-dp-cec.h`|
|`host.rs`|`Clock`, `Host` (logging), `PciAddr`|
|`rm/`|`RmCall`, `RmClient`, the RM ABI (`abi.rs`), `Gpu` (object tree, display discovery, EDID, `GpuAux`, event handles), `Session` (the client and its GPUs)|
|`engine.rs`|`Engine`: one run of scan, pump and adapter I/O; `adapter_request`/`adapter_release` for the CEC side; `Signals`, the inputs from the event loop|

The engine reports raw facts to a `CecPort`: each CEC-capable display it
sees, the end of each scan, received messages and transmit results. It makes
no registration decisions and knows no adapter names, so its log lines name
the GPU and display ([troubleshooting](install.md#troubleshooting)). The
first failed poll of a run logs at debug; a second in a row warns once with
both failures' AUX details.

Traits exist only where there are two real implementations, the real one
and a test fake:

|Trait|Implementations|
|---|---|
|`RmCall`, `RmClient: RmCall`|`IoctlRm` (`daemon/src/nvctl.rs`), `FakeRm`|
|`AuxBackend`|`GpuAux`, the DPCD fake|
|`Clock`, `Host`|daemon, test|
|`CecPort`|`DaemonPort` (`daemon/src/port.rs`), `FakePort`|
|`Registrar`|`CtlRegistrar` (`daemon/src/ctl_dev.rs`), `FakeRegistrar`|

Shared code is generic, not `dyn`: the daemon instantiates the engine once.

`shared/` keeps the rules it had while the Rust kernel module compiled it,
for one release, so that a kernel path could come back from
`rust-kmod-final` (D31):

- `core` only: no `std`, `alloc` or `kernel::`. Items are `pub(crate)`.
  Modules refer to each other through `super::`, never `crate::`, so they
  compile under any crate root. No file is named after a built-in crate
  (`core.rs`, `alloc.rs`, `std.rs`, `kernel.rs`, `test.rs`).
- Nothing newer than rustc 1.78, the kernel's minimum for 6.17 (the
  `rust-version` of `tests/host`): no inline `const` blocks, `&raw` or
  `unsafe extern`.
- The daemon build is the dead-code check: an item the daemon doesn't use
  fails `make`.
- Large types (`Engine` about 15 KiB, `Session` about 3 KiB) are built in
  place with `init_at` into a `Box::new_uninit`, never on the stack.
- No panics in normal paths: slices are bounded and indexes checked with
  `get`. Every `unsafe` has a `// SAFETY:` comment.

### MST

CEC over DisplayPort MST hubs is not supported. The DisplayPort standard
defines no way to carry CEC interrupts through an MST branch
(`drm_dp_cec.c`), and amdgpu, i915 and nouveau register CEC adapters only on
SST connectors. The scan probes only the display ids RM reports in
`GET_SUPPORTED`. Displays behind an MST hub should get other, dynamic ids,
so the scan would read DPCD `0x3000` only on the hub itself; no hub has been
tested.

## Sharing the AUX channel with NVIDIA's DisplayPort library

NVIDIA's DisplayPort library runs link training and IRQ_HPD handling on the
same AUX channel, so the daemon writes only to the CEC tunneling block,
`0x3000`–`0x30FF`, and never to link, power-state or MST registers;
elsewhere it only reads the receiver capabilities (`0x0000`–`0x000E`),
downstream port 0 (`0x0080`) and the sink or branch OUI and ID (`0x0400` or
`0x0500`, 12 bytes). Each AUX transaction is a single
`NV0073_CTRL_CMD_DP_AUXCH_CTRL` call of at most 16 bytes, and nothing is held
between transactions, so the library's own AUX traffic interleaves freely.
It never clears interrupt bits the library consumes: instead of the sink's
`DEVICE_SERVICE_IRQ_VECTOR(_ESI*)` it uses the tunneling block's own
`DP_CEC_TUNNELING_IRQ_FLAGS` (`0x3004`), and it subscribes to RM's
`NV2080_NOTIFIERS_DP_IRQ` and `NV2080_NOTIFIERS_HOTPLUG`, which are
broadcast, rather than using RM controls that consume them. Raw AUX access
is never exposed to other programs. RM structure layouts come from the
headers of each NVIDIA driver branch they are used with. The hard rules
behind this are in [`AGENTS.md`](../AGENTS.md#hard-rules).

## Layout

|Path|Contents|
|---|---|
|`kmod/`|The kernel module (`Dual MIT/GPL`): `nvidia-dp-cec.c`, `Makefile` (plain Kbuild)|
|`include/uapi/`|`nvidia-dp-cec.h`, the module ↔ daemon interface, alpha 0.3|
|`daemon/`|The daemon crate ([above](#the-daemon))|
|`shared/`|The engine and the RM, AUX and tunneling logic of the daemon ([above](#the-shared-engine))|
|`tests/host/`|The host test crate, with every fake|
|`tests/vm/`|The module's VM test (`make vmtest`) and the before/after test of the CEC core fix (`cec-monitor-all.sh`)|
|`packaging/`|`PKGBUILD` (Arch), `lib/` (install logic shared by Arch and SteamOS), `arch/`, `steamos/`, the shared units ([packaging](#packaging))|
|`tools/`|`nvaux-probe.py` (read-only RM/AUX check in Python, no build needed)|
|`Cargo.toml`, `Cargo.lock`|Workspace of `daemon` and `tests/host`; `panic = "abort"`; lints `unreachable_pub`, `rust_2018_idioms`, `unsafe_op_in_unsafe_fn`|
|`docs/`|`install.md`, this file, `planning/` (the tracker), `reports/` (designs, reviews and drafts)|

## Building

```bash
make                  # daemon: build/nvidia-dp-cecd
make static           # the same, statically linked (musl)
make test             # host tests
make -C kmod W=1      # module: kmod/nvidia-dp-cec.ko for the running kernel
make vmtest           # the module in VMs (tests/vm/README.md)
make clean            # build/ and target/
make -C kmod clean
```

### The daemon

`make` runs `cargo build --release --locked --offline -p
nvidia-dp-cecd` and copies the binary to `build/` (`CARGO` and
`CARGO_TARGET_DIR` are honoured). It needs Rust 1.82 or newer and no
network: there are no dependencies. `make static` builds for
`$(uname -m)-unknown-linux-musl`, which links statically by default; it
needs the musl target (Arch: `rust-musl`; rustup:
`rustup target add "$(uname -m)-unknown-linux-musl"`). The static binary
copies to any distribution as a single file. SteamOS gets it; Arch's package
uses the dynamic one (glibc and `libgcc_s`).

### The module

```bash
make -C kmod [KDIR=/lib/modules/<release>/build] [W=1] [C=1]
```

`KDIR` defaults to the running kernel's headers. Clang-built kernels
(`CONFIG_CC_IS_CLANG=y` in `$KDIR/.config`) get `LLVM=1` unless `LLVM` is
set. Other kbuild variables pass through.

Every change builds warning-free with `W=1` against the running CachyOS
kernel (clang, so `LLVM=1`) and SteamOS's (GCC). For SteamOS, which has no
headers in `/usr/lib/modules`, point `KDIR` at Valve's
`linux-neptune-*-headers` package for that kernel, extracted on the build
machine; any other kernel works the same way.

### Loading by hand

`insmod` doesn't load dependencies: load `cec` with `modprobe` first. With
module signatures enforced, sign the module first
([Secure Boot](install.md#secure-boot)).

```bash
sudo modprobe cec
sudo insmod kmod/nvidia-dp-cec.ko
sudo ./build/nvidia-dp-cecd run
cec-ctl -d0 --playback                             # claim a logical address
cec-ctl -d0 --to 0 --give-device-power-status      # ask the TV
sudo rmmod nvidia_dp_cec                           # after the daemon and every /dev/cecN user stopped
```

On SteamOS, cecd configures the device itself, following Steam's HDMI-CEC
settings.

### Daemon commands

All need root.

|Command|Purpose|
|---|---|
|`probe`|The default. List connected DisplayPort displays, whether their adapter supports CEC tunneling, their DRM connector (or why none was found), and the EDID's manufacturer and physical address. Read-only|
|`run [--unregister-delay SECONDS]`|The service: register a CEC adapter for each CEC-capable display and relay CEC traffic until SIGTERM. `SECONDS`: default 5, 0 at once, 1000 or more never|
|`bench [MS [S]]`|CPU cost of polling the adapter: one 1-byte read of `0x3004` per `MS` milliseconds for `S` seconds. Read-only|
|`test-tx`|Debug: ask the TV for its power status through the first CEC-capable adapter, then restore the adapter's tunneling control and logical-address mask|

`-v` turns on debug logging (tunneling and monitor-all on and off, the
logical-address mask, TX and RX hex dumps, TX results, DP IRQ events), `-h`
prints usage. Exit status:

|Status|Meaning|
|---|---|
|0|Success; `run`: stopped by SIGTERM or SIGINT, also during start-up (`stopped during start-up`)|
|1|Failure while running: `run` lost the control device or `poll()` failed (`/dev/nvidia-dp-cec: POLLERR/POLLHUP`, `/dev/nvidiactl: POLLERR/POLLHUP`); `test-tx`: the TV didn't answer|
|2|Can't start, or bad usage: not root, no NVIDIA driver or its nodes still missing after 30 s, a driver older than 535, `no usable NVIDIA GPU with a display`, no control device (`… (is nvidia-dp-cec.ko loaded?)`), `module rejected interface 0.3: …`; `bench`, `test-tx`: `no CEC-capable adapter found`|

System errors carry Rust's ` (os error N)` suffix; AUX errors print the
`strerror` text.

## Tests

```bash
make test
```

`RUSTFLAGS=-Dwarnings cargo test --workspace --locked --offline`, no GPU
needed. `tests/host/` is the one test crate. It includes `shared/` and the
daemon's `discover.rs`, `registry.rs`, `drm.rs`, `version.rs`, `cmd.rs`,
`sys.rs` and `nvctl.rs` by `#[path]`, and the fakes live only there:
`fake.rs` (a DPCD that enforces rule 1 and the 16-byte limit, and `Host`),
`fake_rm.rs` (RM that panics on a second call within one transaction),
`fake_port.rs`, `fake_registrar.rs`. The `test_*.rs` files cover the AUX
layer, the tunneling registers, DPCD, EDID, pump timing, the scan cache, GPU
attach, RM discovery (`test_rm_gpu.rs`), whole engine runs
(`test_engine.rs`), the registry's connector wait, re-attach, replug and
unregister sequences (`test_registry.rs`, `test_discover.rs`), the sysfs
connector lookup on temporary trees (`test_drm.rs`), the uapi layout against
the C header (`test_uapi.rs`; `build.rs` compiles `uapi_offsets.c` with
`cc`), the RM event and node-wait logic (`test_nvctl.rs`), the `EINTR` and
resume rules (`test_sys.rs`), `probe` and `test-tx` against `FakeRm`
(`test_cmd.rs`), and driver version parsing.

```bash
make vmtest
```

`tests/vm/run.sh` boots Ubuntu 22.04's 5.15, Debian 13's 6.12, the host
kernel and a mainline 7.3.7 debug kernel (`CONFIG_DEBUG_KOBJECT_RELEASE`,
KASAN, lockdep) with virtme-ng, builds the module for each, and runs
`tests/vm/ctl_client.py`, a fake daemon that drives the interface with no
GPU while `cec-ctl` plays the CEC application. Its scenarios cover the
control device, registration, transmit and receive, monitor-all, the orphan
grace and re-attach, `REATTACH_ONLY`, the unload pin, bad inputs, a full
queue and 20 load and unload cycles, and any kernel warning fails the run.
No root needed; everything is fetched or built under `~/.cache/vmtest`
(`VMTEST_CACHE`). With the cache, the three plain kernels take about a
minute each and the debug kernel about 10. Details:
[`tests/vm/README.md`](../tests/vm/README.md).

Also:

- `python3 tools/nvaux-probe.py --help` must run anywhere.
- `shellcheck -x packaging/lib/*.sh packaging/steamos/*.sh
  packaging/PKGBUILD` and `shellcheck -s bash packaging/arch/*.install`,
  from the repository root.
- In `packaging/`, `makepkg -f` (its `check()` runs `make test`) and
  `namcap` on the result.
- `packaging/steamos/install.sh --dry-run` prints the SteamOS build plan and
  changes nothing.
- On hardware: `cec-ctl`, `cec-compliance` and, on SteamOS, cecd.

## Packaging

The module, the daemon and its unit ship together, and every install runs
the daemon. The install logic lives in scripts both systems share; pacman
hooks and scriptlets call them on Arch, and `packaging/steamos/install.sh`
calls them on SteamOS.

**`packaging/lib/`** (`common`, `swap` and `volume` are installed to
`@LIBDIR@`: `/usr/lib/nvidia-dp-cec` on Arch, `/home/.nvidia-dp-cec/lib` on
SteamOS):

|Script|Contents|
|---|---|
|`common.sh`|Output and dry run, privileged file operations, session users, `user_systemctl`, stopping and starting cecd and cec-audio-control, restarting WirePlumber|
|`secure_boot.sh`|The signing abort (`signing_abort`) and the module signature checks; run by the PKGBUILD's `build()` and by `install.sh`, not installed|
|`swap.sh`|`unload`, `reload`, `reload-if-changed`, `start-cecd`, with `--dry-run`. `reload-if-changed` swaps a loaded module whose srcversion differs from the installed one, stopping `nvidia-dp-cecd`, cecd and cec-audio-control around it; when only the binary of `nvidia-dp-cecd` was replaced, it restarts only `nvidia-dp-cecd`, within the orphan grace, so `/dev/cecN` stays|
|`volume.sh`|`start USER`, `stop`, `disable-all`: the WirePlumber drop-in's lifecycle|

|What|Arch (`packaging/PKGBUILD`)|SteamOS (`packaging/steamos/install.sh`)|
|---|---|---|
|Build|`makepkg`: `git archive HEAD`, `make` (dynamic daemon), `check()` runs `make test`; DKMS builds the module per kernel|`steamos/build.sh` in a throwaway chroot: `make -C kmod`, `make static`, `sign-file` when given a key|
|Module|DKMS source in `/usr/src/nvidia-dp-cec-<version>/` (`kmod/nvidia-dp-cec.c`, `kmod/Makefile`, `include/uapi/`, `arch/dkms.conf` with `BUILD_EXCLUSIVE_CONFIG="CONFIG_CEC_CORE CONFIG_AUXILIARY_BUS"`)|`/home/.nvidia-dp-cec/modules/<release>/nvidia-dp-cec.ko`|
|Load at boot|`modules-load.d`|`steamos/nvidia-dp-cec-load.service` (`insmod`, with the module's dependencies from `modinfo` loaded first)|
|Daemon|`/usr/bin/nvidia-dp-cecd`|`/home/.nvidia-dp-cec/bin/nvidia-dp-cecd` (static)|
|Daemon unit (`nvidia-dp-cecd.service`)|`/usr/lib/systemd/system/`, started by `arch/90-nvidia-dp-cecd.rules`|`/etc/systemd/system/`, enabled, with `ProtectHome=tmpfs` and `BindReadOnlyPaths=/home/.nvidia-dp-cec`|
|Volume (`nvidia-dp-cec-volume@.service`, `90-nvidia-dp-cec-volume.conf`)|`/usr/lib/systemd/system/`, `/usr/share/nvidia-dp-cec/`|`/etc/systemd/system/`, `/home/.nvidia-dp-cec/share/`|
|Secure Boot abort|`build()`, for every kernel whose config has `CONFIG_CEC_CORE` and `CONFIG_AUXILIARY_BUS`|`install.sh`, before the build|
|In-place swap|`arch/95-nvidia-dp-cec-swap.hook` → `swap.sh reload-if-changed`|`install.sh` → `swap.sh reload-if-changed`, or `swap.sh reload` when no module is loaded|
|Removal|`arch/nvidia-dp-cec.install` `pre_remove` → `volume.sh disable-all`, stop the daemon|`install.sh --uninstall`|

`steamos/build.sh`, run as root by `install.sh`: SteamOS's `/usr/bin/gcc`
has no `cc1` and there are no kernel headers, so it mounts a tmpfs (8 GB
cap), an overlay of `/` on it (`lowerdir=/`, upper and work on the tmpfs,
so nothing of it reaches the disk) with `/proc`, `/sys` and `/dev`, copies
in the running
`resolv.conf`, `pacman.conf` and mirrorlist, and installs `gcc`, `make`,
`pahole`, `rust` and `rust-musl` from Valve's repositories. It finds the
running kernel's `linux-neptune-*-headers` package from the package that owns
`/usr/lib/modules/$(uname -r)/` in `/usr/lib/holo/pacmandb/local`, the first
`[jupiter-*]` repository in `pacman.conf` and the first mirror, checks it
with a `HEAD` request before mounting anything, and installs it with
`pacman -U`. It builds a copy of the source, signs and checks the module's
vermagic, copies out the module and the daemon, and undoes every mount on
exit, failure and Ctrl-C included; the tmpfs takes the chroot with it. One
build runs at a time (`flock` on `/run/nvidia-dp-cec-build.lock`). No
`make test` there: the host tests' C cross-check needs `/usr/include`, which
SteamOS lacks; the Arch package's `check()` runs them.

`steamos/install.sh` is the one owner of the SteamOS file layout (`stage()`),
the PKGBUILD's `package()` that of Arch; both fill in `@LAYOUT@`,
`@LIBDIR@` and `@SHAREDIR@` in the shared scripts. Downloaded on its own,
`install.sh` fetches the GitHub tarball of `--ref` and runs that tree's
installer, so every ref takes one code path; run from a checkout, it builds
the checkout.

The Arch package is not on the AUR, so there is no `.SRCINFO`; its version
follows `HEAD`.

## Further reading

- [`planning/implementation-tracker.md`](planning/implementation-tracker.md):
  findings (F*), decisions (D*), milestones and open items, with evidence.
- [`reports/userspace-only-option.md`](reports/userspace-only-option.md): the
  design of the C module and the daemon (D27–D35).
- [`reports/gap-connector-wait-vs-grace.md`](reports/gap-connector-wait-vs-grace.md):
  why `NVDPCEC_ADD_REATTACH_ONLY` exists (D36).
- [`reports/draft-cec-monitor-all-bug.md`](reports/draft-cec-monitor-all-bug.md):
  the kernel CEC core bug behind the monitor-all limitation, and its fix.
- [`reports/oo-design-76859d7.md`](reports/oo-design-76859d7.md): the design
  of the shared engine (D23).
- [`reports/review-75bd5f9.md`](reports/review-75bd5f9.md): the review whose
  follow-ups the tracker lists.
- [`AGENTS.md`](../AGENTS.md): the rules for AI agents, including the hard
  rules.
