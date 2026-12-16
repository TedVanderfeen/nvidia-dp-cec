// SPDX-License-Identifier: GPL-2.0-or-later
//! End-to-end runs of the engine (`daemon/src/engine.rs`) against `FakeRm` and `FakePort`
//! (design §3.1): what each scan reports, rescan requests, transmit abort and timeout, the
//! adapters an IRQ polls per GPU, system resume, block-off, poll-error counting, and the end of
//! an adapter's registration. The `registry_*` tests report into the daemon's real display
//! registry instead (`RegistryPort`, as the daemon's `DaemonPort` does), for what `FakePort` does
//! not model: fresh ids per registration and the unregister delay.

use std::alloc::{alloc, handle_alloc_error, Layout};

use crate::fake::{rm, Fake, FakeHost, NACK};
use crate::fake_port::{FakePort, RegistryPort, Report};
use crate::fake_registrar::{connector, registry, Effect, FakeRegistrar};
use crate::fake_rm::{system_ctrl_ids, Call, FakeDisplay, FakeGpu, FakeRm, Op, OR_PROTOCOL_TMDS_A};
use crate::discover::UNREGISTER_DELAY_MS;
use crate::registry::DisplayRegistry;
use crate::aux::AuxError;
use crate::dpcd::*;
use crate::engine::{
    adapter_release, adapter_request, adapter_transmit, AdapterId, CecPort, DisplayFacts, Engine, Request, Signals,
};
use crate::host::{Level, PciAddr};
use crate::pump::{IRQ_CHECK_MS, IRQ_COALESCE_MS, POLL_MS, RESCAN_MS, TX_TIMEOUT_MS};
use crate::rm::abi::{NV0073_CTRL_CMD_DP_AUXCH_CTRL, NV0073_CTRL_CMD_SPECIFIC_GET_EDID_V2};
use crate::rm::session::Session;
use crate::rm::EventKind;
use crate::tunnel::{TX_ERROR, TX_OK};

const TV: u32 = 0x0100;
const TV2: u32 = 0x0200;
const MONITOR: u32 = 0x0400;
const HDMI: u32 = 0x0800;
const BUS: u16 = 0x01;
const PCI: PciAddr = PciAddr { domain: 0, bus: BUS as u32, devfn: 0 };
const TV_EDID: &[u8] = b"\x00\xff\xff\xff\xff\xff\xff\x00tv edid";
const IDENT: &[u8; DP_DEVICE_ID_LEN] = b"\x00\x1c\xf87218\0\0\x10\x01\x02";
/// The state check (and safety poll) interval with DP IRQ events.
const C: u64 = IRQ_CHECK_MS;

/// A DP→HDMI adapter with CEC tunnelling (CH7218-like) and an EDID.
fn cec_display(id: u32) -> FakeDisplay {
    let mut d = FakeDisplay::dp(id);
    d.edid = TV_EDID.to_vec();
    let f = &mut d.dpcd;
    f.set(DP_DPCD_REV, 0x14);
    f.set(DP_DOWNSTREAMPORT_PRESENT, DP_DWN_STRM_PORT_PRESENT);
    f.set(DP_DOWNSTREAM_PORT_0, DP_DS_PORT_TYPE_HDMI);
    f.mem[DP_BRANCH_OUI as usize..][..DP_DEVICE_ID_LEN].copy_from_slice(IDENT);
    f.set(DP_CEC_TUNNELING_CAPABILITY, DP_CEC_TUNNELING_CAPABLE | DP_CEC_SNOOPING_CAPABLE);
    d
}

/// A DisplayPort monitor without CEC tunnelling.
fn monitor(id: u32) -> FakeDisplay {
    let mut d = FakeDisplay::dp(id);
    d.dpcd.set(DP_DPCD_REV, 0x12);
    d
}

/// An HDMI output (TMDS): not a DisplayPort display.
fn hdmi(id: u32) -> FakeDisplay {
    let mut d = cec_display(id);
    d.protocol = OR_PROTOCOL_TMDS_A;
    d
}

/// A `T` built in place by `init` (an `init_at`), as the shells do (design §7.3).
///
/// # Safety
///
/// `init` initialises the whole value at the pointer it gets.
unsafe fn boxed<T>(init: impl FnOnce(*mut T)) -> Box<T> {
    let layout = Layout::new::<T>();
    // SAFETY: `layout` has a non-zero size (the engine is a large struct); `init` writes the
    // fresh allocation (caller), after which `Box` owns a valid, initialised value.
    unsafe {
        let p = alloc(layout).cast::<T>();
        if p.is_null() {
            handle_alloc_error(layout);
        }
        init(p);
        Box::from_raw(p)
    }
}

struct Rig {
    rm: FakeRm,
    s: Box<Session<FakeRm>>,
    e: Box<Engine<FakeRm>>,
    sig: Signals,
    port: FakePort,
    host: FakeHost,
}

impl Rig {
    /// One GPU at bus [`BUS`] with these displays.
    fn new(displays: Vec<FakeDisplay>) -> Self {
        let mut gpu = FakeGpu::new(0xa00, 0, BUS);
        gpu.displays = displays;
        Self::with_rm(FakeRm::new(620, vec![gpu]))
    }

    fn with_rm(rm: FakeRm) -> Self {
        let s = rm.session();
        // SAFETY: `Engine::init_at` initialises the whole value.
        let e = unsafe { boxed(|p| Engine::init_at(p)) };
        Rig { rm, s, e, sig: Signals::new(), port: FakePort::new(), host: FakeHost::new() }
    }

    /// One engine run; the delay to the next.
    fn run(&mut self) -> u64 {
        self.e.run(&self.s, &mut self.sig, &mut self.port, &self.host)
    }

    /// Runs at `now`.
    fn run_at(&mut self, now: u64) -> u64 {
        self.host.set_now(now);
        self.run()
    }

    /// The DPCD of display `id` (of the first GPU).
    fn dpcd<T>(&self, id: u32, f: impl FnOnce(&mut Fake) -> T) -> T {
        self.rm.with(|s| f(&mut s.gpus[0].displays.iter_mut().find(|d| d.id == id).unwrap().dpcd))
    }

    fn id(&self, display_id: u32) -> AdapterId {
        self.port.id_of(PCI, display_id).expect("the display has an adapter")
    }

    fn request(&mut self, display_id: u32, req: Request) -> Result<(), AuxError> {
        let id = self.id(display_id);
        let mut io = self.port.io(id).unwrap();
        adapter_request(&self.s, 0, display_id, &mut io, req, &self.host)
    }

    /// The framework's transmit of `msg` with `attempts` on `display_id`'s adapter, never
    /// cancelled; whether it was sent.
    fn transmit(&mut self, display_id: u32, attempts: u8, msg: &[u8]) -> Result<bool, AuxError> {
        let id = self.id(display_id);
        let mut io = self.port.io(id).unwrap();
        adapter_transmit(&self.s, 0, display_id, &mut io, msg, attempts, || false, &self.host)
    }

