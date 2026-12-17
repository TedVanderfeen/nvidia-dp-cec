# DisplayPort→HDMI adapters

`nvidia-dp-cec` works with **active** DisplayPort→HDMI adapters that implement
**CEC-Tunneling-over-AUX** (VESA DisplayPort 1.3+, DPCD registers
`0x3000`–`0x30FF`).

Passive DisplayPort→HDMI cables and adapters (DP++ / Dual-Mode) do **not**
implement CEC tunneling over AUX and will not work. Many active adapters also
omit CEC tunneling or leave it disabled in firmware.

Always test your adapter with [`nvidia-dp-cecd probe`](install.md#check-your-adapter)
— `CEC tunneling: yes` confirms the adapter exposes the DPCD CEC block.

## Tested with `nvidia-dp-cec`

| Bridge chip | DPCD / OUI | Status | Notes |
| --- | --- | --- | --- |
| **Chrontel CH7218** | OUI `2b02f0`, HW `4.4`, FW `112.40` (`0x70.0x28`) | Works | Tested with SteamOS 3.9.8, NVIDIA open driver 620.85.02, TCL TV (wake, standby, remote keys, volume, suspend/resume, HDMI replug). Firmware quirks (mask reset on enable, broadcast bit required, rare dropped TX completion during TV power-on burst) are handled by `nvidia-dp-cecd`. |

## What to look for when shopping

Retail listings rarely state the internal bridge chip. In general:

- Look for an **active** DisplayPort 1.4 → HDMI 2.0 or HDMI 2.1 adapter (often
  marketed as 4K@60Hz HDR or 4K@120Hz / 8K@60Hz active adapters) rather than a
  passive cable.
- Check whether the listing or user reviews mention HDMI-CEC support, or check
  community compatibility lists such as the
  [ArchWiki HDMI-CEC page](https://wiki.archlinux.org/title/HDMI-CEC).
- In the Linux `drm_dp_cec` ecosystem (AMD/Intel GPUs), CEC tunneling is most
  commonly found on adapters built around Chrontel (e.g. CH7218), Parade,
  Synaptics, Realtek, or MegaChips/Kinetic active DP→HDMI bridge chips. Only
  **Chrontel CH7218** has been tested with `nvidia-dp-cec` so far, though any
  adapter that conforms to VESA DP 1.3+ CEC-Tunneling-over-AUX should work.
- Adapters behind a DisplayPort **MST hub** are not supported (DisplayPort does
  not define CEC interrupt delivery through MST branches).

## Report your adapter

Have you tested another DisplayPort→HDMI adapter (working or not)? Please
[open an Adapter Report issue](https://github.com/TedVanderfeen/nvidia-dp-cec/issues/new?template=adapter_report.yml)
or submit a pull request adding it to the table above with your
`nvidia-dp-cecd probe` output.
