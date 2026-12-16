// SPDX-License-Identifier: GPL-2.0-or-later

//! One GPU with a display, over any [`RmClient`]: its RM objects, display discovery, the RM
//! EDID cache and the AUX channel ([`GpuAux`]). Set up and owned by
//! [`super::session::Session`].
//!
//! Every RM call goes through the GPU's own call path (`RmClient::Gpu`: the kernel's per-GPU
//! stack, the daemon's fd), one call per transaction (AGENTS.md rule 2).

use super::abi::{self, RmParams, SystemCtrl, NV_OK};
use super::{EventKind, RmCall, RmClient};
use super::super::aux::{AuxBackend, AuxReply};
use super::super::dpcd;
use super::super::host::{Clock, Host, Level, PciAddr};
use super::super::scan::GpuDisplays;

/// One GPU with a display. `index` is its position in `Session::gpus`, the `gpu` of its events.
pub(crate) struct Gpu<R: RmClient> {
    call: R::Gpu,
    gpu_id: u32,
    index: usize,
    device_instance: u32,
    sub_device_instance: u32,
    pci: PciAddr,
    /// `GET_SUPPORTED`/`GET_CONNECT_STATE` ids of the running driver branch (design §4.3.1).
    ctrl: SystemCtrl,
    h_device: u32,
    /// `NV04_DISPLAY_COMMON`, the target of every 0x0073 control.
    h_disp: u32,
    /// `NV20_SUBDEVICE_0`, the parent of the event objects.
    h_subdev: u32,
    /// False when the device object belongs to another GPU of the same RM device (SLI).
    owns_device: bool,
    dp_irq: Option<R::EventKeep>,
    hotplug: Option<R::EventKeep>,
    /// Handle of the DP IRQ event object; 0: not armed. OS events carry it (`NvUnixEvent.hObject`,
    /// design §9), so it names this GPU.
    h_dp_irq_event: u32,
    /// Handle of the hotplug event object; 0: not armed.
    h_hotplug_event: u32,
}

/// What `GET_ID_INFO_V2` and `GET_PCI_INFO` told about a GPU before it is opened.
pub(super) struct GpuInfo {
    pub(super) gpu_id: u32,
    pub(super) index: usize,
    pub(super) device_instance: u32,
    pub(super) sub_device_instance: u32,
    pub(super) pci: PciAddr,
    pub(super) ctrl: SystemCtrl,
}

impl<R: RmClient> Gpu<R> {
    /// An opened GPU with no RM objects yet.
    pub(super) fn new(call: R::Gpu, info: GpuInfo) -> Self {
        Gpu {
            call,
            gpu_id: info.gpu_id,
            index: info.index,
            device_instance: info.device_instance,
            sub_device_instance: info.sub_device_instance,
            pci: info.pci,
            ctrl: info.ctrl,
            h_device: 0,
            h_disp: 0,
            h_subdev: 0,
            owns_device: false,
            dp_irq: None,
            hotplug: None,
            h_dp_irq_event: 0,
            h_hotplug_event: 0,
        }
    }

    /// RM's GPU id.
    pub(crate) fn gpu_id(&self) -> u32 {
        self.gpu_id
    }

    /// The GPU's PCI address.
    pub(crate) fn pci(&self) -> PciAddr {
        self.pci
    }

    /// False when this GPU shares its device and display objects with an earlier GPU of the same
    /// RM device (SLI): its displays are already listed there (`alloc_objects`).
    pub(crate) fn owns_display(&self) -> bool {
        self.owns_device
    }

    /// Whether the DP IRQ and hotplug events are armed. Without DP IRQ the caller has to poll
    /// (D17); without hotplug, rescan periodically.
    pub(crate) fn events_armed(&self) -> (bool, bool) {
        (self.dp_irq.is_some(), self.hotplug.is_some())
    }

    /// Whether `h_object` is the handle of this GPU's armed DP IRQ or hotplug event object.
    pub(super) fn has_event(&self, h_object: u32) -> bool {
        h_object != 0 && (h_object == self.h_dp_irq_event || h_object == self.h_hotplug_event)
    }

    fn control<P: RmParams>(&self, h_object: u32, cmd: u32, params: &mut P) -> u32 {
        self.call.control(h_object, cmd, params)
    }

