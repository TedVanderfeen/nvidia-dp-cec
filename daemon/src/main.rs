// SPDX-License-Identifier: MIT

//! `nvidia-dp-cecd`: NVIDIA RM access, display discovery, CEC tunnelling and CEC adapter
//! registration for nvidia-dp-cec.ko, which only creates the adapters and passes CEC requests
//! through (design `docs/reports/userspace-only-option.md` §1), plus read-only and debug
//! commands.
//!
//! - `probe` (default): connected DisplayPort displays, their CEC tunnelling and DRM connector
//!   ([`cmd::probe`]).
//! - `run [--unregister-delay S]`: the service ([`run::run`]).
//! - `bench [MS [S]]`: CPU cost of polling an adapter.
//! - `test-tx`: one CEC round trip on the first CEC-capable adapter ([`cmd::test_tx`]).
//!
//! Exit codes: 0 success, 1 failure while running (or `test-tx`: the TV did not answer), 2 cannot
//! start or bad usage.
//!
//! The engine, RM display logic, AUX and tunnelling come from `shared/` (D23), included as
//! source. The daemon is the only user of `shared/`, so an unused item, in `shared/` or in the
//! daemon's own files, is an error in every daemon build (`make`, `make static`).

#![deny(dead_code)]

#[path = "../../shared/mod.rs"]
mod shared;

mod cmd;
mod ctl_dev;
mod discover;
mod drm;
mod holder;
mod host;
mod nvctl;
mod port;
mod registry;
mod run;
mod sys;
mod version;

// The holder protocol, its daemon end and the dongle emulator (design
// `docs/reports/serio-cec-design.md` §2.6): `todo!()` scaffolds until §12 steps 3 and 5. The
// `allow`s go once `hold` and `run` reach every item (steps 4 and 5).
#[allow(dead_code)]
mod holder_link;
#[allow(dead_code)]
mod holder_proto;
#[allow(dead_code)]
mod pulse8;

/// Exit codes of `run` (design `docs/reports/serio-cec-design.md` §7.3); the unit restarts on 1
/// and 4 (`RestartPreventExitStatus=2 3`).
// The `allow` goes when `run` returns them (§12 step 5).
#[allow(dead_code)]
mod exit {
    /// Stopped by SIGTERM or SIGINT.
    pub(crate) const STOPPED: u8 = 0;
    /// Runtime failure: `poll()` error, `/dev/nvidiactl` `POLLERR`/`POLLHUP`, the holder hung up
    /// or broke the protocol, an outbound buffer over its cap.
    pub(crate) const FAILURE: u8 = 1;
    /// Permanent, this system can't be served: not root or no `CAP_SYS_ADMIN`, bad command line,
    /// unsupported NVIDIA driver, no NVIDIA GPU at all.
    pub(crate) const PERMANENT: u8 = 2;
    /// The holder's protocol major differs (§2.4).
    pub(crate) const PROTOCOL: u8 = 3;
    /// Transient, not ready yet: NVIDIA nodes still missing after the node wait, no GPU drives a
    /// display yet, the holder's socket missing or refusing.
    pub(crate) const TRANSIENT: u8 = 4;
}

use std::io::{self, Write};
use std::path::Path;
use std::process::ExitCode;
use std::time::{Duration, Instant};

use host::UserHost;
use nvctl::{IoctlRm, NodeWait};
use shared::attach::GpuWatch;
use shared::aux;
use shared::dpcd::DP_CEC_TUNNELING_IRQ_FLAGS;
use shared::host::{Host, Level};
use shared::rm::session::Session;

const USAGE: &str = "\
Usage: nvidia-dp-cecd [-v] [COMMAND]

Commands:
  probe   List connected DisplayPort displays and their CEC tunneling
          support (read-only; default)
  run [--unregister-delay SECONDS]
          Service: register a CEC adapter with nvidia-dp-cec.ko for each
          CEC-capable display and relay CEC traffic until SIGTERM. A display
          that stays disconnected for SECONDS (default 5; 0: at once;
          1000 or more: never) loses its adapter
  bench [INTERVAL_MS [SECONDS]]
          Benchmark the poll loop: one 1-byte read of DPCD 0x3004 per
          interval (default 20 ms for 30 s) on the first CEC-capable adapter,
          then report CPU time (read-only)
  test-tx Debug: on the first CEC-capable adapter, temporarily enable
          tunneling as logical address 4, ask the TV for its power status
          and print the reply, then restore the adapter's previous state

Options:
  -v      Debug logging
  -h      Show this help
";

fn usage_error() -> u8 {
    eprint!("{USAGE}");
    2
}

fn main() -> ExitCode {
    ExitCode::from(cli(std::env::args_os().skip(1).map(|a| a.to_string_lossy().into_owned())))
}

