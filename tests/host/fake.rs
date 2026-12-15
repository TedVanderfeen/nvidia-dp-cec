// SPDX-License-Identifier: MIT
//! Fake DPCD behind a scripted AUX backend (tests/test_aux.c and
//! tests/test_cec_tunnel.c fakes combined). `DP_CEC_TUNNELING_IRQ_FLAGS` is
//! write-1-to-clear. Panics on any transaction that breaks AGENTS.md rules 1-2.
//! Also [`FakeHost`], the platform services of the shared code.

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::fmt;

use crate::shared::aux::{AuxBackend, AuxReply, MAX_CHUNK};
use crate::shared::rm::abi::{
    NV0073_CTRL_DP_AUXCH_REPLYTYPE_ACK, NV0073_CTRL_DP_AUXCH_REPLYTYPE_DEFER, NV0073_CTRL_DP_AUXCH_REPLYTYPE_NACK, NV_OK,
};
use crate::shared::dpcd::DP_CEC_TUNNELING_IRQ_FLAGS;
use crate::shared::host::{Clock, Host, Level};

pub(crate) const MEM_SIZE: usize = 0x4000;

/// One scripted reply.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Step {
    pub(crate) status: u32,
    pub(crate) reply_type: u32,
    /// Bytes to report on ACK; None = everything asked for.
    pub(crate) done: Option<u32>,
    pub(crate) retry_ms: u32,
}

pub(crate) const DEFER: Step = Step { status: NV_OK, reply_type: NV0073_CTRL_DP_AUXCH_REPLYTYPE_DEFER, done: Some(0), retry_ms: 0 };
pub(crate) const NACK: Step = Step { status: NV_OK, reply_type: NV0073_CTRL_DP_AUXCH_REPLYTYPE_NACK, done: Some(0), retry_ms: 0 };
pub(crate) const ACK_ALL: Step = Step { status: NV_OK, reply_type: NV0073_CTRL_DP_AUXCH_REPLYTYPE_ACK, done: None, retry_ms: 0 };

pub(crate) const fn ack(n: u32) -> Step {
    Step { status: NV_OK, reply_type: NV0073_CTRL_DP_AUXCH_REPLYTYPE_ACK, done: Some(n), retry_ms: 0 }
}

pub(crate) const fn rm(status: u32, retry_ms: u32) -> Step {
    Step { status, reply_type: 0, done: Some(0), retry_ms }
}

pub(crate) struct Fake {
    pub(crate) mem: Vec<u8>,
    pub(crate) script: VecDeque<Step>,
    pub(crate) calls: u32,
    /// Length of every transaction.
    pub(crate) lens: Vec<usize>,
    pub(crate) slept_us: u64,
    /// (addr, data) of every acknowledged write, in order.
    pub(crate) writes: Vec<(u32, Vec<u8>)>,
    /// (addr, len) of every read transaction, in order.
    pub(crate) reads: Vec<(u32, usize)>,
    /// Reads longer than 2 bytes return 0 for these addresses (an adapter
    /// that serves some registers only to short reads).
    pub(crate) zeros_in_long_reads: std::ops::Range<u32>,
}

impl Fake {
    /// Memory filled with a pattern (as test_aux.c).
    pub(crate) fn patterned() -> Self {
        let mut f = Self::zeroed();
        for (i, b) in f.mem.iter_mut().enumerate() {
            *b = (i * 7 + 3) as u8;
        }
        f
    }

    /// Zeroed memory (as test_cec_tunnel.c).
    pub(crate) fn zeroed() -> Self {
        Fake {
            mem: vec![0; MEM_SIZE],
            script: VecDeque::new(),
            calls: 0,
            lens: Vec::new(),
            slept_us: 0,
            writes: Vec::new(),
            reads: Vec::new(),
            zeros_in_long_reads: 0..0,
        }
    }

    pub(crate) fn script(&mut self, steps: &[Step]) {
        self.script = steps.iter().copied().collect();
    }

    pub(crate) fn at(&self, addr: u32) -> u8 {
        self.mem[addr as usize]
    }

    pub(crate) fn set(&mut self, addr: u32, v: u8) {
        self.mem[addr as usize] = v;
    }
}

impl AuxBackend for Fake {
    fn xfer(&mut self, write: bool, addr: u32, data: &mut [u8]) -> AuxReply {
        let len = data.len();
        assert!((1..=MAX_CHUNK).contains(&len), "transaction of {len} bytes (rule 2)");
        assert!(
            !write || (0x3000..=0x30ff).contains(&addr) && addr as usize + len <= 0x3100,
            "write outside 0x3000-0x30ff: 0x{addr:05x}+{len} (rule 1)"
        );
        let s = self.script.pop_front().unwrap_or(ACK_ALL);
        self.calls += 1;
        self.lens.push(len);
        if !write {
            self.reads.push((addr, len));
        }

        let mut r = AuxReply { status: s.status, reply_type: s.reply_type, done: 0, retry_ms: s.retry_ms };
        if s.status != NV_OK || s.reply_type != NV0073_CTRL_DP_AUXCH_REPLYTYPE_ACK {
            return r;
        }
        let done = s.done.map_or(len, |d| (d as usize).min(len));
        let a = addr as usize;
        if write {
            self.writes.push((addr, data[..done].to_vec()));
            for (i, &v) in data[..done].iter().enumerate() {
                if (a + i) as u32 == DP_CEC_TUNNELING_IRQ_FLAGS {
                    self.mem[a + i] &= !v;
                } else {
                    self.mem[a + i] = v;
                }
            }
        } else {
            data[..done].copy_from_slice(&self.mem[a..a + done]);
            if len > 2 {
                for (i, v) in data[..done].iter_mut().enumerate() {
                    if self.zeros_in_long_reads.contains(&((a + i) as u32)) {
                        *v = 0;
                    }
                }
            }
        }
        r.done = done as u32;
        r
    }

    fn sleep_us(&mut self, us: u32) {
        self.slept_us += u64::from(us);
    }
}

/// `Clock` + `Host` for tests: a clock the test sets (sleeping records the time slept and does
/// not advance it) and a log that keeps every message.
#[allow(dead_code)] // Temporary (design §9 step 2): used by the step 3 tests.
#[derive(Default)]
pub(crate) struct FakeHost {
    pub(crate) now: Cell<u64>,
    pub(crate) slept_us: Cell<u64>,
    pub(crate) logs: RefCell<Vec<(Level, String)>>,
    /// Debug messages enabled (the helper's `-v`).
    pub(crate) debug: bool,
}

#[allow(dead_code)] // Temporary (design §9 step 2): used by the step 3 tests.
impl FakeHost {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn set_now(&self, ms: u64) {
        self.now.set(ms);
    }

    pub(crate) fn advance(&self, ms: u64) {
        self.now.set(self.now.get() + ms);
    }

    /// Whether a message at `level` contains `text`.
    pub(crate) fn logged(&self, level: Level, text: &str) -> bool {
        self.logs.borrow().iter().any(|(l, m)| *l == level && m.contains(text))
    }
}

impl Clock for FakeHost {
    fn now_ms(&self) -> u64 {
        self.now.get()
    }

    fn sleep_us(&self, us: u32) {
        self.slept_us.set(self.slept_us.get() + u64::from(us));
    }
}

impl Host for FakeHost {
    fn log(&self, level: Level, msg: fmt::Arguments<'_>) {
        self.logs.borrow_mut().push((level, msg.to_string()));
    }

    fn log_enabled(&self, level: Level) -> bool {
        level != Level::Debug || self.debug
    }
}
