# nvidia-dp-cec

HDMI-CEC on Linux for NVIDIA GPUs, through DisplayPort→HDMI adapters that
support CEC-Tunneling-over-AUX.

The Linux kernel supports CEC over these adapters (`drm_dp_cec.c`), but only
for display drivers that give it a `struct drm_dp_aux`, the object that
performs DisplayPort AUX transfers: amdgpu, i915 and nouveau do, NVIDIA's
driver does not. This project registers a standard `/dev/cecN` for each
adapter instead. No extra hardware is needed beyond the adapter.

Every program that uses the kernel CEC API (`/dev/cecN`) then works with the
NVIDIA driver:

- **SteamOS (primary target):** Steam's HDMI-CEC settings: wake the TV on
  resume, standby on suspend, the TV remote as input, TV/AVR volume. The one
  exception is "Resume from sleep when turning on the TV": the GPU and the
  adapter are unpowered in sleep, so the TV cannot wake the PC. SteamOS's
  cecd, steamos-manager and cec-audio-control work unchanged once
  `/dev/cecN` exists; TV volume also needs a
  [WirePlumber drop-in](docs/install.md#tv-volume), which the installer adds.
- **Everywhere:** `cec-ctl`, libcec and the applications built on it, such as
  Kodi.

It has two parts:

- **`nvidia-dp-cec.ko`**, a small C kernel module. It registers each adapter's
  `/dev/cecN` with the kernel's CEC framework (`drivers/media/cec`), under an
  auxiliary-bus parent device below the GPU, and exposes the control device
  `/dev/nvidia-dp-cec`. When the daemon goes away, it keeps the adapters for
  10 s (the orphan grace), so a restarted daemon takes them over with the
  same `/dev/cecN`. It never calls the NVIDIA driver.
- **`nvidia-dp-cecd`**, a Rust service that does everything else
  through `/dev/nvidiactl`: it finds the GPUs and their DisplayPort displays,
  checks each adapter for CEC tunneling, reads the TV's physical address
  from the EDID, finds the DRM connector, asks the module to register the
  adapter, and carries every CEC message over the DP AUX channel.

## Requirements

|Component|Requirement|
|---|---|
|Kernel|Linux 5.11 or newer with `CONFIG_CEC_CORE` and `CONFIG_AUXILIARY_BUS`, plus its headers. Linux 6.5 or newer for the DRM connector info that SteamOS's cecd needs; on older kernels `/dev/cecN` has no connector info, which `cec-ctl` and libcec don't need|
|NVIDIA driver|535 or newer, open or closed kernel modules. The open modules run on Turing (RTX 20 / GTX 16) and newer; Maxwell, Pascal and Volta need the closed driver|
|Adapter|A DisplayPort→HDMI adapter with CEC-Tunneling-over-AUX; many adapters don't pass CEC through, so [check yours](docs/install.md#check-your-adapter) first. Tested: Chrontel CH7218|
|Build|The module builds with the kernel's own C compiler (DKMS on Arch). The daemon builds with Rust 1.82 or newer and cargo, with no external crates. On SteamOS the installer builds both itself, with Valve's packages|

The daemon runs as root under a hardened systemd unit
(`CAP_SYS_ADMIN` only), because the NVIDIA driver allows DisplayPort AUX
access only to root.

## Status

On the test rig: RTX 5060, open driver 620.85.02 with
`NVreg_UseKernelSuspendNotifiers=1`, SteamOS 3.9.8 (kernel 7.2.15),
Chrontel CH7218 adapter, TCL TV.

|Area|Result|
|---|---|
|SteamOS install|Install over a previous version, dry run, update of `nvidia-dp-cecd` alone, reboot: the module loads at boot and cecd picks up `/dev/cec0` about 6.5 s after boot|
|`/dev/cec0`|Appears with the DRM connector and the TV's physical address; cecd claims its logical address|
|CEC traffic|`cec-ctl` queries to the TV (power status, OSD name, CEC version, audio status) answer in 18–55 ms; TV standby and wake over CEC work|
|`nvidia-dp-cecd` restart and crash|`systemctl restart` and a crash both keep the same `/dev/cec0` with its configuration; cecd notices nothing. When `nvidia-dp-cecd` stays stopped for longer than 10 s, the adapter goes, and cecd finds the new one once `nvidia-dp-cecd` starts again|
|Unloading|`rmmod` is refused while cecd or `nvidia-dp-cecd` holds the module, and works once they stop|
|Suspend and resume|No AUX errors at suspend entry; CEC resumes within milliseconds of wake-up|
|Idle CPU|About 0.17 % of one core, waking on DisplayPort IRQ events|
|Monitor-all|`cec-ctl -M` shows other devices' traffic only when it starts before the adapter is configured, or after the next TV power cycle, because of a bug in the kernel's CEC core; normal use doesn't need it. See [the install guide](docs/install.md#monitor-all-started-on-a-configured-adapter)|

In VMs (`make vmtest`, no GPU): the module on Ubuntu 22.04's 5.15, Debian
13's 6.12, CachyOS 7.3 and a mainline 7.3 debug kernel: the control device,
registration, the orphan grace and take-over, unload while in use, and 20
load and unload cycles with no kernel warnings.

Not tested: the TV remote's keys and TV volume through Steam; HDMI replug;
taking over an adapter whose DRM connector is not found after a daemon
restart (VMs only); suspend through `nvidia-suspend.service`;
`install.sh --uninstall`; the rebuild after a SteamOS update; the Arch
package on a machine; other distributions; the closed driver; drivers
535–550; more than one GPU; kernels below 6.5 on hardware;
`cec-compliance`; long-running use; adapters without DisplayPort IRQ events
(polling); Secure Boot with enforced module signatures. Not supported: CEC
through DisplayPort MST hubs.

Progress, and every decision and finding with its evidence:
[`docs/planning/implementation-tracker.md`](docs/planning/implementation-tracker.md).

## Installing

SteamOS and Arch Linux (and derivatives such as CachyOS):
[`docs/install.md`](docs/install.md). Other distributions have no install
path yet.

## Further reading

- [`docs/development.md`](docs/development.md): architecture, building,
  tests and packaging, for contributors.
- [HDMI-CEC on the ArchWiki](https://wiki.archlinux.org/title/HDMI-CEC): CEC
  on Linux in practice, including `cec-ctl` usage and adapters.
- [HDMI CEC in the kernel's admin guide](https://docs.kernel.org/admin-guide/media/cec.html):
  the kernel CEC framework and its tools (`cec-ctl`, `cec-compliance`).

## Licence

MIT, see [`LICENSE`](LICENSE). The kernel module is `Dual MIT/GPL`.
