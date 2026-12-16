// SPDX-License-Identifier: GPL-2.0-or-later

//! [`DaemonPort`]: the engine's [`CecPort`] over the daemon's display registry, whose
//! [`HolderRegistrar`] registers the adapters as the holder's ports, plus what the holder sends
//! for them ([`DaemonPort::holder_events`], design `docs/reports/serio-cec-design.md` §2.3, §2.4,
//! §3.3, R7):
//!
//! - `E` and `M` become the framework's `adap_enable` and `adap_log_addr` requests (the mask with
//!   the broadcast bit, F11); with `run --snoop`, `E` also switches monitor-all (§9.1).
//! - `X` is put on the bus with one attempt (`drivers/media/cec` retries itself), unless a `K`
//!   for it is already there when the daemon has read everything the holder sent, or arrives (or
//!   the system resumed) by the time the TX buffer is written: then it never goes out late.
//! - `D gen`: tunnelling off until the new adapter enables it, a rescan, and `U gen` once an RM
//!   call that started after the `D` was handled has returned (`serve` sends it).

use std::cell::{Cell, RefMut};

use crate::discover::{name_str, PHYS_ADDR_INVALID};
use crate::holder_link::{Event, HAdapter, HolderRegistrar};
use crate::host::UserHost;
use crate::nvctl::{self, IoctlRm};
use crate::registry::DisplayRegistry;
use crate::shared::engine::{
    adapter_release, adapter_request, adapter_transmit, AdapterId, AdapterIo, CecPort, DisplayFacts, Request, Signals,
};
use crate::shared::host::{Host, Level};
use crate::shared::rm::session::Session;
use crate::shared::tunnel::{CEC_LOG_ADDR_BROADCAST, TX_ERROR};
use crate::sys;

/// Why a transmit was not sent after its TX buffer was written.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Dropped {
    /// The holder's `K` for it arrived.
    Cancelled,
    /// The system slept since the daemon took it.
    Resumed,
}

/// The registry, the RM session and the host, borrowed for one engine run or a batch of holder
/// messages.
pub(crate) struct DaemonPort<'a> {
    pub(crate) registry: &'a mut DisplayRegistry<HolderRegistrar>,
    pub(crate) session: &'a Session<IoctlRm>,
    pub(crate) host: &'a UserHost,
}

