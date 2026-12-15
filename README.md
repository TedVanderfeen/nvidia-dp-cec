# nvidia-dp-cec

HDMI-CEC on Linux for NVIDIA GPUs, through DisplayPort→HDMI adapters that
support CEC-Tunneling-over-AUX.

Linux supports CEC over DisplayPort adapters in the kernel (`drm_dp_cec`), but
only for display drivers that hand it their DP AUX channel: amdgpu, i915 and
nouveau do, NVIDIA's driver does not. `nvidia-dp-cec.ko` fills that gap with a
standard `/dev/cecN` for each adapter. No extra hardware is needed beyond the
adapter.

Anything that speaks Linux CEC then works with the NVIDIA driver:

- **SteamOS (primary target):** Steam's HDMI-CEC settings: wake the TV on
  resume, standby on suspend, the TV remote as input, TV/AVR volume. The one
  exception is "Resume from sleep when turning on the TV": the GPU and the
  adapter are unpowered in sleep, so the TV cannot wake the PC. SteamOS's CEC
  stack (cecd, steamos-manager, cec-audio-control) works unchanged once
  `/dev/cecN` exists; TV volume also needs a
  [WirePlumber drop-in](docs/install.md#tv-volume), which the installer adds.
- **Everywhere:** `cec-ctl`, libcec and the applications built on it, such as
  Kodi.

## Requirements

|Component|Requirement|
|---|---|
|Kernel|Linux 6.17 or newer with `CONFIG_RUST=y`, and kernel headers that include the Rust metadata (`rust/*.rmeta`). SteamOS's and CachyOS's kernels qualify|
|NVIDIA driver|The open kernel modules on a supported branch (565, 570, 575, 580, 590, 595, 610, 615, 620, 621) on a kernel without kernel control-flow integrity (kCFI): the module alone (kernel GPU access). Anything else from 535 on (the closed driver, another branch, or a kCFI kernel): the module plus a small root helper (userspace GPU access). The open modules run on Turing (RTX 20 / GTX 16) and newer; Maxwell, Pascal and Volta need the closed driver|
|Adapter|A DisplayPort→HDMI adapter with CEC-Tunneling-over-AUX; many adapters don't pass CEC through, so [check yours](docs/install.md#check-your-adapter) first. Proven: Chrontel CH7218|
|Build|For the module, the exact rustc build that built your kernel, fetched automatically for kernels built with Arch Linux's rust package (Arch, CachyOS, SteamOS). For the helper, stable Rust 1.82 or newer with cargo. On SteamOS the installer builds both in a container|

## How it works

The adapter carries CEC over DisplayPort: the GPU reads and writes CEC
messages through a block of adapter registers on the DP AUX channel. The
module registers each adapter with the kernel CEC framework, with its DRM
connector and the TV's physical address, and moves messages between the
framework and those registers; the framework does the CEC protocol. The
module reaches the registers in one of two ways, chosen once at install time:
it calls the NVIDIA driver's Resource Manager itself (kernel GPU access), or
a root helper does the register access for it (userspace GPU access).

Details: [`docs/development.md`](docs/development.md#architecture).

## Status

The current code (one shared Rust implementation for the module and the
helper, uapi v2, one packaging pipeline) is partly re-verified on hardware.

|Part|State|
|---|---|
|Kernel module, kernel GPU access|Runs on the test rig (below). Not yet rechecked with the current code: standby and wake, TV power cycle, HDMI replug, remote keys, suspend/resume, unload and idle CPU|
|Kernel module, userspace GPU access, and the helper|Not yet run on hardware with the current code: the Rust helper and the module's uapi v2 interface. The earlier C helper ran on the test rig (below)|
|SteamOS install|The package-based installer upgraded the test rig's earlier install (below). Re-running it, switching the GPU access path, uninstalling and rebooting are not yet checked with it; the earlier install script did all of these|
|Arch packages|The packages build and their tests pass; never installed on a machine, so the DKMS build from them and the in-place module swap on upgrade are untested|

Verified on the test rig (RTX 5060, open driver 620.85.02, SteamOS 3.9.8,
CH7218 adapter, TCL TV) with the current code and kernel GPU access:

- The SteamOS installer replaced the earlier install: it removed the old
  files, reloaded the module, and cecd and TV volume came back on their own.
- `/dev/cec0` appears with the right DRM connector and physical address, and
  the module loads without warnings.
- `cec-ctl`: a logical address is claimed, monitor-all works, and queries to
  the TV (power status, OSD name, CEC version) get answers in 19–53 ms.
- Idle CPU: about 0.16 % of one CPU core in a 5 s sample; the full
  measurement is still to do.

Verified on the same rig with earlier builds (before the shared
implementation and the review's efficiency changes), with kernel GPU access
unless noted:

- `/dev/cec0` appears with the right DRM connector and physical address; the
  kernel claims a logical address and answers the TV's queries.
- `cec-ctl` queries to the TV (power status, OSD name, CEC version) get
  answers in 94–441 ms.
- TV standby and wake, and the TV remote's arrow, select and back keys.
- SteamOS's cecd picks up the device: remote keys reach its input device, and
  the TV goes to standby when the PC suspends and wakes when it resumes. The
  adapter recovers after suspend/resume and after the TV is turned off.
- In Gaming Mode: Steam's HDMI-CEC settings, sleep from Steam's power menu and
  controller wake.
- TV volume from Steam's slider, through `cec-audio-control` and the
  WirePlumber drop-in.
- Replugging the HDMI cable: the adapter comes back with its DRM connector.
- Userspace GPU access with the earlier C helper: the same queries and
  remote keys work; restarting the helper within 5 s keeps `/dev/cec0`.
- Idle CPU: about 0.22 % of one CPU core with kernel GPU access, waking on
  DisplayPort IRQ events (0.23 % with the C helper).
- Installed with the earlier SteamOS script, the module loads at boot and
  cecd picks it up without any manual step.

Not yet checked: the rest of the design report's re-verification list
(§12); `cec-compliance`; long-running use; link retraining; the closed driver;
drivers 535–550; more than one GPU; the polling fallback for adapters
without DisplayPort IRQ events; loading before nvidia-drm has opened the
GPU; the rebuild after a SteamOS update.

Progress, and every decision and finding with its evidence:
[`docs/planning/implementation-tracker.md`](docs/planning/implementation-tracker.md).

## Installing

SteamOS and Arch Linux (and derivatives such as CachyOS):
[`docs/install.md`](docs/install.md).

## Further reading

- [`docs/development.md`](docs/development.md): architecture, building,
  tests and packaging, for contributors.
- [HDMI-CEC on the ArchWiki](https://wiki.archlinux.org/title/HDMI-CEC): CEC
  on Linux in practice, including `cec-ctl` usage and adapters.
- [HDMI CEC in the kernel's admin guide](https://docs.kernel.org/admin-guide/media/cec.html):
  the kernel CEC framework and its tools (`cec-ctl`, `cec-compliance`).

## Licence

MIT, see [`LICENSE`](LICENSE). The kernel module is `Dual MIT/GPL`.
