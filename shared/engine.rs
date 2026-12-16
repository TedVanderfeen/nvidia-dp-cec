// SPDX-License-Identifier: GPL-2.0-or-later

//! The shared engine, AUX side (design §4.4, §4.5, §5.1): the pump run that scans the GPUs'
//! DisplayPort displays, probes them for CEC tunnelling, reports what it found and polls the
//! adapters the display registry registered for them, plus the inbound requests of the CEC
//! framework. The daemon runs it.
//!
//! - [`Engine::run`]: one pump run (scan, poll, transmit timeout, scheduling).
//! - [`Engine::attach_gpus`]: set up the GPUs RM newly attached, the first step of every scan.
//! - [`adapter_request`], [`adapter_transmit`], [`adapter_release`]: an inbound CEC request, a
//!   transmit, and the end of an adapter's registration, done synchronously on the caller's
//!   thread.
//! - [`Signals`]: the lock-free inputs from event context (DP IRQ, hotplug, system resume).
//! - [`CecPort`]: where the engine reports, with [`DisplayFacts`] and [`AdapterId`].
//! - [`AdapterIo`]: one adapter's tunnelling state, owned by the port's adapter record.
//!
//! The engine reports raw facts; everything about registering a CEC adapter is the display
//! registry's (`daemon/src/registry.rs`).
//!
//! # Scan (review E2b, E2d)
//!
//! Per GPU that owns its displays: the connected DP displays (cached, [`super::scan`]), RM's
//! cached EDID of each, and a DPCD probe only when [`GpuDisplays::needs_probe`] says so. The EDID
//! is not read while [`GpuDisplays::edid_unchanged`] holds (the GPU's hotplug notification works
//! and nothing changed since the display's probe) and either the display has no CEC tunnelling,
//! or the previous scan reported it and the port still services the adapter it got then (the
//! port has its physical address). A display the previous scan missed (its GPU's scan failed) or
//! reported without an adapter (registration pending or failed) has its EDID read. Every
//! CEC-capable display goes to [`CecPort::display_seen`] in every scan, then
//! [`CecPort::scan_done`] ends the scan and may ask for an earlier rescan (connector wait). A
//! display the scan no longer reports keeps being serviced while [`CecPort::io`] still has its
//! adapter (the registry keeps it through its unregister delay); its entry goes when `io` returns
//! None or when it never had an adapter. It is not polled in the run whose scan found it missing:
//! its AUX fails there, and the framework's disable (after the registry took the physical
//! address) arrives only after the run. That run, like a disable, ends its run of poll errors
//! without a recovery.
//!
//! # Borrow order
//!
//! The port's [`CecPort::Io`] guard (the daemon: a `RefMut` of the adapter's state) is held only
//! while the engine works on that adapter's DPCD, and dropped before [`CecPort::received`] or
//! [`CecPort::tx_done`].

use core::fmt;
use core::marker::PhantomData;
use core::num::NonZeroU32;
use core::ops::DerefMut;
use core::ptr::addr_of_mut;
use core::sync::atomic::{AtomicBool, Ordering::SeqCst};

use super::attach::{GpuWatch, Note, MAX_GPUS};
use super::aux::AuxError;
use super::host::{Clock, Host, Level, PciAddr};
use super::pump::{self, Activity, AdapterClock, AdapterIrq, IrqLog, Pump, Verdict};
use super::rm::abi::Nv0073CtrlSpecificGetEdidV2Params;
use super::rm::gpu::Gpu;
use super::rm::session::Session;
use super::rm::RmClient;
use super::scan::{self, GpuDisplays};
use super::tunnel::{self, BlockOff, BlockReads, Control, Probe, TX_ERROR};

/// Most CEC-capable displays the engine follows at once, and the display registry tracks
/// (`daemon/src/registry.rs`).
pub(crate) const MAX_ADAPTERS: usize = 32;

/// The display registry's handle of a registered adapter, never 0 (not the holder's handle).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct AdapterId(pub(crate) NonZeroU32);

impl AdapterId {
    /// The handle `id` names; None for 0 ("no adapter").
    pub(crate) const fn new(id: u32) -> Option<Self> {
        match NonZeroU32::new(id) {
            Some(n) => Some(Self(n)),
            None => None,
        }
    }
}

