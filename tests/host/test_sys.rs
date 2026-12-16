// SPDX-License-Identifier: MIT
//! `daemon/src/sys.rs`: the daemon's `EINTR` rule at stop and its resume detection (design §5.2),
//! and the holder's platform calls that run unprivileged (serio design §2.2, §2.5, §7.1): the
//! pty, `poll` over N fds, threads with signals blocked, inotify and `sd_notify`. The `serport`
//! attach and `CEC_ADAP_S_PHYS_ADDR` need root and the kernel modules: the VM test covers them.

use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{ErrorKind, Read, Write};
use std::os::fd::AsRawFd;
use std::os::linux::net::SocketAddrExt;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{SocketAddr, UnixDatagram, UnixStream};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use crate::sys::{
    boot_offset_ms, eintr_action, notify_socket, poll_fds, serio_tag, slept_ms, spawn_signals_blocked, Eintr,
    Inotify, PollFd, Pty, Watch, IN_ATTRIB, IN_CLOSE_NOWRITE, IN_CLOSE_WRITE, IN_CREATE, IN_IGNORED, IN_MOVED_TO,
    IN_ONLYDIR, IN_OPEN, RESUME_GAP_MS,
};

#[test]
fn eintr_is_retried_only_without_a_stop_request() {
    // The freezer at suspend entry: retry, the ioctl runs once the system resumed.
    assert_eq!(eintr_action(false, false), Eintr::Retry);
    // SIGTERM while an RM ioctl waits for the resume: fail and latch, so that the stop path's
    // calls fail fast.
    assert_eq!(eintr_action(true, false), Eintr::FailAndLatch);
    // Already latched: fail, whatever the flag.
    assert_eq!(eintr_action(true, true), Eintr::Fail);
    assert_eq!(eintr_action(false, true), Eintr::Fail);
}

#[test]
fn a_boot_offset_growth_of_a_second_is_a_sleep() {
    assert_eq!(slept_ms(5_000, 5_000), None);
    assert_eq!(slept_ms(5_000, 5_000 + RESUME_GAP_MS - 1), None);
    assert_eq!(slept_ms(5_000, 5_000 + RESUME_GAP_MS), Some(RESUME_GAP_MS));
    assert_eq!(slept_ms(5_000, 65_000), Some(60_000));
    // The offset never shrinks; if it read lower, that is no sleep.
    assert_eq!(slept_ms(5_000, 1_000), None);
}

#[test]
fn the_boot_offset_stands_still_while_the_system_is_awake() {
    // CLOCK_BOOTTIME and CLOCK_MONOTONIC advance together while awake, so their difference
    // barely moves over 100 ms (only the ms rounding of the two readings).
    let before = boot_offset_ms();
    std::thread::sleep(Duration::from_millis(100));
    let after = boot_offset_ms();
    assert!(after.abs_diff(before) <= 2, "{before} -> {after}");
}

