// SPDX-License-Identifier: GPL-2.0 OR MIT

//! Which GPUs the in-kernel RM backend sets up as RM attaches them, and what to log while it
//! waits for them (tracker D21, boot ordering).
//!
//! RM lists only GPUs someone has opened (`NV0000_CTRL_CMD_GPU_GET_ATTACHED_IDS`, F27), and
//! nvidia-drm (through nvidia-modeset) opens them only once it has probed. At boot the module
//! can load before that, so with `backend=rm` it stays loaded and re-checks the attached GPUs
//! at every display scan (every [`super::pump::RESCAN_MS`], and on every other scan trigger),
//! setting up each GPU the first time RM lists it. A GPU is tried once: one without a display,
//! or whose setup failed, is not tried again.
//!
//! Usage, at every re-check, with the [`GpuWatch`] behind the lock that serialises re-checks:
//!
//! ```ignore
//! let ok = match attached_gpu_ids() {
//!     Ok(ids) => {
//!         for id in ids.filter(|&id| watch.is_new(id)) {
//!             let usable = set_up(id);   // false: no display, or the setup failed
//!             watch.tried(id, usable);
//!         }
//!         true
//!     }
//!     Err(_) => false,
//! };
//! if let Some(note) = watch.checked(ok) { /* log it */ }
//! ```

/// `NV0000_CTRL_GPU_MAX_ATTACHED_GPUS`: the most GPUs one attached-ids query lists.
pub(crate) const MAX_GPUS: usize = 32;

/// Something to log once, returned by [`GpuWatch::checked`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Note {
    /// The first successful check found GPUs with a display.
    Ready,
    /// The first successful check found no GPU with a display: the backend waits for one.
    Waiting,
    /// After [`Note::Waiting`], a check set up the first GPU with a display.
    Appeared,
    /// Reading the attached GPUs failed, for the first time since the last successful check.
    CheckFailed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    /// No successful check yet.
    Start,
    Waiting,
    Ready,
}

/// GPUs tried so far, and the waiting state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct GpuWatch {
    tried: [u32; MAX_GPUS],
    n_tried: usize,
    usable: usize,
    phase: Phase,
    failing: bool,
}

impl GpuWatch {
    pub(crate) const fn new() -> Self {
        GpuWatch {
            tried: [0; MAX_GPUS],
            n_tried: 0,
            usable: 0,
            phase: Phase::Start,
            failing: false,
        }
    }

    /// RM's GPU `id` has not been tried yet: set it up.
    pub(crate) fn is_new(&self, id: u32) -> bool {
        !self.tried[..self.n_tried].contains(&id)
    }

    /// GPU `id` was tried; `usable`: it has a display and was set up.
    pub(crate) fn tried(&mut self, id: u32, usable: bool) {
        if self.n_tried < MAX_GPUS && self.is_new(id) {
            self.tried[self.n_tried] = id;
            self.n_tried += 1;
            if usable {
                self.usable += 1;
            }
        }
    }

    /// End of a re-check. `ok`: the attached GPUs were read (and every new one tried).
    pub(crate) fn checked(&mut self, ok: bool) -> Option<Note> {
        if !ok {
            let first = !self.failing;
            self.failing = true;
            return first.then_some(Note::CheckFailed);
        }
        self.failing = false;
        let (phase, note) = match (self.phase, self.usable > 0) {
            (Phase::Start, true) => (Phase::Ready, Some(Note::Ready)),
            (Phase::Start, false) => (Phase::Waiting, Some(Note::Waiting)),
            (Phase::Waiting, true) => (Phase::Ready, Some(Note::Appeared)),
            (phase, _) => (phase, None),
        };
        self.phase = phase;
        note
    }
}
