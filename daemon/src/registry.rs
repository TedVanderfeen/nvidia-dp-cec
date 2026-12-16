// SPDX-License-Identifier: GPL-2.0-or-later

//! The daemon's display registration (serio design `docs/reports/serio-cec-design.md` §2.6, R1,
//! R4): [`DisplayRegistry`] decides, the effects sit behind [`Registrar`] (the daemon's
//! `HolderRegistrar` over the holder's ports, `daemon/src/holder_link.rs`; the tests'
//! `FakeRegistrar`).
//!
//! The engine reports displays through its `CecPort` (the daemon's `DaemonPort`), which ends in
//! this registry. Per scan, [`DisplayRegistry::display_seen`] runs for every CEC-capable display,
//! then [`DisplayRegistry::scan_done`] once:
//!
//! - **Registration at once (R1):** a new CEC-capable display's adapter is registered in the scan
//!   that finds it. `pulse8-cec` has no connector info, so nothing waits for the DRM connector and
//!   nothing is registered again when it shows up or when the CEC capabilities change; the
//!   connector, looked up once per registration, only names the adapter in the logs
//!   ([`discover::adapter_name`], Decision 9).
//! - **A failed open (R4):** the holder's `F errno` arrives after [`Registrar::register`]
//!   returned; [`DisplayRegistry::open_failed`] forgets the adapter, and the next scan registers
//!   it again. A failure is logged once per errno, the registration lines once until a port is
//!   attached ([`DisplayRegistry::attached`]).
//! - **Physical address** from the EDID ([`discover::phys_addr`]); invalid while the display is
//!   missing.
//! - **Ids:** every [`Registrar::register`] gets a fresh [`AdapterId`] (wrapping, skipping 0 and
//!   ids in use). These are the engine's ids; the holder's handles are the registrar's business.
//! - **Unregister delay:** a display missing from the scans for the delay given to
//!   [`DisplayRegistry::new`] (`run --unregister-delay`, default
//!   [`discover::UNREGISTER_DELAY_MS`]) is unregistered, without `idle` ([`Slot::missing`]).
//!   While one is missing, `scan_done` asks for a scan at its deadline, so the delay holds to the
//!   scan rather than to the next regular rescan.
//!
//! A stopped daemon's ports stay with the holder, which hands each to a restarted daemon that
//! opens the same key (design §4). The registry of a restarted daemon starts empty.
//!
//! Log messages go through [`Registrar::log`] without a trailing newline.

use std::io;

use super::discover::{self, name_str, Connector, Lookup, Slot, NAME_LEN, PHYS_ADDR_INVALID};
use crate::shared::edid;
use crate::shared::engine::{AdapterId, DisplayFacts, MAX_ADAPTERS};
use crate::shared::host::{Level, PciAddr, PhysAddr};

