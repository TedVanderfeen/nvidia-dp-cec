# Installing

Two install scripts, both with `--dry-run` (prints the backend decision and
every change, changes nothing):

|System|Script|Module build|
|---|---|---|
|Distributions with a toolchain and kernel headers (Arch, CachyOS, …)|`sudo packaging/install.sh`|DKMS if installed, else `make` into `/lib/modules/$(uname -r)/updates`|
|SteamOS|`packaging/steamos/install.sh` (as `deck`, no sudo)|Valve's headers package plus a podman container; module under `/home`|

Kernel and driver requirements are in the README. Building by hand and the
toolchain details: [`building.md`](building.md).

## The backend

The installer picks the module's backend once and writes it down; the
module never switches at run time ([`architecture.md`](architecture.md)):

- **RM backend** (module only): the open NVIDIA kernel modules on a branch
  the module supports (`modinfo -F nvidia_branches nvidia-dp-cec.ko`), on a
  kernel without kernel CFI (`CONFIG_CFI`).
- **Helper backend** (module plus the root helper and its systemd unit):
  the closed driver, an older or newer branch, or a kCFI kernel.

The installer reads the driver with `modinfo -F license nvidia` (`Dual
MIT/GPL` is the open driver) and `modinfo -F version nvidia`, and the kernel's
`.config`, and prints its choice and the reason:

```
install.sh: backend: rm (open NVIDIA driver 620.85.02, branch 620 supported, no kernel CFI)
```

`--backend rm` or `--backend helper` overrides it. After switching between
the open and the closed driver, or to another driver branch, run the
installer again. With `backend=rm` and an unusable driver the module refuses
to load and its log line (`journalctl -k -g nvidia_dp_cec`) says why.

## Other distributions

```bash
sudo packaging/install.sh --dry-run    # what it would do
sudo packaging/install.sh
```

Installed:

|Path|What|
|---|---|
|`/usr/src/nvidia-dp-cec-<version>/` + DKMS, or `/lib/modules/<release>/updates/nvidia-dp-cec.ko`|The module. DKMS rebuilds it for each new kernel with `CONFIG_RUST=y`|
|`/var/cache/nvidia-dp-cec/toolchains/`|The kernel's exact rustc, fetched by `tools/kernel-rustc.sh` (Arch-built kernels)|
|`/etc/modules-load.d/nvidia-dp-cec.conf`|Loads the module at boot. Its softdep loads `nvidia` and `nvidia-drm` first|
|`/etc/modprobe.d/nvidia-dp-cec.conf`|`options nvidia_dp_cec backend=rm` or `helper`|
|`/usr/local/sbin/nvidia-dp-cec-helper`, `/etc/systemd/system/nvidia-dp-cec-helper.service`|Helper backend only|
|`/etc/systemd/system/nvidia-dp-cec-volume.service`, `/usr/local/share/nvidia-dp-cec/`|Only with SteamOS's `cec-audio-control` installed (TV volume, below)|

Without DKMS, run the script again after each kernel update. Options:
`--no-dkms`, `--user NAME` (the desktop user, default: whoever ran sudo),
`--sign-key`/`--sign-cert` (Secure Boot, below).

Remove everything with `sudo packaging/uninstall.sh`.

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

SteamOS turns on CEC volume only for AMD's HDMI audio card. When
`cec-audio-control` is installed, both installers add a WirePlumber drop-in
for the NVIDIA HDMI audio card (`90-nvidia-dp-cec-volume.conf`, tracker
F48), and restart WirePlumber:

- It is system-wide, in `/etc/wireplumber/wireplumber.conf.d/` (on SteamOS
  that is `/run/wireplumber/wireplumber.conf.d/`: `/etc/wireplumber` links to
  `/run/wireplumber`, which SteamOS rebuilds at every boot).
- `nvidia-dp-cec-volume.service` writes it at boot only if the module is
  loaded, removes it otherwise and at shutdown, and the uninstallers remove
  it. It must not stay without the module: it hands the volume to the TV
  (`device.routes.default-sink-volume = 1.0`), which only works over CEC.
- Like Valve's own profile it points at the cec-audio-control socket of one
  user, `/run/user/<uid>/cec-audio-control/…`: the desktop user's (`deck`,
  or `--user NAME`).

## Updating

Pull the new version and run the same install script. It builds first, then
stops cecd and cec-audio-control in every user session (an open `/dev/cecN`
keeps the module loaded), and the helper, unloads the old module, installs
and loads the new one, and starts them again.

## Secure Boot

With Secure Boot, a kernel that enforces module signatures (lockdown in
`integrity` mode, `module.sig_enforce=1` or `CONFIG_MODULE_SIG_FORCE`)
refuses unsigned modules. Check with `mokutil --sb-state` and
`cat /sys/kernel/security/lockdown`. Many distributions turn lockdown on
with Secure Boot; Arch's and CachyOS's kernels do not. SteamOS's kernel
(7.2.15-valve1) is built with `CONFIG_MODULE_SIG=y` but neither
`CONFIG_MODULE_SIG_FORCE` nor lockdown (`CONFIG_LOCK_DOWN_KERNEL_FORCE_NONE=y`),
so it loads unsigned modules (and taints).

To sign, create a Machine Owner Key once and enroll it:

```bash
openssl req -new -x509 -newkey rsa:2048 -nodes -days 36500 \
    -subj "/CN=nvidia-dp-cec module signing/" -keyout MOK.priv -outform DER -out MOK.der
sudo mokutil --import MOK.der    # asks for a one-time password
# reboot; in MokManager: Enroll MOK, enter that password
```

Then:

- **Plain install or SteamOS:** pass the key on every install:
  `--sign-key MOK.priv --sign-cert MOK.der`. The scripts sign with the
  kernel's `scripts/sign-file` and the kernel's hash
  (`CONFIG_MODULE_SIG_HASH`).
- **DKMS:** DKMS signs every module it builds with its own key,
  `/var/lib/dkms/mok.key` / `mok.pub`, created on the first build; enroll
  that one instead (`sudo mokutil --import /var/lib/dkms/mok.pub`), or point
  DKMS at your key with `mok_signing_key=` and `mok_certificate=` in
  `/etc/dkms/framework.conf.d/*.conf`. `packaging/install.sh` refuses
  `--sign-key` together with DKMS.

The NVIDIA driver's own modules need the same treatment on such kernels.

## Checks

```bash
journalctl -k -g nvidia_dp_cec      # backend, GPUs, adapters
cec-ctl -d0                         # /dev/cec0: name NVIDIA DP-1, DRM connector, physical address
systemctl status nvidia-dp-cec-load nvidia-dp-cec-helper nvidia-dp-cec-volume   # SteamOS
```
