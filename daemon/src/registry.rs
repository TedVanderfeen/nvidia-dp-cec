// SPDX-License-Identifier: GPL-2.0-or-later

//! The daemon's adapter table (`docs/development.md`, "The daemon"): one [`Adapter`] per
//! CEC-capable display the scans found, keyed by
//! (GPU index, RM display id), with what the engine's scan keeps (the probe, whether the last
//! scans reported it), the display's registration as a holder port (the holder's handle, its
//! name, physical address and unregister delay) and its tunnelling state. [`Registry`] keeps the
//! table and the [`HolderLink`] side by side, so that a transmit's look-ahead for `K` borrows
//! both.
//!
//! The engine's scan (`crate::engine`) calls [`Registry::seen`] for every CEC-capable display it
//! finds, then [`Registry::scan_done`] once:
//!
//! - **Registration at once (R1):** a new CEC-capable display's port is opened in the scan that
//!   finds it. `pulse8-cec` has no connector info, so nothing waits for the DRM connector and
//!   nothing is registered again when it shows up or when the CEC capabilities change; the
//!   connector, looked up once per registration (`crate::drm`), only names the adapter in the
//!   logs ([`discover::adapter_name`], Decision 9).
//! - **Handles:** the holder's, chosen by [`HolderLink::open`] (fresh per registration, R5). A
//!   registration fails at once only with every handle in use.
//! - **A failed open (R4):** the holder's `F errno` arrives after the `O`; the adapter is
//!   unregistered and the next scan registers it again. A failure is logged once per errno, the
//!   registration lines once until a port is attached (the holder's `A`).
//! - **Physical address** from the EDID ([`discover::phys_addr`]); invalid while the display is
//!   missing.
//! - **A GPU whose driver tunnels CEC itself:** an NVIDIA driver that registered a CEC adapter of
//!   its own on the GPU (`crate::drm::driver_cec_adapter`) owns the same tunnelling registers,
//!   and two owners clear each other's IRQ flags and overwrite each other's buffers and control.
//!   [`Registry::left_to_driver`] closes the GPU's ports without touching its adapters, and the
//!   scan leaves the GPU alone from then on, also once the driver's adapter is gone with its
//!   display: the driver registers it again when the display returns.
//! - **Unregister delay:** a display missing from the scans for the delay given to
//!   [`Registry::new`] (`run --unregister-delay`, default [`discover::UNREGISTER_DELAY_MS`]) loses
//!   its port, without leaving the hardware idle ([`Slot::missing`]). While one is missing,
//!   `scan_done` asks for a scan at its deadline, so the delay holds to the scan rather than to
//!   the next regular rescan.
//!
//! What the holder sends for the ports ([`Registry::holder_events`], §2.3, §2.4, §3.3, R7):
//!
//! - `E` and `M` become the framework's `adap_enable` and `adap_log_addr` requests (the mask with
//!   the broadcast bit, F11); with `run --snoop`, `E` also switches monitor-all (§9.1).
//! - `X` is put on the bus with one attempt (`drivers/media/cec` retries itself), unless a `K`
//!   for it is already there when the daemon has read everything the holder sent, or arrives (or
//!   the system resumed) by the time the TX buffer is written: then it never goes out late.
//! - `D gen`: tunnelling off until the new adapter enables it, no result for the dead port's
//!   transmit, a rescan, and `U gen` once an RM call that started after the `D` was handled has
//!   returned (`run.rs` sends it).
//!
//! A stopped daemon's ports stay with the holder, which hands each to a restarted daemon that
//! opens the same key (design §4). The table of a restarted daemon starts empty.

use std::io;
use std::path::PathBuf;

use crate::cmd::strerror;
use crate::discover::{self, name_str, Slot, NAME_LEN, PHYS_ADDR_INVALID};
use crate::drm;
use crate::edid;
use crate::engine::{
    adapter_record, adapter_release, adapter_request, adapter_transmit, gpu_bits, AdapterIo, DisplayFacts, Request,
    Signals,
};
use crate::holder_link::{Event, HolderLink};
use crate::holder_proto::{Msg, TxStatus};
use crate::host::{Host, Level, PciAddr, PhysAddr};
use crate::nvctl;
use crate::rm::session::Session;
use crate::rm::RmClient;
use crate::sys;
use crate::tunnel::{Probe, CEC_LOG_ADDR_BROADCAST, TX_ERROR, TX_NACK, TX_OK};

