// SPDX-License-Identifier: MIT
//! Benchmark of the helper's hot path in Rust: every `interval` ms, one 1-byte
//! native AUX read of DPCD 0x3004 (DP_CEC_TUNNELING_IRQ_FLAGS) through
//! NV0073_CTRL_CMD_DP_AUXCH_CTRL. Same RM setup and ABI as include/nvrm/nvrm.h.
//! Read-only. Usage: rust-poll <display-id> [interval-ms] [seconds]

use std::fs::{File, OpenOptions};
use std::mem::size_of;
use std::os::fd::AsRawFd;
use std::time::{Duration, Instant};

const NV_IOCTL_BASE: u32 = 200;
const NV_ESC_CARD_INFO: u32 = NV_IOCTL_BASE;
const NV_ESC_REGISTER_FD: u32 = NV_IOCTL_BASE + 1;
const NV_ESC_CHECK_VERSION_STR: u32 = NV_IOCTL_BASE + 10;
const NV_ESC_ATTACH_GPUS_TO_FD: u32 = NV_IOCTL_BASE + 12;
const NV_ESC_RM_CONTROL: u32 = 0x2A;
const NV_ESC_RM_ALLOC: u32 = 0x2B;
const NV01_ROOT_CLIENT: u32 = 0x41;
const NV01_DEVICE_0: u32 = 0x80;
const NV04_DISPLAY_COMMON: u32 = 0x73;
const NV0000_CTRL_CMD_GPU_GET_ID_INFO_V2: u32 = 0x205;
const NV0073_CTRL_CMD_DP_AUXCH_CTRL: u32 = 0x731341;
const AUX_READ_CMD: u32 = (1 << 3) | 1; // native AUX, read
const DP_CEC_TUNNELING_IRQ_FLAGS: u32 = 0x3004;

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct PciInfo { domain: u32, bus: u8, slot: u8, function: u8, vendor_id: u16, device_id: u16 }

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct CardInfo {
    valid: u8, pci: PciInfo, gpu_id: u32, interrupt_line: u16, reg_address: u64, reg_size: u64,
    fb_address: u64, fb_size: u64, minor_number: u32, dev_name: [u8; 10],
}

#[repr(C)]
struct ApiVersion { cmd: u32, reply: u32, version: [u8; 64] }

#[repr(C)]
#[derive(Default)]
struct Nvos64 {
    h_root: u32, h_parent: u32, h_new: u32, h_class: u32, p_alloc: u64, p_rights: u64,
    params_size: u32, flags: u32, status: u32,
}

#[repr(C)]
#[derive(Default)]
struct Nvos54 { h_client: u32, h_object: u32, cmd: u32, flags: u32, params: u64, params_size: u32, status: u32 }

#[repr(C)]
#[derive(Default)]
struct Nv0080Alloc {
    device_id: u32, h_client_share: u32, h_target_client: u32, h_target_device: u32, flags: u32,
    va_space_size: u64, va_start: u64, va_limit: u64, va_mode: u32,
}

#[repr(C)]
#[derive(Default)]
struct GetIdInfoV2 {
    gpu_id: u32, gpu_flags: u32, device_instance: u32, sub_device_instance: u32,
    sli_status: u32, board_id: u32, gpu_instance: u32, numa_id: i32,
}

#[repr(C)]
#[derive(Default)]
struct AuxCtrl {
    sub_device_instance: u32, display_id: u32, b_addr_only: u8, cmd: u32, addr: u32,
    data: [u8; 16], size: u32, reply_type: u32, retry_time_ms: u32,
}

#[repr(C)]
#[derive(Default)]
struct Timeval { sec: i64, usec: i64 }

#[repr(C)]
#[derive(Default)]
struct Rusage { utime: Timeval, stime: Timeval, rest: [i64; 14] }