    /// Enables tunnelling of `display_id` with logical address 4.
    fn enable(&mut self, display_id: u32) {
        self.request(display_id, Request::Enable(true)).unwrap();
        self.request(display_id, Request::LogAddrMask(1 << 4)).unwrap();
    }

    /// One engine run at `now` reporting into the display registry `reg`, as the daemon's
    /// `DaemonPort` does; the delay to the next.
    fn run_registry(&mut self, reg: &mut DisplayRegistry<FakeRegistrar>, now: u64) -> u64 {
        self.host.set_now(now);
        self.e.run(&self.s, &mut self.sig, &mut RegistryPort { registry: reg }, &self.host)
    }

    /// A CEC framework request on display [`TV`]'s registered adapter `id`.
    fn registry_request(&self, reg: &DisplayRegistry<FakeRegistrar>, id: u32, req: Request) -> Result<(), AuxError> {
        let a = reg.adapter(AdapterId::new(id).unwrap()).expect("adapter registered");
        adapter_request(&self.s, 0, TV, &mut a.io.borrow_mut(), req, &self.host)
    }

    fn take_reports(&mut self) -> Vec<Report> {
        std::mem::take(&mut self.port.reports)
    }

    fn tx_done(&self) -> Vec<u32> {
        self.port.reports.iter().filter_map(|r| matches!(r, Report::TxDone { .. }).then(|| r.clone())).map(|r| match r {
            Report::TxDone { status, .. } => status,
            _ => unreachable!(),
        }).collect()
    }
}

#[test]
fn scan_reports_cec_displays_then_scan_done() {
    let mut r = Rig::new(vec![cec_display(TV), monitor(MONITOR), hdmi(HDMI)]);
    assert_eq!(r.run(), RESCAN_MS);
    let facts = DisplayFacts {
        pci: PCI,
        display_id: TV,
        cec_cap: DP_CEC_TUNNELING_CAPABLE | DP_CEC_SNOOPING_CAPABLE,
        dpcd_rev: 0x14,
        hdmi_branch: true,
        ident: *IDENT,
    };
    let id = AdapterId::new(1);
    assert_eq!(
        r.take_reports(),
        [
            Report::DisplaySeen { now: 0, gpu: 0, facts, edid: Some(TV_EDID.to_vec()), id },
            Report::ScanDone { now: 0, rescan_by: None },
        ]
    );
    // the monitor was probed once: one read of the CEC capability (E2b)
    assert_eq!(r.dpcd(MONITOR, |f| f.reads.clone()), [(DP_CEC_TUNNELING_CAPABILITY, 1)]);
    assert!(r.host.logged(Level::Info, "1 GPU(s) with a display; waking on DisplayPort IRQ events"));

    // every scan reports the display again, without AUX traffic to known displays
    let (tv_calls, mon_calls) = (r.dpcd(TV, |f| f.calls), r.dpcd(MONITOR, |f| f.calls));
    r.run_at(RESCAN_MS);
    assert_eq!(
        r.take_reports(),
        [
            Report::DisplaySeen { now: RESCAN_MS, gpu: 0, facts, edid: None, id },
            Report::ScanDone { now: RESCAN_MS, rescan_by: None },
        ]
    );
    assert_eq!((r.dpcd(TV, |f| f.calls), r.dpcd(MONITOR, |f| f.calls)), (tv_calls, mon_calls));
}

#[test]
fn rescan_request_of_scan_done_is_honoured() {
    let mut r = Rig::new(vec![cec_display(TV)]);
    r.port.waiting.push((PCI, TV));
    r.port.rescan_by = Some(500);
    assert_eq!(r.run(), 500);
    assert!(matches!(r.take_reports()[0], Report::DisplaySeen { id: None, .. }));
    // a run before the requested time does nothing
    r.port.rescan_by = None;
    assert_eq!(r.run_at(200), 300);
    assert!(r.take_reports().is_empty());
    // the waiting display is reported at every scan, then gets its adapter
    r.port.waiting.clear();
    assert_eq!(r.run_at(500), RESCAN_MS);
    assert!(matches!(r.take_reports()[0], Report::DisplaySeen { now: 500, id: Some(_), .. }));
}

#[test]
fn hotplug_rescans_at_once_and_probes_again() {
    let mut r = Rig::new(vec![cec_display(TV)]);
    r.run();
    let reads = r.dpcd(TV, |f| f.reads.len());
    r.sig.hotplug(0);
    r.run_at(10);
    assert_eq!(r.port.seen().len(), 2);
    assert!(matches!(r.take_reports()[..], [_, _, Report::DisplaySeen { now: 10, .. }, Report::ScanDone { now: 10, .. }]));
    assert!(r.dpcd(TV, |f| f.reads.len()) > reads);
}

#[test]
fn received_message_reaches_the_port_after_the_irq() {
    let mut r = Rig::new(vec![cec_display(TV)]);
    r.host.debug = true;
    r.run();
    r.enable(TV);
    r.run_at(10); // the first poll of an enabled adapter
    r.take_reports();
    r.dpcd(TV, |f| {
        f.set(DP_CEC_TUNNELING_IRQ_FLAGS, DP_CEC_RX_MESSAGE_INFO_VALID);
        f.set(DP_CEC_RX_MESSAGE_INFO, DP_CEC_RX_MESSAGE_ENDED | 1);
        f.set(DP_CEC_RX_MESSAGE_BUFFER, 0x04);
        f.set(DP_CEC_RX_MESSAGE_BUFFER + 1, 0x8f);
    });
    // E4b: the run waits for the IRQ's duplicate about 1 ms later (F16), no longer than 2 ms
    let at = r.sig.dp_irq(0, 100);
    assert_eq!(at, 100 + IRQ_COALESCE_MS);
    assert!((101..=102).contains(&at), "{at}");
    r.run_at(at);
    let id = r.id(TV);
    assert_eq!(r.take_reports(), [Report::Received { id, msg: vec![0x04, 0x8f] }]);
    assert_eq!(r.dpcd(TV, |f| f.at(DP_CEC_TUNNELING_IRQ_FLAGS)), 0);
    assert!(r.host.logged(Level::Debug, "GPU 0000:01:00.0 display 0x100: rx 04:8f"));
}

#[test]
fn transmit_result_is_reported_once() {
    let mut r = Rig::new(vec![cec_display(TV)]);
    r.host.debug = true;
    r.run();
    r.enable(TV);
    r.host.set_now(100);
    r.transmit(TV, 0, &[0x40, 0x04]).unwrap();
    assert!(r.host.logged(Level::Debug, "display 0x100: tx 40:04 (0 attempts)"));
    // at least one attempt, buffer then info
    assert_eq!(r.dpcd(TV, |f| f.at(DP_CEC_TX_MESSAGE_INFO)), DP_CEC_TX_MESSAGE_SEND | 1);
    // the first transmit poll comes POLL_MS after the transmit (E3a)
    assert_eq!(r.run_at(100), POLL_MS);
    r.dpcd(TV, |f| f.set(DP_CEC_TUNNELING_IRQ_FLAGS, DP_CEC_TX_MESSAGE_SENT));
    r.run_at(100 + POLL_MS);
    assert_eq!(r.tx_done(), [TX_OK]);
    // no transmit pending any more: a later result is not reported
    r.dpcd(TV, |f| f.set(DP_CEC_TUNNELING_IRQ_FLAGS, DP_CEC_TX_MESSAGE_SENT));
    r.run_at(C);
    assert_eq!(r.tx_done(), [TX_OK]);
}

