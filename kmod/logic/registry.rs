// SPDX-License-Identifier: GPL-2.0 OR MIT

//! Display registration in the module, for both GPU access paths (D24, design
//! `docs/reports/oo-design-76859d7.md` §4.7): [`DisplayRegistry`] decides, the kernel effects sit
//! behind [`Registrar`].
//!
//! The kernel GPU access reports displays through the engine's `CecPort`, the userspace GPU
//! access through uapi v2's `IOC_DISPLAY`/`IOC_SCAN_DONE`; both end in one registry over a
//! [`Registrar`]. Per scan, [`DisplayRegistry::display_seen`] runs for every CEC-capable
//! display, then [`DisplayRegistry::scan_done`] once:
//!
//! - **Connector wait (F33):** a new display's adapter is registered once its DRM connector is
//!   known, or after [`CONNECTOR_WAIT_MS`] without connector info, and not at all while the GPU
//!   has no DRM card ([`Slot::seen`]). While it waits, `scan_done` asks for the next scan within
//!   [`CONNECTOR_RESCAN_MS`] (the earliest deadline wins, see below).
//! - **Naming and physical address:** [`discover::adapter_name`] from the connector, the physical
//!   address from the EDID ([`discover::phys_addr`]); invalid while the display is missing.
//! - **Re-registration:** an adapter registered without connector info is registered again when
//!   a later scan finds the connector, and one whose CEC capabilities change is registered again
//!   (`drm_dp_cec_attach()`). The old adapter is unregistered first, with `idle`.
//! - **Ids:** every [`Registrar::register`] gets a fresh [`AdapterId`] (wrapping, skipping 0 and
//!   ids in use), a re-registration too. Only an orphan re-attach keeps its id (design §4.4.1
//!   "Ids and queue order").
//! - **Unregister delay:** a display missing from the scans for the delay given to
//!   [`DisplayRegistry::init_at`] (the `unregister_delay` module parameter, default
//!   [`discover::UNREGISTER_DELAY_MS`]) is unregistered, without `idle` ([`Slot::missing`]).
//!   While one is missing, `scan_done` asks for a scan at its deadline, so the delay holds to the
//!   scan rather than to the next regular rescan.
//! - **Orphans (userspace GPU access, D13):** [`DisplayRegistry::orphan_all`] when the helper
//!   closes the device, [`DisplayRegistry::reattach`] when a restarted one reports a display
//!   again, [`DisplayRegistry::remove_orphans`] when the grace period ends.
//!
//! Log messages go through [`Registrar::log`] without a trailing newline.

use core::ptr::addr_of_mut;

use super::discover::{
    self, name_str, Action, Connector, Lookup, Registration, Slot, CONNECTOR_RESCAN_MS,
    CONNECTOR_WAIT_MS, NAME_LEN, PHYS_ADDR_INVALID,
};
use crate::shared::dpcd::{DP_CEC_MULTIPLE_LA_CAPABLE, DP_CEC_SNOOPING_CAPABLE};
use crate::shared::edid;
use crate::shared::engine::{AdapterId, DisplayFacts, MAX_ADAPTERS};
use crate::shared::host::{Level, PciAddr, PhysAddr};

