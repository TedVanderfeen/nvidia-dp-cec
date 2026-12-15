# Installing

|System|How|Module build|
|---|---|---|
|Arch Linux and derivatives (CachyOS, EndeavourOS, …)|Packages built with `makepkg` in `packaging/arch`|DKMS, for every installed kernel and every kernel update|
|SteamOS|`packaging/steamos/install.sh` (as `deck`, no sudo; `--dry-run` shows every change first)|Valve's headers package plus a podman container; module under `/home`|
|Fedora, Bazzite, Debian, Ubuntu, others|Not yet (below)||

Kernel and driver requirements are in the README. Building by hand and the
toolchain details: [`building.md`](building.md).

## The backend

The module has two backends, and each machine uses exactly one, chosen once;
the module never switches at run time ([`architecture.md`](architecture.md)):

- **RM backend** (module only, `backend=rm`, the default): the open NVIDIA
  kernel modules on a branch the module supports
  (`modinfo -F nvidia_branches nvidia_dp_cec`), on a kernel without kernel
  CFI (`CONFIG_CFI`).
- **Helper backend** (module plus the root helper and its systemd unit,
  `backend=helper`): the closed driver, an older or newer branch, or a kCFI
  kernel.

The decision reads the driver with `modinfo -F license nvidia` (`Dual
MIT/GPL` is the open driver) and `modinfo -F version nvidia`, and the
kernel's `.config`. On Arch, `nvidia-dp-cec-check` prints it for every
installed kernel and says whether the installed packages match:

```
7.3.7-2-cachyos: backend=rm: open NVIDIA driver 620.85.02, branch 620 supported, no kernel CFI
Configured: backend=rm, as needed.
```

A pacman hook runs it after every install or upgrade of the packages and
after every change to an `nvidia*` package, so switching between the open and
the closed driver, or to another driver branch, tells you what to change. The
SteamOS script decides when it runs and prints the same reason (`--backend rm`
or `--backend helper` overrides it); run it again after a driver change.
With `backend=rm` and an unusable driver the module refuses to load and its
log line (`journalctl -k -g nvidia_dp_cec`) says why.

## Arch Linux

Needs `base-devel`, `git`, `dkms` and the headers package of every kernel
you boot (`linux-headers`, `linux-lts-headers`, `linux-cachyos-headers`, …).
The PKGBUILD builds two packages from the checkout's committed `HEAD`
(uncommitted changes are left out):

|Package|Contents|
|---|---|
|`nvidia-dp-cec-dkms`|The module's source in `/usr/src/nvidia-dp-cec-<version>/` for DKMS, `/usr/lib/modules-load.d/nvidia-dp-cec.conf` (loads it at boot; its softdep loads `nvidia` and `nvidia-drm` first), `nvidia-dp-cec-check` and its pacman hook, `nvidia-dp-cec-volume@.service` (TV volume, below)|
|`nvidia-dp-cec-helper`|The helper backend: `/usr/bin/nvidia-dp-cec-helper`, its hardened unit, a udev rule that starts it when the module's control device appears, and `/usr/lib/modprobe.d/nvidia-dp-cec-helper.conf` (`options nvidia_dp_cec backend=helper`). Install it only where `nvidia-dp-cec-check` says so|

```bash
git clone https://github.com/TedVanderfeen/nvidia-dp-cec
cd nvidia-dp-cec/packaging/arch
makepkg -s                                                  # builds both packages
sudo pacman -U "$(makepkg --packagelist | grep /nvidia-dp-cec-dkms-)"
# only if nvidia-dp-cec-check (printed by pacman) says so:
sudo pacman -U "$(makepkg --packagelist | grep /nvidia-dp-cec-helper-)"
sudo modprobe nvidia_dp_cec                                 # or reboot
```

`makepkg -si` installs both packages at once, which is right where the check
says the helper backend applies.

