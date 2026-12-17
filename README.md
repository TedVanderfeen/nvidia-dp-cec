# nvidia-dp-cec

HDMI-CEC on Linux for NVIDIA GPUs, through DisplayPort→HDMI adapters that
support CEC-Tunneling-over-AUX.

```bash
curl -fsSL https://raw.githubusercontent.com/TedVanderfeen/nvidia-dp-cec/main/packaging/install.sh | bash
```

Run it as your desktop user (on SteamOS `deck`); it asks for sudo. It
installs the latest prebuilt release on SteamOS, Bazzite, Fedora, Debian,
Ubuntu, Arch Linux and CachyOS (x86_64). Requirements, options, building
from source, the Arch package and uninstalling:
[`docs/install.md`](docs/install.md).

The Linux kernel supports CEC over these adapters (`drm_dp_cec.c`), but only
for display drivers that give it a `struct drm_dp_aux`, the object that
performs DisplayPort AUX transfers: amdgpu, i915 and nouveau do, NVIDIA's
driver does not. This project gives each adapter a standard `/dev/cecN`
instead, without a kernel module of its own. No extra hardware is needed
beyond the adapter.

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

## How it works

One program, `nvidia-dp-cecd`, runs as two systemd services:

- **The port holder** (`nvidia-dp-cecd hold`, `nvidia-dp-cec-holder.service`)
  plays a Pulse-Eight USB CEC dongle on a pseudo-terminal, one per display.
  The kernel's own `serport` line discipline and `pulse8-cec` driver take it
  for a real dongle and register its `/dev/cecN` with the kernel's CEC
  framework (`drivers/media/cec`). The holder never touches the GPU, and it
  keeps every `/dev/cecN` while the daemon restarts.
- **The daemon** (`nvidia-dp-cecd run`, `nvidia-dp-cecd.service`) does
  everything that needs the NVIDIA driver, through `/dev/nvidiactl`: it finds
  the GPUs and their DisplayPort displays, checks each adapter for CEC
  tunneling, reads the TV's physical address from the EDID, asks the holder
  for a port per CEC-capable display, and carries every CEC message between
  the holder and the adapter over the DP AUX channel.