/// What the scan knows about a CEC-capable display: the facts the display registry names and
/// registers its adapter from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct DisplayFacts {
    /// The GPU, from `NV0000_CTRL_CMD_GPU_GET_PCI_INFO`.
    pub(crate) pci: PciAddr,
    /// RM display id, exactly one bit set.
    pub(crate) display_id: u32,
    /// DPCD `0x3000`; `DP_CEC_TUNNELING_CAPABLE` is set.
    pub(crate) cec_cap: u8,
    /// DPCD `0x0000`.
    pub(crate) dpcd_rev: u8,
    /// A DP→HDMI branch device (`Probe::hdmi_branch()`).
    pub(crate) hdmi_branch: bool,
    /// Branch or sink OUI\[3\], ID\[6\], HW rev, SW rev\[2\] (`Probe::ident`).
    pub(crate) ident: [u8; 12],
}

impl DisplayFacts {
    fn new(pci: PciAddr, display_id: u32, p: &Probe) -> Self {
        DisplayFacts {
            pci,
            display_id,
            cec_cap: p.cec_cap,
            dpcd_rev: p.caps[0],
            hdmi_branch: p.hdmi_branch(),
            ident: p.ident,
        }
    }
}

/// Tunnelling state the framework asked for and its timing, one per adapter. Shared by the pump
/// run and inbound requests. `Default` is a new adapter: tunnelling off, nothing pending.
#[derive(Debug, Default)]
pub(crate) struct AdapterIo {
    ctl: Control,
    clock: AdapterClock,
    block: BlockReads,
    /// Tunnelling was disabled with a transmit pending: the next run reports it as failed
    /// (a callback must not report synchronously).
    tx_abort: bool,
    /// Failed polls since the last successful one.
    poll_errors: u32,
    /// The first failure of the current run of poll errors, kept for the warning at the second.
    first_poll_error: Option<AuxError>,
}

impl AdapterIo {
    /// Ends the run of poll errors without a recovery: the display went (the scan dropped it, or
    /// the framework disabled the adapter), so a failure after it comes back starts a new run.
    fn forget_poll_errors(&mut self) {
        self.poll_errors = 0;
        self.first_poll_error = None;
    }
}

/// An inbound request of the CEC framework, other than a transmit ([`adapter_transmit`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Request {
    /// `adap_enable`.
    Enable(bool),
    /// `adap_monitor_all_enable`.
    MonitorAll(bool),
    /// `adap_log_addr`, as a logical-address mask (broadcast bit included).
    LogAddrMask(u16),
}

impl Request {
    /// The level a failure of this request is logged at. `display_gone`: the adapter has no
    /// physical address (its display dropped HPD or was unplugged), so AUX to it fails, and the
    /// framework's disable requests that follow are expected to fail: Debug for `Enable(false)`
    /// and `MonitorAll(false)` then, as `drm_dp_cec.c` ignores errors on disable. Warn otherwise.
    pub(crate) fn failure_level(self, display_gone: bool) -> Level {
        match self {
            Request::Enable(false) | Request::MonitorAll(false) if display_gone => Level::Debug,
            _ => Level::Warn,
        }
    }
}

/// Where the engine reports displays and CEC traffic: the display registry. Daemon: `DaemonPort`
/// (daemon/src/port.rs, over the registry and the holder's ports). Tests: FakePort,
/// RegistryPort.
pub(crate) trait CecPort {
    /// The adapter's tunnelling state while the engine works on it (the daemon: a borrow).
    type Io<'a>: DerefMut<Target = AdapterIo>
    where
        Self: 'a;
    /// The scan at `now` found this CEC-capable display with this RM-cached EDID (empty if none).
    /// Called for every such display in every scan. `edid` None: unchanged since the previous
    /// scan, which reported this display and got the adapter `io` still has (the scan skips the
    /// read then, module documentation). Returns the adapter to service, or None while the registry
    /// waits (DRM connector or card, F33) or registration failed.
    /// `gpu` is the engine's GPU index (`Session::gpus()`), so no side looks a GPU up by
    /// `PciAddr`.
    fn display_seen(&mut self, now: u64, gpu: usize, d: &DisplayFacts, edid: Option<&[u8]>) -> Option<AdapterId>;
    /// End of a scan. Displays not reported since the previous `scan_done` are missing; the
    /// registry debounces and unregisters them (`UNREGISTER_DELAY_MS`). This is how "display gone"
    /// is expressed. Returns the time the registry wants the next scan by (connector wait,
    /// `CONNECTOR_RESCAN_MS`, or an unregister deadline), if any, on the caller's clock.
    fn scan_done(&mut self, now: u64) -> Option<u64>;
    /// The adapter's tunnelling state. None: no such adapter any more.
    fn io(&self, id: AdapterId) -> Option<Self::Io<'_>>;
    /// A received CEC message (1..=16 bytes) for the framework.
    fn received(&mut self, id: AdapterId, msg: &[u8]);
    /// The result of the adapter's pending transmit, `tunnel::TX_*`.
    fn tx_done(&mut self, id: AdapterId, status: u32);
}

