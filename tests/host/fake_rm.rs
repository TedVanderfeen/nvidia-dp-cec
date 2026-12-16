// SPDX-License-Identifier: GPL-2.0-or-later
//! Fake RM client: a scripted model of the RM objects and controls the shared RM code uses
//! (`shared/rm`), behind `RmClient`/`RmCall`. It checks the call-path contract of design §7.1:
//! one RM call at a time (a nested call panics), RM-chosen handles, statuses as RM's, freeing an
//! object frees its children and freeing the client frees everything. AUX transactions go to the
//! display's DPCD fake ([`Fake`]), which panics on transactions that break AGENTS.md rules 1-2;
//! so does this fake on a transaction over 16 bytes. `GET_EDID_V2` without `COPY_CACHE_YES` (a
//! DDC read, F10) panics too.
//!
//! The system control ids follow the configured driver major, from the fake's own table of what
//! the headers say ([`system_ctrl_ids`]), not from the production code's
//! [`SystemCtrl::for_major`]: the other branch's ids get `NV_ERR_NOT_SUPPORTED`, as RM refuses an
//! unknown control. (Before 555, `0x730108` is in fact `GET_SCANLINE`, which RM would run; the
//! tests assert that the other branch's ids are never sent.)
//!
//! Where RM's behaviour is visible to the shared code, the fake follows NVIDIA's sources
//! (open-gpu-kernel-modules 620.85.02): `NV01_FREE` ignores `hObjectParent` (`entry_points.c`
//! `_nv01FreeWithSecInfo`); a client may allocate a second `NV01_DEVICE_0` for an instance it
//! already has (`device.c`, refused only under vGPU); `SET_NOTIFICATION` needs an event object
//! under the subdevice and keeps one action per subdevice and notifier, refusing to arm one that
//! is armed (`subdevice_ctrl_event_kernel.c`, `NV_ERR_INVALID_STATE`).

use std::any::type_name;
use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::mem::{size_of, MaybeUninit};
use std::rc::Rc;

use crate::fake::Fake;
use crate::shared::attach::MAX_GPUS;
use crate::shared::aux::AuxBackend;
use crate::shared::rm::abi::*;
use crate::shared::rm::session::Session;
use crate::shared::rm::{EventKind, EventTarget, RmCall, RmClient};

/// The fake client's handle.
pub(crate) const H_CLIENT: u32 = 0xc1d0_0001;
/// The class [`FakeRm::event_target`] names: `NV01_EVENT_OS_EVENT` (`nvos.h`), as the daemon.
pub(crate) const FAKE_EVENT_CLASS: u32 = 0x0000_0079;
pub(crate) const NV_ERR_INVALID_CLASS: u32 = 0x0000_0022;
pub(crate) const NV_ERR_INVALID_OBJECT_HANDLE: u32 = 0x0000_0033;
pub(crate) const NV_ERR_NOT_SUPPORTED: u32 = 0x0000_0056;
pub(crate) const NV_ERR_INVALID_STATE: u32 = 0x0000_0040;
/// `NV2080_CTRL_EVENT_SET_NOTIFICATION_ACTION_DISABLE` and `_SINGLE` (`ctrl2080event.h`).
const ACTION_DISABLE: u32 = 0;
const ACTION_SINGLE: u32 = 1;
/// `NV0073_CTRL_SPECIFIC_OR_PROTOCOL_SOR_SINGLE_TMDS_A`: an HDMI/DVI output, not DP.
pub(crate) const OR_PROTOCOL_TMDS_A: u32 = 0x0000_0001;
/// What [`FakeRm::open_gpu`] returns for an unknown or refused GPU: `-ENODEV`.
pub(crate) const OPEN_GPU_ERR: i32 = -19;

/// `NV0073_CTRL_CMD_SYSTEM_GET_SUPPORTED` and `_GET_CONNECT_STATE` of driver major `major`, as
/// `ctrl0073system.h` defines them: `0x730120`/`0x730122` at 535.43.02 … 550.163.01,
/// `0x730107`/`0x730108` from 555.42.02 (F64). Independent of the production table, which the
/// tests check against it.
pub(crate) const fn system_ctrl_ids(major: u32) -> (u32, u32) {
    if major < 555 {
        (0x0073_0120, 0x0073_0122)
    } else {
        (0x0073_0107, 0x0073_0108)
    }
}

