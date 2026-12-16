// SPDX-License-Identifier: GPL-2.0-or-later

//! NVIDIA RM through `/dev/nvidiactl`: [`IoctlRm`], the daemon's [`RmClient`], whose
//! calls are `NV_ESC_RM_CONTROL`/`ALLOC`/`FREE` ioctls (NVOS54/64/00, `crate::rm::abi`), plus the
//! ioctl-only ABI: card info, the RM API version check, GPU attach, `/dev/nvidiaN` registration
//! and OS events (AGENTS.md rule 4).
//!
//! Declarations mirror NVIDIA open-gpu-kernel-modules (MIT); paths are relative to that tree.
//! Every struct here is byte-identical in tags 535.247.01, 550.163.01, 570.195.03, 580.105.08,
//! 590.48.01 and 620.85.02 (tracker F3, D15). `NVOS64_PARAMETERS` gained `paramsSize` in
//! 535.43.02, so 535 is the minimum driver branch ([`MIN_DRIVER_MAJOR`]).
//! Layouts are LP64 (x86_64, aarch64); every struct has a size assertion.
//!
//! The service starts while nvidia-modprobe may still be creating the device nodes
//! (`/dev/nvidiactl`, then each `/dev/nvidiaN`): with a [`NodeWait`] budget, every node the RM
//! set-up opens is retried while it doesn't exist yet ([`NodeWait::open`]). A failed open says
//! whether it is permanent or worth a restart ([`OpenError`], serio design §7.3).
//!
//! Every `NV_ESC_RM_CONTROL` that returns is counted by kind ([`rm_calls`], serio design §6.2):
//! `run -v` logs them per minute, and the holder's daemon gate waits for one (§3.3).

use std::cell::Cell;
use std::fs::{File, OpenOptions};
use std::io::{self, BufRead, BufReader};
use std::mem::{offset_of, size_of};
use std::os::fd::{AsRawFd, RawFd};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};

use crate::cmd::Card;
use crate::exit;
use crate::attach::MAX_GPUS;
use crate::host::{log, Host, Level, PciAddr, UserHost};
use crate::rm::abi::{
    Nvos00Params, Nvos54Params, Nvos64Params, RmParams, SystemCtrl, NV0073_CTRL_CMD_DP_AUXCH_CTRL,
    NV0073_CTRL_CMD_SPECIFIC_GET_EDID_V2, NV_OK,
};
use crate::rm::{EventKind, EventTarget, RmCall, RmClient, EINTR};
use crate::sys;
use crate::version::driver_version;

// asm-generic/ioctl.h encoding (x86_64, arm64): dir << 30 | size << 16 | type << 8 | nr.
const IOC_WRITE: u32 = 1;
const IOC_READ: u32 = 2;

/// `_IOC(dir, ty, nr, size)`.
const fn ioc(dir: u32, ty: u8, nr: u32, size: usize) -> u32 {
    (dir << 30) | ((size as u32) << 16) | ((ty as u32) << 8) | nr
}

/// Why [`IoctlRm::open`] failed (logged), as `run`'s exit code says it (serio design §7.3).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum OpenError {
    /// A SIGINT or SIGTERM ended the wait for the device nodes.
    Stopped,
    /// This system can't be served: no NVIDIA driver, a driver older than
    /// [`MIN_DRIVER_MAJOR`] or with an RM ABI the daemon doesn't know, no NVIDIA GPU listed.
    Permanent,
    /// Not ready yet: a device node still missing after the wait (or refused by a cgroup device
    /// rule made before the driver registered its major), the GPU attach or the RM client failed.
    Transient,
}

impl OpenError {
    /// `run`'s exit code.
    pub(crate) fn exit_code(self) -> u8 {
        match self {
            OpenError::Stopped => exit::STOPPED,
            OpenError::Permanent => exit::PERMANENT,
            OpenError::Transient => exit::TRANSIENT,
        }
    }
}

/// The RM controls counted by kind ([`rm_calls`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct RmCalls {
    /// `NV0073_CTRL_CMD_DP_AUXCH_CTRL`: one per AUX transaction.
    pub(crate) aux: u64,
    /// `NV0073_CTRL_CMD_SYSTEM_GET_CONNECT_STATE` of the running branch.
    pub(crate) connect_state: u64,
    /// `NV0073_CTRL_CMD_SPECIFIC_GET_EDID_V2`.
    pub(crate) edid: u64,
    /// Every other control.
    pub(crate) other: u64,
}