/// Lock-free inputs from event context: RM events and the daemon's resume detection.
#[derive(Debug)]
pub(crate) struct Signals {
    irqs: IrqLog,
    hotplug: AtomicBool,
    rescan: AtomicBool,
    resumed: AtomicBool,
}

impl Signals {
    pub(crate) const fn new() -> Self {
        Signals {
            irqs: IrqLog::new(),
            hotplug: AtomicBool::new(false),
            rescan: AtomicBool::new(false),
            resumed: AtomicBool::new(false),
        }
    }

    /// A DP IRQ of GPU index `gpu` for `display_id` at `now`. Returns the time to run the engine
    /// by: `now` + [`pump::IRQ_COALESCE_MS`] (review E4b). `display_id = 0`: every adapter of that
    /// GPU (the daemon's OS events name the GPU by their handle but no display, F16);
    /// `gpu = usize::MAX`: every adapter of every GPU (an event whose GPU is unknown; E4a safe
    /// degrade).
    pub(crate) fn dp_irq(&self, gpu: usize, display_id: u32, now: u64) -> u64 {
        self.irqs.record(gpu, display_id, now)
    }

    /// RM's hotplug notification: a display was connected or disconnected. The caller runs the
    /// engine at once, which rescans, reads every EDID and probes every display again, and counts
    /// the notification as working ([`GpuDisplays::hotplug`]).
    pub(crate) fn hotplug(&self) {
        self.hotplug.store(true, SeqCst);
    }

    /// The daemon wants a fresh look at the displays (a holder port died): as
    /// [`Signals::hotplug`], but no RM notification arrived, so it says nothing about whether
    /// those work.
    pub(crate) fn rescan(&self) {
        self.rescan.store(true, SeqCst);
    }

    /// The system resumed from suspend (design §5.2); the caller runs the engine at once, which
    /// rescans, reads every EDID, probes every display again, polls and checks every enabled
    /// adapter.
    pub(crate) fn resume(&self) {
        self.resumed.store(true, SeqCst);
    }
}

/// A CEC-capable display the scan reports; no registration state (that is the registry's).
#[derive(Clone, Copy, Debug)]
struct Entry {
    /// GPU index into `Session::gpus()`.
    gpu: usize,
    display_id: u32,
    /// The display's last probe.
    probe: Probe,
    irq: AdapterIrq,
    /// What the last `display_seen` returned.
    id: Option<AdapterId>,
    /// Reported in the current scan.
    seen: bool,
    /// Reported in the previous scan.
    reported: bool,
}

/// The engine: pump, GPU watch, scan cache and the displays it follows. Generic over the RM
/// client only; the port is a method parameter, so the shell lends a borrow of its registry per
/// run. About 13 KiB: build it in place ([`Engine::init_at`]), never on a stack.
pub(crate) struct Engine<R: RmClient> {
    pump: Pump,
    watch: GpuWatch,
    /// What the scan knows per GPU index ([`super::scan`]).
    gpus: [GpuDisplays; MAX_GPUS],
    slots: [Option<Entry>; MAX_ADAPTERS],
    /// The scan's EDID buffer (review E2e).
    edid: Nv0073CtrlSpecificGetEdidV2Params,
    _rm: PhantomData<fn() -> R>,
}