#[test]
fn transmit_without_result_times_out() {
    let mut r = Rig::new(vec![cec_display(TV)]);
    r.run();
    r.enable(TV);
    r.host.set_now(100);
    r.transmit(TV, 3, &[0x40, 0x04]).unwrap();
    r.run_at(100 + TX_TIMEOUT_MS);
    assert!(r.tx_done().is_empty());
    r.run_at(101 + TX_TIMEOUT_MS);
    assert_eq!(r.tx_done(), [TX_ERROR]);
    assert!(r.host.logged(Level::Warn, "GPU 0000:01:00.0 display 0x100: no transmit result from the adapter"));
}

#[test]
fn disable_with_a_transmit_pending_fails_it_from_the_next_run() {
    let mut r = Rig::new(vec![cec_display(TV)]);
    r.run();
    r.enable(TV);
    r.transmit(TV, 1, &[0x40, 0x04]).unwrap();
    r.request(TV, Request::Enable(false)).unwrap();
    assert!(r.tx_done().is_empty());
    assert_eq!(r.dpcd(TV, |f| f.at(DP_CEC_TUNNELING_CONTROL)), 0);
    r.run_at(1);
    assert_eq!(r.tx_done(), [TX_ERROR]);
    r.run_at(2);
    assert_eq!(r.tx_done(), [TX_ERROR]);
}

#[test]
fn a_new_transmit_ends_the_pending_one_silently() {
    let mut r = Rig::new(vec![cec_display(TV)]);
    r.run();
    r.enable(TV);
    r.transmit(TV, 1, &[0x40, 0x04]).unwrap();
    r.transmit(TV, 1, &[0x40, 0x8f]).unwrap();
    r.dpcd(TV, |f| f.set(DP_CEC_TUNNELING_IRQ_FLAGS, DP_CEC_TX_MESSAGE_SENT));
    r.run_at(POLL_MS);
    assert_eq!(r.tx_done(), [TX_OK]);
}

#[test]
fn a_transmit_cancelled_after_its_buffer_is_never_sent_nor_reported() {
    // The holder's K (or a resume) seen between the TX buffer and the SEND write (R7).
    let mut r = Rig::new(vec![cec_display(TV)]);
    r.run();
    r.enable(TV);
    r.transmit(TV, 1, &[0x40, 0x04]).unwrap();
    let id = r.id(TV);
    let sent = {
        let mut io = r.port.io(id).unwrap();
        adapter_transmit(&r.s, 0, TV, &mut io, &[0x40, 0x8f], 1, || true, &r.host).unwrap()
    };
    assert!(!sent);
    // The new frame is in the buffer, but the SEND write is the first transmit's.
    assert_eq!(r.dpcd(TV, |f| (f.at(DP_CEC_TX_MESSAGE_BUFFER), f.at(DP_CEC_TX_MESSAGE_BUFFER + 1))), (0x40, 0x8f));
    assert_eq!(r.dpcd(TV, |f| f.writes.iter().filter(|w| w.0 == DP_CEC_TX_MESSAGE_INFO).count()), 1);
    // Nothing is pending: neither the first transmit's result nor a timeout is reported.
    r.dpcd(TV, |f| f.set(DP_CEC_TUNNELING_IRQ_FLAGS, DP_CEC_TX_MESSAGE_SENT));
    r.run_at(POLL_MS);
    r.run_at(TX_TIMEOUT_MS + 1);
    assert!(r.tx_done().is_empty());
}

#[test]
fn monitor_all_is_applied_only_while_enabled() {
    let mut r = Rig::new(vec![cec_display(TV)]);
    r.run();
    r.request(TV, Request::MonitorAll(true)).unwrap();
    assert!(r.dpcd(TV, |f| f.writes.is_empty()));
    r.request(TV, Request::Enable(true)).unwrap();
    assert_eq!(r.dpcd(TV, |f| f.at(DP_CEC_TUNNELING_CONTROL)), DP_CEC_TUNNELING_ENABLE | DP_CEC_SNOOPING_ENABLE);
}

#[test]
fn monitor_all_requests_log_at_debug() {
    let mut r = Rig::new(vec![cec_display(TV)]);
    r.host.debug = true;
    r.run();
    r.enable(TV);
    r.request(TV, Request::MonitorAll(true)).unwrap();
    assert!(r.host.logged(Level::Debug, "GPU 0000:01:00.0 display 0x100: monitor-all on"));
    r.request(TV, Request::MonitorAll(false)).unwrap();
    assert!(r.host.logged(Level::Debug, "GPU 0000:01:00.0 display 0x100: monitor-all off"));
}

#[test]
fn an_irq_polls_every_adapter_of_its_gpu() {
    // RM's OS events name the GPU but no display (F16).
    let mut r = Rig::new(vec![cec_display(TV), cec_display(TV2)]);
    r.run();
    r.enable(TV);
    r.enable(TV2);
    r.run_at(10); // timed poll of both
    let (a, b) = (r.dpcd(TV, |f| f.calls), r.dpcd(TV2, |f| f.calls));
    let at = r.sig.dp_irq(0, 200);
    r.run_at(at);
    assert!(r.dpcd(TV, |f| f.calls) > a && r.dpcd(TV2, |f| f.calls) > b);
}

#[test]
fn irq_of_one_gpu_polls_only_its_adapters_and_an_unknown_gpu_polls_all() {
    let mut g0 = FakeGpu::new(0xa00, 0, BUS);
    g0.displays = vec![cec_display(TV)];
    let mut g1 = FakeGpu::new(0xb00, 1, 0x02);
    g1.displays = vec![cec_display(TV)];
    let mut r = Rig::with_rm(FakeRm::new(620, vec![g0, g1]));
    r.run();
    let pci1 = PciAddr { domain: 0, bus: 0x02, devfn: 0 };
    for (gpu, pci) in [(0, PCI), (1, pci1)] {
        let id = r.port.id_of(pci, TV).expect("the display has an adapter");
        let mut io = r.port.io(id).unwrap();
        adapter_request(&r.s, gpu, TV, &mut io, Request::Enable(true), &r.host).unwrap();
    }
    r.run_at(10); // timed poll of both
    let calls = |r: &Rig, gpu: usize| r.rm.with(|s| s.gpus[gpu].displays[0].dpcd.calls);
    let (a, b) = (calls(&r, 0), calls(&r, 1));
    // GPU 1's OS event polls every adapter of GPU 1 only
    let at = r.sig.dp_irq(1, 100);
    r.run_at(at);
    assert_eq!(calls(&r, 0), a);
    assert!(calls(&r, 1) > b);
    // an event whose handle names no GPU polls every adapter of every GPU
    let (a, b) = (calls(&r, 0), calls(&r, 1));
    let at = r.sig.dp_irq(usize::MAX, 200);
    r.run_at(at);
    assert!(calls(&r, 0) > a && calls(&r, 1) > b);
}