impl RmCalls {
    pub(crate) fn total(&self) -> u64 {
        self.aux + self.connect_state + self.edid + self.other
    }

    /// The calls since `earlier`, a reading of the same counters.
    pub(crate) fn since(&self, earlier: &RmCalls) -> RmCalls {
        RmCalls {
            aux: self.aux.wrapping_sub(earlier.aux),
            connect_state: self.connect_state.wrapping_sub(earlier.connect_state),
            edid: self.edid.wrapping_sub(earlier.edid),
            other: self.other.wrapping_sub(earlier.other),
        }
    }
}

/// Which of [`RmCalls`]' counters control `cmd` goes to: 0 AUX, 1 connect state, 2 EDID, 3
/// other. `connect_state` is the running branch's `GET_CONNECT_STATE` id (`SystemCtrl`).
pub(crate) fn call_kind(cmd: u32, connect_state: u32) -> usize {
    match cmd {
        NV0073_CTRL_CMD_DP_AUXCH_CTRL => 0,
        NV0073_CTRL_CMD_SPECIFIC_GET_EDID_V2 => 2,
        c if c == connect_state => 1,
        _ => 3,
    }
}

/// The counters of [`call_kind`]'s kinds; one process, one RM client at a time.
static CALLS: [AtomicU64; 4] = [AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0)];
/// The running branch's `GET_CONNECT_STATE` id, set by [`IoctlRm::open`].
static CONNECT_STATE_CMD: AtomicU32 = AtomicU32::new(0);

/// The RM controls that returned since the start, by kind.
pub(crate) fn rm_calls() -> RmCalls {
    let get = |i: usize| CALLS[i].load(Ordering::Relaxed);
    RmCalls { aux: get(0), connect_state: get(1), edid: get(2), other: get(3) }
}

/// The oldest driver branch whose ioctl ABI matches (module documentation).
pub(crate) const MIN_DRIVER_MAJOR: u32 = 535;

/// What [`RmCall::control`] returns when the ioctl itself failed (the errno is logged).
const RM_STATUS_CALL_FAILED: u32 = 0xffff_ffff;

/// How long the service waits for the NVIDIA device nodes at start-up, in all ([`NodeWait`]).
pub(crate) const NODE_WAIT_MS: u64 = 30_000;
/// How often a missing node is tried again.
pub(crate) const NODE_RETRY_MS: u64 = 250;

/// The start-up's wait for device nodes that don't exist yet: one deadline for every node, and
/// one log line when the waiting starts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct NodeWait {
    /// Retry a missing node until this time (the host's clock); None: never wait.
    until: Option<u64>,
    /// The "waiting" line was logged.
    announced: bool,
}

impl NodeWait {
    /// No waiting: a missing node fails at once (the read-only and debug commands).
    pub(crate) const NONE: NodeWait = NodeWait { until: None, announced: false };

    /// Wait for missing nodes until `until` ms on the host's clock.
    pub(crate) const fn until(until: u64) -> Self {
        NodeWait { until: Some(until), announced: false }
    }

    /// `open()` of the node at `path`, tried again every [`NODE_RETRY_MS`] while it fails with
    /// `ENOENT` and the deadline has not passed. Any other error (`EPERM` from a cgroup device
    /// rule made before nvidia.ko registered its major: systemd's restart makes a new one) and
    /// `ENOENT` past the deadline come back at once. A stop request (`stop`) between tries comes
    /// back as `ErrorKind::Interrupted`.
    pub(crate) fn open<T, H: Host>(
        &mut self,
        host: &H,
        stop: &dyn Fn() -> bool,
        path: &str,
        mut open: impl FnMut() -> io::Result<T>,
    ) -> io::Result<T> {
        loop {
            match open() {
                Err(e) if e.kind() == io::ErrorKind::NotFound => {
                    let now = host.now_ms();
                    let Some(until) = self.until.filter(|&t| now < t) else {
                        return Err(e);
                    };
                    if stop() {
                        return Err(io::ErrorKind::Interrupted.into());
                    }
                    if !self.announced {
                        self.announced = true;
                        host.log(
                            Level::Info,
                            format_args!(
                                "{path} does not exist yet; waiting up to {} s for the NVIDIA driver's device nodes",
                                (until - now).div_ceil(1000)
                            ),
                        );
                    }
                    host.sleep_us((NODE_RETRY_MS * 1000) as u32);
                }
                res => return res,
            }
        }
    }
}