// The stack budget of design §7.3: the daemon and the tests box the engine.
const _: () = assert!(
    core::mem::size_of::<Pump>()
        + core::mem::size_of::<GpuWatch>()
        + core::mem::size_of::<[GpuDisplays; MAX_GPUS]>()
        + core::mem::size_of::<[Option<Entry>; MAX_ADAPTERS]>()
        + core::mem::size_of::<Nv0073CtrlSpecificGetEdidV2Params>()
        <= 16 * 1024
);

/// What one adapter's turn in the run produced, delivered after its `io` guard is dropped.
struct Serviced {
    rx: Option<tunnel::Event>,
    tx: Option<u32>,
    found: bool,
    /// The poll failed or re-armed the adapter ([`Pump::active`]).
    busy: bool,
}

/// The log prefix of an adapter: `GPU 0000:01:00.0 display 0x100`.
#[derive(Clone, Copy)]
struct Who {
    pci: PciAddr,
    display_id: u32,
}

impl fmt::Display for Who {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "GPU {} display {:#x}", self.pci, self.display_id)
    }
}

/// A CEC message as `40:04` (the daemon's `fmt_msg`).
struct Hex<'a>(&'a [u8]);

impl fmt::Display for Hex<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (i, b) in self.0.iter().enumerate() {
            if i != 0 {
                f.write_str(":")?;
            }
            write!(f, "{b:02x}")?;
        }
        Ok(())
    }
}

/// Logs a debug message, formatting it only when debug messages are enabled.
fn debug<H: Host>(host: &H, msg: fmt::Arguments<'_>) {
    if host.log_enabled(Level::Debug) {
        host.log(Level::Debug, msg);
    }
}

impl<R: RmClient> Engine<R> {
    /// Builds an engine in place: the first run scans, polls and checks; DP IRQ events are
    /// assumed armed until a GPU without them shows up.
    ///
    /// # Safety
    ///
    /// `slot` is valid for writes of `Self` and aligned. Whatever it held is overwritten without
    /// being dropped.
    pub(crate) unsafe fn init_at(slot: *mut Self) {
        // SAFETY: the caller guarantees `slot` is valid and aligned; every field is written once
        // through its own place, without building the whole value on the stack.
        unsafe {
            addr_of_mut!((*slot).pump).write(Pump::new(true));
            addr_of_mut!((*slot).watch).write(GpuWatch::new());
            let gpus = addr_of_mut!((*slot).gpus).cast::<GpuDisplays>();
            for i in 0..MAX_GPUS {
                gpus.add(i).write(GpuDisplays::new());
            }
            let slots = addr_of_mut!((*slot).slots).cast::<Option<Entry>>();
            for i in 0..MAX_ADAPTERS {
                slots.add(i).write(None);
            }
            // All-zero is a valid value of every `RmParams` struct (the trait's contract).
            addr_of_mut!((*slot).edid).write_bytes(0, 1);
            addr_of_mut!((*slot)._rm).write(PhantomData);
        }
    }

    /// Sets up the GPUs RM newly attached and logs them, the first step of every scan; the
    /// daemon also calls it once before opening the control device. Returns the number of usable
    /// GPUs.
    pub(crate) fn attach_gpus<H: Host>(&mut self, s: &Session<R>, host: &H) -> usize {
        let att = s.attach(&mut self.watch, host);
        let gpus = s.gpus();
        for gi in att.added {
            let Some(gpu) = gpus.get(gi) else {
                continue;
            };
            let (irq, hotplug) = gpu.events_armed();
            if !irq {
                self.pump.events_unavailable();
            }
            if let Some(known) = self.gpus.get_mut(gi) {
                known.set_hotplug(hotplug);
            }
            host.log(
                Level::Info,
                format_args!(
                    "GPU {} (RM id {:#x}): DP IRQ events {}, hotplug events {}",
                    gpu.pci(),
                    gpu.gpu_id(),
                    if irq { "armed" } else { "unavailable" },
                    if hotplug { "armed" } else { "unavailable" }
                ),
            );
        }
        let mode = if self.pump.irq_mode() {
            "waking on DisplayPort IRQ events"
        } else {
            "polling every 20 ms while tunneling is enabled"
        };
        match att.note {
            Some(Note::Ready) => host.log(Level::Info, format_args!("{} GPU(s) with a display; {}", gpus.len(), mode)),
            Some(Note::Appeared) => host.log(
                Level::Info,
                format_args!("a GPU with a display was attached; {} GPU(s), {}", gpus.len(), mode),
            ),
            Some(Note::Waiting) => host.log(
                Level::Info,
                format_args!(
                    "no GPU with a display is attached yet (nvidia-drm not loaded or still probing); \
                     checking again every {} s",
                    pump::RESCAN_MS / 1000
                ),
            ),
            Some(Note::CheckFailed) | None => {}
        }
        gpus.len()
    }