/// One display output of a fake GPU.
pub(crate) struct FakeDisplay {
    /// RM display id, one bit.
    pub(crate) id: u32,
    pub(crate) connected: bool,
    /// `OR_GET_INFO` protocol: SOR DP A for DisplayPort, [`OR_PROTOCOL_TMDS_A`] for HDMI.
    pub(crate) protocol: u32,
    /// RM's cached EDID (empty: none).
    pub(crate) edid: Vec<u8>,
    /// The display's DPCD behind its AUX channel.
    pub(crate) dpcd: Fake,
}

impl FakeDisplay {
    /// A connected DisplayPort display with a zeroed DPCD and no EDID.
    pub(crate) fn dp(id: u32) -> Self {
        FakeDisplay { id, connected: true, protocol: NV0073_CTRL_SPECIFIC_OR_PROTOCOL_SOR_DP_A, edid: Vec::new(), dpcd: Fake::zeroed() }
    }
}

/// One fake GPU.
pub(crate) struct FakeGpu {
    pub(crate) gpu_id: u32,
    /// `GET_ID_INFO_V2`; GPUs with the same device instance share one RM device (SLI).
    pub(crate) device_instance: u32,
    pub(crate) sub_device_instance: u32,
    /// `GET_PCI_INFO`: domain, bus, slot.
    pub(crate) pci: (u32, u16, u16),
    /// False: RM refuses `NV04_DISPLAY_COMMON` under its device (`NV_ERR_NOT_SUPPORTED`).
    pub(crate) has_display: bool,
    pub(crate) displays: Vec<FakeDisplay>,
}

impl FakeGpu {
    /// GPU `gpu_id` alone on device `device_instance`, at `0000:<bus>:00.0`, with a display
    /// engine and no displays.
    pub(crate) fn new(gpu_id: u32, device_instance: u32, bus: u16) -> Self {
        FakeGpu { gpu_id, device_instance, sub_device_instance: 0, pci: (0, bus, 0), has_display: true, displays: Vec::new() }
    }
}

/// Which call path a call came through.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Path {
    /// The [`FakeRm`] itself (kernel: the client stack).
    Client,
    /// An opened GPU's call path ([`FakeGpuCall`]), by RM GPU id.
    Gpu(u32),
}

/// One call, in order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Call {
    Control { path: Path, h_object: u32, cmd: u32, status: u32 },
    Alloc { path: Path, h_parent: u32, class: u32, result: Result<u32, u32> },
    Free { path: Path, h_parent: u32, h_object: u32, status: u32 },
    OpenGpu(u32),
    CloseGpu(u32),
}

/// An allocated RM object.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Obj {
    pub(crate) parent: u32,
    pub(crate) class: u32,
    /// `NV01_DEVICE_0`: its device instance; `NV20_SUBDEVICE_0`: its subdevice instance.
    pub(crate) instance: u32,
    /// Event objects: `NV0005_ALLOC_PARAMETERS.notify_index`.
    pub(crate) notify_index: u32,
    /// Event objects: `NV0005_ALLOC_PARAMETERS.data`.
    pub(crate) data: u64,
    /// Event objects: `SET_NOTIFICATION` with `ACTION_REPEAT` is in force for its notifier on
    /// its subdevice.
    pub(crate) armed: bool,
}

/// What a failure injection matches.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Op {
    /// A control command.
    Control(u32),
    /// An allocation of a class.
    Alloc(u32),
}