// layouts must match the C header (static_asserts in include/nvrm/nvrm.h)
const _: () = assert!(size_of::<CardInfo>() == 72);
const _: () = assert!(size_of::<ApiVersion>() == 72);
const _: () = assert!(size_of::<Nvos64>() == 48);
const _: () = assert!(size_of::<Nvos54>() == 32);
const _: () = assert!(size_of::<Nv0080Alloc>() == 56);
const _: () = assert!(size_of::<GetIdInfoV2>() == 32);
const _: () = assert!(size_of::<AuxCtrl>() == 48);

extern "C" {
    fn ioctl(fd: i32, request: u64, ...) -> i32;
    fn getrusage(who: i32, usage: *mut Rusage) -> i32;
}

fn nv_ioctl<T>(fd: i32, nr: u32, arg: *mut T, size: usize) -> std::io::Result<()> {
    let req = (3u64 << 30) | ((size as u64) << 16) | ((b'F' as u64) << 8) | nr as u64;
    // SAFETY: arg points to `size` bytes laid out as the driver expects.
    if unsafe { ioctl(fd, req, arg) } < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

struct Rm { ctl: File, _dev: File, client: u32, disp: u32, sub_device: u32 }

impl Rm {
    fn open() -> Result<Rm, String> {
        let text = std::fs::read_to_string("/proc/driver/nvidia/version").map_err(|e| e.to_string())?;
        let version = text
            .split_whitespace()
            .find(|t| t.contains('.') && t.chars().all(|c| c.is_ascii_digit() || c == '.'))
            .ok_or("no driver version")?;
        let ctl = OpenOptions::new().read(true).write(true).open("/dev/nvidiactl").map_err(|e| e.to_string())?;
        let fd = ctl.as_raw_fd();

        let mut v = ApiVersion { cmd: 0, reply: 0, version: [0; 64] };
        v.version[..version.len()].copy_from_slice(version.as_bytes());
        nv_ioctl(fd, NV_ESC_CHECK_VERSION_STR, &mut v, size_of::<ApiVersion>()).map_err(|e| e.to_string())?;
        if v.reply != 1 {
            return Err(format!("version check rejected {version}"));
        }

        let mut cards = [CardInfo::default(); 32];
        nv_ioctl(fd, NV_ESC_CARD_INFO, cards.as_mut_ptr(), size_of::<[CardInfo; 32]>()).map_err(|e| e.to_string())?;
        let card = *cards.iter().find(|c| c.valid != 0).ok_or("no GPU")?;
        let mut ids = [card.gpu_id];
        nv_ioctl(fd, NV_ESC_ATTACH_GPUS_TO_FD, ids.as_mut_ptr(), 4).map_err(|e| e.to_string())?;
        let dev = OpenOptions::new().read(true).write(true)
            .open(format!("/dev/nvidia{}", card.minor_number)).map_err(|e| e.to_string())?;
        let mut reg = [fd];
        nv_ioctl(dev.as_raw_fd(), NV_ESC_REGISTER_FD, reg.as_mut_ptr(), 4).map_err(|e| e.to_string())?;

        let mut rm = Rm { ctl, _dev: dev, client: 0, disp: 0, sub_device: 0 };
        rm.client = rm.alloc(0, NV01_ROOT_CLIENT, std::ptr::null_mut::<u8>(), 0)?;
        let mut id = GetIdInfoV2 { gpu_id: card.gpu_id, ..Default::default() };
        let st = rm.control(rm.client, NV0000_CTRL_CMD_GPU_GET_ID_INFO_V2, &mut id);
        if st != 0 {
            return Err(format!("GET_ID_INFO_V2 status {st:#x}"));
        }
        rm.sub_device = id.sub_device_instance;
        let mut dev_params = Nv0080Alloc { device_id: id.device_instance, h_client_share: rm.client, ..Default::default() };
        let device = rm.alloc(rm.client, NV01_DEVICE_0, &mut dev_params, size_of::<Nv0080Alloc>())?;
        rm.disp = rm.alloc(device, NV04_DISPLAY_COMMON, std::ptr::null_mut::<u8>(), 0)?;
        Ok(rm)
    }

    fn alloc<T>(&self, parent: u32, class: u32, params: *mut T, size: usize) -> Result<u32, String> {
        let mut p = Nvos64 {
            h_root: self.client, h_parent: parent, h_class: class,
            p_alloc: params as u64, params_size: size as u32, ..Default::default()
        };
        nv_ioctl(self.ctl.as_raw_fd(), NV_ESC_RM_ALLOC, &mut p, size_of::<Nvos64>()).map_err(|e| e.to_string())?;
        if p.status != 0 {
            return Err(format!("alloc class {class:#x}: status {:#x}", p.status));
        }
        Ok(p.h_new)
    }

    fn control<T>(&self, object: u32, cmd: u32, params: &mut T) -> u32 {
        let mut p = Nvos54 {
            h_client: self.client, h_object: object, cmd,
            params: params as *mut T as u64, params_size: size_of::<T>() as u32, ..Default::default()
        };
        match nv_ioctl(self.ctl.as_raw_fd(), NV_ESC_RM_CONTROL, &mut p, size_of::<Nvos54>()) {
            Ok(()) => p.status,
            Err(_) => u32::MAX,
        }
    }

    fn aux_read_byte(&self, display_id: u32, addr: u32) -> Result<u8, String> {
        let mut a = AuxCtrl {
            sub_device_instance: self.sub_device, display_id, cmd: AUX_READ_CMD, addr, size: 0,
            ..Default::default()
        };
        let st = self.control(self.disp, NV0073_CTRL_CMD_DP_AUXCH_CTRL, &mut a);
        if st != 0 || a.reply_type != 0 || a.size != 1 {
            return Err(format!("AUX read: status {st:#x} reply {} size {}", a.reply_type, a.size));
        }
        Ok(a.data[0])
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let parse = |i: usize, default: u64| -> u64 {
        args.get(i).map(|s| {
            let s = s.trim_start_matches("0x");
            u64::from_str_radix(s, if args[i].starts_with("0x") { 16 } else { 10 }).expect("number")
        }).unwrap_or(default)
    };
    if args.len() < 2 {
        eprintln!("usage: rust-poll <display-id> [interval-ms] [seconds]");
        std::process::exit(2);
    }
    let display_id = parse(1, 0) as u32;
    let interval = Duration::from_millis(parse(2, 20));
    let seconds = parse(3, 30);

    let rm = match Rm::open() {
        Ok(rm) => rm,
        Err(e) => {
            eprintln!("error: {e}");
            std::process::exit(2);
        }
    };
    let mut before = Rusage::default();
    unsafe { getrusage(0, &mut before) };
    let start = Instant::now();
    let (mut polls, mut errors, mut busy) = (0u64, 0u64, Duration::ZERO);
    while start.elapsed() < Duration::from_secs(seconds) {
        std::thread::sleep(interval);
        let t = Instant::now();
        if rm.aux_read_byte(display_id, DP_CEC_TUNNELING_IRQ_FLAGS).is_err() {
            errors += 1;
        }
        busy += t.elapsed();
        polls += 1;
    }
    let wall = start.elapsed().as_secs_f64();
    let mut after = Rusage::default();
    unsafe { getrusage(0, &mut after) };
    let secs = |a: &Timeval, b: &Timeval| (b.sec - a.sec) as f64 + (b.usec - a.usec) as f64 / 1e6;
    let user = secs(&before.utime, &after.utime);
    let sys = secs(&before.stime, &after.stime);
    println!(
        "rust interval {} ms: {polls} polls ({errors} errors) in {wall:.1} s, mean call {:.3} ms, user {user:.3} s, system {sys:.3} s, CPU {:.2} %",
        interval.as_millis(), busy.as_secs_f64() * 1e3 / polls.max(1) as f64, (user + sys) / wall * 100.0
    );
}