/// The kernel effects of registration. Kernel: ShimRegistrar (kmod/registry.rs). Tests:
/// FakeRegistrar.
pub(crate) trait Registrar {
    /// A registered `/dev/cecN` with its callback data.
    type Adapter;
    /// nvdpcec_shim_drm_find_connector (D11, F23): the one connector lookup in the project.
    fn find_connector(&self, pci: PciAddr, edid: &[u8]) -> Result<Connector, Lookup>;
    /// nvdpcec_shim_cec_add with the CEC caps derived from `cec_cap` (as drm_dp_cec_attach()).
    /// `id` is fresh for every call. `gpu`: the engine's GPU index with kernel GPU access; None
    /// when the facts came over the uapi. Err: a negative errno.
    fn register(
        &mut self,
        id: AdapterId,
        gpu: Option<usize>,
        d: &DisplayFacts,
        name: &[u8; NAME_LEN],
        conn: Option<&Connector>,
    ) -> Result<Self::Adapter, i32>;
    /// Unregister (no callback after it returns), then tell the GPU access's link: `idle` = the
    /// display is still there, leave the hardware idle.
    fn unregister(&mut self, a: Self::Adapter, idle: bool);
    /// `cec_s_phys_addr()`; `pa` may be `CEC_PHYS_ADDR_INVALID`.
    fn set_phys_addr(&mut self, a: &Self::Adapter, pa: u16);
    /// A received CEC message for the framework.
    fn received(&mut self, a: &Self::Adapter, msg: &[u8]);
    /// The result of the adapter's pending transmit, `NVDPCEC_TX_*`.
    fn tx_done(&mut self, a: &Self::Adapter, status: u32);
    /// One log message, without a trailing newline.
    fn log(&self, level: Level, msg: core::fmt::Arguments<'_>);
}

/// uapi v2 `nvdpcec_scan_done.rescan_ms` for [`DisplayRegistry::scan_done`]'s answer `by` at
/// `now`: 0 for no request, else the time left, at least 1 ms. Only relative times cross the
/// uapi, since the module's and the helper's clocks differ (design §4.4.1 "Time base").
pub(crate) fn rescan_ms(now: u64, by: Option<u64>) -> u32 {
    by.map_or(0, |t| u32::try_from(t.saturating_sub(now)).unwrap_or(u32::MAX).max(1))
}

/// The CEC capabilities `drm_dp_cec_attach()` compares: a change means registering again.
fn cec_caps(cec_cap: u8) -> u8 {
    cec_cap & (DP_CEC_SNOOPING_CAPABLE | DP_CEC_MULTIPLE_LA_CAPABLE)
}

/// A registered adapter.
struct Registered<A> {
    id: AdapterId,
    adapter: A,
    /// Registered with DRM connector info.
    connector: bool,
    /// The name it was registered with, for the log.
    name: [u8; NAME_LEN],
}

/// Why the display's adapter is not registered, last logged; a retry every scan logs a reason
/// once.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Note {
    /// Waiting for the DRM card or connector.
    Wait(Lookup),
    /// Registering failed with this errno.
    Failed(i32),
}

/// A CEC-capable display, registered or waiting to be, keyed by (PCI, display id).
struct RegSlot<A> {
    /// The display's last report.
    facts: DisplayFacts,
    reg: Option<Registered<A>>,
    /// Physical address last given to the framework.
    pa: u16,
    slot: Slot,
    /// Reported since the last `scan_done`.
    seen: bool,
    /// The helper closed the device and no restarted helper reported the display yet.
    orphaned: bool,
    note: Option<Note>,
}

impl<A> RegSlot<A> {
    fn registration(&self) -> Registration {
        match &self.reg {
            None => Registration::Pending,
            Some(r) if r.connector => Registration::WithConnector,
            Some(_) => Registration::WithoutConnector,
        }
    }

    fn is(&self, pci: PciAddr, display_id: u32) -> bool {
        self.facts.pci == pci && self.facts.display_id == display_id
    }
}

