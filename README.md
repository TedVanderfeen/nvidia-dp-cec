# nvidia-dp-cec

HDMI-CEC on Linux for NVIDIA GPUs, through DisplayPort→HDMI adapters that
support CEC-Tunneling-over-AUX.

The Linux kernel supports CEC over these adapters (`drm_dp_cec.c`), but only
for display drivers that give it a `struct drm_dp_aux`, the object that
performs DisplayPort AUX transfers: amdgpu, i915 and nouveau do, NVIDIA's
driver does not. `nvidia-dp-cec.ko` registers a standard `/dev/cecN` for each
adapter instead. No extra hardware is needed beyond the adapter.

Every program that uses the kernel CEC API (`/dev/cecN`) then works with the
NVIDIA driver:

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
|Adapter|A DisplayPort→HDMI adapter with CEC-Tunneling-over-AUX; many adapters don't pass CEC through, so [check yours](docs/install.md#check-your-adapter) first. Tested: Chrontel CH7218|
|Build|For the module, the exact rustc build that built your kernel, fetched automatically for kernels built with Arch Linux's rust package (Arch, CachyOS, SteamOS). For the helper, stable Rust 1.82 or newer with cargo. On SteamOS the installer builds both in a container|

## How it works

The adapter exposes CEC as registers in its DisplayPort configuration space
(DPCD `0x3000`–`0x30FF`), which the GPU reads and writes over the DP AUX
channel. The module registers each adapter with the kernel's CEC framework
(`drivers/media/cec`), giving it the DRM connector and the TV's physical
address from the EDID. It writes each outgoing CEC message into the adapter's
transmit buffer and reads incoming ones from its receive buffer; the adapter
handles the bit timing on the HDMI CEC line and the retransmissions. The
framework handles everything above that: claiming a logical address,
answering core messages such as `<Give Physical Address>`, and the `/dev/cecN`
interface that programs use.

The module reaches the adapter's registers in one of two ways, chosen once at
install time: it calls the AUX control of the NVIDIA driver's Resource
Manager (RM) API in the kernel itself (kernel GPU access), or a root helper
makes the same RM call through `/dev/nvidiactl` for it (userspace GPU access).

Details: [`docs/development.md`](docs/development.md#architecture).

## Status

Tested on one machine: RTX 5060, open driver 620.85.02, SteamOS 3.9.8,
Chrontel CH7218 adapter, TCL TV. With kernel GPU access:

- `/dev/cec0` appears with the right DRM connector and physical address, and
  the module loads without warnings.
- `cec-ctl` queries to the TV (power status, OSD name, CEC version) get
  answers in 19–56 ms; monitor-all works.
- The TV remote's arrow, select and back keys reach Steam.
- TV standby and wake; the TV goes to standby when the PC suspends and wakes
  when it resumes.
- TV volume follows Steam's volume slider.
- The adapter comes back with its DRM connector after the TV is turned off
  and on with its remote, and after the HDMI cable is replugged.
- Idle CPU: about 0.22 % of one CPU core, waking on DisplayPort IRQ events.
- SteamOS install: installing, re-running, switching the GPU access path,
  uninstalling and rebooting; the module loads at boot and cecd picks it up.

With userspace GPU access: the same `cec-ctl` queries, monitor-all, remote
keys and HDMI replug; restarting the helper within 5 s keeps `/dev/cec0`;
idle CPU about 0.18 % of one core.

Not tested: the Arch packages on a machine; `cec-compliance`; long-running
use; link retraining; the closed driver; drivers 535–550; more than one GPU;
adapters without DisplayPort IRQ events (polling); loading before nvidia-drm
has opened the GPU; the rebuild after a SteamOS update; Secure Boot with
enforced module signatures. Not supported: CEC through DisplayPort MST hubs.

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
