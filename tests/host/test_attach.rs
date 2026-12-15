// SPDX-License-Identifier: MIT
//! GPU attach bookkeeping and the waiting state of the in-kernel RM backend
//! (tracker D21, boot ordering).

use crate::shared::attach::*;

/// One re-check: RM lists `attached`; `setup` says whether a new GPU has a
/// display. Returns the GPUs set up and the note.
fn check(w: &mut GpuWatch, attached: Option<&[u32]>, mut setup: impl FnMut(u32) -> bool) -> (Vec<u32>, Option<Note>) {
    let mut set_up = Vec::new();
    if let Some(ids) = attached {
        for &id in ids {
            if w.is_new(id) {
                let usable = setup(id);
                if usable {
                    set_up.push(id);
                }
                w.tried(id, usable);
            }
        }
    }
    (set_up, w.checked(attached.is_some()))
}

#[test]
fn gpus_present_at_load() {
    let mut w = GpuWatch::new();
    assert_eq!(check(&mut w, Some(&[0x100, 0x200]), |_| true), (vec![0x100, 0x200], Some(Note::Ready)));
    // Later scans set nothing up again and stay quiet.
    assert_eq!(check(&mut w, Some(&[0x100, 0x200]), |_| true), (vec![], None));
}

#[test]
fn boot_before_nvidia_drm_waits_then_sets_up() {
    let mut w = GpuWatch::new();
    assert_eq!(check(&mut w, Some(&[]), |_| true), (vec![], Some(Note::Waiting)));
    // Waiting is logged once, however long it lasts.
    for _ in 0..10 {
        assert_eq!(check(&mut w, Some(&[]), |_| true), (vec![], None));
    }
    assert_eq!(check(&mut w, Some(&[0x100]), |_| true), (vec![0x100], Some(Note::Appeared)));
    assert_eq!(check(&mut w, Some(&[0x100]), |_| true), (vec![], None));
}

#[test]
fn later_gpu_is_set_up_without_a_note() {
    let mut w = GpuWatch::new();
    assert_eq!(check(&mut w, Some(&[0x100]), |_| true).1, Some(Note::Ready));
    assert_eq!(check(&mut w, Some(&[0x100, 0x300]), |_| true), (vec![0x300], None));
}

#[test]
fn gpu_without_display_is_tried_once_and_keeps_waiting() {
    let mut w = GpuWatch::new();
    let mut tries = 0;
    let no_display = |_| false;
    assert_eq!(check(&mut w, Some(&[0x100]), no_display), (vec![], Some(Note::Waiting)));
    for _ in 0..3 {
        let (set_up, note) = check(&mut w, Some(&[0x100]), |_| {
            tries += 1;
            false
        });
        assert_eq!((set_up, note), (vec![], None));
    }
    assert_eq!(tries, 0);
    // A second GPU, with a display, ends the wait.
    assert_eq!(check(&mut w, Some(&[0x100, 0x200]), |id| id == 0x200), (vec![0x200], Some(Note::Appeared)));
}

#[test]
fn failed_query_is_logged_once_per_run() {
    let mut w = GpuWatch::new();
    assert_eq!(check(&mut w, None, |_| true), (vec![], Some(Note::CheckFailed)));
    assert_eq!(check(&mut w, None, |_| true), (vec![], None));
    // The first successful check still reports the initial state.
    assert_eq!(check(&mut w, Some(&[0x100]), |_| true), (vec![0x100], Some(Note::Ready)));
    assert_eq!(check(&mut w, None, |_| true), (vec![], Some(Note::CheckFailed)));
    assert_eq!(check(&mut w, Some(&[0x100]), |_| true), (vec![], None));
    assert_eq!(check(&mut w, None, |_| true), (vec![], Some(Note::CheckFailed)));
}

#[test]
fn failure_while_waiting_does_not_end_the_wait() {
    let mut w = GpuWatch::new();
    assert_eq!(check(&mut w, Some(&[]), |_| true).1, Some(Note::Waiting));
    assert_eq!(check(&mut w, None, |_| true).1, Some(Note::CheckFailed));
    assert_eq!(check(&mut w, Some(&[]), |_| true).1, None);
    assert_eq!(check(&mut w, Some(&[0x100]), |_| true).1, Some(Note::Appeared));
}

#[test]
fn every_attachable_gpu_fits() {
    let mut w = GpuWatch::new();
    let ids: Vec<u32> = (0..MAX_GPUS as u32).map(|i| 0x100 * (i + 1)).collect();
    assert_eq!(check(&mut w, Some(&ids), |_| true).0.len(), MAX_GPUS);
    assert!(ids.iter().all(|&id| !w.is_new(id)));
}