/// The fake's whole state, shared by the client and its GPU call paths.
pub(crate) struct State {
    pub(crate) major: u32,
    pub(crate) gpus: Vec<FakeGpu>,
    /// What `gpu_ids` lists (GPUs attach later than they exist, D21).
    pub(crate) attached: Vec<u32>,
    /// `gpu_ids` fails with this status.
    pub(crate) gpu_ids_status: Option<u32>,
    /// `open_gpu` refuses these GPU ids.
    pub(crate) open_refused: Vec<u32>,
    /// The negative errno `open_gpu` refuses with (default [`OPEN_GPU_ERR`]).
    pub(crate) open_refused_with: i32,
    /// GPUs opened and not closed.
    pub(crate) open: Vec<u32>,
    /// `event_target` has nothing for these (GPU index, kind).
    pub(crate) no_events: Vec<(usize, EventKind)>,
    /// Persistent failures: the operation gets this status.
    pub(crate) fail: BTreeMap<Op, u32>,
    pub(crate) objects: BTreeMap<u32, Obj>,
    /// `SET_NOTIFICATION` actions other than `DISABLE`, by (subdevice handle, notifier).
    pub(crate) notify_actions: BTreeMap<(u32, u32), u32>,
    pub(crate) client_freed: bool,
    pub(crate) calls: Vec<Call>,
    next_handle: u32,
    in_call: bool,
}

/// The fake RM client. Clones share one state.
#[derive(Clone)]
pub(crate) struct FakeRm {
    pub(crate) state: Rc<RefCell<State>>,
    /// Live [`FakeKeep`]s (event objects' kept data not yet dropped).
    pub(crate) keeps: Rc<Cell<u32>>,
}

/// The call path of one opened GPU (`RmClient::Gpu`).
pub(crate) struct FakeGpuCall {
    rm: FakeRm,
    gpu_id: u32,
}

/// What an event object keeps alive (`RmClient::EventKeep`); counts itself in [`FakeRm::keeps`].
pub(crate) struct FakeKeep(Rc<Cell<u32>>);

impl Drop for FakeKeep {
    fn drop(&mut self) {
        self.0.set(self.0.get() - 1);
    }
}

impl FakeRm {
    /// A client of driver major `major` with these GPUs, all attached.
    pub(crate) fn new(major: u32, gpus: Vec<FakeGpu>) -> Self {
        let attached = gpus.iter().map(|g| g.gpu_id).collect();
        FakeRm {
            state: Rc::new(RefCell::new(State {
                major,
                gpus,
                attached,
                gpu_ids_status: None,
                open_refused: Vec::new(),
                open_refused_with: OPEN_GPU_ERR,
                open: Vec::new(),
                no_events: Vec::new(),
                fail: BTreeMap::new(),
                objects: BTreeMap::new(),
                notify_actions: BTreeMap::new(),
                client_freed: false,
                calls: Vec::new(),
                next_handle: 0xcaf0_0001,
                in_call: false,
            })),
            keeps: Rc::new(Cell::new(0)),
        }
    }

    /// A session of this client with no GPU set up yet, built in place as the shells do (design
    /// §7.3).
    pub(crate) fn session(&self) -> Box<Session<FakeRm>> {
        let mut b: Box<MaybeUninit<Session<FakeRm>>> = Box::new(MaybeUninit::uninit());
        // SAFETY: `b` is room for one session; `init_at` initialises all of it, so the cast box
        // owns an initialised value.
        unsafe {
            Session::init_at(b.as_mut_ptr(), self.clone());
            Box::from_raw(Box::into_raw(b).cast::<Session<FakeRm>>())
        }
    }

    /// Mutable access to the state, e.g. to plug a display or script a DPCD.
    pub(crate) fn with<T>(&self, f: impl FnOnce(&mut State) -> T) -> T {
        f(&mut self.state.borrow_mut())
    }

    /// Every call so far.
    pub(crate) fn calls(&self) -> Vec<Call> {
        self.state.borrow().calls.clone()
    }

    /// Forgets the calls so far.
    pub(crate) fn clear_calls(&self) {
        self.state.borrow_mut().calls.clear();
    }

    /// Number of controls `cmd` so far.
    pub(crate) fn controls(&self, cmd: u32) -> usize {
        self.state.borrow().calls.iter().filter(|c| matches!(c, Call::Control { cmd: c, .. } if *c == cmd)).count()
    }

    /// `op` fails with `status` until [`FakeRm::heal`].
    pub(crate) fn fail(&self, op: Op, status: u32) {
        self.state.borrow_mut().fail.insert(op, status);
    }

    /// `op` works again.
    pub(crate) fn heal(&self, op: Op) {
        self.state.borrow_mut().fail.remove(&op);
    }

