// SPDX-License-Identifier: GPL-2.0-or-later
//! Which GPUs the session sets up as RM attaches them, and the waiting notes (tracker D21, boot
//! ordering): `Session::attach` (`shared/rm/session.rs`) with its `GpuWatch`
//! (`shared/attach.rs`), over `FakeRm`.

use crate::fake::FakeHost;
use crate::fake_rm::{Call, FakeGpu, FakeRm};
use crate::shared::attach::{GpuWatch, Note, MAX_GPUS};
use crate::shared::rm::abi::NV_ERR_TIMEOUT;
use crate::shared::rm::session::Session;

/// A boot: the GPUs exist, none is attached yet.
struct Boot {
    rm: FakeRm,
    s: Box<Session<FakeRm>>,
    watch: GpuWatch,
    host: FakeHost,
}

/// GPUs `(RM id, has a display)`, each its own RM device.
fn boot(gpus: &[(u32, bool)]) -> Boot {
    let gpus = gpus
        .iter()
        .enumerate()
        .map(|(i, &(id, display))| FakeGpu { has_display: display, ..FakeGpu::new(id, i as u32, i as u16 + 1) })
        .collect();
    let rm = FakeRm::new(620, gpus);
    rm.with(|s| s.attached.clear());
    let s = rm.session();
    Boot { rm, s, watch: GpuWatch::new(), host: FakeHost::new() }
}

impl Boot {
    /// One re-check: RM lists `attached`, or the listing fails (None). Returns the GPUs it set
    /// up, by RM id, and the note.
    fn check(&mut self, attached: Option<&[u32]>) -> (Vec<u32>, Option<Note>) {
        self.rm.with(|s| match attached {
            Some(ids) => {
                s.attached = ids.to_vec();
                s.gpu_ids_status = None;
            }
            None => s.gpu_ids_status = Some(NV_ERR_TIMEOUT),
        });
        let att = self.s.attach(&mut self.watch, &self.host);
        (self.s.gpus()[att.added].iter().map(|g| g.gpu_id()).collect(), att.note)
    }

    /// How often GPU `id` was opened.
    fn opens(&self, id: u32) -> usize {
        self.rm.calls().iter().filter(|c| **c == Call::OpenGpu(id)).count()
    }
}

#[test]
fn gpus_present_at_load() {
    let mut b = boot(&[(0x100, true), (0x200, true)]);
    assert_eq!(b.check(Some(&[0x100, 0x200])), (vec![0x100, 0x200], Some(Note::Ready)));
    // Later scans set nothing up again and stay quiet.
    assert_eq!(b.check(Some(&[0x100, 0x200])), (vec![], None));
    assert_eq!((b.opens(0x100), b.opens(0x200)), (1, 1));
}

#[test]
fn boot_before_nvidia_drm_waits_then_sets_up() {
    let mut b = boot(&[(0x100, true)]);
    assert_eq!(b.check(Some(&[])), (vec![], Some(Note::Waiting)));
    // Waiting is noted once, however long it lasts.
    for _ in 0..10 {
        assert_eq!(b.check(Some(&[])), (vec![], None));
    }
    assert_eq!(b.check(Some(&[0x100])), (vec![0x100], Some(Note::Appeared)));
    assert_eq!(b.check(Some(&[0x100])), (vec![], None));
}

#[test]
fn later_gpu_is_set_up_without_a_note() {
    let mut b = boot(&[(0x100, true), (0x300, true)]);
    assert_eq!(b.check(Some(&[0x100])).1, Some(Note::Ready));
    assert_eq!(b.check(Some(&[0x100, 0x300])), (vec![0x300], None));
}

#[test]
fn gpu_without_display_is_tried_once_and_keeps_waiting() {
    let mut b = boot(&[(0x100, false), (0x200, true)]);
    assert_eq!(b.check(Some(&[0x100])), (vec![], Some(Note::Waiting)));
    for _ in 0..3 {
        assert_eq!(b.check(Some(&[0x100])), (vec![], None));
    }
    assert_eq!(b.opens(0x100), 1);
    // A second GPU, with a display, ends the wait.
    assert_eq!(b.check(Some(&[0x100, 0x200])), (vec![0x200], Some(Note::Appeared)));
    assert_eq!(b.opens(0x100), 1);
}

#[test]
fn failed_query_is_noted_once_per_run() {
    let mut b = boot(&[(0x100, true)]);
    assert_eq!(b.check(None), (vec![], Some(Note::CheckFailed)));
    assert_eq!(b.check(None), (vec![], None));
    // The first successful check still reports the initial state.
    assert_eq!(b.check(Some(&[0x100])), (vec![0x100], Some(Note::Ready)));
    assert_eq!(b.check(None), (vec![], Some(Note::CheckFailed)));
    assert_eq!(b.check(Some(&[0x100])), (vec![], None));
    assert_eq!(b.check(None), (vec![], Some(Note::CheckFailed)));
}

#[test]
fn failure_while_waiting_does_not_end_the_wait() {
    let mut b = boot(&[(0x100, true)]);
    assert_eq!(b.check(Some(&[])).1, Some(Note::Waiting));
    assert_eq!(b.check(None).1, Some(Note::CheckFailed));
    assert_eq!(b.check(Some(&[])).1, None);
    assert_eq!(b.check(Some(&[0x100])).1, Some(Note::Appeared));
}

#[test]
fn every_attachable_gpu_fits() {
    let gpus: Vec<(u32, bool)> = (0..MAX_GPUS as u32).map(|i| (0x100 * (i + 1), true)).collect();
    let ids: Vec<u32> = gpus.iter().map(|&(id, _)| id).collect();
    let mut b = boot(&gpus);
    assert_eq!(b.check(Some(&ids)), (ids.clone(), Some(Note::Ready)));
    b.rm.clear_calls();
    assert_eq!(b.check(Some(&ids)), (vec![], None));
    assert!(b.rm.calls().is_empty());
}
