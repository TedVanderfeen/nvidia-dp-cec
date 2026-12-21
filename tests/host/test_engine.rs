// SPDX-License-Identifier: GPL-2.0-or-later
//! End-to-end runs of the engine (`daemon/src/engine.rs`) against `FakeRm` and the daemon's real
//! adapter table (`daemon/src/registry.rs`), whose holder link ends in a `FakeHolder` (design
//! §3.1): what each scan registers and reads, the unregister deadline, what reaches the holder
//! (received frames, transmit results), the holder's `E`, `M`, `X`, `K` and `D`, transmit
//! abort and timeout, the adapters an IRQ polls per GPU, system resume, block-off, poll-error
//! counting, and the end of an adapter's tunnelling.

use crate::aux::AuxError;
use crate::discover::UNREGISTER_DELAY_MS;
use crate::dpcd::*;
use crate::engine::{adapter_release, adapter_request, adapter_transmit, Engine, Request, Signals};
use crate::fake::{hdmi_edid, rm, Fake, FakeHost, NACK};
use crate::fake_drm::DrmTree;
use crate::fake_holder::{link, sent, FakeHolder};
use crate::fake_rm::{system_ctrl_ids, Call, FakeDisplay, FakeGpu, FakeRm, Op, OR_PROTOCOL_TMDS_A};
use crate::holder_proto::{Msg, TxStatus};
use crate::host::Level;
use crate::pump::{
    tx_first_poll_ms, BROADCAST_GAP_MS, IRQ_CHECK_MS, IRQ_COALESCE_MS, POLL_MS, RESCAN_MS, SETTLE_MS, TX_TIMEOUT_MS,
};
use crate::registry::Registry;
use crate::rm::abi::{NV0073_CTRL_CMD_DP_AUXCH_CTRL, NV0073_CTRL_CMD_SPECIFIC_GET_EDID_V2};
use crate::rm::session::Session;
use crate::rm::EventKind;
use crate::sys;

const TV: u32 = 0x0100;
const TV2: u32 = 0x0200;
const MONITOR: u32 = 0x0400;
const HDMI: u32 = 0x0800;
const BUS: u8 = 0x01;
const KEY: &str = "0000:01:00.0/0x00000100";
/// The physical address in the TV's EDID.
const PA: u16 = 0x1000;
const INVALID: u16 = 0xffff;
const IDENT: &[u8; DP_DEVICE_ID_LEN] = b"\x00\x1c\xf87218\0\0\x10\x01\x02";
/// The state check (and safety poll) interval with DP IRQ events.
const C: u64 = IRQ_CHECK_MS;
/// The first poll of a two-byte transmit such as [`x`], after its start.
const TX_POLL: u64 = tx_first_poll_ms(2);

/// A DP→HDMI adapter with CEC tunnelling (CH7218-like) and an EDID with physical address
/// [`PA`].
fn cec_display(id: u32) -> FakeDisplay {
    let mut d = FakeDisplay::dp(id);
    d.edid = hdmi_edid(PA);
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

/// A received frame from the TV in the DPCD's RX buffer, flagged.
fn rx_frame(f: &mut Fake, msg: [u8; 2]) {
    f.set(DP_CEC_TUNNELING_IRQ_FLAGS, DP_CEC_RX_MESSAGE_INFO_VALID);
    f.set(DP_CEC_RX_MESSAGE_INFO, DP_CEC_RX_MESSAGE_ENDED | 1);
    f.set(DP_CEC_RX_MESSAGE_BUFFER, msg[0]);
    f.set(DP_CEC_RX_MESSAGE_BUFFER + 1, msg[1]);
}

/// The holder's transmit `seq` of `40:04`.
fn x(seq: u8) -> Msg<'static> {
    Msg::Transmit { seq, bcast: false, frame: &[0x40, 0x04] }
}

/// The daemon's result `status` for transmit `seq` on port `port`.
fn t(port: u8, seq: u8, status: TxStatus) -> (u8, String) {
    sent(port, Msg::TxResult { seq, status })
}

struct Rig {
    rm: FakeRm,
    s: Session<FakeRm>,
    e: Engine<FakeRm>,
    sig: Signals,
    reg: Registry,
    holder: FakeHolder,
    drm: DrmTree,
    host: FakeHost,
}

impl Rig {
    /// One GPU at bus [`BUS`] with these displays.
    fn new(displays: Vec<FakeDisplay>) -> Self {
        Self::with_delay(displays, Some(UNREGISTER_DELAY_MS))
    }

    /// As [`Rig::new`], with an unregister delay of `delay` ms.
    fn with_delay(displays: Vec<FakeDisplay>, delay: Option<u64>) -> Self {
        let mut gpu = FakeGpu::new(0xa00, 0, BUS);
        gpu.displays = displays;
        Self::with(FakeRm::new(620, vec![gpu]), delay)
    }

    fn with_rm(rm: FakeRm) -> Self {
        Self::with(rm, Some(UNREGISTER_DELAY_MS))
    }

    /// Over `rm`, with an empty DRM tree (the adapters are named after their display ids).
    fn with(rm: FakeRm, delay: Option<u64>) -> Self {
        let host = FakeHost::new();
        let s = rm.session(&host);
        let e = Engine::new(&s, &host);
        let (l, holder) = link();
        let drm = DrmTree::new();
        let reg = Registry::new(l, delay, drm.root().to_path_buf(), drm.cec_root());
        Rig { rm, s, e, sig: Signals::new(), reg, holder, drm, host }
    }

