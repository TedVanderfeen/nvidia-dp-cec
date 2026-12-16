// SPDX-License-Identifier: GPL-2.0-or-later
//! The daemon's RM side (`daemon/src/nvctl.rs`): the event drain (design §9: DP IRQs per GPU from
//! the event handle, a DP IRQ whose GPU is unknown naming every GPU, hotplug) and the start-up's
//! wait for the NVIDIA device nodes.

use std::cell::Cell;
use std::io;

use crate::fake::FakeHost;
use crate::nvctl::{Drained, NodeWait, NODE_RETRY_MS, NODE_WAIT_MS};
use crate::attach::MAX_GPUS;
use crate::host::{Clock, Level};
use crate::rm::abi::{NV2080_NOTIFIERS_DP_IRQ, NV2080_NOTIFIERS_HOTPLUG};

/// An `open()` that fails with `ENOENT` `missing` times, then opens, and counts its calls. The
/// host's clock runs with the time slept between them, as a real sleep would move it.
fn appears_after<'a>(host: &'a FakeHost, missing: u32, calls: &'a Cell<u32>) -> impl FnMut() -> io::Result<&'static str> + 'a {
    let start = host.now_ms() - host.slept_us.get() / 1000;
    move || {
        host.set_now(start + host.slept_us.get() / 1000);
        calls.set(calls.get() + 1);
        if calls.get() <= missing {
            Err(io::ErrorKind::NotFound.into())
        } else {
            Ok("node")
        }
    }
}

fn never_stop() -> bool {
    false
}

#[test]
fn a_node_that_appears_mid_wait_is_opened() {
    let host = FakeHost::new();
    let mut wait = NodeWait::until(NODE_WAIT_MS);
    let calls = Cell::new(0);
    let got = wait.open(&host, &never_stop, "/dev/nvidiactl", appears_after(&host, 3, &calls));
    assert_eq!(got.unwrap(), "node");
    assert_eq!(calls.get(), 4);
    assert_eq!(host.slept_us.get(), 3 * NODE_RETRY_MS * 1000);
    let logs = host.logs.borrow().clone();
    assert_eq!(
        logs,
        [(Level::Info, "/dev/nvidiactl does not exist yet; waiting up to 30 s for the NVIDIA driver's device nodes".to_owned())]
    );
}

#[test]
fn one_budget_and_one_log_line_cover_every_node() {
    // nvidia-modprobe creates /dev/nvidiactl, then /dev/nvidia0: both are waited for, from the
    // same deadline, with the one line from the first.
    let host = FakeHost::new();
    let mut wait = NodeWait::until(NODE_WAIT_MS);
    let calls = Cell::new(0);
    wait.open(&host, &never_stop, "/dev/nvidiactl", appears_after(&host, 2, &calls)).unwrap();
    let calls = Cell::new(0);
    wait.open(&host, &never_stop, "/dev/nvidia0", appears_after(&host, 2, &calls)).unwrap();
    assert_eq!(host.logs.borrow().len(), 1);
    // A later node's retries count against the same deadline: 250 ms before it, one retry left.
    host.set_now(NODE_WAIT_MS - NODE_RETRY_MS);
    let calls = Cell::new(0);
    let late = wait.open(&host, &never_stop, "/dev/nvidia1", appears_after(&host, 5, &calls));
    assert_eq!(late.unwrap_err().kind(), io::ErrorKind::NotFound);
    assert_eq!(calls.get(), 2);
}

#[test]
fn enoent_past_the_budget_fails() {
    let host = FakeHost::new();
    let mut wait = NodeWait::until(NODE_WAIT_MS);
    let calls = Cell::new(0);
    let got = wait.open(&host, &never_stop, "/dev/nvidiactl", appears_after(&host, u32::MAX, &calls));
    assert_eq!(got.unwrap_err().kind(), io::ErrorKind::NotFound);
    // One try at the start and one per 250 ms tick up to the deadline.
    assert_eq!(u64::from(calls.get()), NODE_WAIT_MS / NODE_RETRY_MS + 1);
    assert_eq!(host.slept_us.get(), NODE_WAIT_MS * 1000);
    assert_eq!(host.logs.borrow().len(), 1);
}

#[test]
fn eperm_fails_at_once() {
    // A cgroup device rule resolved before nvidia.ko registered its major: only a restart helps.
    let host = FakeHost::new();
    let mut wait = NodeWait::until(NODE_WAIT_MS);
    let calls = Cell::new(0);
    let got: io::Result<()> = wait.open(&host, &never_stop, "/dev/nvidiactl", || {
        calls.set(calls.get() + 1);
        Err(io::ErrorKind::PermissionDenied.into())
    });
    assert_eq!(got.unwrap_err().kind(), io::ErrorKind::PermissionDenied);
    assert_eq!((calls.get(), host.slept_us.get()), (1, 0));
    assert!(host.logs.borrow().is_empty());
}

