// SPDX-License-Identifier: GPL-2.0-or-later

//! The bodies of the `probe` and `test-tx` commands over any [`RmClient`]: the same `Session`,
//! `Gpu`, `GpuAux` and `crate::tunnel` the engine uses; only the printing and the loops are
//! added. No I/O of its own beyond the output: the host tests run these against `FakeRm`
//! (design §3.1; no GPU needed).

use std::io::{self, Write};

use crate::aux::{self, AuxError};
use crate::discover::{name_str, Connector, Lookup};
use crate::dpcd::*;
use crate::edid;
use crate::host::{Host, Level, PciAddr, PhysAddr};
use crate::rm::abi::{Nv0073CtrlSpecificGetEdidV2Params, RmParams};
use crate::rm::gpu::Gpu;
use crate::rm::session::Session;
use crate::rm::RmClient;
use crate::scan::{GpuDisplays, DISPLAY_BITS};
use crate::tunnel::{self, Probe, TxResult, CEC_LOG_ADDR_BROADCAST};

/// The `strerror()` text of an AUX error's errno (glibc).
pub(crate) fn strerror(e: AuxError) -> &'static str {
    match e {
        AuxError::Io(_) => "Input/output error",
        AuxError::TimedOut(_) => "Connection timed out",
        AuxError::Inval => "Invalid argument",
    }
}

/// The connected DisplayPort displays of `gpu` (a mask), none for a GPU whose displays an earlier
/// GPU of its RM device lists (SLI) or when discovery fails (logged).
fn dp_displays<R: RmClient, H: Host>(gpu: &Gpu<R>, host: &H) -> u32 {
    if !gpu.owns_display() {
        return 0;
    }
    gpu.connected_dp_displays(&mut GpuDisplays::new(), host).unwrap_or(0)
}

/// Display ids in a mask, lowest first.
fn ids(mask: u32) -> impl Iterator<Item = u32> {
    (0..DISPLAY_BITS).map(|bit| 1u32 << bit).filter(move |id| mask & id != 0)
}

/// The CEC adapter the NVIDIA driver registered itself on the GPU at the PCI address, if any (the
/// daemon: `crate::drm::driver_cec_adapter`).
pub(crate) type DriverCec<'a> = dyn Fn(PciAddr) -> Option<String> + 'a;

/// The first CEC-capable display, as (GPU index, display id), skipping the GPUs whose driver
/// tunnels CEC itself (`driver_cec`, logged): their adapters are the driver's.
pub(crate) fn first_cec_display<R: RmClient, H: Host>(
    s: &Session<R>,
    driver_cec: &DriverCec<'_>,
    host: &H,
) -> Option<(usize, u32)> {
    s.gpus().iter().enumerate().find_map(|(gi, gpu)| {
        if let Some(node) = driver_cec(gpu.pci()) {
            host.log(
                Level::Info,
                format_args!("GPU {}: skipped, the NVIDIA driver has its own CEC adapter /dev/{node}", gpu.pci()),
            );
            return None;
        }
        ids(dp_displays(gpu, host))
            .find(|&id| tunnel::probe(&mut gpu.aux(id, host), false).is_ok_and(|p| p.cec_capable()))
            .map(|id| (gi, id))
    })
}

/// Looks up the DRM connector that shows `edid` on the GPU at the PCI address.
pub(crate) type ConnectorLookup<'a> = dyn Fn(PciAddr, &[u8]) -> Result<Connector, Lookup> + 'a;