/// Most CEC-capable displays the table follows at once.
pub(crate) const MAX_ADAPTERS: usize = 32;

/// `EMFILE`: every handle is in use (R5).
const EMFILE: i32 = 24;

/// A CEC-capable display the scans found, registered (a holder port) or not (its registration
/// failed).
pub(crate) struct Adapter {
    /// Engine GPU index (`Session::gpus()`).
    pub(crate) gpu: usize,
    pub(crate) display_id: u32,
    /// The display's last probe.
    pub(crate) probe: Probe,
    /// Reported in the current scan.
    seen: bool,
    /// Reported in the last scan done ([`Registry::scan_done`]) that read its GPU's displays.
    pub(crate) reported: bool,
    /// The holder's handle of the display's port; None while it is not registered.
    pub(crate) handle: Option<u8>,
    /// Tunnelling state the framework asked for; fresh per registration.
    pub(crate) io: AdapterIo,
    /// Its name in the logs.
    name: [u8; NAME_LEN],
    /// Physical address last given to the framework.
    pa: u16,
    slot: Slot,
    /// The last registration failed with this errno, logged; cleared once a port is attached.
    failed: Option<i32>,
    /// The holder's sequence number of the transmit on the bus, whose result goes back as `T`;
    /// None when no result is owed (none sent, or the holder cancelled it).
    tx_seq: Option<u8>,
}

impl Adapter {
    /// A received CEC message (1..=16 bytes) for the framework: `R`.
    pub(crate) fn received(&self, link: &mut HolderLink, msg: &[u8]) {
        if let Some(h) = self.handle {
            link.send(h, &Msg::Rx { frame: msg });
        }
    }

    /// The result of the pending transmit, `tunnel::TX_*`: `T seq status` for the transmit the
    /// holder still waits for; nothing when it cancelled it.
    pub(crate) fn tx_done(&mut self, link: &mut HolderLink, status: u32) {
        let Some(h) = self.handle else {
            return;
        };
        let Some(seq) = self.tx_seq.take() else {
            return;
        };
        let status = match status {
            TX_OK => TxStatus::Ok,
            TX_NACK => TxStatus::Nack,
            _ => TxStatus::Error,
        };
        link.send(h, &Msg::TxResult { seq, status });
    }

    /// Its name, as text.
    fn name(&self) -> &str {
        name_str(&self.name)
    }
}

/// An errno as text.
fn errno_str(err: i32) -> io::Error {
    io::Error::from_raw_os_error(err)
}

fn log_phys_addr<H: Host>(host: &H, name: &str, pa: u16, edid: &[u8]) {
    if pa == PHYS_ADDR_INVALID {
        host.log(Level::Info, format_args!("{name}: display disconnected or no physical address"));
        return;
    }
    let mfr = edid::manufacturer(edid).unwrap_or(*b"???");
    host.log(
        Level::Info,
        format_args!("{name}: physical address {} ({})", PhysAddr(pa), core::str::from_utf8(&mfr).unwrap_or("???")),
    );
}

/// Why a transmit was not sent after its TX buffer was written.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Dropped {
    /// The holder's `K` for it arrived.
    Cancelled,
    /// The system slept since the daemon took it.
    Resumed,
}

/// The adapter table and the link to the holder (module documentation).
pub(crate) struct Registry {
    /// At most [`MAX_ADAPTERS`].
    pub(crate) adapters: Vec<Adapter>,
    pub(crate) link: HolderLink,
    /// How long a missing display keeps its port, in ms; None: for good.
    unregister_delay: Option<u64>,
    /// Where the DRM connector lookup reads sysfs (`drm::SYSFS_DRM`).
    drm: PathBuf,
    /// Where the kernel lists its CEC adapters (`drm::SYSFS_CEC`, `/sys/bus/cec/devices`).
    cec: PathBuf,
    /// The GPUs left to their driver's own CEC adapters, one bit per index, for the daemon's
    /// lifetime ([`Registry::left_to_driver`]).
    driver_cec: u32,
}