#[test]
fn a_stop_during_the_wait_ends_it() {
    let host = FakeHost::new();
    let mut wait = NodeWait::until(NODE_WAIT_MS);
    let calls = Cell::new(0);
    // SIGTERM arrives during the second tick.
    let stop = || calls.get() >= 2;
    let got = wait.open(&host, &stop, "/dev/nvidiactl", appears_after(&host, u32::MAX, &calls));
    assert_eq!(got.unwrap_err().kind(), io::ErrorKind::Interrupted);
    assert_eq!(calls.get(), 2);
    assert_eq!(host.slept_us.get(), NODE_RETRY_MS * 1000);
    // Only the one "waiting" line; the stop itself is the caller's to report.
    assert!(host.logs.borrow().iter().all(|(l, _)| *l == Level::Info), "{:?}", host.logs.borrow());
    assert_eq!(host.logs.borrow().len(), 1);
}

#[test]
fn without_a_budget_a_missing_node_fails_at_once() {
    let host = FakeHost::new();
    let mut wait = NodeWait::NONE;
    let calls = Cell::new(0);
    let got = wait.open(&host, &never_stop, "/dev/nvidiactl", appears_after(&host, 1, &calls));
    assert_eq!(got.unwrap_err().kind(), io::ErrorKind::NotFound);
    assert_eq!((calls.get(), host.slept_us.get()), (1, 0));
    assert!(host.logs.borrow().is_empty());
}

fn targets(d: &Drained) -> Vec<usize> {
    d.dp_irq_targets().collect()
}

#[test]
fn dp_irqs_name_their_gpus_once_each_lowest_first() {
    let mut d = Drained::default();
    for gpu in [2, 0, 2, MAX_GPUS - 1] {
        d.add(NV2080_NOTIFIERS_DP_IRQ, Some(gpu));
    }
    assert_eq!(targets(&d), [0, 2, MAX_GPUS - 1]);
    assert!(!d.dp_irq_unknown && d.hotplug_targets().next().is_none());
    // A hotplug is no DP IRQ, whatever GPU it names.
    d.add(NV2080_NOTIFIERS_HOTPLUG, Some(1));
    assert_eq!(d.hotplug_targets().collect::<Vec<_>>(), [1]);
    assert_eq!(targets(&d), [0, 2, MAX_GPUS - 1]);
}

#[test]
fn hotplugs_name_their_gpus_and_an_unknown_one_every_gpu() {
    // Per GPU, so one GPU's events don't vouch for another's (the engine's GpuDisplays).
    let mut d = Drained::default();
    for gpu in [3, 1, 3] {
        d.add(NV2080_NOTIFIERS_HOTPLUG, Some(gpu));
    }
    assert_eq!(d.hotplug_targets().collect::<Vec<_>>(), [1, 3]);
    d.add(NV2080_NOTIFIERS_HOTPLUG, None);
    d.add(NV2080_NOTIFIERS_HOTPLUG, Some(MAX_GPUS));
    assert_eq!(d.hotplug_targets().collect::<Vec<_>>(), [1, 3, usize::MAX]);
    assert!(targets(&d).is_empty());
}

#[test]
fn a_dp_irq_of_an_unknown_gpu_is_kept_for_every_gpu() {
    let mut d = Drained::default();
    d.add(NV2080_NOTIFIERS_DP_IRQ, Some(1));
    d.add(NV2080_NOTIFIERS_DP_IRQ, None);
    assert_eq!(targets(&d), [1, usize::MAX]);
    // An index the mask can't hold counts as unknown, not as dropped.
    let mut d = Drained::default();
    d.add(NV2080_NOTIFIERS_DP_IRQ, Some(MAX_GPUS));
    assert_eq!(targets(&d), [usize::MAX]);
}

#[test]
fn other_notifiers_are_ignored() {
    let mut d = Drained::default();
    d.add(NV2080_NOTIFIERS_DP_IRQ.wrapping_add(1000), Some(0));
    d.add(NV2080_NOTIFIERS_HOTPLUG.wrapping_add(1000), None);
    assert_eq!(d, Drained::default());
}

#[test]
fn rm_calls_are_counted_by_kind_with_the_running_branchs_connect_state_id() {
    use crate::nvctl::{call_kind, RmCalls};
    use crate::rm::abi::{SystemCtrl, NV0073_CTRL_CMD_DP_AUXCH_CTRL, NV0073_CTRL_CMD_SPECIFIC_GET_EDID_V2};
    for major in [550, 620] {
        let ctrl = SystemCtrl::for_major(major);
        let other_branch = SystemCtrl::for_major(if major < 555 { 620 } else { 550 });
        let kind = |cmd| call_kind(cmd, ctrl.get_connect_state);
        assert_eq!(kind(NV0073_CTRL_CMD_DP_AUXCH_CTRL), 0, "{major}");
        assert_eq!(kind(ctrl.get_connect_state), 1, "{major}");
        assert_eq!(kind(NV0073_CTRL_CMD_SPECIFIC_GET_EDID_V2), 2, "{major}");
        assert_eq!(kind(ctrl.get_supported), 3, "{major}");
        assert_eq!(kind(other_branch.get_connect_state), 3, "{major}: another branch's id is no connect state");
    }
    let before = RmCalls { aux: 10, connect_state: 2, edid: 1, other: 0 };
    let after = RmCalls { aux: 70, connect_state: 14, edid: 13, other: 1 };
    assert_eq!(after.since(&before), RmCalls { aux: 60, connect_state: 12, edid: 12, other: 1 });
    assert_eq!(after.since(&before).total(), 85);
}