/// `probe`: every GPU the driver lists, the CEC adapter its driver registered itself if any, its
/// connected DisplayPort displays, their adapters, CEC tunnelling and DRM connector, read-only.
/// `connector` looks up the DRM connector showing an EDID on a GPU (the daemon:
/// `crate::drm::find_connector`), `driver_cec` the driver's own adapter.
pub(crate) fn probe<R: RmClient, H: Host, W: Write>(
    out: &mut W,
    version: &str,
    s: &Session<R>,
    connector: &ConnectorLookup<'_>,
    driver_cec: &DriverCec<'_>,
    host: &H,
) -> io::Result<()> {
    let mut edid_buf = Box::new(Nv0073CtrlSpecificGetEdidV2Params::zeroed());
    let mut cec = 0u32;
    let mut driver = false;
    writeln!(out, "NVIDIA driver {version}")?;
    for card in s.rm().cards() {
        let gpu = s.gpus().iter().find(|g| g.gpu_id() == card.gpu_id);
        writeln!(
            out,
            "GPU {} [{:04x}:{:04x}]{}",
            card.pci,
            card.vendor_id,
            card.device_id,
            if gpu.is_some() { "" } else { " (unavailable)" }
        )?;
        let Some(gpu) = gpu else {
            continue;
        };
        if let Some(node) = driver_cec(gpu.pci()) {
            writeln!(out, "  NVIDIA driver's own CEC adapter: /dev/{node} (nvidia-dp-cecd leaves this GPU to it)")?;
            driver = true;
        }
        let mask = dp_displays(gpu, host);
        if mask == 0 {
            writeln!(out, "  no connected DisplayPort displays")?;
        }
        for id in ids(mask) {
            let edid = gpu.edid(id, &mut edid_buf);
            let probe = tunnel::probe(&mut gpu.aux(id, host), true);
            cec += u32::from(probe.is_ok_and(|p| p.cec_capable()));
            print_display(out, id, probe, edid, || connector(gpu.pci(), edid))?;
        }
    }
    writeln!(out, "{} CEC-capable adapter{} found", cec, if cec == 1 { "" } else { "s" })?;
    if driver {
        writeln!(out, "The NVIDIA driver provides DisplayPort CEC itself here: use its /dev/cecN; nvidia-dp-cec is not needed")?;
    }
    Ok(())
}

fn print_display<W: Write>(
    out: &mut W,
    id: u32,
    probe: Result<Probe, AuxError>,
    edid: &[u8],
    connector: impl FnOnce() -> Result<Connector, Lookup>,
) -> io::Result<()> {
    const DS_TYPE: [&str; 8] = ["DP", "VGA", "DVI", "HDMI", "other", "none", "DP++", "wireless"];
    write!(out, "  DP display {id:#010x}: ")?;
    let p = match probe {
        Ok(p) => p,
        Err(e) => return writeln!(out, "DPCD unreadable ({})", strerror(e)),
    };
    write!(out, "DPCD {}.{}, {} ", p.caps[0] >> 4, p.caps[0] & 0xf, if p.is_branch { "adapter" } else { "sink" })?;
    print_ident(out, &p.ident)?;
    if p.is_branch {
        write!(out, " -> {}", DS_TYPE[usize::from(p.ds_port0 & DP_DS_PORT_TYPE_MASK)])?;
    }
    writeln!(out)?;

    if p.cec_capable() {
        writeln!(
            out,
            "    CEC tunneling: yes{}{}",
            if p.cec_cap & DP_CEC_SNOOPING_CAPABLE != 0 { ", snooping" } else { "" },
            if p.cec_cap & DP_CEC_MULTIPLE_LA_CAPABLE != 0 { ", multiple logical addresses" } else { "" }
        )?;
    } else {
        writeln!(out, "    CEC tunneling: no")?;
    }

    match connector() {
        Ok(c) => writeln!(out, "    DRM connector: {} (card {})", name_str(&c.name), c.card_no)?,
        Err(why) => writeln!(
            out,
            "    DRM connector: {}",
            match why {
                Lookup::NoDevice => "none (no DRM device for this GPU)",
                Lookup::NotFound => "not found (no connector has this EDID)",
                Lookup::Ambiguous => "ambiguous (several connectors have this EDID)",
            }
        )?,
    }

    if edid.is_empty() {
        return writeln!(out, "    EDID: not cached by the driver");
    }
    write!(out, "    EDID: {} bytes", edid.len())?;
    if let Ok(m) = edid::manufacturer(edid) {
        write!(out, ", manufacturer {}", String::from_utf8_lossy(&m))?;
    }
    match edid::phys_addr(edid) {
        Ok(pa) => writeln!(out, ", CEC physical address {}", PhysAddr(pa)),
        Err(_) => writeln!(out, ", no HDMI physical address"),
    }
}