Arch's dkms hooks build the module for every installed kernel with
`CONFIG_RUST=y` and again on each kernel update (kernels without Rust are
skipped). The build uses the kernel's exact rustc: `tools/kernel-rustc.sh`
extracts it into `/var/cache/nvidia-dp-cec/toolchains/` (about 400 MB per
rustc release) from pacman's package cache, or from the Arch Linux Archive
when the cache lacks it, checks the package signatures against pacman's
keyring, and deletes the toolchains no installed kernel needs any more.

Remove with `sudo pacman -R nvidia-dp-cec-helper nvidia-dp-cec-dkms` (also
deletes `/var/cache/nvidia-dp-cec`). The loaded module stays until reboot or
`sudo modprobe -r nvidia_dp_cec`.

## Other distributions

Not yet. The module needs kernel headers with the kernel's Rust metadata and
the exact rustc build that built the kernel, and the mainstream distributions
do not provide both yet:

- **Fedora, Bazzite:** `kernel-devel` ships no `rust/*.rmeta`, so
  out-of-tree Rust modules cannot build (tracker F38). `kernel-rustc.sh`
  fetches the kernel's rustc from Fedora's Koji, but the metadata has to be
  rebuilt from the kernel sources for every kernel (F39).
- **Ubuntu:** 26.04's kernel (7.0) has Rust; `linux-lib-rust-<release>`
  carries the metadata and `rustc-1.93` is the kernel's rustc
  (`kernel-rustc.sh` finds it, or fetches it with `apt-get download`). The
  module builds against `7.0.0-48-generic` that way, but has not been
  loaded on Ubuntu, and there is no package yet: build it by hand
  ([`building.md`](building.md)) with `linux-headers-$(uname -r)` and
  `linux-lib-rust-$(uname -r)` installed. With Secure Boot, Ubuntu's kernel
  requires signed modules (below).
- **Debian:** unchecked.
- **Kodi distributions (LibreELEC, CoreELEC, OSMC):** no Rust kernel (F43,
  F44).

Packages for them follow once their kernels can build the module. Until
then, [`building.md`](building.md) describes building and loading it by hand
on any kernel that qualifies.

## SteamOS

```bash
git clone https://github.com/TedVanderfeen/nvidia-dp-cec ~/nvidia-dp-cec
cd ~/nvidia-dp-cec
packaging/steamos/install.sh --dry-run
packaging/steamos/install.sh
```

Run it as `deck`; it asks for sudo for the install steps (set a password
with `passwd` first if you have none). It needs network access and about
1 GB in `~/.cache` and `~/.local/share/containers`.

SteamOS has no kernel headers and no supported toolchain, its root
filesystem is replaced on every update, and only an allowlist of `/etc`
survives an update (`/usr/lib/rauc/atomic-update-keep.conf`, shipped in
`steamos-customizations-jupiter`). The script works with that:

- It looks up the kernel package that owns `/usr/lib/modules/$(uname -r)`
  in SteamOS's package database (`/usr/lib/holo/pacmandb/local`), downloads
  the matching `linux-neptune-*-headers` package from Valve's repository
  (the `[jupiter-*]` repository and the mirror from `/etc/pacman.conf`, e.g.
  `https://steamdeck-packages.steamos.cloud/archlinux-mirror/jupiter-3.9/os/x86_64/linux-neptune-72-headers-7.2.15.valve1nofrl-1-x86_64.pkg.tar.zst`)
  and extracts it under `~/.cache/nvidia-dp-cec/steamos`.
- It builds the module and the static helper in a rootless podman
  container (Arch Linux, `packaging/steamos/Containerfile`); Valve builds
  its kernels with Arch's gcc and rust.
- The module goes to `/home/.nvidia-dp-cec/modules/<release>/` (root-owned;
  `/home` survives updates). `nvidia-dp-cec-load.service` in
  `/etc/systemd/system` loads the one for the running kernel with `insmod`
  and the chosen backend: SteamOS keeps `/etc/systemd/system/*.service` and
  `*.wants/` across updates, but not `/etc/modules-load.d` or
  `/etc/modprobe.d`, and `modprobe` only finds modules under `/usr`.
