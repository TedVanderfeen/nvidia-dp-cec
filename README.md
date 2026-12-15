# nvidia-dp-cec

HDMI-CEC on Linux for NVIDIA GPUs, through DisplayPort→HDMI adapters that
support CEC-Tunneling-over-AUX.

Linux supports CEC over DisplayPort adapters in the kernel (`drm_dp_cec`), but
only for display drivers that hand it their DP AUX channel: amdgpu, i915 and
nouveau do, NVIDIA's driver does not. `nvidia-dp-cec.ko` fills that gap. It
creates a standard `/dev/cecN` for each adapter and talks to the adapter
through the NVIDIA driver's own Resource Manager. No extra hardware is needed
beyond the adapter.

Anything that speaks Linux CEC then works with the NVIDIA driver:

- **SteamOS:** Steam's HDMI-CEC settings (wake the TV on resume, standby on
  suspend, TV remote as input, TV/AVR volume). SteamOS's CEC stack (cecd,
  steamos-manager, cec-audio-control) works unchanged once `/dev/cecN` exists.
- **Everywhere:** `cec-ctl`, libcec and the applications built on it, such as
  Kodi.

SteamOS on NVIDIA is the primary target.

## Requirements

|Component|Requirement|
|---|---|
|Kernel|Linux 6.17 or newer with `CONFIG_RUST=y`, and kernel headers that include the Rust metadata (`rust/*.rmeta`). SteamOS and CachyOS kernels qualify|
|NVIDIA driver|Open kernel modules 565 or newer: the module does everything itself. Closed driver, or 535–560: the module plus the root helper|
|Adapter|A DisplayPort→HDMI adapter with CEC-Tunneling-over-AUX. Proven: Chrontel CH7218|
|Build|The exact rustc build that built your kernel; `make -C kmod` fetches it automatically for Arch-based kernels (Arch, CachyOS, SteamOS)|

The open kernel modules run on Turing (RTX 20 / GTX 16) and newer. Maxwell,
Pascal and Volta need the closed driver, and therefore the helper.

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

The module has two backends and picks one when it loads:

- **RM backend:** on the open NVIDIA driver 565+, the module calls the
  driver's Resource Manager itself. Nothing runs in userspace.
- **Helper backend:** on the closed driver, older drivers and kCFI kernels,
  the module exposes `/dev/nvidia-dp-cec` and a small root helper
  (`nvidia-dp-cec-helper run`) does the register access.

Details, including how the module stays out of the NVIDIA driver's way:
[`docs/architecture.md`](docs/architecture.md).

## Status

|Part|State|
|---|---|
|Helper (`src/`)|Done. Proven on the test rig with the former C module (below)|
|Kernel module (Rust, both backends)|Being integrated; not yet run on hardware|
|Packaging (DKMS, systemd unit, SteamOS install)|Not started|

Proven on the test rig (RTX 5060, open driver 620.85.02, SteamOS 3.9.8,
CH7218 adapter, TCL TV), with the helper and the C module that preceded the
Rust one:

- `/dev/cec0` appears with the right DRM connector and physical address; the
  kernel claims a logical address and answers the TV's queries.
- `cec-ctl` queries to the TV (power status, OSD name, CEC version) get
  answers in 18–57 ms.
- SteamOS's cecd picks up the device and configures it.
- Stopping the helper removes `/dev/cec0`; restarting it within 5 s
  reattaches the adapter.
- The helper idles at 0.23 % of one CPU core, waking on DisplayPort IRQ
  events.

Not yet checked: `cec-compliance`; SteamOS wake/standby, remote and volume
end to end; recovery after TV power cycles, replugging, suspend/resume and
link retraining; the closed driver; more than one GPU.

Progress and findings: [`docs/planning/implementation-tracker.md`](docs/planning/implementation-tracker.md).

## Building

```bash
make test             # helper unit tests (plus the module's Rust logic tests if cargo is installed)
make static           # helper: build/nvidia-dp-cec-helper, static
make -C kmod W=1      # module: kmod/nvidia-dp-cec.ko, for the running kernel
```

No packages or install script exist yet. Toolchain details, building for
another kernel (such as SteamOS's) and loading the module by hand:
[`docs/building.md`](docs/building.md).

## Contributing

The planning tracker records every decision and finding with its evidence.
Changes that touch the AUX channel follow the safety rules summarised in
[`docs/architecture.md`](docs/architecture.md).

## Licence

MIT, see [`LICENSE`](LICENSE). The kernel module is `Dual MIT/GPL`.