    /// Live objects of `class`.
    pub(crate) fn objects_of(&self, class: u32) -> Vec<(u32, Obj)> {
        self.state.borrow().objects.iter().filter(|(_, o)| o.class == class).map(|(&h, &o)| (h, o)).collect()
    }

    fn enter(&self) {
        let mut s = self.state.borrow_mut();
        assert!(!s.in_call, "RM call inside an RM call (one call at a time, rule 2)");
        assert!(!s.client_freed, "RM call after the client was freed");
        s.in_call = true;
    }

    fn leave(&self) {
        self.state.borrow_mut().in_call = false;
    }

    fn do_control<P: RmParams>(&self, path: Path, h_object: u32, cmd: u32, params: &mut P) -> u32 {
        self.enter();
        let status = {
            let mut s = self.state.borrow_mut();
            let status = match s.fail.get(&Op::Control(cmd)) {
                Some(&st) => st,
                None => s.control(h_object, cmd, params),
            };
            s.calls.push(Call::Control { path, h_object, cmd, status });
            status
        };
        self.leave();
        status
    }

    fn do_alloc<P: RmParams>(&self, path: Path, h_parent: u32, class: u32, params: Option<&mut P>) -> Result<u32, u32> {
        self.enter();
        let result = {
            let mut s = self.state.borrow_mut();
            let result = match s.fail.get(&Op::Alloc(class)) {
                Some(&st) => Err(st),
                None => s.alloc(h_parent, class, params),
            };
            s.calls.push(Call::Alloc { path, h_parent, class, result });
            result
        };
        self.leave();
        result
    }

    fn do_free(&self, path: Path, h_parent: u32, h_object: u32) -> u32 {
        self.enter();
        let status = {
            let mut s = self.state.borrow_mut();
            let status = s.free(h_parent, h_object);
            s.calls.push(Call::Free { path, h_parent, h_object, status });
            status
        };
        self.leave();
        status
    }
}

/// `params` as the struct `T` that `cmd`/`class` takes; panics if the caller passed another.
fn cast<P, T>(params: &mut P) -> &mut T {
    assert_eq!(type_name::<P>(), type_name::<T>(), "wrong parameter struct");
    assert_eq!(size_of::<P>(), size_of::<T>());
    // SAFETY: `P` is `T` (same type name and size, both `RmParams` mirrors).
    unsafe { &mut *(params as *mut P).cast::<T>() }
}

impl State {
    fn handle(&mut self) -> u32 {
        let h = self.next_handle;
        self.next_handle += 1;
        h
    }

    fn gpu_by_id(&mut self, gpu_id: u32) -> Option<&mut FakeGpu> {
        self.gpus.iter_mut().find(|g| g.gpu_id == gpu_id)
    }

    /// The GPU a display control on `h_disp` with `sub_device_instance` addresses.
    fn disp_gpu(&mut self, h_disp: u32, sub_device_instance: u32) -> Option<&mut FakeGpu> {
        let disp = *self.objects.get(&h_disp)?;
        if disp.class != NV04_DISPLAY_COMMON {
            return None;
        }
        let device = self.objects.get(&disp.parent)?.instance;
        self.gpus.iter_mut().find(|g| g.device_instance == device && g.sub_device_instance == sub_device_instance)
    }

    fn display(&mut self, h_disp: u32, sub_device_instance: u32, display_id: u32) -> Option<&mut FakeDisplay> {
        self.disp_gpu(h_disp, sub_device_instance)?.displays.iter_mut().find(|d| d.id == display_id)
    }