impl Registry {
    /// An empty table over `link`. A display missing for `unregister_delay` ms loses its port
    /// ([`discover::unregister_delay_ms`]; None: never); `drm` is where the DRM connectors that
    /// name the adapters are looked up, `cec` where the drivers' own CEC adapters are.
    pub(crate) fn new(link: HolderLink, unregister_delay: Option<u64>, drm: PathBuf, cec: PathBuf) -> Self {
        Registry { adapters: Vec::with_capacity(MAX_ADAPTERS), link, unregister_delay, drm, cec, driver_cec: 0 }
    }

    /// Whether GPU index `gpu` (at `pci`) is left to its driver, which tunnels CEC itself (module
    /// documentation). The first time its own adapter shows up: logged, and the GPU's entries
    /// leave the table, their ports closed without an AUX write, since the tunnelling registers
    /// are the driver's.
    pub(crate) fn left_to_driver<H: Host>(&mut self, gpu: usize, pci: PciAddr, host: &H) -> bool {
        if self.is_left(gpu) {
            return true;
        }
        let Some(node) = drm::driver_cec_adapter(&self.cec, pci) else {
            return false;
        };
        self.driver_cec |= gpu_bits(gpu);
        host.log(
            Level::Warn,
            format_args!(
                "GPU {pci}: the NVIDIA driver has its own DisplayPort CEC adapter /dev/{node}; \
                 leaving this GPU's adapters to it (nvidia-dp-cec is not needed with this driver)"
            ),
        );
        let Self { adapters, link, .. } = self;
        adapters.retain(|a| {
            if a.gpu != gpu {
                return true;
            }
            if let Some(h) = a.handle {
                host.log(Level::Info, format_args!("{}: unregistering the adapter", a.name()));
                link.close(h);
            }
            false
        });
        true
    }

    /// Whether GPU index `gpu` was left to its driver ([`Registry::left_to_driver`]).
    pub(crate) fn is_left(&self, gpu: usize) -> bool {
        self.driver_cec & gpu_bits(gpu) != 0
    }

    /// The entry of display `display_id` on GPU index `gpu`.
    pub(crate) fn position(&self, gpu: usize, display_id: u32) -> Option<usize> {
        self.adapters.iter().position(|a| a.gpu == gpu && a.display_id == display_id)
    }

    /// A new, unregistered entry for a CEC-capable display on GPU index `gpu`, probed as `probe`;
    /// None with every entry taken.
    pub(crate) fn insert(&mut self, gpu: usize, facts: DisplayFacts, probe: Probe) -> Option<usize> {
        if self.adapters.len() >= MAX_ADAPTERS {
            return None;
        }
        self.adapters.push(Adapter {
            gpu,
            display_id: facts.display_id,
            probe,
            seen: false,
            reported: false,
            handle: None,
            io: AdapterIo::default(),
            name: [0; NAME_LEN],
            pa: PHYS_ADDR_INVALID,
            slot: Slot::default(),
            failed: None,
            tx_seq: None,
        });
        Some(self.adapters.len() - 1)
    }

    /// The scan found entry `i`'s display, CEC-capable, with this RM-cached EDID (empty if none):
    /// register it if it has no port, and give the framework its physical address (module
    /// documentation). `edid` None: unchanged since the previous scan, which reported the display
    /// while it was registered as it still is, so its physical address stays.
    pub(crate) fn seen<H: Host>(&mut self, i: usize, facts: DisplayFacts, edid: Option<&[u8]>, host: &H) {
        let Some(a) = self.adapters.get_mut(i) else {
            return;
        };
        a.seen = true;
        a.slot.seen();
        if a.handle.is_none() {
            // The engine reads the EDID of a display without a port.
            self.register(i, &facts, edid.unwrap_or_default(), host);
        }
        let Self { adapters, link, .. } = self;
        let a = &mut adapters[i];
        let (Some(h), Some(edid)) = (a.handle, edid) else {
            return;
        };
        let pa = discover::phys_addr(edid);
        if a.pa != pa {
            link.send(h, &Msg::PhysAddr { pa });
            a.pa = pa;
            log_phys_addr(host, a.name(), pa, edid);
        }
    }

