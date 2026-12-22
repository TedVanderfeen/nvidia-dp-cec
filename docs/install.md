# Installing

Requirements (kernel, NVIDIA driver, adapter, toolchain) are in the
[README](../README.md#requirements). Internals and manual builds are in
[`development.md`](development.md).

## Contents

- [Check your adapter](#check-your-adapter)
- [The installer](#the-installer)
  - [What each system needs](#what-each-system-needs)
  - [Building from source](#building-from-source)
- [Arch Linux and CachyOS](#arch-linux-and-cachyos)
- [Verify the install](#verify-the-install)
- [What gets installed](#what-gets-installed)
- [SteamOS notes](#steamos-notes)
  - [Patched cecd](#patched-cecd)
  - [TV volume](#tv-volume)
  - [TV off suspends the PC](#tv-off-suspends-the-pc)
  - [Multiple HDMI displays on SteamOS](#multiple-hdmi-displays-on-steamos)
- [Using `/dev/cecN` outside SteamOS](#using-devcecn-outside-steamos)
- [Changing how the daemon runs](#changing-how-the-daemon-runs)
  - [Keeping `/dev/cecN` while the display is gone](#keeping-devcecn-while-the-display-is-gone)
  - [Monitoring all CEC traffic](#monitoring-all-cec-traffic)
  - [Debug logging](#debug-logging)
- [Uninstalling](#uninstalling)
- [Troubleshooting](#troubleshooting)
- [Other systems](#other-systems)

## Check your adapter

Many DisplayPort→HDMI adapters — especially passive cables — do not implement
CEC-Tunneling-over-AUX. The daemon's `probe` command checks your connected
DisplayPort outputs read-only (nothing of `nvidia-dp-cec` has to be installed
or running). It needs the NVIDIA driver loaded and root, because RM's AUX
control (`NV0073_CTRL_CMD_DP_AUXCH_CTRL`) is privileged.

**Before installing** (downloads the latest static x86_64 release into a
temporary directory, verifies its `.sha256` checksum, checks your kernel
modules, runs `probe` with `sudo`, and cleans up without installing anything):

```bash
curl -fsSL https://raw.githubusercontent.com/TedVanderfeen/nvidia-dp-cec/main/packaging/install.sh | bash -s -- --probe
```

Example output for a working adapter:

```text
NVIDIA driver 620.85.02
GPU 0000:01:00.0 [10de:2d05]
  DP display 0x00000200: DPCD 1.2, adapter CH7218 (OUI 2b02f0, HW 4.4, FW 112.40 / 0x70.0x28) -> HDMI
    CEC tunneling: yes, snooping, multiple logical addresses
    DRM connector: DP-1 (card 0)
    EDID: 512 bytes, manufacturer TCL, CEC physical address 2.0.0.0
1 CEC-capable adapter found
```

`CEC tunneling: yes` means your adapter is supported. The `DRM connector:` line
shows which display connector matched (used only to label log lines). See
[`adapters.md`](adapters.md) for known adapters and how to report yours.

**Also check that your kernel ships `serport` and `pulse8-cec`:**

```bash
modinfo -n serport pulse8-cec
```

This prints each module's path (or `(builtin)`) and fails if either is missing
— see [What each system needs](#what-each-system-needs).

<details>
<summary>Other ways to probe (after installing, from a checkout, or with Python)</summary>

**After installing:**

```bash
sudo nvidia-dp-cecd probe                            # /usr/local/bin, or /usr/bin from the Arch package
sudo /home/.nvidia-dp-cec/bin/nvidia-dp-cecd probe   # SteamOS
```

**From a git checkout** (after `pixi run build` or `make`):

```bash
sudo ./build/nvidia-dp-cecd probe
```

**With Python only** (`tools/nvaux-probe.py`, requires Python 3; probes GPU 0
only and prints raw DPCD bytes for `0x0000`, `0x0400`, `0x0500`, and
`0x3000`–`0x3004`; an odd first byte at `0x3000`, i.e. bit 0 set, means the
adapter supports CEC tunneling):

```bash
curl -fsSL https://raw.githubusercontent.com/TedVanderfeen/nvidia-dp-cec/main/tools/nvaux-probe.py | sudo python3 -
```

In a checkout: `sudo python3 tools/nvaux-probe.py`.

</details>

## The installer

One script installs, updates, and removes `nvidia-dp-cec` on SteamOS, Fedora
(including Atomic desktops), Debian, Ubuntu, Arch Linux, and CachyOS (Arch and
CachyOS users can also use the [`makepkg` package](#arch-linux-and-cachyos)).
Bazzite doesn't need it: its NVIDIA driver provides DisplayPort CEC itself
([below](#a-driver-with-its-own-cec-adapter)).

Run it as your desktop user (on SteamOS, `deck`), **not** with `sudo` — it
prompts for `sudo` for the privileged steps. If your account has no password
set yet (as on a fresh SteamOS install), the script offers to set a temporary
password (`nvidia-dp-cec`) for the run and clears it automatically on exit,
error, or Ctrl-C.

```bash
curl -fsSL https://raw.githubusercontent.com/TedVanderfeen/nvidia-dp-cec/main/packaging/install.sh | bash
```

Pass options after `bash -s --`. For example, preview everything without making
changes:

```bash
curl -fsSL https://raw.githubusercontent.com/TedVanderfeen/nvidia-dp-cec/main/packaging/install.sh | bash -s -- --dry-run
```

If you prefer to inspect the script first, download it and run it locally:

```bash
curl -fsSLO https://raw.githubusercontent.com/TedVanderfeen/nvidia-dp-cec/main/packaging/install.sh
less install.sh
bash install.sh [OPTIONS]
```

**How it chooses what to install:**

- **Downloaded on its own:** fetches the latest prebuilt x86_64 release tarball
  (`nvidia-dp-cec-x86_64.tar.gz`) and its `.sha256` from
  [GitHub Releases](https://github.com/TedVanderfeen/nvidia-dp-cec/releases),
  verifies the checksum, runs the installer inside the unpacked release, and
  deletes the temporary download. No compiler or toolchain is needed.
- **Run from an unpacked release** (`nvidia-dp-cec-<version>/packaging/install.sh`):
  installs that prebuilt release directly.
- **Run from a git checkout** (`./packaging/install.sh`): builds the checkout
  as it stands, uncommitted changes included ([Building from source](#building-from-source)).

| Option | Effect |
| --- | --- |
| `--dry-run` | Builds nothing and changes nothing; prints the plan, files, and every change it would make (still downloads when run standalone). |
| `--ref TAG` | Install release `TAG` (e.g. `v0.1.1`) instead of `latest`; with `--from-source`, a tag, branch, or commit (default `main`). |
| `--archive FILE` | Install from an already-downloaded `nvidia-dp-cec-x86_64.tar.gz` without network access; verifies `FILE.sha256` if present beside it. |
| `--from-source` | Download source instead of a prebuilt release and build it ([Building from source](#building-from-source)). |
| `--patch-cecd` | SteamOS, releases only: also install or update the [patched cecd](#patched-cecd) (default: off). |
| `--unpatch-cecd` | Only remove the [patched cecd](#patched-cecd) and go back to SteamOS's; installs and updates nothing. |
| `--user NAME` | Desktop user for [TV volume](#tv-volume) and the [patched cecd](#patched-cecd) (default: the user invoking the script). |
| `--probe` | Check kernel modules (`serport`, `pulse8-cec`) and run `nvidia-dp-cecd probe` (read-only; asks for `sudo`) without installing anything. |
| `--uninstall` | Remove everything ([Uninstalling](#uninstalling)). |

`--ref`, `--archive`, and `--from-source` apply only when running the standalone
script; the script inside a checkout or unpacked tarball always installs that
tree.

**What the installer does:**

1. Stops immediately if the running kernel lacks `serport` or `pulse8-cec`, if
   systemd is not running, or (outside SteamOS) if the Arch package
   `nvidia-dp-cec` is installed (update or remove that with `pacman`).
2. Installs the binary, helper scripts (`lib/`), WirePlumber template
   (`share/`), and `version` file atomically (write `.new`, then rename).
3. Installs and enables `nvidia-dp-cec-holder.service` and
   `nvidia-dp-cecd.service` in `/etc/systemd/system/`, adds the resume barrier
   drop-ins to the four systemd sleep services, and enables
   `nvidia-dp-cec-volume@USER.service` if `cec-audio-control` is installed.
4. Runs `restorecon` on SELinux-enabled systems (Fedora).
5. Starts or restarts services: if the holder's code or unit changed, it
   restarts `nvidia-dp-cec-holder.service` (re-creating `/dev/cecN` once);
   otherwise it restarts only `nvidia-dp-cecd.service` and `/dev/cecN` stays
   untouched.

**Install paths:**

| Part | SteamOS | Every other system |
| --- | --- | --- |
| Binary | `/home/.nvidia-dp-cec/bin/nvidia-dp-cecd` | `/usr/local/bin/nvidia-dp-cecd` |
| Scripts, volume template, `version` | `/home/.nvidia-dp-cec/{lib,share,version}` | `/usr/local/lib/nvidia-dp-cec/{lib,share,version}` |
| Units and resume barrier | `/etc/systemd/system/` (units see only `/home/.nvidia-dp-cec` read-only) | `/etc/systemd/system/` |

SteamOS replaces its root filesystem on every OS update and preserves only an
allowlist of `/etc`, so everything except the units lives in root-owned
`/home/.nvidia-dp-cec`. On Fedora Atomic desktops, `/usr/local` points to
writable `/var/usrlocal`, which survives image updates.

**Updating:** Run the install command again for the latest release (or
`git pull` and re-run `./packaging/install.sh` in a checkout). **OS and kernel
updates need no action** because nothing is built against the kernel.

### What each system needs

Every system needs `serport` and `pulse8-cec` in the running kernel. If
`modinfo -n serport pulse8-cec` fails, install the extra-modules package for
your running kernel:

| System | Install with | Extra kernel package if `modinfo` fails |
| --- | --- | --- |
| SteamOS | Installer | None (SteamOS's kernel includes both) |
| Fedora Atomic desktops | Installer | `modinfo` failing means the image's kernel lacks the modules |
| Bazzite | Not needed: its NVIDIA driver provides DisplayPort CEC itself ([below](#a-driver-with-its-own-cec-adapter)) | — |
| Fedora | Installer | `kernel-modules-$(uname -r)` (Cloud and minimal images omit it) |
| Debian | Installer | None (`linux-image` includes all modules) |
| Ubuntu | Installer | `linux-modules-extra-$(uname -r)` (cloud images omit it) |
| Arch Linux, CachyOS | [Arch package](#arch-linux-and-cachyos) or installer | None with Arch's `linux` or CachyOS kernels |

Only SteamOS has been tested on real GPU hardware ([Status](../README.md#status)).

### Building from source

Prebuilt releases exist for `x86_64` only; other architectures (or anyone who
prefers local builds) use `--from-source` or a git checkout.

- **SteamOS:** SteamOS ships no compiler, so the script builds inside a
  throwaway chroot (a tmpfs-backed overlay of `/`), installs `gcc`, `make`,
  `rust`, and `rust-musl` from Valve's repositories into the overlay, runs
  `make static`, and unmounts everything afterwards so nothing touches the root
  disk. If a build fails, its log is saved to `/tmp/nvidia-dp-cec-build.log`.
- **Other systems:** Builds as your user with `make static` if Rust's musl
  target is installed (Arch: `rust-musl`; rustup:
  `rustup target add "$(uname -m)-unknown-linux-musl"`), otherwise `make`
  (linked against glibc). Needs Rust 1.81+, `cargo`, `make`, and a C linker.

## Arch Linux and CachyOS

The Arch package builds from source with `makepkg` (requires `base-devel` and
`git`; `makepkg -s` installs `rust` and `check()` runs the host test suite). It
builds from committed `HEAD`, ignoring uncommitted changes.

```bash
git clone https://github.com/TedVanderfeen/nvidia-dp-cec
cd nvidia-dp-cec/packaging
makepkg -si
```

Use either the package or the installer, not both. Before switching from the
installer to the package, [uninstall](#uninstalling) the installer's copy first
so its units in `/etc/systemd/system/` do not shadow the package's units.

| Part | Path |
| --- | --- |
| Binary (dynamically linked) | `/usr/bin/nvidia-dp-cecd` |
| Service units | `/usr/lib/systemd/system/nvidia-dp-cec-holder.service`, `nvidia-dp-cecd.service` |
| Resume barrier | `/usr/lib/systemd/system/systemd-{suspend,hibernate,hybrid-sleep,suspend-then-hibernate}.service.d/90-nvidia-dp-cec.conf` |
| TV volume unit & template | `/usr/lib/systemd/system/nvidia-dp-cec-volume@.service`, `/usr/share/nvidia-dp-cec/` |
| Install scripts & pacman hook | `/usr/lib/nvidia-dp-cec/`, `/usr/share/libalpm/hooks/95-nvidia-dp-cec-restart.hook` |

**To update:** `git pull`, then `makepkg -si`. The pacman hook restarts the
holder only when its unit or holder build ID changed; otherwise it restarts only
`nvidia-dp-cecd` and keeps `/dev/cecN` alive. Manual equivalent:
`sudo /usr/lib/nvidia-dp-cec/restart.sh if-changed`.

## Verify the install

Check that both services are active and that `/dev/cec0` appeared (no `sudo`
needed on an active desktop session):

```bash
systemctl status nvidia-dp-cec-holder nvidia-dp-cecd
cec-ctl -d0
```

For detailed port mapping (which GPU display owns each `/dev/cecN`, and whether
a client has claimed it), run `status` as root:

```bash
sudo nvidia-dp-cecd status                            # /usr/local/bin or /usr/bin
sudo /home/.nvidia-dp-cec/bin/nvidia-dp-cecd status   # SteamOS
```

A healthy `status` output looks like:

```text
holder protocol 1.1 build 9c41d2e07a3b5f18
binary protocol 1.1 build 9c41d2e07a3b5f18
0000:01:00.0/0x00000200 node /dev/cec0 adapter serio1 pts 3 pa 2.0.0.0 daemon attached state live claimed
```

- `state live` means `/dev/cec0` is up and attached to the daemon.
- `claimed` means a CEC client (`cecd`, `cec-ctl --playback`, Kodi, etc.) has
  configured a logical address; `idle` means no client has configured it yet.

On SteamOS, open **Settings → Display** in Gaming Mode to enable or adjust
HDMI-CEC features (TV wake, TV standby, remote navigation, TV volume).

## What gets installed

Every install (installer or Arch package) sets up the same components from the
single `nvidia-dp-cecd` binary:

- `nvidia-dp-cec-holder.service` — loads `serport` and `pulse8-cec` and keeps an
  emulated Pulse-Eight dongle (`/dev/cecN`) per CEC-capable display.
- `nvidia-dp-cecd.service` — discovers NVIDIA DisplayPort displays and shuttles
  CEC frames over DP AUX.
- **Resume barrier drop-in** (`90-nvidia-dp-cec.conf` for `systemd-suspend`,
  `systemd-hibernate`, `systemd-hybrid-sleep`, and
  `systemd-suspend-then-hibernate`) — delays logind's resume notification until
  `cecd` has configured the re-created `/dev/cecN` (capped at 1.5 s) so `cecd`'s
  TV wake reaches the bus.
- `nvidia-dp-cec-volume@.service` — manages the SteamOS WirePlumber drop-in for
  [TV volume](#tv-volume).

## SteamOS notes

### Patched cecd

`cecd` is the SteamOS service that turns Steam's HDMI-CEC settings and the TV
remote's keys into CEC messages. Each `nvidia-dp-cec` release holds a build of
Valve's `cecd` 0.4.0 with fixes for problems seen with TVs. It is optional, and
installed only with `--patch-cecd`:

```bash
curl -fsSL https://raw.githubusercontent.com/TedVanderfeen/nvidia-dp-cec/main/packaging/install.sh | bash -s -- --patch-cecd
```

What it changes:

- Remote keys arrive at once while the PC is waking the TV, instead of late and
  all together, and a key whose release message gets lost doesn't stay pressed.
- After a resume, the TV is woken first, and again if it doesn't answer.
- When the PC goes to sleep, it waits until the TV's standby message is sent.
- The TV is told the PC's name when it comes up, so its input list shows it.
- The PC says that it is the active source, or no longer is, only when that is
  true, also behind a receiver or an HDMI switch with CEC. So it doesn't
  interfere when the TV shows another device.
- `cecd` keeps closer to the CEC specification in what it answers and refuses.
- `cecd` keeps working after a burst of system messages, and stops using CPU
  time after a short key press.

Steam's HDMI-CEC settings and files under `~/.config/cecd/` work as before.

- **SteamOS's files stay untouched.** The patched `cecd` lives in
  `/home/.nvidia-dp-cec/cecd/`, and a drop-in for `cecd.service`
  (`/etc/systemd/user/cecd.service.d/90-nvidia-dp-cec.conf`) starts it. An
  entry in `/etc/atomic-update.conf.d/` makes SteamOS updates keep the drop-in.
- **To update it**, pass `--patch-cecd` again when updating `nvidia-dp-cec`.
  Without the option, the installer leaves the installed one as it is.
- **SteamOS's `cecd` takes over by itself** when a SteamOS update brings a
  version newer than the patched one, or when the patched one doesn't run on
  that system. Update with `--patch-cecd` then; if the latest release still has
  an older `cecd`, please
  [open an issue](https://github.com/TedVanderfeen/nvidia-dp-cec/issues).
- **Which one is in use:** the installer says it at the end, `cecd` logs it when
  it starts (`journalctl --user -u cecd -g '^cecd:'`), and so does the last line
  of `sudo /home/.nvidia-dp-cec/bin/nvidia-dp-cecd status`.
- **To go back** to SteamOS's `cecd`, run the installer with `--unpatch-cecd`.
  It removes the patched `cecd` and changes nothing else. `--uninstall` removes
  it as well.

Problems with the patched `cecd` belong in
[this project's issues](https://github.com/TedVanderfeen/nvidia-dp-cec/issues),
not Valve's. It is free software under the LGPL-2.1-or-later: each release has
its source as `cecd-nvidia-dp-cec-source.tar.xz`, and the licenses of
everything in it are in `/home/.nvidia-dp-cec/cecd/LICENSES`.

### TV volume

SteamOS's WirePlumber profile routes HDMI volume changes to `cec-audio-control`
only for AMD HDMI audio (`HDA ATI HDMI`). `nvidia-dp-cec` ships a matching
WirePlumber drop-in for NVIDIA HDMI audio (`HDA NVidia`). This applies only when
`cec-audio-control` is installed (SteamOS, or Valve's packages elsewhere).

- Because the drop-in fixes the PC's HDMI output at 100% and forwards volume
  steps over CEC, it must not remain active if CEC is unavailable.
  `nvidia-dp-cec-volume@USER.service` writes it at boot only when
  `nvidia-dp-cec-holder.service` is enabled and the kernel has `pulse8-cec`,
  removes it otherwise or on stop, and restarts WirePlumber.
- Location: `/run/wireplumber/wireplumber.conf.d/90-nvidia-dp-cec-volume.conf`
  on SteamOS (rebuilt at every boot), or
  `/etc/wireplumber/wireplumber.conf.d/90-nvidia-dp-cec-volume.conf` elsewhere.
- The drop-in targets one user's `cec-audio-control` socket, so enable only one
  instance.

The installer enables `nvidia-dp-cec-volume@USER.service` automatically when
`cec-audio-control` is present. With the Arch package, enable it manually:

```bash
sudo systemctl enable --now nvidia-dp-cec-volume@USER.service
```

Uninstalling stops and disables every instance and removes the drop-in.

### TV off suspends the PC

With `cecd` running on SteamOS, turning off the TV with its remote broadcasts
`<Standby>`, and `cecd` suspends the PC (your controller can wake it again).
That is `cecd`'s default setting, not `nvidia-dp-cec`'s.

To keep the PC awake when turning off the TV, disable **Sleep when turning off
the TV** in Steam's HDMI-CEC settings. Without Steam (`cecd` standalone), set
`allow_standby = false` in a drop-in under `~/.config/cecd/config.d/` and
restart `cecd`:

```toml
# ~/.config/cecd/config.d/no-standby.toml
allow_standby = false
```

### Multiple HDMI displays on SteamOS

Because `pulse8-cec` cannot report DRM connector metadata, `cecd` picks the
physical address itself from connected HDMI EDIDs. One TV plus plain DisplayPort
monitors works automatically, because DisplayPort monitors have no HDMI physical
address.

If you have **two or more HDMI displays** (for example, a TV and an HDMI
monitor, or two TVs), `cecd` cannot tell which EDID belongs to `/dev/cec0` and
leaves the adapter unusable unless you pin the TV's physical address in `cecd`.

1. Find the TV's physical address from `probe` or `status` (e.g. `2.0.0.0`).
2. Create a `cecd` drop-in as your desktop user (e.g. `deck`):

   ```bash
   mkdir -p ~/.config/cecd/config.d
   cat <<'EOF' > ~/.config/cecd/config.d/physical-address.toml
   physical_address = "2.0.0.0"
   EOF
   systemctl --user restart cecd
   ```

Replace `2.0.0.0` with the physical address reported for your TV. (This setting
applies to every CEC adapter `cecd` manages, so it covers one TV + HDMI
monitors, not two simultaneous CEC TVs.)

## Using `/dev/cecN` outside SteamOS

Without `cecd` running, `/dev/cec0` starts with the TV's physical address set
from EDID (`2.0.0.0`, etc.) and no logical address claimed (`idle` in `status`).

- **Kodi / `libcec`:** `libcec`'s Linux CEC backend reads the physical address
  that `nvidia-dp-cecd` sets and claims a logical address automatically. Make
  sure Kodi runs in an active desktop session (so udev grants `uaccess`
  permissions on `/dev/cecN`), or add a udev rule granting your user/group
  access to `SUBSYSTEM=="cec"`.
- **`cec-ctl` (from `v4l-utils`):** Claim a logical address once, then send
  commands:

  ```bash
  cec-ctl -d0 --playback                          # claim a playback logical address
  cec-ctl -d0 --to 0 --give-device-power-status   # query the TV's power state
  cec-ctl -d0 --to 0 --image-view-on              # wake the TV
  cec-ctl -d0 --to 0 --standby                    # put the TV in standby
  ```

## Changing how the daemon runs

Extra options for `nvidia-dp-cecd run` go in `NVDPCECD_OPTS` via a systemd
drop-in (same on every distro):

```bash
sudo systemctl edit nvidia-dp-cecd.service
```

Add:

```ini
[Service]
Environment="NVDPCECD_OPTS=--unregister-delay 1000"
```

Keep the double quotes (without them, systemd splits on spaces into separate
variables); combine multiple options inside the same pair of quotes. Apply with:

```bash
sudo systemctl restart nvidia-dp-cecd
```

`/dev/cecN` stays alive across the restart. To remove the override later, run
`sudo systemctl revert nvidia-dp-cecd` and restart the service.

### Keeping `/dev/cecN` while the display is gone

`--unregister-delay SECONDS` controls how long the daemon keeps a display's
`/dev/cecN` after RM last reported it connected:

- `60` (default): wait 60 seconds before removing `/dev/cecN`.
- `0`: remove at the next scan.
- `1000` or higher (or `never`): keep `/dev/cecN` indefinitely (matching
  `drm_dp_cec_unregister_delay` in `drm_dp_cec.c`).

While the display is gone, `/dev/cecN` has an invalid physical address
(`f.f.f.f`) and `drivers/media/cec` refuses transmits until the display returns.
The daemon logs the active setting on startup (`unregister delay 60 s` or
`never`).

### Monitoring all CEC traffic

By default `/dev/cecN` receives only frames addressed to this PC and broadcasts,
because `pulse8-cec` does not notify userspace when `cec-ctl -M` (monitor-all)
is started. Passing `--snoop` in `NVDPCECD_OPTS` enables the adapter's snooping
bit whenever tunneling is enabled so `cec-ctl -M` sees traffic between other
devices (other applications, including `cecd`, still receive only their own and
broadcast frames). Other devices' traffic appears only while the TV is on. Use
for debugging only and revert afterwards.

### Debug logging

Set `Environment="NVDPCECD_OPTS=-v"` in the drop-in and restart
`nvidia-dp-cecd`. Debug logs include tunneling and snoop toggles, logical
address masks, hex TX/RX frames, transmit results, DP IRQ wakeups, and RM calls
per minute. Revert the drop-in afterwards.

## Uninstalling

- **Installed with `install.sh`:**

  ```bash
  curl -fsSL https://raw.githubusercontent.com/TedVanderfeen/nvidia-dp-cec/main/packaging/install.sh | bash -s -- --uninstall
  ```

  (Or `bash install.sh --uninstall` with a local script; add `--dry-run` to
  preview. When run standalone outside a tree, the script fetches a release
  first or takes `--archive FILE`.)

  This stops and disables every `nvidia-dp-cec-volume@*` instance (removing the
  WirePlumber drop-in), stops and disables `nvidia-dp-cecd` and
  `nvidia-dp-cec-holder` (removing every `/dev/cecN`), deletes the units, resume
  barrier drop-ins, and installed files (`/home/.nvidia-dp-cec` on SteamOS;
  `/usr/local/bin/nvidia-dp-cecd` and `/usr/local/lib/nvidia-dp-cec` elsewhere),
  puts SteamOS's `cecd` back if the [patched one](#patched-cecd) is installed,
  and unloads `pulse8-cec` and `serport` if unused.

- **Installed with the Arch package:**

  ```bash
  sudo pacman -R nvidia-dp-cec
  ```

  This stops and disables the volume instances and both services and removes the
  resume barrier. `pulse8-cec` and `serport` stay loaded until reboot or
  `sudo modprobe -r pulse8-cec serport`.

Any manual `systemctl edit` drop-in stays behind; remove it first with
`sudo systemctl revert nvidia-dp-cecd`.

## Troubleshooting

Start by checking service state and logs:

```bash
systemctl status nvidia-dp-cec-holder nvidia-dp-cecd   # both active?
sudo nvidia-dp-cecd status                             # ports, /dev/cecN, serioN, physical address
journalctl -b -u nvidia-dp-cec-holder                  # port creation/removal, suspend/resume
journalctl -b -u nvidia-dp-cecd                        # driver, displays, adapters, errors
journalctl -b -u systemd-suspend -g 'resume barrier'   # what the resume barrier waited for
cec-ctl -d0                                            # kernel view of /dev/cec0
systemctl status 'nvidia-dp-cec-volume@*'              # TV volume drop-in
```

(On SteamOS, replace `nvidia-dp-cecd` with
`/home/.nvidia-dp-cec/bin/nvidia-dp-cecd`.)

<details>
<summary>Healthy output: <code>status</code> and service logs</summary>

`status` prints the running holder's protocol/build ID, this binary's
protocol/build ID, and one line per port:

```text
holder protocol 1.1 build 9c41d2e07a3b5f18
binary protocol 1.1 build 9c41d2e07a3b5f18
0000:01:00.0/0x00000200 node /dev/cec0 adapter serio1 pts 3 pa 2.0.0.0 daemon attached state live claimed
```

The port key is `<PCI address>/<RM display id>` (matching `probe`). A `state`
other than `live` means the port is waiting to re-create `/dev/cecN` after
suspend.

Healthy holder log:

```text
holder protocol 1.1 build 9c41d2e07a3b5f18 on /run/nvidia-dp-cec/holder.sock
the daemon connected; 0 port(s) to re-open
0000:01:00.0/0x00000200: Pulse-Eight emulation on /dev/pts/3 (handle 1)
0000:01:00.0/0x00000200: /dev/cec0 on serio1 (pts 3)
```

Healthy daemon log:

```text
nvidia-dp-cecd running (NVIDIA driver 620.85.02, holder protocol 1.1, unregister delay 60 s)
NVIDIA DP-1: GPU 0000:01:00.0 display 0x200, DRM card0 connector DP-1
NVIDIA DP-1: holder port new
NVIDIA DP-1: physical address 2.0.0.0 (TCL)
NVIDIA DP-1: /dev/cec0
```

Lines about an adapter start with its name (`NVIDIA DP-1:`, or `NVIDIA DP 0x200:`
without a DRM connector match); lines about tunneling registers and polling
start with `GPU 0000:01:00.0 display 0x200:`. When the daemon stops, the holder
keeps every `/dev/cecN` (`keeping 1 port(s)`); on restart, the daemon re-attaches
(`holder port kept; its adapter's state follows`). On suspend, the holder logs
`the serio port died`, then `registering again, N ms after the death` after
wake-up.

</details>

### Service & startup issues

- **`nvidia-dp-cec-holder.service` fails with `modprobe: FATAL: Module pulse8-cec not found`:**
  Your running kernel lacks `pulse8-cec` (`CONFIG_USB_PULSE8_CEC`) or `serport`.
  Install your distro's extra kernel modules package or boot a kernel that
  includes them ([What each system needs](#what-each-system-needs)).
- **At boot, daemon logs `/dev/nvidiactl does not exist yet; waiting up to 30 s`:**
  Normal — the daemon started before the NVIDIA driver finished creating its
  device nodes and proceeds as soon as they appear.
- **Daemon exits with status `4` (systemd retries from 2 s up to 60 s):**
  Transient not-ready condition. Check `journalctl -b -u nvidia-dp-cecd`:
  `/dev/nvidiactl` missing after 30 s means the NVIDIA driver isn't loaded;
  `no usable NVIDIA GPU with a display yet` means no GPU drives a display yet;
  `holder /run/nvidia-dp-cec/holder.sock` missing means
  `nvidia-dp-cec-holder.service` isn't running.
- **Daemon exits with status `2` and stays stopped:**
  Permanent setup error (`must run as root`, NVIDIA driver older than 535, or
  `no NVIDIA GPU found`). Fix the cause and run
  `sudo systemctl start nvidia-dp-cecd`.
- **Daemon exits with status `3` (`it speaks protocol X.Y`):**
  An older holder is still running after an upgrade. Run
  `sudo systemctl restart nvidia-dp-cec-holder` (re-creates `/dev/cecN` once).

### Adapter & display issues

- **No `/dev/cecN` appears for a connected display:**
  Run [`probe`](#check-your-adapter) to confirm the adapter reports
  `CEC tunneling: yes`, and check that both systemd units are active.
- **<a id="a-driver-with-its-own-cec-adapter"></a>`probe` shows "NVIDIA driver's own CEC adapter", or the daemon logs "the NVIDIA driver has its own DisplayPort CEC adapter":**
  The NVIDIA driver provides DisplayPort CEC itself (negativo17's
  `nvidia-kmod`: Bazzite, and Fedora with negativo17's repository). Use the
  `/dev/cecN` it names, and
  [uninstall](#uninstalling) `nvidia-dp-cec`. Until then the daemon leaves
  that GPU's adapters to the driver, and once every GPU is left to it, both
  `nvidia-dp-cecd.service` and `nvidia-dp-cec-holder.service` stop
  (inactive, not failed) after the daemon logs "the NVIDIA driver provides
  DisplayPort CEC itself on every GPU: nothing to do, exiting".
- **`/dev/cecN` disappears after the TV has been in standby for a while:**
  Some TVs drop HDMI hot-plug detect in standby, so RM reports the display
  disconnected and the daemon removes `/dev/cecN` after 60 s. Increase or
  disable the timeout with
  [`--unregister-delay`](#keeping-devcecn-while-the-display-is-gone).
- **`cec-ctl -M` only shows traffic to and from this PC:**
  Enable [`--snoop`](#monitoring-all-cec-traffic) temporarily while debugging.

### SteamOS & `cecd` issues

- **`cecd` ignores `/dev/cecN` with `EACCES: Permission denied`:**
  The node was created while no session was active on `seat0` (so udev did not
  add a `uaccess` ACL), and `cecd` 0.3.0 never retries. Restart `cecd` as your
  desktop user: `systemctl --user restart cecd`.
- **`cecd` sets the wrong physical address (or `f.f.f.f`) with multiple HDMI displays:**
  Pin the TV's address in `~/.config/cecd/config.d/` — see
  [Multiple HDMI displays on SteamOS](#multiple-hdmi-displays-on-steamos).
- **No "TV volume" option in Steam:**
  Check `systemctl status 'nvidia-dp-cec-volume@*'` and confirm
  `nvidia-dp-cec-holder.service` is enabled at boot ([TV volume](#tv-volume)).

### TV & suspend issues

- **TV does not wake on the first request right after going to standby:**
  Some TVs (such as TCL models) ignore or get stuck on a wake request sent
  within ~15 s of entering standby; sending a second wake brings the TV on.

## Other systems

The installer requires systemd. On other systemd-based distributions without
using `install.sh`, a manual install needs:

- a kernel with `serport` and `pulse8-cec` ([Requirements](../README.md#requirements));
- the `nvidia-dp-cecd` binary (`make static` produces a single static binary;
  see [`development.md`](development.md#building));
- `packaging/nvidia-dp-cec-holder.service` and
  `packaging/nvidia-dp-cecd.service` with `@DAEMON@` replaced by the binary
  path, both enabled;
- `packaging/90-nvidia-dp-cec.conf` with `@DAEMON@` replaced, installed as a
  drop-in for `systemd-suspend`, `systemd-hibernate`, `systemd-hybrid-sleep`,
  and `systemd-suspend-then-hibernate.service`.
