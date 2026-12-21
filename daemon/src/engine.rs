// SPDX-License-Identifier: GPL-2.0-or-later

//! The engine, AUX side (design §4.4, §4.5, §5.1): the pump run that scans the GPUs'
//! DisplayPort displays, probes them for CEC tunnelling, hands what it found to the adapter
//! table ([`Registry`]) and polls the adapters registered there, plus the inbound requests of
//! the CEC framework. The daemon runs it.
//!
//! - [`Engine::new`]: the engine for a session's GPUs, logging their events and the pump's mode.
//! - [`Engine::run`]: one pump run (scan, poll, transmit timeout, scheduling).
//! - [`adapter_request`], [`adapter_transmit`], [`adapter_release`]: an inbound CEC request, a
//!   transmit, and the end of an adapter's tunnelling, done synchronously on the caller's
//!   thread.
//! - [`Signals`]: the inputs from the daemon's loop (DP IRQ, hotplug, rescan, system resume).
//! - [`DisplayFacts`]: what the scan knows about a CEC-capable display.
//! - [`AdapterIo`]: one adapter's tunnelling state, in its table entry.
//!
//! The engine reports raw facts; everything about registering a CEC adapter is the table's
//! (`daemon/src/registry.rs`).
//!
//! # Scan (review E2b, E2d)
//!
//! Per GPU that owns its displays and is not left to its driver's own CEC adapters
//! ([`Registry::left_to_driver`], checked first, with no RM call): the connected DP displays
//! (cached, [`crate::scan`]), RM's cached EDID of each, and a DPCD probe only when
//! [`GpuDisplays::needs_probe`] says so. The EDID
//! is not read while [`GpuDisplays::edid_unchanged`] holds (the GPU's hotplug notification works
//! and nothing changed since the display's probe) and either the display has no CEC tunnelling,
//! or the last scan of its GPU reported it and the port still services the adapter it got then
//! (the port has its physical address). A display reported without an adapter (registration
//! pending or failed) has its EDID read. Every CEC-capable display goes to [`Registry::seen`] in
//! every scan, then [`Registry::scan_done`] ends the scan and may ask for an earlier rescan (an
//! unregister deadline). A GPU whose display list can't be read leaves its displays' entries as
//! they were: none is reported or found missing, and their adapters keep being polled. A display
//! the scan no longer reports keeps being serviced while the table keeps its adapter (its
//! unregister delay); its entry goes with that, or at once when it never had an adapter, and its
//! display is probed again should a later scan list it. It is not polled in a run whose scan
//! found it missing: its AUX fails there, and the framework's disable (after the table took the
//! physical address) arrives only after the run. That run, like a disable, ends its run of poll
//! errors without a recovery. With DP IRQ events the timed checks come with the rescans (both
//! every 5 s, from the same start, a hotplug event or a resume), so a missing display is polled
//! by IRQs and by checks a daemon-requested rescan moved apart from the scans.

use core::fmt;
use core::marker::PhantomData;

use crate::aux::AuxError;
use crate::host::{Clock, Host, Level, PciAddr};
use crate::pump::{self, Activity, AdapterClock, Pump, Verdict};
use crate::registry::{Adapter, Registry};
use crate::rm::abi::{Nv0073CtrlSpecificGetEdidV2Params, RmParams};
use crate::rm::gpu::Gpu;
use crate::rm::session::Session;
use crate::rm::RmClient;
use crate::scan::{self, GpuDisplays};
use crate::tunnel::{self, BlockOff, BlockReads, Control, Probe, TX_ERROR};

