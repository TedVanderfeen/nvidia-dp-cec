# Installing

Requirements (kernel, NVIDIA driver, adapter, toolchain) are in the
[README](../README.md#requirements). How the parts fit together, and building
by hand: [`development.md`](development.md).

Every install has the same parts, all from the one binary `nvidia-dp-cecd`:

- `nvidia-dp-cec-holder.service`, the port holder: it loads the kernel's
  `serport` and `pulse8-cec` modules and keeps an emulated Pulse-Eight dongle,
  and with it a `/dev/cecN`, for each display the daemon asks for;
- `nvidia-dp-cecd.service`, the daemon: it finds the CEC-capable displays
  and carries their CEC traffic through the NVIDIA driver;
- the resume barrier, a drop-in for `systemd-suspend.service`,
  `systemd-hibernate.service`, `systemd-hybrid-sleep.service` and
  `systemd-suspend-then-hibernate.service`: after a system sleep, logind
  announces the resume only once cecd has opened the re-created `/dev/cecN`
  (at most 1.5 s later), so cecd's wake request reaches the TV;
- `nvidia-dp-cec-volume@.service`, for [TV volume](#tv-volume).

Both services are enabled and start at boot.

## Check your adapter

Many DisplayPort→HDMI adapters don't pass CEC through. The daemon's `probe`
command reports, read-only, whether yours does; it needs root, because RM's
AUX control, `NV0073_CTRL_CMD_DP_AUXCH_CTRL`, is privileged:

```bash
make
sudo ./build/nvidia-dp-cecd probe
```

```
NVIDIA driver 620.85.02
GPU 0000:01:00.0 [10de:2d05]
  DP display 0x00000200: DPCD 1.2, adapter CH7218 (OUI 2b02f0, HW 4.4, FW 112.40 / 0x70.0x28) -> HDMI
    CEC tunneling: yes, snooping, multiple logical addresses
    DRM connector: DP-1 (card 0)
    EDID: 512 bytes, manufacturer TCL, CEC physical address 2.0.0.0
1 CEC-capable adapter found
```

`CEC tunneling: yes` means the adapter works. The `DRM connector:` line says
which connector shows the display, or why none was found; the daemon uses it
only to name the display in its log. Without a Rust toolchain,
`sudo python3 tools/nvaux-probe.py` prints the raw DPCD bytes instead:
receiver capabilities (`0x0000`), sink and branch OUI/ID (`0x0400`,
`0x0500`) and `0x3000`–`0x3004`; bit 0 of `0x3000` set means the adapter
tunnels CEC.

The kernel must have `serport` and `pulse8-cec`; this prints the path of each
module, or `(builtin)`, and fails when one is missing:

```bash
modinfo -n serport pulse8-cec
```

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
|`--dry-run`|Builds nothing and changes nothing: prints the build plan, the files it would install and every change it would make. It still downloads the source|
|`--ref REF`|The source to download (only for a downloaded `install.sh`)|
|`--user NAME`|The desktop user for [TV volume](#tv-volume); default the user running the script|
|`--uninstall`|Remove everything ([Uninstalling](#uninstalling))|

SteamOS has no compiler, replaces its root filesystem on every update, and
keeps only an allowlist of `/etc`. The script:

1. stops at once when the running kernel lacks `serport` or `pulse8-cec`;
2. builds the daemon in a throwaway chroot: an overlay of the running root
   filesystem on a tmpfs, into which pacman installs `gcc`, `make`, `rust`
   and `rust-musl` from Valve's own repositories. It builds a static binary
   there and undoes every mount afterwards; nothing of the chroot reaches the
   disk. A failed build leaves its log in `/tmp/nvidia-dp-cec-build.log`;
3. installs under `/home/.nvidia-dp-cec` (root-owned; survives OS updates):
   `bin/nvidia-dp-cecd`, `lib/` (the install scripts), `share/` (the volume
   drop-in template) and `version` (the installed version: the downloaded
   ref and its commit, or the checkout's `r<commits>.<hash>`, with `-dirty`
   for local changes);
4. installs in `/etc/systemd/system`, which SteamOS keeps across updates:
   `nvidia-dp-cec-holder.service` and `nvidia-dp-cecd.service` (of `/home`
   only `/home/.nvidia-dp-cec` is visible to them, read-only), both enabled;
   the resume barrier's drop-in in each sleep service's `.service.d`
   directory; and `nvidia-dp-cec-volume@.service`, with
   `nvidia-dp-cec-volume@deck.service` enabled when cec-audio-control is
   installed;
5. puts the new build into service: when the holder's part of the binary
   changed, it restarts the holder, which re-creates every `/dev/cecN` once
   (cecd and cec-audio-control find the new ones by themselves); otherwise it
   restarts only `nvidia-dp-cecd`, and `/dev/cecN` stays. Then it starts
   whatever isn't running yet.

It ends with `installed nvidia-dp-cec <version>` and the commands to check
the result.

**To update,** run the script again: download it again, or `git pull` in
the checkout first.

**A SteamOS update needs nothing.** Nothing is built for the kernel. A
SteamOS kernel without `pulse8-cec` would make
`nvidia-dp-cec-holder.service` fail at boot (`systemctl status
nvidia-dp-cec-holder`).

## Arch Linux

Needs `base-devel` and `git`. `makepkg -s` installs the rest of the build
dependencies (`rust`), and its `check()` runs the host tests. The package is
built from the checkout's committed `HEAD`; uncommitted changes are left out.

```bash
git clone https://github.com/TedVanderfeen/nvidia-dp-cec
cd nvidia-dp-cec/packaging
makepkg -si
```

It builds one package, `nvidia-dp-cec`; installing it enables and starts
both services, and warns when the running kernel lacks `serport` or
`pulse8-cec`.

|Part|Where|
|---|---|
|The daemon, dynamically linked|`/usr/bin/nvidia-dp-cecd`|
|`nvidia-dp-cec-holder.service`, `nvidia-dp-cecd.service`|`/usr/lib/systemd/system/`|
|The resume barrier|`/usr/lib/systemd/system/systemd-{suspend,hibernate,hybrid-sleep,suspend-then-hibernate}.service.d/90-nvidia-dp-cec.conf`|
|`nvidia-dp-cec-volume@.service` and its drop-in template ([TV volume](#tv-volume))|`/usr/lib/systemd/system/`, `/usr/share/nvidia-dp-cec/`|
|The install scripts and the pacman hook `95-nvidia-dp-cec-restart.hook`|`/usr/lib/nvidia-dp-cec/`, `/usr/share/libalpm/hooks/`|

**To update,** `git pull`, then `makepkg -si`. `95-nvidia-dp-cec-restart.hook`
then restarts the holder when its unit or its part of the binary changed
(every `/dev/cecN` is re-created once), else only `nvidia-dp-cecd` when its
unit or the binary changed, and `/dev/cecN` stays. By hand: `sudo
/usr/lib/nvidia-dp-cec/restart.sh if-changed`.

## Replacing the kernel-module version

An install of the kernel-module version (the module `nvidia_dp_cec`, tag
`c-module-final`) is replaced in the same run that installs this one:

1. cecd, cec-audio-control and `nvidia-dp-cecd` stop (they keep `/dev/cecN`
   open, which pins the module), and the module is unloaded;
2. SteamOS: `nvidia-dp-cec-load.service` and `/home/.nvidia-dp-cec/modules`
   are deleted. Arch: the old package's DKMS source, module builds and
   `modules-load.d` file go with the upgrade; `dkms` and the kernel headers
   stay installed until you remove them;
3. the holder and the daemon start, then cecd again, and the script lists
   each new `/dev/cecN` with its `serioN` adapter and physical address.

- **SteamOS:** `bash install.sh` as above.
- **Arch:** `git pull`, then `makepkg -si` in `packaging/`. The upgrade
  enables both services whether or not the module is loaded (DKMS may have
  failed for the running kernel) and starts them, after unloading a loaded
  module.

A Machine Owner Key enrolled to sign the module stays enrolled. To remove
it, give `mokutil` the certificate you enrolled (`MOK.der`, or DKMS's
`/var/lib/dkms/mok.pub`):

```bash
sudo mokutil --delete MOK.der    # asks for a one-time password
```

Reboot; MokManager starts before the system: choose *Delete MOK*,
*Continue*, *Yes*, enter that password, and reboot.

**Going back** to the kernel-module version: uninstall this version
([Uninstalling](#uninstalling)), then install tag `c-module-final` as that
version's `docs/install.md` describes (SteamOS: `bash install.sh --ref
c-module-final`).

## TV volume

SteamOS's WirePlumber profile sends HDMI volume changes to `cec-audio-control`
only for AMD's HDMI audio card (`HDA ATI HDMI`). A WirePlumber drop-in sets
the same properties for the NVIDIA HDMI audio card (`HDA NVidia`). It
matters only with `cec-audio-control` installed (SteamOS, or Valve's
packages elsewhere).

- The drop-in fixes the PC's HDMI output at full volume and sends volume
  changes to the TV through `cec-audio-control`, which only works over CEC,
  so it must not outlive CEC. `nvidia-dp-cec-volume@USER.service` writes it
  at boot only if `nvidia-dp-cec-holder.service` is enabled and the kernel
  has `pulse8-cec`, removes it otherwise and when stopped, and restarts
  WirePlumber, which reads drop-ins only when it starts.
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
That is cecd's behaviour, not nvidia-dp-cec's. To keep the PC running when
the TV goes off, turn off **Sleep when turning off the TV** in Steam's
settings, under HDMI CEC. Steam writes it to cecd as `allow_standby`;
without Steam (cecd alone), set `allow_standby = false` in a file under
`~/.config/cecd/config.d/`.

## Uninstalling

- **SteamOS:** `bash install.sh --uninstall` (`--dry-run` shows what it
  would do). It stops and disables the volume instances (removing the
  drop-in), `nvidia-dp-cecd` and the holder (removing every `/dev/cecN`;
  cecd copes), deletes the units, the resume barrier's drop-ins and
  `/home/.nvidia-dp-cec`, and unloads `pulse8-cec` and `serport` unless
  something else uses them. It removes a kernel-module install the same way.
- **Arch:** `sudo pacman -R nvidia-dp-cec`. It stops and disables the volume
  instances (removing the drop-in) and both services; the resume barrier
  goes with the package. `pulse8-cec` and `serport` stay loaded until reboot
  or `sudo modprobe -r pulse8-cec serport`.

A drop-in you added with `systemctl edit` stays; remove it first with
`sudo systemctl revert nvidia-dp-cecd`.

## Troubleshooting

Where to look:

```bash
systemctl status nvidia-dp-cec-holder nvidia-dp-cecd   # are both running?
sudo nvidia-dp-cecd status                             # the holder's ports: display, /dev/cecN, serioN, physical address
journalctl -b -u nvidia-dp-cec-holder                  # the holder: ports, /dev/cecN created and gone, suspend
journalctl -b -u nvidia-dp-cecd                        # the daemon: driver, displays, adapters, errors
journalctl -b -u systemd-suspend -g 'resume barrier'   # the resume barrier: what it waited for, and how long
cec-ctl -d0                                            # /dev/cec0: driver pulse8-cec, adapter serioN, physical address
systemctl status 'nvidia-dp-cec-volume@*'              # TV volume drop-in
```

On SteamOS the binary is `/home/.nvidia-dp-cec/bin/nvidia-dp-cecd`.

`status` prints the running holder's protocol and build, this binary's, then
one line per port:

```
holder protocol 1.0 build 9c41d2e07a3b5f18
binary protocol 1.0 build 9c41d2e07a3b5f18
0000:01:00.0/0x00000200 node /dev/cec0 adapter serio1 pts 3 pa 2.0.0.0 daemon attached state live claimed
```

The port's key is the GPU's PCI address and RM's display id (the `DP
display` of [probe](#check-your-adapter)); `claimed` means a CEC
application (cecd, `cec-ctl --playback`) configured the adapter, `idle`
that none did. A `state` other than `live` means the port is re-creating
its `/dev/cecN` after a suspend.

A working start, among other lines. The holder:

```
holder protocol 1.0 build 9c41d2e07a3b5f18 on /run/nvidia-dp-cec/holder.sock
the daemon connected; 0 port(s) to re-open
0000:01:00.0/0x00000200: Pulse-Eight emulation on /dev/pts/3 (handle 1)
0000:01:00.0/0x00000200: /dev/cec0 on serio1 (pts 3)
```

The daemon:

```
nvidia-dp-cecd running (NVIDIA driver 620.85.02, holder protocol 1.0, unregister delay 60 s)
NVIDIA DP-1: GPU 0000:01:00.0 display 0x200, DRM card0 connector DP-1
NVIDIA DP-1: holder port new
NVIDIA DP-1: physical address 2.0.0.0 (TCL)
NVIDIA DP-1: /dev/cec0
```

Daemon lines about an adapter begin with its name (`NVIDIA DP-1:`, or
`NVIDIA DP 0x200:` when no DRM connector shows the display); lines about its
tunneling registers and polling begin with its GPU and display,
`GPU 0000:01:00.0 display 0x200:` (for example `… adapter lost its CEC state,
re-armed`). Warnings start with `warning:`, errors with `error:`. `-v` adds
`debug:` lines (see [Debug logging](#debug-logging)).

When the daemon stops, it logs `stopping; the holder keeps every /dev/cecN`
and the holder `the daemon disconnected; keeping 1 port(s)`. A daemon that
starts again re-opens the same port (`holder port kept; its adapter's state
follows`), and the same `/dev/cecN` keeps its configuration. At a suspend the
holder logs `the serio port died`, then `registering again, N ms after the
death` and the new `/dev/cecN` after wake-up.

Common failures:

|Symptom|Cause and fix|
|---|---|
|`nvidia-dp-cec-holder.service` fails with `modprobe: FATAL: Module pulse8-cec not found`|The running kernel lacks `pulse8-cec` (`CONFIG_USB_PULSE8_CEC`) or `serport`: boot a kernel that has them ([Requirements](../README.md#requirements))|
|At boot the daemon logs `/dev/nvidiactl does not exist yet; waiting up to 30 s for the NVIDIA driver's device nodes`|Normal: the daemon started before the NVIDIA driver created its device nodes, and goes on once they appear|
|The daemon exits with status 4, and systemd restarts it after 2 s, growing to 60 s|Not ready yet. `error: /dev/nvidiactl: …` after the 30 s wait: the NVIDIA driver isn't loaded. `no usable NVIDIA GPU with a display yet`: no GPU drives a display yet. `holder /run/nvidia-dp-cec/holder.sock: … (is nvidia-dp-cec-holder.service running?)`: the holder isn't running; see its status|
|The daemon exits with status 2 and stays stopped|This system can't be served: `must run as root …`, `NVIDIA driver … is too old: 535 or newer is required`, `no NVIDIA GPU found`. Fix the cause, then `sudo systemctl start nvidia-dp-cecd`|
|The daemon exits with status 3: `holder /run/nvidia-dp-cec/holder.sock: it speaks protocol X.Y, this binary …`|An older holder is still running after an update. The installers restart it; by hand: `sudo systemctl restart nvidia-dp-cec-holder` (every `/dev/cecN` is re-created once)|
|No `/dev/cecN` on a connected display|The adapter doesn't tunnel CEC ([probe](#check-your-adapter) it), or a service isn't running (`systemctl status nvidia-dp-cec-holder nvidia-dp-cecd`)|
|cecd ignores a `/dev/cecN`; its log says `Could not add device /dev/cecN: … EACCES: Permission denied`|The node was created while no session was active on seat0, so it has no access ACL for the desktop user, and cecd doesn't retry: restart cecd (`systemctl --user restart cecd` as the desktop user). See the README's [Limits](../README.md#limits)|
|cecd sets another physical address than the daemon's, with several HDMI displays|cecd picks the address itself, because `/dev/cecN` has no DRM connector info. Set `physical_address` in cecd's configuration. See the README's [Limits](../README.md#limits)|
|No "TV volume" in Steam|The volume instance isn't enabled, or the holder's service wasn't enabled at boot (`systemctl status 'nvidia-dp-cec-volume@*'`)|
|The TV doesn't come on after a wake request|Some TVs (for example TCL) get stuck powering on when told to wake while still going into standby, up to about 15 s after it; a second wake request brings it on|
|`/dev/cecN` goes away when the TV has been off for a while, and cecd or Kodi lose it|The TV drops the HDMI hot-plug signal in standby, so RM reports the display disconnected, and the daemon gives up its port 60 s later. See [Keeping `/dev/cecN` while the display is gone](#keeping-devcecn-while-the-display-is-gone)|
|`cec-ctl -M` shows only messages to and from this PC|See [Monitoring all CEC traffic](#monitoring-all-cec-traffic)|

### Changing how the daemon runs

The sections below add options to the daemon's `run` command. They go in
the unit's `NVDPCECD_OPTS` variable through a drop-in, the same on SteamOS
and Arch:

```bash
sudo systemctl edit nvidia-dp-cecd.service
```

```ini
[Service]
Environment="NVDPCECD_OPTS=--unregister-delay 1000"
```

Keep the quotes: without them systemd reads each space as the start of
another variable. Several options go inside the one pair of quotes. Then
`sudo systemctl restart nvidia-dp-cecd`; `/dev/cecN` stays across the
restart. `sudo systemctl revert nvidia-dp-cecd` removes the drop-in.

### Keeping `/dev/cecN` while the display is gone

`run --unregister-delay SECONDS` sets how long the daemon keeps a display's
port, and with it its `/dev/cecN`, after RM last reported the display
connected: 60 by default, 0 to give it up at the next scan, 1000 or more (or
`never`) never to give it up (the meaning of `drm_dp_cec_unregister_delay` in
`drm_dp_cec.c`). While the display is gone, `/dev/cecN` has no physical
address, and the kernel's CEC core (`drivers/media/cec`) refuses to transmit
on it until the display is back. The daemon's start line shows the value in
use (`unregister delay 60 s`, or `never`).

### Monitoring all CEC traffic

`/dev/cecN` passes on only the messages addressed to this PC and broadcasts:
`pulse8-cec` doesn't tell the daemon when `cec-ctl -M` (monitor-all) starts,
so the adapter keeps filtering. `run --snoop` turns on the adapter's
snooping whenever the adapter is enabled; every message on the bus then
reaches `cec-ctl -M`, and other programs, cecd included, still get only
their own and broadcast messages. Other devices' traffic appears only while
the TV is on. Use it for debugging only, and remove the drop-in afterwards.

### Debug logging

For a while, run the daemon with `-v`:

```ini
[Service]
Environment="NVDPCECD_OPTS=-v"
```

It logs tunneling and monitor-all on and off, the logical-address mask,
received and sent messages as hex, transmit results, DP IRQ events, and the
RM calls per minute. Remove the drop-in afterwards.

## Other distributions

A working install needs:

- a kernel with `serport` and `pulse8-cec` ([Requirements](../README.md#requirements));
- the daemon (Rust 1.82 or newer; `make static` builds a single static
  binary that runs on any distribution);
- `packaging/nvidia-dp-cec-holder.service` and
  `packaging/nvidia-dp-cecd.service`, with the binary's path filled in for
  `@DAEMON@`, both enabled;
- `packaging/90-nvidia-dp-cec.conf`, with `@DAEMON@` filled in, as a drop-in
  of each of the four sleep services.

Only SteamOS and Arch have an install path. Building by hand:
[`development.md`](development.md#building).
