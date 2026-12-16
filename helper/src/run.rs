// SPDX-License-Identifier: MIT

//! `run`: the helper's service (design `docs/reports/userspace-only-option.md` §1, §5.2, §9). One
//! thread polls the control device and the RM event fd, hands the module's requests to the shared
//! engine ([`HelperPort::request`]) and runs the engine when its delay is up. The engine scans,
//! probes and polls the adapters; it reports the displays to the helper's display registry,
//! which registers their CEC adapters through the control device ([`CtlRegistrar`]).
//!
//! - **DP IRQ events** name their GPU by the event object's handle; one whose handle names no
//!   GPU polls every adapter of every GPU.
//! - **System resume:** `CLOCK_MONOTONIC` stops during suspend, `CLOCK_BOOTTIME` does not. When
//!   their difference grew by at least [`sys::RESUME_GAP_MS`] since the last wake, the engine
//!   rescans, probes again and polls at once ([`Signals::resume`]).
//! - **Start-up:** the NVIDIA device nodes may not exist yet at boot (nvidia-modprobe creates
//!   them); the helper waits up to [`NODE_WAIT_MS`] in all for them ([`NodeWait`]).
//! - **Stop (SIGINT/SIGTERM):** every enabled adapter is left idle, then the control device
//!   closes; the module keeps the adapters for `NVDPCEC_ORPHAN_GRACE_MS` and hands them to a
//!   restarted helper. A stop during start-up exits at once.
//!
//! Exit codes: 0 after SIGINT/SIGTERM; 1 when the control device fails (the module went away:
//! systemd decides); 2 when the helper can't start (not root, no RM or its nodes still missing
//! after the wait, no usable GPU, no control device), which systemd's restart covers.

use std::io::ErrorKind;

use crate::ctl_dev::{self, CtlDevice, CtlRegistrar, READ_BATCH};
use crate::discover;
use crate::host::UserHost;
use crate::nvctl::{IoctlRm, NodeWait, NODE_WAIT_MS};
use crate::port::HelperPort;
use crate::registry::DisplayRegistry;
use crate::shared::engine::{Engine, Signals};
use crate::shared::host::{Clock, Host, Level};
use crate::shared::rm::session::Session;
use crate::shared::rm::RmClient;
use crate::shared::uapi::{
    NvdpcecRequest, NVDPCEC_ORPHAN_GRACE_MS, NVDPCEC_UAPI_VERSION_MAJOR, NVDPCEC_UAPI_VERSION_MINOR,
};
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

/// The service (module documentation), with an unregister delay of `unregister_delay_s` seconds
/// ([`discover::unregister_delay_ms`]); returns the exit code.
pub(crate) fn run(host: &UserHost, unregister_delay_s: u32) -> u8 {
    if !require_root(host) {
        return 2;
    }
    // Before the wait for the device nodes, so that a stop ends it.
    if let Err(e) = sys::on_terminate() {
        host.log(Level::Err, format_args!("sigaction: {e}"));
        return 1;
    }
    let stopped = || {
        host.log(Level::Info, format_args!("stopped during start-up"));
        0
    };
    let Ok(rm) = IoctlRm::open(host, true, NodeWait::until(host.now_ms() + NODE_WAIT_MS)) else {
        return if sys::terminated() { stopped() } else { 2 };
    };
    let session = boxed_session(rm);
    let mut engine = boxed_engine::<IoctlRm>();
    // GPUs first: with none usable, exit 2 before touching /dev/nvidia-dp-cec, so systemd's
    // restarts while the driver comes up don't churn the control device. `IoctlRm` lists GPUs
    // once at open, so none can appear later.
    if engine.attach_gpus(&session, host) == 0 {
        if sys::terminated() {
            return stopped();
        }
        host.log(Level::Err, format_args!("no usable NVIDIA GPU with a display"));
        return 2;
    }
    let Ok(dev) = CtlDevice::open() else {
        return 2;
    };
    let delay = discover::unregister_delay_ms(unregister_delay_s);
    let mut registry = Box::new(DisplayRegistry::new(CtlRegistrar::new(dev), delay));
    let delay = match delay {
        Some(ms) => format!("{} s", ms / 1000),
        None => "never".to_owned(),
    };
    host.log(
        Level::Info,
        format_args!(
            "nvidia-dp-cec helper running (NVIDIA driver {}, interface \
             {NVDPCEC_UAPI_VERSION_MAJOR}.{NVDPCEC_UAPI_VERSION_MINOR}, \
             unregister delay {delay})",
            session.rm().version()
        ),
    );
    let rc = serve(&session, &mut engine, &mut registry, host);
    host.log(
        Level::Info,
        format_args!(
            "stopping; the module keeps the CEC adapters for {} s for a restarted helper",
            NVDPCEC_ORPHAN_GRACE_MS / 1000
        ),
    );
    HelperPort { registry: &mut registry, session: &session, host }.idle_all();
    rc
}

