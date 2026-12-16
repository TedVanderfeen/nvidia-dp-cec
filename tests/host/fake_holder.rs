// SPDX-License-Identifier: GPL-2.0-or-later
//! The holder's end of a socket pair whose other end is the daemon's real `HolderLink`: what the
//! holder sends, and what the daemon sent it, decoded.

use std::os::unix::net::UnixStream;
use std::time::Duration;

use crate::holder_link::{ConnectError, HolderLink};
use crate::holder_proto::{decode, Dir, InBuf, Msg, OutBuf, SOCKET_CAP, VERSION_MAJOR};

/// How long the link waits for the hello's answer.
const HELLO: Duration = Duration::from_secs(5);

/// The holder's end.
pub(crate) struct FakeHolder {
    pub(crate) sock: UnixStream,
    inbuf: InBuf,
}

impl FakeHolder {
    fn new(sock: UnixStream) -> Self {
        sock.set_nonblocking(true).unwrap();
        FakeHolder { sock, inbuf: InBuf::new() }
    }

    /// Sends `msg` for port `port`.
    pub(crate) fn send(&mut self, port: u8, msg: Msg<'_>) {
        let mut out = OutBuf::new(SOCKET_CAP);
        msg.encode(port, &mut out).unwrap();
        out.flush(&mut self.sock).unwrap();
        assert!(out.is_empty());
    }

    /// Every message the daemon sent so far, as [`sent`] gives them.
    pub(crate) fn got(&mut self) -> Vec<(u8, String)> {
        self.inbuf.fill(&mut self.sock).unwrap();
        let mut msgs = Vec::new();
        while let Some(f) = self.inbuf.next_frame().unwrap() {
            let port = f.port;
            msgs.push((port, format!("{:?}", decode(f, Dir::ToHolder).unwrap())));
        }
        msgs
    }

    /// The messages the daemon sent after flushing `link`.
    pub(crate) fn flushed(&mut self, link: &mut HolderLink) -> Vec<(u8, String)> {
        link.flush().unwrap();
        self.got()
    }
}

/// `msg` for port `port` as [`FakeHolder::got`] lists it.
pub(crate) fn sent(port: u8, msg: Msg<'_>) -> (u8, String) {
    (port, format!("{msg:?}"))
}

/// A link whose hello the holder answered with `major`.
pub(crate) fn handshake(major: u8) -> (Result<HolderLink, ConnectError>, FakeHolder) {
    let (d, h) = UnixStream::pair().unwrap();
    let mut holder = FakeHolder::new(h);
    holder.send(0, Msg::HelloReply { major, minor: 7, build_id: [0xab; 8] });
    (HolderLink::handshake(d, HELLO), holder)
}

/// A connected link and its holder, the hello taken.
pub(crate) fn link() -> (HolderLink, FakeHolder) {
    let (l, mut h) = handshake(VERSION_MAJOR);
    let l = l.unwrap();
    h.got();
    (l, h)
}
