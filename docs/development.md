# Development

For contributors. What users do is in [`install.md`](install.md); what is
built and verified is in the README's
[Status](../README.md#status).

One Rust binary, `nvidia-dp-cecd`, runs as two processes. The port holder
plays a Pulse-Eight USB CEC dongle on a pseudo-terminal, so the kernel's
`serport` and `pulse8-cec` register a `/dev/cecN` for it; it never touches
the GPU. The daemon finds the DisplayPort displays whose adapter tunnels
CEC and carries each one's CEC messages between the holder and the adapter,
over the DP AUX channel through RM's `NV0073_CTRL_CMD_DP_AUXCH_CTRL` on
`/dev/nvidiactl`. The details are in [Architecture](#architecture).

## Contents

- [Layout](#layout)
- [Building](#building): [release and package
  builds](#release-and-package-builds), [running by hand](#running-by-hand)
- [Tests](#tests)
- [Architecture](#architecture): [the gap](#the-gap), [the two
  processes](#the-two-processes), [why this shape](#why-this-shape), [the
  holder](#the-holder), [the holder protocol](#the-holder-protocol),
  [suspend and resume](#suspend-and-resume), [restarts and
  upgrades](#restarts-and-upgrades), [the daemon](#the-daemon),
  [commands](#commands), [the engine](#the-engine), [MST](#mst)
- [Sharing the AUX channel with NVIDIA's DisplayPort
  library](#sharing-the-aux-channel-with-nvidias-displayport-library)
- [Packaging](#packaging): [the patched cecd](#the-patched-cecd),
  [releases](#releases)
- [Contributing](#contributing)
- [Further reading](#further-reading)

## Layout

|Path|Contents|
|---|---|
|`daemon/`|The `nvidia-dp-cecd` crate, holder and daemon ([The daemon](#the-daemon))|
|`tests/host/`|The host test crate, with every fake|
|`tests/vm/`|The holder's VM test (`pixi run vmtest`)|
|`packaging/`|The units and the resume barrier, `install.sh` (the installer of every system but the Arch package), `PKGBUILD` (Arch), `lib/` (install logic shared by both), `arch/`, `steamos/` (SteamOS's source build), `cecd/` (SteamOS's patched cecd) ([packaging](#packaging))|
|`.github/workflows/`|`ci.yml` (the checks on code pushes) and `release.yml` (releases) ([Releases](#releases))|
|`tools/`|`nvaux-probe.py` (read-only RM/AUX check in Python, no build needed)|
|`Cargo.toml`, `Cargo.lock`|Workspace of `daemon` and `tests/host`; `panic = "abort"`; lints `unreachable_pub`, `rust_2018_idioms`, `unsafe_op_in_unsafe_fn`|
|`pixi.toml`, `pixi.lock`|The development environment ([Building](#building))|
|`docs/`|`install.md`, `adapters.md` and this file|

## Building

Development runs through [pixi](https://pixi.sh), which pins Rust, a C
compiler (the linker), `make`, Python and shellcheck from conda-forge
(`pixi.toml`, `pixi.lock`). Nothing else is needed for the everyday work:

```bash
pixi run check        # the everyday checks: build, test, lint-rust, lint-shell, probe-help
pixi run build        # build/nvidia-dp-cecd
pixi run test         # every host test, warnings as errors
pixi run lint-rust    # cargo clippy on every target, warnings as errors
pixi run lint-shell   # shellcheck of the packaging scripts
pixi run vmtest       # the holder in VMs, all four kernels (tests/vm/README.md)
pixi run vmtest debian-6.12   # one kernel
pixi run clean        # build/ and target/
```

The tasks call the `Makefile`, which the release and package builds use
without pixi: `make` runs `cargo build --release --locked --offline -p
nvidia-dp-cecd` and copies the binary to `build/` (`CARGO` and
`CARGO_TARGET_DIR` are honoured); it needs Rust 1.81 or newer and no
network, since there are no dependencies. A binary pixi builds carries an
RPATH into `.pixi/`, so it is for development only.

### Release and package builds

These run outside pixi, with a system or rustup toolchain:

```bash
make static           # build/nvidia-dp-cecd, statically linked (musl)
make dist             # the release tarball and its .sha256 in dist/ (Releases)
```

`make static` builds for `$(uname -m)-unknown-linux-musl`, which links
statically; the binary copies to any distribution as a single file.
conda-forge's Rust has no musl target (its `rust-std-*` packages cover
Linux gnu, Android, Apple, Windows, wasm and thumb), so this needs Rust's
musl target from the system: Arch's `rust-musl`, or
`rustup target add "$(uname -m)-unknown-linux-musl"`. The release workflow
uses rustup's Rust at the version `pixi.lock` pins ([Releases](#releases)).
The Arch package (`makepkg` and `namcap`) builds with Arch's own Rust and
the SteamOS source build with Valve's ([Packaging](#packaging)).

The VM test also needs, outside pixi: `/dev/kvm`, `curl`, `bsdtar` and
`cec-ctl` on the host; it fetches QEMU and virtme-ng itself
([`tests/vm/README.md`](../tests/vm/README.md)).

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
pixi run test
```

`make test`: `RUSTFLAGS=-Dwarnings cargo test --workspace --locked
--offline`, no GPU and no root needed. `tests/host/` is the one test crate.
It includes the daemon's files by `#[path]` (`holder.rs`'s state core,
`holder_link.rs` over a socket pair, and the parts of `sys.rs` and
`nvctl.rs` that run unprivileged), and the fakes live only there: `fake.rs`
(a DPCD that refuses writes outside `0x3000`–`0x30FF` and transfers over 16
bytes, and `Host`), `fake_rm.rs` (RM that panics on a second call within one
transaction), `fake_holder.rs` (the holder's end of a socket pair whose
other end is a real `HolderLink`), `fake_drm.rs` (a temporary
`/sys/class/drm` tree). `build.rs` sets a fixed holder build id.

|File|Covers|
|---|---|
|`test_holder.rs`|The holder's state core: hello, handles, the transmit bound and `K`, the kept fd, the seat and daemon gates, every barrier row, consumers, the PA set back, `status` lines|
|`test_holder_proto.rs`|The holder protocol: every kind both ways, partial reads, malformed input, the hello across majors, the bounded buffer|
|`test_pulse8.rs`|The emulated firmware: a rig capture's command sequences replayed byte for byte, framing and escapes, transmit results, the sysfs match of a `cecN` to its pts tag|
|`test_holder_link.rs`|The daemon's end of the holder protocol: the hello with its deadline and exit codes, handles, `K` checks, `U gen`, the output cap|
|`test_registry.rs`|The adapter table over a fake holder: when ports are registered and unregistered, and what the holder is sent|
|`test_discover.rs`|Adapter names, port keys, physical addresses, the unregister delay|
|`test_engine.rs`|Whole engine runs over `FakeRm` and the adapter table: what each scan registers and reads, and what reaches the holder|
|`test_aux.rs`|AUX chunking, partial replies, DEFER and timeout retries, the write window|
|`test_tunnel.rs`|The tunneling registers: control, mask, transmit, receive, transmit results, the capability probe|
|`test_dpcd.rs`|The DPCD register map against `drm_dp.h`|
|`test_edid.rs`|The physical address from the EDID|
|`test_pump.rs`|The pump's timing rules|
|`test_scan.rs`|The per-GPU display cache|
|`test_rm_gpu.rs`|GPU set-up, display discovery and event handles over `FakeRm`|
|`test_nvctl.rs`|The RM event drain and the wait for the NVIDIA device nodes|
|`test_drm.rs`|The sysfs DRM connector lookup over temporary trees|
|`test_sys.rs`|The `EINTR` rule, resume detection and the holder's unprivileged platform calls (pty, `poll`, signal masks, inotify, `sd_notify`)|
|`test_cmd.rs`|`probe` and `test-tx` against `FakeRm`|
|`test_version.rs`|The driver version from `/proc/driver/nvidia/version`|

The root-only calls (`TIOCSETD`, `SPIOCSTYPE`, `CEC_ADAP_S_PHYS_ADDR`),
`CEC_DQEVENT` and the kernel's side have no host test; the VM test covers
them.

```bash
pixi run vmtest
```

`tests/vm/run.sh` boots four kernels with virtme-ng, after `pixi run
build`: the host kernel, a debug kernel (mainline with KASAN, lockdep,
`CONFIG_DEBUG_KOBJECT_RELEASE`), Debian 13's 6.12 and Ubuntu 22.04's 5.15
(the floor). Each runs two suites on the host's userspace:

- the main suite: the real `nvidia-dp-cecd hold` against the kernel's
  `serport` and `pulse8-cec`, with a fake daemon and a fake CEC bus in place
  of the GPU, and `cec-ctl` and libcec's `cec-client` as CEC applications;
- the systemd suite (`vng --systemd`): the units from `packaging/` as
  written, a real `systemctl suspend` with the barrier drop-in, and the real
  daemon without a GPU.

Any kernel warning or new taint fails the run. No root needed; everything
is fetched or built under `~/.cache/vmtest`. Kernels, scenarios and timings:
[`tests/vm/README.md`](../tests/vm/README.md).

Also:

- `python3 tools/nvaux-probe.py --help` must run anywhere (`pixi run
  probe-help`).
- `pixi run lint-shell`: `shellcheck -x packaging/install.sh
  packaging/lib/*.sh packaging/steamos/*.sh packaging/PKGBUILD` and
  `shellcheck -s bash packaging/arch/*.install`.
- In `packaging/`, `makepkg -f` (its `check()` runs `make test`) and
  `namcap` on the result.
- `packaging/install.sh --dry-run` prints the build plan, the files and
  every step for this system's layout and changes nothing;
  `NVDPCEC_LAYOUT=steamos` (or `local`) shows the other layout, in a dry run
  only. For the release path: `make dist`, then a copy of `install.sh`
  outside the tree, `bash /tmp/install.sh --dry-run --archive
  dist/nvidia-dp-cec-x86_64.tar.gz`.
- CI (`.github/workflows/ci.yml`) runs `pixi run check` and `make static`
  on pushes to `main` and pull requests that change more than docs.
- On hardware: `cec-ctl`, `cec-compliance` and, on SteamOS, cecd.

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

One exception: negativo17's `nvidia-kmod` (Bazzite's NVIDIA driver, and
Fedora's with negativo17's repository) carries a patch, "add CEC support via
DP to HDMI dongles", that
gives `nvidia-drm` a `drm_dp_aux` and forwards the adapter's CEC IRQ to
`drm_dp_cec_irq()`. There the kernel registers its own `/dev/cecN` per
adapter, with the GPU as its parent, and drives the same tunneling registers
as the daemon: both would read and clear `DP_CEC_TUNNELING_IRQ_FLAGS`, read the
RX buffer and write the TX buffer and `DP_CEC_TUNNELING_CONTROL`. A field
report on Bazzite showed each driver completing the other's transmits and
receiving the other's replies. So the daemon's scan first looks in
`/sys/bus/cec/devices` for an adapter whose parent device is the GPU
(`drm::driver_cec_adapter`; the holder's adapters sit under `serioN`); once
one appears, `Registry::left_to_driver`
closes the GPU's ports without an AUX write and the scan skips that GPU, with
no RM call, until the daemon exits. It stays left after the driver's adapter
goes with its display, since the driver registers it again when the display
returns. Once every GPU is left (`Engine::all_left_to_driver`), the daemon
logs why, tells the holder to stop (`S`) and exits with 0. The holder, with
no port left, exits with 0 too, and `Restart=on-failure` restarts neither;
both start again at the next boot. `probe` names the adapter, and `test-tx`
and `bench` skip the GPU.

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
daemon: engine, adapter table
        │ NV0073_CTRL_CMD_DP_AUXCH_CTRL, one RM call per AUX transaction
adapter firmware ── HDMI CEC line ── TV
```

Who does the CEC protocol:

- `drivers/media/cec` claims logical addresses, answers core messages such
  as `<Give Physical Address>`, retries a transmit that wasn't acknowledged,
  and provides `/dev/cecN`. `pulse8-cec` passes it no attempt count, so the
  daemon puts each transmit on the bus once and `drivers/media/cec` retries
  in software: a message nobody acknowledges goes on the bus up to 4 times,
  each a round trip through the holder and the daemon.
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

The project went through three shapes before this one:

- A C kernel module and a C helper worked, but the C helper and the later
  Rust module duplicated the AUX, tunneling and scan logic.
- A Rust kernel module that called RM itself through `nvidia_get_rm_ops()`
  worked on the test rig, but needed Linux 6.17 with Rust support, the
  exact rustc that built the kernel and the kernel's Rust metadata; it had to
  allowlist NVIDIA branches, because nothing checks the layout of the
  in-kernel RM ops table; and a panic in it was a kernel bug.
- A small C module that only registered `/dev/cecN` (one C file, built with
  DKMS on Arch and in a chroot on SteamOS), with this daemon doing all RM
  access. It worked on the rig, but every install still built a kernel
  module per kernel, which meant kernel headers, Secure Boot signing and a
  rebuild after every SteamOS update. The module (`kmod/`, `include/uapi/`)
  was then deleted; it is in git history.
- The dongle emulation removes the kernel build. A prototype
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
reader deaths, new nodes, node states and seat0's state, plus an I/O shell
that runs the `poll()` loop and owns the threads and fds. The host tests
drive `Core` directly.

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
  matched to its port through the serio tag in sysfs) and on
  `/run/systemd/seats` (logind renames `seat0.XXXXXX` to `seat0`). There
  is no timer at idle; `pulse8-cec` pings every 15 s, which the main thread
  answers.
- **The kept fd:** the holder opens each new node exactly once; the PA
  worker and the node watcher use that fd. It is closed at a port death and
  when the port goes, because an open fd keeps the old adapter's minor, and
  the re-created adapter would come back as `/dev/cec1` instead of
  `/dev/cec0`.
- **Consumers, from `pulse8-cec` alone:** a consumer is a process
  that configured the adapter. `pulse8-cec` sends `SET_CONTROLLED 1` or a
  non-zero `SET_ACK_MASK` only then (logical addresses or monitor-all; the
  holder's PA ioctl claims nothing), so a port whose adapter was configured
  since its last death is `claimed` in `status`, has a consumer at its next
  death, and the new adapter's configuration is what the barrier waits for.
  A process that only opens the node (`cec-ctl -d0`, a reader) doesn't
  count. The mark stays until the death: the dying adapter unconfigures
  itself through the pty first.
- **A truthful physical address:** while the daemon's last PA for a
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
  - A transmit the daemon hasn't answered 1.0 s after `TRANSMIT_EOM` fails
    with `TRANSMIT_FAILED_LINE`, and the daemon gets `K seq` so it never sends
    that frame late; `drivers/media/cec` then retries it. 1.0 s is above one
    attempt of a 16-byte frame (about 0.45 s) and the longest successful
    transmit measured at a TV power-on (600 ms), and below
    `drivers/media/cec`'s own 2.1 s timeout, after which it drops the message
    instead of retrying. The bound matters at a TV power-on or an HDMI
    replug: the CH7218 can lose a transmit started during the bus's power-on
    burst and report no result for it (`DP_CEC_TX_MESSAGE_SEND` stays set,
    no flag in `DP_CEC_TUNNELING_IRQ_FLAGS`), so that one message reaches the
    bus about 1.1 s late, through the retry.
  - A transmit no daemon took yet (none connected, or the port not yet
    re-opened by a restarted daemon) waits up to the same 1.0 s for a daemon
    when one was connected within the last 10 s, and fails at once
    otherwise. A daemon restart is then invisible on the bus.
  - A transmit a daemon took fails with `TRANSMIT_FAILED_LINE` when that
    daemon disconnects: it may already be on the bus, and sending it again
    would be a retry decision, which is `drivers/media/cec`'s
    ([`AGENTS.md`](../AGENTS.md#hard-rules), hard rule 8).
  - A new transmit replaces one still in flight; the holder sends `K` for
    the old one.
- **Clients:** one daemon at a time (a second is refused); the daemon picks
  each port's handle. A port a newly connected daemon doesn't re-open within
  10 s is closed; with no daemon connected, ports stay.

### The holder protocol

`daemon/src/holder_proto.rs` is both ends of one `SOCK_STREAM` socket,
`/run/nvidia-dp-cec/holder.sock` (directory 0700, socket 0600, root only).
Protocol 1.1: 1.0 plus `S`, which a 1.0 holder skips.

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
|D → H|`S`|–|Stop: the daemon has nothing to do on this system and exits; the holder exits too|
|H → D|`A`|existing|Port attached; for an existing port `E`, `M` and `N` follow|
|H → D|`F`|errno|Opening the port failed; the daemon retries at a later scan|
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
After thaw the holder closes the port's kept fd, sends `K` for a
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

On the SteamOS test rig, both gates open about 1.3 s after thaw,
when NVIDIA's resume switches the VT back. The new adapter starts at
f.f.f.f (autonomous mode off, so `pulse8-cec` reads no stored address); on
`IN_CREATE` the holder opens the node and its PA worker applies the last
physical address the daemon sent.

**The resume barrier.** cecd 0.3.0 sends its wake request, on logind's
`PrepareForSleep(false)`, only through the device tasks it has at that
moment. logind sends that signal only after `systemd-suspend.service` (and
the hibernate variants) finished, so the barrier, an `ExecStartPost=-`
drop-in (`packaging/90-nvidia-dp-cec.conf`) running `nvidia-dp-cecd
resume-barrier`, delays it until the re-created nodes are configured. The client
waits only for cecd older than 0.4.0: it answers at once when no process
named `cecd` runs (`/proc/*/comm`), since with nobody to configure a
re-created node the barrier would only delay the resume, and a Shut Down
right after it, by up to its cap. It also answers at once when the installed
`cecd` package (`local/cecd-VERSION-REL` in the pacman database of
`/etc/pacman.conf`'s `DBPath`, `/usr/lib/holo/pacmandb/` on SteamOS) is 0.4.0
or newer, which replays the wake itself. It reads that version and never runs
`cecd`: the barrier runs as root, and any user can start a process named
`cecd`. A cecd whose version can't be read is waited for. Otherwise the
client connects as role `B`, sends `W`, and exits 0 on the answer, after 2 s,
or at once without a holder. The holder answers:

|Case|Answer|
|---|---|
|No port died since the last barrier|At once|
|seat0 had no active session before the freeze|At once|
|No consumer had configured the old adapter before the freeze|At once|
|seat0 not active when `W` arrives, nor 250 ms later (the VT switch back runs in a later unit)|After 250 ms|
|Every port that had a consumer has its new adapter configured by a consumer|At that configuration|
|A new node no consumer configured within 300 ms|After those 300 ms|
|Otherwise|1.5 s after `W`|

"Died" includes a death still on its way: `W` comes from the sleep
services' `ExecStartPost=`, after `systemd-sleep` returned, so a thawed
reader's wake reaches the holder within milliseconds. While a port is still
live (no death since the last barrier, no gate), the barrier waits up to
100 ms after `W` (`BARRIER_GRACE_MS`) for its death, then applies the rules
above; a barrier with nothing that died answers after those 100 ms.

cecd subscribes the device's task to `PrepareForSleep` before it configures
the device (`cecd/src/dbus.rs:458`, then `configure_dev` in
`cecd/src/device.rs:107-111`), so a configured node is one its wake
reaches; on the rig `SET_CONTROLLED 1` reached the holder 1.2 ms after cecd
found the node. The holder logs one line per barrier
with the case and the time waited; the client logs it to the sleep
service's journal. cecd 0.4.0 replays the wake for a device created shortly
after the resume (holo/linux-cec `775266b`), so the client stops waiting once
SteamOS ships it. The cecd problems users see are in the README's
[Limits](../README.md#limits).

**cecd's logical address at suspend entry.** cecd 0.3.0 treats a DRM
connector property uevent (nvidia-drm changes "Content Protection" at every
suspend entry) as a hotplug of its connector, and clears and claims its
logical address again. That claim can fail: nvidia.ko suspends the GPU from
its suspend notifier before user space is frozen, so the claim's poll gets
no answer through the AUX channel and `drivers/media/cec` fails it after its
2.1 s transmit timeout, leaving the adapter unconfigured; cecd never retries
a failed claim. The re-created node is what makes this harmless: cecd
configures the new `/dev/cecN` at resume and claims again.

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
  starts it again with the holder's restart.
- **Upgrades:** an install replaces the one binary and the units, and runs
  `packaging/lib/restart.sh if-changed`. The holder is restarted only when
  its unit changed, or its build id or its protocol major differs from the
  running holder's; otherwise only the daemon restarts, when its unit
  or the binary changed, and `/dev/cecN` stays. Changed units are compared
  against a copy taken before the install (`restart.sh save-units` in
  `install.sh`, the scriptlet's `pre_upgrade` on Arch). The build id is
  `daemon/build.rs`'s 64-bit FNV-1a hash of every file `hold` is built from:
  `main.rs` (the dispatch), `holder.rs`, `holder_proto.rs`, `pulse8.rs`,
  `sys.rs`, `host.rs`, `exit.rs`, the crate's
  `Cargo.toml` and the workspace's (the release profile);
  `nvidia-dp-cecd status` prints the running holder's and the binary's:

  ```
  holder protocol 1.1 build <16 hex digits>
  binary protocol 1.1 build <16 hex digits>
  ```

  `restart.sh` parses exactly these two lines.

### The daemon

`daemon/` is a cargo crate, `nvidia-dp-cecd`: stable Rust (1.81 or newer,
the workspace's `rust-version`), edition 2021, no dependencies. The holder,
the daemon and the engine ([below](#the-engine)) are one binary crate; the
host tests include its files by `#[path]`.

|File|Contents|
|---|---|
|`main.rs`|The command line ([below](#commands)); `#![deny(dead_code)]` over the whole crate|
|`exit.rs`|`run`'s exit codes ([below](#commands)); included by the host tests too|
|`holder.rs`|The port holder ([above](#the-holder)) and its one-shot clients, `resume-barrier` and `status`|
|`holder_proto.rs`|The holder protocol, both ends ([above](#the-holder-protocol)), and the bounded outbound buffer|
|`pulse8.rs`|The emulated Pulse-Eight firmware: the driver's framing with its escapes, the command answers, transmit collection and results, the sysfs match of a new `cecN` to its pts tag, the PA worker|
|`holder_link.rs`|The daemon's end: `HolderLink` (hello, handles, the inbound queue that lets the daemon look ahead for `K`, the `U gen` answers)|
|`run.rs`|The service loop: `poll()` on the holder's socket and the RM event fd, the engine runs, resume detection, the daemon gate's answers, the stop|
|`registry.rs`|The adapter table, `Registry`: one `Adapter` per CEC-capable display, keyed by GPU and RM display id, with its probe, its holder handle, name and physical address, its unregister delay and its tunneling state, next to the `HolderLink`. When to register and unregister each display's port, and what the holder sends: `A`/`F`, `E`/`M` as the engine's requests (with `run --snoop`, `E` also switches the adapter's snooping), `X` with one attempt, `K`, `D gen`|
|`discover.rs`|Names, the port key, the physical address, the unregister delay and its constants|
|`drm.rs`|The DRM connector of a display through `/sys/class/drm`, for `probe` and the registration log line; a CEC adapter the NVIDIA driver registered itself on a GPU, through `/sys/bus/cec/devices` ([The gap](#the-gap))|
|`nvctl.rs`|`/dev/nvidiactl` and `/dev/nvidiaN`, `IoctlRm` (`NV_ESC_RM_ALLOC`, `NV_ESC_RM_CONTROL`, `NV_ESC_RM_FREE`), the ioctl-only RM ABI, RM events on a file descriptor and which GPU each one is for; the wait for the device nodes; the RM call counter; refuses drivers older than 535|
|`cmd.rs`|`probe` and `test-tx`, over any `RmClient`|
|`sys.rs`|The FFI `std` lacks, the crate's only `extern "C"` block, with layouts checked for glibc and musl: for the daemon `ioctl` with its `EINTR` rule, `poll`, `sigaction`, `geteuid`, `getrusage`, `clock_gettime`; for the holder the pty, `TIOCSETD`, `SPIOCSTYPE`, `poll` over N fds, threads with signals blocked, inotify, `CEC_ADAP_S_PHYS_ADDR` and `sd_notify` (one datagram to `$NOTIFY_SOCKET`, no libsystemd)|
|`host.rs`|`Clock`, `Host`, stderr logging (`error: `, `warning: `, `debug: ` prefixes), `PciAddr`, `PhysAddr`|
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
RM's EDID, on a card whose `device` link is the GPU, names the adapter in the
log (`NVIDIA DP-1`). `nvidia-drm` can show fewer EDID blocks than RM caches
(256 bytes against 512 for an LG C2), so a connector matches when the shorter
EDID is whole 128-byte blocks at the start of the longer. The physical address comes from the
EDID's HDMI VSDB and is invalid while the display is missing. A display the
scans have missed for the unregister delay (`run --unregister-delay`, 60 s by
default) loses its port, and with it its `/dev/cecN`.

**DP IRQ events:** each RM OS event carries the handle of the event object
it was posted for, and the daemon allocates one per GPU, so it polls only
the adapters of that GPU; an unknown handle polls every adapter. OS events
carry no display id, so with several CEC displays on one GPU each IRQ
polls all of them.

**Hotplug events:** RM's hotplug notification runs the engine at once: it
rescans every GPU with the caches forgotten (every EDID read, every display
probed again), and polls and checks every enabled adapter, because an
adapter that lost its tunneling state raises no DP IRQ. The notification
counts as working only for the GPU its handle names (every GPU for an
unknown handle). While a GPU's notifications work, the 5 s rescans read no
EDID of a display they already probed; two connect changes in a row that no
notification followed stop that for the GPU, with one warning. A holder
port's death asks for the same rescan, but counts as no notification.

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
|`probe`|The default. List connected DisplayPort displays, whether their adapter supports CEC tunneling, their DRM connector (or why none was found), and the EDID's manufacturer and physical address, and a CEC adapter the GPU's driver registered itself. Read-only|
|`run [--unregister-delay SECONDS\|never] [--snoop]`|The daemon. `SECONDS`: default 60, 0 at once, 1000 or more (or `never`) never. `--snoop`: the adapter's snooping on whenever it is enabled, so `cec-ctl -M` sees all traffic (debugging)|
|`hold`|The port holder|
|`resume-barrier`|The resume barrier's client; always exits 0|
|`status`|The running holder's and this binary's protocol and build, then one line per port|
|`bench [MS [S]]`|CPU cost of polling the adapter: one 1-byte read of `0x3004` per `MS` milliseconds for `S` seconds. Read-only|
|`test-tx`|Debug: ask the TV for its power status through the first CEC-capable adapter, then restore the adapter's tunneling control and logical-address mask|

`-v` turns on debug logging, `-h` prints usage. `run`'s exit status, which
the unit's `RestartPreventExitStatus=2 3` follows:

|Status|Meaning|Unit|
|---|---|---|
|0|Stopped by SIGTERM or SIGINT, also during start-up; or nothing to do, every GPU being left to its driver's own CEC adapters ([The gap](#the-gap))|Not restarted|
|1|Failure while running: `poll()` error, `/dev/nvidiactl` `POLLERR`/`POLLHUP`, the holder hung up or broke the protocol, the socket's output over its cap|Restarted, 2 s growing to 60 s|
|2|This system can't be served: not root, bad command line, no NVIDIA driver, a driver older than 535 or with an RM ABI the daemon doesn't know, no NVIDIA GPU|Not restarted|
|3|The holder speaks another protocol major|Not restarted; the installer restarts the holder|
|4|Not ready yet: NVIDIA device nodes still missing after 30 s, no GPU drives a display yet, the holder's socket missing or not answering|Restarted, 2 s growing to 60 s|

`status` exits 4 when no holder answers, 3 after its two version lines when
the majors differ. The other commands: 0 success, 1 failure while running
(`test-tx`: the TV didn't answer), 2 can't start or bad usage. System errors
carry Rust's ` (os error N)` suffix; AUX errors print the `strerror` text.

### The engine

The engine and the RM, AUX and tunneling logic, in `daemon/src/`:

|File|Contents|
|---|---|
|`dpcd.rs`|The DPCD addresses and bits (names as in `drm_dp.h`) and `writable()`, the write window `0x3000`–`0x30FF` ([`AGENTS.md`](../AGENTS.md#hard-rules), hard rule 1)|
|`aux.rs`|Chunked AUX (≤16 bytes per transaction) over the `AuxBackend` trait. Per chunk, when the sink replies DEFER or RM returns `NV_ERR_TIMEOUT(_RETRY)`, it retries 16 times, 500 µs apart; a reply TIMEOUT ends the transfer at the third unless the sink replied DEFER first in that chunk; a NACK ends it at once. When RM returns a retry hint with any failing status, it waits the hint, at most 50 ms, up to 3 times per transfer. A failed transfer carries the first and last RM status or reply type, the attempts, the RM hints and the time slept|
|`tunnel.rs`|The tunneling registers: enable, monitor-all, logical-address mask, transmit, receive, the block read of `0x3001`–`0x300F`, re-arm (rewrite the tunneling control `0x3001` and the mask `0x300E` when the adapter reset them), idle (tunneling off, mask broadcast-only), the capability probe, and the transmit results `TX_OK`, `TX_NACK`, `TX_ERROR`|
|`edid.rs`|Physical address and manufacturer from the EDID|
|`pump.rs`|Timing: while a transmit is pending a first poll once its frame should have left the wire (20 ms + 24 ms per byte), then every 20 ms, for the few results that come without an IRQ; 20 ms polling all the time only when IRQ events are missing; a 5 s safety poll that also checks the tunneling control and mask (1 s without IRQ events), a check at once after an RM hotplug event or a resume, a 5 s rescan, a 2 s transmit timeout, which GPUs' adapters an IRQ polls, and coalescing|
|`scan.rs`|The per-GPU display cache: `0x3000` read first, no AUX to known displays, re-probe on an EDID change and when a dropped display is listed again; no `GET_EDID_V2` for an unchanged display while the GPU's hotplug events work, and two connect changes in a row without one stop trusting them for that GPU (logged once)|
|`rm/`|`RmCall`, `RmClient` (with the GPUs card info lists, `Card`), the RM ABI (`abi.rs`), `Gpu` (object tree, display discovery, EDID, `GpuAux`, event handles), `Session` (the client and its GPUs with a display, set up once at the start)|
|`engine.rs`|`Engine`: one run of scan, pump and adapter I/O; `adapter_request`/`adapter_release` for the CEC side; `Signals`, the inputs from the event loop|

The engine hands raw facts to the adapter table (`registry.rs`): each
CEC-capable display it sees, the end of each scan, received messages and
transmit results, and it services the adapters the table has registered. It
makes no registration decisions and knows no adapter names, so its log lines
name the GPU and display ([troubleshooting](install.md#troubleshooting)). An
adapter whose display the last scan of its GPU didn't report isn't polled:
`pulse8-cec` keeps it enabled, but AUX to it fails until a scan reports the
display again, and that run's state check re-arms it. Requests from
`drivers/media/cec` meanwhile are only recorded for that state check, and
its transmits fail at once, without AUX: at a TV power-on the link drops for
about 0.7 s, and the framework's queued transmits and re-configuration land
in that window. The first failed poll of a run logs at debug; a second in a
row warns once with both failures' AUX details. The idle cost is the RM
calls: with DP IRQ and
hotplug events one state check per enabled adapter and one connect-state
read per 5 s, about 24 calls per minute at about 1 ms of CPU each.

Traits exist only where there are two real implementations, the real one
and a test fake:

|Trait|Implementations|
|---|---|
|`RmCall`, `RmClient: RmCall`|`IoctlRm` (`daemon/src/nvctl.rs`), `FakeRm`|
|`AuxBackend`|`GpuAux`, the DPCD fake|
|`Clock`, `Host`|daemon, test|

The adapter table has no trait: the tests drive the real one over a real
`HolderLink` whose other end is a fake holder.

The engine is generic, not `dyn`: the daemon instantiates it once.

- The daemon build is the dead-code check: an item the daemon doesn't use
  fails `make`.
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

## Packaging

The binary, both units and the resume barrier ship together. The install
logic lives in scripts the Arch package and the installer share; pacman
hooks and scriptlets call them on Arch, and `packaging/install.sh` calls
them everywhere else. Nothing is built per kernel.

**The units** (`packaging/`, `@DAEMON@` filled in at install):

- `nvidia-dp-cec-holder.service`: `Type=notify` (`READY=1` once the socket
  is bound and the watches set, so the daemon's `After=` means the socket
  exists); `ExecStartPre=+modprobe -a serport pulse8-cec` (`+` runs it
  outside the sandbox; no path, so systemd finds `modprobe` in `/usr/bin` or
  `/usr/sbin`); `Restart=on-failure`, `RestartSec=1`;
  `RuntimeDirectory=nvidia-dp-cec` (0700); `Wants=` and `Before=` the
  daemon; `Wants=` and `After=` `modprobe@cec.service`, because systemd
  resolves `DeviceAllow=char-cec` from `/proc/devices` when the unit
  starts, before `ExecStartPre=`. Confined to `CAP_SYS_ADMIN` (for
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
- Both `WantedBy=multi-user.target`, enabled by the installers.
- `90-nvidia-dp-cec.conf`: the resume barrier, `ExecStartPost=-@DAEMON@
  resume-barrier`, installed in the `.service.d` directory of
  `systemd-suspend`, `systemd-hibernate`, `systemd-hybrid-sleep` and
  `systemd-suspend-then-hibernate.service`.
- `nvidia-dp-cec-volume@.service` and `90-nvidia-dp-cec-volume.conf`: the
  [TV volume](install.md#tv-volume) drop-in and its template.

**`packaging/lib/`** (installed to `@LIBDIR@`: `/usr/lib/nvidia-dp-cec` on
Arch, `/home/.nvidia-dp-cec/lib` on SteamOS, `/usr/local/lib/nvidia-dp-cec/lib`
elsewhere):

|Script|Contents|
|---|---|
|`common.sh`|Names, output and dry run, privileged file operations, session users, `user_systemctl`, the kernel check (`modinfo -n serport pulse8-cec`), restarting WirePlumber|
|`restart.sh`|`save-units`, `if-changed`, with `--dry-run`: the one owner of every holder and daemon restart after an install. `save-units` copies the installed units and drop-ins to `/run/nvidia-dp-cec-units` before the files are replaced (on Arch the scriptlet's `pre_upgrade` does the same). `if-changed` compares against that copy and runs `daemon-reload` if systemd has not yet; it restarts the holder when its unit changed, or when its binary was replaced and its build id or protocol major differs from the running holder's (or `status` gives no answer); else the daemon when its unit changed or its binary was replaced; and the running volume instances when their template changed|
|`volume.sh`|`start USER`, `stop`, `disable-all`: the WirePlumber drop-in's lifecycle|

| What | Arch (`PKGBUILD`) | `install.sh` (`steamos`) | `install.sh` (`local`) |
| --- | --- | --- | --- |
| Build | `makepkg`: `git archive HEAD`, `make`, `check()` runs `make test` | Prebuilt release; from source: `steamos/build.sh` tmpfs chroot (`make static`) | Prebuilt release; from source: `make static` (if musl target installed) else `make` |
| Checks | Scriptlet warns on missing kernel modules | Stops if kernel lacks modules or systemd isn't running | Same, plus stops if Arch package `nvidia-dp-cec` is installed |
| Binary | `/usr/bin/nvidia-dp-cecd` | `/home/.nvidia-dp-cec/bin/nvidia-dp-cecd` | `/usr/local/bin/nvidia-dp-cecd` |
| Helpers, template, version | `/usr/lib/nvidia-dp-cec/`, `/usr/share/nvidia-dp-cec/` | `/home/.nvidia-dp-cec/{lib,share,version}` | `/usr/local/lib/nvidia-dp-cec/{lib,share,version}` |
| Units & barrier | `/usr/lib/systemd/system/` | `/etc/systemd/system/` (`ProtectHome=tmpfs`, read-only `/home/.nvidia-dp-cec`) | `/etc/systemd/system/` |
| SELinux | — | `restorecon -R` when `selinuxenabled` | Same |
| Atomic replace | pacman (`pre_upgrade` saves units) | `restart.sh save-units`, copy to `.new` then rename | Same |
| Restart on upgrade | `95-nvidia-dp-cec-restart.hook` → `restart.sh if-changed` | `install.sh` → `restart.sh if-changed` | Same |
| Disabled units | `post_upgrade` keeps them disabled | Re-enabled on every `install.sh` run | Same |
| Removal | `pre_remove` disables volume + stops/disables units | `install.sh --uninstall` | Same |

The `local` layout keeps everything out of `/usr` proper: `/usr/local` is
writable on Fedora Atomic and Bazzite (`/var/usrlocal`), and units in
`/etc/systemd/system` need no packaging per distribution. The units need no
`ProtectHome` change there. `restorecon` gives the copied files the
contexts the SELinux policy has for their paths, whatever `cp` left them
with.

`steamos/build.sh`, run as root by `install.sh` for a SteamOS source
build: SteamOS's `/usr/bin/gcc` has no `cc1`, so it mounts a tmpfs (8 GB
cap), an overlay of `/` on it
(`lowerdir=/`, upper and work on the tmpfs, so nothing of it reaches the
disk) with `/proc`, `/sys` and `/dev`, copies in the running `resolv.conf`,
`pacman.conf` and mirrorlist, and installs `gcc`, `make`, `rust` and
`rust-musl` from Valve's repositories. It builds a copy of the source
with `make static`, copies out the daemon, and undoes every mount on exit,
failure and Ctrl-C included; the tmpfs takes the chroot with it. One build
runs at a time (`flock` on `/run/nvidia-dp-cec-build.lock`). No `make test`
there; the Arch package's `check()` runs it.

`install.sh` is the one owner of the `steamos` and `local` file layouts
(`stage()`), the PKGBUILD's `package()` that of Arch; both fill in
`@LAYOUT@`, `@LIBDIR@`, `@SHAREDIR@`, `@DAEMON@` and `@UNITDIR@` in the
shared scripts. `install.sh` picks `steamos` when `/etc/os-release` says
`ID=steamos`, else `local`; `NVDPCEC_LAYOUT` overrides that in a dry run
only, for testing. Downloaded on its own, `install.sh` fetches a release
(or with `--from-source` the GitHub tarball of `--ref`, or takes
`--archive`), unpacks it and runs that tree's installer, so every version
takes one code path; run from a tree, it installs the tree: a prebuilt
tree as it is, a source tree built.

The Arch package is not on the AUR, so there is no `.SRCINFO`; its version
follows `HEAD`. It stays a source build.

### The patched cecd

`install.sh --patch-cecd` ([user side](install.md#patched-cecd)) installs a
build of Valve's cecd with our fixes. It is a separate LGPL program that
shares nothing with the daemon or the holder: neither needs it, and none of
its code is in the workspace. We ship patches, not a fork's repository: they
are reviewed here, and a release is reproducible from its tag plus Valve's.

`packaging/cecd/`:

|File|Contents|
|---|---|
|`upstream`|Valve's repository, the tag and the commit the patches are for|
|`patches/`|`git format-patch` of our changes, LGPL-2.1-or-later as cecd is|
|`build.sh`|`make cecd` and `make dist`: clones the tag, stops unless it is that commit, applies the patches, vendors the crates and packs that tree as the source release; then runs its tests and builds cecd from it offline. Writes `cecd`, `version` and `LICENSES` (every linked crate's license texts), and stops when the binary needs a glibc newer than 2.39|
|`start`|What `cecd.service` runs: picks the patched cecd or SteamOS's|
|`90-nvidia-dp-cec.conf`|The drop-in for `cecd.service`, a user unit|
|`atomic-update.conf`|The entry for SteamOS's keep list|

- **`start` decides at every start**, not the installer: a SteamOS update
  can bring a newer cecd without any of our code running. SteamOS's cecd runs
  when its version is higher than the patched one's, or when the patched one's
  `--version` fails (a library it needs is gone). An equal version is the
  patched one: Valve's of that number lacks the fixes. SteamOS's cecd gets the
  arguments its own unit has, which the drop-in's `ExecStart=` hides.
  `start --check` prints the decision, for `install.sh` and
  `nvidia-dp-cecd status`. The binary is named `cecd`, because the resume
  barrier looks for a process of that name.
- **The keep list:** SteamOS updates keep `/etc/systemd/system/*.service.d/`
  but not `/etc/systemd/user/`. `/etc/atomic-update.conf.d/*.conf` adds paths
  and is itself kept (`holo-sync-var` turns both into an rsync filter).
- **Opt-in:** only `--patch-cecd` installs or updates it. An install without
  the option leaves an installed one alone and says so. `--unpatch-cecd`
  removes it and does nothing else.
- **Restarts:** cecd is restarted only when `cecd`, `start` or the drop-in
  changed.

To change it: work in a clone of Valve's repository at the tag with the
patches applied (`git am`), then replace `patches/` with
`git format-patch --zero-commit --no-signature -N <tag>..`, and test with
`make cecd`. For a new cecd release, rebase onto its tag, drop what Valve
fixed, and update `upstream`.

### Releases

A release is a tag `vX.Y.Z` pushed to GitHub: `.github/workflows/release.yml`
runs `make test` and `make dist VERSION=<tag>` on `ubuntu-latest` (rustup's
Rust 1.100.1, the version `pixi.lock` gives CI, and its musl target) and
publishes the three files of `dist/` as the release of that tag with
`gh release create`. Its notes are the `vX.Y.Z` section of
[`CHANGELOG.md`](../CHANGELOG.md), with GitHub's link to the full comparison
below them; without that section the workflow stops before it builds
anything. A tag with a suffix (`v0.2.0-rc.1`) uses the notes of `v0.2.0` and
makes a prerelease, which `releases/latest` (the installer's default) skips.
It also attests their build provenance (`actions/attest-build-provenance`,
a step that runs only while the repository is public; `gh attestation
verify nvidia-dp-cec-x86_64.tar.gz --repo TedVanderfeen/nvidia-dp-cec`
checks it).
Run by hand (`workflow_dispatch`), the workflow builds and uploads `dist/` as
a workflow artifact for a week, and publishes nothing: do that before
tagging, because only this workflow builds [the patched
cecd](#the-patched-cecd), from Valve's GitLab. Every action is
pinned to a commit, with its version in a comment.

`make dist` (needs git, the musl target, the network and what
`packaging/cecd/build.sh` lists) writes:

- `dist/nvidia-dp-cec-x86_64.tar.gz`: one directory,
  `nvidia-dp-cec-<VERSION>/`, holding `git archive HEAD` plus
  `build/nvidia-dp-cecd` (`make static` of that archived tree, stripped),
  `build/cecd/` (the patched cecd) and `build/VERSION` (one line, the
  version). The asset name carries no
  version, so `releases/latest/download/nvidia-dp-cec-x86_64.tar.gz` always
  names the latest release.
- `dist/nvidia-dp-cec-x86_64.tar.gz.sha256`, in `sha256sum`'s format.
- `dist/cecd-nvidia-dp-cec-source.tar.xz`: the patched cecd's complete
  source with its crates, which the LGPL requires beside the binary.

`VERSION` defaults to `git describe --tags --always --dirty`. The binary is
built from the archived tree in `target/dist/`, not from the working tree,
so uncommitted changes are in neither. The build's paths are remapped
(`--remap-path-prefix`) and the tarball's members get the commit's time,
owner 0 and a sorted order, so the same commit and toolchain give the same
bytes.

A tree with `build/VERSION` and an executable `build/nvidia-dp-cecd` is a
prebuilt tree: `install.sh` installs its daemon without building, and its
version from `build/VERSION`. The release workflow runs neither `make
vmtest` (it needs KVM) nor any hardware test: run those before tagging.

## Contributing

- **Checks before opening a PR:** run `pixi run check` (builds the daemon with
  `#![deny(dead_code)]`, runs all host tests and `cargo clippy --all-targets`
  with warnings as errors, lints packaging scripts with `shellcheck`, and checks
  `tools/nvaux-probe.py --help`). Run `make static` outside pixi if you touch
  platform FFI (`daemon/src/sys.rs`) or release packaging.
- **When to run `pixi run vmtest`:** any change to the holder
  (`daemon/src/holder.rs`, `holder_proto.rs`, `pulse8.rs`, `sys.rs`), its
  protocol, or the systemd units in `packaging/`.
- **Holder build ID (`daemon/build.rs`):** keep daemon-only code out of the
  files listed in `HOLDER_SOURCES`, and add any new module that `hold` reaches
  to `HOLDER_SOURCES` so upgrades know when to restart the holder.
- **Adding or checking an NVIDIA driver branch:** diff NVIDIA's
  `open-gpu-kernel-modules` headers (`src/common/sdk/nvidia/inc/`) instead of
  guessing struct layouts; cite the header and driver tag in
  `daemon/src/rm/abi.rs`, add a size assertion, and gate branch differences on
  the running driver major.
- **Protocol and AUX invariants:** never write outside DPCD `0x3000`–`0x30FF`,
  keep each AUX transfer to one RM call of at most 16 bytes, never clear
  `DEVICE_SERVICE_IRQ_VECTOR(_ESI*)`, and keep CEC protocol decisions (address
  claiming, replies, retries) in `drivers/media/cec` (see
  [`AGENTS.md`](../AGENTS.md#hard-rules)).
- **No external Rust crates:** the workspace stays zero-dependency on stable
  Rust 1.81+.

## Further reading

- [`tests/vm/README.md`](../tests/vm/README.md): the VM test's kernels and
  scenarios.
- [`AGENTS.md`](../AGENTS.md): the rules for AI agents, including the hard
  rules.