#[test]
fn resume_rescans_probes_again_and_polls_at_once() {
    let mut r = Rig::new(vec![cec_display(TV)]);
    r.run();
    r.enable(TV);
    r.run_at(10); // the first poll of an enabled adapter
    r.take_reports();
    let supported = system_ctrl_ids(620).0;
    let lists = |r: &Rig| r.rm.calls().iter().filter(|c| matches!(c, Call::Control { cmd, .. } if *cmd == supported)).count();
    let probes = |r: &Rig| r.dpcd(TV, |f| f.reads.iter().filter(|&&(a, _)| a == DP_CEC_TUNNELING_CAPABILITY).count());
    let (listed, probed) = (lists(&r), probes(&r));
    // A message waits, but nothing is due before the check at C: a run at 1500 does nothing.
    r.dpcd(TV, |f| {
        f.set(DP_CEC_TUNNELING_IRQ_FLAGS, DP_CEC_RX_MESSAGE_INFO_VALID);
        f.set(DP_CEC_RX_MESSAGE_INFO, DP_CEC_RX_MESSAGE_ENDED | 1);
        f.set(DP_CEC_RX_MESSAGE_BUFFER, 0x04);
        f.set(DP_CEC_RX_MESSAGE_BUFFER + 1, 0x36);
    });
    r.run_at(1500);
    assert!(r.take_reports().is_empty());
    // The adapter lost its state during the sleep (its state has been stable for a second).
    r.dpcd(TV, |f| f.set(DP_CEC_TUNNELING_CONTROL, 0));
    // After a resume the next run scans with the caches forgotten (the display list is queried
    // and the display probed again), polls and checks.
    r.sig.resume();
    assert_eq!(r.run_at(1501), C, "the next timed poll and check count from the resume");
    assert!(r.host.logged(Level::Info, "display 0x100: adapter lost its CEC state, re-armed"));
    assert_eq!(r.dpcd(TV, |f| f.at(DP_CEC_TUNNELING_CONTROL)), DP_CEC_TUNNELING_ENABLE);
    let id = r.id(TV);
    assert_eq!(
        r.take_reports(),
        [
            Report::DisplaySeen {
                now: 1501,
                gpu: 0,
                facts: DisplayFacts {
                    pci: PCI,
                    display_id: TV,
                    cec_cap: DP_CEC_TUNNELING_CAPABLE | DP_CEC_SNOOPING_CAPABLE,
                    dpcd_rev: 0x14,
                    hdmi_branch: true,
                    ident: *IDENT,
                },
                edid: Some(TV_EDID.to_vec()),
                id: Some(id),
            },
            Report::ScanDone { now: 1501, rescan_by: None },
            Report::Received { id, msg: vec![0x04, 0x36] },
        ]
    );
    assert!(lists(&r) > listed);
    assert!(probes(&r) > probed);
    // The resume is taken once.
    r.run_at(1502);
    assert!(r.take_reports().is_empty());
}

#[test]
fn without_dp_irq_events_the_engine_polls() {
    let mut gpu = FakeGpu::new(0xa00, 0, BUS);
    gpu.displays = vec![cec_display(TV)];
    let rm = FakeRm::new(620, vec![gpu]);
    rm.with(|s| s.no_events.push((0, EventKind::DpIrq)));
    let mut r = Rig::with_rm(rm);
    r.run();
    assert!(r.host.logged(Level::Info, "DP IRQ events unavailable, hotplug events armed"));
    assert!(r.host.logged(Level::Info, "polling every 20 ms while tunneling is enabled"));
    r.enable(TV);
    assert_eq!(r.run_at(10), POLL_MS);
}

/// Warnings about failed polls.
fn poll_warnings(host: &FakeHost) -> Vec<String> {
    host.logs.borrow().iter().filter(|(l, m)| *l == Level::Warn && m.contains("poll failed")).map(|(_, m)| m.clone()).collect()
}

/// RM's status for AUX to a display that dropped HPD (hardware recheck, B2b).
const RM_AUX_DEAD: u32 = 0xffff;

#[test]
fn a_lone_poll_failure_is_debug_and_the_recovery_counted() {
    let mut r = Rig::new(vec![cec_display(TV)]);
    r.host.debug = true;
    r.run();
    r.enable(TV);
    r.dpcd(TV, |f| f.script(&[rm(RM_AUX_DEAD, 0)]));
    r.run_at(10);
    assert!(r.host.logged(
        Level::Debug,
        "GPU 0000:01:00.0 display 0x100: poll failed (EIO: RM status 0xffff; 1 attempt, 0 RM retry hints, 0.0 ms slept)"
    ));
    r.run_at(10 + C);
    assert!(r.host.logged(Level::Info, "display 0x100: polling recovered after 1 errors"));
    assert_eq!(poll_warnings(&r.host), Vec::<String>::new());
}

/// Messages at any level containing `text`.
fn logs_with(host: &FakeHost, text: &str) -> Vec<String> {
    host.logs.borrow().iter().filter(|(_, m)| m.contains(text)).map(|(_, m)| m.clone()).collect()
}

/// TV's poll fails once at `at` (with a NACK) and recovers a state check later.
fn fail_once_then_recover(r: &mut Rig, at: u64) {
    r.dpcd(TV, |f| f.script(&[NACK; 2]));
    r.run_at(at);
    r.dpcd(TV, |f| f.script.clear());
    r.run_at(at + C);
}

/// After a lone RM_AUX_DEAD failure, the display went and came back, then
/// [`fail_once_then_recover`]: that failure starts a new run of errors, and the gone display's
/// run ended without a warning or a recovery.
fn assert_new_run_after_the_display_went(host: &FakeHost) {
    assert_eq!(poll_warnings(host), Vec::<String>::new());
    assert_eq!(logs_with(host, "0xffff").len(), 1, "the dropped run's diag only at its failure");
    assert!(host.logged(Level::Debug, "display 0x100: poll failed (EIO: reply NACK; 1 attempt"));
    assert_eq!(logs_with(host, "polling recovered"), ["GPU 0000:01:00.0 display 0x100: polling recovered after 1 errors"]);
}