/// Logs a failed open of `path`, unless a stop request ended it.
fn open_failed(path: &str, e: &io::Error) {
    if e.kind() != io::ErrorKind::Interrupted {
        log(Level::Err, format_args!("{path}: {e}"));
    }
}

/// [`open_failed`] for a device node of [`IoctlRm::open`]: a stop, or not there yet.
fn node_failed(path: &str, e: &io::Error) -> OpenError {
    open_failed(path, e);
    if e.kind() == io::ErrorKind::Interrupted {
        OpenError::Stopped
    } else {
        OpenError::Transient
    }
}

// src/nvidia/arch/nvalloc/unix/include/nv-ioctl-numbers.h
const NV_IOCTL_MAGIC: u8 = b'F';
const NV_IOCTL_BASE: u32 = 200;
const NV_ESC_CARD_INFO: u32 = NV_IOCTL_BASE;
const NV_ESC_REGISTER_FD: u32 = NV_IOCTL_BASE + 1;
const NV_ESC_ALLOC_OS_EVENT: u32 = NV_IOCTL_BASE + 6;
const NV_ESC_CHECK_VERSION_STR: u32 = NV_IOCTL_BASE + 10;
const NV_ESC_ATTACH_GPUS_TO_FD: u32 = NV_IOCTL_BASE + 12;

// src/nvidia/arch/nvalloc/unix/include/nv_escape.h
const NV_ESC_RM_FREE: u32 = 0x29;
const NV_ESC_RM_CONTROL: u32 = 0x2A;
const NV_ESC_RM_ALLOC: u32 = 0x2B;
const NV_ESC_RM_GET_EVENT_DATA: u32 = 0x52;

/// `NV_IOWR(nr, size)` (`kernel-open/common/inc/nv-ioctl-numbers.h`): `_IOWR('F', nr, size)`.
const fn nv_iowr(nr: u32, size: usize) -> u32 {
    ioc(IOC_READ | IOC_WRITE, NV_IOCTL_MAGIC, nr, size)
}

// Classes: src/common/sdk/nvidia/inc/nvos.h, src/nvidia/generated/g_allclasses.h

/// `NV01_ROOT_CLIENT`.
const NV01_ROOT_CLIENT: u32 = 0x0000_0041;
/// `NV01_EVENT_OS_EVENT`: RM signals a file (`data` = its fd) with `POLLIN`.
const NV01_EVENT_OS_EVENT: u32 = 0x0000_0079;

/// `nv_pci_info_t` (kernel-open/common/inc/nv-ioctl.h).
#[repr(C)]
#[derive(Clone, Copy)]
struct NvPciInfo {
    domain: u32,
    bus: u8,
    slot: u8,
    function: u8,
    vendor_id: u16,
    device_id: u16,
}
const _: () = {
    assert!(size_of::<NvPciInfo>() == 12);
    assert!(offset_of!(NvPciInfo, function) == 6);
    assert!(offset_of!(NvPciInfo, vendor_id) == 8);
    assert!(offset_of!(NvPciInfo, device_id) == 10);
};

/// `nv_ioctl_card_info_t` (kernel-open/common/inc/nv-ioctl.h).
#[repr(C)]
#[derive(Clone, Copy)]
struct NvIoctlCardInfo {
    valid: u8,
    pci_info: NvPciInfo,
    gpu_id: u32,
    interrupt_line: u16,
    reg_address: u64,
    reg_size: u64,
    fb_address: u64,
    fb_size: u64,
    minor_number: u32,
    dev_name: [u8; 10],
}
const _: () = {
    assert!(size_of::<NvIoctlCardInfo>() == 72);
    assert!(offset_of!(NvIoctlCardInfo, pci_info) == 4);
    assert!(offset_of!(NvIoctlCardInfo, gpu_id) == 16);
    assert!(offset_of!(NvIoctlCardInfo, minor_number) == 56);
};