- Helper backend: the helper is `/home/.nvidia-dp-cec/nvidia-dp-cec-helper`,
  its unit `/etc/systemd/system/nvidia-dp-cec-helper.service`.
- It keeps the module of one older kernel too, for the boot menu's previous
  SteamOS version.

**After a SteamOS update that brings a new kernel, run
`packaging/steamos/install.sh` again.** Until then the module does not load
(`systemctl status nvidia-dp-cec-load` shows the failed assertion), CEC is
off and TV volume stays with the PC. The script downloads the new headers and
rebuilds; it also picks the backend again, in case the update changed the
NVIDIA driver.

Remove everything with `packaging/steamos/uninstall.sh`.

## TV volume (SteamOS's cec-audio-control)

SteamOS turns on CEC volume only for AMD's HDMI audio card. For the NVIDIA
HDMI audio card a WirePlumber drop-in does the same
(`90-nvidia-dp-cec-volume.conf`, tracker F48). It only matters with
`cec-audio-control` installed (SteamOS, or Valve's packages elsewhere):

- It is system-wide, in `/etc/wireplumber/wireplumber.conf.d/` (on SteamOS
  that is `/run/wireplumber/wireplumber.conf.d/`: `/etc/wireplumber` links to
  `/run/wireplumber`, which SteamOS rebuilds at every boot).
- A unit writes it at boot only if the module is loaded, removes it
  otherwise and when stopped, and uninstalling removes it. It must not stay
  without the module: it hands the volume to the TV
  (`device.routes.default-sink-volume = 1.0`), which only works over CEC.
- Like Valve's own profile it points at the cec-audio-control socket of one
  user, `/run/user/<uid>/cec-audio-control/…`.

SteamOS: the install script sets it up for the desktop user (`deck`, or
`--user NAME`) as `nvidia-dp-cec-volume.service` and restarts WirePlumber.

Arch: `nvidia-dp-cec-dkms` ships it as a template unit, enabled for one user
(the package does not know which):

```bash
sudo systemctl enable --now nvidia-dp-cec-volume@USER.service
```

Removing the package stops and disables it, which removes the drop-in.

## Updating

- **Arch:** `git pull`, then `makepkg -s` and `pacman -U` the same packages
  as before. The new module loads at the next boot, or after stopping cecd
  and cec-audio-control (an open `/dev/cecN` keeps the module loaded) and
  `sudo modprobe -r nvidia_dp_cec && sudo modprobe nvidia_dp_cec`.
- **SteamOS:** pull the new version and run the install script again. It
  builds first, then stops cecd and cec-audio-control in every user session
  and the helper, unloads the old module, installs and loads the new one,
  and starts them again. `--refresh-image` also rebuilds the build
  container from a newer Arch Linux image, for when a build fails months
  after the first one.

## Secure Boot

A kernel either requires module signatures or loads unsigned modules and
marks itself tainted (taint flag `E`, bit 13 of `/proc/sys/kernel/tainted`).
It requires them, refusing unsigned modules and modules signed with a key
it does not trust, when:

- `module.sig_enforce` is on (`cat /sys/module/module/parameters/sig_enforce`
  prints `Y`): kernels built with `CONFIG_MODULE_SIG_FORCE`, booted with
  `module.sig_enforce=1`, or with Secure Boot on and an IMA architecture
  policy (`CONFIG_IMA_ARCH_POLICY`: Bazzite, Ubuntu); or
- kernel lockdown is in `integrity` or `confidentiality` mode
  (`cat /sys/kernel/security/lockdown`). Kernels built with
  `CONFIG_LOCK_DOWN_IN_SECURE_BOOT` (Ubuntu) turn it on with Secure Boot.

Secure Boot alone (`mokutil --sb-state`) does not decide it: Arch's,
CachyOS's and SteamOS's kernels have neither, so they load unsigned
modules, tainting, with Secure Boot on. SteamOS's kernel (7.2.15-valve1)
has `CONFIG_MODULE_SIG=y` but neither `CONFIG_MODULE_SIG_FORCE` nor lockdown
(`CONFIG_LOCK_DOWN_KERNEL_FORCE_NONE=y`).

For another kernel than the running one, the scripts go by its `.config`:
`CONFIG_MODULE_SIG_FORCE`, lockdown forced by
`CONFIG_LOCK_DOWN_KERNEL_FORCE_*`, or `CONFIG_LOCK_DOWN_IN_SECURE_BOOT` with
Secure Boot on; boot parameters are unknown there.

When Secure Boot is on, a kernel the module is built for does not accept
unsigned modules, and there is no enrolled signing key to sign the module
with, the SteamOS script and the Arch package build (`makepkg`) stop before
changing anything, and `nvidia-dp-cec-check` exits with status 3:

```text
Secure Boot is enabled on this machine but you do not have enrolled signing keys, aborting install. Please see docs/install.md for instructions on generating and enrolling Secure Boot keys for kernel module signing.
```

Where unsigned modules load anyway (Secure Boot on but not enforced, as on
SteamOS and CachyOS), they only say that the module loads with a taint.

### Generating and enrolling a signing key

These steps use a Machine Owner Key (MOK), which shim and MokManager load.
Machines that boot with their own Secure Boot keys instead of shim (for
example set up with `sbctl`) don't use the MOK list; there the key has to be
trusted another way, and the steps below don't apply as written.

1. Generate a key and a certificate (DER, which `mokutil` needs), once:

   ```bash
   openssl req -new -x509 -newkey rsa:2048 -nodes -days 36500 \
       -subj "/CN=nvidia-dp-cec module signing/" -keyout MOK.priv -outform DER -out MOK.der
   ```

   Keep `MOK.priv` private (readable by root only on Arch).
2. Enroll the certificate:

   ```bash
   sudo mokutil --import MOK.der    # asks for a one-time password
   ```

   Reboot. MokManager starts before the system: choose *Enroll MOK*,
   *Continue*, *Yes*, enter that password, and reboot.
3. Check that it is enrolled; the scripts run the same check:

   ```bash
   mokutil --test-key MOK.der       # "MOK.der is already enrolled"
   ```

4. Point the build at the key:
   - **SteamOS:** pass it on every install:
     `--sign-key MOK.priv --sign-cert MOK.der`. The script signs with the
     kernel's `scripts/sign-file` and the kernel's hash
     (`CONFIG_MODULE_SIG_HASH`).
   - **Arch (DKMS):** DKMS signs every module it builds with
     `mok_signing_key` and `mok_certificate`, by default its own
     `/var/lib/dkms/mok.key` and `mok.pub` (created on its first build).
     Point it at your key:

     ```bash
     sudo install -Dm 0600 MOK.priv /etc/dkms/nvidia-dp-cec.key
     sudo install -Dm 0644 MOK.der /etc/dkms/nvidia-dp-cec.der
     sudo install -d /etc/dkms/framework.conf.d
     printf 'mok_signing_key=/etc/dkms/nvidia-dp-cec.key\nmok_certificate=/etc/dkms/nvidia-dp-cec.der\n' |
         sudo tee /etc/dkms/framework.conf.d/nvidia-dp-cec.conf
     ```

     Or enroll DKMS's own certificate instead
     (`sudo mokutil --import /var/lib/dkms/mok.pub`). Then build and
     install the packages as above.

The NVIDIA driver's own modules need the same treatment on such kernels.

## Checks

```bash
journalctl -k -g nvidia_dp_cec      # backend, GPUs, adapters
cec-ctl -d0                         # /dev/cec0: name NVIDIA DP-1, DRM connector, physical address
nvidia-dp-cec-check                 # Arch: backend decision, packages as needed?
dkms status nvidia-dp-cec           # Arch: built for which kernels
systemctl status nvidia-dp-cec-helper            # helper backend
systemctl status nvidia-dp-cec-load nvidia-dp-cec-volume   # SteamOS
```