/// `CH7218 (OUI 001cf8, HW 1.0, FW 1.2 / 0x01.0x02)`: vendors use both decimal and hex for the
/// firmware revision, so both are shown, as the kernel does.
fn print_ident<W: Write>(out: &mut W, ident: &[u8; DP_DEVICE_ID_LEN]) -> io::Result<()> {
    let name: String = ident[3..9]
        .iter()
        .take_while(|&&b| b != 0)
        .map(|&b| if b.is_ascii_graphic() || b == b' ' { char::from(b) } else { '?' })
        .collect();
    write!(
        out,
        "{} (OUI {:02x}{:02x}{:02x}, HW {}.{}, FW {}.{} / {:#04x}.{:#04x})",
        if name.is_empty() { "unnamed" } else { &name },
        ident[0],
        ident[1],
        ident[2],
        ident[9] >> 4,
        ident[9] & 0xf,
        ident[10],
        ident[11],
        ident[10],
        ident[11]
    )
}

/// One CEC message of `test-tx`: `    0.012 s rx 0 -> 4: 04:90:00  (Report Power Status: on)`.
fn print_msg<W: Write>(out: &mut W, dir: &str, ms: u64, msg: &[u8]) -> io::Result<()> {
    const POWER: [&str; 4] = ["on", "standby", "standby -> on", "on -> standby"];
    write!(out, "  {:7.3} s {} {:x} -> {:x}:", ms as f64 / 1000.0, dir, msg[0] >> 4, msg[0] & 0xf)?;
    for (i, b) in msg.iter().enumerate() {
        write!(out, "{}{:02x}", if i == 0 { " " } else { ":" }, b)?;
    }
    if let [_, 0x90, s] = msg {
        write!(out, "  (Report Power Status: {})", POWER.get(usize::from(*s)).unwrap_or(&"?"))?;
    }
    writeln!(out)
}

/// How long `test-tx` listens after its transmit.
pub(crate) const TEST_TX_LISTEN_MS: u64 = 2000;

