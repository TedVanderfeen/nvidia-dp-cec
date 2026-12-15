// SPDX-License-Identifier: MIT

//! `run`: the helper's service loop (design §5.3), the userspace GPU access's RM side. One
//! thread polls the control device and the RM event fd, hands the module's requests to the shared
//! engine's [`adapter_request`]/[`adapter_release`] (through [`CtlDevice`]) and runs the engine
//! when its delay is up. The engine scans, probes, reports displays and polls the adapters; the
//! module registers them (D24).
//!
//! Exit codes: 0 after SIGINT/SIGTERM; 1 when the control device fails (the module went away:
//! systemd decides); 2 when the helper can't start (not root, no RM, no usable GPU, no control
//! device), which systemd's restart covers while the driver comes up.
//!
//! [`adapter_request`]: crate::shared::engine::adapter_request
//! [`adapter_release`]: crate::shared::engine::adapter_release

use std::io::ErrorKind;

use crate::ctl_dev::{self, CtlDevice, Req, READ_BATCH};
use crate::host::UserHost;
use crate::nvctl::IoctlRm;
use crate::shared::engine::{AdapterId, CecPort, Engine, Signals};
use crate::shared::host::{Clock, Host, Level};
use crate::shared::rm::session::Session;
use crate::shared::rm::RmClient;
use crate::shared::uapi::{NvdpcecRequest, NVDPCEC_REQ_TRANSMIT, NVDPCEC_TX_ERROR};
use crate::sys;

/// A session of `rm`, built in place on the heap (about 3 KiB with room for every GPU; design
/// §7.3).
pub(crate) fn boxed_session<R: RmClient>(rm: R) -> Box<Session<R>> {
    let mut b = Box::<Session<R>>::new_uninit();
    // SAFETY: `b` is a valid, aligned, writable `Session<R>` slot; `init_at` initialises it
    // fully, so `assume_init` is sound.
    unsafe {
        Session::init_at(b.as_mut_ptr(), rm);
        b.assume_init()
    }
}

/// An engine built in place on the heap (about 15 KiB; design §7.3).
pub(crate) fn boxed_engine<R: RmClient>() -> Box<Engine<R>> {
    let mut b = Box::<Engine<R>>::new_uninit();
    // SAFETY: as in `boxed_session`: `init_at` initialises the whole slot.
    unsafe {
        Engine::init_at(b.as_mut_ptr());
        b.assume_init()
    }
}

/// The root check of every command that opens the RM: the driver allows DisplayPort AUX access
/// only to root (`RMCTRL_FLAGS_PRIVILEGED`, AGENTS.md rule 6).
pub(crate) fn require_root<H: Host>(host: &H) -> bool {
    let root = sys::is_root();
    if !root {
        host.log(
            Level::Err,
            format_args!("must run as root: the NVIDIA driver only allows DisplayPort AUX access to root"),
        );
    }
    root
}

/// The service (module documentation); returns the exit code.
pub(crate) fn run(host: &UserHost) -> u8 {
    if !require_root(host) {
        return 2;
    }
    let Ok(rm) = IoctlRm::open(host, true) else {
        return 2;
    };
    let session = boxed_session(rm);
    let mut engine = boxed_engine::<IoctlRm>();
    // GPUs first, as src/service.c does: with none usable, exit 2 before touching
    // /dev/nvidia-dp-cec, so systemd's restarts while the driver comes up don't churn the
    // control device. `IoctlRm` lists GPUs once at open, so none can appear later.
    if engine.attach_gpus(&session, host) == 0 {
        host.log(Level::Err, format_args!("no usable NVIDIA GPU with a display"));
        return 2;
    }
    let Ok(mut cec) = CtlDevice::open(host) else {
        return 2;
    };
    if let Err(e) = sys::on_terminate() {
        host.log(Level::Err, format_args!("sigaction: {e}"));
        return 1;
    }
    host.log(
        Level::Info,
        format_args!("nvidia-dp-cec helper running (NVIDIA driver {})", session.rm().version()),
    );
    let rc = serve(&session, &mut engine, &mut cec, host);
    host.log(Level::Info, format_args!("stopping"));
    cec.idle_all(&session, host);
    rc
}

/// The loop until SIGINT/SIGTERM (0) or a control-device or poll failure (1).
fn serve(session: &Session<IoctlRm>, engine: &mut Engine<IoctlRm>, cec: &mut CtlDevice, host: &UserHost) -> u8 {
    let sig = Signals::new();
    // None when NV_ESC_ALLOC_OS_EVENT failed: then that fd is never polled.
    let rm_fd = session.rm().event_fd();
    let mut reqs = [NvdpcecRequest::default(); READ_BATCH];
    let mut run_at = 0u64;
    while !sys::terminated() {
        let now = host.now_ms();
        let ready = match sys::poll2(cec.fd(), rm_fd, run_at.saturating_sub(now)) {
            Ok(r) => r,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => {
                host.log(Level::Err, format_args!("poll: {e}"));
                return 1;
            }
        };
        if ready.cec_hangup {
            // The module is going away: exit, and let systemd decide.
            host.log(Level::Err, format_args!("/dev/nvidia-dp-cec: POLLERR/POLLHUP"));
            return 1;
        }
        if ready.rm_hangup {
            host.log(Level::Err, format_args!("/dev/nvidiactl: POLLERR/POLLHUP"));
            return 1;
        }
        let now = host.now_ms();
        if ready.rm {
            let ev = session.rm().drain_events();
            if ev.dp_irq {
                // OS events name no GPU or display (F16): the IRQ names every adapter.
                run_at = run_at.min(sig.dp_irq(usize::MAX, 0, now));
            }
            if ev.hotplug {
                if host.log_enabled(Level::Debug) {
                    host.log(Level::Debug, format_args!("display hotplug"));
                }
                sig.hotplug();
                run_at = now;
            }
        }
        if ready.cec {
            let batch = match cec.read_requests(&mut reqs) {
                Ok(b) => b,
                Err(e) => {
                    host.log(Level::Err, format_args!("/dev/nvidia-dp-cec: read: {e}"));
                    return 1;
                }
            };
            for r in batch {
                handle_request(session, cec, r, host);
                // A kick, as the kernel's CEC callbacks do.
                run_at = now;
            }
        }
        if host.now_ms() >= run_at {
            let d = engine.run(session, &sig, cec, host);
            // After the run (review M2): a slow run keeps its gap to the next one.
            run_at = host.now_ms() + d;
        }
    }
    0
}

/// One module request.
fn handle_request(session: &Session<IoctlRm>, cec: &mut CtlDevice, r: &NvdpcecRequest, host: &UserHost) {
    let Some(id) = AdapterId::new(r.id) else {
        return;
    };
    match ctl_dev::request(r) {
        Some(Req::Release { idle }) => cec.release(session, id, idle, host),
        Some(Req::Cec(q)) => {
            // None: an id this helper does not know.
            if let Some(Err(e)) = cec.request(session, id, q, host) {
                if r.type_ == NVDPCEC_REQ_TRANSMIT {
                    // The module waits for the transmit's result.
                    cec.tx_done(id, NVDPCEC_TX_ERROR);
                }
                host.log(
                    Level::Warn,
                    format_args!("adapter {}: request {} failed: {}", r.id, r.type_, crate::cmd::strerror(e)),
                );
            }
        }
        None => {
            if host.log_enabled(Level::Debug) {
                host.log(Level::Debug, format_args!("unknown request type {}", r.type_));
            }
        }
    }
}