    fn control<P: RmParams>(&mut self, h_object: u32, cmd: u32, params: &mut P) -> u32 {
        let (get_supported, get_connect_state) = system_ctrl_ids(self.major);
        let target = if h_object == H_CLIENT { None } else { self.objects.get(&h_object).copied() };
        if h_object != H_CLIENT && target.is_none() {
            return NV_ERR_INVALID_OBJECT_HANDLE;
        }
        match cmd {
            NV0000_CTRL_CMD_GPU_GET_ID_INFO_V2 if h_object == H_CLIENT => {
                let p: &mut Nv0000CtrlGpuGetIdInfoV2Params = cast(params);
                let Some(g) = self.gpu_by_id(p.gpu_id) else { return NV_ERR_INVALID_ARGUMENT };
                p.device_instance = g.device_instance;
                p.sub_device_instance = g.sub_device_instance;
                NV_OK
            }
            NV0000_CTRL_CMD_GPU_GET_PCI_INFO if h_object == H_CLIENT => {
                let p: &mut Nv0000CtrlGpuGetPciInfoParams = cast(params);
                let Some(g) = self.gpu_by_id(p.gpu_id) else { return NV_ERR_INVALID_ARGUMENT };
                (p.domain, p.bus, p.slot) = g.pci;
                NV_OK
            }
            c if c == get_supported => {
                let p: &mut Nv0073CtrlSystemGetSupportedParams = cast(params);
                let Some(g) = self.disp_gpu(h_object, p.sub_device_instance) else { return NV_ERR_INVALID_ARGUMENT };
                p.display_mask = g.displays.iter().fold(0, |m, d| m | d.id);
                NV_OK
            }
            c if c == get_connect_state => {
                let p: &mut Nv0073CtrlSystemGetConnectStateParams = cast(params);
                let Some(g) = self.disp_gpu(h_object, p.sub_device_instance) else { return NV_ERR_INVALID_ARGUMENT };
                let connected = g.displays.iter().filter(|d| d.connected).fold(0, |m, d| m | d.id);
                p.display_mask &= connected;
                NV_OK
            }
            NV0073_CTRL_CMD_SPECIFIC_OR_GET_INFO => {
                let p: &mut Nv0073CtrlSpecificOrGetInfoParams = cast(params);
                let Some(d) = self.display(h_object, p.sub_device_instance, p.display_id) else { return NV_ERR_INVALID_ARGUMENT };
                p.type_ = NV0073_CTRL_SPECIFIC_OR_TYPE_SOR;
                p.protocol = d.protocol;
                NV_OK
            }
            NV0073_CTRL_CMD_SPECIFIC_GET_EDID_V2 => {
                let p: &mut Nv0073CtrlSpecificGetEdidV2Params = cast(params);
                assert_ne!(p.flags & NV0073_CTRL_SPECIFIC_GET_EDID_FLAGS_COPY_CACHE_YES, 0, "EDID read without COPY_CACHE (F10)");
                let Some(d) = self.display(h_object, p.sub_device_instance, p.display_id) else { return NV_ERR_INVALID_ARGUMENT };
                let n = d.edid.len().min(p.buffer_size as usize).min(p.edid_buffer.len());
                p.edid_buffer[..n].copy_from_slice(&d.edid[..n]);
                p.buffer_size = n as u32;
                NV_OK
            }
            NV0073_CTRL_CMD_DP_AUXCH_CTRL => {
                let p: &mut Nv0073CtrlDpAuxchCtrlParams = cast(params);
                let len = p.size as usize + 1;
                assert!(len <= NV0073_CTRL_DP_AUXCH_MAX_DATA_SIZE, "AUX transaction of {len} bytes (rule 2)");
                assert_ne!(p.cmd & NV0073_CTRL_DP_AUXCH_CMD_TYPE_AUX, 0, "not a native AUX transaction");
                // REQ_TYPE is bits 1:0; WRITE_STATUS (2) applies to I2C only.
                let write = match p.cmd & 3 {
                    NV0073_CTRL_DP_AUXCH_CMD_REQ_TYPE_WRITE => true,
                    NV0073_CTRL_DP_AUXCH_CMD_REQ_TYPE_READ => false,
                    t => panic!("AUX request type {t} on a native transaction"),
                };
                let Some(d) = self.display(h_object, p.sub_device_instance, p.display_id) else { return NV_ERR_INVALID_ARGUMENT };
                let mut data = p.data;
                let r = d.dpcd.xfer(write, p.addr, &mut data[..len]);
                if !write {
                    p.data = data;
                }
                p.reply_type = r.reply_type;
                p.size = r.done;
                p.retry_time_ms = r.retry_ms;
                r.status
            }
            NV2080_CTRL_CMD_EVENT_SET_NOTIFICATION => {
                if target.map(|o| o.class) != Some(NV20_SUBDEVICE_0) {
                    return NV_ERR_NOT_SUPPORTED;
                }
                let p: &mut Nv2080CtrlEventSetNotificationParams = cast(params);
                let (event, action) = (p.event, p.action);
                // RM's notification list exists once an event object is under the subdevice.
                if !self.objects.values().any(|o| o.parent == h_object && o.class == FAKE_EVENT_CLASS) {
                    return NV_ERR_INVALID_STATE;
                }
                match action {
                    ACTION_DISABLE => {
                        self.notify_actions.remove(&(h_object, event));
                    }
                    ACTION_SINGLE | NV2080_CTRL_EVENT_SET_NOTIFICATION_ACTION_REPEAT => {
                        // Only a disabled notifier can be armed.
                        if self.notify_actions.contains_key(&(h_object, event)) {
                            return NV_ERR_INVALID_STATE;
                        }
                        self.notify_actions.insert((h_object, event), action);
                    }
                    _ => return NV_ERR_INVALID_ARGUMENT,
                }
                let armed = action == NV2080_CTRL_EVENT_SET_NOTIFICATION_ACTION_REPEAT;
                for o in self.objects.values_mut() {
                    if o.parent == h_object && o.notify_index == event && o.class == FAKE_EVENT_CLASS {
                        o.armed = armed;
                    }
                }
                NV_OK
            }
            _ => NV_ERR_NOT_SUPPORTED,
        }
    }

