// SPDX-License-Identifier: GPL-2.0-or-later

//! `run`: the daemon's service (design `docs/reports/serio-cec-design.md` §2, §3.3, §4, §7.3).
//! One thread polls the holder's socket and the RM event fd, hands what the holder sends to the
//! engine ([`DaemonPort::holder_events`]) and runs the engine when its delay is up. The
//! engine scans, probes and polls the adapters; it reports the displays to the daemon's display
//! registry, which opens a holder port for each ([`HolderRegistrar`]).
//!
//! - **DP IRQ events** name their GPU by the event object's handle; one whose handle names no
//!   GPU polls every adapter of every GPU.
//! - **System resume:** `CLOCK_MONOTONIC` stops during suspend, `CLOCK_BOOTTIME` does not. When
//!   their difference grew by at least [`sys::RESUME_GAP_MS`] since the last wake, the engine
//!   rescans, probes again and polls at once ([`Signals::resume`]).
//! - **The daemon gate** (§3.3): after every engine run and batch of holder messages, `U gen`
//!   goes out for each port death an RM call has returned since ([`HolderLink::answer_rm`]).
//! - **RM calls** are counted ([`nvctl::rm_calls`], §6.2); with `-v` the loop logs the last
//!   minute's when it wakes after the minute is up (no timer of its own).
//! - **Start-up:** the NVIDIA device nodes may not exist yet at boot (nvidia-modprobe creates
//!   them); the daemon waits up to [`NODE_WAIT_MS`] in all for them ([`NodeWait`]). It connects
//!   to the holder only once a GPU is set up: a connected daemon has 10 s to re-open the holder's
//!   ports before the holder closes them as orphans (§2.2), and the first scan opens them.
//! - **Stop (SIGINT/SIGTERM):** every enabled adapter is left idle; the holder keeps every port
//!   and `/dev/cecN` for a restarted daemon (§4). A stop during start-up exits at once.
//!
//! Exit codes (§7.3, `crate::exit`): 0 after SIGINT/SIGTERM; 1 for a `poll()` error,
//! `/dev/nvidiactl` `POLLERR`/`POLLHUP`, the holder hanging up or breaking the protocol, or its
//! socket's output over the cap; 2 when this system can't be served (not root, no NVIDIA driver
//! or an unsupported one, no NVIDIA GPU); 3 when the holder speaks another protocol major; 4 when
//! it's not ready yet (device nodes still missing, no GPU drives a display yet, the holder's
//! socket missing or not answering).

use std::io::ErrorKind;
use std::path::Path;
use std::time::Duration;

use crate::discover;
use crate::exit;
use crate::holder_link::{HolderLink, HolderRegistrar, HELLO_TIMEOUT};
use crate::holder_proto::{SOCKET_PATH, VERSION_MAJOR, VERSION_MINOR};
use crate::engine::{Engine, Signals};
use crate::host::{Clock, Host, Level, UserHost};
use crate::nvctl::{self, IoctlRm, NodeWait, OpenError, RmCalls, NODE_WAIT_MS};
use crate::port::DaemonPort;
use crate::registry::DisplayRegistry;
use crate::rm::session::Session;
use crate::rm::RmClient;
use crate::sys::{self, PollFd};

/// How often `-v` logs the RM calls.
const CALL_LOG_MS: u64 = 60_000;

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
/// ([`discover::unregister_delay_ms`]) and, with `snoop`, monitor-all whenever an adapter is
/// enabled; returns the exit code.
pub(crate) fn run(host: &UserHost, unregister_delay_s: u32, snoop: bool) -> u8 {
    if !require_root(host) {
        return exit::PERMANENT;
    }
    // Before the wait for the device nodes, so that a stop ends it.
    if let Err(e) = sys::on_terminate() {
        host.log(Level::Err, format_args!("sigaction: {e}"));
        return exit::FAILURE;
    }
    let stopped = || {
        host.log(Level::Info, format_args!("stopped during start-up"));
        exit::STOPPED
    };
    let rm = match IoctlRm::open(host, true, NodeWait::until(host.now_ms() + NODE_WAIT_MS)) {
        Ok(rm) => rm,
        Err(e) if e == OpenError::Stopped || sys::terminated() => return stopped(),
        Err(e) => return e.exit_code(),
    };
    let session = boxed_session(rm);
    let mut engine = boxed_engine::<IoctlRm>();
    // `IoctlRm` lists GPUs once at open, so none can appear later; one that isn't usable yet
    // may be after a restart.
    if engine.attach_gpus(&session, host) == 0 {
        if sys::terminated() {
            return stopped();
        }
        host.log(Level::Err, format_args!("no usable NVIDIA GPU with a display yet"));
        return exit::TRANSIENT;
    }
    let link = match HolderLink::connect(Path::new(SOCKET_PATH), HELLO_TIMEOUT) {
        Ok(l) => l,
        Err(e) => {
            host.log(Level::Err, format_args!("holder {SOCKET_PATH}: {e}"));
            return e.exit_code();
        }
    };
    let delay = discover::unregister_delay_ms(unregister_delay_s);
    let mut registry = Box::new(DisplayRegistry::new(HolderRegistrar::new(link), delay));
    let delay = match delay {
        Some(ms) => format!("{} s", ms / 1000),
        None => "never".to_owned(),
    };
    host.log(
        Level::Info,
        format_args!(
            "nvidia-dp-cecd running (NVIDIA driver {}, holder protocol {VERSION_MAJOR}.{VERSION_MINOR}, \
             unregister delay {delay}{})",
            session.rm().version(),
            if snoop { ", monitor-all" } else { "" }
        ),
    );
    let rc = serve(&session, &mut engine, &mut registry, host, snoop);
    // Only a clean stop leaves the holder known to be there; after a failure it may be the
    // holder that went away.
    if rc == exit::STOPPED {
        host.log(Level::Info, format_args!("stopping; the holder keeps every /dev/cecN"));
    } else {
        host.log(Level::Info, format_args!("stopping"));
    }
    DaemonPort { registry: &mut registry, session: &session, host }.idle_all();
    // Best effort: transmit results and the like still queued.
    let _ = registry.registrar().link.borrow_mut().flush();
    rc
}