    /// Opens entry `i`'s port for the display the scan reported as `d`, named after the DRM
    /// connector showing `edid` if there is one, and logs it (at Info for the first attempt, Debug
    /// for the retries after a failure); leaves it unregistered when every handle is in use,
    /// logged once per errno.
    fn register<H: Host>(&mut self, i: usize, d: &DisplayFacts, edid: &[u8], host: &H) {
        let Self { adapters, link, drm, .. } = self;
        let a = &mut adapters[i];
        let found = drm::find_connector(drm, d.pci, edid);
        let name = discover::adapter_name(found.as_ref().ok().map(|c| &c.name[..]), d.display_id);
        let Some(handle) = link.open(&discover::adapter_key(d)) else {
            if a.failed != Some(EMFILE) {
                host.log(
                    Level::Warn,
                    format_args!(
                        "GPU {} display {:#x}: registering the CEC adapter failed ({}); trying again at a later scan",
                        d.pci,
                        d.display_id,
                        errno_str(EMFILE)
                    ),
                );
                a.failed = Some(EMFILE);
            }
            return;
        };
        let level = if a.failed.is_some() { Level::Debug } else { Level::Info };
        let name_s = name_str(&name);
        let why = match &found {
            Ok(c) => {
                host.log(
                    level,
                    format_args!(
                        "{}: GPU {} display {:#x}, DRM card{} connector {}",
                        name_s,
                        d.pci,
                        d.display_id,
                        c.card_no,
                        name_str(&c.name)
                    ),
                );
                None
            }
            Err(discover::Lookup::NoDevice) => Some("no DRM device"),
            Err(discover::Lookup::NotFound) => Some("no DRM connector has its EDID"),
            Err(discover::Lookup::Ambiguous) => Some("several DRM connectors have its EDID"),
        };
        if let Some(why) = why {
            host.log(level, format_args!("{}: GPU {} display {:#x}, {}", name_s, d.pci, d.display_id, why));
        }
        let ident = &d.ident;
        host.log(
            level,
            format_args!(
                "{}: {} OUI {:02x}{:02x}{:02x} id \"{}\" hw {:#x} fw {:#x}.{:#x}, DPCD rev {:#x}, CEC caps {:#x}",
                name_s,
                if d.hdmi_branch { "DP-HDMI branch" } else { "sink" },
                ident[0],
                ident[1],
                ident[2],
                name_str(&ident[3..9]),
                ident[9],
                ident[10],
                ident[11],
                d.dpcd_rev,
                d.cec_cap
            ),
        );
        a.handle = Some(handle);
        a.name = name;
        a.pa = PHYS_ADDR_INVALID;
        a.io = AdapterIo::default();
        a.tx_seq = None;
    }

    /// End of a scan at `now` that read the displays of the GPUs in `scanned` (one bit per
    /// index): the physical address of displays the scan did not report becomes invalid, and
    /// those [`Slot::missing`] says are gone leave the table, their ports closed (no idle: the
    /// display is gone), each passed to `forget` (GPU index, display id); the others' `reported`
    /// says whether this scan reported them. The entries of the other GPUs stay as they were:
    /// their displays are not known to be gone, and the next scan of their GPU tells. Returns
    /// when to scan next at the latest: the earliest unregister deadline of the displays still
    /// missing ([`Slot::unregister_at`]); None when nothing waits.
    pub(crate) fn scan_done<H: Host>(
        &mut self,
        now: u64,
        scanned: u32,
        mut forget: impl FnMut(usize, u32),
        host: &H,
    ) -> Option<u64> {
        let Self { adapters, link, unregister_delay, .. } = self;
        let delay = *unregister_delay;
        let mut by: Option<u64> = None;
        adapters.retain_mut(|a| {
            if scanned & gpu_bits(a.gpu) == 0 {
                return true;
            }
            let was = core::mem::replace(&mut a.reported, core::mem::take(&mut a.seen));
            if a.reported {
                if !was {
                    a.io.settle(now);
                }
                return true;
            }
            if let Some(h) = a.handle {
                if a.pa != PHYS_ADDR_INVALID {
                    link.send(h, &Msg::PhysAddr { pa: PHYS_ADDR_INVALID });
                    a.pa = PHYS_ADDR_INVALID;
                    log_phys_addr(host, a.name(), PHYS_ADDR_INVALID, &[]);
                }
            }
            if !a.slot.missing(now, a.handle.is_some(), delay) {
                if let Some(t) = a.slot.unregister_at(delay) {
                    by = Some(by.map_or(t, |b| b.min(t)));
                }
                return true;
            }
            if let Some(h) = a.handle {
                host.log(Level::Info, format_args!("{}: display gone, unregistering the adapter", a.name()));
                link.close(h);
            }
            forget(a.gpu, a.display_id);
            false
        });
        by
    }