impl DaemonPort<'_> {
    /// Ends the tunnelling of every adapter the registry unregistered since the last call
    /// ([`adapter_release`]: idle when the display is still there).
    fn drain_released(&mut self) {
        for mut r in self.registry.registrar_mut().released.drain(..) {
            adapter_release(self.session, r.gpu, r.display_id, &mut r.io, r.idle, self.host);
        }
    }

    /// The adapter whose port is `handle`.
    fn adapter(&self, handle: u8) -> Option<&HAdapter> {
        self.registry.adapters().find(|a| a.handle == handle)
    }

    /// A framework request on adapter `a` ([`adapter_request`]). A failure is a warning, except a
    /// disable on a display that is gone ([`Request::failure_level`]).
    fn request(&self, a: &HAdapter, req: Request) {
        if let Err(e) = adapter_request(self.session, a.gpu, a.display_id, &mut a.io.borrow_mut(), req, self.host) {
            let level = req.failure_level(self.registry.phys_addr(a.aid) == Some(PHYS_ADDR_INVALID));
            if self.host.log_enabled(level) {
                self.host.log(
                    level,
                    format_args!("{}: request {req:?} failed: {}", name_str(&a.name), crate::cmd::strerror(e)),
                );
            }
        }
    }

    /// Every message the holder sent, in order (module documentation). `snoop`: `run --snoop`.
    /// `taken` is the boot offset ([`sys::boot_offset_ms`]) from before they were read: a
    /// transmit is dropped when the system slept since. A port death asks `sig` for a rescan.
    pub(crate) fn holder_events(&mut self, snoop: bool, sig: &Signals, taken: u64) {
        loop {
            // The cell's borrow ends here: handling a transmit borrows it again.
            let next = self.registry.registrar().link.borrow_mut().next_event();
            let Some((handle, ev)) = next else {
                return;
            };
            let Some(a) = self.adapter(handle) else {
                // A port the daemon closed meanwhile.
                if self.host.log_enabled(Level::Debug) {
                    self.host.log(Level::Debug, format_args!("holder: {ev:?} for unknown handle {handle}"));
                }
                continue;
            };
            let aid = a.aid;
            match ev {
                Event::Attached { existing } => {
                    self.host.log(
                        Level::Info,
                        format_args!(
                            "{}: holder port {}",
                            name_str(&a.name),
                            if existing { "kept; its adapter's state follows" } else { "new" }
                        ),
                    );
                    self.registry.attached(aid);
                }
                Event::OpenFailed { errno } => self.registry.open_failed(aid, errno),
                Event::Enable { on } => {
                    self.request(a, Request::Enable(on));
                    if snoop {
                        self.request(a, Request::MonitorAll(on));
                    }
                }
                Event::AckMask { mask } => self.request(a, Request::LogAddrMask(mask | 1 << CEC_LOG_ADDR_BROADCAST)),
                Event::Transmit { seq, frame } => self.transmit(aid, handle, seq, frame.bytes(), taken),
                Event::Cancel { seq } => {
                    // Already on the bus: its result is late for the holder.
                    if a.tx_seq.get() == Some(seq) {
                        a.tx_seq.set(None);
                    }
                }
                Event::Died { gen } => {
                    self.host.log(
                        Level::Info,
                        format_args!("{}: the holder's port died; it registers again (generation {gen})", name_str(&a.name)),
                    );
                    // Counted before the disable below, which then is the RM call that the
                    // holder's gate waits for (§3.3).
                    self.registry.registrar().link.borrow_mut().await_rm(handle, gen, nvctl::rm_calls().total());
                    // The old adapter's framework is gone: tunnelling off until the new one
                    // enables it. AUX may fail while the display resumes too.
                    let res = adapter_request(
                        self.session,
                        a.gpu,
                        a.display_id,
                        &mut a.io.borrow_mut(),
                        Request::Enable(false),
                        self.host,
                    );
                    if let Err(e) = res {
                        if self.host.log_enabled(Level::Debug) {
                            self.host.log(
                                Level::Debug,
                                format_args!("{}: tunnelling off failed: {}", name_str(&a.name), crate::cmd::strerror(e)),
                            );
                        }
                    }
                    sig.rescan();
                }
                Event::Node { path } => self.host.log(Level::Info, format_args!("{}: {path}", name_str(&a.name))),
            }
        }
    }

    /// Transmit `seq` of the holder's port `handle` (adapter `aid`), one attempt, unless the
    /// holder cancelled it or the system slept since `taken` (R7). A failure, or a drop for a
    /// resume, is answered with `TX_ERROR` at once; a cancelled one isn't answered.
    fn transmit(&mut self, aid: AdapterId, handle: u8, seq: u8, frame: &[u8], taken: u64) {
        let Some(a) = self.registry.adapter(aid) else {
            return;
        };
        let link = &self.registry.registrar().link;
        if link.borrow_mut().cancelled(handle, seq) {
            self.host.log(Level::Info, format_args!("{}: skipping transmit {seq}: the holder failed it", name_str(&a.name)));
            return;
        }
        a.tx_seq.set(Some(seq));
        let dropped = Cell::new(None);
        let cancelled = || {
            let why = if link.borrow_mut().cancelled(handle, seq) {
                Some(Dropped::Cancelled)
            } else if sys::slept_ms(taken, sys::boot_offset_ms()).is_some() {
                Some(Dropped::Resumed)
            } else {
                None
            };
            dropped.set(why);
            why.is_some()
        };
        let res = adapter_transmit(self.session, a.gpu, a.display_id, &mut a.io.borrow_mut(), frame, 1, cancelled, self.host);
        let failed = match res {
            Ok(true) => false,
            Ok(false) if dropped.get() == Some(Dropped::Cancelled) => {
                a.tx_seq.set(None);
                self.host.log(Level::Info, format_args!("{}: dropping transmit {seq}: the holder failed it", name_str(&a.name)));
                false
            }
            Ok(false) => {
                self.host.log(
                    Level::Info,
                    format_args!("{}: dropping transmit {seq}: taken before the system slept", name_str(&a.name)),
                );
                true
            }
            Err(e) => {
                self.host.log(
                    Level::Warn,
                    format_args!("{}: transmit {seq} failed: {}", name_str(&a.name), crate::cmd::strerror(e)),
                );
                true
            }
        };
        if failed {
            self.registry.tx_done(aid, TX_ERROR);
        }
    }

    /// At exit: idles every adapter whose tunnelling is enabled ([`adapter_release`] with `idle`),
    /// closing no port: the holder keeps them for a restarted daemon.
    pub(crate) fn idle_all(&mut self) {
        for a in self.registry.adapters() {
            adapter_release(self.session, a.gpu, a.display_id, &mut a.io.borrow_mut(), true, self.host);
        }
    }
}

impl CecPort for DaemonPort<'_> {
    type Io<'b>
        = RefMut<'b, AdapterIo>
    where
        Self: 'b;

    fn display_seen(&mut self, _now: u64, gpu: usize, d: &DisplayFacts, edid: Option<&[u8]>) -> Option<AdapterId> {
        let id = self.registry.display_seen(gpu, d, edid);
        self.drain_released();
        id
    }

    fn scan_done(&mut self, now: u64) -> Option<u64> {
        let by = self.registry.scan_done(now);
        self.drain_released();
        by
    }

    fn io(&self, id: AdapterId) -> Option<RefMut<'_, AdapterIo>> {
        self.registry.adapter(id).map(|a: &HAdapter| a.io.borrow_mut())
    }

    fn received(&mut self, id: AdapterId, msg: &[u8]) {
        self.registry.received(id, msg);
    }

    fn tx_done(&mut self, id: AdapterId, status: u32) {
        self.registry.tx_done(id, status);
    }
}
