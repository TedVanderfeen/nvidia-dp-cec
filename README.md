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

Requires root (the driver only allows AUX access to administrators). Read-only;
nothing is written to the adapter or display:

```bash
sudo python3 tools/nvaux-probe.py
```

Look for a connected `DP_A`/`DP_B` display whose `0x3000` line starts with an
odd byte (bit 0 set = CEC tunneling supported), e.g.
`0x3000 CEC tunneling 0x3000-0x3004 ... data=07 00 00 00 00`.

## Contributing

Read [`AGENTS.md`](AGENTS.md) first: it has the architecture, layout and the
rules for touching the AUX channel safely.

## Licence

MIT, see [`LICENSE`](LICENSE).