const NO_CARD: NvIoctlCardInfo = NvIoctlCardInfo {
    valid: 0,
    pci_info: NvPciInfo { domain: 0, bus: 0, slot: 0, function: 0, vendor_id: 0, device_id: 0 },
    gpu_id: 0,
    interrupt_line: 0,
    reg_address: 0,
    reg_size: 0,
    fb_address: 0,
    fb_size: 0,
    minor_number: 0,
    dev_name: [0; 10],
};

/// `NV_RM_API_VERSION_STRING_LENGTH`, `NV_RM_API_VERSION_CMD_STRICT`,
/// `NV_RM_API_VERSION_REPLY_RECOGNIZED` (kernel-open/common/inc/nv-ioctl.h).
const NV_RM_API_VERSION_STRING_LENGTH: usize = 64;
const NV_RM_API_VERSION_CMD_STRICT: u32 = 0;
const NV_RM_API_VERSION_REPLY_RECOGNIZED: u32 = 1;

/// `nv_ioctl_rm_api_version_t`.
#[repr(C)]
struct NvIoctlRmApiVersion {
    cmd: u32,
    reply: u32,
    version_string: [u8; NV_RM_API_VERSION_STRING_LENGTH],
}
const _: () = assert!(size_of::<NvIoctlRmApiVersion>() == 72);

/// `nv_ioctl_register_fd_t`.
#[repr(C)]
struct NvIoctlRegisterFd {
    ctl_fd: i32,
}
const _: () = assert!(size_of::<NvIoctlRegisterFd>() == 4);

/// `nv_ioctl_alloc_os_event_t`: issued on the file to signal; `fd` names it in later
/// `NV01_EVENT_OS_EVENT` allocations.
#[repr(C)]
struct NvIoctlAllocOsEvent {
    h_client: u32,
    h_device: u32,
    fd: u32,
    status: u32,
}
const _: () = assert!(size_of::<NvIoctlAllocOsEvent>() == 16);

/// `NvUnixEvent` (src/common/sdk/nvidia/inc/nvos.h).
#[repr(C)]
struct NvUnixEvent {
    h_object: u32,
    notify_index: u32,
    info32: u32,
    info16: u16,
}
const _: () = {
    assert!(size_of::<NvUnixEvent>() == 16);
    assert!(offset_of!(NvUnixEvent, notify_index) == 4);
};

/// `NVOS41_PARAMETERS` (get event data, src/common/sdk/nvidia/inc/nvos.h).
#[repr(C)]
struct Nvos41Params {
    p_event: u64,
    more_events: u32,
    status: u32,
}
const _: () = {
    assert!(size_of::<Nvos41Params>() == 16);
    assert!(offset_of!(Nvos41Params, more_events) == 8);
    assert!(offset_of!(Nvos41Params, status) == 12);
};

/// `ioctl` with a typed argument.
fn nv_ioctl<T>(fd: RawFd, nr: u32, arg: &mut T) -> io::Result<()> {
    nv_ioctl_raw(fd, nr, (arg as *mut T).cast(), size_of::<T>())
}

/// `ioctl(fd, NV_IOWR(nr, size), arg)`.
fn nv_ioctl_raw(fd: RawFd, nr: u32, arg: *mut u8, size: usize) -> io::Result<()> {
    // SAFETY: `arg` points to `size` bytes (callers), the size the request encodes.
    unsafe { crate::sys::ioctl_ptr(fd, nv_iowr(nr, size), arg) }.map(drop)
}

/// The ioctl RM call path on `/dev/nvidiactl`: the client's and every GPU's.
#[derive(Clone, Copy)]
struct Calls {
    ctl: RawFd,
    h_client: u32,
}

impl Calls {
    fn control<P: RmParams>(self, h_object: u32, cmd: u32, params: &mut P) -> u32 {
        let mut p = Nvos54Params {
            h_client: self.h_client,
            h_object,
            cmd,
            flags: 0,
            params: (params as *mut P) as u64,
            params_size: size_of::<P>() as u32,
            status: 0,
        };
        let res = nv_ioctl(self.ctl, NV_ESC_RM_CONTROL, &mut p);
        CALLS[call_kind(cmd, CONNECT_STATE_CMD.load(Ordering::Relaxed))].fetch_add(1, Ordering::Relaxed);
        match res {
            Ok(()) => p.status,
            Err(e) => {
                log(Level::Err, format_args!("RM control {cmd:#010x}: ioctl failed: {e}"));
                RM_STATUS_CALL_FAILED
            }
        }
    }

