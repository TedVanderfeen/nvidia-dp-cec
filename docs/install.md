# Installing

Requirements (kernel, NVIDIA driver, adapter, toolchain) are in the
[README](../README.md#requirements). How the parts fit together, and building
by hand: [`development.md`](development.md).

## Check your adapter

Many DisplayPort→HDMI adapters don't pass CEC through. The daemon's `probe`
command reports, read-only, whether yours does. It needs the NVIDIA driver
loaded and root, because RM's AUX control,
`NV0073_CTRL_CMD_DP_AUXCH_CTRL`, is privileged; nothing of nvidia-dp-cec
has to be installed or running.

**Before installing,** with the latest release's static binary, which runs
on any x86_64 distribution. This unpacks the release into
`nvidia-dp-cec-<version>/` in the current directory; delete that afterwards:

```bash
curl -fsSL https://github.com/TedVanderfeen/nvidia-dp-cec/releases/latest/download/nvidia-dp-cec-x86_64.tar.gz | tar -xz
sudo nvidia-dp-cec-*/build/nvidia-dp-cecd probe
```

From a git checkout, after `pixi run build` (or `make` with a system Rust): `sudo ./build/nvidia-dp-cecd probe`.

**After installing:**

```bash
sudo nvidia-dp-cecd probe                            # /usr/local/bin, or /usr/bin from the Arch package
sudo /home/.nvidia-dp-cec/bin/nvidia-dp-cecd probe   # SteamOS
```

The output:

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
only to name the display in its log.

**With Python instead,** `tools/nvaux-probe.py` needs only Python 3 and
prints the raw DPCD bytes: receiver capabilities (`0x0000`), sink and branch
OUI/ID (`0x0400`, `0x0500`) and `0x3000`–`0x3004`; bit 0 of `0x3000` set
means the adapter tunnels CEC. Without a checkout:

```bash
curl -fsSL https://raw.githubusercontent.com/TedVanderfeen/nvidia-dp-cec/main/tools/nvaux-probe.py | sudo python3 -
```

In a checkout: `sudo python3 tools/nvaux-probe.py`.

The kernel must have `serport` and `pulse8-cec`; this prints the path of each
module, or `(builtin)`, and fails when one is missing:

```bash
modinfo -n serport pulse8-cec
```

## The installer

One script installs, updates and removes nvidia-dp-cec on SteamOS, Bazzite,
Fedora, Debian, Ubuntu, Arch Linux and CachyOS (on Arch and CachyOS the
[package](#arch-linux-and-cachyos) is the other way). Run it as your desktop
user (on SteamOS `deck`), not with sudo; it asks for sudo for the install
steps (on SteamOS set a password with `passwd` first if you have none):

```bash
curl -fsSL https://raw.githubusercontent.com/TedVanderfeen/nvidia-dp-cec/main/packaging/install.sh | bash
```

Options go after `bash -s --`; for example, to see first what it would do
(`--dry-run`), or to remove it again (`--uninstall`):

```bash
curl -fsSL https://raw.githubusercontent.com/TedVanderfeen/nvidia-dp-cec/main/packaging/install.sh | bash -s -- --dry-run
```

To keep the script, download it and run it as a file instead:
`curl -fsSLO …/install.sh`, then `bash install.sh [OPTIONS]`.

Downloaded on its own like this, `install.sh` installs the latest release:
it downloads `nvidia-dp-cec-x86_64.tar.gz` from the repository's
[releases](https://github.com/TedVanderfeen/nvidia-dp-cec/releases) with its
`.sha256`, checks it, unpacks it, runs the installer inside it and deletes
the download afterwards. A release carries the daemon already built (a
static x86_64 binary), so nothing is built on your system and no toolchain
is needed. Run from an unpacked release
(`nvidia-dp-cec-<version>/packaging/install.sh`), it installs that release;
run from a git checkout, it builds that tree as it is, uncommitted changes
included ([Building from source](#building-from-source)).

|Option|Effect|
|---|---|
|`--dry-run`|Builds nothing and changes nothing: prints the build plan, the files it would install and every change it would make. It still downloads|
|`--ref TAG`|Install the release `TAG` (for example `v0.1.0`) instead of the latest; with `--from-source`, the source to build (a tag, branch or commit; default `main`)|
|`--archive FILE`|Install a release tarball you already have, `nvidia-dp-cec-x86_64.tar.gz` from a release page: nothing is downloaded. When `FILE.sha256` (the release's checksum file) is beside it, the tarball is checked against it|
|`--from-source`|Download the source instead of a release and build it ([Building from source](#building-from-source))|
|`--user NAME`|The desktop user for [TV volume](#tv-volume); default the user running the script|
|`--uninstall`|Remove everything ([Uninstalling](#uninstalling))|

`--ref`, `--archive` and `--from-source` are for the downloaded script; the
one inside a tree installs that tree.

The script:

1. stops at once when the running kernel lacks `serport` or `pulse8-cec`
   ([what each system needs](#what-each-system-needs)), when systemd is not
   running, and, outside SteamOS, when the Arch package `nvidia-dp-cec` is
   installed (update or remove that with pacman);
2. installs the daemon, the install scripts (`lib/`), the volume drop-in
   template (`share/`) and `version` (the installed version: the release
   tag, the downloaded ref and its commit, or the checkout's
   `r<commits>.<hash>`, with `-dirty` for local changes), in the layout
   below;
3. installs in `/etc/systemd/system`: `nvidia-dp-cec-holder.service` and
   `nvidia-dp-cecd.service`, both enabled; the resume barrier's drop-in in
   each sleep service's `.service.d` directory; and
   `nvidia-dp-cec-volume@.service`, with `nvidia-dp-cec-volume@USER.service`
   enabled for the desktop user when cec-audio-control is installed
   (SteamOS);
4. with SELinux enabled (Fedora, Bazzite), restores the default SELinux
   contexts of the installed files;
5. puts the new build into service: when the holder's part of the binary
   changed, it restarts the holder, which re-creates every `/dev/cecN` once
   (cecd and cec-audio-control find the new ones by themselves); otherwise it
   restarts only `nvidia-dp-cecd`, and `/dev/cecN` stays. Then it starts
   whatever isn't running yet.

|Part|SteamOS|Every other system|
|---|---|---|
|The daemon|`/home/.nvidia-dp-cec/bin/nvidia-dp-cecd`|`/usr/local/bin/nvidia-dp-cecd`|
|Install scripts, volume template, `version`|`/home/.nvidia-dp-cec/{lib,share,version}`|`/usr/local/lib/nvidia-dp-cec/{lib,share,version}`|
|Units and the resume barrier|`/etc/systemd/system/`; of `/home` only `/home/.nvidia-dp-cec` is visible to the units, read-only|`/etc/systemd/system/`|

SteamOS replaces its root filesystem on every update and keeps only an
allowlist of `/etc`, so everything but the units lives in
`/home/.nvidia-dp-cec` (root-owned), which updates keep. On Bazzite and
Fedora Atomic, `/usr/local` is `/var/usrlocal`, which is writable and kept
across image updates.

It ends with `installed nvidia-dp-cec <version>` and the commands to check
the result.

**To update,** run the same command again (it installs the latest
release), or `git pull` in the checkout and run it there. **An OS or kernel
update needs nothing:** nothing is built for the kernel. A kernel without
`pulse8-cec` makes `nvidia-dp-cec-holder.service` fail at boot (`systemctl
status nvidia-dp-cec-holder`).

### What each system needs

Every system needs the kernel modules `serport` and `pulse8-cec`; the
installer checks for them with `modinfo -n serport pulse8-cec` (see
[Check your adapter](#check-your-adapter)) and stops when one is missing.
Some distributions ship part of their kernel's modules in a separate
package; when the check fails, install the one for your running kernel:

|System|Install with|What the module check may need|
|---|---|---|
|SteamOS|the installer|nothing: SteamOS's kernel has both|
|Bazzite, Fedora Atomic|the installer|Bazzite builds its own kernel; if the check fails, the modules are missing from that kernel|
|Fedora|the installer|`kernel-modules-$(uname -r)` (the Cloud and minimal images lack it)|
|Debian|the installer|nothing: Debian's `linux-image` packages carry every module|
|Ubuntu|the installer|`linux-modules-extra-$(uname -r)` (the cloud images lack it)|
|Arch Linux, CachyOS|the [package](#arch-linux-and-cachyos) or the installer|nothing with Arch's `linux` or CachyOS's kernels|

Only SteamOS has been tested on hardware ([Status](../README.md#status)).

### Building from source

`--from-source` downloads the source of `--ref` (default `main`) from GitHub
instead of a release; run from a git checkout, the script builds the
checkout. Releases exist for x86_64 only; other machines build from source.

- **SteamOS** has no compiler, so the script builds in a throwaway chroot:
  an overlay of the running root filesystem on a tmpfs, into which pacman
  installs `gcc`, `make`, `rust` and `rust-musl` from Valve's own
  repositories. It builds a static binary there and undoes every mount
  afterwards; nothing of the chroot reaches the disk. A failed build leaves
  its log in `/tmp/nvidia-dp-cec-build.log`.
- **Elsewhere** it builds as you, in the tree: `make static` when Rust's
  musl target is installed (Arch: `rust-musl`; rustup: `rustup target add
  x86_64-unknown-linux-musl`), else `make`, a binary linked against the
  system's glibc. Both need Rust 1.81 or newer, cargo, `make` and a C
  compiler (the linker); without cargo the script stops and says so.

## Arch Linux and CachyOS

The Arch package is built from source with `makepkg`. Needs `base-devel` and
`git`. `makepkg -s` installs the rest of the build dependencies (`rust`), and
its `check()` runs the host tests. The package is built from the checkout's
committed `HEAD`; uncommitted changes are left out.

```bash
git clone https://github.com/TedVanderfeen/nvidia-dp-cec
cd nvidia-dp-cec/packaging
makepkg -si
```

It builds one package, `nvidia-dp-cec`; installing it enables and starts
both services, and warns when the running kernel lacks `serport` or
`pulse8-cec`. The [installer](#the-installer) is the other way; use one of
the two. The installer refuses while the package is installed; before
installing the package, remove an installer's install
([Uninstalling](#uninstalling)), whose units in `/etc/systemd/system` would
hide the package's.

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

## What gets installed

Every install, the installer's or the Arch package's, has the same parts,
all from the one binary `nvidia-dp-cecd`:

- `nvidia-dp-cec-holder.service`, the port holder: it loads the kernel's
  `serport` and `pulse8-cec` modules and keeps an emulated Pulse-Eight dongle,
  and with it a `/dev/cecN`, for each display the daemon asks for;
- `nvidia-dp-cecd.service`, the daemon: it finds the CEC-capable displays
  and carries their CEC traffic through the NVIDIA driver;
- the resume barrier, a drop-in for `systemd-suspend.service`,
  `systemd-hibernate.service`, `systemd-hybrid-sleep.service` and
  `systemd-suspend-then-hibernate.service`: after a system sleep, logind
  announces the resume only once cecd has configured the re-created `/dev/cecN`
  (at most 1.5 s later), so cecd's wake request reaches the TV;
- `nvidia-dp-cec-volume@.service`, for [TV volume](#tv-volume).

The holder and daemon services are enabled and start at boot.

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

The installer enables it for the user running it (`deck` on SteamOS;
`--user NAME` for another desktop user) when cec-audio-control is
installed. With the Arch package, enable it yourself:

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

- **The installer:**

  ```bash
  curl -fsSL https://raw.githubusercontent.com/TedVanderfeen/nvidia-dp-cec/main/packaging/install.sh | bash -s -- --uninstall
  ```

  (or `bash install.sh --uninstall` with a downloaded script; `--dry-run`
  shows what it would do; the downloaded script downloads a release for
  it, or takes `--archive FILE`).

  It stops and disables the volume instances (removing the drop-in),
  `nvidia-dp-cecd` and the holder (removing every `/dev/cecN`; cecd copes),
  deletes the units, the resume barrier's drop-ins and the installed files
  (`/home/.nvidia-dp-cec` on SteamOS, `/usr/local/bin/nvidia-dp-cecd` and
  `/usr/local/lib/nvidia-dp-cec` elsewhere), and unloads `pulse8-cec` and
  `serport` unless something else uses them.
- **The Arch package:** `sudo pacman -R nvidia-dp-cec`. It stops and
  disables the volume instances (removing the drop-in) and both services;
  the resume barrier goes with the package. `pulse8-cec` and `serport` stay
  loaded until reboot or `sudo modprobe -r pulse8-cec serport`.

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

On SteamOS the binary is `/home/.nvidia-dp-cec/bin/nvidia-dp-cecd`, outside
`PATH`.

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

<details>
<summary>Healthy output: <code>status</code> and the logs</summary>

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

</details>

### Changing how the daemon runs

The sections below add options to the daemon's `run` command. They go in
the unit's `NVDPCECD_OPTS` variable through a drop-in, the same on every
system:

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

## Other systems

The installer needs systemd. Without it, a working install needs:

- a kernel with `serport` and `pulse8-cec` ([Requirements](../README.md#requirements));
- the daemon (Rust 1.81 or newer; `make static` builds a single static
  binary that runs on any distribution);
- `packaging/nvidia-dp-cec-holder.service` and
  `packaging/nvidia-dp-cecd.service`, with the binary's path filled in for
  `@DAEMON@`, both enabled;
- `packaging/90-nvidia-dp-cec.conf`, with `@DAEMON@` filled in, as a drop-in
  of each of the four sleep services.

Building by hand: [`development.md`](development.md#building).
