# nvidia-dp-cec

Native HDMI-CEC on Linux for NVIDIA GPUs through a DisplayPort→HDMI adapter —
userspace only, no custom kernel module, and almost zero overhead.

NVIDIA's Linux driver does not expose HDMI-CEC even when your DisplayPort→HDMI
adapter supports CEC-Tunneling-over-AUX. `nvidia-dp-cec` bridges that gap in
userspace and gives your system a standard `/dev/cecN` device.

> **Bazzite:** don't install `nvidia-dp-cec`. Bazzite's NVIDIA driver
> (negativo17's `nvidia-kmod`) already provides DisplayPort CEC and its own
> `/dev/cecN`, and `nvidia-dp-cec` would only step aside for it. The same goes
> for Fedora with negativo17's NVIDIA packages. See [Limits](#limits).

### Why use this?

- **Userspace only — no custom kernel module:** Uses the Linux kernel's own
  in-tree CEC drivers (`serport` and `pulse8-cec`). No DKMS, no kernel headers,
  no Secure Boot module signing, and it **survives SteamOS and kernel updates**
  without reinstalling or rebuilding.
- **Tiny footprint:** One static Rust binary with zero external dependencies —
  measured at **~0.03% of one CPU core** idle (~0.15% with the TV on) and
  **~3 MB RAM** (the port holder sits at **0.0002% CPU**).
- **Works with everything that uses `/dev/cecN`:**
  - **SteamOS (primary target):** Steam's built-in HDMI-CEC settings — wake the
    TV on resume, put the TV in standby on suspend, navigate with your TV
    remote, and control TV/AVR volume (the installer adds the
    [WirePlumber drop-in](docs/install.md#tv-volume) automatically). The one
    hardware exception is *"Resume from sleep when turning on the TV"*: the GPU
    and adapter lose power in sleep, so the TV cannot wake the PC.
  - **Everywhere else:** Kodi, `libcec`, `cec-ctl`, and any other standard
    Linux CEC client.

## Quick start

> **SteamOS note:** If your `deck` user has no password set yet, the script
> offers to set a temporary password (`nvidia-dp-cec`) for the run and clears it
> automatically when finished (including on errors or Ctrl-C).

### 1. Check your adapter

Many DisplayPort→HDMI cables and adapters (especially passive ones) do **not**
support CEC-Tunneling-over-AUX. Check your adapter and kernel modules before
installing (read-only; verifies the release checksum and asks for `sudo`,
because NVIDIA's DP AUX ioctl requires root):

```bash
curl -fsSL https://raw.githubusercontent.com/TedVanderfeen/nvidia-dp-cec/main/packaging/install.sh | bash -s -- --probe
```

Look for `CEC tunneling: yes` and `1 CEC-capable adapter found`. See
[Check your adapter](docs/install.md#check-your-adapter) and
[Tested adapters](docs/adapters.md).

### 2. Install

Run as your desktop user (on SteamOS, `deck`), **not** with `sudo` — the script
asks for `sudo` when needed:

```bash
curl -fsSL https://raw.githubusercontent.com/TedVanderfeen/nvidia-dp-cec/main/packaging/install.sh | bash
```

This installs the latest prebuilt static release (x86_64) on SteamOS, Fedora
(including Atomic desktops), Debian, Ubuntu, Arch Linux, and CachyOS. For
options (`--dry-run`, `--from-source`, `--uninstall`), the Arch `makepkg`
package, or manual installs, see [`docs/install.md`](docs/install.md).

#### SteamOS: with the patched `cecd` (optional)

`cecd` is SteamOS's own CEC service. Some problems with TV remote keys, waking
the TV and turning it off are bugs in `cecd` itself. To install `nvidia-dp-cec`
together with a `cecd` that fixes the ones we know of, use this command instead
(or run it later, on top of an existing install):

```bash
curl -fsSL https://raw.githubusercontent.com/TedVanderfeen/nvidia-dp-cec/main/packaging/install.sh | bash -s -- --patch-cecd
```

SteamOS's own files stay untouched, and `--unpatch-cecd` goes back to SteamOS's
`cecd`. See [Patched cecd](docs/install.md#patched-cecd) for what it fixes.

### 3. Verify

Confirm both services are running and `/dev/cec0` appeared (no `sudo` needed):

```bash
systemctl status nvidia-dp-cec-holder nvidia-dp-cecd
cec-ctl -d0
```

On SteamOS, enable the HDMI-CEC options you want under **Settings → Display**.
See [Verify the install](docs/install.md#verify-the-install) and
[Using `/dev/cecN` outside SteamOS](docs/install.md#using-devcecn-outside-steamos).

### Updating

Re-run the install command at any time to update in place to the latest release
(daemon-only updates keep `/dev/cecN` alive without restarting the holder):

```bash
curl -fsSL https://raw.githubusercontent.com/TedVanderfeen/nvidia-dp-cec/main/packaging/install.sh | bash
```

If you use the [patched `cecd`](#steamos-with-the-patched-cecd-optional), add
`--patch-cecd` again, as in its install command. Without it, the patched `cecd`
stays at the version you have.

OS and kernel updates (including SteamOS updates) need nothing — no rebuild or
reinstall is required. For the Arch `makepkg` package, see
[Arch Linux and CachyOS](docs/install.md#arch-linux-and-cachyos); to remove
everything, see [Uninstalling](docs/install.md#uninstalling).

## Requirements

| Component | Requirement |
| --- | --- |
| Kernel | In-tree `pulse8-cec` and `serport`, built in or as modules (`CONFIG_CEC_CORE` and `CONFIG_USB_PULSE8_CEC`, which selects `CONFIG_SERIO_SERPORT`). Shipped by SteamOS, Arch (`linux`), CachyOS, Fedora, Debian 13, and Ubuntu 22.04+. Nothing is compiled against your kernel — no kernel headers, no Secure Boot module signing, and no rebuilds after kernel or OS updates. |
| NVIDIA driver | 535 or newer, open or closed kernel modules. Open modules support Turing (RTX 20 / GTX 16) and newer; Maxwell, Pascal, and Volta require the closed driver. Not needed with a driver that provides DisplayPort CEC itself: negativo17's packages, as on Bazzite ([Limits](#limits)). |
| Adapter | Active DisplayPort→HDMI adapter with CEC-Tunneling-over-AUX (VESA DP 1.3+). See [Tested adapters](docs/adapters.md) and [Check your adapter](docs/install.md#check-your-adapter). |
| systemd | Both services run as systemd units. systemd 254+ enables exponential restart backoff for the daemon; older versions retry every 2 s. |
| Build | None for prebuilt x86_64 releases. From source: Rust 1.81+ and `cargo` with no external crates (on SteamOS, the installer builds inside a throwaway chroot using Valve's packages). |

Both services run as root under confined systemd units (`CAP_SYS_ADMIN` only):
RM's DisplayPort AUX control (`NV0073_CTRL_CMD_DP_AUXCH_CTRL`) requires root,
and attaching the `serport` line discipline requires `CAP_SYS_ADMIN`.

## How it works

Linux already has a DisplayPort CEC-tunneling driver (`drm_dp_cec.c`), but it
requires the GPU driver to expose a `struct drm_dp_aux` for DisplayPort AUX
transfers. `amdgpu`, `i915`, and `nouveau` provide one; NVIDIA's driver does
not, exposing AUX instead through `/dev/nvidiactl` RM ioctls.

One Rust binary, `nvidia-dp-cecd`, runs as two confined systemd services so that
`/dev/cecN` survives daemon restarts and upgrades:

```text
cecd / libcec / cec-ctl
        │  /dev/cecN
drivers/media/cec ── pulse8-cec ── serport (pty)
        │  emulated Pulse-Eight dongle
nvidia-dp-cec-holder.service  (port holder — no GPU access)
        │  /run/nvidia-dp-cec/holder.sock
nvidia-dp-cecd.service        (daemon — /dev/nvidiactl)
        │  NV0073_CTRL_CMD_DP_AUXCH_CTRL (DP AUX)
DP→HDMI adapter firmware ── HDMI CEC ── TV
```

- **Port holder (`nvidia-dp-cec-holder.service`):** emulates a Pulse-Eight USB
  CEC dongle on a pseudo-terminal per display. The kernel's own `serport` and
  `pulse8-cec` drivers bind to it and register a real `/dev/cecN` (named
  `serioN` under `/sys/devices/serioN`). The holder never touches NVIDIA
  devices.
- **Daemon (`nvidia-dp-cecd.service`):** discovers NVIDIA DisplayPort outputs,
  probes adapters for CEC tunneling, reads the TV's physical address from EDID,
  and shuttles CEC frames between the holder and the adapter over DP AUX.

`/dev/cecN` stays alive across daemon restarts, crashes, and daemon-only
updates. It is re-created on system resume (about 1.3 s after wake-up, with a
resume barrier so `cecd` wakes the TV reliably), on upgrades that change the
holder, and if a display stays disconnected for more than 60 s (configurable).
Full internals: [`docs/development.md`](docs/development.md#architecture).

## Limits

- **Multiple HDMI displays on SteamOS (`cecd`):** Because `pulse8-cec` cannot
  report DRM connector info, `cecd` determines the physical address itself from
  connected HDMI EDIDs. With one HDMI display (plus any plain DisplayPort
  monitors) that matches the daemon; with two or more HDMI displays, `cecd` can
  pick the wrong address or fail until you pin `physical_address` in
  [cecd's configuration](docs/install.md#multiple-hdmi-displays-on-steamos).
- **One logical address** per adapter, as `pulse8-cec` registers.
- **Monitor-all (`cec-ctl -M`):** Shows other devices' traffic only when the
  daemon runs with `run --snoop`, a debugging option off by default
  ([Monitoring all CEC traffic](docs/install.md#monitoring-all-cec-traffic)).
- **`cecd` and session permissions:** `cecd` runs as the desktop user and
  `cecd` 0.3.0 never retries a `/dev/cecN` it failed to open with `EACCES`. The
  holder waits for an active `seat0` session before re-creating nodes after
  suspend, but a node created while no session is active (for example, a holder
  restart during a VT switch) needs `systemctl --user restart cecd`.
- **Bugs in SteamOS's `cecd`:** some problems with remote keys, waking the TV
  and standby are in `cecd` itself. The optional
  [patched `cecd`](#steamos-with-the-patched-cecd-optional) fixes those we know
  of.
- **Drivers with their own DisplayPort CEC:** negativo17's NVIDIA packages
  (`nvidia-kmod`: Bazzite, and Fedora with negativo17's repository) patch
  `nvidia-drm` to run the kernel's own DisplayPort CEC support, which registers
  a `/dev/cecN` per adapter. There is no point installing `nvidia-dp-cec` on
  those systems: use the driver's `/dev/cecN`. Two drivers can't share an
  adapter's CEC registers, so when the daemon finds the driver's own
  `/dev/cecN` on a GPU, it removes its own adapters there and leaves that GPU
  alone, and `probe` says so. With every GPU left to the driver, the daemon
  logs why, and both services stop.
- **No CEC through DisplayPort MST hubs.**

## Status

| Scope | Coverage |
| --- | --- |
| **Hardware tested** | SteamOS 3.9.8 (kernel 7.2.15), RTX 5060, NVIDIA open driver 620.85.02 (`NVreg_UseKernelSuspendNotifiers=1`), Chrontel CH7218 adapter, TCL TV. Prebuilt release tarball and source installs, boot, confined units with no denials, daemon and holder restarts, in-place upgrades, suspend/resume with TV wake, "Sleep when turning off the TV", TV remote keys, TV volume, and HDMI replug all pass with no kernel warnings. |
| **Installer VM tested (no GPU)** | Debian 13, Ubuntu 24.04, Fedora 45, Arch Linux, and Fedora CoreOS (read-only `/usr` + SELinux enforcing, as on Fedora Atomic desktops): release install, confined units, upgrade keeping the running holder, and clean uninstall. |
| **Automated test suites** | Host unit/integration suite (`pixi run test`) covering holder, protocol, Pulse-Eight emulation, engine, and RM layer; multi-kernel VM suite (`pixi run vmtest`) running the real holder, systemd units, `cec-ctl`, and `libcec` across Linux 5.15, 6.12, host, and debug (KASAN/lockdep) kernels. See [`tests/vm/README.md`](tests/vm/README.md). |

**Not yet tested on real hardware:**

- Distros other than SteamOS (Fedora, Debian, Ubuntu, Arch, CachyOS)
  and the Arch `makepkg` package on hardware
- Closed NVIDIA driver, drivers 535–550, multi-GPU, and multiple HDMI displays
- Suspend through `nvidia-suspend.service` (as opposed to kernel suspend
  notifiers)
- Adapters other than Chrontel CH7218, and adapters without DP IRQ events
  (polling fallback)
- `cec-compliance` and long-term soak testing

## Documentation

- [`docs/install.md`](docs/install.md) — adapter probe, installer options,
  Arch package, SteamOS setup, TV volume, and troubleshooting.
- [`docs/adapters.md`](docs/adapters.md) — tested DisplayPort→HDMI adapters and
  how to report yours.
- [`docs/development.md`](docs/development.md) — architecture, building,
  testing, packaging, and contributing.
- [HDMI-CEC on the ArchWiki](https://wiki.archlinux.org/title/HDMI-CEC) and the
  [Linux kernel CEC admin guide](https://docs.kernel.org/admin-guide/media/cec.html)
  — general Linux CEC background and `cec-ctl` usage.

## License

GPL-2.0-or-later, see [`LICENSE`](LICENSE). The RM declarations mirror NVIDIA's
`open-gpu-kernel-modules` headers, which are MIT-licensed (noted where declared).
The [patched `cecd`](docs/install.md#patched-cecd) and its patches
(`packaging/cecd/patches/`) are LGPL-2.1-or-later, like Valve's `cecd`.