    fn alloc<P: RmParams>(self, h_parent: u32, class: u32, params: Option<&mut P>) -> Result<u32, u32> {
        let (ptr, size) = match params {
            Some(p) => ((p as *mut P) as u64, size_of::<P>() as u32),
            None => (0, 0),
        };
        let mut p = Nvos64Params {
            h_root: self.h_client,
            h_object_parent: h_parent,
            h_object_new: 0,
            h_class: class,
            p_alloc_parms: ptr,
            p_rights_requested: 0,
            params_size: size,
            flags: 0,
            status: 0,
        };
        match nv_ioctl(self.ctl, NV_ESC_RM_ALLOC, &mut p) {
            Ok(()) if p.status == NV_OK => Ok(p.h_object_new),
            Ok(()) => Err(p.status),
            Err(e) => {
                log(Level::Err, format_args!("RM alloc class {class:#x}: ioctl failed: {e}"));
                Err(RM_STATUS_CALL_FAILED)
            }
        }
    }

    fn free(self, h_parent: u32, h_object: u32) -> u32 {
        let mut p = Nvos00Params { h_root: self.h_client, h_object_parent: h_parent, h_object_old: h_object, status: 0 };
        let st = match nv_ioctl(self.ctl, NV_ESC_RM_FREE, &mut p) {
            Ok(()) => p.status,
            Err(_) => RM_STATUS_CALL_FAILED,
        };
        if st != NV_OK {
            log(Level::Debug, format_args!("RM free {h_object:#x} failed (status {st:#x})"));
        }
        st
    }
}

/// An RM client on `/dev/nvidiactl`: driver version, RM API version check, card info, every
/// listed GPU attached to the fd (once per fd, nv.c 620.85.02), the client, and optionally OS
/// events on the same fd.
pub(crate) struct IoctlRm {
    ctl: File,
    h_client: u32,
    version: String,
    major: u32,
    /// Every GPU `NV_ESC_CARD_INFO` listed, and its `/dev/nvidiaN` minor.
    cards: Vec<Card>,
    minors: Vec<u32>,
    /// `NV_ESC_ALLOC_OS_EVENT` succeeded: event objects can name the fd.
    events: bool,
    /// The clock of the start-up's wait for device nodes, and that wait (`open_gpu` uses it too).
    host: UserHost,
    wait: Cell<NodeWait>,
}

/// One opened GPU: its `/dev/nvidiaN`, registered with the control fd, which carries its calls.
pub(crate) struct NvGpu {
    calls: Calls,
    _dev: File,
}