/// Parses the arguments as `getopt("vh")` with GNU argument permutation does, and runs the
/// command; returns the exit code.
fn cli(mut args: impl Iterator<Item = String>) -> u8 {
    let mut words = Vec::new();
    let mut options = true;
    // `run --unregister-delay S` (or `=S`).
    let mut unregister_delay: Option<u32> = None;
    while let Some(a) = args.next() {
        if options && a == "--" {
            options = false;
        } else if options && (a == "--unregister-delay" || a.starts_with("--unregister-delay=")) {
            let value = match a.split_once('=') {
                Some((_, v)) => Some(v.to_owned()),
                None => args.next(),
            };
            match value.and_then(|v| v.parse().ok()) {
                Some(s) => unregister_delay = Some(s),
                None => {
                    eprintln!("nvidia-dp-cecd: --unregister-delay needs a number of seconds");
                    return usage_error();
                }
            }
        } else if options && a.len() > 1 && a.starts_with('-') {
            for c in a.chars().skip(1) {
                match c {
                    'v' => host::set_debug(true),
                    'h' => {
                        print!("{USAGE}");
                        return 0;
                    }
                    _ => {
                        eprintln!("nvidia-dp-cecd: invalid option -- '{c}'");
                        return usage_error();
                    }
                }
            }
        } else {
            words.push(a);
        }
    }
    let mut words = words.iter().map(String::as_str);
    let cmd = words.next().unwrap_or("probe");
    let rest: Vec<&str> = words.collect();
    let host = UserHost::new();
    if unregister_delay.is_some() && cmd != "run" {
        eprintln!("nvidia-dp-cecd: --unregister-delay is an option of run");
        return usage_error();
    }
    match (cmd, rest.as_slice()) {
        ("bench", rest) if rest.len() <= 2 => {
            let num = |i: usize, default: u64| rest.get(i).map_or(Some(default), |s| s.parse().ok().filter(|&n| n != 0));
            match (num(0, 20), num(1, 30)) {
                (Some(interval), Some(seconds)) => bench(&host, interval, seconds),
                _ => usage_error(),
            }
        }
        ("bench", _) => usage_error(),
        (_, [_, ..]) => usage_error(),
        ("probe", []) => probe(&host),
        ("test-tx", []) => test_tx(&host),
        ("hold", []) => holder::main(Path::new(holder_proto::SOCKET_PATH)),
        ("resume-barrier", []) => holder::barrier(),
        ("status", []) => holder::status(),
        ("run", []) => run::run(
            &host,
            unregister_delay.unwrap_or((discover::UNREGISTER_DELAY_MS / 1000) as u32),
        ),
        (other, []) => {
            host.log(Level::Err, format_args!("unknown command '{other}'"));
            usage_error()
        }
    }
}

/// The RM session of the read-only and debug commands: root, the RM without OS events, every GPU
/// set up. None (logged) when that fails or no GPU is usable.
fn open_session(host: &UserHost) -> Option<Box<Session<IoctlRm>>> {
    if !run::require_root(host) {
        return None;
    }
    let session = run::boxed_session(IoctlRm::open(host, false, NodeWait::NONE).ok()?);
    session.attach(&mut GpuWatch::new(), host);
    if session.gpus().is_empty() {
        host.log(Level::Err, format_args!("no usable NVIDIA GPU with a display"));
        return None;
    }
    Some(session)
}

/// Exit code of a command whose output failed (closed stdout, for one).
fn output_failed(e: io::Error) -> u8 {
    host::log(Level::Err, format_args!("stdout: {e}"));
    1
}

fn probe(host: &UserHost) -> u8 {
    let Some(s) = open_session(host) else {
        return 2;
    };
    let mut out = io::stdout().lock();
    let connector = |pci, edid: &[u8]| drm::find_connector(Path::new(drm::SYSFS_DRM), pci, edid);
    match cmd::probe(&mut out, s.rm().version(), s.rm().cards(), &s, &connector, host).and_then(|()| out.flush()) {
        Ok(()) => 0,
        Err(e) => output_failed(e),
    }
}

fn test_tx(host: &UserHost) -> u8 {
    let Some(s) = open_session(host) else {
        return 2;
    };
    if let Err(e) = sys::on_terminate() {
        host.log(Level::Err, format_args!("sigaction: {e}"));
        return 2;
    }
    let mut out = io::stdout().lock();
    cmd::test_tx(&mut out, &s, host, &sys::terminated).and_then(|rc| out.flush().map(|()| rc)).unwrap_or_else(output_failed)
}

/// `bench`: one 1-byte AUX read of `DP_CEC_TUNNELING_IRQ_FLAGS` every `interval_ms` for
/// `seconds` on the first CEC-capable adapter, then the CPU time used (`getrusage`). Read-only.
fn bench(host: &UserHost, interval_ms: u64, seconds: u64) -> u8 {
    let Some(s) = open_session(host) else {
        return 2;
    };
    let Some((gi, id)) = cmd::first_cec_display(&s, host) else {
        host.log(Level::Err, format_args!("no CEC-capable adapter found"));
        return 2;
    };
    let mut a = s.gpus()[gi].aux(id, host);
    let rusage = || {
        sys::rusage_self().map_err(|e| {
            host.log(Level::Err, format_args!("getrusage: {e}"));
        })
    };
    let Ok(before) = rusage() else {
        return 1;
    };
    let (mut polls, mut errors, mut busy) = (0u64, 0u64, Duration::ZERO);
    let t0 = Instant::now();
    while t0.elapsed() < Duration::from_secs(seconds) {
        std::thread::sleep(Duration::from_millis(interval_ms));
        let t = Instant::now();
        if aux::read(&mut a, DP_CEC_TUNNELING_IRQ_FLAGS, &mut [0u8]).is_err() {
            errors += 1;
        }
        busy += t.elapsed();
        polls += 1;
    }
    let wall = t0.elapsed().as_secs_f64();
    let Ok(after) = rusage() else {
        return 1;
    };
    let user = after.utime.secs() - before.utime.secs();
    let system = after.stime.secs() - before.stime.secs();
    let line = format!(
        "interval {} ms: {} polls ({} errors) in {:.1} s, mean call {:.3} ms, user {:.3} s, system {:.3} s, CPU {:.2} %",
        interval_ms,
        polls,
        errors,
        wall,
        busy.as_secs_f64() * 1e3 / polls.max(1) as f64,
        user,
        system,
        (user + system) / wall * 100.0
    );
    match writeln!(io::stdout(), "{line}") {
        Ok(()) => 0,
        Err(e) => output_failed(e),
    }
}
