// SPDX-License-Identifier: MIT

//! [`DaemonPort`]: the engine's [`CecPort`] over the daemon's display registry, whose
//! [`CtlRegistrar`] registers the adapters through the control device, plus the CEC framework's
//! requests from the module ([`DaemonPort::request`]).

use std::cell::RefMut;

use crate::ctl_dev::{CtlRegistrar, HAdapter};
use crate::discover::PHYS_ADDR_INVALID;
use crate::host::UserHost;
use crate::nvctl::IoctlRm;
use crate::registry::DisplayRegistry;
use crate::shared::engine::{adapter_release, adapter_request, AdapterId, AdapterIo, CecPort, DisplayFacts, Request};
use crate::shared::host::{Host, Level};
use crate::shared::rm::session::Session;
use crate::shared::uapi::NVDPCEC_TX_ERROR;

/// The registry, the RM session and the host, borrowed for one engine run or request.
pub(crate) struct DaemonPort<'a> {
    pub(crate) registry: &'a mut DisplayRegistry<CtlRegistrar>,
    pub(crate) session: &'a Session<IoctlRm>,
    pub(crate) host: &'a UserHost,
}

impl DaemonPort<'_> {
    /// Ends the tunnelling of every adapter the registry unregistered since the last call
    /// ([`adapter_release`]: idle when the display is still there).
    fn drain_released(&mut self) {
        for slot in self.registry.registrar_mut().released.iter_mut() {
            if let Some(mut r) = slot.take() {
                adapter_release(self.session, r.gpu, r.display_id, &mut r.io, r.idle, self.host);
            }
        }
    }

    /// A CEC framework request for the module's adapter `dev_id` ([`adapter_request`]). A failed
    /// transmit is answered with `NVDPCEC_TX_ERROR` at once: the module waits for its result. A
    /// failure is a warning, except a disable on a display that is gone
    /// ([`Request::failure_level`]). An adapter the daemon no longer has (unregistered meanwhile)
    /// is skipped.
    pub(crate) fn request(&mut self, dev_id: u32, req: Request<'_>) {
        let Some(a) = self.registry.adapters().find(|a| a.dev_id == dev_id) else {
            if self.host.log_enabled(Level::Debug) {
                self.host.log(Level::Debug, format_args!("request {req:?} for unknown adapter {dev_id}"));
            }
            return;
        };
        let aid = a.aid;
        let res = adapter_request(self.session, a.gpu, a.display_id, &mut a.io.borrow_mut(), req, self.host);
        if let Err(e) = res {
            if matches!(req, Request::Transmit { .. }) {
                self.registry.tx_done(aid, NVDPCEC_TX_ERROR);
            }
            let level = req.failure_level(self.registry.phys_addr(aid) == Some(PHYS_ADDR_INVALID));
            if self.host.log_enabled(level) {
                self.host.log(level, format_args!("adapter {dev_id}: request {req:?} failed: {}", crate::cmd::strerror(e)));
            }
        }
    }

    /// At exit: idles every adapter whose tunnelling is enabled ([`adapter_release`] with `idle`),
    /// removing nothing: the module keeps the adapters for a restarted daemon.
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

    fn display_seen(&mut self, now: u64, gpu: usize, d: &DisplayFacts, edid: &[u8]) -> Option<AdapterId> {
        let id = self.registry.display_seen(now, gpu, d, edid);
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
