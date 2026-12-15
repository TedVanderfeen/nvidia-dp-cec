// SPDX-License-Identifier: MIT
//! The helper's RM event drain (`helper/src/nvctl.rs`, design §9): DP IRQs per GPU from the
//! event handle, a DP IRQ whose GPU is unknown naming every GPU, and hotplug.

use crate::nvctl::Drained;
use crate::shared::attach::MAX_GPUS;
use crate::shared::rm::abi::{NV2080_NOTIFIERS_DP_IRQ, NV2080_NOTIFIERS_HOTPLUG};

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
    assert!(!d.dp_irq_unknown && !d.hotplug);
    // A hotplug is no DP IRQ, whatever GPU it names.
    d.add(NV2080_NOTIFIERS_HOTPLUG, Some(1));
    assert!(d.hotplug);
    assert_eq!(targets(&d), [0, 2, MAX_GPUS - 1]);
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
    // A hotplug of an unknown GPU is still a hotplug.
    let mut d = Drained::default();
    d.add(NV2080_NOTIFIERS_HOTPLUG, None);
    assert_eq!((d.hotplug, targets(&d)), (true, vec![]));
}

#[test]
fn other_notifiers_are_ignored() {
    let mut d = Drained::default();
    d.add(NV2080_NOTIFIERS_DP_IRQ.wrapping_add(1000), Some(0));
    d.add(NV2080_NOTIFIERS_HOTPLUG.wrapping_add(1000), None);
    assert_eq!(d, Drained::default());
}