    /// `GET_SUPPORTED`'s display mask; Err: the RM status.
    fn supported_displays<H: Host>(&self, host: &H) -> Result<u32, u32> {
        let mut sup = abi::Nv0073CtrlSystemGetSupportedParams::zeroed();
        sup.sub_device_instance = self.sub_device_instance;
        let st = self.control(self.h_disp, self.ctrl.get_supported, &mut sup);
        if st != NV_OK {
            host.log(
                Level::Warn,
                format_args!("GPU {:#x}: GET_SUPPORTED failed (status {:#x})", self.gpu_id, st),
            );
            return Err(st);
        }
        Ok(sup.display_mask)
    }

    /// The cached connect state (no DDC, no load detection) of the displays in `supported`.
    fn connect_state<H: Host>(&self, supported: u32, host: &H) -> Result<u32, u32> {
        let mut cs = abi::Nv0073CtrlSystemGetConnectStateParams::zeroed();
        cs.sub_device_instance = self.sub_device_instance;
        cs.flags = abi::NV0073_CTRL_SYSTEM_GET_CONNECT_STATE_FLAGS_METHOD_CACHED
            | abi::NV0073_CTRL_SYSTEM_GET_CONNECT_STATE_FLAGS_DDC_DISABLE
            | abi::NV0073_CTRL_SYSTEM_GET_CONNECT_STATE_FLAGS_LOAD_DISABLE;
        cs.display_mask = supported;
        let st = self.control(self.h_disp, self.ctrl.get_connect_state, &mut cs);
        if st != NV_OK {
            host.log(
                Level::Warn,
                format_args!("GPU {:#x}: GET_CONNECT_STATE failed (status {:#x})", self.gpu_id, st),
            );
            return Err(st);
        }
        Ok(cs.display_mask)
    }

    /// Display ids (a mask) of the connected DisplayPort displays: supported displays, their
    /// cached connect state, then the output resource of each, keeping SOR with protocol DP A/B.
    /// `GET_CONNECT_STATE` runs every call; `GET_SUPPORTED`
    /// and the `OR_GET_INFO`s come from `cache` while it holds them for this connect mask
    /// (`shared::scan`, E2d). Failed controls are logged through `host`; Err: the RM status of
    /// a failed `GET_SUPPORTED` or `GET_CONNECT_STATE`.
    pub(crate) fn connected_dp_displays<H: Host>(&self, cache: &mut GpuDisplays, host: &H) -> Result<u32, u32> {
        let supported = match cache.supported() {
            Some(s) => s,
            None => {
                let s = self.supported_displays(host)?;
                cache.set_supported(s);
                s
            }
        };
        let mut connected = self.connect_state(supported, host)?;
        if let Some(dp) = cache.dp_displays(connected) {
            return Ok(dp);
        }
        // Unknown, or the connect mask changed (which forgot `supported` too).
        if cache.supported().is_none() {
            let s = self.supported_displays(host)?;
            cache.set_supported(s);
            if s != supported {
                connected = self.connect_state(s, host)?;
            }
        }

        let mut out = 0;
        let mut complete = true;
        for bit in 0..u32::BITS {
            let display_id = 1u32 << bit;
            if connected & display_id == 0 {
                continue;
            }
            let mut or = abi::Nv0073CtrlSpecificOrGetInfoParams::zeroed();
            or.sub_device_instance = self.sub_device_instance;
            or.display_id = display_id;
            let st = self.control(self.h_disp, abi::NV0073_CTRL_CMD_SPECIFIC_OR_GET_INFO, &mut or);
            if st != NV_OK {
                host.log(
                    Level::Warn,
                    format_args!("display {:#x}: OR_GET_INFO failed (status {:#x})", display_id, st),
                );
                complete = false;
                continue;
            }
            if or.type_ == abi::NV0073_CTRL_SPECIFIC_OR_TYPE_SOR
                && (or.protocol == abi::NV0073_CTRL_SPECIFIC_OR_PROTOCOL_SOR_DP_A
                    || or.protocol == abi::NV0073_CTRL_SPECIFIC_OR_PROTOCOL_SOR_DP_B)
            {
                out |= display_id;
            }
        }
        if complete {
            cache.set_list(connected, out);
        }
        Ok(out)
    }