    /// One engine run; the delay to the next.
    fn run(&mut self) -> u64 {
        self.e.run(&self.s, &mut self.reg, &mut self.sig, &self.host)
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

    /// The table entry of display `display_id` on GPU index `gpu`.
    fn pos(&self, gpu: usize, display_id: u32) -> usize {
        self.reg.position(gpu, display_id).expect("the display has an entry")
    }

    /// The holder's handle of display `display_id` (of the first GPU).
    fn handle(&self, display_id: u32) -> u8 {
        self.reg.adapters[self.pos(0, display_id)].handle.expect("the display is registered")
    }

    /// A CEC framework request on display `display_id`'s adapter (of the first GPU).
    fn request(&mut self, display_id: u32, req: Request) -> Result<(), AuxError> {
        let i = self.pos(0, display_id);
        adapter_request(&self.s, 0, display_id, &mut self.reg.adapters[i].io, req, &self.host)
    }

    /// A transmit of `msg` with `attempts` on `display_id`'s adapter, never cancelled; whether it
    /// was sent.
    fn transmit(&mut self, display_id: u32, attempts: u8, msg: &[u8]) -> Result<bool, AuxError> {
        let i = self.pos(0, display_id);
        adapter_transmit(&self.s, 0, display_id, &mut self.reg.adapters[i].io, msg, attempts, || false, &self.host)
    }

    /// Enables tunnelling of `display_id` with logical address 4.
    fn enable(&mut self, display_id: u32) {
        self.request(display_id, Request::Enable(true)).unwrap();
        self.request(display_id, Request::LogAddrMask(1 << 4)).unwrap();
    }

    /// What the daemon sent the holder since the last call.
    fn got(&mut self) -> Vec<(u8, String)> {
        self.holder.flushed(&mut self.reg.link)
    }

    /// The daemon reads and handles what the holder sent, with `run --snoop` or not.
    fn deliver(&mut self, snoop: bool) {
        assert!(self.reg.link.read().unwrap());
        self.reg.holder_events(&self.s, &mut self.sig, snoop, sys::boot_offset_ms(), &self.host);
    }

    /// The holder sends `msg` for `port`, which the daemon handles.
    fn holder_sends(&mut self, port: u8, msg: Msg<'_>) {
        self.holder.send(port, msg);
        self.deliver(false);
    }
}

/// `GET_EDID_V2` calls so far.
fn edid_reads(r: &Rig) -> usize {
    r.rm.controls(NV0073_CTRL_CMD_SPECIFIC_GET_EDID_V2)
}

/// `GET_CONNECT_STATE` calls (the scans' display lists) so far.
fn connect_reads(r: &Rig) -> usize {
    r.rm.controls(system_ctrl_ids(620).1)
}

#[test]
fn scan_registers_the_cec_displays_only() {
    let mut r = Rig::new(vec![cec_display(TV), monitor(MONITOR), hdmi(HDMI)]);
    assert_eq!(r.run(), RESCAN_MS);
    assert_eq!(r.got(), [sent(1, Msg::Open { key: KEY }), sent(1, Msg::PhysAddr { pa: PA })]);
    assert!(r.host.logged(
        Level::Info,
        "NVIDIA DP 0x100: DP-HDMI branch OUI 001cf8 id \"7218\" hw 0x10 fw 0x1.0x2, DPCD rev 0x14, CEC caps 0x3"
    ));
    assert_eq!(r.reg.adapters.len(), 1);
    assert_eq!((r.reg.adapters[0].gpu, r.reg.adapters[0].display_id), (0, TV));
    // the monitor was probed once: one read of the CEC capability (E2b)
    assert_eq!(r.dpcd(MONITOR, |f| f.reads.clone()), [(DP_CEC_TUNNELING_CAPABILITY, 1)]);
    // the EDIDs of the DisplayPort displays
    assert_eq!(edid_reads(&r), 2);
    assert!(r.host.logged(Level::Info, "1 GPU(s) with a display; waking on DisplayPort IRQ events"));

    // every scan sees the display again, without AUX traffic to known displays, EDID reads or
    // messages
    let (tv_calls, mon_calls) = (r.dpcd(TV, |f| f.calls), r.dpcd(MONITOR, |f| f.calls));
    assert_eq!(r.run_at(RESCAN_MS), RESCAN_MS);
    assert_eq!((r.dpcd(TV, |f| f.calls), r.dpcd(MONITOR, |f| f.calls)), (tv_calls, mon_calls));
    assert_eq!(edid_reads(&r), 2);
    assert_eq!(r.got(), []);
    assert!(r.reg.adapters[0].reported);
}

#[test]
fn an_unregister_deadline_brings_the_next_scan_forward() {
    let mut r = Rig::with_delay(vec![cec_display(TV)], Some(1_000));
    r.run();
    r.got();
    r.rm.with(|s| s.gpus[0].displays[0].connected = false);
    r.sig.hotplug(0);
    assert_eq!(r.run_at(10), 1_000, "a scan at the deadline, 1010");
    assert_eq!(r.got(), [sent(1, Msg::PhysAddr { pa: INVALID })]);
    // a run before then scans nothing
    let lists = connect_reads(&r);
    assert_eq!(r.run_at(500), 510);
    assert_eq!(connect_reads(&r), lists);
    // the scan at the deadline unregisters the display
    assert_eq!(r.run_at(1_010), RESCAN_MS);
    assert_eq!(connect_reads(&r), lists + 1);
    assert_eq!(r.got(), [sent(1, Msg::Close)]);
    assert!(r.reg.adapters.is_empty());
}

#[test]
fn hotplug_rescans_at_once_and_probes_again() {
    let mut r = Rig::new(vec![cec_display(TV)]);
    r.run();
    r.got();
    let (reads, edids) = (r.dpcd(TV, |f| f.reads.len()), edid_reads(&r));
    r.sig.hotplug(0);
    r.run_at(10);
    assert_eq!(edid_reads(&r), edids + 1);
    assert!(r.dpcd(TV, |f| f.reads.len()) > reads);
    // the same adapter, the same physical address
    assert_eq!(r.got(), []);
    assert_eq!(r.handle(TV), 1);
}

#[test]
fn received_message_reaches_the_holder_after_the_irq() {
    let mut r = Rig::new(vec![cec_display(TV)]);
    r.host.debug = true;
    r.run();
    r.enable(TV);
    r.run_at(10); // the first poll of an enabled adapter
    r.got();
    r.dpcd(TV, |f| rx_frame(f, [0x04, 0x8f]));
    // E4b: the run waits for the IRQ's duplicate about 1 ms later (F16), no longer than 2 ms
    let at = r.sig.dp_irq(0, 100);
    assert_eq!(at, 100 + IRQ_COALESCE_MS);
    assert!((101..=102).contains(&at), "{at}");
    r.run_at(at);
    assert_eq!(r.got(), [sent(1, Msg::Rx { frame: &[0x04, 0x8f] })]);
    assert_eq!(r.dpcd(TV, |f| f.at(DP_CEC_TUNNELING_IRQ_FLAGS)), 0);
    assert!(r.host.logged(Level::Debug, "GPU 0000:01:00.0 display 0x100: rx 04:8f"));
}

#[test]
fn a_transmit_of_0_attempts_makes_one_and_owes_the_holder_nothing() {
    let mut r = Rig::new(vec![cec_display(TV)]);
    r.host.debug = true;
    r.run();
    r.enable(TV);
    r.got();
    r.host.set_now(100);
    assert!(r.transmit(TV, 0, &[0x40, 0x04]).unwrap());
    assert!(r.host.logged(Level::Debug, "display 0x100: tx 40:04 (0 attempts)"));
    // at least one attempt, buffer then info
    assert_eq!(r.dpcd(TV, |f| f.at(DP_CEC_TX_MESSAGE_INFO)), DP_CEC_TX_MESSAGE_SEND | 1);
    // the first transmit poll comes when the frame should be done (E3a)
    assert_eq!(r.run_at(100), TX_POLL);
    r.dpcd(TV, |f| f.set(DP_CEC_TUNNELING_IRQ_FLAGS, DP_CEC_TX_MESSAGE_SENT));
    r.run_at(100 + TX_POLL);
    // not the holder's transmit: no result goes to it
    assert_eq!(r.got(), []);
    assert!(r.host.logged(Level::Debug, "display 0x100: tx result 0"));
}

#[test]
fn the_holders_transmit_goes_out_once_and_its_result_back_once() {
    let mut r = Rig::new(vec![cec_display(TV)]);
    r.run();
    r.enable(TV);
    r.got();
    r.host.set_now(100);
    r.holder_sends(1, x(5));
    // one attempt: drivers/media/cec retries
    assert_eq!(r.dpcd(TV, |f| (f.at(DP_CEC_TX_MESSAGE_BUFFER), f.at(DP_CEC_TX_MESSAGE_BUFFER + 1))), (0x40, 0x04));
    assert_eq!(r.dpcd(TV, |f| f.at(DP_CEC_TX_MESSAGE_INFO)), DP_CEC_TX_MESSAGE_SEND | 1);
    assert_eq!(r.run_at(100), TX_POLL);
    assert_eq!(r.got(), []);
    r.dpcd(TV, |f| f.set(DP_CEC_TUNNELING_IRQ_FLAGS, DP_CEC_TX_MESSAGE_SENT));
    r.run_at(100 + TX_POLL);
    assert_eq!(r.got(), [t(1, 5, TxStatus::Ok)]);
    // no transmit pending any more: a later result is not reported
    r.dpcd(TV, |f| f.set(DP_CEC_TUNNELING_IRQ_FLAGS, DP_CEC_TX_MESSAGE_SENT));
    r.run_at(C);
    assert_eq!(r.got(), []);
}

/// Sends a broadcast at `now` and has its result read then, takes the holder's next transmit and
/// returns how long that one waited, in ms.
fn wait_after_a_broadcast(r: &mut Rig, now: u64) -> u64 {
    r.host.set_now(now);
    r.holder_sends(1, Msg::Transmit { seq: 1, bcast: true, frame: &[0x4f, 0x85] });
    r.dpcd(TV, |f| f.set(DP_CEC_TUNNELING_IRQ_FLAGS, DP_CEC_TX_MESSAGE_SENT));
    r.sig.dp_irq(0, now);
    r.run();
    assert_eq!(r.got(), [t(1, 1, TxStatus::Ok)]);
    let slept = r.host.slept_us.get();
    r.holder_sends(1, x(2));
    assert_eq!(r.dpcd(TV, |f| f.at(DP_CEC_TX_MESSAGE_INFO)), DP_CEC_TX_MESSAGE_SEND | 1, "sent, held or not");
    r.dpcd(TV, |f| f.set(DP_CEC_TUNNELING_IRQ_FLAGS, DP_CEC_TX_MESSAGE_SENT));
    r.sig.dp_irq(0, now);
    r.run();
    assert_eq!(r.got(), [t(1, 2, TxStatus::Ok)]);
    (r.host.slept_us.get() - slept) / 1000
}

#[test]
fn transmits_are_spaced_after_a_broadcast_once_the_display_returns_or_the_system_resumes() {
    let mut r = Rig::new(vec![cec_display(TV)]);
    r.run();
    r.enable(TV);
    r.got();
    assert_eq!(wait_after_a_broadcast(&mut r, 20_000), 0, "settled");
    // The display goes and comes back.
    for (now, connected) in [(20_100, false), (20_800, true)] {
        r.rm.with(|s| s.gpus[0].displays[0].connected = connected);
        r.sig.hotplug(0);
        r.run_at(now);
    }
    r.got();
    assert_eq!(wait_after_a_broadcast(&mut r, 21_900), BROADCAST_GAP_MS);
    // Rescans that keep reporting it don't extend the time.
    r.sig.hotplug(0);
    r.run_at(23_000);
    assert_eq!(wait_after_a_broadcast(&mut r, 20_800 + SETTLE_MS), 0, "settled again");
    // A resume, with the display there all along.
    r.sig.resume();
    r.run_at(40_000);
    assert_eq!(wait_after_a_broadcast(&mut r, 41_100), BROADCAST_GAP_MS);
}

#[test]
fn a_held_transmit_the_holder_cancels_is_never_sent() {
    let mut r = Rig::new(vec![cec_display(TV)]);
    r.run();
    r.enable(TV);
    r.got();
    r.holder_sends(1, Msg::Transmit { seq: 1, bcast: true, frame: &[0x4f, 0x85] });
    r.dpcd(TV, |f| f.set(DP_CEC_TUNNELING_IRQ_FLAGS, DP_CEC_TX_MESSAGE_SENT));
    r.sig.dp_irq(0, 0);
    r.run();
    r.got();
    let i = r.pos(0, TV);
    let slept = r.host.slept_us.get();
    // `cancelled` is asked after the wait.
    let waited = || r.host.slept_us.get() > slept;
    let sent = adapter_transmit(&r.s, 0, TV, &mut r.reg.adapters[i].io, &[0x40, 0x8f], 1, waited, &r.host).unwrap();
    assert!(!sent);
    assert_eq!(r.dpcd(TV, |f| f.writes.iter().filter(|w| w.0 == DP_CEC_TX_MESSAGE_INFO).count()), 1);
}

#[test]
fn transmit_results_reach_the_holder_as_its_statuses() {
    let mut r = Rig::new(vec![cec_display(TV)]);
    r.run();
    r.enable(TV);
    r.got();
    let cases = [
        (DP_CEC_TX_MESSAGE_SENT, TxStatus::Ok),
        (DP_CEC_TX_ADDRESS_NACK_ERROR, TxStatus::Nack),
        (DP_CEC_TX_DATA_NACK_ERROR, TxStatus::Nack),
        (DP_CEC_TX_LINE_ERROR, TxStatus::Error),
    ];
    let mut now = 100;
    for (seq, (flags, status)) in (1..).zip(cases) {
        r.host.set_now(now);
        r.holder_sends(1, x(seq));
        r.dpcd(TV, |f| f.set(DP_CEC_TUNNELING_IRQ_FLAGS, flags));
        r.run_at(now + TX_POLL);
        assert_eq!(r.got(), [t(1, seq, status)], "flags {flags:#x}");
        now += 1_000;
    }
}

#[test]
fn transmit_without_result_times_out() {
    let mut r = Rig::new(vec![cec_display(TV)]);
    r.run();
    r.enable(TV);
    r.got();
    r.host.set_now(100);
    r.holder_sends(1, x(3));
    r.run_at(100 + TX_TIMEOUT_MS);
    assert_eq!(r.got(), []);
    r.run_at(101 + TX_TIMEOUT_MS);
    assert_eq!(r.got(), [t(1, 3, TxStatus::Error)]);
    assert!(r.host.logged(Level::Warn, "GPU 0000:01:00.0 display 0x100: no transmit result from the adapter"));
}

#[test]
fn the_holders_disable_fails_the_pending_transmit_from_the_next_run() {
    let mut r = Rig::new(vec![cec_display(TV)]);
    r.run();
    r.enable(TV);
    r.got();
    r.holder_sends(1, x(1));
    r.holder_sends(1, Msg::Enable { on: false });
    assert_eq!(r.got(), []);
    assert_eq!(r.dpcd(TV, |f| f.at(DP_CEC_TUNNELING_CONTROL)), 0);
    r.run_at(1);
    assert_eq!(r.got(), [t(1, 1, TxStatus::Error)]);
    r.run_at(2);
    assert_eq!(r.got(), []);
}

#[test]
fn a_new_transmit_ends_the_pending_one_silently() {
    let mut r = Rig::new(vec![cec_display(TV)]);
    r.run();
    r.enable(TV);
    r.got();
    r.holder_sends(1, x(1));
    r.holder_sends(1, Msg::Transmit { seq: 2, bcast: false, frame: &[0x40, 0x8f] });
    r.dpcd(TV, |f| f.set(DP_CEC_TUNNELING_IRQ_FLAGS, DP_CEC_TX_MESSAGE_SENT));
    r.run_at(TX_POLL);
    r.run_at(TX_TIMEOUT_MS + 1);
    assert_eq!(r.got(), [t(1, 2, TxStatus::Ok)]);
}

#[test]
fn a_transmit_cancelled_after_its_buffer_is_never_sent_nor_reported() {
    // The holder's K (or a resume) seen between the TX buffer and the SEND write (R7).
    let mut r = Rig::new(vec![cec_display(TV)]);
    r.run();
    r.enable(TV);
    r.got();
    r.holder_sends(1, x(1));
    let i = r.pos(0, TV);
    let sent = adapter_transmit(&r.s, 0, TV, &mut r.reg.adapters[i].io, &[0x40, 0x8f], 1, || true, &r.host).unwrap();
    assert!(!sent);
    // The new frame is in the buffer, but the SEND write is the first transmit's.
    assert_eq!(r.dpcd(TV, |f| (f.at(DP_CEC_TX_MESSAGE_BUFFER), f.at(DP_CEC_TX_MESSAGE_BUFFER + 1))), (0x40, 0x8f));
    assert_eq!(r.dpcd(TV, |f| f.writes.iter().filter(|w| w.0 == DP_CEC_TX_MESSAGE_INFO).count()), 1);
    // Nothing is pending: neither the first transmit's result nor a timeout is reported.
    r.dpcd(TV, |f| f.set(DP_CEC_TUNNELING_IRQ_FLAGS, DP_CEC_TX_MESSAGE_SENT));
    r.run_at(TX_POLL);
    r.run_at(TX_TIMEOUT_MS + 1);
    assert_eq!(r.got(), []);
}

#[test]
fn a_k_read_with_its_transmit_skips_it() {
    // R7: the holder failed the transmit before the daemon took it.
    let mut r = Rig::new(vec![cec_display(TV)]);
    r.run();
    r.enable(TV);
    r.got();
    let writes = r.dpcd(TV, |f| f.writes.len());
    r.holder.send(1, x(3));
    r.holder.send(1, Msg::Cancel { seq: 3 });
    r.deliver(false);
    assert!(r.host.logged(Level::Info, "NVIDIA DP 0x100: skipping transmit 3: the holder failed it"));
    assert_eq!(r.dpcd(TV, |f| f.writes.len()), writes, "nothing written");
    r.run_at(TX_POLL);
    r.run_at(TX_TIMEOUT_MS + 1);
    assert_eq!(r.got(), []);
}

#[test]
fn a_transmit_skipped_for_its_k_still_supersedes_the_one_on_the_bus() {
    let mut r = Rig::new(vec![cec_display(TV)]);
    r.run();
    r.enable(TV);
    r.got();
    r.holder_sends(1, x(1));
    r.holder.send(1, x(2));
    r.holder.send(1, Msg::Cancel { seq: 2 });
    r.deliver(false);
    // Transmit 1's result arrives: the holder, which moved on to 2, is owed neither.
    r.dpcd(TV, |f| f.set(DP_CEC_TUNNELING_IRQ_FLAGS, DP_CEC_TX_MESSAGE_SENT));
    r.run_at(TX_POLL);
    r.run_at(TX_TIMEOUT_MS + 1);
    assert_eq!(r.got(), []);
}

#[test]
fn a_k_for_a_transmit_on_the_bus_drops_its_result() {
    let mut r = Rig::new(vec![cec_display(TV)]);
    r.run();
    r.enable(TV);
    r.got();
    r.holder_sends(1, x(4));
    assert_eq!(r.dpcd(TV, |f| f.at(DP_CEC_TX_MESSAGE_INFO)), DP_CEC_TX_MESSAGE_SEND | 1);
    // A K for another transmit changes nothing.
    r.holder_sends(1, Msg::Cancel { seq: 9 });
    r.holder_sends(1, Msg::Cancel { seq: 4 });
    r.dpcd(TV, |f| f.set(DP_CEC_TUNNELING_IRQ_FLAGS, DP_CEC_TX_MESSAGE_SENT));
    r.run_at(TX_POLL);
    r.run_at(TX_TIMEOUT_MS + 1);
    assert_eq!(r.got(), []);
    // The next transmit's result is owed again.
    r.host.set_now(TX_TIMEOUT_MS + 10);
    r.holder_sends(1, x(5));
    r.dpcd(TV, |f| f.set(DP_CEC_TUNNELING_IRQ_FLAGS, DP_CEC_TX_MESSAGE_SENT));
    r.run_at(TX_TIMEOUT_MS + 10 + TX_POLL);
    assert_eq!(r.got(), [t(1, 5, TxStatus::Ok)]);
}

#[test]
fn the_holders_enable_and_mask_reach_the_adapter_with_snooping_under_snoop() {
    for (snoop, on) in [(false, DP_CEC_TUNNELING_ENABLE), (true, DP_CEC_TUNNELING_ENABLE | DP_CEC_SNOOPING_ENABLE)] {
        let mut r = Rig::new(vec![cec_display(TV)]);
        r.run();
        r.holder.send(1, Msg::Enable { on: true });
        r.holder.send(1, Msg::AckMask { mask: 1 << 4 });
        r.deliver(snoop);
        assert_eq!(r.dpcd(TV, |f| f.at(DP_CEC_TUNNELING_CONTROL)), on, "snoop {snoop}");
        // the mask with the broadcast bit (F11)
        assert_eq!(
            r.dpcd(TV, |f| (f.at(DP_CEC_LOGICAL_ADDRESS_MASK), f.at(DP_CEC_LOGICAL_ADDRESS_MASK + 1))),
            (0x10, 0x80),
            "snoop {snoop}"
        );
        r.holder.send(1, Msg::Enable { on: false });
        r.deliver(snoop);
        assert_eq!(r.dpcd(TV, |f| f.at(DP_CEC_TUNNELING_CONTROL)), 0, "snoop {snoop}");
        // monitor-all goes with the disable: enabled again without snoop, no snooping
        r.holder_sends(1, Msg::Enable { on: true });
        assert_eq!(r.dpcd(TV, |f| f.at(DP_CEC_TUNNELING_CONTROL)), DP_CEC_TUNNELING_ENABLE, "snoop {snoop}");
    }
}

#[test]
fn a_port_death_turns_tunnelling_off_and_asks_for_a_rescan() {
    let mut r = Rig::new(vec![cec_display(TV)]);
    r.run();
    r.enable(TV);
    r.got();
    let edids = edid_reads(&r);
    r.holder_sends(1, Msg::Died { gen: 2 });
    assert!(r.host.logged(Level::Info, "NVIDIA DP 0x100: the holder's port died; it registers again (generation 2)"));
    assert_eq!(r.dpcd(TV, |f| f.at(DP_CEC_TUNNELING_CONTROL)), 0);
    // U 2 goes once an RM call that started after the D returned (§3.3).
    r.reg.link.answer_rm(0);
    assert_eq!(r.got(), []);
    r.reg.link.answer_rm(u64::MAX);
    assert_eq!(r.got(), [sent(1, Msg::Up { gen: 2 })]);
    // The rescan reads every EDID again; the port stays.
    r.run_at(10);
    assert_eq!(edid_reads(&r), edids + 1);
    assert_eq!(r.got(), []);
    // The new adapter enables tunnelling again.
    r.holder_sends(1, Msg::Enable { on: true });
    assert_eq!(r.dpcd(TV, |f| f.at(DP_CEC_TUNNELING_CONTROL)), DP_CEC_TUNNELING_ENABLE);
}

#[test]
fn a_port_death_owes_no_result_for_its_transmit() {
    let mut r = Rig::new(vec![cec_display(TV)]);
    r.run();
    r.enable(TV);
    r.got();
    r.holder_sends(1, x(1));
    r.holder_sends(1, Msg::Died { gen: 2 });
    // The disable that goes with the death fails no transmit of the new generation.
    r.run_at(1);
    r.run_at(TX_TIMEOUT_MS + 1);
    assert_eq!(r.got(), []);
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
    assert_eq!(
        r.got(),
        [
            sent(1, Msg::Open { key: KEY }),
            sent(1, Msg::PhysAddr { pa: PA }),
            sent(2, Msg::Open { key: "0000:02:00.0/0x00000100" }),
            sent(2, Msg::PhysAddr { pa: PA }),
        ]
    );
    for gpu in [0, 1] {
        let i = r.pos(gpu, TV);
        adapter_request(&r.s, gpu, TV, &mut r.reg.adapters[i].io, Request::Enable(true), &r.host).unwrap();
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
fn a_gpu_whose_driver_has_its_own_cec_adapter_is_left_to_it_for_good() {
    let mut g0 = FakeGpu::new(0xa00, 0, BUS);
    g0.displays = vec![cec_display(TV)];
    let mut g1 = FakeGpu::new(0xb00, 1, 0x02);
    g1.displays = vec![cec_display(TV)];
    let mut r = Rig::with_rm(FakeRm::new(620, vec![g0, g1]));
    r.run();
    r.enable(TV);
    r.got();
    // GPU 0's driver registers an adapter of its own; the holder's port is on a serio parent
    r.drm.cec_adapter(0, "serio15");
    r.drm.cec_adapter(1, "0000:01:00.0");
    let calls = |r: &Rig, gpu: usize| r.rm.with(|s| s.gpus[gpu].displays[0].dpcd.calls);
    let aux = calls(&r, 0);
    r.run_at(RESCAN_MS);
    // its port closed with no AUX to its adapter, which is the driver's now; GPU 1's stays
    assert_eq!(r.got(), [sent(1, Msg::Close)]);
    assert_eq!(calls(&r, 0), aux);
    assert_eq!(r.reg.adapters.len(), 1);
    assert_eq!(r.reg.adapters[0].gpu, 1);
    // GPU 1 still needs the daemon
    assert!(!r.e.all_left_to_driver(&r.s, &r.reg));
    assert!(r.host.logged(
        Level::Warn,
        "GPU 0000:01:00.0: the NVIDIA driver has its own DisplayPort CEC adapter /dev/cec1; \
         leaving this GPU's adapters to it (nvidia-dp-cec is not needed with this driver)"
    ));
    // still left once the driver's adapter is gone with its display: no registration, no AUX,
    // no second warning, through a hotplug, an IRQ and a scan
    r.drm.remove_cec_adapter(1);
    r.sig.hotplug(0);
    r.run_at(RESCAN_MS + 10);
    let at = r.sig.dp_irq(0, RESCAN_MS + 20);
    r.run_at(at);
    r.run_at(2 * RESCAN_MS);
    assert_eq!(r.got(), []);
    assert_eq!(calls(&r, 0), aux);
    assert_eq!(logs_with(&r.host, "own DisplayPort CEC adapter").len(), 1);
}

#[test]
fn nothing_is_left_to_do_once_the_only_gpu_is_left_to_its_driver() {
    let mut r = Rig::new(vec![cec_display(TV)]);
    r.run();
    assert!(!r.e.all_left_to_driver(&r.s, &r.reg));
    r.drm.cec_adapter(0, "0000:01:00.0");
    r.run_at(RESCAN_MS);
    assert!(r.e.all_left_to_driver(&r.s, &r.reg));
}

#[test]
fn nothing_to_do_needs_a_gpu_that_owns_its_displays() {
    let mut gpu = FakeGpu::new(0xa00, 0, BUS);
    gpu.has_display = false;
    let mut r = Rig::with_rm(FakeRm::new(620, vec![gpu]));
    r.drm.cec_adapter(0, "0000:01:00.0");
    r.run();
    assert!(!r.e.all_left_to_driver(&r.s, &r.reg));
}

#[test]
fn resume_rescans_probes_again_and_polls_at_once() {
    let mut r = Rig::new(vec![cec_display(TV)]);
    r.run();
    r.enable(TV);
    r.run_at(10); // the first poll of an enabled adapter
    r.got();
    let supported = system_ctrl_ids(620).0;
    let lists = |r: &Rig| r.rm.calls().iter().filter(|c| matches!(c, Call::Control { cmd, .. } if *cmd == supported)).count();
    let probes = |r: &Rig| r.dpcd(TV, |f| f.reads.iter().filter(|&&(a, _)| a == DP_CEC_TUNNELING_CAPABILITY).count());
    let (listed, probed, edids) = (lists(&r), probes(&r), edid_reads(&r));
    // A message waits, but nothing is due before the check at C: a run at 1500 does nothing.
    r.dpcd(TV, |f| rx_frame(f, [0x04, 0x36]));
    r.run_at(1500);
    assert_eq!(r.got(), []);
    // The adapter lost its state during the sleep (its state has been stable for a second).
    r.dpcd(TV, |f| f.set(DP_CEC_TUNNELING_CONTROL, 0));
    // After a resume the next run scans with the caches forgotten (the display list is queried,
    // the EDID read and the display probed again), polls and checks.
    r.sig.resume();
    assert_eq!(r.run_at(1501), C, "the next timed poll and check count from the resume");
    assert!(r.host.logged(Level::Info, "display 0x100: adapter lost its CEC state, re-armed"));
    assert_eq!(r.dpcd(TV, |f| f.at(DP_CEC_TUNNELING_CONTROL)), DP_CEC_TUNNELING_ENABLE);
    assert_eq!(r.got(), [sent(1, Msg::Rx { frame: &[0x04, 0x36] })], "the same port, its physical address unchanged");
    assert!(lists(&r) > listed);
    assert!(probes(&r) > probed);
    assert_eq!(edid_reads(&r), edids + 1);
    // The resume is taken once.
    let calls = r.rm.calls().len();
    r.run_at(1502);
    assert_eq!(r.rm.calls().len(), calls);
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
fn a_gone_display_is_not_polled_until_a_scan_reports_it_again() {
    // `pulse8-cec` keeps the adapter enabled while its display is gone (no CEC_CAP_NEEDS_HPD).
    let mut r = Rig::new(vec![cec_display(TV)]);
    r.run();
    r.enable(TV);
    r.run_at(10);
    r.rm.with(|s| s.gpus[0].displays[0].connected = false);
    r.sig.hotplug(0);
    // the hotplug's run (scan, poll, check), DP IRQs of its GPU in runs without a scan, and a
    // rescan with its check
    let calls = r.dpcd(TV, |f| f.calls);
    r.run_at(20);
    for t in [30, 40, 50] {
        let at = r.sig.dp_irq(0, t);
        r.run_at(at);
    }
    r.run_at(20 + C);
    // the framework's new mask and a transmit from the holder: recorded and failed, no AUX
    r.got();
    r.holder_sends(1, Msg::AckMask { mask: 1 << 8 });
    r.holder_sends(1, Msg::Transmit { seq: 9, bcast: false, frame: &[0x40, 0x04] });
    assert_eq!(r.got(), [t(1, 9, TxStatus::Error)]);
    assert_eq!(r.dpcd(TV, |f| f.calls), calls, "no AUX to the gone display");
    assert_eq!(poll_warnings(&r.host), Vec::<String>::new());
    // Back, having lost its state: the hotplug's scan reports it, and the same run polls and
    // re-arms it with the state recorded meanwhile.
    r.dpcd(TV, |f| f.set(DP_CEC_TUNNELING_CONTROL, 0));
    r.rm.with(|s| s.gpus[0].displays[0].connected = true);
    r.sig.hotplug(0);
    r.run_at(20 + 2 * C);
    assert!(r.host.logged(Level::Info, "display 0x100: adapter lost its CEC state, re-armed"));
    assert_eq!(r.dpcd(TV, |f| f.at(DP_CEC_TUNNELING_CONTROL)), DP_CEC_TUNNELING_ENABLE);
    assert_eq!(r.dpcd(TV, |f| (f.at(DP_CEC_LOGICAL_ADDRESS_MASK), f.at(DP_CEC_LOGICAL_ADDRESS_MASK + 1))), (0, 0x81));
}

#[test]
fn a_display_back_soon_after_a_recorded_request_is_rearmed_at_once() {
    let mut r = Rig::new(vec![cec_display(TV)]);
    r.run();
    r.enable(TV);
    r.run_at(10);
    // gone well after the last write
    r.rm.with(|s| s.gpus[0].displays[0].connected = false);
    r.sig.hotplug(0);
    r.run_at(2_000);
    // a mask recorded while it is gone: nothing reaches the adapter, so nothing has to settle
    r.holder_sends(1, Msg::AckMask { mask: 1 << 8 });
    // back 700 ms later (a TV's power-on HPD bounce), having lost its state
    r.dpcd(TV, |f| f.set(DP_CEC_TUNNELING_CONTROL, 0));
    r.rm.with(|s| s.gpus[0].displays[0].connected = true);
    r.sig.hotplug(0);
    r.run_at(2_700);
    assert!(r.host.logged(Level::Info, "display 0x100: adapter lost its CEC state, re-armed"));
    assert_eq!(r.dpcd(TV, |f| f.at(DP_CEC_TUNNELING_CONTROL)), DP_CEC_TUNNELING_ENABLE);
    assert_eq!(r.dpcd(TV, |f| (f.at(DP_CEC_LOGICAL_ADDRESS_MASK), f.at(DP_CEC_LOGICAL_ADDRESS_MASK + 1))), (0, 0x81));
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
fn release_idles_an_enabled_adapter_and_ends_its_transmit_silently() {
    let mut r = Rig::new(vec![cec_display(TV)]);
    r.run();
    r.enable(TV);
    r.got();
    r.holder_sends(1, x(1));
    let i = r.pos(0, TV);
    adapter_release(&r.s, 0, TV, &mut r.reg.adapters[i].io, &r.host);
    // control 0, mask broadcast-only (F11)
    assert_eq!(r.dpcd(TV, |f| f.at(DP_CEC_TUNNELING_CONTROL)), 0);
    assert_eq!(r.dpcd(TV, |f| (f.at(DP_CEC_LOGICAL_ADDRESS_MASK), f.at(DP_CEC_LOGICAL_ADDRESS_MASK + 1))), (0, 0x80));
    // the transmit ended silently: no result, no timeout
    r.dpcd(TV, |f| f.set(DP_CEC_TUNNELING_IRQ_FLAGS, DP_CEC_TX_MESSAGE_SENT));
    r.run_at(TX_POLL);
    r.run_at(TX_TIMEOUT_MS + 1);
    assert_eq!(r.got(), []);
    // a disabled adapter is left alone
    r.request(TV, Request::Enable(false)).unwrap();
    let writes = r.dpcd(TV, |f| f.writes.len());
    adapter_release(&r.s, 0, TV, &mut r.reg.adapters[i].io, &r.host);
    assert_eq!(r.dpcd(TV, |f| f.writes.len()), writes);
}

#[test]
fn stopping_idles_the_registered_adapters_only_and_keeps_their_ports() {
    let mut r = Rig::new(vec![cec_display(TV), cec_display(TV2)]);
    r.run();
    r.enable(TV);
    r.enable(TV2);
    r.got();
    // TV2's port could not be opened after all: it is not registered.
    r.holder_sends(2, Msg::OpenFailed { errno: 13 });
    let writes = r.dpcd(TV2, |f| f.writes.len());
    r.reg.idle_all(&r.s, &r.host);
    assert_eq!(r.dpcd(TV, |f| f.at(DP_CEC_TUNNELING_CONTROL)), 0);
    assert_eq!(r.dpcd(TV, |f| (f.at(DP_CEC_LOGICAL_ADDRESS_MASK), f.at(DP_CEC_LOGICAL_ADDRESS_MASK + 1))), (0, 0x80));
    assert_eq!(r.dpcd(TV2, |f| f.writes.len()), writes);
    // the holder keeps the ports for a restarted daemon
    assert_eq!(r.got(), []);
}

#[test]
fn a_gone_display_leaves_the_table_without_aux() {
    let mut r = Rig::with_delay(vec![cec_display(TV)], Some(0));
    r.run();
    r.enable(TV);
    r.got();
    let writes = r.dpcd(TV, |f| f.writes.len());
    r.rm.with(|s| s.gpus[0].displays[0].connected = false);
    r.sig.hotplug(0);
    r.run_at(10);
    assert_eq!(r.got(), [sent(1, Msg::PhysAddr { pa: INVALID }), sent(1, Msg::Close)]);
    assert!(r.reg.adapters.is_empty());
    assert_eq!(r.dpcd(TV, |f| f.writes.len()), writes);
}

#[test]
fn a_display_named_after_its_drm_connector_is_serviced_until_the_delay_unregisters_it() {
    let mut r = Rig::new(vec![cec_display(TV)]);
    r.drm.card(0, "0000:01:00.0");
    r.drm.connector("card0-DP-1", &hdmi_edid(PA), Some("95\n"));
    assert_eq!(r.run_at(0), RESCAN_MS);
    assert!(r.host.logged(Level::Info, "NVIDIA DP-1: GPU 0000:01:00.0 display 0x100, DRM card0 connector DP-1"));
    assert_eq!(r.got(), [sent(1, Msg::Open { key: KEY }), sent(1, Msg::PhysAddr { pa: PA })]);
    r.holder_sends(1, Msg::Enable { on: true });

    // Unplugged: the port stays for the unregister delay, with no AUX to the display.
    r.rm.with(|s| s.gpus[0].displays[0].connected = false);
    r.sig.hotplug(0);
    let gone = 1_000;
    r.run_at(gone);
    assert_eq!(r.got(), [sent(1, Msg::PhysAddr { pa: INVALID })]);
    assert!(r.host.logged(Level::Info, "NVIDIA DP-1: display disconnected or no physical address"));
    let calls = r.dpcd(TV, |f| f.calls);
    let at = r.sig.dp_irq(0, gone + 100);
    r.run_at(at);
    assert_eq!(r.dpcd(TV, |f| f.calls), calls);
    assert_eq!(r.got(), []);
    // The first scan after the delay unregisters it, without AUX, and the engine stops polling.
    r.sig.hotplug(0);
    let t = gone + UNREGISTER_DELAY_MS + 100;
    let calls = r.dpcd(TV, |f| f.calls);
    r.run_at(t);
    assert_eq!(r.got(), [sent(1, Msg::Close)]);
    assert!(r.host.logged(Level::Info, "NVIDIA DP-1: display gone, unregistering the adapter"));
    for n in 1..=3 {
        let at = r.sig.dp_irq(0, t + n * C - 100);
        r.run_at(at);
        r.run_at(t + n * C);
    }
    assert_eq!(r.dpcd(TV, |f| f.calls), calls);

    // Plugged in again: probed again and registered on a fresh handle.
    r.rm.with(|s| s.gpus[0].displays[0].connected = true);
    r.sig.hotplug(0);
    r.run_at(t + 4 * C);
    assert!(r.dpcd(TV, |f| f.calls) > calls);
    assert_eq!(r.got(), [sent(2, Msg::Open { key: KEY }), sent(2, Msg::PhysAddr { pa: PA })]);
}

#[test]
fn a_drm_connector_showing_up_later_keeps_the_port() {
    // R1: registered without a DRM connector at once, and kept when one shows up later.
    let mut r = Rig::new(vec![cec_display(TV)]);
    r.run_at(0);
    assert!(r.host.logged(Level::Info, "NVIDIA DP 0x100: GPU 0000:01:00.0 display 0x100, no DRM device"));
    r.enable(TV);
    r.got();

    r.drm.card(0, "0000:01:00.0");
    r.drm.connector("card0-DP-1", &hdmi_edid(PA), Some("95\n"));
    r.sig.hotplug(0);
    let t = RESCAN_MS;
    r.run_at(t);
    assert_eq!(r.got(), []);
    assert!(!r.host.logged(Level::Info, "connector DP-1"));

    // What the TV sends reaches the same port.
    r.dpcd(TV, |f| rx_frame(f, [0x04, 0x8f]));
    let at = r.sig.dp_irq(0, t + 100);
    r.run_at(at);
    assert_eq!(r.got(), [sent(1, Msg::Rx { frame: &[0x04, 0x8f] })]);
}

#[test]
fn a_failed_scan_of_the_gpu_keeps_polling_its_displays() {
    let mut r = Rig::new(vec![cec_display(TV)]);
    r.run();
    r.enable(TV);
    r.run_at(10);
    r.got();
    // The display list can't be read: TV is not seen, but not known to be gone either. Its
    // adapter keeps its physical address and is polled.
    let connect = system_ctrl_ids(620).1;
    r.rm.fail(Op::Control(connect), 0x1f);
    r.sig.hotplug(0);
    let calls = r.dpcd(TV, |f| f.calls);
    r.run_at(20);
    assert!(r.dpcd(TV, |f| f.calls) > calls);
    assert_eq!(r.got(), []);
    assert!(!r.host.logged(Level::Info, "display disconnected"));
    // The next scan finds it as it was: nothing for the holder.
    r.rm.heal(Op::Control(connect));
    r.run_at(20 + RESCAN_MS);
    assert_eq!(r.got(), []);
}

#[test]
fn a_failed_scan_of_the_gpu_does_not_count_towards_the_unregister_delay() {
    let mut r = Rig::with_delay(vec![cec_display(TV)], Some(0));
    r.run();
    r.got();
    r.rm.fail(Op::Control(system_ctrl_ids(620).1), 0x1f);
    r.run_at(RESCAN_MS);
    assert_eq!(r.got(), []);
    assert_eq!(r.handle(TV), 1);
}

#[test]
fn with_hotplug_events_unchanged_displays_have_no_edid_read() {
    // A CEC display and a monitor without CEC tunnelling: both EDIDs at the first scan, none at
    // the scans that find nothing changed.
    let mut r = Rig::new(vec![cec_display(TV), monitor(MONITOR)]);
    r.run();
    assert_eq!(edid_reads(&r), 2);
    for n in 1..=3 {
        r.run_at(n * RESCAN_MS);
    }
    assert_eq!(edid_reads(&r), 2);
    // a hotplug event: read again
    r.sig.hotplug(0);
    r.run_at(3 * RESCAN_MS + 10);
    assert_eq!(edid_reads(&r), 4);
    // a resume: read again
    r.sig.resume();
    r.run_at(3 * RESCAN_MS + 20);
    assert_eq!(edid_reads(&r), 6);
    // a connect change without a hotplug event (the monitor goes): the TV's read again
    r.rm.with(|s| s.gpus[0].displays[1].connected = false);
    r.run_at(4 * RESCAN_MS + 20);
    assert_eq!(edid_reads(&r), 7);
    r.run_at(5 * RESCAN_MS + 20);
    assert_eq!(edid_reads(&r), 7);
    assert!(!r.host.logged(Level::Warn, "without a hotplug event"));
    // the TV kept its port and physical address throughout
    assert_eq!(r.got(), [sent(1, Msg::Open { key: KEY }), sent(1, Msg::PhysAddr { pa: PA })]);
}

#[test]
fn a_display_without_a_port_has_its_edid_read() {
    let mut r = Rig::new(vec![cec_display(TV)]);
    r.run();
    assert_eq!(edid_reads(&r), 1);
    r.got();
    // the holder could not open its port: the next scan reads the EDID for the new registration
    r.holder_sends(1, Msg::OpenFailed { errno: 13 });
    r.run_at(RESCAN_MS);
    assert_eq!(edid_reads(&r), 2);
    assert_eq!(r.got(), [sent(2, Msg::Open { key: KEY }), sent(2, Msg::PhysAddr { pa: PA })]);
    // registered: the scan after is the first without a read
    r.run_at(2 * RESCAN_MS);
    assert_eq!(edid_reads(&r), 2);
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
    let reads = edid_reads(&r);
    r.run_at(3 * RESCAN_MS);
    assert_eq!(edid_reads(&r), reads + 2);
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
    let calls = (r.rm.controls(NV0073_CTRL_CMD_DP_AUXCH_CTRL), connect_reads(r), edid_reads(r));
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
    r.got();
    // an IRQ (a frame): polled at once; the check stays at its time
    let at = r.sig.dp_irq(0, t + 100);
    r.dpcd(TV, |f| rx_frame(f, [0x04, 0x8f]));
    assert_eq!(r.run_at(at), t + C - at);
    assert_eq!(r.got(), [sent(1, Msg::Rx { frame: &[0x04, 0x8f] })]);
    // The adapter lost its state, which raises no DP IRQ: RM's hotplug event (an HPD bounce)
    // has it re-armed at once.
    r.dpcd(TV, |f| f.set(DP_CEC_TUNNELING_CONTROL, 0));
    r.sig.hotplug(0);
    assert_eq!(r.run_at(t + 200), C);
    assert!(r.host.logged(Level::Info, "display 0x100: adapter lost its CEC state, re-armed"));
    assert_eq!(r.dpcd(TV, |f| f.at(DP_CEC_TUNNELING_CONTROL)), DP_CEC_TUNNELING_ENABLE);
}

#[test]
fn a_gone_display_is_not_polled_and_its_adapter_goes_at_the_deadline() {
    let mut r = Rig::with_delay(vec![cec_display(TV)], Some(1_000));
    r.run();
    r.enable(TV);
    r.got();
    r.rm.with(|s| s.gpus[0].displays[0].connected = false);
    r.sig.hotplug(0);
    r.run_at(10);
    assert_eq!(r.got(), [sent(1, Msg::PhysAddr { pa: INVALID })]);
    // not polled while the table keeps the adapter (its unregister delay)
    let calls = r.dpcd(TV, |f| f.calls);
    let at = r.sig.dp_irq(0, 100);
    r.run_at(at);
    assert_eq!(r.dpcd(TV, |f| f.calls), calls);
    // the scan at the deadline unregisters it, still without AUX
    r.run_at(1_010);
    assert_eq!(r.got(), [sent(1, Msg::Close)]);
    let at = r.sig.dp_irq(0, 1_100);
    r.run_at(at);
    r.run_at(1_010 + C);
    assert_eq!(r.dpcd(TV, |f| f.calls), calls);
    // plugged in again: probed and registered again
    r.rm.with(|s| s.gpus[0].displays[0].connected = true);
    r.sig.hotplug(0);
    r.run_at(1_010 + 2 * C);
    assert!(r.dpcd(TV, |f| f.calls) > calls);
    assert_eq!(r.got(), [sent(2, Msg::Open { key: KEY }), sent(2, Msg::PhysAddr { pa: PA })]);
}