/// The effects of registration. Daemon: `HolderRegistrar` (daemon/src/holder_link.rs). Tests:
/// FakeRegistrar.
pub(crate) trait Registrar {
    /// A registered `/dev/cecN` with its tunnelling state.
    type Adapter;
    /// The DRM connector showing `edid` on GPU `pci`, for the adapter's name in the logs (daemon:
    /// `crate::drm::find_connector`, F23).
    fn find_connector(&self, pci: PciAddr, edid: &[u8]) -> Result<Connector, Lookup>;
    /// Registers the adapter (the daemon: opens the holder's port for the display). `id` is fresh
    /// for every call; `gpu` is the engine's GPU index; `name` names it in the logs. Err: a
    /// negative errno.
    fn register(&mut self, id: AdapterId, gpu: usize, d: &DisplayFacts, name: &[u8; NAME_LEN]) -> Result<Self::Adapter, i32>;
    /// Unregisters the adapter (no request for it after this returns) and ends its tunnelling:
    /// `idle` = the display is still there, leave the hardware idle.
    fn unregister(&mut self, a: Self::Adapter, idle: bool);
    /// The registration failed after `register` returned (the holder's `F`): forgets the adapter
    /// without telling anyone.
    fn open_failed(&mut self, a: Self::Adapter);
    /// The physical address for `/dev/cecN`; `pa` may be `CEC_PHYS_ADDR_INVALID`.
    fn set_phys_addr(&mut self, a: &Self::Adapter, pa: u16);
    /// A received CEC message for the framework.
    fn received(&mut self, a: &Self::Adapter, msg: &[u8]);
    /// The result of the adapter's pending transmit, `tunnel::TX_*`.
    fn tx_done(&mut self, a: &Self::Adapter, status: u32);
    /// One log message, without a trailing newline.
    fn log(&self, level: Level, msg: core::fmt::Arguments<'_>);
}

/// A registered adapter.
struct Registered<A> {
    id: AdapterId,
    adapter: A,
    /// Its name, for the log.
    name: [u8; NAME_LEN],
}

/// A CEC-capable display, registered or not (its last registration failed), keyed by (PCI,
/// display id).
struct RegSlot<A> {
    /// The display's last report.
    facts: DisplayFacts,
    reg: Option<Registered<A>>,
    /// Physical address last given to the framework.
    pa: u16,
    slot: Slot,
    /// Reported since the last `scan_done`.
    seen: bool,
    /// The last registration failed with this negative errno, logged; cleared once a port is
    /// attached.
    failed: Option<i32>,
}

impl<A> RegSlot<A> {
    fn is(&self, pci: PciAddr, display_id: u32) -> bool {
        self.facts.pci == pci && self.facts.display_id == display_id
    }
}

/// The registered adapter with id `id`.
fn registered<A>(slots: &[Option<RegSlot<A>>], id: AdapterId) -> Option<&Registered<A>> {
    slots.iter().flatten().filter_map(|s| s.reg.as_ref()).find(|r| r.id == id)
}

/// A negative errno as text.
fn errno_str(err: i32) -> io::Error {
    io::Error::from_raw_os_error(err.saturating_neg())
}

fn log_phys_addr<R: Registrar>(reg: &R, name: &[u8], pa: u16, edid: &[u8]) {
    if pa == PHYS_ADDR_INVALID {
        reg.log(
            Level::Info,
            format_args!("{}: display disconnected or no physical address", name_str(name)),
        );
        return;
    }
    let mfr = edid::manufacturer(edid).unwrap_or(*b"???");
    reg.log(
        Level::Info,
        format_args!(
            "{}: physical address {} ({})",
            name_str(name),
            PhysAddr(pa),
            core::str::from_utf8(&mfr).unwrap_or("???")
        ),
    );
}

/// The daemon's displays and their adapters (module documentation).
pub(crate) struct DisplayRegistry<R: Registrar> {
    reg: R,
    slots: [Option<RegSlot<R::Adapter>>; MAX_ADAPTERS],
    /// The last id handed out.
    next_id: u32,
    /// How long a missing display keeps its adapter, in ms; None: for good.
    unregister_delay: Option<u64>,
}

impl<R: Registrar> DisplayRegistry<R> {
    /// An empty registry over `reg`. A display missing for `unregister_delay` ms loses its adapter
    /// ([`discover::unregister_delay_ms`]; None: never).
    pub(crate) fn new(reg: R, unregister_delay: Option<u64>) -> Self {
        DisplayRegistry { reg, slots: core::array::from_fn(|_| None), next_id: 0, unregister_delay }
    }

    /// The registrar.
    pub(crate) fn registrar(&self) -> &R {
        &self.reg
    }

    /// The registrar, to change (the daemon: its released adapters).
    pub(crate) fn registrar_mut(&mut self) -> &mut R {
        &mut self.reg
    }

