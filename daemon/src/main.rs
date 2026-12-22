// SPDX-License-Identifier: GPL-2.0-or-later

//! `nvidia-dp-cecd`: CEC over DisplayPort for the NVIDIA driver, without a kernel module
//! (`docs/development.md`, "Architecture"). One binary, two processes, plus read-only and debug
//! commands:
//!
//! - `hold`: the port holder ([`holder::main`]): one emulated Pulse-Eight dongle per display on a
//!   pty with the `serport` line discipline, so the in-tree `pulse8-cec` registers its
//!   `/dev/cecN`. No NVIDIA access.
//! - `run [--unregister-delay S|never] [--snoop]`: the daemon ([`run::run`]): NVIDIA RM access,
//!   display discovery, CEC tunnelling, and a holder port per CEC-capable display.
//! - `resume-barrier`, `status`: the holder's one-shot clients ([`holder::barrier`],
//!   [`holder::status`]).
//! - `probe` (default): connected DisplayPort displays, their CEC tunnelling and DRM connector
//!   ([`cmd::probe`]).
//! - `bench [MS [S]]`: CPU cost of polling an adapter.
//! - `test-tx`: one CEC round trip on the first CEC-capable adapter ([`cmd::test_tx`]).
//!
//! Exit codes: `run`'s are design §7.3 ([`exit`]): 0 stopped, 1 runtime failure, 2 permanent
//! (bad usage included), 3 holder protocol mismatch, 4 not ready yet. `status`: 4 when no holder
//! answers. The other commands: 0 success, 1 failure while running (or `test-tx`: the TV did not
//! answer), 2 cannot start or bad usage.
//!
//! Modules, besides those of the commands above:
//!
//! - DisplayPort and CEC tunnelling: [`dpcd`] (the register map and the rule-1 write window),
//!   [`aux`] (chunked AUX reads and writes with retries), [`tunnel`] (the tunnelling registers
//!   and the per-display probe), [`edid`] (the physical address).
//! - The engine ([`engine`]): the pump run, the scan and the adapter requests, with its timing
//!   ([`pump`]) and what the scan remembers between scans ([`scan`]).
//! - RM ([`rm`]): the call paths, the ABI, one GPU and the session; the ioctls are [`nvctl`]'s.
//! - Platform: [`host`] (clock, logging, address types), [`sys`] (the FFI `std` lacks).
//!
//! The host tests include these files by `#[path]` (`tests/host/lib.rs`); the daemon is a
//! binary crate only, so an unused item anywhere in `daemon/src/` is an error in every daemon
//! build (`make`, `make static`).

#![deny(dead_code)]

mod aux;
mod cmd;
mod discover;
mod dpcd;
mod drm;
mod edid;
mod engine;
mod exit;
mod holder;
mod holder_link;
mod holder_proto;
mod host;
mod nvctl;
mod pulse8;
mod pump;
mod registry;
mod rm;
mod run;
mod scan;
mod sys;
mod tunnel;
mod version;

use std::env;
use std::io::{self, Write};
use std::path::Path;
use std::process::{Command, ExitCode};
use std::time::{Duration, Instant};

use dpcd::DP_CEC_TUNNELING_IRQ_FLAGS;
use host::{Host, Level, UserHost};
use nvctl::{IoctlRm, NodeWait};
use rm::session::Session;

const USAGE: &str = "\
Usage: nvidia-dp-cecd [-v] [COMMAND]

Commands:
  probe   List connected DisplayPort displays and their CEC tunneling
          support (read-only; default)
  run [--unregister-delay SECONDS|never] [--snoop]
          Service: open a port in the holder (a /dev/cecN) for each
          CEC-capable display and relay CEC traffic until SIGTERM. A display
          that stays disconnected for SECONDS (default 60; 0: at once;
          1000 or more, or never: never) loses its port. --snoop: monitor
          all CEC traffic while an adapter is enabled (debugging)
  hold    Service: the port holder, which keeps one emulated Pulse-Eight
          dongle (a /dev/cecN) per display that run asks for
  resume-barrier
          After a system resume: wait (at most 2 s) until the re-created
          /dev/cecN are configured again by their consumer (cecd);
          always exits 0
  status  Show the holder's protocol, build and ports, and on SteamOS with
          the patched cecd which cecd starts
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
    exit::PERMANENT
}

