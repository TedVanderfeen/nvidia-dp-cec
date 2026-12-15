// SPDX-License-Identifier: GPL-2.0 OR MIT

//! A backend-owned workqueue (`system_wq` is deprecated from 7.2) and delayed work items that
//! the queue does not own.
//!
//! Each backend embeds a [`DelayedWork`] (the 6.17 API: `new_delayed_work!`,
//! `impl_has_delayed_work!`) and implements `WorkItem<Pointer = Borrowed<Self>>`. The workqueue
//! holds no reference on the item: the owner cancels the work ([`Queue::cancel`]) after every
//! source of queueing has stopped and before the item is freed. That is what the kernel's
//! `Arc`/`KBox` pointer types cannot express without leaking a reference when a queueing attempt
//! races `cancel_delayed_work_sync()`, and they offer neither `mod_delayed_work()` (to pull a
//! scheduled run forward) nor cancelling.

use core::ptr::{self, NonNull};
use kernel::bindings;
use kernel::ffi::c_int;
use kernel::prelude::*;
use kernel::time::msecs_to_jiffies;
use kernel::workqueue::{DelayedWork, HasWork, RawWorkItem, Work, WorkItem, WorkItemPointer};

/// An ordered workqueue (`alloc_ordered_workqueue()`), destroyed on drop.
pub(crate) struct Queue(NonNull<bindings::workqueue_struct>);

// SAFETY: workqueue functions may be called from any thread.
unsafe impl Send for Queue {}
// SAFETY: as above; every method takes `&self`.
unsafe impl Sync for Queue {}

fn delayed_work_ptr<T>(w: &DelayedWork<T>) -> *mut bindings::delayed_work {
    // CAST: `DelayedWork` is `repr(transparent)` over `Opaque<bindings::delayed_work>`.
    ptr::from_ref(w).cast_mut().cast()
}

fn jiffies(delay_ms: u64) -> kernel::time::Jiffies {
    msecs_to_jiffies(u32::try_from(delay_ms).unwrap_or(u32::MAX))
}

impl Queue {
    pub(crate) fn new() -> Result<Self> {
        // SAFETY: the format string has no conversions; the flags are those of
        // `alloc_ordered_workqueue(name, 0)`.
        let raw = unsafe {
            bindings::alloc_workqueue_noprof(
                c"nvidia-dp-cec".as_ptr().cast(),
                bindings::wq_flags_WQ_UNBOUND | bindings::wq_flags___WQ_ORDERED,
                1,
            )
        };
        NonNull::new(raw).map(Self).ok_or(ENOMEM)
    }

    /// `mod_delayed_work()`: run `w` after `delay_ms`, moving an already scheduled run to then.
    /// Does nothing while [`Queue::cancel`] runs.
    pub(crate) fn modify<T>(&self, w: &DelayedWork<T>, delay_ms: u64) {
        // SAFETY: `w` is initialised and, by the module's contract, outlives its queueing (it is
        // cancelled before it is freed).
        unsafe {
            bindings::mod_delayed_work_on(
                bindings::wq_misc_consts_WORK_CPU_UNBOUND as c_int,
                self.0.as_ptr(),
                delayed_work_ptr(w),
                jiffies(delay_ms),
            )
        };
    }

    /// `queue_delayed_work()`: run `w` after `delay_ms` unless it is already scheduled.
    pub(crate) fn schedule<T>(&self, w: &DelayedWork<T>, delay_ms: u64) {
        // SAFETY: as in `modify`.
        unsafe {
            bindings::queue_delayed_work_on(
                bindings::wq_misc_consts_WORK_CPU_UNBOUND as c_int,
                self.0.as_ptr(),
                delayed_work_ptr(w),
                jiffies(delay_ms),
            )
        };
    }

    /// `cancel_delayed_work_sync()`: `w` is neither scheduled nor running when this returns,
    /// unless queued again afterwards.
    pub(crate) fn cancel<T>(&self, w: &DelayedWork<T>) {
        // SAFETY: `w` is initialised.
        unsafe { bindings::cancel_delayed_work_sync(delayed_work_ptr(w)) };
    }
}

impl Drop for Queue {
    fn drop(&mut self) {
        // SAFETY: allocated in `new`; the owner has cancelled every work item queued here.
        unsafe { bindings::destroy_workqueue(self.0.as_ptr()) };
    }
}

/// Work item pointer that does not own the item (see the module documentation).
pub(crate) struct Borrowed<T>(NonNull<T>);

impl<T> core::ops::Deref for Borrowed<T> {
    type Target = T;

    fn deref(&self) -> &T {
        // SAFETY: a `Borrowed` only exists while its work item runs, and the owner keeps the item
        // alive until the work is cancelled.
        unsafe { self.0.as_ref() }
    }
}

// SAFETY: `__enqueue` passes the `work_struct` of the item's `Work` field (`T::raw_get_work`),
// which stays valid until `run` because the owner cancels the work before freeing the item.
unsafe impl<T> RawWorkItem<0> for Borrowed<T>
where
    T: WorkItem<Pointer = Self> + HasWork<T>,
{
    type EnqueueOutput = bool;

    unsafe fn __enqueue<F>(self, queue_work_on: F) -> bool
    where
        F: FnOnce(*mut bindings::work_struct) -> bool,
    {
        // SAFETY: `self.0` points to a live `T`.
        let work = unsafe { T::raw_get_work(self.0.as_ptr()) };
        // SAFETY: `raw_get_work` returns a pointer to a valid `Work`.
        queue_work_on(unsafe { Work::raw_get(work) })
    }
}

// SAFETY: `Work::new`/`DelayedWork::new` install this `run` for `T` (`T::Pointer = Borrowed<T>`),
// and `run` maps the `work_struct` back to its `T` with `T::work_container_of`.
unsafe impl<T> WorkItemPointer<0> for Borrowed<T>
where
    T: WorkItem<Pointer = Self> + HasWork<T>,
{
    unsafe extern "C" fn run(ptr: *mut bindings::work_struct) {
        // The work_struct is the one in `T`'s `Work` field.
        let work = ptr.cast::<Work<T>>();
        // SAFETY: `work` is inside a live `T` (see the impl's safety comment).
        let item = unsafe { T::work_container_of(work) };
        // SAFETY: `container_of` of a valid field pointer is non-null.
        T::run(Borrowed(unsafe { NonNull::new_unchecked(item) }))
    }
}