    fn alloc<P: RmParams>(&mut self, h_parent: u32, class: u32, params: Option<&mut P>) -> Result<u32, u32> {
        let parent = if h_parent == H_CLIENT { None } else { Some(*self.objects.get(&h_parent).ok_or(NV_ERR_INVALID_OBJECT_HANDLE)?) };
        let mut obj = Obj { parent: h_parent, class, instance: 0, notify_index: 0, data: 0, armed: false };
        match class {
            NV01_DEVICE_0 => {
                if parent.is_some() {
                    return Err(NV_ERR_INVALID_ARGUMENT);
                }
                let p: &mut Nv0080AllocParams = cast(params.ok_or(NV_ERR_INVALID_ARGUMENT)?);
                let dev = p.device_id;
                if !self.gpus.iter().any(|g| g.device_instance == dev) {
                    return Err(NV_ERR_INVALID_ARGUMENT);
                }
                obj.instance = dev;
            }
            NV04_DISPLAY_COMMON => {
                let dev = match parent {
                    Some(o) if o.class == NV01_DEVICE_0 => o.instance,
                    _ => return Err(NV_ERR_INVALID_ARGUMENT),
                };
                if !self.gpus.iter().any(|g| g.device_instance == dev && g.has_display) {
                    return Err(NV_ERR_NOT_SUPPORTED);
                }
            }
            NV20_SUBDEVICE_0 => {
                let dev = match parent {
                    Some(o) if o.class == NV01_DEVICE_0 => o.instance,
                    _ => return Err(NV_ERR_INVALID_ARGUMENT),
                };
                let p: &mut Nv2080AllocParams = cast(params.ok_or(NV_ERR_INVALID_ARGUMENT)?);
                let sub = p.sub_device_id;
                if !self.gpus.iter().any(|g| g.device_instance == dev && g.sub_device_instance == sub) {
                    return Err(NV_ERR_INVALID_ARGUMENT);
                }
                obj.instance = sub;
            }
            FAKE_EVENT_CLASS => {
                if parent.map(|o| o.class) != Some(NV20_SUBDEVICE_0) {
                    return Err(NV_ERR_INVALID_ARGUMENT);
                }
                let p: &mut Nv0005AllocParams = cast(params.ok_or(NV_ERR_INVALID_ARGUMENT)?);
                assert_eq!(p.h_class, class, "NV0005 hClass differs from the allocated class");
                assert_eq!(p.h_src_resource, h_parent, "NV0005 hSrcResource is not the parent subdevice");
                obj.notify_index = p.notify_index;
                obj.data = p.data;
            }
            _ => return Err(NV_ERR_INVALID_CLASS),
        }
        let h = self.handle();
        self.objects.insert(h, obj);
        Ok(h)
    }