fn main() -> ExitCode {
    ExitCode::from(cli(env::args_os().skip(1).map(|a| a.to_string_lossy().into_owned())))
}

/// Parses the arguments as `getopt("vh")` with GNU argument permutation does, and runs the
/// command; returns the exit code.
fn cli(mut args: impl Iterator<Item = String>) -> u8 {
    let mut words = Vec::new();
    let mut options = true;
    // `run --unregister-delay S` (or `=S`; `never` as 1000 or more), `run --snoop`.
    let mut unregister_delay: Option<u32> = None;
    let mut snoop = false;
    while let Some(a) = args.next() {
        if options && a == "--" {
            options = false;
        } else if options && (a == "--unregister-delay" || a.starts_with("--unregister-delay=")) {
            let value = match a.split_once('=') {
                Some((_, v)) => Some(v.to_owned()),
                None => args.next(),
            };
            let seconds = |v: String| if v == "never" { Some(discover::NEVER_UNREGISTER_S) } else { v.parse().ok() };
            match value.and_then(seconds) {
                Some(s) => unregister_delay = Some(s),
                None => {
                    eprintln!("nvidia-dp-cecd: --unregister-delay needs a number of seconds or never");
                    return usage_error();
                }
            }
        } else if options && a == "--snoop" {
            snoop = true;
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
    if (unregister_delay.is_some() || snoop) && cmd != "run" {
        eprintln!("nvidia-dp-cecd: --unregister-delay and --snoop are options of run");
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
        ("status", []) => {
            let code = holder::status();
            print_cecd();
            code
        }
        ("run", []) => run::run(
            &host,
            unregister_delay.unwrap_or((discover::UNREGISTER_DELAY_MS / 1000) as u32),
            snoop,
        ),
        (other, []) => {
            host.log(Level::Err, format_args!("unknown command '{other}'"));
            usage_error()
        }
    }
}

/// `status`'s last line where `install.sh --patch-cecd` installed the patched cecd: which cecd
/// starts, and why, from the script that decides it (`packaging/cecd/start`). Nothing elsewhere.
fn print_cecd() {
    let start = env::current_exe().ok().and_then(|exe| Some(exe.parent()?.parent()?.join("cecd/start")));
    if let Some(start) = start.filter(|s| s.is_file()) {
        if let Err(e) = Command::new(&start).arg("--check").status() {
            eprintln!("status: {}: {e}", start.display());
        }
    }
}

/// The RM session of the read-only and debug commands: root, the RM without OS events, every GPU
/// set up. None (logged) when that fails or no GPU is usable.
fn open_session(host: &UserHost) -> Option<Session<IoctlRm>> {
    if !run::require_root(host) {
        return None;
    }
    let session = Session::new(IoctlRm::open(host, false, NodeWait::NONE).ok()?, host);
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
    match cmd::probe(&mut out, s.rm().version(), &s, &connector, &drm::driver_cec, host).and_then(|()| out.flush()) {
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
    cmd::test_tx(&mut out, &s, &drm::driver_cec, host, &sys::terminated)
        .and_then(|rc| out.flush().map(|()| rc))
        .unwrap_or_else(output_failed)
}

/// `bench`: one 1-byte AUX read of `DP_CEC_TUNNELING_IRQ_FLAGS` every `interval_ms` for
/// `seconds` on the first CEC-capable adapter, then the CPU time used (`getrusage`). Read-only.
fn bench(host: &UserHost, interval_ms: u64, seconds: u64) -> u8 {
    let Some(s) = open_session(host) else {
        return 2;
    };
    let Some((gi, id)) = cmd::first_cec_display(&s, &drm::driver_cec, host) else {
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