    /// The scan found this CEC-capable display with this EDID (empty if none): register it if it
    /// has no adapter, and give the framework its physical address (module documentation). `gpu`
    /// reaches [`Registrar::register`]. `edid` None: unchanged since the previous scan, which
    /// reported the display and got the adapter it still has (the engine's `CecPort`), so its
    /// physical address stays. Returns the registered adapter, None after a failed registration
    /// or with every slot taken.
    pub(crate) fn display_seen(&mut self, gpu: usize, d: &DisplayFacts, edid: Option<&[u8]>) -> Option<AdapterId> {
        let i = match self.slots.iter().position(|s| s.as_ref().is_some_and(|s| s.is(d.pci, d.display_id))) {
            Some(i) => i,
            None => {
                let i = self.slots.iter().position(Option::is_none)?;
                self.slots[i] = Some(RegSlot {
                    facts: *d,
                    reg: None,
                    pa: PHYS_ADDR_INVALID,
                    slot: Slot::default(),
                    seen: false,
                    failed: None,
                });
                i
            }
        };
        let s = self.slots.get_mut(i)?.as_mut()?;
        s.seen = true;
        s.facts = *d;
        s.slot.seen();
        if s.reg.is_none() {
            // The engine passes the EDID for a display without an adapter.
            self.register(i, gpu, edid.unwrap_or_default());
        }

        let Self { reg, slots, .. } = self;
        let s = slots.get_mut(i)?.as_mut()?;
        let r = s.reg.as_ref()?;
        if let Some(edid) = edid {
            let pa = discover::phys_addr(edid);
            if s.pa != pa {
                reg.set_phys_addr(&r.adapter, pa);
                s.pa = pa;
                log_phys_addr(reg, &r.name, pa, edid);
            }
        }
        Some(r.id)
    }