    /// The EDID RM has cached for `display_id` (`COPY_CACHE_YES`: no DDC traffic, tracker F10),
    /// in `buf` (about 2 KiB, the caller's reusable buffer); empty if RM has none.
    pub(crate) fn edid<'a>(&self, display_id: u32, buf: &'a mut abi::Nv0073CtrlSpecificGetEdidV2Params) -> &'a [u8] {
        buf.sub_device_instance = self.sub_device_instance;
        buf.display_id = display_id;
        buf.buffer_size = abi::NV0073_CTRL_SPECIFIC_GET_EDID_MAX_EDID_BYTES as u32;
        buf.flags = abi::NV0073_CTRL_SPECIFIC_GET_EDID_FLAGS_COPY_CACHE_YES;
        let st = self.control(self.h_disp, abi::NV0073_CTRL_CMD_SPECIFIC_GET_EDID_V2, buf);
        let len = buf.buffer_size as usize;
        if st == NV_OK && len <= buf.edid_buffer.len() {
            &buf.edid_buffer[..len]
        } else {
            &[]
        }
    }

    /// The AUX channel of `display_id`: one `NV0073_CTRL_CMD_DP_AUXCH_CTRL` per transaction,
    /// retry delays slept on `clock`.
    pub(crate) fn aux<'a, K: Clock>(&'a self, display_id: u32, clock: &'a K) -> GpuAux<'a, R, K> {
        GpuAux { gpu: self, display_id, clock }
    }

    /// One native AUX transaction (rules 1 and 2): 1..=16 bytes, writes only inside the CEC
    /// tunneling block, one RM call.
    fn aux_xfer(&self, display_id: u32, write: bool, addr: u32, data: &mut [u8]) -> AuxReply {
        let len = data.len();
        // Rule 1 again, in defence in depth after `aux::write`: writes only inside the CEC
        // tunneling block.
        let allowed = (1..=abi::NV0073_CTRL_DP_AUXCH_MAX_DATA_SIZE).contains(&len) && (!write || dpcd::writable(addr, len));
        if !allowed {
            return AuxReply { status: abi::NV_ERR_INVALID_ARGUMENT, reply_type: 0, done: 0, retry_ms: 0 };
        }

        let mut p = abi::Nv0073CtrlDpAuxchCtrlParams::zeroed();
        p.sub_device_instance = self.sub_device_instance;
        p.display_id = display_id;
        p.cmd = abi::NV0073_CTRL_DP_AUXCH_CMD_TYPE_AUX
            | if write { abi::NV0073_CTRL_DP_AUXCH_CMD_REQ_TYPE_WRITE } else { abi::NV0073_CTRL_DP_AUXCH_CMD_REQ_TYPE_READ };
        p.addr = addr;
        p.size = len as u32 - 1;
        if write {
            p.data[..len].copy_from_slice(data);
        }
        let status = self.control(self.h_disp, abi::NV0073_CTRL_CMD_DP_AUXCH_CTRL, &mut p);
        if !write && status == NV_OK && p.reply_type == abi::NV0073_CTRL_DP_AUXCH_REPLYTYPE_ACK {
            let n = len.min(p.size as usize);
            data[..n].copy_from_slice(&p.data[..n]);
        }
        AuxReply { status, reply_type: p.reply_type, done: p.size, retry_ms: p.retry_time_ms }
    }

    /// Device (shared with an earlier GPU of the same RM device), display common and subdevice.
    /// `Ok(false)`: no display (`NV04_DISPLAY_COMMON` refused). Err: logged.
    pub(super) fn alloc_objects<H: Host>(&mut self, earlier: &[Gpu<R>], host: &H) -> Result<bool, ()> {
        let h_client = self.call.h_client();
        // GPUs linked into one RM device share its device and display objects.
        if let Some(other) = earlier.iter().find(|g| g.device_instance == self.device_instance) {
            self.h_device = other.h_device;
            self.h_disp = other.h_disp;
        } else {
            let mut dev = abi::Nv0080AllocParams::zeroed();
            dev.device_id = self.device_instance;
            dev.h_client_share = h_client;
            // SAFETY: not an event class; plain parameters.
            let h = unsafe { self.call.alloc(h_client, abi::NV01_DEVICE_0, Some(&mut dev)) };
            self.h_device = h.map_err(|st| {
                host.log(
                    Level::Warn,
                    format_args!("GPU {:#x}: device allocation failed (status {:#x})", self.gpu_id, st),
                );
            })?;
            self.owns_device = true;
            // SAFETY: not an event class; no parameters.
            let h = unsafe { self.call.alloc::<abi::Nv2080AllocParams>(self.h_device, abi::NV04_DISPLAY_COMMON, None) };
            match h {
                Ok(h) => self.h_disp = h,
                Err(st) => {
                    host.log(Level::Info, format_args!("GPU {:#x}: no display (status {:#x})", self.gpu_id, st));
                    return Ok(false);
                }
            }
        }
        let mut sub = abi::Nv2080AllocParams { sub_device_id: self.sub_device_instance };
        // SAFETY: not an event class; plain parameters.
        let h = unsafe { self.call.alloc(self.h_device, abi::NV20_SUBDEVICE_0, Some(&mut sub)) };
        self.h_subdev = h.map_err(|st| {
            host.log(
                Level::Warn,
                format_args!("GPU {:#x}: subdevice allocation failed (status {:#x})", self.gpu_id, st),
            );
        })?;
        Ok(true)
    }

    /// Arms the DP IRQ and hotplug events; a failure leaves that event unarmed.
    pub(super) fn arm_events<H: Host>(&mut self, rm: &R, host: &H) {
        if let Some((keep, h)) = self.arm_event(rm, EventKind::DpIrq, host) {
            self.dp_irq = Some(keep);
            self.h_dp_irq_event = h;
        }
        if let Some((keep, h)) = self.arm_event(rm, EventKind::Hotplug, host) {
            self.hotplug = Some(keep);
            self.h_hotplug_event = h;
        }
    }

    /// The armed event object's keep and handle.
    fn arm_event<H: Host>(&self, rm: &R, kind: EventKind, host: &H) -> Option<(R::EventKeep, u32)> {
        let notify_index = kind.notify_index();
        let target = rm.event_target(self.index, kind)?;
        let h_client = self.call.h_client();
        let mut ev = abi::Nv0005AllocParams {
            h_parent_client: h_client,
            h_src_resource: self.h_subdev,
            h_class: target.class,
            notify_index,
            data: target.data,
        };
        // SAFETY: `target.keep` (what `data` points to) is kept in this `Gpu` until it drops,
        // which is after the event object is freed: with the client (`Session`'s drop) or with
        // the subdevice (`Gpu::release`), or below.
        let h_event = match unsafe { self.call.alloc(self.h_subdev, target.class, Some(&mut ev)) } {
            Ok(h) => h,
            Err(st) => {
                host.log(
                    Level::Warn,
                    format_args!("GPU {:#x}: event {} allocation failed (status {:#x})", self.gpu_id, notify_index, st),
                );
                return None;
            }
        };
        let mut sn = abi::Nv2080CtrlEventSetNotificationParams::zeroed();
        sn.event = notify_index;
        sn.action = abi::NV2080_CTRL_EVENT_SET_NOTIFICATION_ACTION_REPEAT;
        let st = self.control(self.h_subdev, abi::NV2080_CTRL_CMD_EVENT_SET_NOTIFICATION, &mut sn);
        if st != NV_OK {
            host.log(
                Level::Warn,
                format_args!("GPU {:#x}: enabling event {} failed (status {:#x})", self.gpu_id, notify_index, st),
            );
            self.call.free(self.h_subdev, h_event);
            return None;
        }
        Some((target.keep, h_event))
    }

    /// Frees this GPU's own objects and closes it (set-up failure; the session's drop frees the
    /// client instead).
    pub(super) fn release(&mut self, rm: &R) {
        if self.h_subdev != 0 {
            self.call.free(self.h_device, self.h_subdev);
        }
        if self.owns_device {
            // Frees the display object with it.
            self.call.free(self.call.h_client(), self.h_device);
        }
        rm.close_gpu(self.gpu_id);
    }
}

/// [`AuxBackend`] of one display; see [`Gpu::aux`]. Refuses transactions outside 1..=16 bytes
/// and writes outside the CEC tunneling block (rule 1, [`dpcd::writable`]) without calling RM.
pub(crate) struct GpuAux<'a, R: RmClient, K: Clock> {
    gpu: &'a Gpu<R>,
    display_id: u32,
    clock: &'a K,
}

impl<R: RmClient, K: Clock> AuxBackend for GpuAux<'_, R, K> {
    fn xfer(&mut self, write: bool, addr: u32, data: &mut [u8]) -> AuxReply {
        self.gpu.aux_xfer(self.display_id, write, addr, data)
    }

    fn sleep_us(&mut self, us: u32) {
        self.clock.sleep_us(us);
    }
}
