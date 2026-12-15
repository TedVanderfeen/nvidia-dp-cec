// SPDX-License-Identifier: MIT
//! Fake `Registrar`: records every kernel effect of registration in order, answers the DRM
//! connector lookup from a table, and fails registrations on request.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::fmt::Write;
use std::mem::MaybeUninit;

use crate::logic::discover::{Connector, Lookup, NAME_LEN, UNREGISTER_DELAY_MS};
use crate::logic::registry::{DisplayRegistry, Registrar};
use crate::shared::engine::{AdapterId, AdapterIo, DisplayFacts};
use crate::shared::host::{Level, PciAddr};

/// A registered fake adapter: its id, a serial number unique per registration (so that a
/// re-registration is told apart from the first one), and its tunnelling state, which the kernel
/// GPU access keeps in the adapter's link, fresh per registration (`KernelLink::io`).
#[derive(Debug)]
pub(crate) struct FakeAdapter {
    pub(crate) id: AdapterId,
    pub(crate) serial: u32,
    pub(crate) io: RefCell<AdapterIo>,
}

/// An empty registry over a new [`FakeRegistrar`], built in place as the module does, with the
/// default unregister delay.
pub(crate) fn registry() -> Box<DisplayRegistry<FakeRegistrar>> {
    registry_with_delay(Some(UNREGISTER_DELAY_MS))
}

/// As [`registry`], with an unregister delay of `delay` ms (None: never).
pub(crate) fn registry_with_delay(delay: Option<u64>) -> Box<DisplayRegistry<FakeRegistrar>> {
    let mut b = Box::new(MaybeUninit::<DisplayRegistry<FakeRegistrar>>::uninit());
    // SAFETY: the box is valid for writes and aligned; `init_at` initialises every field, so the
    // box holds a valid registry afterwards.
    unsafe {
        DisplayRegistry::init_at(b.as_mut_ptr(), FakeRegistrar::new(), delay);
        Box::from_raw(Box::into_raw(b).cast::<DisplayRegistry<FakeRegistrar>>())
    }
}

/// One kernel effect, in order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Effect {
    Register { id: AdapterId, serial: u32, gpu: Option<usize>, facts: DisplayFacts, name: String, conn: Option<Connector> },
    /// Registration failed with this errno.
    RegisterFailed { id: AdapterId, err: i32 },
    Unregister { id: AdapterId, serial: u32, idle: bool },
    PhysAddr { id: AdapterId, pa: u16 },
    Received { id: AdapterId, msg: Vec<u8> },
    TxDone { id: AdapterId, status: u32 },
}

/// The fake registrar.
#[derive(Default)]
pub(crate) struct FakeRegistrar {
    /// Every effect so far.
    pub(crate) effects: Vec<Effect>,
    /// Lookup answers by (PCI, non-empty EDID); anything else is `Err(Lookup::NotFound)`, as the
    /// shim answers for an unknown EDID, and always for an empty one.
    pub(crate) connectors: BTreeMap<((u32, u32, u32), Vec<u8>), Result<Connector, Lookup>>,
    /// Lookup answer for every GPU without a DRM card yet (`Err(Lookup::NoDevice)`).
    pub(crate) no_device: Vec<PciAddr>,
    /// `register` fails with this negative errno while set.
    pub(crate) register_err: Option<i32>,
    /// Number of `find_connector` calls.
    pub(crate) lookups: std::cell::Cell<u32>,
    /// Log messages so far.
    pub(crate) logs: std::cell::RefCell<Vec<(Level, String)>>,
    /// Adapters registered and not unregistered, by id.
    pub(crate) live: BTreeMap<u32, u32>,
    serial: u32,
}

/// A connector named `name` (e.g. `"DP-1"`) on card `card_no`.
pub(crate) fn connector(card_no: u32, id: u32, name: &str) -> Connector {
    let mut c = Connector { card_no, id, name: [0; 32] };
    c.name[..name.len()].copy_from_slice(name.as_bytes());
    c
}

impl FakeRegistrar {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// The lookup of `edid` on `pci` answers `r` from now on.
    pub(crate) fn set_connector(&mut self, pci: PciAddr, edid: &[u8], r: Result<Connector, Lookup>) {
        self.connectors.insert(((pci.domain, pci.bus, pci.devfn), edid.to_vec()), r);
    }

    /// Whether a log message at `level` contains `text`.
    pub(crate) fn logged(&self, level: Level, text: &str) -> bool {
        self.logs.borrow().iter().any(|(l, m)| *l == level && m.contains(text))
    }
}

impl Registrar for FakeRegistrar {
    type Adapter = FakeAdapter;

    fn find_connector(&self, pci: PciAddr, edid: &[u8]) -> Result<Connector, Lookup> {
        self.lookups.set(self.lookups.get() + 1);
        // As nvdpcec_shim_drm_find_connector(): the DRM card first, then the EDID.
        if self.no_device.contains(&pci) {
            return Err(Lookup::NoDevice);
        }
        if edid.is_empty() {
            return Err(Lookup::NotFound);
        }
        self.connectors.get(&((pci.domain, pci.bus, pci.devfn), edid.to_vec())).copied().unwrap_or(Err(Lookup::NotFound))
    }

    fn register(&mut self, id: AdapterId, gpu: Option<usize>, d: &DisplayFacts, name: &[u8; NAME_LEN], conn: Option<&Connector>) -> Result<FakeAdapter, i32> {
        if let Some(err) = self.register_err {
            self.effects.push(Effect::RegisterFailed { id, err });
            return Err(err);
        }
        assert!(!self.live.contains_key(&id.get()), "adapter {} registered twice", id.get());
        self.serial += 1;
        let end = name.iter().position(|&b| b == 0).expect("name is NUL-terminated");
        let name = String::from_utf8(name[..end].to_vec()).expect("name is UTF-8");
        self.live.insert(id.get(), self.serial);
        self.effects.push(Effect::Register { id, serial: self.serial, gpu, facts: *d, name, conn: conn.copied() });
        Ok(FakeAdapter { id, serial: self.serial, io: RefCell::default() })
    }

    fn unregister(&mut self, a: FakeAdapter, idle: bool) {
        assert_eq!(self.live.remove(&a.id.get()), Some(a.serial), "unregistering an adapter that is not registered");
        self.effects.push(Effect::Unregister { id: a.id, serial: a.serial, idle });
    }

    fn set_phys_addr(&mut self, a: &FakeAdapter, pa: u16) {
        self.effects.push(Effect::PhysAddr { id: a.id, pa });
    }

    fn received(&mut self, a: &FakeAdapter, msg: &[u8]) {
        self.effects.push(Effect::Received { id: a.id, msg: msg.to_vec() });
    }

    fn tx_done(&mut self, a: &FakeAdapter, status: u32) {
        self.effects.push(Effect::TxDone { id: a.id, status });
    }

    fn log(&self, level: Level, msg: std::fmt::Arguments<'_>) {
        let mut s = String::new();
        let _ = s.write_fmt(msg);
        self.logs.borrow_mut().push((level, s));
    }
}
