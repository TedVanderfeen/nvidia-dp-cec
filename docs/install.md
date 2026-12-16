# Installing

Requirements (kernel, NVIDIA driver, adapter, toolchain) are in the
[README](../README.md#requirements). How the parts fit together, and building
by hand: [`development.md`](development.md).

Every install has the same parts: the kernel module `nvidia-dp-cec.ko`,
loaded at boot, and `nvidia-dp-cec-helper.service`, which runs the helper
once the module's `/dev/nvidia-dp-cec` exists.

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
    DRM connector: DP-1 (card 0, connector id 1147)
    EDID: 512 bytes, manufacturer TCL, CEC physical address 2.0.0.0
1 CEC-capable adapter found
```

`CEC tunneling: yes` means the adapter works. The `DRM connector:` line says
which connector shows the display, or why none was found. Without a Rust
toolchain, `sudo python3 tools/nvaux-probe.py` prints the raw DPCD bytes
instead: receiver capabilities (`0x0000`), sink and branch OUI/ID (`0x0400`,
`0x0500`) and `0x3000`–`0x3004`; bit 0 of `0x3000` set means the adapter
tunnels CEC.

## SteamOS

Run as `deck`, not with sudo; the script asks for sudo for the build and
install steps (set a password with `passwd` first if you have none):

```bash
curl -fsSLO https://raw.githubusercontent.com/TedVanderfeen/nvidia-dp-cec/main/packaging/steamos/install.sh
bash install.sh --dry-run
bash install.sh
```

Downloaded on its own like this, `install.sh` downloads the source of a ref
from GitHub (`--ref REF`: a tag, branch or commit; default `main`), runs that
tree's installer and deletes the download afterwards. Run from a git checkout
(`packaging/steamos/install.sh`), it builds that tree as it is, uncommitted
changes included, and downloads no source. While the repository is private,
the anonymous download fails: use a checkout.

|Option|Effect|
|---|---|
|`--dry-run`|Builds nothing and changes nothing: prints the build plan (the kernel's headers package, checked on Valve's mirror), the files it would install and every change it would make. It still downloads the source|
|`--ref REF`|The source to download (only for a downloaded `install.sh`)|
|`--user NAME`|The desktop user for [TV volume](#tv-volume); default the user running the script|
|`--sign-key KEY --sign-cert CERT`|Sign the module (see [Secure Boot](#secure-boot))|
|`--uninstall`|Remove everything ([Uninstalling](#uninstalling))|

SteamOS has no compiler or kernel headers, replaces its root filesystem on
every update, and keeps only an allowlist of `/etc`. The script:

1. stops at once when the kernel refuses unsigned modules and there is no
   enrolled key to sign with ([Secure Boot](#secure-boot));
2. builds in a throwaway chroot: an overlay of the running root filesystem
   on a tmpfs (about 2 GB of memory while it builds), into which pacman
   installs `gcc`, `make`, `pahole`, `rust` and `rust-musl` from Valve's own
   repositories, plus the `linux-neptune-*-headers` package of the running
   kernel from Valve's mirror. It builds the module for the running kernel
   and a static helper there, signs the module when given a key, and undoes
   every mount afterwards; nothing of the chroot reaches the disk. A failed
   build leaves its log in `/tmp/nvidia-dp-cec-build.log`;
3. installs under `/home/.nvidia-dp-cec` (root-owned; survives OS updates):
   `modules/<kernel release>/nvidia-dp-cec.ko` (the module of one previous
   kernel is kept, for the boot menu's previous SteamOS version),
   `bin/nvidia-dp-cec-helper`, `lib/` (the install scripts), `share/` (the
   volume drop-in template) and `version` (the installed version: the
   downloaded ref and its commit, or the checkout's `r<commits>.<hash>`,
   with `-dirty` for local changes);
4. installs three units in `/etc/systemd/system`:
   `nvidia-dp-cec-load.service` (loads the module at boot with `insmod`),
   `nvidia-dp-cec-helper.service` (the helper; only `/home/.nvidia-dp-cec`
   of `/home` is visible to it, read-only) and
   `nvidia-dp-cec-volume@.service` ([TV volume](#tv-volume)). It enables
   the first two, and `nvidia-dp-cec-volume@deck.service` when
   cec-audio-control is installed;
5. loads the module if none is loaded. If an older build is loaded, it swaps
   it, stopping the helper, cecd and cec-audio-control while it does
   (they keep `/dev/cecN` open) and starting them again. If only the helper
   changed, it restarts only the helper; `/dev/cecN` stays and cecd notices
   nothing.

It ends with `installed nvidia-dp-cec <version> for <kernel>` and the
commands to check the result.

**To update,** run the script again: download it again, or `git pull` in
the checkout first.

The script also removes what an older install built in a podman container
left behind: its configuration and modules in `/home/.nvidia-dp-cec`,
`~/.cache/nvidia-dp-cec/steamos` and the podman image
`localhost/nvidia-dp-cec-build`. Untagged older versions of that image carry
no label to find them by: check `podman images --filter dangling=true` for
them (about 1 GB each, based on Arch Linux), then remove every untagged image
with `podman image prune`.

**After a SteamOS update that brings a new kernel, run the script again.**
Until then the module does not load (`systemctl status nvidia-dp-cec-load`
shows a failed assertion), the helper's unit is skipped, CEC is off, and
`nvidia-dp-cec-volume@deck` writes no WirePlumber drop-in, so the volume
stays on the PC's HDMI output. The SteamOS update does not run the script.

## Arch Linux

Needs `base-devel`, `git`, `dkms` and the headers package of every kernel
you boot (`linux-headers`, `linux-lts-headers`, `linux-cachyos-headers`, …).
`makepkg -s` installs the rest of the build dependencies (`rust`), and its
`check()` runs the host tests. The package is built from the checkout's
committed `HEAD`; uncommitted changes are left out.

```bash
git clone https://github.com/TedVanderfeen/nvidia-dp-cec
cd nvidia-dp-cec/packaging
makepkg -si
sudo modprobe nvidia_dp_cec                                 # or reboot
```

It builds one package, `nvidia-dp-cec`:

|Part|Where|
|---|---|
|The module's source for DKMS, which builds it for every installed kernel with `CONFIG_CEC_CORE` and `CONFIG_AUXILIARY_BUS`, and again on every kernel update|`/usr/src/nvidia-dp-cec-<version>/`|
|Loading at boot|`/usr/lib/modules-load.d/nvidia-dp-cec.conf`|
|The helper, dynamically linked|`/usr/bin/nvidia-dp-cec-helper`|
|`nvidia-dp-cec-helper.service`, started by a udev rule when the module creates `/dev/nvidia-dp-cec`|`/usr/lib/systemd/system/`, `/usr/lib/udev/rules.d/90-nvidia-dp-cec-helper.rules`|
|`nvidia-dp-cec-volume@.service` and its drop-in template ([TV volume](#tv-volume))|`/usr/lib/systemd/system/`, `/usr/share/nvidia-dp-cec/`|
|The install scripts and the pacman hook `95-nvidia-dp-cec-swap.hook`|`/usr/lib/nvidia-dp-cec/`, `/usr/share/libalpm/hooks/`|

It replaces the packages `nvidia-dp-cec-dkms` and `nvidia-dp-cec-helper` in
the same transaction.

**To update,** `git pull`, then `makepkg -si`. When the module is loaded and
the new build changed it, `95-nvidia-dp-cec-swap.hook` swaps it in place,
stopping cecd, cec-audio-control and the helper while it does and starting
them again. When only the helper changed, the hook restarts only the helper,
and `/dev/cecN` stays. By hand:
`sudo /usr/lib/nvidia-dp-cec/swap.sh reload-if-changed`.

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
SteamOS's kernels load unsigned modules, tainting, with Secure Boot on. There
the SteamOS script only notes that the unsigned module taints the kernel.

When a kernel the module is built for refuses unsigned modules and there is
no enrolled key to sign it with, the module would not load, so the SteamOS
script and the Arch package build stop before changing anything. The key
(and `mokutil`) is only checked in that case. With Secure Boot on, the
message is:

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
     `bash install.sh --sign-key MOK.priv --sign-cert MOK.der`.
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
     the package.

On such kernels nvidia.ko and the other NVIDIA modules need a trusted
signature too.

## Uninstalling

- **SteamOS:** `bash install.sh --uninstall` (`--dry-run` shows what it
  would do). It stops cecd, cec-audio-control and the helper, unloads the
  module, disables the volume instances (removing the drop-in) and the
  units, deletes `/home/.nvidia-dp-cec` and the units in
  `/etc/systemd/system`, and starts cecd again.
- **Arch:** `sudo pacman -R nvidia-dp-cec`. It stops the helper, disables
  the volume instances (removing the drop-in), and DKMS removes the built
  modules. The loaded module stays until reboot or
  `sudo modprobe -r nvidia_dp_cec`.

## Troubleshooting

Where to look:

```bash
systemctl status nvidia-dp-cec-helper          # is the helper running?
journalctl -b -u nvidia-dp-cec-helper          # the helper: driver, displays, adapters, errors
journalctl -k -g nvidia_dp_cec                 # the module: helper attached, /dev/cecN registered and unregistered
cec-ctl -d0                                    # /dev/cec0: name NVIDIA DP-1, DRM connector, physical address
sudo cat /sys/kernel/debug/cec/cec0/status     # drivers/media/cec's status of /dev/cec0, then the adapter chip (OUI, ID, HW and FW revision), its key and whether it is orphaned
systemctl status nvidia-dp-cec-load            # SteamOS: loading at boot
systemctl status 'nvidia-dp-cec-volume@*'      # TV volume drop-in
dkms status nvidia-dp-cec                      # Arch: built for which kernels
```

A working start looks like this. The helper:

```
nvidia-dp-cec helper running (NVIDIA driver 620.85.02, interface 0.3, unregister delay 5 s)
NVIDIA DP-1: GPU 0000:01:00.0 display 0x200, DRM card0 connector 1147
NVIDIA DP-1: physical address 2.0.0.0 (TCL)
```

The module:

```
nvidia_dp_cec: helper attached (interface 0.3)
nvidia_dp_cec: cec0: registered 0000:01:00.0/dp-0x00000200 (id 1)
```

Helper lines about an adapter's registration begin with its name
(`NVIDIA DP-1:`); lines about its tunneling registers and polling begin with
its GPU and display, `GPU 0000:01:00.0 display 0x200:` (for example
`… adapter lost its CEC state, re-armed`). Warnings start with `warning:`,
errors with `error:`. `-v` adds `debug:` lines (see
[Debug logging](#debug-logging)).

When the helper stops, the module logs `helper closed the control device;
1 adapter(s) orphaned, unregistered in 10000 ms unless re-added`; a helper
that starts within that time takes the adapter over (`cec0: re-attached …`),
and the same `/dev/cecN` keeps its configuration.

Common failures:

|Symptom|Cause and fix|
|---|---|
|SteamOS: `nvidia-dp-cec-load` failed its assertion|A new kernel from a SteamOS update: run the install script again|
|The helper's unit is inactive with `ConditionPathExists=/dev/nvidia-dp-cec` unmet|The module isn't loaded. SteamOS: `systemctl status nvidia-dp-cec-load`. Arch: `sudo modprobe nvidia_dp_cec` (udev then starts the helper); `dkms status nvidia-dp-cec` shows whether it was built for the running kernel|
|The module refuses to load for its signature|See [Secure Boot](#secure-boot)|
|At boot the helper logs `/dev/nvidiactl does not exist yet; waiting up to 30 s for the NVIDIA driver's device nodes`|Normal: the helper started before the NVIDIA driver created its device nodes, and goes on once they appear|
|The helper exits with status 2 and systemd restarts it every 5 s|`error: /dev/nvidiactl: No such file or directory (os error 2)` after the 30 s wait: the NVIDIA driver isn't loaded. `no usable NVIDIA GPU with a display`: no GPU with a display yet. `NVIDIA driver … is too old: 535 or newer is required`. `/dev/nvidia-dp-cec: … (is nvidia-dp-cec.ko loaded?)`: the module isn't loaded|
|The kernel logs `helper speaks interface X.Y, module speaks 0.3`, and the helper `module rejected interface 0.3: …`|The loaded module and the helper come from different builds. Arch: `sudo /usr/lib/nvidia-dp-cec/swap.sh reload-if-changed`, or reboot. SteamOS: run the install script again|
|No `/dev/cecN` on a connected display|The adapter doesn't tunnel CEC ([probe](#check-your-adapter) it), or the helper isn't running (`systemctl status nvidia-dp-cec-helper`)|
|`/dev/cecN` without DRM connector info, so cecd ignores it|A new display waits 10 s for nvidia-drm to show its EDID, then registers without the connector and registers again once the connector appears. `probe`'s `DRM connector:` line says why none is found. Kernels before 6.5 have no `connector_id` in sysfs, so `/dev/cecN` never has connector info there|
|`rmmod` says the module is in use|cecd or cec-audio-control holds `/dev/cecN` open, or the helper holds `/dev/nvidia-dp-cec`: stop them first (the install script and `95-nvidia-dp-cec-swap.hook` do this)|
|No "TV volume" in Steam|The volume instance isn't enabled, or the module wasn't loaded at boot (`systemctl status 'nvidia-dp-cec-volume@*'`)|
|The TV doesn't come on after a wake request|Some TVs (for example TCL) get stuck powering on when told to wake while still going into standby, up to about 15 s after it; a second wake request brings it on|
|`/dev/cecN` goes away and comes back when the TV goes into standby, and cecd or Kodi lose it|The TV drops the HDMI hot-plug signal in standby, so RM reports the display disconnected, and the helper gives up its adapter 5 s later. See [Keeping `/dev/cecN` while the display is gone](#keeping-devcecn-while-the-display-is-gone)|
|`cec-ctl -M` shows only messages to and from this PC|See [Monitor-all started on a configured adapter](#monitor-all-started-on-a-configured-adapter)|

### Keeping `/dev/cecN` while the display is gone

The helper's `run --unregister-delay SECONDS` sets how long `/dev/cecN`
stays registered after RM last reported its display connected: 5 by default,
0 to unregister at the next scan, 1000 or more never to unregister (the
meaning of `drm_dp_cec_unregister_delay` in `drm_dp_cec.c`). While the
display is gone, `/dev/cecN` has no physical address, and the kernel's CEC
core (`drivers/media/cec`) refuses to transmit on it until the display is
back. The helper's start line shows the value in use
(`unregister delay 5 s`, or `never`).

- **Arch:** a drop-in for the helper's unit:

  ```bash
  sudo systemctl edit nvidia-dp-cec-helper.service
  ```

  ```ini
  [Service]
  ExecStart=
  ExecStart=/usr/bin/nvidia-dp-cec-helper run --unregister-delay 1000
  ```

  Then `sudo systemctl restart nvidia-dp-cec-helper`; `/dev/cecN` stays
  across the restart.
- **SteamOS:** not configurable; the helper always uses the 5 s default.

### Monitor-all started on a configured adapter

`cec-ctl -M` (monitor-all) started while the adapter is already configured,
which is almost always (cecd claims its logical address at boot), doesn't
switch on the adapter's snooping: it shows only messages to and from this PC
and broadcasts, not the traffic between the TV and other devices. Snooping
comes on only at the next time `drivers/media/cec` enables the adapter, such
as a TV power cycle. The cause is a bug in the kernel's CEC core
(`drivers/media/cec/core/cec-adap.c`) that affects every CEC driver with
monitor-all; the fix is
[on the linux-media list](https://lore.kernel.org/all/20261216-cec-monitor-all-fix-v1-1-5d41269e7a74@gmail.com/).

Steam, cecd and steamos-manager don't use monitor-all, so normal use isn't
affected. To monitor all traffic anyway, start the monitor while the adapter
is unconfigured:

1. Stop whatever holds the CEC address. SteamOS:
   `sudo systemctl stop steamos-manager cecd`.
2. `cec-ctl -d0 --clear`
3. Start `cec-ctl -d0 -M` and leave it running.
4. Start cecd, then steamos-manager (`sudo systemctl start cecd`, then
   `sudo systemctl start steamos-manager`).

Snooping then stays on until the monitor exits. Alternatively, start the
monitor, then turn the TV off and on. Either way, other devices' traffic
appears only while the TV is on.

### Debug logging

For a while, run the helper with `-v` through a drop-in (the SteamOS path is
`/home/.nvidia-dp-cec/bin/nvidia-dp-cec-helper`):

```ini
[Service]
ExecStart=
ExecStart=/usr/bin/nvidia-dp-cec-helper -v run
```

It logs tunneling and monitor-all on and off, the logical-address mask,
received and sent messages as hex, transmit results and DP IRQ events.
Remove the drop-in afterwards.

## Other distributions

A working install needs:

- the module built for each kernel: Linux 5.11 or newer with
  `CONFIG_CEC_CORE` and `CONFIG_AUXILIARY_BUS`, and that kernel's headers
  (DKMS fits);
- the helper (Rust 1.82 or newer; `make static` builds a single static
  binary that runs on any distribution);
- `packaging/nvidia-dp-cec-helper.service`, with the helper's path filled in
  for `@HELPER@`, started once the module is loaded.

Only SteamOS and Arch have an install path. Other distributions, including
the DKMS-based ones, are not supported yet. Building by hand:
[`development.md`](development.md#building).
