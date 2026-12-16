# Installing

Requirements (kernel, NVIDIA driver, adapter, toolchain) are in the
[README](../README.md#requirements). How the parts fit together, and building
by hand: [`development.md`](development.md). Both installs build from the
checkout's committed `HEAD`; uncommitted changes are left out.

## Check your adapter

Many DisplayPort→HDMI adapters don't pass CEC through. The helper's `probe`
command reports, read-only, whether yours does; it needs root, because RM's
AUX control, `NV0073_CTRL_CMD_DP_AUXCH_CTRL`, is privileged:

```bash
make
sudo ./build/nvidia-dp-cec-helper probe
```

```
NVIDIA driver 620.85.02
GPU 0000:01:00.0 [10de:2d05]
  DP display 0x00000200: DPCD 1.2, adapter CH7218 (OUI 2b02f0, HW 4.4, FW 112.40 / 0x70.0x28) -> HDMI
    CEC tunneling: yes, snooping, multiple logical addresses
    EDID: 512 bytes, manufacturer TCL, CEC physical address 2.0.0.0
1 CEC-capable adapter found
```

`CEC tunneling: yes` means the adapter works. Without a Rust toolchain,
`sudo python3 tools/nvaux-probe.py` prints the raw DPCD bytes instead: receiver
capabilities (`0x0000`), sink and branch OUI/ID (`0x0400`, `0x0500`) and
`0x3000`–`0x3004`; bit 0 of `0x3000` set means the adapter tunnels CEC.

## GPU access

Each machine uses one of the module's two ways to reach the GPU, chosen once
at install time from the NVIDIA driver and the kernel (the rule is in the
README's requirements); the module never switches by itself. Kernel GPU
access is the module alone (`gpu_access=kernel`); userspace GPU access adds
the helper and its systemd service (`gpu_access=userspace`).

- **Arch:** `nvidia-dp-cec-check` prints the decision for every installed
  kernel and whether `nvidia-dp-cec-helper` is installed exactly when needed:

  ```
  7.3.7-2-cachyos: gpu_access=kernel: open NVIDIA driver 620.85.02, branch 620 supported, no kernel CFI
  Configured: gpu_access=kernel, as needed.
  ```

  `90-nvidia-dp-cec-check.hook` runs it at the end of every pacman
  transaction that installs, upgrades or removes an `nvidia*` package, after
  DKMS has built the module, so switching between the open and the closed
  NVIDIA driver, or to another branch, tells you whether to install or remove
  `nvidia-dp-cec-helper`.
- **SteamOS:** `packaging/steamos/install.sh` decides each time it runs and
  prints the same reason; `--gpu-access kernel` or `--gpu-access userspace`
  overrides it. Run it again after an NVIDIA driver update.

## SteamOS

```bash
git clone https://github.com/TedVanderfeen/nvidia-dp-cec ~/nvidia-dp-cec
cd ~/nvidia-dp-cec
packaging/steamos/install.sh --dry-run
packaging/steamos/install.sh
```

Run it as `deck`; it asks for sudo for the install steps (set a password
with `passwd` first if you have none). It needs network access and about
1 GB in `~/.cache` and `~/.local/share/containers`. `--dry-run` builds,
then prints the package's files, the GPU access path and every change, and
changes nothing.

SteamOS has no kernel headers or toolchain, replaces its root filesystem on
every update, and keeps only an allowlist of `/etc`. The script:

- downloads Valve's `linux-neptune-*-headers` package for the running kernel
  (`--kver` and `--headers` build for another kernel);
- builds the module and a static helper in a rootless podman container, with
  the same `packaging/PKGBUILD` as the Arch packages (`--refresh-image`
  rebuilds the container from a newer Arch Linux image, for when a build
  fails months after the first one);
- installs them under `/home/.nvidia-dp-cec` (which survives updates):
  `bin/` (the helper), `lib/` (the scripts from `packaging/lib/`),
  `modules/<kernel>/` (the module, keeping one older kernel's for the boot
  menu's previous SteamOS version), `share/` (the volume drop-in) and
  `gpu_access.env` (the chosen path); its units go to `/etc/systemd/system`:
  `nvidia-dp-cec-load.service` loads the module at boot with that path,
  `nvidia-dp-cec-helper.service` runs the helper (userspace GPU access
  only), and `nvidia-dp-cec-volume@deck.service` handles
  [TV volume](#tv-volume);
- stops cecd, cec-audio-control and the helper, unloads the old module, loads
  the new one, and starts them again.

To update, pull the new version and run `packaging/steamos/install.sh`
again.

Upgrading from an install made in the podman container: the script removes
the `localhost/nvidia-dp-cec-build` image, but not untagged older builds of
it, which carry no label to find them by. Check `podman images --filter
dangling=true` for them (about 1 GB each, based on Arch Linux), then remove
every untagged image with `podman image prune`.

**After a SteamOS update that brings a new kernel, run
`packaging/steamos/install.sh` again.** Until then the module does not load
(`systemctl status nvidia-dp-cec-load` shows a failed assertion), CEC is off,
and `nvidia-dp-cec-volume@deck` writes no WirePlumber drop-in, so the volume
stays on the PC's HDMI output. The script downloads the new headers,
rebuilds, and picks the GPU access path again in case the update changed the
NVIDIA driver. The SteamOS update does not run it.

## Arch Linux

Needs `base-devel`, `git`, `dkms` and the headers package of every kernel
you boot (`linux-headers`, `linux-lts-headers`, `linux-cachyos-headers`, …).
`makepkg -s` installs the rest of the build dependencies (`rust`). It builds
two packages:

|Package|Install|Contents|
|---|---|---|
|`nvidia-dp-cec-dkms`|Always|The module's source for DKMS, which builds it for every installed kernel with `CONFIG_RUST=y` and again on every kernel update; loading at boot (`modules-load.d`); `nvidia-dp-cec-check` and `90-nvidia-dp-cec-check.hook`; `95-nvidia-dp-cec-swap.hook`; `nvidia-dp-cec-volume@.service`|
|`nvidia-dp-cec-helper`|Only where `nvidia-dp-cec-check` says so|The helper; its hardened `nvidia-dp-cec-helper.service`, which a udev rule starts when the module creates `/dev/nvidia-dp-cec`; `gpu_access=userspace` in `/usr/lib/modprobe.d/nvidia-dp-cec-helper.conf`. It requires the `nvidia-dp-cec-dkms` built with it|

```bash
git clone https://github.com/TedVanderfeen/nvidia-dp-cec
cd nvidia-dp-cec/packaging
makepkg -s                                                  # builds both packages
sudo pacman -U "$(makepkg --packagelist | grep /nvidia-dp-cec-dkms-)"
# only if nvidia-dp-cec-check (printed by pacman) says so:
sudo pacman -U "$(makepkg --packagelist | grep /nvidia-dp-cec-helper-)"
sudo modprobe nvidia_dp_cec                                 # or reboot
```

The DKMS build uses the kernel's exact rustc, extracted into
`/var/cache/nvidia-dp-cec/toolchains/` (about 400 MB per rustc release)
from pacman's package cache, or from the Arch Linux Archive when the cache
lacks it, after checking the package signatures against pacman's keyring.
Toolchains no installed kernel needs are deleted.

To update, `git pull`, then `makepkg -s` and `pacman -U` the same packages
as before. When the module is loaded and has changed (a new version, or the
helper package installed or removed), a pacman hook
(`95-nvidia-dp-cec-swap.hook`) swaps it in place, stopping cecd,
cec-audio-control and the helper while it does and starting them again. By
hand: `sudo /usr/lib/nvidia-dp-cec/swap.sh reload-if-changed`.

## TV volume

SteamOS's WirePlumber profile sends HDMI volume changes to `cec-audio-control`
only for AMD's HDMI audio card (`HDA ATI HDMI`). A WirePlumber drop-in sets
the same properties for the NVIDIA HDMI audio card (`HDA NVidia`). It
matters only with `cec-audio-control` installed (SteamOS, or Valve's
packages elsewhere).

- The drop-in fixes the PC's HDMI output at full volume and sends volume
  changes to the TV through `cec-audio-control`, which only works over CEC,
  so it must not outlive the module. `nvidia-dp-cec-volume@USER.service`
  writes it at boot only if `nvidia_dp_cec` is loaded, removes it otherwise
  and when stopped, and restarts WirePlumber, which reads drop-ins only when
  it starts.
- It is system-wide, `/etc/wireplumber/wireplumber.conf.d/90-nvidia-dp-cec-volume.conf`
  (on SteamOS under `/run/wireplumber`, which SteamOS rebuilds at every
  boot).
- Like Valve's own profile, it names one user's cec-audio-control socket, so
  the unit is a template instance per user; enable one.

SteamOS: the install script enables it for `deck` (`--user NAME` for
another desktop user). Arch: enable it yourself:

```bash
sudo systemctl enable --now nvidia-dp-cec-volume@USER.service
```

Uninstalling stops and disables every instance, which removes the drop-in.

## TV off suspends the PC

With cecd running (SteamOS), turning the TV off with its own remote makes the
TV broadcast `<Standby>`, and cecd suspends the PC; the controller wakes it.
That is cecd's behaviour, not the module's. To keep the PC running when
the TV goes off, turn off **Sleep when turning off the TV** in Steam's
settings, under HDMI CEC. Steam writes it to cecd as `allow_standby`;
without Steam (cecd alone), set `allow_standby = false` in a file under
`~/.config/cecd/config.d/`.

## Secure Boot

A kernel either requires module signatures, refusing unsigned modules and
modules signed with a key it doesn't trust, or loads unsigned modules and
marks itself tainted (taint flag `E`). It requires them when:

- `module.sig_enforce` is on (`cat /sys/module/module/parameters/sig_enforce`
  prints `Y`): kernels built with `CONFIG_MODULE_SIG_FORCE`, booted with
  `module.sig_enforce=1`, or with Secure Boot on and an IMA architecture
  policy (Bazzite, Ubuntu); or
- kernel lockdown is in `integrity` or `confidentiality` mode
  (`cat /sys/kernel/security/lockdown`), which some kernels (Ubuntu) turn on
  with Secure Boot.

Secure Boot alone (`mokutil --sb-state`) doesn't decide it: CachyOS's and
SteamOS's kernels load unsigned modules, tainting, with Secure Boot on. Where
unsigned modules load, the SteamOS script and `nvidia-dp-cec-check` only note
that the module taints the kernel.

When a kernel the module is built for refuses unsigned modules and there is
no enrolled key to sign it with, the module would not load, so the SteamOS
script and the Arch package build stop before changing anything, and
`nvidia-dp-cec-check` exits with status 3. The key (and `mokutil`) is only
checked in that case. With Secure Boot on, the message is:

```text
Secure Boot is enabled on this machine but you do not have enrolled signing keys, aborting install. Please see docs/install.md for instructions on generating and enrolling Secure Boot keys for kernel module signing.
```

With Secure Boot off (a kernel that enforces signatures by itself), it starts
"Kernel module signing is enforced on this machine" instead.

### Generating and enrolling a signing key

These steps use a Machine Owner Key (MOK), which shim and MokManager load.
Machines that boot with their own Secure Boot keys instead of shim (for
example set up with `sbctl`) don't use the MOK list; there the key has to be
trusted another way.

1. Generate a key and a certificate (DER, which `mokutil` needs), once:

   ```bash
   openssl req -new -x509 -newkey rsa:2048 -nodes -days 36500 \
       -subj "/CN=nvidia-dp-cec module signing/" -keyout MOK.priv -outform DER -out MOK.der
   ```

   Keep `MOK.priv` private.
2. Enroll the certificate:

   ```bash
   sudo mokutil --import MOK.der    # asks for a one-time password
   ```

   Reboot. MokManager starts before the system: choose *Enroll MOK*,
   *Continue*, *Yes*, enter that password, and reboot.
3. Check that it is enrolled; the install runs the same check (without
   `mokutil`, as on SteamOS, it looks for the certificate in the firmware's
   MOK list, `MokListRT`, itself):

   ```bash
   mokutil --test-key MOK.der       # "MOK.der is already enrolled"
   ```

4. Point the build at the key:
   - **SteamOS:** pass it on every install:
     `packaging/steamos/install.sh --sign-key MOK.priv --sign-cert MOK.der`.
   - **Arch:** DKMS signs the modules it builds with the key in its
     configuration, by default its own `/var/lib/dkms/mok.key` and
     `mok.pub`. Point it at your key:

     ```bash
     sudo install -Dm 0600 MOK.priv /etc/dkms/nvidia-dp-cec.key
     sudo install -Dm 0644 MOK.der /etc/dkms/nvidia-dp-cec.der
     sudo install -d /etc/dkms/framework.conf.d
     printf 'mok_signing_key=/etc/dkms/nvidia-dp-cec.key\nmok_certificate=/etc/dkms/nvidia-dp-cec.der\n' |
         sudo tee /etc/dkms/framework.conf.d/nvidia-dp-cec.conf
     ```

     Or enroll DKMS's own certificate instead
     (`sudo mokutil --import /var/lib/dkms/mok.pub`). Then build and install
     the packages.

On such kernels nvidia.ko and the other NVIDIA modules need a trusted
signature too.

## Uninstalling

- **SteamOS:** `packaging/steamos/uninstall.sh` (`--dry-run` shows what it
  would do). It stops cecd, cec-audio-control and the helper, unloads the
  module, disables the volume instances (removing the drop-in) and the
  units, and deletes `/home/.nvidia-dp-cec`, the units in
  `/etc/systemd/system`, the build cache in `~/.cache/nvidia-dp-cec` and the
  build container image.
- **Arch:** `sudo pacman -R nvidia-dp-cec-helper nvidia-dp-cec-dkms`. DKMS
  removes the built modules, the volume instances are disabled (removing the
  drop-in), and `/var/cache/nvidia-dp-cec` is deleted. The loaded module
  stays until reboot or `sudo modprobe -r nvidia_dp_cec`. Removing only
  `nvidia-dp-cec-helper` switches to kernel GPU access, and
  `95-nvidia-dp-cec-swap.hook` reloads a loaded module.

## Troubleshooting

Where to look:

```bash
journalctl -k -g nvidia_dp_cec                 # the module: GPU access path, GPUs, adapters, refusals
cec-ctl -d0                                    # /dev/cec0: name NVIDIA DP-1, DRM connector, physical address
sudo cat /sys/kernel/debug/cec/cec0/status     # the CEC core's status of /dev/cec0, then the adapter chip: OUI, ID, HW and FW revision
journalctl -u nvidia-dp-cec-helper             # the helper (userspace GPU access)
systemctl status nvidia-dp-cec-load            # SteamOS: loading at boot
systemctl status 'nvidia-dp-cec-volume@*'      # TV volume drop-in
nvidia-dp-cec-check                            # Arch: GPU access decision, packages as needed?
dkms status nvidia-dp-cec                      # Arch: built for which kernels
```

In the kernel log, the module's first line names the path:
`using kernel GPU access (NVIDIA driver 620.85.02)` or
`using userspace GPU access: /dev/nvidia-dp-cec waits for nvidia-dp-cec-helper …`.
Registration lines begin with the adapter's name (`NVIDIA DP-1:`); lines
about an adapter's tunneling registers and polling begin with its GPU and
display, `GPU 0000:01:00.0 display 0x200:` (for example
`… adapter lost its CEC state, re-armed`), and so does a failed
registration, with the errno as a number
(`… registering the CEC adapter failed (-12)`).

Common failures:

|Symptom|Cause and fix|
|---|---|
|SteamOS: `nvidia-dp-cec-load` failed its assertion|A new kernel from a SteamOS update: run `packaging/steamos/install.sh` again|
|The module refuses to load: `EPERM` (proprietary taint), `ENOENT` (nvidia.ko not loaded, or without a GPL-only `nvidia_get_rm_ops()`: the closed driver, or the open one before 565), `EOPNOTSUPP` (an NVIDIA branch outside `modinfo -F nvidia_branches`, or a kCFI kernel)|Kernel GPU access can't run on this NVIDIA driver or kernel; the log line `gpu_access=kernel: kernel GPU access can't run: …` names the cause. SteamOS: run the install script again. Arch: run `nvidia-dp-cec-check` and install `nvidia-dp-cec-helper` if it says so|
|The module refuses to load with `EINVAL`: `invalid gpu_access="…"`|A wrong `gpu_access` value in `/etc/modprobe.d` or on the command line: only `kernel` and `userspace` exist|
|The module refuses to load for its signature|See [Secure Boot](#secure-boot)|
|No `/dev/cecN`, and the log says it waits for a GPU|At boot the module can load before nvidia-drm has opened the GPU; it checks again every 5 s and sets the GPU up when it appears|
|No `/dev/cecN` on a connected display|The adapter doesn't tunnel CEC ([probe](#check-your-adapter) it), or, with userspace GPU access, the helper isn't running (`journalctl -u nvidia-dp-cec-helper`)|
|The helper exits with status 2 and restarts every 5 s|`no usable NVIDIA GPU with a display`: none attached yet. `/dev/nvidia-dp-cec: No such file or directory (os error 2) (is nvidia-dp-cec.ko loaded?)`: the module isn't loaded with `gpu_access=userspace`|
|The helper logs `module rejected interface version 2`|Module and helper come from different builds: install both again from the same checkout|
|`/dev/cecN` without DRM connector info|A newly connected display gets 10 s for nvidia-drm to show its EDID; after that it registers without the connector and registers again once the connector appears|
|`rmmod` says the module is in use|cecd or cec-audio-control holds `/dev/cecN` open: stop them first (the install scripts and `95-nvidia-dp-cec-swap.hook` do this). Unload `nvidia_dp_cec` before `nvidia`|
|No "TV volume" in Steam|The volume instance isn't enabled, or the module wasn't loaded at boot (`systemctl status 'nvidia-dp-cec-volume@*'`)|
|The TV doesn't come on after a wake request|Some TVs (for example TCL) get stuck powering on when told to wake while still going into standby, up to about 15 s after it; a second wake request brings it on|
|`/dev/cecN` goes away and comes back when the TV goes into standby, and cecd or Kodi lose it|The TV drops the HDMI hot-plug signal in standby, so RM reports the display disconnected, and the module unregisters `/dev/cecN` 5 s later. See [Keeping `/dev/cecN` while the display is gone](#keeping-devcecn-while-the-display-is-gone)|

### Keeping `/dev/cecN` while the display is gone

The `unregister_delay` module parameter sets how many seconds `/dev/cecN`
stays registered after RM last reported its display connected: 5 by
default, 0 to unregister at the next scan, 1000 or more never to unregister
(the meaning of `drm_dp_cec_unregister_delay` in `drm_dp_cec.c`). While the
display is gone, `/dev/cecN` has no physical address, and the kernel's CEC
core (`drivers/media/cec`) refuses to transmit on it until the display is
back. The current value is in
`/sys/module/nvidia_dp_cec/parameters/unregister_delay`.

- **Arch:** `echo 'options nvidia_dp_cec unregister_delay=1000' | sudo tee
  /etc/modprobe.d/nvidia-dp-cec-unregister.conf`, then reload the module
  (stop cecd and cec-audio-control first, see the `rmmod` row above).
- **SteamOS:** not configurable; the module always uses the 5 s default.
  `nvidia-dp-cec-load.service` loads it with `insmod`, which ignores
  `/etc/modprobe.d`.

`nvidia-dp-cec-check` exit status:

|Status|Meaning|
|---|---|
|0|Installed as needed|
|1|A package change is needed (it says which)|
|2|Nothing to decide: the module isn't built, or no NVIDIA driver is installed|
|3|The module won't load: Secure Boot without an enrolled signing key|

## Other distributions

There are no packages for them. The module needs kernel headers with the
kernel's Rust metadata and the exact rustc build that built the kernel:

- **Ubuntu:** possible, untested. 26.04's kernel (7.0) has Rust;
  `linux-lib-rust-<release>` carries the metadata and `rustc-1.93` is the
  kernel's rustc. The module builds against `7.0.0-48-generic` that way but
  has not been loaded on Ubuntu. Build it by hand
  ([`development.md`](development.md#building)) with
  `linux-headers-$(uname -r)` and `linux-lib-rust-$(uname -r)` installed;
  with Secure Boot, Ubuntu's kernel requires signed modules.
- **Fedora, Bazzite:** blocked: `kernel-devel` ships no `rust/*.rmeta`, so
  out-of-tree Rust modules can't build. The metadata would have to be
  rebuilt from the kernel sources for every kernel.
- **Debian:** unchecked.
- **Kodi distributions:** LibreELEC has no Rust kernel, so its stock images
  can't load the module; CoreELEC's and OSMC's kernels are too old for Rust.