impl IoctlRm {
    /// Opens the RM (module documentation); `events`: also set up OS events (`run`). Missing
    /// device nodes are waited for as `wait` says, here and in [`RmClient::open_gpu`]; a SIGINT or
    /// SIGTERM ends the wait. Failures are logged, except a stop.
    pub(crate) fn open(host: &UserHost, events: bool, wait: NodeWait) -> Result<Self, OpenError> {
        let mut wait = wait;
        let (version, major) = read_driver_version(host, &mut wait)?;
        if major < MIN_DRIVER_MAJOR {
            host.log(
                Level::Err,
                format_args!("NVIDIA driver {version} is too old: {MIN_DRIVER_MAJOR} or newer is required"),
            );
            return Err(OpenError::Permanent);
        }
        CONNECT_STATE_CMD.store(SystemCtrl::for_major(major).get_connect_state, Ordering::Relaxed);
        const CTL: &str = "/dev/nvidiactl";
        let ctl = wait
            .open(host, &sys::terminated, CTL, || OpenOptions::new().read(true).write(true).open(CTL))
            .map_err(|e| node_failed(CTL, &e))?;
        let fd = ctl.as_raw_fd();

        let mut ver = NvIoctlRmApiVersion {
            cmd: NV_RM_API_VERSION_CMD_STRICT,
            reply: 0,
            version_string: [0; NV_RM_API_VERSION_STRING_LENGTH],
        };
        ver.version_string[..version.len()].copy_from_slice(version.as_bytes());
        let checked = nv_ioctl(fd, NV_ESC_CHECK_VERSION_STR, &mut ver);
        if checked.is_err() || ver.reply != NV_RM_API_VERSION_REPLY_RECOGNIZED {
            host.log(Level::Err, format_args!("RM API version check for {version} failed"));
            return Err(OpenError::Permanent);
        }

        let mut infos = [NO_CARD; MAX_GPUS];
        nv_ioctl(fd, NV_ESC_CARD_INFO, &mut infos).map_err(|e| {
            host.log(Level::Err, format_args!("card info: {e}"));
            OpenError::Permanent
        })?;
        let listed = infos.iter().filter(|c| c.valid != 0);
        let minors: Vec<u32> = listed.clone().map(|c| c.minor_number).collect();
        let cards: Vec<Card> = listed
            .map(|c| Card {
                gpu_id: c.gpu_id,
                pci: PciAddr {
                    domain: c.pci_info.domain,
                    bus: u32::from(c.pci_info.bus),
                    devfn: u32::from(c.pci_info.slot) << 3 | u32::from(c.pci_info.function & 7),
                },
                vendor_id: c.pci_info.vendor_id,
                device_id: c.pci_info.device_id,
            })
            .collect();
        if cards.is_empty() {
            host.log(Level::Err, format_args!("no NVIDIA GPU found"));
            return Err(OpenError::Permanent);
        }

        let mut ids: Vec<u32> = cards.iter().map(|c| c.gpu_id).collect();
        nv_ioctl_raw(fd, NV_ESC_ATTACH_GPUS_TO_FD, ids.as_mut_ptr().cast(), ids.len() * size_of::<u32>()).map_err(
            |e| {
                host.log(Level::Err, format_args!("attach GPUs: {e}"));
                OpenError::Transient
            },
        )?;

        let mut client = Nvos64Params {
            h_root: 0,
            h_object_parent: 0,
            h_object_new: 0,
            h_class: NV01_ROOT_CLIENT,
            p_alloc_parms: 0,
            p_rights_requested: 0,
            params_size: 0,
            flags: 0,
            status: 0,
        };
        let res = nv_ioctl(fd, NV_ESC_RM_ALLOC, &mut client);
        if res.is_err() || client.status != NV_OK {
            host.log(Level::Err, format_args!("RM client alloc failed (status {:#x})", client.status));
            return Err(OpenError::Transient);
        }
        let mut rm = IoctlRm {
            ctl,
            h_client: client.h_object_new,
            version,
            major,
            cards,
            minors,
            events: false,
            host: *host,
            wait: Cell::new(wait),
        };
        if events {
            rm.events = rm.alloc_os_event(host);
        }
        Ok(rm)
    }

    /// `NV_ESC_ALLOC_OS_EVENT` on the control fd; whether it worked (else: logged).
    fn alloc_os_event<H: Host>(&self, host: &H) -> bool {
        let fd = self.ctl.as_raw_fd();
        let mut os = NvIoctlAllocOsEvent { h_client: self.h_client, h_device: 0, fd: fd as u32, status: 0 };
        match nv_ioctl(fd, NV_ESC_ALLOC_OS_EVENT, &mut os) {
            Ok(()) if os.status == NV_OK => true,
            res => {
                let why = match res {
                    Err(e) => e.to_string(),
                    Ok(()) => "rejected".to_owned(),
                };
                host.log(Level::Err, format_args!("RM OS event setup failed: {why} (status {:#x})", os.status));
                false
            }
        }
    }

    fn calls(&self) -> Calls {
        Calls { ctl: self.ctl.as_raw_fd(), h_client: self.h_client }
    }

    /// The driver version, e.g. `620.85.02`.
    pub(crate) fn version(&self) -> &str {
        &self.version
    }

    /// Every GPU card info listed, usable or not (its PCI address from card info; Decision 3 = A
    /// has the RM set-up use `GET_PCI_INFO`, so this one is shown only for unusable GPUs).
    pub(crate) fn cards(&self) -> &[Card] {
        &self.cards
    }

    /// The fd RM signals with `POLLIN` when an event is queued; None without OS events (then it
    /// is never polled).
    pub(crate) fn event_fd(&self) -> Option<RawFd> {
        self.events.then(|| self.ctl.as_raw_fd())
    }