How the parts fit together: [`docs/development.md`](docs/development.md#architecture).

## Requirements

|Component|Requirement|
|---|---|
|Kernel|The in-tree `pulse8-cec` driver and `serport`, as modules or built in: `CONFIG_CEC_CORE` and `CONFIG_USB_PULSE8_CEC` (which selects `CONFIG_SERIO_SERPORT`). SteamOS, Arch's `linux`, CachyOS, Fedora rawhide, Debian 13 and Ubuntu 22.04 ship them as modules. Nothing is built for the kernel, so there are no kernel headers, no module signing for Secure Boot and no rebuild after a kernel update|
|NVIDIA driver|535 or newer, open or closed kernel modules. The open modules run on Turing (RTX 20 / GTX 16) and newer; Maxwell, Pascal and Volta need the closed driver|
|Adapter|A DisplayPort→HDMI adapter with CEC-Tunneling-over-AUX; many adapters don't pass CEC through, so [check yours](docs/install.md#check-your-adapter) first. Tested: Chrontel CH7218|
|systemd|Both services are systemd units. systemd 254 or newer for the daemon's growing restart delay; older versions retry every 2 s|
|Build|None for a release: releases carry a static x86_64 binary. From source: Rust 1.81 or newer and cargo, with no external crates; on SteamOS the installer builds it itself, with Valve's packages|

Both services run as root under hardened systemd units (`CAP_SYS_ADMIN`
only): the NVIDIA driver allows DisplayPort AUX access only to root, and
`serport` attaches only for `CAP_SYS_ADMIN`.

## What you get

- One `/dev/cecN` per CEC-capable display. Its adapter is named `serioN`
  (driver `pulse8-cec`), because the kernel sees a serial dongle; in sysfs it
  sits under `/sys/devices/serioN`, not under the GPU.
  `sudo nvidia-dp-cecd status` lists which display each `/dev/cecN` belongs
  to ([install guide](docs/install.md#troubleshooting)).
- The physical address from the TV's EDID, and the daemon's log names the DRM
  connector (`NVIDIA DP-1`) next to the `/dev/cecN`.
- `/dev/cecN` stays across daemon restarts, crashes and updates of the daemon
  alone. It is re-created at every system suspend, about 1.3 s after
  wake-up, when an update changes the holder, and when the display has been
  gone for 60 s.

## Limits

- **No DRM connector info** on `/dev/cecN`: `pulse8-cec` can't carry it. cecd
  then sets the physical address itself from its own EDID lookup, which with
  one HDMI display agrees with the daemon's. With several HDMI displays cecd
  can pick another display's address, or none; set `physical_address` in
  cecd's configuration until cecd handles it.
- **One logical address** per adapter, as `pulse8-cec` registers.
- **Monitor-all** (`cec-ctl -M`) shows other devices' traffic only when the
  daemon runs with `run --snoop`, a debugging switch, off by default
  ([install guide](docs/install.md#monitoring-all-cec-traffic)).
- **cecd and permissions:** cecd runs as the desktop user, so it can open a
  `/dev/cecN` only once udev has given the active session access to it, and
  cecd 0.3.0 never retries a node it could not open. The holder waits for
  seat0's active session before re-creating a node after suspend, but a node
  created while no session is active (a holder restart during a VT switch)
  stays unused until cecd restarts.
- **Logical address at suspend:** cecd re-claims its logical address on a DRM
  property change that nvidia-drm makes at suspend entry, and that claim can
  fail while the NVIDIA driver suspends; the `/dev/cecN` re-created at resume
  makes cecd configure it and claim again.
- **Retries** happen in `drivers/media/cec`, not in the adapter: a message
  nobody acknowledges goes on the bus up to 4 times, each a round trip
  through the daemon.
- **No CEC through DisplayPort MST hubs.**

## Status

The host tests (`make test`) cover the holder, its protocol, the emulated
dongle and the daemon; the VM test (`make vmtest`,
[`tests/vm/README.md`](tests/vm/README.md)) runs the holder against the
kernel's `serport` and `pulse8-cec`, with `cec-ctl` and libcec's
`cec-client`, and both units under systemd, on four kernels from Ubuntu
22.04's 5.15 to 7.3. Neither needs a GPU.

On the test rig (RTX 5060, open driver 620.85.02 with
`NVreg_UseKernelSuspendNotifiers=1`, SteamOS 3.9.8 with kernel 7.2.15,
Chrontel CH7218 adapter, TCL TV) it passed: uninstall and re-install with
`install.sh` from a git checkout, and an in-place upgrade; both units
confined with no denials; starting at boot, with cecd claiming its
logical address on the new `/dev/cec0`; daemon restarts and a daemon-only
upgrade on the same `/dev/cec0`; holder restarts; suspends with the resume
barrier and the TV wake sent after each, and the logical address back
after a suspend with the TV in standby; Steam's "Sleep when turning off
the TV" and the wake that follows; the TV remote's keys and TV volume; an
HDMI replug at the adapter, with the logical address back without
restarting cecd; an idle cost of 24 RM calls per minute with the TV in
standby; no kernel warning.

Without a GPU, in VMs of Debian 13, Ubuntu 24.04, Fedora 45, Arch Linux and
Fedora CoreOS (read-only `/usr` and SELinux enforcing, as on Bazzite), a
release installs with the installer: the holder runs, the daemon stops
cleanly without an NVIDIA driver, an upgrade keeps the running holder, and
the uninstall leaves nothing behind.

Not tested on hardware: round-trip times; several HDMI displays; suspend
through `nvidia-suspend.service`; a prebuilt release; the installer on
Bazzite, Fedora, Debian, Ubuntu, Arch and CachyOS, and the Arch package on
a machine; the closed driver; drivers 535–550; more than one GPU;
`cec-compliance`; long-running use; adapters without DisplayPort IRQ
events (polling).

## Further reading

- [`docs/development.md`](docs/development.md): architecture, building,
  tests and packaging, for contributors.
- [HDMI-CEC on the ArchWiki](https://wiki.archlinux.org/title/HDMI-CEC): CEC
  on Linux in practice, including `cec-ctl` usage and adapters.
- [HDMI CEC in the kernel's admin guide](https://docs.kernel.org/admin-guide/media/cec.html):
  the kernel CEC framework and its tools (`cec-ctl`, `cec-compliance`).

## Licence

GPL-2.0-or-later, see [`LICENSE`](LICENSE). The RM declarations mirror
NVIDIA's open-gpu-kernel-modules headers, which are MIT-licensed (noted where
they are declared).