/// The `-v` log of the RM calls per [`CALL_LOG_MS`].
struct CallLog {
    since: u64,
    base: RmCalls,
}

impl CallLog {
    fn new(now: u64) -> Self {
        CallLog { since: now, base: nvctl::rm_calls() }
    }

    /// Logs the calls since the last line once [`CALL_LOG_MS`] passed, with `-v`.
    fn tick(&mut self, now: u64, host: &UserHost) {
        let elapsed = now.saturating_sub(self.since);
        if elapsed < CALL_LOG_MS || !host.log_enabled(Level::Debug) {
            return;
        }
        let calls = nvctl::rm_calls();
        let d = calls.since(&self.base);
        host.log(
            Level::Debug,
            format_args!(
                "RM calls in the last {} s: {} (AUX {}, connect state {}, EDID {}, other {})",
                elapsed / 1000,
                d.total(),
                d.aux,
                d.connect_state,
                d.edid,
                d.other
            ),
        );
        *self = CallLog { since: now, base: calls };
    }
}

/// The loop until SIGINT/SIGTERM (0) or a failure (1, logged).
fn serve(
    session: &Session<IoctlRm>,
    engine: &mut Engine<IoctlRm>,
    registry: &mut DisplayRegistry<HolderRegistrar>,
    host: &UserHost,
    snoop: bool,
) -> u8 {
    let mut sig = Signals::new();
    // None when NV_ESC_ALLOC_OS_EVENT failed: then that fd is never polled.
    let rm_fd = session.rm().event_fd();
    let mut run_at = 0u64;
    let mut boot_offset = sys::boot_offset_ms();
    let mut calls = CallLog::new(host.now_ms());
    while !sys::terminated() {
        let (link_fd, wants_write) = {
            let mut link = registry.registrar().link.borrow_mut();
            let failed = link.failure().or_else(|| link.flush().err());
            if let Some(e) = failed {
                host.log(Level::Err, format_args!("holder {SOCKET_PATH}: {e}"));
                return exit::FAILURE;
            }
            (link.fd(), link.wants_write())
        };
        let now = host.now_ms();
        let mut fds = [PollFd::new(link_fd, wants_write), PollFd::new(rm_fd.unwrap_or(-1), false)];
        match sys::poll_fds(&mut fds, Some(Duration::from_millis(run_at.saturating_sub(now)))) {
            Ok(_) => {}
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => {
                host.log(Level::Err, format_args!("poll: {e}"));
                return exit::FAILURE;
            }
        }
        let [holder, rm] = fds;
        let now = host.now_ms();
        let offset = sys::boot_offset_ms();
        if let Some(slept) = sys::slept_ms(boot_offset, offset) {
            host.log(Level::Info, format_args!("system resumed (slept {} s)", slept / 1000));
            sig.resume();
            run_at = now;
        }
        boot_offset = offset;
        if rm.hangup() {
            host.log(Level::Err, format_args!("/dev/nvidiactl: POLLERR/POLLHUP"));
            return exit::FAILURE;
        }
        if rm.readable() {
            let ev = session.rm().drain_events(|h| session.gpu_for_event(h));
            for gpu in ev.dp_irq_targets() {
                if host.log_enabled(Level::Debug) {
                    match session.gpus().get(gpu) {
                        Some(g) => host.log(Level::Debug, format_args!("DP IRQ event on GPU {} (index {gpu})", g.pci())),
                        None => host.log(Level::Debug, format_args!("DP IRQ event on an unknown GPU")),
                    }
                }
                // OS events name no display (F16): the IRQ names every adapter of its GPU.
                run_at = run_at.min(sig.dp_irq(gpu, now));
            }
            for gpu in ev.hotplug_targets() {
                if host.log_enabled(Level::Debug) {
                    match session.gpus().get(gpu) {
                        Some(g) => host.log(Level::Debug, format_args!("hotplug event on GPU {} (index {gpu})", g.pci())),
                        None => host.log(Level::Debug, format_args!("hotplug event on an unknown GPU")),
                    }
                }
                sig.hotplug(gpu);
                run_at = now;
            }
        }
        if holder.readable() || holder.hangup() {
            let read = registry.registrar().link.borrow_mut().read();
            match read {
                Ok(true) => {}
                Ok(false) => {
                    host.log(Level::Err, format_args!("holder {SOCKET_PATH}: hung up (nvidia-dp-cec-holder.service)"));
                    return exit::FAILURE;
                }
                Err(e) => {
                    host.log(Level::Err, format_args!("holder {SOCKET_PATH}: read: {e}"));
                    return exit::FAILURE;
                }
            }
            DaemonPort { registry: &mut *registry, session, host }.holder_events(snoop, &mut sig, boot_offset);
            // A kick, as the CEC callbacks of a kernel driver would.
            run_at = now;
        }
        if host.now_ms() >= run_at {
            let d = engine.run(session, &mut sig, &mut DaemonPort { registry: &mut *registry, session, host }, host);
            // After the run (review M2): a slow run keeps its gap to the next one.
            run_at = host.now_ms() + d;
        }
        registry.registrar().link.borrow_mut().answer_rm(nvctl::rm_calls().total());
        calls.tick(host.now_ms(), host);
    }
    exit::STOPPED
}