/// The loop until SIGINT/SIGTERM (0) or a control-device or poll failure (1).
fn serve(
    session: &Session<IoctlRm>,
    engine: &mut Engine<IoctlRm>,
    registry: &mut DisplayRegistry<CtlRegistrar>,
    host: &UserHost,
) -> u8 {
    let sig = Signals::new();
    // None when NV_ESC_ALLOC_OS_EVENT failed: then that fd is never polled.
    let rm_fd = session.rm().event_fd();
    let mut reqs = [NvdpcecRequest::default(); READ_BATCH];
    let mut run_at = 0u64;
    let mut boot_offset = sys::boot_offset_ms();
    while !sys::terminated() {
        let now = host.now_ms();
        let ready = match sys::poll2(registry.registrar().dev.fd(), rm_fd, run_at.saturating_sub(now)) {
            Ok(r) => r,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => {
                host.log(Level::Err, format_args!("poll: {e}"));
                return 1;
            }
        };
        let now = host.now_ms();
        let offset = sys::boot_offset_ms();
        if let Some(slept) = sys::slept_ms(boot_offset, offset) {
            host.log(Level::Info, format_args!("system resumed (slept {} s)", slept / 1000));
            sig.resume();
            run_at = now;
        }
        boot_offset = offset;
        if ready.cec_hangup {
            // The module is going away: exit, and let systemd decide.
            host.log(Level::Err, format_args!("/dev/nvidia-dp-cec: POLLERR/POLLHUP"));
            return 1;
        }
        if ready.rm_hangup {
            host.log(Level::Err, format_args!("/dev/nvidiactl: POLLERR/POLLHUP"));
            return 1;
        }
        if ready.rm {
            let ev = session.rm().drain_events(|h| session.gpu_for_event(h));
            for gpu in ev.dp_irq_targets() {
                if host.log_enabled(Level::Debug) {
                    match session.gpus().get(gpu) {
                        Some(g) => host.log(Level::Debug, format_args!("DP IRQ event on GPU {} (index {gpu})", g.pci())),
                        None => host.log(Level::Debug, format_args!("DP IRQ event on an unknown GPU")),
                    }
                }
                // OS events name no display (F16): the IRQ names every adapter of its GPU.
                run_at = run_at.min(sig.dp_irq(gpu, 0, now));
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
            let batch = match registry.registrar().dev.read_requests(&mut reqs) {
                Ok(b) => b,
                Err(e) => {
                    host.log(Level::Err, format_args!("/dev/nvidia-dp-cec: read: {e}"));
                    return 1;
                }
            };
            let mut port = HelperPort { registry: &mut *registry, session, host };
            for r in batch {
                match ctl_dev::request(r) {
                    Some(q) => port.request(r.id, q),
                    None => {
                        if host.log_enabled(Level::Debug) {
                            host.log(Level::Debug, format_args!("adapter {}: unknown request type {}", r.id, r.type_));
                        }
                    }
                }
                // A kick, as the CEC callbacks of a kernel driver would.
                run_at = now;
            }
        }
        if host.now_ms() >= run_at {
            let d = engine.run(session, &sig, &mut HelperPort { registry: &mut *registry, session, host }, host);
            // After the run (review M2): a slow run keeps its gap to the next one.
            run_at = host.now_ms() + d;
        }
    }
    0
}
