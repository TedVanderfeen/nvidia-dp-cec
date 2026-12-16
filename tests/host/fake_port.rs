// SPDX-License-Identifier: GPL-2.0-or-later
//! Two `CecPort`s for the engine tests:
//! - [`FakePort`] records what the engine reports and hands out adapter ids by a policy the test
//!   sets, with a `RefCell<AdapterIo>` per id (as the daemon's `HAdapter` keeps it). Unlike the
//!   real port it keeps a display's id until the test calls [`FakePort::remove`]: it never
//!   re-registers (a fresh id for a display that stays) and never unregisters a missing display by
//!   itself. Tests of that use [`RegistryPort`].
//! - [`RegistryPort`] is a port over the real `DisplayRegistry`, here over a `FakeRegistrar`,
//!   with each adapter's `AdapterIo` in its registration, as the daemon's `DaemonPort`.

use std::cell::{RefCell, RefMut};
use std::collections::BTreeMap;

use crate::fake_registrar::FakeRegistrar;
use crate::registry::DisplayRegistry;
use crate::shared::engine::{AdapterId, AdapterIo, CecPort, DisplayFacts};
use crate::shared::host::PciAddr;

/// One report, in order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Report {
    /// `edid` None: unchanged, not read ([`CecPort::display_seen`]).
    DisplaySeen { now: u64, gpu: usize, facts: DisplayFacts, edid: Option<Vec<u8>>, id: Option<AdapterId> },
    ScanDone { now: u64, rescan_by: Option<u64> },
    Received { id: AdapterId, msg: Vec<u8> },
    TxDone { id: AdapterId, status: u32 },
}

/// The fake port.
#[derive(Default)]
pub(crate) struct FakePort {
    /// Every report so far.
    pub(crate) reports: Vec<Report>,
    /// Displays the port does not register yet (`display_seen` returns None, as while the
    /// registry waits for the DRM connector).
    pub(crate) waiting: Vec<(PciAddr, u32)>,
    /// What `scan_done` returns.
    pub(crate) rescan_by: Option<u64>,
    /// Adapters by (PCI, display id); an id is created at the first report and kept.
    pub(crate) ids: BTreeMap<(u32, u32, u32, u32), AdapterId>,
    /// Tunnelling state per adapter id; removing an entry makes `io` return None (adapter gone).
    pub(crate) io: BTreeMap<u32, RefCell<AdapterIo>>,
    next_id: u32,
}

impl FakePort {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// The adapter the port gave this display, if any.
    pub(crate) fn id_of(&self, pci: PciAddr, display_id: u32) -> Option<AdapterId> {
        self.ids.get(&(pci.domain, pci.bus, pci.devfn, display_id)).copied()
    }

    /// The adapter is gone (unregistered): `io` returns None for it from now on.
    pub(crate) fn remove(&mut self, id: AdapterId) {
        self.io.remove(&id.0.get());
        self.ids.retain(|_, v| *v != id);
    }

    /// The `DisplaySeen` reports so far.
    pub(crate) fn seen(&self) -> Vec<(DisplayFacts, Option<Vec<u8>>)> {
        self.reports
            .iter()
            .filter_map(|r| match r {
                Report::DisplaySeen { facts, edid, .. } => Some((*facts, edid.clone())),
                _ => None,
            })
            .collect()
    }
}

impl CecPort for FakePort {
    type Io<'a> = RefMut<'a, AdapterIo>;

    fn display_seen(&mut self, now: u64, gpu: usize, d: &DisplayFacts, edid: Option<&[u8]>) -> Option<AdapterId> {
        let id = if self.waiting.contains(&(d.pci, d.display_id)) {
            None
        } else {
            let key = (d.pci.domain, d.pci.bus, d.pci.devfn, d.display_id);
            Some(match self.ids.get(&key) {
                Some(&id) => id,
                None => {
                    self.next_id += 1;
                    let id = AdapterId::new(self.next_id).expect("ids start at 1");
                    self.ids.insert(key, id);
                    self.io.insert(id.0.get(), RefCell::new(AdapterIo::default()));
                    id
                }
            })
        };
        self.reports.push(Report::DisplaySeen { now, gpu, facts: *d, edid: edid.map(<[u8]>::to_vec), id });
        id
    }

    fn scan_done(&mut self, now: u64) -> Option<u64> {
        self.reports.push(Report::ScanDone { now, rescan_by: self.rescan_by });
        self.rescan_by
    }

    fn io(&self, id: AdapterId) -> Option<RefMut<'_, AdapterIo>> {
        self.io.get(&id.0.get()).map(|c| c.borrow_mut())
    }

    fn received(&mut self, id: AdapterId, msg: &[u8]) {
        self.reports.push(Report::Received { id, msg: msg.to_vec() });
    }

    fn tx_done(&mut self, id: AdapterId, status: u32) {
        self.reports.push(Report::TxDone { id, status });
    }
}

/// A port over the real registry: one per engine run.
pub(crate) struct RegistryPort<'r> {
    pub(crate) registry: &'r mut DisplayRegistry<FakeRegistrar>,
}

impl CecPort for RegistryPort<'_> {
    type Io<'a>
        = RefMut<'a, AdapterIo>
    where
        Self: 'a;

    fn display_seen(&mut self, _now: u64, gpu: usize, d: &DisplayFacts, edid: Option<&[u8]>) -> Option<AdapterId> {
        self.registry.display_seen(gpu, d, edid)
    }

    fn scan_done(&mut self, now: u64) -> Option<u64> {
        self.registry.scan_done(now)
    }

    fn io(&self, id: AdapterId) -> Option<RefMut<'_, AdapterIo>> {
        self.registry.adapter(id).map(|a| a.io.borrow_mut())
    }

    fn received(&mut self, id: AdapterId, msg: &[u8]) {
        self.registry.received(id, msg);
    }

    fn tx_done(&mut self, id: AdapterId, status: u32) {
        self.registry.tx_done(id, status);
    }
}