    /// Takes every queued RM event off the fd (`NV_ESC_RM_GET_EVENT_DATA` until no more); the
    /// kernel keeps each one until read. The notifications carry no display (F16); `gpu_of` maps
    /// an event's `hObject` (the handle of the event object it was posted for, `nv.c`
    /// `nvet->event.hObject`) to its GPU index (`Session::gpu_for_event`, design §9).
    pub(crate) fn drain_events(&self, gpu_of: impl Fn(u32) -> Option<usize>) -> Drained {
        let mut seen = Drained::default();
        loop {
            let mut ev = NvUnixEvent { h_object: 0, notify_index: 0, info32: 0, info16: 0 };
            let mut p = Nvos41Params { p_event: (&mut ev as *mut NvUnixEvent) as u64, more_events: 0, status: 0 };
            if nv_ioctl(self.ctl.as_raw_fd(), NV_ESC_RM_GET_EVENT_DATA, &mut p).is_err() || p.status != NV_OK {
                return seen;
            }
            let gpu = gpu_of(ev.h_object);
            if gpu.is_none() {
                log(
                    Level::Debug,
                    format_args!(
                        "event {} for unknown RM object {:#x}: counted for every GPU",
                        ev.notify_index, ev.h_object
                    ),
                );
            }
            seen.add(ev.notify_index, gpu);
            if p.more_events == 0 {
                return seen;
            }
        }
    }
}

/// What [`IoctlRm::drain_events`] took off the fd.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Drained {
    /// The GPUs (one bit per GPU index, below `MAX_GPUS`) that had a DP IRQ.
    pub(crate) dp_irq_gpus: u32,
    /// A DP IRQ whose GPU is unknown (no GPU index for its handle): it names every GPU.
    pub(crate) dp_irq_unknown: bool,
    /// The GPUs (one bit per GPU index) that had a hotplug event.
    pub(crate) hotplug_gpus: u32,
    /// A hotplug event whose GPU is unknown: it names every GPU.
    pub(crate) hotplug_unknown: bool,
}

const _: () = assert!(MAX_GPUS <= u32::BITS as usize);

/// GPU indices for `Signals`, lowest first: each GPU in `gpus`, then `usize::MAX` (every GPU)
/// when `unknown`.
fn targets(gpus: u32, unknown: bool) -> impl Iterator<Item = usize> {
    (0..MAX_GPUS).filter(move |&g| gpus & (1 << g) != 0).chain(unknown.then_some(usize::MAX))
}

impl Drained {
    /// One event: RM posts the notifier index the event object was allocated with (`os.c`
    /// `osNotifyEvent`); `gpu` is the GPU index its handle names, if any. No event is dropped:
    /// without a GPU it counts for every GPU.
    pub(crate) fn add(&mut self, notify_index: u32, gpu: Option<usize>) {
        let (gpus, unknown) = if notify_index == EventKind::DpIrq.notify_index() {
            (&mut self.dp_irq_gpus, &mut self.dp_irq_unknown)
        } else if notify_index == EventKind::Hotplug.notify_index() {
            (&mut self.hotplug_gpus, &mut self.hotplug_unknown)
        } else {
            return;
        };
        match gpu.filter(|&g| g < MAX_GPUS) {
            Some(g) => *gpus |= 1 << g,
            None => *unknown = true,
        }
    }

    /// The GPU indices for `Signals::dp_irq` ([`targets`]).
    pub(crate) fn dp_irq_targets(&self) -> impl Iterator<Item = usize> {
        targets(self.dp_irq_gpus, self.dp_irq_unknown)
    }

    /// The GPU indices for `Signals::hotplug` ([`targets`]).
    pub(crate) fn hotplug_targets(&self) -> impl Iterator<Item = usize> {
        targets(self.hotplug_gpus, self.hotplug_unknown)
    }
}