/// The registered adapter with id `id`.
fn registered<A>(slots: &[Option<RegSlot<A>>], id: AdapterId) -> Option<&Registered<A>> {
    slots.iter().flatten().filter_map(|s| s.reg.as_ref()).find(|r| r.id == id)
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

/// The module's displays and their adapters, for one GPU access path (module documentation).
pub(crate) struct DisplayRegistry<R: Registrar> {
    reg: R,
    slots: [Option<RegSlot<R::Adapter>>; MAX_ADAPTERS],
    /// The last id handed out.
    next_id: u32,
    /// A display waited for its DRM connector since the last `scan_done`.
    connector_wait: bool,
    /// How long a missing display keeps its adapter, in ms; None: for good.
    unregister_delay: Option<u64>,
}

impl<R: Registrar> DisplayRegistry<R> {
    /// Builds an empty registry over `reg` in place, so that it never moves through the stack
    /// (design §7.3). A display missing for `unregister_delay` ms loses its adapter
    /// ([`discover::unregister_delay_ms`]; None: never).
    ///
    /// # Safety
    ///
    /// `this` is valid for writes and aligned. Whatever it held is overwritten, not dropped.
    pub(crate) unsafe fn init_at(this: *mut Self, reg: R, unregister_delay: Option<u64>) {
        // SAFETY: the caller guarantees `this` is valid for writes and aligned; every field is
        // written once, through raw pointers, without reading or dropping the old contents.
        unsafe {
            addr_of_mut!((*this).reg).write(reg);
            let slots = addr_of_mut!((*this).slots).cast::<Option<RegSlot<R::Adapter>>>();
            for i in 0..MAX_ADAPTERS {
                slots.add(i).write(None);
            }
            addr_of_mut!((*this).next_id).write(0);
            addr_of_mut!((*this).connector_wait).write(false);
            addr_of_mut!((*this).unregister_delay).write(unregister_delay);
        }
    }

    /// The registrar (tests).
    #[cfg(test)]
    pub(crate) fn registrar(&mut self) -> &mut R {
        &mut self.reg
    }

    /// The scan at `now` found this CEC-capable display with this EDID (empty if none): register
    /// it, or register it again with its connector or new CEC capabilities, and give the
    /// framework its physical address (module documentation). `gpu` reaches
    /// [`Registrar::register`]. Returns the registered adapter, None while it waits for its DRM
    /// card or connector, after a failed registration, or with every slot taken.
    pub(crate) fn display_seen(
        &mut self,
        now: u64,
        gpu: Option<usize>,
        d: &DisplayFacts,
        edid: &[u8],
    ) -> Option<AdapterId> {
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
                    orphaned: false,
                    note: None,
                });
                i
            }
        };

        let Self { reg, slots, connector_wait, .. } = self;
        let s = slots.get_mut(i)?.as_mut()?;
        s.seen = true;
        s.orphaned = false;
        if cec_caps(s.facts.cec_cap) != cec_caps(d.cec_cap) {
            if let Some(r) = s.reg.take() {
                reg.log(
                    Level::Info,
                    format_args!("{}: CEC capabilities changed, registering again", name_str(&r.name)),
                );
                reg.unregister(r.adapter, true);
            }
        }
        s.facts = *d;
        let registration = s.registration();
        // Set by the lookup, which `seen` runs for every action that registers.
        let mut found = Err(Lookup::NotFound);
        let action = s.slot.seen(now, registration, || {
            found = reg.find_connector(d.pci, edid);
            found
        });
        match action {
            Action::Keep => {}
            Action::WaitDevice | Action::WaitConnector => {
                *connector_wait |= action == Action::WaitConnector;
                if let Err(why) = found {
                    if s.note != Some(Note::Wait(why)) {
                        if why == Lookup::NoDevice {
                            reg.log(
                                Level::Info,
                                format_args!(
                                    "GPU {} display {:#x}: no DRM device yet; registering at a later scan",
                                    d.pci, d.display_id
                                ),
                            );
                        } else {
                            reg.log(
                                Level::Info,
                                format_args!(
                                    "GPU {} display {:#x}: no DRM connector has its EDID yet; waiting up to {} s for it",
                                    d.pci,
                                    d.display_id,
                                    CONNECTOR_WAIT_MS / 1000
                                ),
                            );
                        }
                        s.note = Some(Note::Wait(why));
                    }
                }
            }
            Action::Register | Action::Reregister => {
                if let Some(r) = s.reg.take() {
                    reg.log(
                        Level::Info,
                        format_args!(
                            "{}: DRM connector found, registering again with connector info",
                            name_str(&r.name)
                        ),
                    );
                    reg.unregister(r.adapter, true);
                }
                s.pa = PHYS_ADDR_INVALID;
                self.register(i, gpu, found);
            }
        }

        let Self { reg, slots, .. } = self;
        let s = slots.get_mut(i)?.as_mut()?;
        let r = s.reg.as_ref()?;
        let pa = discover::phys_addr(edid);
        if s.pa != pa {
            reg.set_phys_addr(&r.adapter, pa);
            s.pa = pa;
            log_phys_addr(reg, &r.name, pa, edid);
        }
        Some(r.id)
    }

    /// Registers slot `i`'s display under a fresh id, with the result of its connector lookup
    /// (without connector info on an error), and logs it; leaves it unregistered on failure.
    fn register(&mut self, i: usize, gpu: Option<usize>, found: Result<Connector, Lookup>) {
        let id = self.fresh_id();
        let Self { reg, slots, .. } = self;
        let Some(Some(s)) = slots.get_mut(i) else {
            return;
        };
        let d = s.facts;
        let (conn, no_conn_why) = match &found {
            Ok(c) => (Some(c), ""),
            Err(Lookup::Ambiguous) => (None, "several DRM connectors have its EDID"),
            Err(_) => (None, "no DRM connector has its EDID"),
        };
        let name = discover::adapter_name(conn.map(|c| &c.name[..]), d.display_id);
        let adapter = match reg.register(id, gpu, &d, &name, conn) {
            Ok(a) => a,
            Err(err) => {
                if s.note != Some(Note::Failed(err)) {
                    reg.log(
                        Level::Warn,
                        format_args!(
                            "GPU {} display {:#x}: registering the CEC adapter failed ({})",
                            d.pci, d.display_id, err
                        ),
                    );
                    s.note = Some(Note::Failed(err));
                }
                return;
            }
        };
        s.note = None;
        match conn {
            Some(c) => reg.log(
                Level::Info,
                format_args!(
                    "{}: GPU {} display {:#x}, DRM card{} connector {}",
                    name_str(&name),
                    d.pci,
                    d.display_id,
                    c.card_no,
                    c.id
                ),
            ),
            None => reg.log(
                Level::Info,
                format_args!(
                    "{}: GPU {} display {:#x}, {}; registered without connector info",
                    name_str(&name),
                    d.pci,
                    d.display_id,
                    no_conn_why
                ),
            ),
        }
        let ident = &d.ident;
        reg.log(
            Level::Info,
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
        s.reg = Some(Registered { id, adapter, connector: conn.is_some(), name });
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

    /// End of a scan at `now`: the physical address of displays not reported since the last call
    /// becomes invalid, and those [`Slot::missing`] says are gone are forgotten, their adapters
    /// unregistered without `idle`. Returns when to scan next at the latest, the earliest of
    /// `now + CONNECTOR_RESCAN_MS` when a display waited for its DRM connector in this scan, and
    /// the unregister deadline of every display still missing ([`Slot::unregister_at`]); None
    /// when nothing waits (see [`rescan_ms`] for the uapi).
    pub(crate) fn scan_done(&mut self, now: u64) -> Option<u64> {
        let Self { reg, slots, connector_wait, unregister_delay, .. } = self;
        let delay = *unregister_delay;
        let mut by = core::mem::take(connector_wait).then(|| now.saturating_add(CONNECTOR_RESCAN_MS));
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
            let registration = s.registration();
            if !s.slot.missing(now, registration, delay) {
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

    /// The result of adapter `id`'s pending transmit, `NVDPCEC_TX_*`; ignored for an unknown id.
    pub(crate) fn tx_done(&mut self, id: AdapterId, status: u32) {
        if let Some(r) = registered(&self.slots, id) {
            self.reg.tx_done(&r.adapter, status);
        }
    }

    /// Userspace GPU access: the helper closed the device. Every display becomes an orphan until
    /// a restarted helper reports it again ([`Self::reattach`]) or the grace period ends
    /// ([`Self::remove_orphans`]).
    pub(crate) fn orphan_all(&mut self) {
        for s in self.slots.iter_mut().flatten() {
            s.orphaned = true;
            s.seen = false;
        }
        self.connector_wait = false;
    }

    /// Userspace GPU access: a restarted helper reports the display (`pci`, `display_id`); call
    /// before [`Self::display_seen`]. Returns the id of the orphaned adapter it takes back,
    /// unchanged, for which the caller replays what the framework last asked (`ctl::replay`);
    /// None if the display was no orphan or has no adapter.
    pub(crate) fn reattach(&mut self, pci: PciAddr, display_id: u32) -> Option<AdapterId> {
        let s = self.slots.iter_mut().flatten().find(|s| s.orphaned && s.is(pci, display_id))?;
        s.orphaned = false;
        s.reg.as_ref().map(|r| r.id)
    }

    /// Userspace GPU access: the grace period ended. Forgets the displays still orphaned and
    /// unregisters their adapters, without `idle` (no helper to do it).
    pub(crate) fn remove_orphans(&mut self) {
        let Self { reg, slots, .. } = self;
        for entry in slots.iter_mut() {
            if !entry.as_ref().is_some_and(|s| s.orphaned) {
                continue;
            }
            if let Some(r) = entry.take().and_then(|s| s.reg) {
                reg.log(
                    Level::Info,
                    format_args!("adapter {}: helper did not come back, removing", r.id.get()),
                );
                reg.unregister(r.adapter, false);
            }
        }
    }

    /// Unload: forgets every display and unregisters its adapter, with `idle` as the GPU access
    /// can (kernel: yes; userspace: no helper any more).
    pub(crate) fn clear(&mut self, idle: bool) {
        let Self { reg, slots, .. } = self;
        for entry in slots.iter_mut() {
            if let Some(r) = entry.take().and_then(|s| s.reg) {
                reg.unregister(r.adapter, idle);
            }
        }
        self.connector_wait = false;
    }
}