#[test]
fn a_lone_poll_failure_before_the_display_goes_logs_no_warning() {
    let mut r = Rig::new(vec![cec_display(TV)]);
    r.host.debug = true;
    r.run();
    r.enable(TV);
    r.dpcd(TV, |f| f.script(&[rm(RM_AUX_DEAD, 0)]));
    r.run_at(10);
    // RM's hotplug event: the scan finds the display gone, then the framework disables it
    r.rm.with(|s| s.gpus[0].displays[0].connected = false);
    r.sig.hotplug(0);
    r.run_at(300);
    let _ = r.request(TV, Request::Enable(false));
    // back and re-enabled
    r.rm.with(|s| s.gpus[0].displays[0].connected = true);
    r.sig.hotplug(0);
    r.run_at(10 + C);
    r.enable(TV);
    fail_once_then_recover(&mut r, 10 + 2 * C);
    assert_new_run_after_the_display_went(&r.host);
}

#[test]
fn the_scan_dropping_the_display_ends_the_run_of_poll_errors() {
    let mut r = Rig::new(vec![cec_display(TV)]);
    r.host.debug = true;
    r.run();
    r.enable(TV);
    r.dpcd(TV, |f| f.script(&[rm(RM_AUX_DEAD, 0)]));
    r.run_at(10);
    // gone and back within the unregister delay, with tunnelling left enabled
    r.rm.with(|s| s.gpus[0].displays[0].connected = false);
    r.sig.hotplug(0);
    r.run_at(10 + C);
    r.rm.with(|s| s.gpus[0].displays[0].connected = true);
    r.sig.hotplug(0);
    r.run_at(10 + 2 * C);
    assert_eq!(logs_with(&r.host, "polling recovered"), Vec::<String>::new());
    fail_once_then_recover(&mut r, 10 + 3 * C);
    assert_new_run_after_the_display_went(&r.host);
}

#[test]
fn disabling_the_adapter_ends_the_run_of_poll_errors() {
    let mut r = Rig::new(vec![cec_display(TV)]);
    r.host.debug = true;
    r.run();
    r.enable(TV);
    r.dpcd(TV, |f| f.script(&[rm(RM_AUX_DEAD, 0)]));
    r.run_at(10);
    r.request(TV, Request::Enable(false)).unwrap();
    r.enable(TV);
    fail_once_then_recover(&mut r, 10 + C);
    assert_new_run_after_the_display_went(&r.host);
}

#[test]
fn poll_failures_warn_at_the_second_in_a_row_and_the_recovery_counted() {
    let mut r = Rig::new(vec![cec_display(TV)]);
    r.run();
    r.enable(TV);
    // three failed polls: a plain one, then two state checks (block read, single read each)
    r.dpcd(TV, |f| f.script(&[rm(RM_AUX_DEAD, 0), NACK, NACK, NACK, NACK]));
    r.run_at(10);
    assert_eq!(poll_warnings(&r.host), Vec::<String>::new());
    r.run_at(10 + C);
    r.run_at(10 + 2 * C);
    assert_eq!(
        poll_warnings(&r.host),
        [
            "GPU 0000:01:00.0 display 0x100: poll failed twice in a row \
             (first: EIO: RM status 0xffff; 1 attempt, 0 RM retry hints, 0.0 ms slept; \
             second: EIO: reply NACK; 1 attempt, 0 RM retry hints, 0.0 ms slept)"
        ]
    );
    r.run_at(10 + 3 * C);
    assert!(r.host.logged(Level::Info, "display 0x100: polling recovered after 3 errors"));
}

#[test]
fn refused_block_reads_switch_to_single_reads_once() {
    let mut r = Rig::new(vec![cec_display(TV)]);
    r.run();
    r.enable(TV);
    r.run_at(10);
    // two state checks whose block read is refused while single reads work
    for t in [C, 2 * C] {
        r.dpcd(TV, |f| f.script(&[NACK]));
        r.run_at(t);
    }
    let text = "display 0x100: the adapter refuses one-transaction reads of 0x3001..0x300f";
    assert!(r.host.logged(Level::Warn, text));
    r.run_at(3 * C);
    assert_eq!(r.host.logs.borrow().iter().filter(|(_, m)| m.contains(text)).count(), 1);
    assert!(r.dpcd(TV, |f| f.lens.iter().rev().take(4).all(|&n| n <= 2)));
}

#[test]
fn lost_state_is_rearmed_and_logged() {
    let mut r = Rig::new(vec![cec_display(TV)]);
    r.run();
    r.enable(TV);
    r.run_at(10);
    r.dpcd(TV, |f| f.set(DP_CEC_TUNNELING_CONTROL, 0));
    r.run_at(C);
    assert!(r.host.logged(Level::Info, "display 0x100: adapter lost its CEC state, re-armed"));
    assert_eq!(r.dpcd(TV, |f| f.at(DP_CEC_TUNNELING_CONTROL)), DP_CEC_TUNNELING_ENABLE);
}

#[test]
fn release_idles_the_adapter_and_a_new_registration_takes_over() {
    let mut r = Rig::new(vec![cec_display(TV)]);
    r.run();
    r.enable(TV);
    r.transmit(TV, 1, &[0x40, 0x04]).unwrap();
    let old = r.id(TV);
    {
        let mut io = r.port.io(old).unwrap();
        adapter_release(&r.s, 0, TV, &mut io, true, &r.host);
    }
    // control 0, mask broadcast-only (F11)
    assert_eq!(r.dpcd(TV, |f| f.at(DP_CEC_TUNNELING_CONTROL)), 0);
    assert_eq!(r.dpcd(TV, |f| (f.at(DP_CEC_LOGICAL_ADDRESS_MASK), f.at(DP_CEC_LOGICAL_ADDRESS_MASK + 1))), (0, 0x80));
    r.port.remove(old);
    r.run_at(10);
    // the old adapter's transmit ended silently
    assert!(r.tx_done().is_empty());
    // the display is still there: the next scan gets a new adapter for it
    r.take_reports();
    r.run_at(RESCAN_MS);
    let new = r.id(TV);
    assert_ne!(new, old);
    assert!(matches!(r.take_reports()[0], Report::DisplaySeen { id: Some(id), .. } if id == new));
}

#[test]
fn release_without_idle_leaves_the_hardware_alone() {
    let mut r = Rig::new(vec![cec_display(TV)]);
    r.run();
    r.enable(TV);
    let writes = r.dpcd(TV, |f| f.writes.len());
    let id = r.id(TV);
    let mut io = r.port.io(id).unwrap();
    adapter_release(&r.s, 0, TV, &mut io, false, &r.host);
    drop(io);
    assert_eq!(r.dpcd(TV, |f| f.writes.len()), writes);
}

/// The registry's effects since the last call.
fn effects(reg: &mut DisplayRegistry<FakeRegistrar>) -> Vec<Effect> {
    std::mem::take(&mut reg.registrar_mut().effects)
}