    /// Every message the holder sent, in order (module documentation), with the RM session `s`.
    /// `snoop`: `run --snoop`. `taken` is the boot offset ([`sys::boot_offset_ms`]) from before
    /// they were read: a transmit is dropped when the system slept since. A port death asks `sig`
    /// for a rescan.
    pub(crate) fn holder_events<R: RmClient, H: Host>(
        &mut self,
        s: &Session<R>,
        sig: &mut Signals,
        snoop: bool,
        taken: u64,
        host: &H,
    ) {
        while let Some((handle, ev)) = self.link.next_event() {
            let Some(i) = self.adapters.iter().position(|a| a.handle == Some(handle)) else {
                // A port the daemon closed meanwhile.
                if host.log_enabled(Level::Debug) {
                    host.log(Level::Debug, format_args!("holder: {ev:?} for unknown handle {handle}"));
                }
                continue;
            };
            match ev {
                Event::Attached { existing } => {
                    let a = &mut self.adapters[i];
                    host.log(
                        Level::Info,
                        format_args!(
                            "{}: holder port {}",
                            a.name(),
                            if existing { "kept; its adapter's state follows" } else { "new" }
                        ),
                    );
                    if a.failed.take().is_some() {
                        host.log(Level::Info, format_args!("{}: the holder opened its port", a.name()));
                    }
                }
                Event::OpenFailed { errno } => self.open_failed(i, errno, host),
                Event::Enable { on } => {
                    self.request(s, i, Request::Enable(on), host);
                    if snoop {
                        self.request(s, i, Request::MonitorAll(on), host);
                    }
                }
                Event::AckMask { mask } => self.request(s, i, Request::LogAddrMask(mask | 1 << CEC_LOG_ADDR_BROADCAST), host),
                Event::Transmit { seq, frame } => self.transmit(s, i, handle, seq, frame.bytes(), taken, host),
                Event::Cancel { seq } => {
                    // Already on the bus: its result is late for the holder.
                    let a = &mut self.adapters[i];
                    if a.tx_seq == Some(seq) {
                        a.tx_seq = None;
                    }
                }
                Event::Died { gen } => {
                    let a = &mut self.adapters[i];
                    host.log(
                        Level::Info,
                        format_args!("{}: the holder's port died; it registers again (generation {gen})", a.name()),
                    );
                    // Counted before the disable below, which then is the RM call that the
                    // holder's gate waits for (§3.3).
                    self.link.await_rm(handle, gen, nvctl::rm_calls().total());
                    // The old adapter's framework is gone: tunnelling off until the new one
                    // enables it. AUX may fail while the display resumes too.
                    if let Err(e) = adapter_request(s, a.gpu, a.display_id, &mut a.io, Request::Enable(false), host) {
                        if host.log_enabled(Level::Debug) {
                            host.log(Level::Debug, format_args!("{}: tunnelling off failed: {}", a.name(), strerror(e)));
                        }
                    }
                    // The dead port's transmit is owed to nobody: the new adapter never sent it.
                    a.tx_seq = None;
                    a.io.end_tx();
                    sig.rescan();
                }
                Event::Node { path } => host.log(Level::Info, format_args!("{}: {path}", self.adapters[i].name())),
            }
        }
    }

    /// Entry `i`'s port could not be opened, with `errno` (the holder's `F`, R4): it is
    /// unregistered without a close (the holder has no port there), and the next scan registers
    /// it again. Logged once per errno.
    fn open_failed<H: Host>(&mut self, i: usize, errno: i32, host: &H) {
        let a = &mut self.adapters[i];
        let Some(h) = a.handle.take() else {
            return;
        };
        // The holder's errno, whatever its sign.
        let err = errno.saturating_abs();
        if a.failed != Some(err) {
            host.log(
                Level::Warn,
                format_args!(
                    "{}: the holder could not open its port ({}); trying again at a later scan",
                    a.name(),
                    errno_str(err)
                ),
            );
            a.failed = Some(err);
        }
        a.pa = PHYS_ADDR_INVALID;
        self.link.forget(h);
    }