    /// `NV01_FREE`: RM looks the object up by client and handle only; `h_parent` is ignored.
    fn free(&mut self, _h_parent: u32, h_object: u32) -> u32 {
        if h_object == H_CLIENT {
            self.objects.clear();
            self.notify_actions.clear();
            self.client_freed = true;
            return NV_OK;
        }
        if !self.objects.contains_key(&h_object) {
            return NV_ERR_INVALID_OBJECT_HANDLE;
        }
        let mut gone = vec![h_object];
        while let Some(h) = gone.pop() {
            self.objects.remove(&h);
            self.notify_actions.retain(|&(sub, _), _| sub != h);
            gone.extend(self.objects.iter().filter(|(_, o)| o.parent == h).map(|(&c, _)| c));
        }
        NV_OK
    }
}

impl RmCall for FakeRm {
    fn h_client(&self) -> u32 {
        H_CLIENT
    }

    fn control<P: RmParams>(&self, h_object: u32, cmd: u32, params: &mut P) -> u32 {
        self.do_control(Path::Client, h_object, cmd, params)
    }

    unsafe fn alloc<P: RmParams>(&self, h_parent: u32, class: u32, params: Option<&mut P>) -> Result<u32, u32> {
        self.do_alloc(Path::Client, h_parent, class, params)
    }

    fn free(&self, h_parent: u32, h_object: u32) -> u32 {
        self.do_free(Path::Client, h_parent, h_object)
    }
}

impl RmCall for FakeGpuCall {
    fn h_client(&self) -> u32 {
        H_CLIENT
    }

    fn control<P: RmParams>(&self, h_object: u32, cmd: u32, params: &mut P) -> u32 {
        self.rm.do_control(Path::Gpu(self.gpu_id), h_object, cmd, params)
    }

    unsafe fn alloc<P: RmParams>(&self, h_parent: u32, class: u32, params: Option<&mut P>) -> Result<u32, u32> {
        self.rm.do_alloc(Path::Gpu(self.gpu_id), h_parent, class, params)
    }

    fn free(&self, h_parent: u32, h_object: u32) -> u32 {
        self.rm.do_free(Path::Gpu(self.gpu_id), h_parent, h_object)
    }
}

impl RmClient for FakeRm {
    type Gpu = FakeGpuCall;
    type EventKeep = FakeKeep;

    fn driver_major(&self) -> u32 {
        self.state.borrow().major
    }

    fn gpu_ids(&self, out: &mut [u32; MAX_GPUS]) -> Result<usize, u32> {
        let s = self.state.borrow();
        if let Some(st) = s.gpu_ids_status {
            return Err(st);
        }
        let n = s.attached.len().min(MAX_GPUS);
        out[..n].copy_from_slice(&s.attached[..n]);
        Ok(n)
    }

    fn open_gpu(&self, gpu_id: u32) -> Result<FakeGpuCall, i32> {
        let mut s = self.state.borrow_mut();
        s.calls.push(Call::OpenGpu(gpu_id));
        if s.open_refused.contains(&gpu_id) {
            return Err(s.open_refused_with);
        }
        if !s.gpus.iter().any(|g| g.gpu_id == gpu_id) {
            return Err(OPEN_GPU_ERR);
        }
        assert!(!s.open.contains(&gpu_id), "GPU {gpu_id:#x} opened twice");
        s.open.push(gpu_id);
        Ok(FakeGpuCall { rm: self.clone(), gpu_id })
    }

    fn close_gpu(&self, gpu_id: u32) {
        let mut s = self.state.borrow_mut();
        s.calls.push(Call::CloseGpu(gpu_id));
        let i = s.open.iter().position(|&g| g == gpu_id).unwrap_or_else(|| panic!("GPU {gpu_id:#x} closed but not open"));
        s.open.remove(i);
    }

    fn event_target(&self, gpu: usize, kind: EventKind) -> Option<EventTarget<FakeKeep>> {
        if self.state.borrow().no_events.contains(&(gpu, kind)) {
            return None;
        }
        self.keeps.set(self.keeps.get() + 1);
        Some(EventTarget { class: FAKE_EVENT_CLASS, data: (gpu as u64) << 8 | u64::from(kind.notify_index()), keep: FakeKeep(self.keeps.clone()) })
    }
}