    /// One pump run (design §5.1). Returns the delay in ms to the next run, counted from the
    /// run's start (review M2): the shell adds it to its clock after the run.
    pub(crate) fn run<C: CecPort, H: Host>(&mut self, s: &Session<R>, sig: &Signals, cec: &mut C, host: &H) -> u64 {
        let now = host.now_ms();
        let resumed = sig.resumed.swap(false, SeqCst);
        if resumed {
            self.pump.on_resume();
        }
        let hotplug = sig.hotplug.swap(false, SeqCst);
        let rescan = sig.rescan.swap(false, SeqCst);
        if hotplug | rescan | resumed {
            self.pump.request_scan();
            for g in self.gpus.iter_mut() {
                if hotplug {
                    g.hotplug();
                } else {
                    g.forget();
                }
                if resumed {
                    g.resumed();
                }
            }
        }
        let act = activity(&self.slots, cec);
        let due = self.pump.begin(now, act, sig.irqs.pending());
        // GPUs (one bit per index) whose display list this run's scan read.
        let scanned = if due.scan { self.scan(s, cec, host, now) } else { 0 };

        // Only a run that polls consumes the IRQs: until then they stay pending.
        let irqs = due.poll.then(|| sig.irqs.take());
        let (mut found, mut misrouted, mut busy) = (false, false, false);
        let Self { pump, gpus: known, slots, .. } = self;
        for slot in slots.iter_mut() {
            let Some(e) = slot else {
                continue;
            };
            let Some(id) = e.id else {
                continue;
            };
            let Some(gpu) = s.gpus().get(e.gpu) else {
                continue;
            };
            let who = Who { pci: gpu.pci(), display_id: e.display_id };
            let signalled = irqs.is_some_and(|i| i.names(e.gpu, e.display_id));
            // This run's scan found the display disconnected: its AUX fails, and the framework
            // has yet to disable the adapter (the registry just took its physical address), so
            // no poll in this run.
            let just_gone = !e.seen && scanned & (1 << e.gpu) != 0;
            let out = {
                let Some(mut io) = cec.io(id) else {
                    // The registry unregistered the adapter.
                    if !e.seen {
                        forget_entry(known, slot);
                    }
                    continue;
                };
                if just_gone {
                    io.forget_poll_errors();
                }
                let poll = pump.polls(due, signalled, &mut e.irq) && !just_gone;
                let out = service(gpu, &mut io, who, now, poll, due.check, host);
                if poll {
                    misrouted |= pump.adapter_polled(signalled, out.found, &mut e.irq);
                }
                out
            };
            found |= out.found;
            busy |= out.busy;
            // `io` is released: the framework's adapter lock may be taken now.
            if let Some(msg) = out.rx.as_ref().and_then(|ev| ev.rx()) {
                debug(host, format_args!("{}: rx {}", who, Hex(msg)));
                cec.received(id, msg);
            }
            if let Some(status) = out.tx {
                debug(host, format_args!("{}: tx result {}", who, status));
                cec.tx_done(id, status);
            }
        }
        if due.poll {
            match pump.polled(found, misrouted, sig.irqs.pending()) {
                Verdict::Fine => {}
                Verdict::FilterOff => host.log(
                    Level::Warn,
                    format_args!(
                        "an adapter had CEC events that DisplayPort IRQs for other displays may have \
                         announced; every IRQ polls every adapter from now on"
                    ),
                ),
                Verdict::Polling => host.log(
                    Level::Warn,
                    format_args!("DisplayPort IRQ events are not arriving; polling every {} ms", pump::POLL_MS),
                ),
            }
        }
        if busy {
            pump.active(now);
        }
        pump.next_wake(now, activity(slots, cec)) - now
    }

