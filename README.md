# nvidia-dp-cec

HDMI-CEC on Linux for NVIDIA GPUs, through DisplayPort→HDMI adapters that
support CEC-Tunneling-over-AUX.

Linux supports CEC over DisplayPort adapters in the kernel (`drm_dp_cec`), but
only for display drivers that hand it their DP AUX channel: amdgpu, i915 and
nouveau do, NVIDIA's driver does not. `nvidia-dp-cec.ko` fills that gap with a
standard `/dev/cecN` for each adapter. No extra hardware is needed beyond the
adapter.

Anything that speaks Linux CEC then works with the NVIDIA driver:

- **SteamOS (primary target):** Steam's HDMI-CEC settings (wake the TV on
  resume, standby on suspend, TV remote as input, TV/AVR volume). SteamOS's CEC
  stack (cecd, steamos-manager, cec-audio-control) works unchanged once
  `/dev/cecN` exists; TV volume also needs a WirePlumber drop-in for the
  NVIDIA HDMI audio card, which the SteamOS installer adds.
- **Everywhere:** `cec-ctl`, libcec and the applications built on it, such as
  Kodi.

## Requirements

|Component|Requirement|
|---|---|
|Kernel|Linux 6.17 or newer with `CONFIG_RUST=y`, and kernel headers that include the Rust metadata (`rust/*.rmeta`). SteamOS and CachyOS kernels qualify|
|NVIDIA driver|Open kernel modules on a supported branch (565, 570, 575, 580, 590, 595, 610, 615, 620, 621) and a kernel without kCFI: the module alone. Anything else (closed driver, another branch from 535 on, or a kCFI kernel): the module plus the root helper|
|Adapter|A DisplayPort→HDMI adapter with CEC-Tunneling-over-AUX. Proven: Chrontel CH7218|
|Build|The exact rustc build that built your kernel; `make -C kmod` fetches it automatically for Arch-based kernels (Arch, CachyOS, SteamOS)|

The open kernel modules run on Turing (RTX 20 / GTX 16) and newer; Maxwell,
Pascal and Volta need the closed driver.

Many DP→HDMI adapters do not pass CEC through at all. Check yours before
building the module:

```bash
make static
sudo ./build/nvidia-dp-cec-helper probe
```

```
NVIDIA driver 620.85.02
GPU 0000:01:00.0 [10de:2d05]
  DP display 0x00000200: DPCD 1.2, adapter CH7218 (OUI 2b02f0, HW 4.4, FW 112.40 / 0x70.0x28) -> HDMI
    CEC tunneling: yes, snooping, multiple logical addresses
    DRM connector: card0-DP-1 (card 0, connector id 1147)
    EDID: 512 bytes, manufacturer TCL, CEC physical address 2.0.0.0
1 CEC-capable adapter found
```

`CEC tunneling: yes` means the adapter works. The probe is read-only and needs
root, because the driver only allows AUX access to administrators. Without a
compiler, `sudo python3 tools/nvaux-probe.py` shows the raw registers instead.

## How it works

The adapter carries CEC over DisplayPort: the GPU reads and writes CEC
messages through a block of adapter registers (DPCD `0x3000`–`0x30FF`) on the
DP AUX channel. The module registers each adapter with the kernel CEC
framework, with its DRM connector and the TV's physical address from the
EDID. The framework handles the CEC protocol; the module only moves messages
between the framework and the adapter registers.

The module reaches the registers in one of two ways, chosen once at install
time from the driver and the kernel (see Requirements); the module never
switches at run time:

- **RM backend:** the module calls the NVIDIA driver's Resource Manager
  itself. Nothing runs in userspace.
- **Helper backend:** the module exposes `/dev/nvidia-dp-cec` and a small root
  helper (`nvidia-dp-cec-helper run`) does the register access.

Details, including how the module stays out of the NVIDIA driver's way:
[`docs/architecture.md`](docs/architecture.md).

## Status

|Part|State|
|---|---|
|Helper (`src/`)|Done (below)|
|Kernel module (Rust, both backends)|Runs on the test rig with both backends; checks still open (below)|
|Packaging (SteamOS install script, Arch packages with DKMS)|SteamOS script installed on the test rig: install, in-place update, reboot and uninstall verified. Arch packages build and their DKMS build is tested, not yet installed on a machine|