    /// Registers slot `i`'s display under a fresh id, named after the DRM connector showing
    /// `edid` if there is one, and logs it (at Info for the first attempt, Debug for the retries
    /// after a failure); leaves it unregistered on failure, logged once per errno.
    fn register(&mut self, i: usize, gpu: usize, edid: &[u8]) {
        let id = self.fresh_id();
        let Self { reg, slots, .. } = self;
        let Some(Some(s)) = slots.get_mut(i) else {
            return;
        };
        let d = s.facts;
        let found = reg.find_connector(d.pci, edid);
        let name = discover::adapter_name(found.as_ref().ok().map(|c| &c.name[..]), d.display_id);
        let adapter = match reg.register(id, gpu, &d, &name) {
            Ok(a) => a,
            Err(err) => {
                if s.failed != Some(err) {
                    reg.log(
                        Level::Warn,
                        format_args!(
                            "GPU {} display {:#x}: registering the CEC adapter failed ({}); trying again at a later scan",
                            d.pci,
                            d.display_id,
                            errno_str(err)
                        ),
                    );
                    s.failed = Some(err);
                }
                return;
            }
        };
        let level = if s.failed.is_some() { Level::Debug } else { Level::Info };
        let why = match &found {
            Ok(c) => {
                reg.log(
                    level,
                    format_args!(
                        "{}: GPU {} display {:#x}, DRM card{} connector {}",
                        name_str(&name),
                        d.pci,
                        d.display_id,
                        c.card_no,
                        name_str(&c.name)
                    ),
                );
                None
            }
            Err(Lookup::NoDevice) => Some("no DRM device"),
            Err(Lookup::NotFound) => Some("no DRM connector has its EDID"),
            Err(Lookup::Ambiguous) => Some("several DRM connectors have its EDID"),
        };
        if let Some(why) = why {
            reg.log(level, format_args!("{}: GPU {} display {:#x}, {}", name_str(&name), d.pci, d.display_id, why));
        }
        let ident = &d.ident;
        reg.log(
            level,
            format_args!(
                "{}: {} OUI {:02x}{:02x}{:02x} id \"{}\" hw {:#x} fw {:#x}.{:#x}, DPCD rev {:#x}, CEC caps {:#x}",
                name_str(&name),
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
        s.pa = PHYS_ADDR_INVALID;
        s.reg = Some(Registered { id, adapter, name });
    }

    /// The next id after the last one handed out that is not 0 and not in use.
    fn fresh_id(&mut self) -> AdapterId {
        loop {
            self.next_id = self.next_id.wrapping_add(1);
            if let Some(id) = AdapterId::new(self.next_id) {
                if registered(&self.slots, id).is_none() {
                    return id;
                }
            }
        }
    }

    /// Adapter `id`'s registration failed after the fact with `errno` (the holder's `F`, R4): the
    /// adapter is forgotten ([`Registrar::open_failed`]) and the next scan registers the display
    /// again. Logged once per errno; ignored for an unknown id.
    pub(crate) fn open_failed(&mut self, id: AdapterId, errno: i32) {
        let Self { reg, slots, .. } = self;
        let Some(s) = slots.iter_mut().flatten().find(|s| s.reg.as_ref().is_some_and(|r| r.id == id)) else {
            return;
        };
        let Some(r) = s.reg.take() else {
            return;
        };
        let err = -errno.saturating_abs();
        if s.failed != Some(err) {
            reg.log(
                Level::Warn,
                format_args!(
                    "{}: the holder could not open its port ({}); trying again at a later scan",
                    name_str(&r.name),
                    errno_str(err)
                ),
            );
            s.failed = Some(err);
        }
        s.pa = PHYS_ADDR_INVALID;
        reg.open_failed(r.adapter);
    }

    /// Adapter `id`'s port is attached (the holder's `A`): a registration that failed before has
    /// worked now, which is logged. Ignored for an unknown id.
    pub(crate) fn attached(&mut self, id: AdapterId) {
        let Self { reg, slots, .. } = self;
        let Some(s) = slots.iter_mut().flatten().find(|s| s.reg.as_ref().is_some_and(|r| r.id == id)) else {
            return;
        };
        if s.failed.take().is_some() {
            if let Some(r) = &s.reg {
                reg.log(Level::Info, format_args!("{}: the holder opened its port", name_str(&r.name)));
            }
        }
    }

    /// End of a scan at `now`: the physical address of displays not reported since the last call
    /// becomes invalid, and those [`Slot::missing`] says are gone are forgotten, their adapters
    /// unregistered without `idle`. Returns when to scan next at the latest: the unregister
    /// deadline of every display still missing ([`Slot::unregister_at`]), the earliest; None
    /// when nothing waits.
    pub(crate) fn scan_done(&mut self, now: u64) -> Option<u64> {
        let Self { reg, slots, unregister_delay, .. } = self;
        let delay = *unregister_delay;
        let mut by: Option<u64> = None;
        for entry in slots.iter_mut() {
            let Some(s) = entry else {
                continue;
            };
            if s.seen {
                s.seen = false;
                continue;
            }
            if let Some(r) = &s.reg {
                if s.pa != PHYS_ADDR_INVALID {
                    reg.set_phys_addr(&r.adapter, PHYS_ADDR_INVALID);
                    s.pa = PHYS_ADDR_INVALID;
                    log_phys_addr(reg, &r.name, PHYS_ADDR_INVALID, &[]);
                }
            }
            if !s.slot.missing(now, s.reg.is_some(), delay) {
                if let Some(t) = s.slot.unregister_at(delay) {
                    by = Some(by.map_or(t, |b| b.min(t)));
                }
                continue;
            }
            if let Some(r) = entry.take().and_then(|s| s.reg) {
                reg.log(
                    Level::Info,
                    format_args!("{}: display gone, unregistering the adapter", name_str(&r.name)),
                );
                reg.unregister(r.adapter, false);
            }
        }
        by
    }

    /// The registered adapter with id `id`.
    pub(crate) fn adapter(&self, id: AdapterId) -> Option<&R::Adapter> {
        registered(&self.slots, id).map(|r| &r.adapter)
    }

    /// The physical address last given to adapter `id`'s framework ([`PHYS_ADDR_INVALID`] while
    /// its display is missing or has none); None for an unknown id.
    pub(crate) fn phys_addr(&self, id: AdapterId) -> Option<u16> {
        self.slots.iter().flatten().find(|s| s.reg.as_ref().is_some_and(|r| r.id == id)).map(|s| s.pa)
    }

    /// Every registered adapter.
    pub(crate) fn adapters(&self) -> impl Iterator<Item = &R::Adapter> + '_ {
        self.slots.iter().flatten().filter_map(|s| s.reg.as_ref()).map(|r| &r.adapter)
    }

    /// A received CEC message for adapter `id`'s framework side; ignored for an unknown id.
    pub(crate) fn received(&mut self, id: AdapterId, msg: &[u8]) {
        if let Some(r) = registered(&self.slots, id) {
            self.reg.received(&r.adapter, msg);
        }
    }

    /// The result of adapter `id`'s pending transmit, `tunnel::TX_*`; ignored for an unknown id.
    pub(crate) fn tx_done(&mut self, id: AdapterId, status: u32) {
        if let Some(r) = registered(&self.slots, id) {
            self.reg.tx_done(&r.adapter, status);
        }
    }
}