    /// The scan (module documentation, "Scan"). Returns the GPUs (one bit per index) whose
    /// connected displays it read.
    fn scan<C: CecPort, H: Host>(&mut self, s: &Session<R>, cec: &mut C, host: &H, now: u64) -> u32 {
        let mut scanned = 0u32;
        self.attach_gpus(s, host);
        for e in self.slots.iter_mut().flatten() {
            e.reported = e.seen;
            e.seen = false;
        }
        let Self { pump, gpus: known_all, slots, edid: edid_buf, .. } = self;
        for (gi, gpu) in s.gpus().iter().enumerate() {
            if !gpu.owns_display() {
                continue;
            }
            let Some(known) = known_all.get_mut(gi) else {
                continue;
            };
            let hotplug_worked = known.hotplug_works();
            let dp = gpu.connected_dp_displays(known, host);
            if hotplug_worked && !known.hotplug_works() {
                host.log(
                    Level::Warn,
                    format_args!(
                        "GPU {}: displays were connected or disconnected without a hotplug event; \
                         reading the EDIDs at every scan",
                        gpu.pci()
                    ),
                );
            }
            let Ok(dp) = dp else {
                continue;
            };
            scanned |= 1 << gi;
            let pci = gpu.pci();
            for bit in 0..scan::DISPLAY_BITS {
                let display_id = 1u32 << bit;
                if dp & display_id == 0 {
                    continue;
                }
                let pos = slots
                    .iter()
                    .position(|e| matches!(e, Some(e) if e.gpu == gi && e.display_id == display_id));
                let entry = pos.and_then(|i| slots[i].as_ref());
                // Its EDID is the one of the probe and, when the previous scan reported it to the
                // port that still services its adapter, of that report (module documentation). A
                // known display without an entry has no CEC tunnelling.
                let reported = entry.filter(|e| e.reported).and_then(|e| e.id).is_some_and(|id| cec.io(id).is_some());
                let skip = known.edid_unchanged(display_id) && (entry.is_none() || reported);
                // RM's cache: no AUX, no DDC traffic.
                let edid = (!skip).then(|| gpu.edid(display_id, edid_buf));
                let hash = edid.map(scan::edid_hash).filter(|&h| known.needs_probe(display_id, h));
                let probe = if let Some(hash) = hash {
                    let Ok(p) = tunnel::probe(&mut gpu.aux(display_id, host), false) else {
                        known.unprobed(display_id);
                        continue;
                    };
                    known.probed(display_id, hash);
                    if let Some(e) = pos.and_then(|i| slots[i].as_mut()) {
                        e.probe = p;
                    }
                    p
                } else if let Some(e) = entry {
                    e.probe
                } else {
                    // A known display without CEC tunnelling.
                    continue;
                };
                if !probe.cec_capable() {
                    continue;
                }
                let Some(slot) = pos.or_else(|| slots.iter().position(Option::is_none)).map(|i| &mut slots[i]) else {
                    // No room: probe it again, so that a later scan retries.
                    known.unprobed(display_id);
                    continue;
                };
                let e = slot.get_or_insert(Entry {
                    gpu: gi,
                    display_id,
                    probe,
                    irq: AdapterIrq::default(),
                    id: None,
                    seen: false,
                    reported: false,
                });
                e.seen = true;
                e.id = cec.display_seen(now, gi, &DisplayFacts::new(pci, display_id, &probe), edid);
            }
        }
        if let Some(t) = cec.scan_done(now) {
            pump.scan_by(t);
        }
        for slot in slots.iter_mut() {
            let gone = match slot {
                Some(e) if !e.seen => e.id.map_or(true, |id| cec.io(id).is_none()),
                _ => false,
            };
            if gone {
                forget_entry(known_all, slot);
            }
        }
        scanned
    }
}

/// Drops an entry the port no longer services, and has its display probed again should a
/// later scan list it, so that it is reported again.
fn forget_entry(known: &mut [GpuDisplays; MAX_GPUS], slot: &mut Option<Entry>) {
    if let Some(e) = slot.take() {
        if let Some(g) = known.get_mut(e.gpu) {
            g.unprobed(e.display_id);
        }
    }
}