/// An empty directory of this test's own under the temp dir.
fn scratch_dir(test: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("ndc-test-sys-{test}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir(&dir).expect("create the scratch dir");
    dir
}

/// Reads `f` (non-blocking) until it has `want.len()` bytes, waiting up to 1 s for each.
fn read_exactly(f: &File, want: usize) -> Vec<u8> {
    let mut got = Vec::new();
    let mut fds = [PollFd::new(f.as_raw_fd(), false)];
    while got.len() < want {
        assert_eq!(poll_fds(&mut fds, Some(Duration::from_secs(1))).expect("poll"), 1, "after {got:?}");
        let mut buf = [0u8; 64];
        let n = (&*f).read(&mut buf).expect("read");
        got.extend_from_slice(&buf[..n]);
    }
    got
}

#[test]
fn a_pty_carries_bytes_between_its_master_and_the_slave_of_its_index() {
    let pty = Pty::open().expect("open a pty");
    // The master is non-blocking: nothing to read yet.
    assert_eq!((&pty.master).read(&mut [0u8; 8]).unwrap_err().kind(), ErrorKind::WouldBlock);
    // Slave to master (N_TTY's output processing turns "\n" into "\r\n"): the slave opened for
    // TIOCGPTN's index belongs to this master, or nothing arrives.
    (&pty.slave).write_all(b"x\n").expect("write the slave");
    assert_eq!(read_exactly(&pty.master, 3), b"x\r\n");
    // Master to slave: one canonical line on the blocking slave.
    (&pty.master).write_all(b"y\n").expect("write the master");
    let mut line = [0u8; 8];
    let n = (&pty.slave).read(&mut line).expect("read the slave");
    assert_eq!(&line[..n], b"y\n");
}

#[test]
fn the_serio_tag_is_the_low_then_the_high_byte_of_the_pts_number() {
    assert_eq!(serio_tag(0), Some((0, 0)));
    assert_eq!(serio_tag(7), Some((7, 0)));
    assert_eq!(serio_tag(0x1234), Some((0x34, 0x12)));
    assert_eq!(serio_tag(0xffff), Some((0xff, 0xff)));
    // Two pts numbers must never share a tag: past 16 bits there is none.
    assert_eq!(serio_tag(0x1_0000), None);
}

#[test]
fn poll_reports_each_fd_and_skips_negative_ones() {
    let (a, b) = UnixStream::pair().expect("socketpair");
    let (fa, fb) = (a.as_raw_fd(), b.as_raw_fd());
    // Nothing to read, room to write: only `a`'s POLLOUT, which only its entry asked for.
    let mut fds = [PollFd::new(fa, true), PollFd::new(-1, true), PollFd::new(fb, false)];
    assert_eq!(poll_fds(&mut fds, Some(Duration::ZERO)).expect("poll"), 1);
    assert!(fds[0].writable() && !fds[0].readable() && !fds[0].hangup());
    assert!(!fds[1].writable() && !fds[1].readable() && !fds[1].hangup());
    assert!(!fds[2].writable() && !fds[2].readable());

    // Readable with no timeout returns at once.
    (&b).write_all(b"z").expect("write");
    let mut fds = [PollFd::new(fa, false)];
    assert_eq!(poll_fds(&mut fds, None).expect("poll"), 1);
    assert!(fds[0].readable() && !fds[0].writable());

    // The peer hung up.
    drop(b);
    let mut fds = [PollFd::new(fa, false)];
    assert_eq!(poll_fds(&mut fds, Some(Duration::ZERO)).expect("poll"), 1);
    assert!(fds[0].hangup());
}

#[test]
fn a_pri_only_entry_ignores_readable_data_but_reports_a_hang_up() {
    let (a, b) = UnixStream::pair().expect("socketpair");
    // Data waits (a CEC node's messages): no wake-up for an entry asking for POLLPRI alone.
    (&b).write_all(b"z").expect("write");
    let mut fds = [PollFd::new_pri(a.as_raw_fd())];
    assert_eq!(poll_fds(&mut fds, Some(Duration::ZERO)).expect("poll"), 0);
    assert!(!fds[0].readable());
    // A hang-up is reported whatever was asked (a CEC adapter that has gone).
    drop(b);
    let mut fds = [PollFd::new_pri(a.as_raw_fd())];
    assert_eq!(poll_fds(&mut fds, Some(Duration::ZERO)).expect("poll"), 1);
    assert!(fds[0].hangup());
}

#[test]
fn a_poll_timeout_never_ends_early() {
    let (a, _b) = UnixStream::pair().expect("socketpair");
    let mut fds = [PollFd::new(a.as_raw_fd(), false)];
    // 20.1 ms rounds up to 21 ms, not down to 20.
    let timeout = Duration::from_micros(20_100);
    let start = Instant::now();
    assert_eq!(poll_fds(&mut fds, Some(timeout)).expect("poll"), 0);
    assert!(start.elapsed() >= timeout, "{:?}", start.elapsed());
}

/// The calling thread's blocked signals (`SigBlk:` in `/proc/thread-self/status`).
fn blocked_signals() -> u64 {
    let status = fs::read_to_string("/proc/thread-self/status").expect("read /proc/thread-self/status");
    let line = status.lines().find_map(|l| l.strip_prefix("SigBlk:")).expect("SigBlk line");
    u64::from_str_radix(line.trim(), 16).expect("SigBlk hex")
}

#[test]
fn a_spawned_thread_has_sigterm_and_sigint_blocked_and_the_caller_keeps_its_mask() {
    const SIGINT: u64 = 1 << (2 - 1);
    const SIGTERM: u64 = 1 << (15 - 1);
    let before = blocked_signals();
    let inside = spawn_signals_blocked("test-blocked".to_owned(), blocked_signals).expect("spawn").join().expect("join");
    assert_eq!(inside & (SIGINT | SIGTERM), SIGINT | SIGTERM, "{inside:#x}");
    assert_eq!(blocked_signals(), before);
}

/// Waits up to 1 s for inotify events and returns them as (watch, mask, name).
fn inotify_read(ino: &mut Inotify) -> Vec<(Watch, u32, String)> {
    let mut fds = [PollFd::new(ino.fd(), false)];
    assert_eq!(poll_fds(&mut fds, Some(Duration::from_secs(1))).expect("poll"), 1);
    ino.read().expect("read").map(|e| (e.watch, e.mask, e.name.to_str().expect("UTF-8").to_owned())).collect()
}

#[test]
fn inotify_reports_the_seat_file_rename_in_a_watched_directory() {
    let dir = scratch_dir("inotify-dir");
    let mut ino = Inotify::new().expect("inotify");
    let w = ino.add_watch(&dir, IN_CREATE | IN_MOVED_TO | IN_CLOSE_WRITE | IN_ONLYDIR).expect("watch the dir");
    // logind's way: write seat0.XXXXXX, rename it to seat0.
    fs::write(dir.join("seat0.tmp"), "ACTIVE=c1\n").expect("write");
    fs::rename(dir.join("seat0.tmp"), dir.join("seat0")).expect("rename");
    assert_eq!(
        inotify_read(&mut ino),
        [
            (w, IN_CREATE, "seat0.tmp".to_owned()),
            (w, IN_CLOSE_WRITE, "seat0.tmp".to_owned()),
            (w, IN_MOVED_TO, "seat0".to_owned()),
        ]
    );
    // An empty queue reads as no events.
    assert_eq!(ino.read().expect("read").count(), 0);
    // A removed watch says so once, and can't be removed again.
    ino.rm_watch(w).expect("rm the watch");
    assert_eq!(inotify_read(&mut ino), [(w, IN_IGNORED, String::new())]);
    assert_eq!(ino.rm_watch(w).unwrap_err().raw_os_error(), Some(22));
    // IN_ONLYDIR refuses a file.
    assert_eq!(ino.add_watch(&dir.join("seat0"), IN_CREATE | IN_ONLYDIR).unwrap_err().raw_os_error(), Some(20));
    fs::remove_dir_all(&dir).expect("clean up");
}

#[test]
fn inotify_reports_opens_closes_and_attribute_changes_of_a_watched_file() {
    let dir = scratch_dir("inotify-file");
    let node = dir.join("cec0");
    fs::write(&node, "").expect("create");
    let mut ino = Inotify::new().expect("inotify");
    let w = ino.add_watch(&node, IN_OPEN | IN_CLOSE_WRITE | IN_CLOSE_NOWRITE | IN_ATTRIB).expect("watch the file");
    // A consumer opening and closing the node, then udevd changing its ACL.
    drop(File::open(&node).expect("open"));
    fs::set_permissions(&node, fs::Permissions::from_mode(0o600)).expect("chmod");
    assert_eq!(
        inotify_read(&mut ino),
        [(w, IN_OPEN, String::new()), (w, IN_CLOSE_NOWRITE, String::new()), (w, IN_ATTRIB, String::new())]
    );
    fs::remove_dir_all(&dir).expect("clean up");
}

#[test]
fn sd_notify_sends_one_datagram_to_a_path_or_an_abstract_socket() {
    let dir = scratch_dir("notify");
    let path = dir.join("notify");
    let rx = UnixDatagram::bind(&path).expect("bind the path");
    notify_socket(path.as_os_str(), "READY=1").expect("notify the path");
    let mut buf = [0u8; 64];
    let n = rx.recv(&mut buf).expect("recv");
    assert_eq!(&buf[..n], b"READY=1");

    let name = format!("ndc-test-sys-notify-{}", std::process::id());
    let rx = UnixDatagram::bind_addr(&SocketAddr::from_abstract_name(name.as_bytes()).expect("abstract name"))
        .expect("bind the abstract name");
    notify_socket(OsStr::new(&format!("@{name}")), "STOPPING=1").expect("notify the abstract name");
    let n = rx.recv(&mut buf).expect("recv");
    assert_eq!(&buf[..n], b"STOPPING=1");

    assert_eq!(notify_socket(OsStr::new("vsock:2:1234"), "READY=1").unwrap_err().kind(), ErrorKind::Unsupported);
    fs::remove_dir_all(&dir).expect("clean up");
}