    /// A framework request on entry `i`'s adapter ([`adapter_request`]); a failure is a warning.
    /// While its display is gone (the last scan of its GPU didn't report it) the request is only
    /// recorded ([`adapter_record`]): AUX to the display fails, and the state check writes it
    /// once a scan reports the display again.
    fn request<R: RmClient, H: Host>(&mut self, s: &Session<R>, i: usize, req: Request, host: &H) {
        let a = &mut self.adapters[i];
        if !a.reported {
            adapter_record(&mut a.io, req);
            if host.log_enabled(Level::Debug) {
                host.log(Level::Debug, format_args!("{}: request {req:?} recorded: the display is gone", a.name()));
            }
            return;
        }
        if let Err(e) = adapter_request(s, a.gpu, a.display_id, &mut a.io, req, host) {
            host.log(Level::Warn, format_args!("{}: request {req:?} failed: {}", a.name(), strerror(e)));
        }
    }

    /// Transmit `seq` of the holder's port `handle` (entry `i`), one attempt, unless the holder
    /// cancelled it or the system slept since `taken` (R7). A failure, or a drop for a resume, is
    /// answered with `TX_ERROR` at once; a cancelled one isn't answered.
    #[allow(clippy::too_many_arguments)]
    fn transmit<R: RmClient, H: Host>(
        &mut self,
        s: &Session<R>,
        i: usize,
        handle: u8,
        seq: u8,
        frame: &[u8],
        taken: u64,
        host: &H,
    ) {
        let Self { adapters, link, .. } = self;
        let a = &mut adapters[i];
        // A new transmit supersedes the one before it (the holder sends one at a time): its
        // result is owed to nobody, whether this one goes out or not.
        a.tx_seq = None;
        if link.cancelled(handle, seq) {
            host.log(Level::Info, format_args!("{}: skipping transmit {seq}: the holder failed it", a.name()));
            return;
        }
        a.tx_seq = Some(seq);
        if !a.reported {
            // Its display is gone: the transmit fails without AUX, as the write would.
            a.io.end_tx();
            if host.log_enabled(Level::Debug) {
                host.log(Level::Debug, format_args!("{}: transmit {seq} failed: the display is gone", a.name()));
            }
            a.tx_done(link, TX_ERROR);
            return;
        }
        let mut dropped = None;
        let cancelled = || {
            let why = if link.cancelled(handle, seq) {
                Some(Dropped::Cancelled)
            } else if sys::slept_ms(taken, sys::boot_offset_ms()).is_some() {
                Some(Dropped::Resumed)
            } else {
                None
            };
            dropped = why;
            why.is_some()
        };
        let res = adapter_transmit(s, a.gpu, a.display_id, &mut a.io, frame, 1, cancelled, host);
        let failed = match res {
            Ok(true) => false,
            Ok(false) if dropped == Some(Dropped::Cancelled) => {
                a.tx_seq = None;
                host.log(Level::Info, format_args!("{}: dropping transmit {seq}: the holder failed it", a.name()));
                false
            }
            Ok(false) => {
                host.log(
                    Level::Info,
                    format_args!("{}: dropping transmit {seq}: taken before the system slept", a.name()),
                );
                true
            }
            Err(e) => {
                host.log(Level::Warn, format_args!("{}: transmit {seq} failed: {}", a.name(), strerror(e)));
                true
            }
        };
        if failed {
            a.tx_done(link, TX_ERROR);
        }
    }

    /// At exit: idles every registered adapter whose tunnelling is enabled ([`adapter_release`]),
    /// closing no port: the holder keeps them for a restarted daemon.
    pub(crate) fn idle_all<R: RmClient, H: Host>(&mut self, s: &Session<R>, host: &H) {
        for a in self.adapters.iter_mut().filter(|a| a.handle.is_some()) {
            adapter_release(s, a.gpu, a.display_id, &mut a.io, host);
        }
    }
}