Verified on the test rig (RTX 5060, open driver 620.85.02, SteamOS 3.9.8,
CH7218 adapter, TCL TV) with the Rust module, using the in-kernel RM backend
unless noted:

- `/dev/cec0` appears with the right DRM connector and physical address; the
  kernel claims a logical address and answers the TV's queries.
- `cec-ctl` queries to the TV (power status, OSD name, CEC version) get
  answers in 94–441 ms.
- TV standby and wake, and the TV remote's arrow, select and back keys.
- SteamOS's cecd picks up the device: remote keys reach its input device, and
  the TV goes to standby when the PC suspends and wakes when it resumes. The
  adapter recovers after suspend/resume and after the TV is turned off.
- In Gaming Mode: Steam's HDMI-CEC settings are all available except "Resume
  from sleep when turning on the TV" (the GPU and adapter are unpowered in
  sleep, so the TV cannot wake the PC); sleep from Steam's power menu and
  controller wake turn the TV off and on.
- TV volume from Steam's slider (Quick Access shows a "TV volume" row),
  through `cec-audio-control`. This needs a WirePlumber drop-in, because
  SteamOS enables CEC volume only for AMD's HDMI audio card; the installer
  adds it together with the module.
- Replugging the HDMI cable: the adapter comes back with its DRM connector.
- The helper backend, with the existing helper: the same queries and remote
  keys work; restarting the helper within 5 s keeps `/dev/cec0`.
- Idle CPU: the RM backend uses about 0.22 % of one CPU core, waking on
  DisplayPort IRQ events (the helper with the earlier C module: 0.23 %).
- Installed with the SteamOS script, the module loads at boot and cecd picks
  it up without any manual step.

Not yet checked: `cec-compliance`; long-running use; link retraining; the
closed driver; more than one GPU.

Known TV quirk: the test rig's TCL TV gets stuck powering on when told to wake
while it is still going into standby (it failed 8 and 13 s after standby,
worked from 15 s); a second wake request brings it on. Normal sleep and wake
are well outside that window.

Progress, and every decision and finding with its evidence:
[`docs/planning/implementation-tracker.md`](docs/planning/implementation-tracker.md).

## Installing

SteamOS, as the `deck` user (it asks for sudo; `--dry-run` shows its
decision and changes first; run it again after each SteamOS update that
brings a new kernel):

```bash
packaging/steamos/install.sh
packaging/steamos/uninstall.sh      # remove
```

Arch Linux and derivatives (CachyOS, …): two packages built from this
checkout, the module through DKMS (rebuilt for every kernel) and, only where
the closed driver, an unlisted driver branch or a kCFI kernel needs it, the
helper. `nvidia-dp-cec-check`, run by a pacman hook, says which applies:

```bash
cd packaging/arch
makepkg -s
sudo pacman -U "$(makepkg --packagelist | grep /nvidia-dp-cec-dkms-)"
sudo pacman -U "$(makepkg --packagelist | grep /nvidia-dp-cec-helper-)"   # only if the check says so
```

Other distributions: not yet. Fedora's and Bazzite's kernel headers lack the
Rust metadata the module builds against, and Debian's and Ubuntu's are
unchecked.

What goes where, updating, TV volume and Secure Boot (MOK signing):
[`docs/install.md`](docs/install.md).

## Building

```bash
make test             # helper unit tests (plus the module's Rust logic tests if cargo is installed)
make static           # helper: build/nvidia-dp-cec-helper, static
make -C kmod W=1      # module: kmod/nvidia-dp-cec.ko, for the running kernel
```

Toolchain details, building for another kernel (such as SteamOS's) and
loading the module by hand: [`docs/building.md`](docs/building.md).

## Further reading

- [HDMI-CEC on the ArchWiki](https://wiki.archlinux.org/title/HDMI-CEC): CEC
  on Linux in practice, including `cec-ctl` usage and adapters.
- [HDMI CEC in the kernel's admin guide](https://docs.kernel.org/admin-guide/media/cec.html):
  the kernel CEC framework and its tools (`cec-ctl`, `cec-compliance`).

## Licence

MIT, see [`LICENSE`](LICENSE). The kernel module is `Dual MIT/GPL`.