/// The driver version from the first line of `/proc/driver/nvidia/version`, waited for as `wait`
/// says; failures logged, except a stop. Still missing after the wait: no NVIDIA driver, which a
/// restart doesn't change.
fn read_driver_version(host: &UserHost, wait: &mut NodeWait) -> Result<(String, u32), OpenError> {
    const PATH: &str = "/proc/driver/nvidia/version";
    let mut line = String::new();
    let read = wait.open(host, &sys::terminated, PATH, || File::open(PATH)).and_then(|f| BufReader::new(f).read_line(&mut line));
    match read {
        Ok(_) => {}
        Err(e) if e.kind() == io::ErrorKind::Interrupted => return Err(OpenError::Stopped),
        Err(e) => {
            host.log(Level::Err, format_args!("cannot read {PATH} (is the NVIDIA driver loaded?): {e}"));
            return Err(OpenError::Permanent);
        }
    }
    match driver_version(&line) {
        Some((v, major)) if v.len() < NV_RM_API_VERSION_STRING_LENGTH => Ok((v.to_owned(), major)),
        _ => {
            host.log(Level::Err, format_args!("cannot parse the driver version from {PATH}"));
            Err(OpenError::Permanent)
        }
    }
}

impl RmCall for IoctlRm {
    fn h_client(&self) -> u32 {
        self.h_client
    }

    fn control<P: RmParams>(&self, h_object: u32, cmd: u32, params: &mut P) -> u32 {
        self.calls().control(h_object, cmd, params)
    }

    unsafe fn alloc<P: RmParams>(&self, h_parent: u32, class: u32, params: Option<&mut P>) -> Result<u32, u32> {
        self.calls().alloc(h_parent, class, params)
    }

    fn free(&self, h_parent: u32, h_object: u32) -> u32 {
        self.calls().free(h_parent, h_object)
    }
}

impl RmCall for NvGpu {
    fn h_client(&self) -> u32 {
        self.calls.h_client
    }

    fn control<P: RmParams>(&self, h_object: u32, cmd: u32, params: &mut P) -> u32 {
        self.calls.control(h_object, cmd, params)
    }

    unsafe fn alloc<P: RmParams>(&self, h_parent: u32, class: u32, params: Option<&mut P>) -> Result<u32, u32> {
        self.calls.alloc(h_parent, class, params)
    }

    fn free(&self, h_parent: u32, h_object: u32) -> u32 {
        self.calls.free(h_parent, h_object)
    }
}

impl RmClient for IoctlRm {
    type Gpu = NvGpu;
    /// An OS event names the control fd, which outlives every GPU (`Session`'s field order).
    type EventKeep = ();

    fn driver_major(&self) -> u32 {
        self.major
    }

    fn gpu_ids(&self, out: &mut [u32; MAX_GPUS]) -> Result<usize, u32> {
        for (o, c) in out.iter_mut().zip(&self.cards) {
            *o = c.gpu_id;
        }
        Ok(self.cards.len().min(MAX_GPUS))
    }

    /// Opens `/dev/nvidiaN` and registers it with the control fd (`NV_ESC_REGISTER_FD`).
    fn open_gpu(&self, gpu_id: u32) -> Result<NvGpu, i32> {
        let Some(i) = self.cards.iter().position(|c| c.gpu_id == gpu_id) else {
            return Err(-19); // -ENODEV: not a listed GPU.
        };
        let path = format!("/dev/nvidia{}", self.minors[i]);
        let errno = |e: &io::Error| match e.kind() {
            // A stop request ended the wait for the node.
            io::ErrorKind::Interrupted => -EINTR,
            _ => -e.raw_os_error().unwrap_or(5),
        };
        let mut wait = self.wait.get();
        let dev = wait.open(&self.host, &sys::terminated, &path, || OpenOptions::new().read(true).write(true).open(&path));
        self.wait.set(wait);
        let dev = dev.map_err(|e| {
            open_failed(&path, &e);
            errno(&e)
        })?;
        let mut reg = NvIoctlRegisterFd { ctl_fd: self.ctl.as_raw_fd() };
        nv_ioctl(dev.as_raw_fd(), NV_ESC_REGISTER_FD, &mut reg).map_err(|e| {
            log(Level::Err, format_args!("{path}: register fd: {e}"));
            errno(&e)
        })?;
        Ok(NvGpu { calls: self.calls(), _dev: dev })
    }

    /// Nothing: the GPU's file closes when its [`NvGpu`] drops.
    fn close_gpu(&self, _gpu_id: u32) {}

    fn event_target(&self, _gpu: usize, _kind: EventKind) -> Option<EventTarget<()>> {
        let data = u64::try_from(self.ctl.as_raw_fd()).ok()?;
        self.events.then_some(EventTarget { class: NV01_EVENT_OS_EVENT, data, keep: () })
    }
}
