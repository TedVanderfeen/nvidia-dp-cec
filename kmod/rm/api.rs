// SPDX-License-Identifier: GPL-2.0 OR MIT

//! Calls through `nvidia_modeset_rm_ops_t` with the layouts of the running driver branch.
//!
//! Only `op`, `alloc_stack`/`free_stack` and `open_gpu`/`close_gpu` are reachable from here
//! (AGENTS.md rule 5).

use core::mem::size_of;
use core::ptr;
use kernel::ffi::c_int;
use kernel::prelude::*;

use super::abi::{self, NvStack, NvidiaKernelRmapiOps};
use crate::shared::rm::abi::{self as shared_abi, RmParams, NV_OK};
use crate::shim::{nvdpcec_shim_rm_get, nvdpcec_shim_rm_put, GetRmOpsFn};

/// Keeps nvidia.ko referenced; dropping it calls `nvdpcec_shim_rm_put()`.
pub(crate) struct ModuleRef(());

impl ModuleRef {
    /// `nvdpcec_shim_rm_get()`: the reference and nvidia.ko's `nvidia_get_rm_ops`.
    pub(crate) fn get() -> Result<(Self, GetRmOpsFn)> {
        let mut err: c_int = 0;
        // SAFETY: `err` is a valid out-pointer for the duration of the call.
        match unsafe { nvdpcec_shim_rm_get(&mut err) } {
            Some(f) => Ok((Self(()), f)),
            None => Err(Error::from_errno(err)),
        }
    }
}

impl Drop for ModuleRef {
    fn drop(&mut self) {
        // SAFETY: `self` exists only after a successful `nvdpcec_shim_rm_get()`.
        unsafe { nvdpcec_shim_rm_put() };
    }
}

/// An `nvidia_stack_t` from `alloc_stack`, released with `free_stack` on drop. RM requires that
/// one stack is used by one thread at a time; callers enforce that with `&mut`.
pub(crate) struct Stack {
    sp: *mut NvStack,
    free: abi::FreeStackFn,
}

// SAFETY: the stack is plain memory owned by this value; any thread may use it, one at a time.
unsafe impl Send for Stack {}

impl Drop for Stack {
    fn drop(&mut self) {
        // SAFETY: `sp` came from `alloc_stack` of the same ops table (`free_stack` accepts NULL),
        // and the owner of the `Stack` keeps nvidia.ko referenced until after this drop.
        unsafe { (self.free)(self.sp) };
    }
}

/// The RM entry points of the running driver, with its branch's layout choices.
#[derive(Clone, Copy)]
pub(crate) struct Api {
    op: abi::OpFn,
    alloc_stack: abi::AllocStackFn,
    free_stack: abi::FreeStackFn,
    open_gpu: abi::UntypedFn,
    close_gpu: abi::UntypedFn,
    alloc64: bool,
    reset_aware_arg: bool,
}

impl Api {
    /// Takes the entry points from a filled ops table of driver branch `major`, which must be in
    /// [`abi::ALLOWED_BRANCHES`]. `None` if one of them is missing.
    pub(crate) fn new(ops: &abi::NvidiaModesetRmOps, major: u32) -> Option<Self> {
        Some(Self {
            op: ops.op?,
            alloc_stack: ops.alloc_stack?,
            free_stack: ops.free_stack?,
            open_gpu: ops.open_gpu?,
            close_gpu: ops.close_gpu?,
            alloc64: abi::alloc_uses_nvos64(major),
            reset_aware_arg: abi::gpu_ref_takes_reset_aware(major),
        })
    }

    /// `alloc_stack`.
    pub(crate) fn alloc_stack(&self) -> Result<Stack> {
        let mut sp: *mut NvStack = ptr::null_mut();
        // SAFETY: `sp` is a valid out-pointer.
        if unsafe { (self.alloc_stack)(&mut sp) } != 0 {
            return Err(ENOMEM);
        }
        Ok(Stack {
            sp,
            free: self.free_stack,
        })
    }

    fn call(&self, stack: &mut Stack, ops: &mut NvidiaKernelRmapiOps) {
        // SAFETY: `op` is `rm_kernel_rmapi_op` of an allowlisted branch, `ops` has that branch's
        // layout (the alloc member is chosen by `alloc64`), and `stack` is used by this thread
        // only. Parameter pointers inside `ops` are valid for the call (callers).
        unsafe { (self.op)(stack.sp, ptr::from_mut(ops).cast()) };
    }

    /// `NV04_CONTROL`: returns the RM status.
    pub(crate) fn control<P: RmParams>(
        &self,
        stack: &mut Stack,
        h_client: u32,
        h_object: u32,
        cmd: u32,
        params: &mut P,
    ) -> u32 {
        let mut ops = NvidiaKernelRmapiOps::new(abi::NV04_CONTROL);
        ops.params.control = shared_abi::Nvos54Params {
            h_client,
            h_object,
            cmd,
            flags: 0,
            params: ptr::from_mut(params) as u64,
            params_size: size_of::<P>() as u32,
            status: 0,
        };
        self.call(stack, &mut ops);
        // SAFETY: `control` is the member written above; RM only updates it.
        unsafe { ops.params.control.status }
    }