#[test]
fn registry_registers_in_the_first_scan_and_unregisters_a_gone_display() {
    let mut r = Rig::new(vec![cec_display(TV)]);
    let mut reg = registry();
    reg.registrar_mut().set_connector(PCI, TV_EDID, Ok(connector(0, "DP-1")));
    assert_eq!(r.run_registry(&mut reg, 0), RESCAN_MS);
    assert!(matches!(&effects(&mut reg)[..], [Effect::Register { gpu: 0, name, .. }] if name == "NVIDIA DP-1"));
    r.registry_request(&reg, 1, Request::Enable(true)).unwrap();

    // Unplugged: the adapter is still serviced during the unregister delay (by a poll between
    // the scans that find it missing: an IRQ's).
    r.rm.with(|s| s.gpus[0].displays[0].connected = false);
    r.sig.hotplug(0);
    let gone = 1_000;
    r.run_registry(&mut reg, gone);
    let calls = r.dpcd(TV, |f| f.calls);
    let at = r.sig.dp_irq(0, gone + 100);
    r.run_registry(&mut reg, at);
    assert!(r.dpcd(TV, |f| f.calls) > calls);
    assert_eq!(effects(&mut reg), []);
    // The first scan after the delay unregisters it, without idle, and the engine stops polling.
    r.sig.hotplug(0);
    let t = gone + UNREGISTER_DELAY_MS + 100;
    r.run_registry(&mut reg, t);
    assert!(matches!(&effects(&mut reg)[..], [Effect::Unregister { serial: 1, idle: false, .. }]));
    let calls = r.dpcd(TV, |f| f.calls);
    for n in 1..=3 {
        let at = r.sig.dp_irq(0, t + n * C - 100);
        r.run_registry(&mut reg, at);
        r.run_registry(&mut reg, t + n * C);
    }
    assert_eq!(r.dpcd(TV, |f| f.calls), calls);

    // Plugged in again: probed again and registered under a fresh id.
    r.rm.with(|s| s.gpus[0].displays[0].connected = true);
    r.sig.hotplug(0);
    r.run_registry(&mut reg, t + 4 * C);
    assert!(r.dpcd(TV, |f| f.calls) > calls);
    assert!(matches!(&effects(&mut reg)[..], [Effect::Register { id, serial: 2, .. }] if id.0.get() == 2));
}

#[test]
fn registry_late_connector_keeps_the_adapter_the_engine_services() {
    // R1: registered without a DRM connector at once, and kept when one shows up later.
    let mut r = Rig::new(vec![cec_display(TV)]);
    let mut reg = registry();
    r.run_registry(&mut reg, 0);
    assert!(matches!(&effects(&mut reg)[..], [Effect::Register { name, .. }] if name == "NVIDIA DP 0x100"));
    r.registry_request(&reg, 1, Request::Enable(true)).unwrap();
    r.registry_request(&reg, 1, Request::LogAddrMask(1 << 4)).unwrap();

    reg.registrar_mut().set_connector(PCI, TV_EDID, Ok(connector(0, "DP-1")));
    r.sig.hotplug(0);
    let t = RESCAN_MS;
    r.run_registry(&mut reg, t);
    assert_eq!(effects(&mut reg), []);

    // What the TV sends reaches the same adapter.
    r.dpcd(TV, |f| {
        f.set(DP_CEC_TUNNELING_IRQ_FLAGS, DP_CEC_RX_MESSAGE_INFO_VALID);
        f.set(DP_CEC_RX_MESSAGE_INFO, DP_CEC_RX_MESSAGE_ENDED | 1);
        f.set(DP_CEC_RX_MESSAGE_BUFFER, 0x04);
        f.set(DP_CEC_RX_MESSAGE_BUFFER + 1, 0x8f);
    });
    let at = r.sig.dp_irq(0, t + 100);
    r.run_registry(&mut reg, at);
    assert_eq!(effects(&mut reg), [Effect::Received { id: AdapterId::new(1).unwrap(), msg: vec![0x04, 0x8f] }]);
}

#[test]
fn a_display_the_scan_finds_missing_is_not_polled_in_that_run() {
    let mut r = Rig::new(vec![cec_display(TV)]);
    r.run();
    r.enable(TV);
    r.run_at(10); // the first poll of an enabled adapter
    r.rm.with(|s| s.gpus[0].displays[0].connected = false);
    r.sig.hotplug(0);
    // The hotplug's run scans, polls and checks at once: the scan's GPU listed its displays
    // without TV, so TV's AUX, which fails while it is gone, is left alone. So does every run
    // whose scan finds it missing; the checks come with the rescans (both every 5 s).
    let calls = r.dpcd(TV, |f| f.calls);
    r.run_at(20);
    r.run_at(20 + C);
    assert_eq!(r.dpcd(TV, |f| f.calls), calls);
    // A poll between the scans services it again while the port keeps the adapter (the
    // framework's disable comes from the registry's side meanwhile).
    let at = r.sig.dp_irq(0, 20 + C + 100);
    r.run_at(at);
    assert!(r.dpcd(TV, |f| f.calls) > calls);
}

#[test]
fn a_failed_scan_of_the_gpu_keeps_polling_its_displays() {
    let mut r = Rig::new(vec![cec_display(TV)]);
    r.run();
    r.enable(TV);
    r.run_at(10);
    // The display list can't be read: TV is not reported, but not known to be gone either.
    r.rm.fail(Op::Control(system_ctrl_ids(620).1), 0x1f);
    r.sig.hotplug(0);
    let calls = r.dpcd(TV, |f| f.calls);
    r.run_at(20);
    assert!(r.dpcd(TV, |f| f.calls) > calls);
}

#[test]
fn disable_failures_on_a_gone_display_are_debug_and_the_rest_warnings() {
    for req in [Request::Enable(false), Request::MonitorAll(false)] {
        assert_eq!(req.failure_level(true), Level::Debug, "{req:?}");
        assert_eq!(req.failure_level(false), Level::Warn, "{req:?} on a connected display");
    }
    for req in [Request::Enable(true), Request::MonitorAll(true), Request::LogAddrMask(0x8010)] {
        assert_eq!(req.failure_level(true), Level::Warn, "{req:?}");
        assert_eq!(req.failure_level(false), Level::Warn, "{req:?}");
    }
}

/// `GET_EDID_V2` calls so far.
fn edid_reads(r: &Rig) -> usize {
    r.rm.controls(NV0073_CTRL_CMD_SPECIFIC_GET_EDID_V2)
}

/// The EDIDs of the `DisplaySeen` reports since the last call.
fn reported_edids(r: &mut Rig) -> Vec<Option<Vec<u8>>> {
    r.take_reports()
        .into_iter()
        .filter_map(|rep| match rep {
            Report::DisplaySeen { edid, .. } => Some(edid),
            _ => None,
        })
        .collect()
}