/// `test-tx`: on the first CEC-capable adapter, enable tunnelling as logical address 4 (Playback
/// 1), send `<Give Device Power Status>` to the TV (0), print what comes back for
/// [`TEST_TX_LISTEN_MS`] (or until `stop`), then restore the adapter's control and mask
/// registers, control first, the mask with the broadcast bit kept (F11). Returns the exit code:
/// 0 if the TV answered, 1 if not, 2 on an adapter error.
pub(crate) fn test_tx<R: RmClient, H: Host, W: Write>(
    out: &mut W,
    s: &Session<R>,
    driver_cec: &DriverCec<'_>,
    host: &H,
    stop: &dyn Fn() -> bool,
) -> io::Result<u8> {
    const GIVE_POWER_STATUS: [u8; 2] = [0x40, 0x8f];
    let Some((gi, id)) = first_cec_display(s, driver_cec, host) else {
        host.log(Level::Err, format_args!("no CEC-capable adapter found"));
        return Ok(2);
    };
    let gpu = &s.gpus()[gi];
    writeln!(out, "adapter: display {id:#010x}")?;
    let mut a = gpu.aux(id, host);

    let mut ctl = [0u8];
    let mut mask = [0u8; 2];
    if aux::read(&mut a, DP_CEC_TUNNELING_CONTROL, &mut ctl).is_err()
        || aux::read(&mut a, DP_CEC_LOGICAL_ADDRESS_MASK, &mut mask).is_err()
    {
        host.log(Level::Err, format_args!("cannot read the adapter's CEC state"));
        return Ok(2);
    }
    writeln!(
        out,
        "saved state: control {:#04x}, logical address mask {:#06x}",
        ctl[0],
        u16::from_le_bytes(mask)
    )?;

    // The last adapter operation failed.
    let mut failed = false;
    let mut answered = false;
    let enabled = tunnel::enable(&mut a, true, false)
        .and_then(|()| tunnel::set_log_addr_mask(&mut a, 1 << 4))
        // Drop anything stale.
        .and_then(|()| tunnel::poll(&mut a).map(drop));
    match enabled {
        Err(e) => {
            host.log(Level::Err, format_args!("cannot enable CEC tunneling: {}", strerror(e)));
            failed = true;
        }
        Ok(()) => {
            let t0 = host.now_ms();
            print_msg(out, "tx", 0, &GIVE_POWER_STATUS)?;
            if let Err(e) = tunnel::transmit(&mut a, &GIVE_POWER_STATUS, 2) {
                host.log(Level::Err, format_args!("transmit failed: {}", strerror(e)));
                failed = true;
            } else {
                let (mut tx, mut rx_count) = (TxResult::None, 0u32);
                while !stop() && host.now_ms() - t0 < TEST_TX_LISTEN_MS {
                    host.sleep_us(10_000);
                    let ev = match tunnel::poll(&mut a) {
                        Ok(ev) => ev,
                        Err(e) => {
                            host.log(Level::Warn, format_args!("poll failed: {}", strerror(e)));
                            failed = true;
                            continue;
                        }
                    };
                    failed = false;
                    let t = host.now_ms() - t0;
                    if ev.tx != TxResult::None {
                        tx = ev.tx;
                        let what = match tx {
                            TxResult::Ok => "sent (TV acknowledged)",
                            TxResult::Error => "line error",
                            _ => "not acknowledged",
                        };
                        writeln!(out, "  {:7.3} s tx result: {}", t as f64 / 1000.0, what)?;
                    }
                    if ev.rx_overflow {
                        writeln!(out, "  {:7.3} s rx overflow (a message was dropped)", t as f64 / 1000.0)?;
                    }
                    if let Some(msg) = ev.rx() {
                        print_msg(out, "rx", t, msg)?;
                        rx_count += 1;
                        answered |= matches!(msg, [0x04, 0x90, _]);
                    }
                }
                if tx == TxResult::None {
                    writeln!(out, "no transmit result within {} s", TEST_TX_LISTEN_MS / 1000)?;
                }
                writeln!(
                    out,
                    "{} message{} received; {}",
                    rx_count,
                    if rx_count == 1 { "" } else { "s" },
                    if answered { "the TV answered" } else { "no power-status reply from the TV" }
                )?;
            }
        }
    }

    // Control first, so tunnelling ends up in its previous state even if the mask write fails.
    // The mask keeps the broadcast bit, as drm_dp_cec.c always does: the CH7218 times out on
    // writes that clear it (F11).
    mask[1] |= 1 << (CEC_LOG_ADDR_BROADCAST - 8);
    if aux::write(&mut a, DP_CEC_TUNNELING_CONTROL, &ctl).is_err()
        || aux::write(&mut a, DP_CEC_LOGICAL_ADDRESS_MASK, &mask).is_err()
    {
        host.log(Level::Err, format_args!("could not restore the adapter's CEC state"));
    } else {
        writeln!(
            out,
            "restored adapter state: control {:#04x}, logical address mask {:#06x}",
            ctl[0],
            u16::from_le_bytes(mask)
        )?;
    }
    Ok(match (answered, failed) {
        (true, _) => 0,
        (false, true) => 2,
        (false, false) => 1,
    })
}