/// [`Activity`] over the adapters the port services.
fn activity<C: CecPort>(slots: &[Option<Entry>; MAX_ADAPTERS], cec: &C) -> Activity {
    let mut act = Activity::default();
    for id in slots.iter().flatten().filter_map(|e| e.id) {
        let Some(io) = cec.io(id) else {
            continue;
        };
        if io.ctl.enabled {
            act.any_enabled = true;
            if let Some(t) = io.clock.tx_since() {
                act.tx_since = Some(act.tx_since.map_or(t, |a| a.min(t)));
            }
            act.written = act.written.max(io.clock.written());
        }
    }
    act
}

/// One adapter's turn in the run, with its `io` held: abort, poll with the state check, expiry.
fn service<R: RmClient, H: Host>(
    gpu: &Gpu<R>,
    io: &mut AdapterIo,
    who: Who,
    now: u64,
    poll: bool,
    check: bool,
    host: &H,
) -> Serviced {
    let mut out = Serviced { rx: None, tx: None, found: false, busy: false };
    if core::mem::take(&mut io.tx_abort) {
        out.tx = Some(TX_ERROR);
    }
    if !io.ctl.enabled {
        return out;
    }
    if poll {
        let check = check && io.clock.check_due(now);
        match tunnel::service(&mut gpu.aux(who.display_id, host), &mut io.block, &io.ctl, check) {
            Ok(s) => {
                match s.block_off {
                    Some(BlockOff::Refused) => host.log(
                        Level::Warn,
                        format_args!(
                            "{}: the adapter refuses one-transaction reads of 0x3001..0x300f; \
                             using single-register reads",
                            who
                        ),
                    ),
                    Some(BlockOff::Inconsistent) => host.log(
                        Level::Warn,
                        format_args!(
                            "{}: one-transaction reads of 0x3001..0x300f disagree with \
                             single-register reads; using single-register reads",
                            who
                        ),
                    ),
                    None => {}
                }
                if s.rearmed {
                    host.log(Level::Info, format_args!("{}: adapter lost its CEC state, re-armed", who));
                    // The guard against stale readback applies to our own writes too.
                    io.clock.state_written(now);
                    out.busy = true;
                }
                if io.poll_errors != 0 {
                    host.log(
                        Level::Info,
                        format_args!("{}: polling recovered after {} errors", who, io.poll_errors),
                    );
                    io.forget_poll_errors();
                }
                let ev = s.ev;
                if ev.rx_overflow {
                    host.log(Level::Warn, format_args!("{}: received message dropped (overflow)", who));
                }
                if let Some(status) = ev.tx.status() {
                    if io.clock.tx_end() {
                        out.tx = Some(status);
                    }
                }
                out.found = ev.any();
                out.rx = Some(ev);
            }
            Err(e) => {
                // A lone failure is debug: AUX dies at an HPD drop before RM's hotplug event
                // (hardware recheck, B2b), and the next poll recovers or the scan finds the
                // display gone. The second in a row warns, once per run of errors, with what
                // both failed transfers saw (F63: errors at suspend entry).
                match io.poll_errors {
                    0 => {
                        debug(host, format_args!("{}: poll failed ({})", who, e));
                        io.first_poll_error = Some(e);
                    }
                    1 => {
                        if let Some(first) = io.first_poll_error.take() {
                            host.log(
                                Level::Warn,
                                format_args!(
                                    "{}: poll failed twice in a row (first: {}; second: {})",
                                    who, first, e
                                ),
                            );
                        }
                    }
                    _ => {}
                }
                io.poll_errors = io.poll_errors.saturating_add(1);
                out.busy = true;
            }
        }
    }
    if io.clock.tx_expired(now) {
        io.clock.tx_end();
        host.log(Level::Warn, format_args!("{}: no transmit result from the adapter", who));
        out.tx = Some(TX_ERROR);
    }
    out
}