#[test]
fn with_hotplug_events_unchanged_displays_have_no_edid_read() {
    // A CEC display and a monitor without CEC tunnelling: both EDIDs at the first scan, none at
    // the scans that find nothing changed.
    let mut r = Rig::new(vec![cec_display(TV), monitor(MONITOR)]);
    r.run();
    assert_eq!(edid_reads(&r), 2);
    assert_eq!(reported_edids(&mut r), [Some(TV_EDID.to_vec())]);
    for n in 1..=3 {
        r.run_at(n * RESCAN_MS);
    }
    assert_eq!(edid_reads(&r), 2);
    assert_eq!(reported_edids(&mut r), [None, None, None]);
    // a hotplug event: read again
    r.sig.hotplug(0);
    r.run_at(3 * RESCAN_MS + 10);
    assert_eq!(edid_reads(&r), 4);
    assert_eq!(reported_edids(&mut r), [Some(TV_EDID.to_vec())]);
    // a resume: read again
    r.sig.resume();
    r.run_at(3 * RESCAN_MS + 20);
    assert_eq!(edid_reads(&r), 6);
    assert_eq!(reported_edids(&mut r), [Some(TV_EDID.to_vec())]);
    // a connect change without a hotplug event (the monitor goes): read again
    r.rm.with(|s| s.gpus[0].displays[1].connected = false);
    r.run_at(4 * RESCAN_MS + 20);
    assert_eq!(edid_reads(&r), 7);
    assert_eq!(reported_edids(&mut r), [Some(TV_EDID.to_vec())]);
    r.run_at(5 * RESCAN_MS + 20);
    assert_eq!(edid_reads(&r), 7);
    assert_eq!(reported_edids(&mut r), [None]);
    assert!(!r.host.logged(Level::Warn, "without a hotplug event"));
}

#[test]
fn a_display_without_an_adapter_or_missed_by_a_scan_has_its_edid_read() {
    let mut r = Rig::new(vec![cec_display(TV)]);
    // registration pending: every scan reads the EDID for the port
    r.port.waiting.push((PCI, TV));
    r.run();
    r.run_at(RESCAN_MS);
    assert_eq!(reported_edids(&mut r), [Some(TV_EDID.to_vec()), Some(TV_EDID.to_vec())]);
    // registered: the scan after is the first without a read
    r.port.waiting.clear();
    r.run_at(2 * RESCAN_MS);
    r.run_at(3 * RESCAN_MS);
    assert_eq!(reported_edids(&mut r), [Some(TV_EDID.to_vec()), None]);
    // a scan whose GPU failed reports nothing (the port invalidates the physical address): the
    // next reads the EDID again
    let connect = system_ctrl_ids(620).1;
    r.rm.fail(Op::Control(connect), 0x1f);
    r.run_at(4 * RESCAN_MS);
    r.rm.heal(Op::Control(connect));
    r.run_at(5 * RESCAN_MS);
    assert_eq!(reported_edids(&mut r), [Some(TV_EDID.to_vec())]);
    // the port unregistered the adapter: read for the new registration
    let id = r.id(TV);
    r.port.remove(id);
    r.run_at(6 * RESCAN_MS);
    assert_eq!(reported_edids(&mut r), [Some(TV_EDID.to_vec())]);
}

#[test]
fn without_working_hotplug_events_every_scan_reads_the_edids() {
    let mut gpu = FakeGpu::new(0xa00, 0, BUS);
    gpu.displays = vec![cec_display(TV), monitor(MONITOR)];
    let rm = FakeRm::new(620, vec![gpu]);
    rm.with(|s| s.no_events.push((0, EventKind::Hotplug)));
    let mut r = Rig::with_rm(rm);
    r.run();
    r.run_at(RESCAN_MS);
    assert_eq!(edid_reads(&r), 4);
    assert_eq!(reported_edids(&mut r), [Some(TV_EDID.to_vec()), Some(TV_EDID.to_vec())]);

    // Armed, but two connect changes in a row came without an event: it doesn't work.
    let mut r = Rig::new(vec![cec_display(TV), monitor(MONITOR)]);
    r.run();
    for (n, connected) in [(1, false), (2, true)] {
        r.rm.with(|s| s.gpus[0].displays[1].connected = connected);
        r.run_at(n * RESCAN_MS);
    }
    assert!(r.host.logged(
        Level::Warn,
        "GPU 0000:01:00.0: displays were connected or disconnected without a hotplug event; \
         reading the EDIDs at every scan"
    ));
    r.take_reports();
    let reads = edid_reads(&r);
    r.run_at(3 * RESCAN_MS);
    assert_eq!(edid_reads(&r), reads + 2);
    assert_eq!(reported_edids(&mut r), [Some(TV_EDID.to_vec())]);
}

/// Two connect changes of the monitor (display 1 of `r`'s GPU), each read by a periodic scan,
/// then `after` (a signal) and the run for it 10 ms later.
fn two_connect_changes(r: &mut Rig, after: fn(&mut Signals)) {
    let mut t = RESCAN_MS;
    for connected in [false, true] {
        r.rm.with(|s| s.gpus[0].displays[1].connected = connected);
        assert_eq!(r.run_at(t), RESCAN_MS, "a periodic scan at {t}");
        after(&mut r.sig);
        r.run_at(t + 10);
        t += 10 + RESCAN_MS;
    }
}

const NO_HOTPLUG_EVENT: &str = "without a hotplug event; reading the EDIDs at every scan";

#[test]
fn scans_ahead_of_hotplug_events_keep_them_trusted() {
    // Each change is scanned a few ms before RM's notification arrives.
    let mut r = Rig::new(vec![cec_display(TV), monitor(MONITOR)]);
    r.run();
    two_connect_changes(&mut r, |s| s.hotplug(0));
    assert!(!r.host.logged(Level::Warn, NO_HOTPLUG_EVENT));
    // the next periodic scan reads no EDID
    let reads = edid_reads(&r);
    assert_eq!(r.run_at(3 * RESCAN_MS + 20), RESCAN_MS);
    assert_eq!(edid_reads(&r), reads);
}

#[test]
fn a_rescan_the_daemon_asks_for_is_no_hotplug_event() {
    // A holder port's death: every EDID is read again, as after a hotplug event.
    let mut r = Rig::new(vec![cec_display(TV), monitor(MONITOR)]);
    r.run();
    r.sig.rescan();
    r.run_at(10);
    assert_eq!(edid_reads(&r), 4);
    // but it doesn't vouch for the hotplug events: connect changes it follows are misses
    let mut r = Rig::new(vec![cec_display(TV), monitor(MONITOR)]);
    r.run();
    two_connect_changes(&mut r, Signals::rescan);
    assert!(r.host.logged(Level::Warn, NO_HOTPLUG_EVENT));
}

/// Two GPUs, each with a CEC display, GPU 1 with a monitor too.
fn two_gpus() -> Rig {
    let mut g0 = FakeGpu::new(0xa00, 0, BUS);
    g0.displays = vec![cec_display(TV)];
    let mut g1 = FakeGpu::new(0xb00, 1, 0x02);
    g1.displays = vec![cec_display(TV), monitor(MONITOR)];
    Rig::with_rm(FakeRm::new(620, vec![g0, g1]))
}

