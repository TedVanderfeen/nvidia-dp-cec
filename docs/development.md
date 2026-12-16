# Development

For contributors. What users do is in [`install.md`](install.md); what is
built and verified is in the README's
[Status](../README.md#status).

## Architecture

### The gap

DisplayPort→HDMI adapters that implement **CEC-Tunneling-over-AUX** (VESA
DisplayPort 1.3+, §5.3.3.3.1) expose the HDMI CEC line as a block of DPCD
registers, `0x3000`–`0x30FF`, reachable over the DP AUX channel. Linux drives
them with `drivers/gpu/drm/display/drm_dp_cec.c`, which needs the display
driver's `drm_dp_aux`. amdgpu, i915 and nouveau provide one. NVIDIA's driver,
open or closed, does not. Its AUX access is RM's
`NV0073_CTRL_CMD_DP_AUXCH_CTRL` control, which root can call from userspace
through `/dev/nvidiactl`. So `/dev/cecN` never appears on NVIDIA GPUs.

### The two processes

Linux has no uinput-style API for CEC: nothing outside the kernel can create
a device in the `cec` subsystem directly. The one route without a kernel
module of our own is to pose as a serial CEC dongle, as `inputattach` does
for serial mice: a root process opens a pseudo-terminal, sets the in-tree
`serport` line discipline on its slave side, and tells it the device type
`SERIO_PULSE8_CEC`; the in-tree `pulse8-cec` driver then binds to the new
serio port and registers a CEC adapter, and the process plays the dongle's
firmware on the pty's master side.

One binary, `nvidia-dp-cecd`, runs as two processes:

|Process|Unit|Job|NVIDIA access|
|---|---|---|---|
|**Port holder** (`nvidia-dp-cecd hold`, `daemon/src/holder.rs`)|`nvidia-dp-cec-holder.service`|Owns each emulated dongle: the pty, the `serport` slave, the blocked `read()` that keeps the serio port and its `/dev/cecN` registered, the answers to `pulse8-cec`'s commands, the physical address ioctl, the re-registration after suspend and the resume barrier's answer|None|
|**Daemon** (`nvidia-dp-cecd run`, `daemon/src/run.rs`)|`nvidia-dp-cecd.service`|Everything that needs RM: GPU and display discovery, the engine (scan, pump, tunneling), and registration policy: which display gets a port, its physical address, when it goes|`/dev/nvidiactl`, `/dev/nvidiaN`|

The data path:

```
cecd / libcec / cec-ctl
        │ /dev/cecN (CEC_TRANSMIT, CEC_ADAP_S_LOG_ADDRS, …)
drivers/media/cec
        │ adap_enable / adap_log_addr / adap_transmit
pulse8-cec ── serio ── serport line discipline on /dev/pts/K
        │ Pulse-Eight frames (0xff … 0xfe) on the pty
port holder: pty master; answers set-up, ping, ack mask, controlled mode itself
        │ SOCK_STREAM, /run/nvidia-dp-cec/holder.sock
daemon: engine, registry
        │ NV0073_CTRL_CMD_DP_AUXCH_CTRL, one RM call per AUX transaction
adapter firmware ── HDMI CEC line ── TV
```

Who does the CEC protocol:

- `drivers/media/cec` claims logical addresses, answers core messages such
  as `<Give Physical Address>`, retries a transmit that wasn't acknowledged,
  and provides `/dev/cecN`. `pulse8-cec` passes it no attempt count, so the
  daemon puts each transmit on the bus once and `drivers/media/cec` retries
  in software.
- `pulse8-cec` translates the framework's calls into Pulse-Eight commands on
  the pty and the holder's answers back.
- The adapter's firmware does the bit timing on the HDMI CEC line, with the
  one attempt the daemon writes to `DP_CEC_TX_MESSAGE_INFO` (`0x3003`).
- As `drm_dp_cec.c` does for other drivers, the daemon writes outgoing
  messages to `DP_CEC_TX_MESSAGE_BUFFER` (`0x3020`) and reads incoming ones
  from `DP_CEC_RX_MESSAGE_BUFFER` (`0x3010`), each AUX transaction one
  `NV0073_CTRL_CMD_DP_AUXCH_CTRL` call.

Userspace sees an ordinary CEC device, so SteamOS's cecd, `cec-ctl` and
libcec need no changes.

### Why this shape

The project went through three shapes before this one (history and
evidence: the [tracker](planning/implementation-tracker.md), D7, D18, D23,
D27, D39):

- A C module and a C helper (M1–M3) worked (F31), but the C helper and the
  later Rust module duplicated the AUX, tunneling and scan logic.
- A Rust kernel module that called RM itself through `nvidia_get_rm_ops()`
  (D18) worked on the test rig, but needed Linux 6.17 with Rust support, the
  exact rustc that built the kernel and the kernel's Rust metadata; it had to
  allowlist NVIDIA branches, because nothing checks the layout of the
  in-kernel RM ops table; and a panic in it was a kernel bug. It is tag
  `rust-kmod-final`.
- A small C module that only registered `/dev/cecN` (one C file, built with
  DKMS on Arch and in a chroot on SteamOS), with this daemon doing all RM
  access (D27). It worked on the rig, but every install still built a kernel
  module per kernel, which meant kernel headers, Secure Boot signing and a
  rebuild after every SteamOS update. Its last tree is tag `c-module-final`;
  the module (`kmod/`, `include/uapi/`) was deleted after it.
- The dongle emulation removes the kernel build (D39–D50). A prototype
  measured the same round trips as the C module within the TV's jitter
  (`<Give Device Power Status>` 189–200 ms against 185–194 ms), a holder at 0
  ticks per minute idle, and the same `/dev/cecN` across daemon restarts.
  What it costs is in the README's [Limits](../README.md#limits).

The holder is a process of its own because the `read()` that keeps a serio
port registered dies with its thread: holding the pty's fds elsewhere, or in
systemd's fd store, doesn't keep the port. So the process that owns the ports
must outlive daemon restarts, and it stays small and free of RM so that it
rarely changes ([Restarts and upgrades](#restarts-and-upgrades)).

### The holder

`daemon/src/holder.rs` is a pure state machine, `Core`, fed the clock
(`CLOCK_MONOTONIC` ms, which stops during suspend), socket and pty bytes,
reader deaths, inotify events and seat0's state, plus an I/O shell that runs
the `poll()` loop and owns the threads and fds. The host tests drive `Core`
directly.

- **Per port:** the pty master and the `serport` slave (`TIOCSETD`
  `N_MOUSE`, which `serport` allows only with `CAP_SYS_ADMIN`; `SPIOCSTYPE`
  with `SERIO_PULSE8_CEC` and the pts number as the serio id tag); a
  **reader thread** with every signal blocked, sitting in `read()` on the
  slave, which keeps the serio port registered; a **PA worker** thread for
  `CEC_ADAP_S_PHYS_ADDR`, which blocks until the driver's commands are
  answered and so must never run on the thread that answers them (serialized,
  latest value wins); a **node watcher** thread while a node is kept (below);
  and the emulated firmware state (`pulse8::Firmware`).
- **The main thread:** one `poll()` over the listening socket, the
  connections, every pty master, the readers' and node watchers' wake socket
  and one inotify fd.
  It answers every `pulse8-cec` command from cached state (firmware version
  12, autonomous mode off, the cached controlled mode and ack mask) and never
  blocks: no RM call, no `/dev/cecN` ioctl, no blocking write. Every writer
  appends whole messages to a bounded buffer and writes what the fd takes;
  the rest goes on `POLLOUT` (64 KiB per connection, 4 KiB per pty).
- **Discovery without polling:** inotify on `/dev` (`IN_CREATE` of `cecN`,
  matched to its port through the serio tag in sysfs), on
  `/run/systemd/seats` (logind renames `seat0.XXXXXX` to `seat0`) and on each
  port's node (other processes' opens and closes, udev's ACL changes). There
  is no timer at idle; `pulse8-cec` pings every 15 s, which the main thread
  answers.
- **The kept fd:** the holder opens each new node exactly once, before
  adding its watch, so every `IN_OPEN` it sees is someone else's; the PA
  worker uses that fd. It is closed with its watch at a port death and when
  the port goes, because an open fd keeps the old adapter's minor, and the
  re-created adapter would come back as `/dev/cec1` instead of `/dev/cec0`.
- **Consumers the watch missed:** cecd or libcec can open a new node between
  its creation and the holder's watch. `pulse8-cec` sends `SET_CONTROLLED 1`
  or a non-zero `SET_ACK_MASK` only when a consumer configures the adapter
  (logical addresses or monitor-all; the holder's PA ioctl claims nothing),
  so a port whose adapter was configured since its last death counts as
  having a consumer at the next death, and that configuration counts as the
  new node's first open for the barrier. The mark stays until the death:
  the dying adapter unconfigures itself through the pty first.
- **A truthful physical address** (F103): while the daemon's last PA for a
  port is f.f.f.f (its display is gone), a valid PA that another process
  sets on the node is set back to f.f.f.f through the PA worker, with one
  info line. cecd writes the PA itself for an adapter without connector
  info, from DRM's EDID, which is still cached right after an unplug; the
  claim then fails on the dead link, and the daemon's PA on replug, the same
  value, would be no change and start no claim. A valid PA from elsewhere
  while the daemon's is valid is left alone; cecd retries only while the PA
  is valid, so there is no fight. The node watcher polls the kept fd for
  `POLLPRI` alone (state events, not messages), drains `CEC_DQEVENT` to
  `EAGAIN` (the open's initial state first), passes each state change to
  the main thread over the wake socket, and ends when the adapter goes
  (`POLLERR`/`POLLHUP`, `ENODEV`). It can't be the main thread: `cec_poll()`
  takes the adapter's lock, which the CEC core holds while `pulse8-cec`
  waits for the main thread's answers.
- **Transmits:** `pulse8-cec`'s per-byte commands become one frame at
  `TRANSMIT_EOM`, sent to the daemon as `X seq bcast frame`. The daemon's
  result becomes `TRANSMIT_SUCCEEDED`, `TRANSMIT_FAILED_ACK` or
  `TRANSMIT_FAILED_LINE`; a broadcast NACK becomes `TRANSMIT_FAILED_LINE`,
  because `pulse8-cec` drops `FAILED_ACK` for broadcasts. Exactly one result
  per transmit (`pulse8-cec` WARNs on a second); late results are dropped by
  `seq`.
  - A transmit the daemon hasn't answered 1.5 s after `TRANSMIT_EOM` fails
    with `TRANSMIT_FAILED_LINE`, and the daemon gets `K seq` so it never sends
    that frame late. 1.5 s is above one attempt of a 16-byte frame (about
    0.45 s) and below `drivers/media/cec`'s own 2.1 s timeout.
  - A transmit no daemon took yet (none connected, or the port not yet
    re-opened by a restarted daemon) waits up to the same 1.5 s for a daemon
    when one was connected within the last 10 s, and fails at once
    otherwise (D43). A daemon restart is then invisible on the bus.
  - A transmit a daemon took fails with `TRANSMIT_FAILED_LINE` when that
    daemon disconnects: it may already be on the bus, and sending it again
    would be a retry decision (D51, [`AGENTS.md`](../AGENTS.md) rule 8).
  - A new transmit replaces one still in flight; the holder sends `K` for
    the old one.
- **Clients:** one daemon at a time (a second is refused); the daemon picks
  each port's handle. A port a newly connected daemon doesn't re-open within
  10 s is closed; with no daemon connected, ports stay.

### The holder protocol

`daemon/src/holder_proto.rs` is both ends of one `SOCK_STREAM` socket,
`/run/nvidia-dp-cec/holder.sock` (directory 0700, socket 0600, root only).
Protocol 1.0.

- **Framing:** `[len: u16 LE][kind: u8][port: u8][payload]`, `len` = 2 +
  payload length, at most 256. Integers are little-endian. A longer `len`,
  an unknown kind before the hello or a malformed payload is a protocol
  error: the receiver logs it once and drops the connection. After the hello
  an unknown kind is skipped, so a newer minor can add kinds.
- **Hello:** the first message, client → holder, `H [major][minor][role]`;
  role `D` (the daemon), `B` (the resume barrier) or `S` (`status`). The
  holder answers `H` with its own version and its 8-byte build id. A
  different major closes the connection. The hello's leading bytes never
  change across majors. The daemon waits 2 s for the answer in all, one
  deadline across its reads, so a holder that sends a byte at a time can't
  stretch it; no answer is exit 4.

|Direction|Kind|Payload|Meaning|
|---|---|---|---|
|D → H|`O`|key (`PCI/display id`)|Open the port for this display, creating it if new; `port` is the daemon's handle|
|D → H|`C`|–|Close: the display is gone|
|D → H|`R`|frame|A frame received from the bus|
|D → H|`T`|seq, status|Result of transmit `seq`|
|D → H|`P`|PA (2 bytes)|Physical address; `ffff` invalid|
|D → H|`U`|gen|Answer to `D gen`: an RM call returned after the daemon read that `D`|
|H → D|`A`|existing|Port attached; for an existing port `E`, `M` and `N` follow|
|H → D|`F`|errno|Opening the port failed; the registry retries at a later scan|
|H → D|`E`|on|`SET_CONTROLLED` (the driver's `adap_enable`)|
|H → D|`M`|mask (2 bytes)|`SET_ACK_MASK`; the daemon adds the broadcast bit|
|H → D|`X`|seq, bcast, frame|A transmit|
|H → D|`K`|seq|The holder failed that transmit: don't send it|
|H → D|`D`|gen|The port died; `gen` is its new generation|
|H → D|`N`|path|The port's current `/dev/cecN`|
|B → H|`W`|–|Resume barrier: answer when ready|
|H → B|`W`|outcome, waited ms|Barrier answer|
|S → H|`Q`|–|Status query|
|H → S|`Q`|text|One per port, then an empty one|

### Suspend and resume

At a system sleep the freezer ends each reader's `read()`, so `serport`
unregisters the serio port and `pulse8-cec` its adapter: `/dev/cecN` goes.
After thaw the holder closes the port's kept fd and watch, sends `K` for a
transmit in flight and then `D gen` to the daemon, resets the emulated
firmware, and holds the reader before its next `read()` until two gates are
open. Each gate opens at the latest 10 s after the death (with a warning),
and a port closed meanwhile ends its reader instead.

- **The seat gate.** A node registered while seat0 has no active session
  gets no uaccess ACL, and cecd 0.3.0 never retries a node it couldn't open
  (it ignores udev's `change` events). NVIDIA's `nvidia-sleep.sh` switches
  to VT 63 before the freeze and back after the GPU resumed, so seat0 loses
  and regains its active session around the sleep. The holder waits for
  seat0's `ACTIVE=` only if seat0 was active before the freeze: active now,
  or lost its session at most 30 s of `CLOCK_MONOTONIC` before the death.
  Headless, logged out or never active: no wait.
- **The daemon gate.** Where NVIDIA's VT switch doesn't run (Arch's open
  driver with kernel suspend notifiers, where `nvidia-utils` disables
  `nvidia-suspend.service`), the seat gate passes at thaw while the daemon's
  RM calls still wait for nvidia.ko's resume; a node registered then would
  fail cecd's logical-address claim. So the holder also waits for the
  daemon's answer: the daemon, on reading `D gen`, rescans, and once the next
  RM call it makes after reading the `D` has returned (whatever its status),
  sends `U gen`. A `U` for an older generation is ignored. With no daemon
  connected, the gate is open.

With the prototype on the rig, both gates opened about 1.3 s after thaw,
when NVIDIA's resume switched the VT back. The new adapter starts at
f.f.f.f (autonomous mode off, so `pulse8-cec` reads no stored address); on
`IN_CREATE` the holder opens the node and its PA worker applies the last
physical address the daemon sent.

**The resume barrier.** cecd 0.3.0 sends its wake request, on logind's
`PrepareForSleep(false)`, only through the device tasks it has at that
moment. logind sends that signal only after `systemd-suspend.service` (and
the hibernate variants) finished, so the barrier, an `ExecStartPost=-`
drop-in (`packaging/90-nvidia-dp-cec.conf`) running `nvidia-dp-cecd
resume-barrier`, delays it until the re-created nodes are open. The client
connects as role `B`, sends `W`, and exits 0 on the answer, after 2 s, or at
once without a holder. The holder answers:

|Case|Answer|
|---|---|
|No port died since the last barrier|At once|
|seat0 had no active session before the freeze|At once|
|No other process had the old node open before the freeze|At once|
|seat0 not active when `W` arrives, nor 250 ms later (the VT switch back runs in a later unit)|After 250 ms|
|Every port that had a consumer has its new node, opened by another process (`IN_OPEN`)|20 ms after that open|
|A new node nobody opened within 300 ms|After those 300 ms|
|Otherwise|1.5 s after `W`|

"Died" and "opened" include what the holder hasn't seen yet when `W`
arrives:

- **After a suspend:** the holder compares `CLOCK_BOOTTIME` −
  `CLOCK_MONOTONIC` after every `poll()`; when it grew by at least 1 s
  (`sys::RESUME_GAP_MS`), every port live at that moment is due to die, and
  the barrier waits, within its 1.5 s cap, until each of them has died,
  because a reader's wake can reach the main thread after the barrier's `W`.
  Then the rules above apply.
- **Without a suspend seen** (a shorter sleep or a freeze without one): when
  one port died and others are still live, the barrier waits 100 ms
  (`BARRIER_GRACE_MS`) for their deaths before applying the rules.
- **Opened:** an `IN_OPEN` from another process, or the new adapter
  configured by a consumer (`SET_CONTROLLED 1` or a non-zero ack mask, as
  [above](#the-holder)).

The 20 ms cover cecd's step from opening the node to subscribing that
device's task to `PrepareForSleep`. On the rig cecd took about 160 ms from
finding the node to publishing its D-Bus object, but it subscribes before it
publishes, and every wake went out (F99). The holder logs one line per barrier
with the case and the time waited; the client logs it to the sleep
service's journal. cecd 0.4.0 replays the wake for a device created shortly
after the resume, so the barrier then answers at once in the normal case; it
ships until SteamOS's cecd has that replay and takes nodes whose ACL arrives
late (D45). Every cecd workaround and what removes it:
[the tracker's table](planning/implementation-tracker.md#cecd-workarounds).

**The daemon at a suspend.** nvidia.ko takes `nv_system_pm_lock` for read
around every RM ioctl, `/dev/nvidiactl` included, and for write around
suspending and resuming the GPUs, through both its kernel PM notifier
(`NVreg_UseKernelSuspendNotifiers=1`) and `nvidia-suspend.service`. An AUX
call in flight finishes before the GPU suspends; a later one waits, is
interrupted by the freezer and retried after thaw, against a resumed GPU. The
daemon detects the resume itself: `CLOCK_MONOTONIC` stops during suspend,
`CLOCK_BOOTTIME` doesn't. When their difference has grown by at least 1 s
since the last wake (`sys::RESUME_GAP_MS`), it logs
`system resumed (slept N s)`, and the engine rescans, forgets its scan
caches and polls at once. A transmit the daemon took before a detected resume
is dropped, never sent late; the daemon also checks for a `K` after reading
everything the holder sent and again between writing the TX buffer and the
send.

### Restarts and upgrades

- **Daemon stop or crash:** the daemon leaves tunneling idle on a stop; the
  holder keeps every port, so a restarted daemon re-opens the same keys and
  gets `A existing` with the replayed `E`, `M` and `N`. Same node, same
  configuration, nothing in cecd's log.
- **Holder crash:** systemd restarts the holder (`Restart=on-failure`); its
  ports are gone with it, so every `/dev/cecN` is re-created. The daemon's
  `Requires=` stops the daemon, which then exits 0 and would not be restarted
  by its own `Restart=on-failure`; the holder's `Wants=nvidia-dp-cecd.service`
  starts it again with the holder's restart (D52).
- **Upgrades:** an install replaces the one binary and the units, and runs
  `packaging/lib/restart.sh if-changed`. The holder is restarted only when
  its unit changed, or its build id or its protocol major differs from the
  running holder's (D42); otherwise only the daemon restarts, when its unit
  or the binary changed, and `/dev/cecN` stays. Changed units are compared
  against a copy taken before the install (`restart.sh save-units` on
  SteamOS, the scriptlet's `pre_upgrade` on Arch). The build id is
  `daemon/build.rs`'s 64-bit FNV-1a hash of every file `hold` is built from:
  `main.rs` (the dispatch), `holder.rs`, `holder_proto.rs`, `pulse8.rs`,
  `sys.rs`, `host.rs`, `exit.rs`, `shared/host.rs`, the crate's
  `Cargo.toml` and the workspace's (the release profile);
  `nvidia-dp-cecd status` prints the running holder's and the binary's:

  ```
  holder protocol 1.0 build <16 hex digits>
  binary protocol 1.0 build <16 hex digits>
  ```

  `restart.sh` parses exactly these two lines.

### The daemon

`daemon/` is a cargo crate, `nvidia-dp-cecd`: stable Rust (1.82 or newer,
its `rust-version`), edition 2021, no dependencies.

|File|Contents|
|---|---|
|`main.rs`|The command line ([below](#commands)); `#![deny(dead_code)]` over the whole crate, `shared/` included|
|`exit.rs`|`run`'s exit codes ([below](#commands)); included by the host tests too|
|`holder.rs`|The port holder ([above](#the-holder)) and its one-shot clients, `resume-barrier` and `status`|
|`holder_proto.rs`|The holder protocol, both ends ([above](#the-holder-protocol)), and the bounded outbound buffer|
|`pulse8.rs`|The emulated Pulse-Eight firmware: the driver's framing with its escapes, the command answers, transmit collection and results, the sysfs match of a new `cecN` to its pts tag, the PA worker|
|`holder_link.rs`|The daemon's end: `HolderLink` (hello, handles, the inbound queue that lets the daemon look ahead for `K`, the `U gen` answers) and `HolderRegistrar`, the registry's `Registrar` over the holder's ports|
|`run.rs`|The service loop: `poll()` on the holder's socket and the RM event fd, the engine runs, resume detection, the daemon gate's answers, the stop|
|`port.rs`|`DaemonPort`, the engine's `CecPort` over the registry, and what the holder sends: `E`/`M` as the engine's requests (with `run --snoop`, `E` also switches the adapter's snooping), `X` with one attempt, `K`, `D gen`|
|`registry.rs`|`DisplayRegistry`: when to register and unregister each display's port|
|`discover.rs`|Names, the port key, the physical address, the unregister delay and its constants|
|`drm.rs`|The DRM connector of a display through `/sys/class/drm`, for `probe` and the registration log line|
|`nvctl.rs`|`/dev/nvidiactl` and `/dev/nvidiaN`, `IoctlRm` (`NV_ESC_RM_ALLOC`, `NV_ESC_RM_CONTROL`, `NV_ESC_RM_FREE`), the ioctl-only RM ABI, RM events on a file descriptor and which GPU each one is for; the wait for the device nodes; the RM call counter; refuses drivers older than 535|
|`cmd.rs`|`probe` and `test-tx`, over any `RmClient`|
|`sys.rs`|The FFI `std` lacks, the crate's only `extern "C"` block, with layouts checked for glibc and musl: for the daemon `ioctl` with its `EINTR` rule, `poll`, `sigaction`, `geteuid`, `getrusage`, `clock_gettime`; for the holder the pty, `TIOCSETD`, `SPIOCSTYPE`, `poll` over N fds, threads with signals blocked, inotify, `CEC_ADAP_S_PHYS_ADDR` and `sd_notify` (one datagram to `$NOTIFY_SOCKET`, no libsystemd)|
|`host.rs`|Clock, sleep and stderr logging (`error: `, `warning: `, `debug: ` prefixes)|
|`version.rs`|The driver version from `/proc/driver/nvidia/version`|
|`build.rs`|The holder's build id ([Restarts and upgrades](#restarts-and-upgrades))|

**Start-up** (`run`): at boot the daemon can start before the NVIDIA driver
has created `/dev/nvidiactl` and `/dev/nvidiaN`. It retries a missing node
every 250 ms within one 30 s budget for all nodes, with one info line when it
starts waiting. It then sets up the GPUs, and exits 4 if none drives a
display yet. Only then does it connect to the holder, because a connected
daemon has 10 s to re-open the holder's ports before they are closed as
orphans, and the first scan opens them.

**Registration** (`registry.rs`, `discover.rs`): a CEC-capable display gets
its port in the scan that finds it. `pulse8-cec` carries no connector info,
so nothing waits for the DRM connector and nothing registers again when it
appears or the CEC capabilities change. The port key is the GPU's PCI address
and RM's display id (`0000:01:00.0/0x00000200`), stable across daemon
restarts. The DRM connector whose `edid` in `/sys/class/drm/cardN-*` equals
RM's EDID byte for byte, on a card whose `device` link is the GPU, names the
adapter in the log (`NVIDIA DP-1`, D47). The physical address comes from the
EDID's HDMI VSDB and is invalid while the display is missing. A display the
scans have missed for the unregister delay (`run --unregister-delay`, 60 s by
default, D44) loses its port, and with it its `/dev/cecN`.

**DP IRQ events:** each RM OS event carries the handle of the event object
it was posted for, and the daemon allocates one per GPU, so it polls only
the adapters of that GPU; an unknown handle polls every adapter. OS events
carry no display id (F16), so with several CEC displays on one GPU each IRQ
polls all of them.

**RM calls** are counted by kind (AUX, connect state, EDID, other); `run -v`
logs the last minute's when the loop wakes after a minute.

**Stop:** on SIGTERM or SIGINT the daemon leaves every enabled adapter idle
(tunneling off, mask broadcast-only), flushes what it owes the holder and
exits 0; the holder keeps the ports. Once a stop was requested, an RM ioctl
interrupted with `EINTR` is not retried, and every later one fails at once
(`sys::eintr_action`), so the stop never blocks on nvidia.ko's suspend lock.
Without a stop request `EINTR` is retried, which is the freezer's case.

### Commands

All need root.

|Command|Purpose|
|---|---|
|`probe`|The default. List connected DisplayPort displays, whether their adapter supports CEC tunneling, their DRM connector (or why none was found), and the EDID's manufacturer and physical address. Read-only|
|`run [--unregister-delay SECONDS\|never] [--snoop]`|The daemon. `SECONDS`: default 60, 0 at once, 1000 or more (or `never`) never. `--snoop`: the adapter's snooping on whenever it is enabled, so `cec-ctl -M` sees all traffic (debugging)|
|`hold`|The port holder|
|`resume-barrier`|The resume barrier's client; always exits 0|
|`status`|The running holder's and this binary's protocol and build, then one line per port|
|`bench [MS [S]]`|CPU cost of polling the adapter: one 1-byte read of `0x3004` per `MS` milliseconds for `S` seconds. Read-only|
|`test-tx`|Debug: ask the TV for its power status through the first CEC-capable adapter, then restore the adapter's tunneling control and logical-address mask|

`-v` turns on debug logging, `-h` prints usage. `run`'s exit status, which
the unit's `RestartPreventExitStatus=2 3` follows (D53):

|Status|Meaning|Unit|
|---|---|---|
|0|Stopped by SIGTERM or SIGINT, also during start-up|Not restarted|
|1|Failure while running: `poll()` error, `/dev/nvidiactl` `POLLERR`/`POLLHUP`, the holder hung up or broke the protocol, the socket's output over its cap|Restarted, 2 s growing to 60 s|
|2|This system can't be served: not root, bad command line, no NVIDIA driver, a driver older than 535 or with an RM ABI the daemon doesn't know, no NVIDIA GPU|Not restarted|
|3|The holder speaks another protocol major|Not restarted; the installer restarts the holder|
|4|Not ready yet: NVIDIA device nodes still missing after 30 s, no GPU drives a display yet, the holder's socket missing or not answering|Restarted, 2 s growing to 60 s|

`status` exits 4 when no holder answers, 3 after its two version lines when
the majors differ. The other commands: 0 success, 1 failure while running
(`test-tx`: the TV didn't answer), 2 can't start or bad usage. System errors
carry Rust's ` (os error N)` suffix; AUX errors print the `strerror` text.

### The shared engine

`shared/` is one tree of `core`-only Rust that the daemon and the host tests
include as source (`#[path = "../../shared/mod.rs"] mod shared;`):

|File|Contents|
|---|---|
|`dpcd.rs`|The DPCD addresses and bits (names as in `drm_dp.h`) and `writable()`, the rule-1 window|
|`aux.rs`|Chunked AUX (≤16 bytes per transaction) over the `AuxBackend` trait. Per chunk, when the sink replies DEFER or RM returns `NV_ERR_TIMEOUT(_RETRY)`, it retries 16 times, 500 µs apart; a reply TIMEOUT ends the transfer at the third unless the sink replied DEFER first in that chunk; a NACK ends it at once. When RM returns a retry hint with any failing status, it waits the hint, at most 50 ms, up to 3 times per transfer. A failed transfer carries the first and last RM status or reply type, the attempts, the RM hints and the time slept|
|`tunnel.rs`|The tunneling registers: enable, monitor-all, logical-address mask, transmit, receive, the block read of `0x3001`–`0x300F`, re-arm (rewrite the tunneling control `0x3001` and the mask `0x300E` when the adapter reset them), idle (tunneling off, mask broadcast-only), the capability probe, and the transmit results `TX_OK`, `TX_NACK`, `TX_ERROR`|
|`edid.rs`|Physical address and manufacturer from the EDID|
|`pump.rs`|Timing: 20 ms polling only while a transmit is pending or IRQ events are missing, a 1 s safety poll that also checks the tunneling control and mask, a 5 s rescan, a 2 s transmit timeout, the per-GPU IRQ filter and coalescing, the resume reset|
|`scan.rs`|The per-GPU display cache: `0x3000` read first, no AUX to known displays, re-probe on an EDID change and when a dropped display is listed again|
|`attach.rs`|Which of the GPUs RM lists (`NV0000_CTRL_CMD_GPU_GET_ATTACHED_IDS`) to set up, each tried once, and what to log while none has a display|
|`host.rs`|`Clock`, `Host` (logging), `PciAddr`, `PhysAddr`|
|`rm/`|`RmCall`, `RmClient`, the RM ABI (`abi.rs`), `Gpu` (object tree, display discovery, EDID, `GpuAux`, event handles), `Session` (the client and its GPUs)|
|`engine.rs`|`Engine`: one run of scan, pump and adapter I/O; `adapter_request`/`adapter_release` for the CEC side; `Signals`, the inputs from the event loop|

The engine reports raw facts to a `CecPort`: each CEC-capable display it
sees, the end of each scan, received messages and transmit results. It makes
no registration decisions and knows no adapter names, so its log lines name
the GPU and display ([troubleshooting](install.md#troubleshooting)). The
first failed poll of a run logs at debug; a second in a row warns once with
both failures' AUX details. The idle cost is the RM calls: one state check
per second and two calls per 5 s rescan, about 84 calls per minute at about
1 ms of CPU each (F86); the timers stay as they are until the rig
measurements decide otherwise (D50).

Traits exist only where there are two real implementations, the real one
and a test fake:

|Trait|Implementations|
|---|---|
|`RmCall`, `RmClient: RmCall`|`IoctlRm` (`daemon/src/nvctl.rs`), `FakeRm`|
|`AuxBackend`|`GpuAux`, the DPCD fake|
|`Clock`, `Host`|daemon, test|
|`CecPort`|`DaemonPort` (`daemon/src/port.rs`), `FakePort`|
|`Registrar`|`HolderRegistrar` (`daemon/src/holder_link.rs`), `FakeRegistrar`|

Shared code is generic, not `dyn`: the daemon instantiates the engine once.

`shared/` keeps the rules it had while a Rust kernel module compiled it
(D31) until it is folded into the daemon crate, as its own step after this
design is merged (D46). Until then:

- `core` only: no `std`, `alloc` or `kernel::`. Items are `pub(crate)`.
  Modules refer to each other through `super::`, never `crate::`, so they
  compile under any crate root. No file is named after a built-in crate
  (`core.rs`, `alloc.rs`, `std.rs`, `kernel.rs`, `test.rs`).
- Nothing newer than rustc 1.78 (the `rust-version` of `tests/host`): no
  inline `const` blocks, `&raw` or `unsafe extern`.
- The daemon build is the dead-code check: an item the daemon doesn't use
  fails `make`.
- Large types (`Engine` about 15 KiB, `Session` about 3 KiB) are built in
  place with `init_at` into a `Box::new_uninit`, never on the stack.
- No panics in normal paths: slices are bounded and indexes checked with
  `get`. Every `unsafe` has a `// SAFETY:` comment.

### MST

CEC over DisplayPort MST hubs is not supported. The DisplayPort standard
defines no way to carry CEC interrupts through an MST branch
(`drm_dp_cec.c`), and amdgpu, i915 and nouveau register CEC adapters only on
SST connectors. The scan probes only the display ids RM reports in
`GET_SUPPORTED`. Displays behind an MST hub should get other, dynamic ids,
so the scan would read DPCD `0x3000` only on the hub itself; no hub has been
tested.

## Sharing the AUX channel with NVIDIA's DisplayPort library

NVIDIA's DisplayPort library runs link training and IRQ_HPD handling on the
same AUX channel, so the daemon writes only to the CEC tunneling block,
`0x3000`–`0x30FF`, and never to link, power-state or MST registers;
elsewhere it only reads the receiver capabilities (`0x0000`–`0x000E`),
downstream port 0 (`0x0080`) and the sink or branch OUI and ID (`0x0400` or
`0x0500`, 12 bytes). Each AUX transaction is a single
`NV0073_CTRL_CMD_DP_AUXCH_CTRL` call of at most 16 bytes, and nothing is held
between transactions, so the library's own AUX traffic interleaves freely.
It never clears interrupt bits the library consumes: instead of the sink's
`DEVICE_SERVICE_IRQ_VECTOR(_ESI*)` it uses the tunneling block's own
`DP_CEC_TUNNELING_IRQ_FLAGS` (`0x3004`), and it subscribes to RM's
`NV2080_NOTIFIERS_DP_IRQ` and `NV2080_NOTIFIERS_HOTPLUG`, which are
broadcast, rather than using RM controls that consume them. Raw AUX access
is never exposed to other programs: the holder's socket carries CEC frames
only. RM structure layouts come from the headers of each NVIDIA driver
branch they are used with. The hard rules behind this are in
[`AGENTS.md`](../AGENTS.md#hard-rules).

## Layout

|Path|Contents|
|---|---|
|`daemon/`|The `nvidia-dp-cecd` crate, holder and daemon ([above](#the-daemon))|
|`shared/`|The engine and the RM, AUX and tunneling logic of the daemon ([above](#the-shared-engine))|
|`tests/host/`|The host test crate, with every fake|
|`tests/vm/`|The holder's VM test (`make vmtest`) and the before/after test of a CEC core fix (`cec-monitor-all.sh`, kept until the fix is upstream)|
|`packaging/`|The units and the resume barrier, `PKGBUILD` (Arch), `lib/` (install logic shared by Arch and SteamOS), `arch/`, `steamos/` ([packaging](#packaging))|
|`tools/`|`nvaux-probe.py` (read-only RM/AUX check in Python, no build needed)|
|`Cargo.toml`, `Cargo.lock`|Workspace of `daemon` and `tests/host`; `panic = "abort"`; lints `unreachable_pub`, `rust_2018_idioms`, `unsafe_op_in_unsafe_fn`|
|`pixi.toml`, `pixi.lock`|The development environment ([Building](#building))|
|`docs/`|`install.md`, this file, `planning/` (the tracker), `reports/` (designs, reviews and drafts)|

## Building

```bash
pixi run check        # build, host tests, shellcheck, probe help: the everyday checks
make                  # build/nvidia-dp-cecd
make static           # the same, statically linked (musl)
make test             # host tests
make vmtest           # the holder in VMs (tests/vm/README.md)
make clean            # build/ and target/
```

`make` runs `cargo build --release --locked --offline -p nvidia-dp-cecd` and
copies the binary to `build/` (`CARGO` and `CARGO_TARGET_DIR` are honoured).
It needs Rust 1.82 or newer and no network: there are no dependencies.
`make static` builds for `$(uname -m)-unknown-linux-musl`, which links
statically by default; the static binary copies to any distribution as a
single file. SteamOS gets it; Arch's package uses the dynamic one (glibc and
`libgcc_s`).

### The development environment

`pixi.toml` pins the everyday tools from conda-forge: Rust, a C compiler
(the linker), `make`, Python and shellcheck. `pixi run check` runs `make`,
`make test`, the shellcheck lint of the packaging scripts and
`python3 tools/nvaux-probe.py --help`; the single tasks are `build`, `test`,
`lint-shell` and `probe-help`. Binaries pixi builds carry an RPATH into
`.pixi/`, so they are for development only: the Arch package and the SteamOS
build use the system's or Valve's toolchain.

Outside pixi, from the system:

- the musl target for `make static` (Arch: `rust-musl`; rustup:
  `rustup target add "$(uname -m)-unknown-linux-musl"`);
- QEMU and virtme-ng for `make vmtest`
  ([`tests/vm/README.md`](../tests/vm/README.md));
- `makepkg` and `namcap` for the Arch package.

### Running by hand

```bash
sudo modprobe -a serport pulse8-cec
sudo ./build/nvidia-dp-cecd hold &                 # creates /run/nvidia-dp-cec/holder.sock
sudo ./build/nvidia-dp-cecd run
sudo ./build/nvidia-dp-cecd status                 # in another terminal
cec-ctl -d0 --playback                             # claim a logical address
cec-ctl -d0 --to 0 --give-device-power-status      # ask the TV
```

Stopping the holder removes every `/dev/cecN`. On SteamOS, cecd configures
the device itself, following Steam's HDMI-CEC settings.

## Tests

```bash
make test
```

`RUSTFLAGS=-Dwarnings cargo test --workspace --locked --offline`, no GPU and
no root needed. `tests/host/` is the one test crate. It includes `shared/`
and the daemon's files by `#[path]` (`holder.rs`'s state core, `holder_link.rs`
over a socket pair, and the parts of `sys.rs` and `nvctl.rs` that run
unprivileged), and the fakes live only there: `fake.rs` (a DPCD that enforces
rule 1 and the 16-byte limit, and `Host`), `fake_rm.rs` (RM that panics on a
second call within one transaction), `fake_port.rs`, `fake_registrar.rs`.
`build.rs` sets a fixed holder build id. The `test_*.rs` files cover:

- the holder's state core (`test_holder.rs`): the hello, handles and `F`,
  the 1.5 s bound with `K`, the hold while a daemon is expected, a taken
  transmit failed at disconnect, `K` for a replaced transmit, `K` before `D`
  at a death, the kept fd's lifecycle, the seat gate and the daemon gate with
  their generations and races, a close during a gate, orphans, every barrier
  row, the barrier after a suspend (a `W` before the death, deaths split
  around the `W`) and its grace without one, a consumer known by its
  configuration, a valid PA from elsewhere set back only while the daemon's
  is f.f.f.f, the status lines, no deadline at idle;
- the protocol (`test_holder_proto.rs`): every kind both ways, partial reads
  at every byte boundary, bad `len`, unknown kinds, malformed payloads, the
  hello's major across versions, the bounded buffer against writers that
  take 0, 1 or k bytes;
- the emulator (`test_pulse8.rs`): command sequences from rig logs replayed
  byte for byte, framing and escapes, one result per transmit, broadcast
  NACK, late results, the sysfs match of a `cecN` to its pts tag;
- the daemon's end (`test_holder_link.rs`): the hello, its one deadline and
  its exit codes, handles, a `K` before or while a transmit is taken, `U gen`
  only after an RM call returned after the `D`, the output cap;
- the registry (`test_registry.rs`, `test_discover.rs`): registration in the
  scan that finds a display, never again for a connector, names, keys,
  physical addresses, the holder's `F` retried with one log line, the
  unregister delay;
- the AUX layer, the tunneling registers, DPCD, EDID, pump timing, the scan
  cache, GPU attach, RM discovery (`test_rm_gpu.rs`), whole engine runs
  (`test_engine.rs`), the sysfs connector lookup on temporary trees
  (`test_drm.rs`), the RM event and node-wait logic (`test_nvctl.rs`), the
  `EINTR` and resume rules and the holder's unprivileged platform calls (pty,
  `poll`, signal masks, inotify, `sd_notify`; `test_sys.rs`), `probe` and
  `test-tx` against `FakeRm` (`test_cmd.rs`), and driver version parsing.

The root-only calls (`TIOCSETD`, `SPIOCSTYPE`, `CEC_ADAP_S_PHYS_ADDR`),
`CEC_DQEVENT` and the kernel's side have no host test; the VM test covers
them.

```bash
make vmtest
```

`tests/vm/` builds the daemon and boots four kernels with virtme-ng: the
host kernel, a debug kernel (mainline with KASAN, lockdep,
`CONFIG_DEBUG_KOBJECT_RELEASE`), Debian 13's 6.12 and Ubuntu 22.04's 5.15
(the floor). Each runs two suites on the host's userspace:

- the main suite: the real `nvidia-dp-cecd hold` against the kernel's
  `serport` and `pulse8-cec`, with a fake daemon and a fake CEC bus in place
  of the GPU, and `cec-ctl` as the CEC application: node creation and
  physical address, a logical-address claim and round trip, daemon restarts
  on the same node, HPD bounces, freezes (`pm_test=freezer`) with
  re-creation on the same minor (not checked on the debug kernel, whose
  `DEBUG_KOBJECT_RELEASE` frees minors late), the daemon gate and its
  races, the transmit bound, the hold and a taken transmit at disconnect,
  the 64 KiB client cap, `status`, every `resume-barrier` row and the seat
  gate, the inotify events the holder relies on, a PA set from elsewhere
  while the display is gone, no `poll()` spin at a freeze, and libcec's
  `cec-client` across a daemon restart and a freeze;
- the systemd suite (`vng --systemd`), with the units from `packaging/` as
  written: the modules loaded by the holder unit, start order, a real
  `systemctl suspend` with the barrier drop-in, holder crash recovery
  through `Wants=`, the exit codes, and the real daemon without a GPU.

Any kernel warning or new taint fails the run. No root needed; everything
is fetched or built under `~/.cache/vmtest`. Kernels, scenarios and timings:
[`tests/vm/README.md`](../tests/vm/README.md).

Also:

- `python3 tools/nvaux-probe.py --help` must run anywhere.
- `shellcheck -x packaging/lib/*.sh packaging/steamos/*.sh
  packaging/PKGBUILD` and `shellcheck -s bash packaging/arch/*.install`,
  from the repository root (`pixi run lint-shell`).
- In `packaging/`, `makepkg -f` (its `check()` runs `make test`) and
  `namcap` on the result.
- `packaging/steamos/install.sh --dry-run` prints the SteamOS build plan and
  changes nothing.
- On hardware: `cec-ctl`, `cec-compliance` and, on SteamOS, cecd.

## Packaging

The binary, both units and the resume barrier ship together. The install
logic lives in scripts both systems share; pacman hooks and scriptlets call
them on Arch, and `packaging/steamos/install.sh` calls them on SteamOS.
Nothing is built per kernel.

**The units** (`packaging/`, `@DAEMON@` filled in at install):

- `nvidia-dp-cec-holder.service`: `Type=notify` (`READY=1` once the socket
  is bound and the watches set, so the daemon's `After=` means the socket
  exists); `ExecStartPre=+modprobe -a serport pulse8-cec` (`+` runs it
  outside the sandbox; no path, so systemd finds `modprobe` in `/usr/bin` or
  `/usr/sbin`; D41); `Restart=on-failure`, `RestartSec=1`;
  `RuntimeDirectory=nvidia-dp-cec` (0700); `Wants=` and `Before=` the
  daemon; `Wants=` and `After=` `modprobe@cec.service`, because systemd
  resolves `DeviceAllow=char-cec` from `/proc/devices` when the unit
  starts, before `ExecStartPre=` (F95). Confined to `CAP_SYS_ADMIN` (for
  `TIOCSETD`), `DevicePolicy=closed` with only `/dev/ptmx`, `char-pts` and
  `char-cec`, `AF_UNIX` only, `PrivateNetwork=yes`, `ProtectSystem=strict`,
  `ProtectKernelModules=yes` and a `@system-service` syscall filter.
- `nvidia-dp-cecd.service`: `Requires=` and `After=` the holder;
  `Restart=on-failure` with `RestartSec=2`, `RestartSteps=5`,
  `RestartMaxDelaySec=60` (systemd 254) and `RestartPreventExitStatus=2 3`.
  Confined to `CAP_SYS_ADMIN` (RM's privileged controls),
  `DevicePolicy=closed` with only `char-nvidia` and
  `char-nvidia-frontend`, `AF_UNIX` only (the holder's socket), the same
  sandbox otherwise.
- Both `WantedBy=multi-user.target`, enabled by the installers (D49).
- `90-nvidia-dp-cec.conf`: the resume barrier, `ExecStartPost=-@DAEMON@
  resume-barrier`, installed in the `.service.d` directory of
  `systemd-suspend`, `systemd-hibernate`, `systemd-hybrid-sleep` and
  `systemd-suspend-then-hibernate.service` (D45).
- `nvidia-dp-cec-volume@.service` and `90-nvidia-dp-cec-volume.conf`: the
  [TV volume](install.md#tv-volume) drop-in and its template.

**`packaging/lib/`** (installed to `@LIBDIR@`: `/usr/lib/nvidia-dp-cec` on
Arch, `/home/.nvidia-dp-cec/lib` on SteamOS):

|Script|Contents|
|---|---|
|`common.sh`|Names, output and dry run, privileged file operations, session users, `user_systemctl`, the kernel check (`modinfo -n serport pulse8-cec`), stopping and starting cecd and cec-audio-control, restarting WirePlumber|
|`restart.sh`|`save-units`, `if-changed`, `unload-module`, `start-cecd`, with `--dry-run`: the one owner of every holder, daemon and module restart after an install. `save-units` copies the installed units and drop-ins to `/run/nvidia-dp-cec-units` before the files are replaced (on Arch the scriptlet's `pre_upgrade` does the same). `if-changed` compares against that copy and runs `daemon-reload` if systemd has not yet; it restarts the holder when its unit changed, or when its binary was replaced and its build id or protocol major differs from the running holder's (or `status` gives no answer); else the daemon when its unit changed or its binary was replaced; and the running volume instances when their template changed. `unload-module` is the kernel-module install's part of the migration: it stops `nvidia-dp-cecd`, cecd and cec-audio-control and unloads the module `nvidia_dp_cec`; `if-changed` then starts the new units, the volume instances and cecd, and lists the new `/dev/cecN`|
|`volume.sh`|`start USER`, `stop`, `disable-all`: the WirePlumber drop-in's lifecycle|

|What|Arch (`packaging/PKGBUILD`)|SteamOS (`packaging/steamos/install.sh`)|
|---|---|---|
|Build|`makepkg`: `git archive HEAD`, `make` (dynamic), `check()` runs `make test`|`steamos/build.sh` in a throwaway chroot: `make static`|
|Kernel check|The scriptlet warns|`install.sh` stops|
|Binary|`/usr/bin/nvidia-dp-cecd`|`/home/.nvidia-dp-cec/bin/nvidia-dp-cecd` (static)|
|Units|`/usr/lib/systemd/system/`, enabled and started by `arch/nvidia-dp-cec.install`|`/etc/systemd/system/`, enabled, with `ProtectHome=tmpfs` and `BindReadOnlyPaths=/home/.nvidia-dp-cec`|
|Resume barrier|`/usr/lib/systemd/system/<sleep service>.d/`|`/etc/systemd/system/<sleep service>.d/` (kept across updates with the rest of `*.service.d`, F50)|
|Volume|`/usr/lib/systemd/system/`, `/usr/share/nvidia-dp-cec/`|`/etc/systemd/system/`, `/home/.nvidia-dp-cec/share/`|
|Replacing the files|pacman (`pre_upgrade` first keeps a copy of the installed units)|`install.sh`: `restart.sh save-units`, then each file copied to `NAME.new` and renamed over `NAME` (never missing); what an older layout had in `bin`, `lib` and `share` is deleted|
|After an install|`arch/95-nvidia-dp-cec-restart.hook` → `restart.sh if-changed`|`install.sh` → `restart.sh if-changed`|
|Migration from the kernel module|`post_upgrade` from a version before `r172` (the kernel-module package) enables the units, loaded module or not, and starts them when the module is not loaded; the hook unloads a loaded one and starts them. Later upgrades never re-enable disabled units|`install.sh`: `restart.sh unload-module`, then deletes `nvidia-dp-cec-load.service` and `/home/.nvidia-dp-cec/modules`|
|Removal|`arch/nvidia-dp-cec.install` `pre_remove` → `volume.sh disable-all`, stop and disable both units|`install.sh --uninstall`|

`steamos/build.sh`, run as root by `install.sh`: SteamOS's `/usr/bin/gcc`
has no `cc1`, so it mounts a tmpfs (8 GB cap), an overlay of `/` on it
(`lowerdir=/`, upper and work on the tmpfs, so nothing of it reaches the
disk) with `/proc`, `/sys` and `/dev`, copies in the running `resolv.conf`,
`pacman.conf` and mirrorlist, and installs `gcc`, `make`, `rust` and
`rust-musl` from Valve's repositories (D48). It builds a copy of the source
with `make static`, copies out the daemon, and undoes every mount on exit,
failure and Ctrl-C included; the tmpfs takes the chroot with it. One build
runs at a time (`flock` on `/run/nvidia-dp-cec-build.lock`). No `make test`
there; the Arch package's `check()` runs it.

`steamos/install.sh` is the one owner of the SteamOS file layout (`stage()`),
the PKGBUILD's `package()` that of Arch; both fill in `@LAYOUT@`,
`@LIBDIR@`, `@SHAREDIR@` and `@DAEMON@` in the shared scripts. Downloaded on
its own, `install.sh` fetches the GitHub tarball of `--ref` and runs that
tree's installer, so every ref takes one code path; run from a checkout, it
builds the checkout.

The Arch package is not on the AUR, so there is no `.SRCINFO`; its version
follows `HEAD`.

## Further reading

- [`planning/implementation-tracker.md`](planning/implementation-tracker.md):
  findings (F*), decisions (D*), milestones and open items, with evidence.
- [`reports/serio-cec-design.md`](reports/serio-cec-design.md): the design of
  the port holder and the dongle emulation (D39–D53), with the evidence for
  every timing above.
- [`reports/cecd-issue-eacces-no-retry.md`](reports/cecd-issue-eacces-no-retry.md),
  [`reports/cecd-issue-phys-addr-ambiguous.md`](reports/cecd-issue-phys-addr-ambiguous.md),
  [`reports/cecd-issue-la-lost-at-suspend.md`](reports/cecd-issue-la-lost-at-suspend.md):
  the pending cecd issues behind the seat gate, the barrier and the README's
  limits.
- [`reports/userspace-only-option.md`](reports/userspace-only-option.md): the
  design of the C module and the daemon (D27–D35), the previous shape.
- [`reports/draft-cec-monitor-all-bug.md`](reports/draft-cec-monitor-all-bug.md):
  a kernel CEC core bug in monitor-all for drivers with
  `adap_monitor_all_enable`, and its fix.
- [`reports/oo-design-76859d7.md`](reports/oo-design-76859d7.md): the design
  of the shared engine (D23).
- [`reports/review-75bd5f9.md`](reports/review-75bd5f9.md): the review whose
  follow-ups the tracker lists.
- [`AGENTS.md`](../AGENTS.md): the rules for AI agents, including the hard
  rules.