/// What the scan knows about a CEC-capable display: the facts the adapter table names and
/// registers its adapter from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct DisplayFacts {
    /// The GPU, from the driver's card info (`NV_ESC_CARD_INFO`).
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
    pub(crate) fn new(pci: PciAddr, display_id: u32, p: &Probe) -> Self {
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

    /// A pending transmit ends silently: no run reports its result, a failure included.
    pub(crate) fn end_tx(&mut self) {
        self.clock.tx_end();
        self.tx_abort = false;
    }

    /// The display came back, or the system resumed, at `now`: transmits are spaced for a while
    /// ([`AdapterClock::tx_hold_ms`]).
    pub(crate) fn settle(&mut self, now: u64) {
        self.clock.settle(now);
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

/// What happened since the last run, as the daemon's one loop records it between runs: RM
/// events, holder port deaths and the resume detection.
#[derive(Debug, Default)]
pub(crate) struct Signals {
    /// GPUs (one bit per index) with a DP IRQ the polls have not taken yet.
    irq_gpus: u32,
    /// GPUs (one bit per index) with an RM hotplug event.
    hotplug_gpus: u32,
    rescan: bool,
    resumed: bool,
}

/// The bit of GPU index `gpu`; every bit for an index beyond them (`usize::MAX`: an RM event whose
/// GPU is unknown).
pub(crate) fn gpu_bits(gpu: usize) -> u32 {
    u32::try_from(gpu).ok().and_then(|g| 1u32.checked_shl(g)).unwrap_or(u32::MAX)
}

impl Signals {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// A DP IRQ of GPU index `gpu` at `now`. Returns the time to run the engine by: `now` +
    /// [`pump::IRQ_COALESCE_MS`] (review E4b). It polls every adapter of that GPU: RM's OS events
    /// name the GPU by their handle but no display (F16). `gpu = usize::MAX` (or any index beyond
    /// the GPUs): every adapter of every GPU (an event whose GPU is unknown).
    pub(crate) fn dp_irq(&mut self, gpu: usize, now: u64) -> u64 {
        self.irq_gpus |= gpu_bits(gpu);
        now + pump::IRQ_COALESCE_MS
    }

    /// RM's hotplug notification of GPU index `gpu` (`usize::MAX`: an event whose GPU is unknown,
    /// every GPU): a display was connected or disconnected. The caller runs the engine at once,
    /// which rescans, reads every EDID and probes every display again, polls and checks every
    /// enabled adapter (an adapter that lost its state raises no DP IRQ), and counts the
    /// notification as working for that GPU only ([`GpuDisplays::hotplug`]; the other GPUs
    /// [`GpuDisplays::forget`]).
    pub(crate) fn hotplug(&mut self, gpu: usize) {
        self.hotplug_gpus |= gpu_bits(gpu);
    }

    /// The daemon wants a fresh look at the displays (a holder port died): as
    /// [`Signals::hotplug`], but no RM notification arrived, so it says nothing about whether
    /// those work.
    pub(crate) fn rescan(&mut self) {
        self.rescan = true;
    }

    /// The system resumed from suspend (design §5.2); the caller runs the engine at once, which
    /// rescans, reads every EDID, probes every display again, polls and checks every enabled
    /// adapter.
    pub(crate) fn resume(&mut self) {
        self.resumed = true;
    }
}

/// The engine: pump and scan cache. Generic over the RM client only; the adapter table is a
/// method parameter ([`Engine::run`]).
pub(crate) struct Engine<R: RmClient> {
    pump: Pump,
    /// What the scan knows per GPU index ([`crate::scan`]).
    gpus: Vec<GpuDisplays>,
    /// The scan's EDID buffer (review E2e), about 2 KiB.
    edid: Box<Nv0073CtrlSpecificGetEdidV2Params>,
    _rm: PhantomData<fn() -> R>,
}

/// What one adapter's turn in the run produced.
struct Serviced {
    rx: Option<tunnel::Event>,
    tx: Option<u32>,
    found: bool,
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
    /// The engine for the GPUs of `s`, logged with their events and the pump's mode: the first
    /// run scans, polls and checks. It waits on DP IRQ events while every GPU has them armed,
    /// else polls.
    pub(crate) fn new<H: Host>(s: &Session<R>, host: &H) -> Self {
        let gpus = s.gpus();
        let mut known = Vec::with_capacity(gpus.len());
        for gpu in gpus {
            let (irq, hotplug) = gpu.events_armed();
            let mut g = GpuDisplays::new();
            g.set_hotplug(hotplug);
            known.push(g);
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
        let pump = Pump::new(gpus.iter().all(|g| g.events_armed().0));
        let mode = if pump.irq_mode() {
            "waking on DisplayPort IRQ events"
        } else {
            "polling every 20 ms while tunneling is enabled"
        };
        host.log(Level::Info, format_args!("{} GPU(s) with a display; {}", gpus.len(), mode));
        Engine { pump, gpus: known, edid: Box::new(Nv0073CtrlSpecificGetEdidV2Params::zeroed()), _rm: PhantomData }
    }

    /// One pump run (design §5.1) over the adapter table `reg`. Returns the delay in ms to the
    /// next run, counted from the run's start (review M2): the shell adds it to its clock after
    /// the run.
    pub(crate) fn run<H: Host>(&mut self, s: &Session<R>, reg: &mut Registry, sig: &mut Signals, host: &H) -> u64 {
        let now = host.now_ms();
        let resumed = core::mem::take(&mut sig.resumed);
        let hotplug = core::mem::take(&mut sig.hotplug_gpus);
        let rescan = core::mem::take(&mut sig.rescan);
        if hotplug != 0 || resumed {
            // An adapter that lost its state raises no DP IRQ: check them all at once.
            self.pump.check_now();
        }
        if hotplug != 0 || rescan || resumed {
            self.pump.request_scan();
            for (gi, g) in self.gpus.iter_mut().enumerate() {
                if hotplug & gpu_bits(gi) != 0 {
                    g.hotplug();
                } else {
                    g.forget();
                }
                if resumed {
                    g.resumed();
                }
            }
        }
        if resumed {
            for a in &mut reg.adapters {
                a.io.settle(now);
            }
        }
        let act = activity(&reg.adapters);
        let due = self.pump.begin(now, act, sig.irq_gpus != 0);
        if due.scan {
            self.scan(s, reg, host, now);
        }

        // Only a run that polls consumes the IRQs: until then they stay pending.
        let irqs = if due.poll { core::mem::take(&mut sig.irq_gpus) } else { 0 };
        let mut found = false;
        let Registry { adapters, link, .. } = reg;
        for a in adapters.iter_mut() {
            // Not registered: nothing to service.
            if a.handle.is_none() {
                continue;
            }
            let Some(gpu) = s.gpus().get(a.gpu) else {
                continue;
            };
            let who = Who { pci: gpu.pci(), display_id: a.display_id };
            let signalled = irqs & gpu_bits(a.gpu) != 0;
            // The last scan of its GPU did not report the display (disconnected, or no longer
            // CEC-capable): AUX to it fails, and `pulse8-cec` keeps the adapter enabled
            // (no `CEC_CAP_NEEDS_HPD`), so no poll until a scan reports it again. That scan's run
            // polls it with the state check, which re-arms it.
            let gone = !a.reported;
            if gone {
                a.io.forget_poll_errors();
            }
            let poll = due.poll && (signalled || !due.irq_only) && !gone;
            let out = service(gpu, &mut a.io, who, now, poll, due.check, host);
            found |= out.found;
            if let Some(msg) = out.rx.as_ref().and_then(|ev| ev.rx()) {
                debug(host, format_args!("{}: rx {}", who, Hex(msg)));
                a.received(link, msg);
            }
            if let Some(status) = out.tx {
                debug(host, format_args!("{}: tx result {}", who, status));
                a.tx_done(link, status);
            }
        }
        let Self { pump, .. } = self;
        if due.poll && pump.polled(found) == Verdict::Polling {
            host.log(
                Level::Warn,
                format_args!("DisplayPort IRQ events are not arriving; polling every {} ms", pump::POLL_MS),
            );
        }
        pump.next_wake(now, activity(adapters)) - now
    }

    /// Whether every GPU of `s` that owns its displays is left to its driver's own CEC adapters
    /// ([`Registry::left_to_driver`]): the daemon has nothing left to do. False while no GPU owns
    /// its displays.
    pub(crate) fn all_left_to_driver(&self, s: &Session<R>, reg: &Registry) -> bool {
        let mut owning = s.gpus().iter().enumerate().filter(|(_, g)| g.owns_display()).peekable();
        owning.peek().is_some() && owning.all(|(gi, _)| reg.is_left(gi))
    }

    /// The scan (module documentation, "Scan").
    fn scan<H: Host>(&mut self, s: &Session<R>, reg: &mut Registry, host: &H, now: u64) {
        let mut scanned = 0u32;
        let Self { pump, gpus: known_all, edid: edid_buf, .. } = self;
        for (gi, gpu) in s.gpus().iter().enumerate() {
            if !gpu.owns_display() || reg.left_to_driver(gi, gpu.pci(), host) {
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
            scanned |= gpu_bits(gi);
            let pci = gpu.pci();
            for bit in 0..scan::DISPLAY_BITS {
                let display_id = 1u32 << bit;
                if dp & display_id == 0 {
                    continue;
                }
                let pos = reg.position(gi, display_id);
                // Its EDID is the one of the probe and, when the previous scan reported it and its
                // adapter is still registered, of that report (module documentation). A known
                // display without an entry has no CEC tunnelling.
                let reported = pos.is_some_and(|i| reg.adapters[i].reported && reg.adapters[i].handle.is_some());
                let skip = known.edid_unchanged(display_id) && (pos.is_none() || reported);
                // RM's cache: no AUX, no DDC traffic.
                let edid = (!skip).then(|| gpu.edid(display_id, edid_buf));
                let hash = edid.map(scan::edid_hash).filter(|&h| known.needs_probe(display_id, h));
                let probe = if let Some(hash) = hash {
                    let Ok(p) = tunnel::probe(&mut gpu.aux(display_id, host), false) else {
                        known.unprobed(display_id);
                        continue;
                    };
                    known.probed(display_id, hash);
                    if let Some(i) = pos {
                        reg.adapters[i].probe = p;
                    }
                    p
                } else if let Some(i) = pos {
                    reg.adapters[i].probe
                } else {
                    // A known display without CEC tunnelling.
                    continue;
                };
                if !probe.cec_capable() {
                    continue;
                }
                let facts = DisplayFacts::new(pci, display_id, &probe);
                let Some(i) = pos.or_else(|| reg.insert(gi, facts, probe)) else {
                    // No room: probe it again, so that a later scan retries.
                    known.unprobed(display_id);
                    continue;
                };
                reg.seen(i, facts, edid, host);
            }
        }
        // An entry that goes has its display probed again should a later scan list it, so
        // that it is reported again.
        let forget = |gpu: usize, display_id: u32| {
            if let Some(g) = known_all.get_mut(gpu) {
                g.unprobed(display_id);
            }
        };
        if let Some(t) = reg.scan_done(now, scanned, forget, host) {
            pump.scan_by(t);
        }
    }
}

/// [`Activity`] over the registered adapters.
fn activity(adapters: &[Adapter]) -> Activity {
    let mut act = Activity::default();
    for io in adapters.iter().filter(|a| a.handle.is_some()).map(|a| &a.io) {
        if io.ctl.enabled {
            act.any_enabled = true;
            if let Some(t) = io.clock.tx_poll_from() {
                act.tx_poll_from = Some(act.tx_poll_from.map_or(t, |a| a.min(t)));
            }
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
    let mut out = Serviced { rx: None, tx: None, found: false };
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
                    if io.clock.tx_result(host.now_ms()) {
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
    // GPU indices come from the engine's scan over the session's fixed GPU list.
    let Some(g) = s.gpus().get(gpu) else {
        return Err(AuxError::Inval);
    };
    let who = Who { pci: g.pci(), display_id };
    let mut aux = g.aux(display_id, host);
    adapter_record(io, req);
    // The state check waits for a written state to settle (`pump::STATE_CHECK_MS`).
    io.clock.state_written(host.now_ms());
    match req {
        Request::Enable(on) => {
            let res = tunnel::apply_control(&mut aux, &io.ctl);
            debug(host, format_args!("{}: tunneling {}", who, if on { "on" } else { "off" }));
            res
        }
        Request::MonitorAll(on) => {
            let res = if io.ctl.enabled { tunnel::apply_control(&mut aux, &io.ctl) } else { Ok(()) };
            debug(host, format_args!("{}: monitor-all {}", who, if on { "on" } else { "off" }));
            res
        }
        Request::LogAddrMask(mask) => {
            let res = tunnel::set_log_addr_mask(&mut aux, mask);
            debug(host, format_args!("{}: logical address mask {:#06x}", who, mask));
            res
        }
    }
}

/// The state a request asks for, recorded without AUX: [`adapter_request`] writes it
/// next, and for an adapter whose display is gone nothing is written. `ctl` is kept when the
/// write fails or isn't made: the state check ([`tunnel::service`]) rewrites it once the adapter
/// can be reached and doesn't match (the re-arm). Only a write delays that check, so a display
/// back within `pump::STATE_CHECK_MS` of a recorded request is checked and re-armed at once. A
/// disable ends the run of poll errors, and a pending transmit becomes `tx_abort`.
pub(crate) fn adapter_record(io: &mut AdapterIo, req: Request) {
    match req {
        Request::Enable(on) => {
            io.ctl.enabled = on;
            if !on {
                io.forget_poll_errors();
                if io.clock.tx_end() {
                    io.tx_abort = true;
                }
            }
        }
        Request::MonitorAll(on) => io.ctl.snoop = on,
        Request::LogAddrMask(mask) => io.ctl.mask = mask,
    }
}

/// The framework's transmit of `msg` (1..=16 bytes) with `attempts` (at least 1 is used) on the
/// adapter of display `display_id` on GPU index `gpu`, as [`adapter_request`]: a pending transmit
/// ends silently (the framework sends one at a time), then, after a wait of at most
/// [`pump::BROADCAST_GAP_MS`] ([`AdapterClock::tx_hold_ms`]), [`tunnel::transmit_unless`] with
/// `cancelled`. `Ok(true)`: sent, its result comes from a later run; `Ok(false)`: `cancelled`
/// said so before the `SEND` write, nothing is pending. On an error the shell answers the
/// transmit with [`TX_ERROR`] at once.
#[allow(clippy::too_many_arguments)]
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
    io.end_tx();
    let hold = io.clock.tx_hold_ms(host.now_ms());
    if hold != 0 {
        debug(host, format_args!("{}: tx held {} ms after a broadcast", who, hold));
        host.sleep_us(1000 * hold as u32);
    }
    let sent = tunnel::transmit_unless(&mut g.aux(display_id, host), msg, u32::from(attempts.max(1)), cancelled)?;
    if sent {
        io.clock.tx_begin(host.now_ms(), msg);
    } else {
        debug(host, format_args!("{}: tx cancelled before SEND", who));
    }
    Ok(sent)
}

/// The daemon stops while the adapter is registered: with tunnelling enabled, leave the hardware
/// idle as `drm_dp_cec.c` does when it unregisters an adapter whose display is still there
/// ([`tunnel::idle`]: control 0, mask broadcast-only, F11); nothing disables it for us. A pending
/// transmit ends silently: nobody waits for it any more.
pub(crate) fn adapter_release<R: RmClient, K: Clock>(s: &Session<R>, gpu: usize, display_id: u32, io: &mut AdapterIo, clock: &K) {
    if io.ctl.enabled {
        if let Some(g) = s.gpus().get(gpu) {
            // Best effort: the display may be going away.
            let _ = tunnel::idle(&mut g.aux(display_id, clock));
        }
    }
    io.end_tx();
}