/// An inbound request on the adapter of display `display_id` on GPU index `gpu`, done
/// synchronously on the caller's thread (the daemon's loop). The shell kicks the engine
/// afterwards.
///
/// - `Enable`: control and then the mask (F13, [`tunnel::apply_control`]); a pending transmit
///   becomes `tx_abort`, which the next run reports as failed.
/// - `MonitorAll`: applied only while enabled.
/// - `LogAddrMask`: [`tunnel::set_log_addr_mask`] (broadcast bit kept, F11).
pub(crate) fn adapter_request<R: RmClient, H: Host>(
    s: &Session<R>,
    gpu: usize,
    display_id: u32,
    io: &mut AdapterIo,
    req: Request,
    host: &H,
) -> Result<(), AuxError> {
    // GPU indices come from the engine's scan and the GPU list only grows.
    let Some(g) = s.gpus().get(gpu) else {
        return Err(AuxError::Inval);
    };
    let who = Who { pci: g.pci(), display_id };
    let mut aux = g.aux(display_id, host);
    match req {
        Request::Enable(on) => {
            // `ctl` is the state the framework asked for, recorded before the write and kept when
            // the write fails (an unplugged cable: EIO): the state check ([`tunnel::service`])
            // rewrites it once the adapter can be reached and doesn't match (the re-arm, F61).
            // Polling meanwhile fails, which the run of poll errors reports once.
            io.ctl.enabled = on;
            io.clock.state_written(host.now_ms());
            if !on {
                io.forget_poll_errors();
            }
            let res = tunnel::apply_control(&mut aux, &io.ctl);
            debug(host, format_args!("{}: tunneling {}", who, if on { "on" } else { "off" }));
            if !on && io.clock.tx_end() {
                io.tx_abort = true;
            }
            res
        }
        Request::MonitorAll(on) => {
            io.ctl.snoop = on;
            io.clock.state_written(host.now_ms());
            let res = if io.ctl.enabled { tunnel::apply_control(&mut aux, &io.ctl) } else { Ok(()) };
            debug(host, format_args!("{}: monitor-all {}", who, if on { "on" } else { "off" }));
            res
        }
        Request::LogAddrMask(mask) => {
            io.ctl.mask = mask;
            io.clock.state_written(host.now_ms());
            let res = tunnel::set_log_addr_mask(&mut aux, mask);
            debug(host, format_args!("{}: logical address mask {:#06x}", who, mask));
            res
        }
    }
}

/// The framework's transmit of `msg` (1..=16 bytes) with `attempts` (at least 1 is used) on the
/// adapter of display `display_id` on GPU index `gpu`, as [`adapter_request`]: a pending transmit
/// ends silently (the framework sends one at a time), then [`tunnel::transmit_unless`] with
/// `cancelled`. `Ok(true)`: sent, its result comes from a later run; `Ok(false)`: `cancelled`
/// said so before the `SEND` write, nothing is pending. On an error the shell answers the
/// transmit with [`TX_ERROR`] at once.
pub(crate) fn adapter_transmit<R: RmClient, H: Host>(
    s: &Session<R>,
    gpu: usize,
    display_id: u32,
    io: &mut AdapterIo,
    msg: &[u8],
    attempts: u8,
    cancelled: impl FnOnce() -> bool,
    host: &H,
) -> Result<bool, AuxError> {
    let Some(g) = s.gpus().get(gpu) else {
        return Err(AuxError::Inval);
    };
    let who = Who { pci: g.pci(), display_id };
    debug(host, format_args!("{}: tx {} ({} attempts)", who, Hex(msg), attempts));
    io.clock.tx_end();
    io.tx_abort = false;
    let sent = tunnel::transmit_unless(&mut g.aux(display_id, host), msg, u32::from(attempts.max(1)), cancelled)?;
    if sent {
        io.clock.tx_begin(host.now_ms());
    } else {
        debug(host, format_args!("{}: tx cancelled before SEND", who));
    }
    Ok(sent)
}

/// The adapter's registration is gone (the registry unregistered it, or the daemon stops). With
/// `idle` (its display is still there) and tunnelling enabled, leave
/// the hardware idle as `drm_dp_cec.c` does ([`tunnel::idle`]: control 0, mask broadcast-only,
/// F11); the framework does not disable an unregistered adapter. A pending transmit ends
/// silently: nobody waits for it any more.
pub(crate) fn adapter_release<R: RmClient, K: Clock>(
    s: &Session<R>,
    gpu: usize,
    display_id: u32,
    io: &mut AdapterIo,
    idle: bool,
    clock: &K,
) {
    if idle && io.ctl.enabled {
        if let Some(g) = s.gpus().get(gpu) {
            // Best effort: the display may be going away.
            let _ = tunnel::idle(&mut g.aux(display_id, clock));
        }
    }
    io.clock.tx_end();
    io.tx_abort = false;
}