#[test]
fn one_gpus_hotplug_events_dont_vouch_for_another_gpus() {
    // GPU 1's monitor changes twice, each read by a periodic scan, and only GPU 0's hotplug
    // events arrive (each a few ms after the scan): GPU 1's events don't work.
    let mut r = two_gpus();
    r.run();
    let mut t = RESCAN_MS;
    for connected in [false, true] {
        r.rm.with(|s| s.gpus[1].displays[1].connected = connected);
        assert_eq!(r.run_at(t), RESCAN_MS, "a periodic scan at {t}");
        r.sig.hotplug(0);
        r.run_at(t + 10);
        t += 10 + RESCAN_MS;
    }
    assert!(r.host.logged(
        Level::Warn,
        "GPU 0000:02:00.0: displays were connected or disconnected without a hotplug event"
    ));
    assert!(!r.host.logged(Level::Warn, "GPU 0000:01:00.0: displays were"));
    // the next periodic scan reads GPU 1's EDIDs (TV and monitor) and not GPU 0's
    let reads = edid_reads(&r);
    r.run_at(t);
    assert_eq!(edid_reads(&r), reads + 2);
}

#[test]
fn a_hotplug_event_of_an_unknown_gpu_counts_for_every_gpu() {
    let mut r = two_gpus();
    r.run();
    let reads = edid_reads(&r);
    r.sig.hotplug(usize::MAX);
    r.run_at(10);
    assert_eq!(edid_reads(&r), reads + 3);
    // as a notification on both: a connect change it follows is no miss, on either GPU
    let mut t = RESCAN_MS;
    for connected in [false, true] {
        r.rm.with(|s| s.gpus[1].displays[1].connected = connected);
        r.run_at(t);
        r.sig.hotplug(usize::MAX);
        r.run_at(t + 10);
        t += 10 + RESCAN_MS;
    }
    assert!(!r.host.logged(Level::Warn, NO_HOTPLUG_EVENT));
}

/// Runs the engine from `from` as the daemon's loop does, at each time it asks for, through
/// `to`; returns the time of the next run.
fn run_through(r: &mut Rig, from: u64, to: u64) -> u64 {
    let mut t = from;
    while t <= to {
        t += r.run_at(t);
    }
    t
}

/// RM calls (AUX, connect state, EDID) since the last `clear_calls`; asserts there were no
/// others.
fn rm_calls(r: &Rig) -> (usize, usize, usize) {
    let calls = (
        r.rm.controls(NV0073_CTRL_CMD_DP_AUXCH_CTRL),
        r.rm.controls(system_ctrl_ids(620).1),
        r.rm.controls(NV0073_CTRL_CMD_SPECIFIC_GET_EDID_V2),
    );
    assert_eq!(r.rm.calls().len(), calls.0 + calls.1 + calls.2, "{:?}", r.rm.calls());
    calls
}

#[test]
fn ten_idle_minutes_cost_24_rm_calls_per_minute() {
    // F100's rig: one enabled CEC display, DP IRQ and hotplug events armed, nothing happening.
    // The first minute (start-up: the first scan's EDID reads and probes, the first poll) is
    // left out.
    let mut r = Rig::new(vec![cec_display(TV)]);
    r.run();
    r.enable(TV);
    let t = run_through(&mut r, 1, 60_000);
    r.rm.clear_calls();
    run_through(&mut r, t, t + 600_000 - 1);
    let (aux, connect, edid) = rm_calls(&r);
    println!("10 idle minutes: AUX {aux}, connect state {connect}, EDID {edid}: {} per minute", (aux + connect + edid) / 10);
    // a state check every IRQ_CHECK_MS, a scan every RESCAN_MS, no EDID
    assert_eq!((aux, connect, edid), (120, 120, 0));
    assert_eq!(C, RESCAN_MS);
}

#[test]
fn checks_stay_five_seconds_apart_and_a_hotplug_event_checks_at_once() {
    let mut r = Rig::new(vec![cec_display(TV)]);
    r.run();
    r.enable(TV);
    // a check due at `t`
    let t = run_through(&mut r, 1, 3 * C);
    // it fails: the next check is C later all the same
    r.dpcd(TV, |f| f.script(&[NACK; 2]));
    assert_eq!(r.run_at(t), C);
    r.dpcd(TV, |f| f.script.clear());
    // an IRQ (a frame): polled at once; the check stays at its time
    let at = r.sig.dp_irq(0, t + 100);
    r.dpcd(TV, |f| {
        f.set(DP_CEC_TUNNELING_IRQ_FLAGS, DP_CEC_RX_MESSAGE_INFO_VALID);
        f.set(DP_CEC_RX_MESSAGE_INFO, DP_CEC_RX_MESSAGE_ENDED | 1);
        f.set(DP_CEC_RX_MESSAGE_BUFFER, 0x04);
        f.set(DP_CEC_RX_MESSAGE_BUFFER + 1, 0x8f);
    });
    assert_eq!(r.run_at(at), t + C - at);
    assert!(matches!(r.take_reports().last(), Some(Report::Received { .. })));
    // The adapter lost its state, which raises no DP IRQ: RM's hotplug event (an HPD bounce)
    // has it re-armed at once.
    r.dpcd(TV, |f| f.set(DP_CEC_TUNNELING_CONTROL, 0));
    r.sig.hotplug(0);
    assert_eq!(r.run_at(t + 200), C);
    assert!(r.host.logged(Level::Info, "display 0x100: adapter lost its CEC state, re-armed"));
    assert_eq!(r.dpcd(TV, |f| f.at(DP_CEC_TUNNELING_CONTROL)), DP_CEC_TUNNELING_ENABLE);
}

#[test]
fn a_gone_display_is_serviced_until_its_adapter_goes() {
    let mut r = Rig::new(vec![cec_display(TV)]);
    r.run();
    r.enable(TV);
    r.take_reports();
    r.rm.with(|s| s.gpus[0].displays[0].connected = false);
    r.sig.hotplug(0);
    r.run_at(10);
    assert_eq!(r.take_reports(), [Report::ScanDone { now: 10, rescan_by: None }]);
    // still serviced while the module keeps the adapter (its unregister delay), by the polls
    // between the scans that find it missing
    let calls = r.dpcd(TV, |f| f.calls);
    let at = r.sig.dp_irq(0, 100);
    r.run_at(at);
    assert!(r.dpcd(TV, |f| f.calls) > calls);
    // the module unregistered it: no more polls
    let id = r.id(TV);
    r.port.remove(id);
    r.run_at(10 + C);
    let calls = r.dpcd(TV, |f| f.calls);
    let at = r.sig.dp_irq(0, 10 + C + 100);
    r.run_at(at);
    r.run_at(10 + 2 * C);
    assert_eq!(r.dpcd(TV, |f| f.calls), calls);
    // plugged in again: probed and reported again
    r.take_reports();
    r.rm.with(|s| s.gpus[0].displays[0].connected = true);
    r.sig.hotplug(0);
    r.run_at(10 + 3 * C);
    assert!(r.dpcd(TV, |f| f.calls) > calls);
    assert!(matches!(r.take_reports()[0], Report::DisplaySeen { id: Some(_), .. }));
}