    /// `NV04_ALLOC` of an object of class `h_class` under `h_parent`, with an RM-chosen handle.
    /// Returns the new handle or the RM status.
    ///
    /// # Safety
    ///
    /// For `NV01_EVENT_KERNEL_CALLBACK_EX`, the callback struct that `params.data` points to
    /// must stay valid until the event object is freed.
    pub(crate) unsafe fn alloc<P: RmParams>(
        &self,
        stack: &mut Stack,
        h_client: u32,
        h_parent: u32,
        h_class: u32,
        params: Option<&mut P>,
    ) -> core::result::Result<u32, u32> {
        let (p_alloc_parms, params_size) = match params {
            Some(p) => (ptr::from_mut(p) as u64, size_of::<P>() as u32),
            None => (0, 0),
        };
        let mut ops = NvidiaKernelRmapiOps::new(abi::NV04_ALLOC);
        if self.alloc64 {
            ops.params.alloc64 = shared_abi::Nvos64Params {
                h_root: h_client,
                h_object_parent: h_parent,
                h_object_new: 0,
                h_class,
                p_alloc_parms,
                p_rights_requested: 0,
                params_size,
                flags: 0,
                status: 0,
            };
        } else {
            ops.params.alloc21 = abi::Nvos21Params {
                h_root: h_client,
                h_object_parent: h_parent,
                h_object_new: 0,
                h_class,
                p_alloc_parms,
                params_size,
                status: 0,
            };
        }
        self.call(stack, &mut ops);
        // SAFETY: the member read is the one written above for this branch.
        let (status, handle) = unsafe {
            if self.alloc64 {
                (ops.params.alloc64.status, ops.params.alloc64.h_object_new)
            } else {
                (ops.params.alloc21.status, ops.params.alloc21.h_object_new)
            }
        };
        if status == NV_OK {
            Ok(handle)
        } else {
            Err(status)
        }
    }

    /// `NV01_FREE` of `h_object` (and its children); returns the RM status.
    pub(crate) fn free(
        &self,
        stack: &mut Stack,
        h_client: u32,
        h_parent: u32,
        h_object: u32,
    ) -> u32 {
        let mut ops = NvidiaKernelRmapiOps::new(abi::NV01_FREE);
        ops.params.free = shared_abi::Nvos00Params {
            h_root: h_client,
            h_object_parent: h_parent,
            h_object_old: h_object,
            status: 0,
        };
        self.call(stack, &mut ops);
        // SAFETY: `free` is the member written above.
        unsafe { ops.params.free.status }
    }

    /// `open_gpu` (`nvidia_dev_get`): 0 or a negative errno. From 595 with `reset_aware` false,
    /// so RM counts this module like any other open of `/dev/nvidiaN` and does not reset the GPU
    /// under it (the behaviour of every earlier branch).
    pub(crate) fn open_gpu(&self, stack: &mut Stack, gpu_id: u32) -> c_int {
        if self.reset_aware_arg {
            // SAFETY: from 595, `open_gpu` has this signature (abi::gpu_ref_takes_reset_aware).
            let f =
                unsafe { core::mem::transmute::<abi::UntypedFn, abi::OpenGpu595Fn>(self.open_gpu) };
            // SAFETY: `stack` is used by this thread only.
            unsafe { f(gpu_id, stack.sp, 0) }
        } else {
            // SAFETY: before 595, `open_gpu` has this signature.
            let f =
                unsafe { core::mem::transmute::<abi::UntypedFn, abi::OpenGpuFn>(self.open_gpu) };
            // SAFETY: `stack` is used by this thread only.
            unsafe { f(gpu_id, stack.sp) }
        }
    }

    /// `close_gpu` (`nvidia_dev_put`) for a successful [`Api::open_gpu`].
    pub(crate) fn close_gpu(&self, stack: &mut Stack, gpu_id: u32) {
        if self.reset_aware_arg {
            // SAFETY: from 595, `close_gpu` has this signature.
            let f = unsafe {
                core::mem::transmute::<abi::UntypedFn, abi::CloseGpu595Fn>(self.close_gpu)
            };
            // SAFETY: `stack` is used by this thread only; matches the `open_gpu` call.
            unsafe { f(gpu_id, stack.sp, 0) }
        } else {
            // SAFETY: before 595, `close_gpu` has this signature.
            let f =
                unsafe { core::mem::transmute::<abi::UntypedFn, abi::CloseGpuFn>(self.close_gpu) };
            // SAFETY: `stack` is used by this thread only; matches the `open_gpu` call.
            unsafe { f(gpu_id, stack.sp) }
        }
    }
}
