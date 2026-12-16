// SPDX-License-Identifier: GPL-2.0-or-later

//! The RM session: an [`RmClient`] and the GPUs with a display set up on it ([`Gpu`]), once, when
//! the session is made: the client's GPU list never grows ([`RmClient::cards`]).
//!
//! GPU set-up ([`Session::new`]): for every GPU the client lists, `GET_ID_INFO_V2` on the client,
//! `open_gpu`, then on the GPU's own call path a device (shared with an earlier GPU of the same RM
//! device under SLI), a display common object (a refusal means no display: the GPU is closed and
//! not used), a subdevice, and the DP IRQ and hotplug events (an event object, `SET_NOTIFICATION`
//! with `ACTION_REPEAT`; a failure leaves that event unarmed). The PCI address is the client's
//! card info.

use super::abi::{self, RmParams, SystemCtrl, NV_OK};
use super::gpu::{Gpu, GpuInfo};
use super::{Card, RmClient, MAX_GPUS};
use crate::host::{Host, Level};

/// The RM session: the client and its GPUs with a display.
pub(crate) struct Session<R: RmClient> {
    // Field order is drop order: every GPU (its call path, the daemon's `/dev/nvidiaN`) drops
    // before `rm`, whose drop closes /dev/nvidiactl. Do not reorder.
    gpus: Vec<Gpu<R>>,
    rm: R,
}

impl<R: RmClient> Session<R> {
    /// A session of `rm` with every GPU it lists that has a display set up (module
    /// documentation), at most [`MAX_GPUS`]. Set-up failures are logged once per GPU through
    /// `host`. A stop request during a GPU's set-up ([`RmClient::open_gpu`]'s `-EINTR`) leaves
    /// that GPU and the ones after it out, without a log line: the caller reports the stop.
    pub(crate) fn new<H: Host>(rm: R, host: &H) -> Self {
        let mut s = Session { gpus: Vec::new(), rm };
        for i in 0..s.rm.cards().len().min(MAX_GPUS) {
            let card = s.rm.cards()[i];
            match s.setup_gpu(card, host) {
                Ok(gpu) => s.gpus.push(gpu),
                Err(NoGpu::NoDisplay) => {}
                Err(NoGpu::Stopped) => break,
                Err(NoGpu::Failed) => host.log(Level::Warn, format_args!("GPU {:#x}: skipped", card.gpu_id)),
            }
        }
        s
    }

    /// The RM client.
    pub(crate) fn rm(&self) -> &R {
        &self.rm
    }

    /// The GPUs with a display; event `gpu` indices refer to this slice.
    pub(crate) fn gpus(&self) -> &[Gpu<R>] {
        &self.gpus
    }

    /// The index in [`Session::gpus`] of the GPU whose DP IRQ or hotplug event object has the
    /// handle `h_object` (an OS event's `hObject`, design §9); None for any other handle.
    pub(crate) fn gpu_for_event(&self, h_object: u32) -> Option<usize> {
        self.gpus.iter().position(|g| g.has_event(h_object))
    }

    /// A client control that logs its failure.
    fn client_control<P: RmParams, H: Host>(&self, gpu_id: u32, cmd: u32, what: &str, p: &mut P, host: &H) -> Result<(), ()> {
        let h_client = self.rm.h_client();
        let st = self.rm.control(h_client, cmd, p);
        if st != NV_OK {
            host.log(Level::Warn, format_args!("GPU {:#x}: {} failed (status {:#x})", gpu_id, what, st));
            return Err(());
        }
        Ok(())
    }

    /// Opens one GPU and allocates its objects. Err: why there is no GPU; the GPU is closed, and
    /// a failure logged.
    fn setup_gpu<H: Host>(&self, card: Card, host: &H) -> Result<Gpu<R>, NoGpu> {
        let gpu_id = card.gpu_id;
        let mut id = abi::Nv0000CtrlGpuGetIdInfoV2Params::zeroed();
        id.gpu_id = gpu_id;
        self.client_control(gpu_id, abi::NV0000_CTRL_CMD_GPU_GET_ID_INFO_V2, "GET_ID_INFO_V2", &mut id, host)
            .map_err(|()| NoGpu::Failed)?;
        let call = self.rm.open_gpu(gpu_id).map_err(|rc| {
            if rc == -super::EINTR {
                // The caller reports the stop.
                return NoGpu::Stopped;
            }
            host.log(Level::Warn, format_args!("GPU {:#x}: open_gpu failed ({})", gpu_id, rc));
            NoGpu::Failed
        })?;
        let info = GpuInfo {
            gpu_id,
            index: self.gpus.len(),
            device_instance: id.device_instance,
            sub_device_instance: id.sub_device_instance,
            pci: card.pci,
            ctrl: SystemCtrl::for_major(self.rm.driver_major()),
        };
        let mut gpu = Gpu::new(call, info);
        let why = match gpu.alloc_objects(&self.gpus, host) {
            Ok(true) => {
                gpu.arm_events(&self.rm, host);
                return Ok(gpu);
            }
            Ok(false) => NoGpu::NoDisplay,
            Err(()) => NoGpu::Failed,
        };
        gpu.release();
        Err(why)
    }
}

/// Why [`Session::setup_gpu`] set up no GPU.
enum NoGpu {
    /// The GPU has no display.
    NoDisplay,
    /// A step failed (logged).
    Failed,
    /// A stop request ended `open_gpu` ([`super::RmClient::open_gpu`]'s `-EINTR`).
    Stopped,
}

/// Frees the client (every object under it); then the fields drop in declaration order: the
/// GPUs (closing their call paths), then the client (closing /dev/nvidiactl).
impl<R: RmClient> Drop for Session<R> {
    fn drop(&mut self) {
        let h_client = self.rm.h_client();
        self.rm.free(h_client, h_client);
    }
}
