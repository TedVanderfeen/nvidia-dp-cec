# nvidia-dp-cec

HDMI-CEC on Linux for NVIDIA GPUs, through DisplayPort→HDMI adapters that
support CEC-Tunneling-over-AUX.

Linux already supports CEC over DisplayPort adapters in the kernel
(`drm_dp_cec`), but only for display drivers that expose their DP AUX channel
to it: amdgpu, i915 and nouveau do, NVIDIA's driver does not. This project
adds a small kernel module that creates a standard `/dev/cecN`, plus a helper
service that talks to the adapter through the NVIDIA driver's own Resource
Manager API. Anything that already speaks Linux CEC then works with the NVIDIA
driver and no extra hardware: SteamOS / Steam's built-in HDMI-CEC settings (TV
wake/standby, remote control, volume), `cec-ctl`, libcec and Kodi.

**Status: early development.** Feasibility is confirmed and the architecture
is chosen; the module and helper are not written yet. Progress and findings: [`docs/planning/implementation-tracker.md`](docs/planning/implementation-tracker.md).

## Check your hardware

Requires root (the driver only allows AUX access to administrators) and NVIDIA
driver 535 or newer. Read-only; nothing is written to the adapter or display:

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

`CEC tunneling: yes` means the adapter will work. Without a compiler,
`sudo python3 tools/nvaux-probe.py` gives the raw register view instead.

## Contributing

Read [`AGENTS.md`](AGENTS.md) first: it has the architecture, layout and the
rules for touching the AUX channel safely.

## Licence

MIT, see [`LICENSE`](LICENSE).
