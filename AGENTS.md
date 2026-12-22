# AGENTS.md

Rules and facts for AI agents working in this repository. Human
documentation: [`README.md`](README.md) (overview, requirements, limits,
status), [`docs/install.md`](docs/install.md) (everything a user does),
[`docs/adapters.md`](docs/adapters.md) (tested DP→HDMI adapters) and
[`docs/development.md`](docs/development.md) (architecture, layout, building,
tests, packaging). Read `docs/development.md` before changing code; keep
human-facing material in those files, not here.

## Scope

- HDMI-CEC for NVIDIA GPUs on Linux through DisplayPort→HDMI adapters that
  implement CEC-Tunneling-over-AUX (VESA DP 1.3+, DPCD `0x3000`–`0x30FF`).
- A real `/dev/cecN` per adapter, which the kernel's `drm_dp_cec.c` can't
  register without NVIDIA providing a `drm_dp_aux`: the in-tree `pulse8-cec`
  driver registers it for an emulated Pulse-Eight dongle on a pty with the
  `serport` line discipline, and a Rust daemon does all GPU access and
  registration policy. No kernel code of our own.
- Primary user: SteamOS on NVIDIA. Its cecd, steamos-manager and
  cec-audio-control need only a kernel `/dev/cecN` (F9); without DRM
  connector info cecd sets the physical address itself.

## Architecture

Described in [`docs/development.md`](docs/development.md#architecture). The
invariants:

- **One binary, two processes** (D40), `nvidia-dp-cecd` (`daemon/`):
  - **The port holder** (`hold`, `daemon/src/holder.rs`,
    `nvidia-dp-cec-holder.service`) owns each emulated dongle: the pty, the
    `serport` slave, the reader thread whose `read()` keeps the serio port
    and its `/dev/cecN` registered, the `pulse8-cec` command answers, the
    physical address ioctl on its one kept fd per node, the gates after a
    port death and the resume barrier's answer. It makes no RM call, opens
    nothing of NVIDIA's, and never blocks its main thread (no RM, no
    `/dev/cecN` ioctl, no blocking write); it has no timer at idle.
  - **The daemon** (`run`, `daemon/src/run.rs`, `nvidia-dp-cecd.service`)
    does everything else: RM access through `/dev/nvidiactl`, discovery,
    the engine (scan, pump, tunneling), and display registration (which
    display gets a port, its physical address, the unregister delay; the DRM
    connector only names it in the log, D47). "RM" names only NVIDIA's
    Resource Manager API (`daemon/src/rm/`, `daemon/src/nvctl.rs`).
- **The holder protocol** (`daemon/src/holder_proto.rs`, both ends) is
  protocol 1.1 on `/run/nvidia-dp-cec/holder.sock`: little-endian, framed,
  bounded buffers, a hello with role and version. The holder outlives daemon
  restarts, so the two can run different builds: a newer minor only adds
  (bytes appended to the hello, kinds the other end skips after the hello);
  anything else bumps the major, which makes the daemon exit 3 and the
  installer restart the holder. The hello's leading bytes never change.
- **The holder's build id** (`daemon/build.rs`, D42) hashes every file
  `hold` is built from: `main.rs`, `holder.rs`, `holder_proto.rs`,
  `pulse8.rs`, `sys.rs`, `host.rs`, `exit.rs` and both `Cargo.toml`.
  Installers restart the holder (re-creating every
  `/dev/cecN`) only when it, the protocol major or the holder's unit
  changed. Keep holder code in those files, keep daemon-only code out of
  them except `main.rs`'s dispatch and `sys.rs`, and add a file to
  `HOLDER_SOURCES` when `hold` starts using it.
- **One implementation per behaviour** (D23):
  - AUX, tunneling, EDID, pump, scan, RM display logic and the engine live
    once in `daemon/src/`, which the host tests include by `#[path]`
    ([`docs/development.md`](docs/development.md#the-engine)). The daemon
    stays a binary crate, so `#![deny(dead_code)]` catches every unused
    item.
  - A trait only where there are two real implementations (real/test
    fake).

## Minimums

|Component|Minimum|
|---|---|
|Kernel|`CONFIG_CEC_CORE` and `CONFIG_USB_PULSE8_CEC` (y or m; it selects `CONFIG_SERIO_SERPORT`). The version floor is Ubuntu 22.04's 5.15, the oldest kernel `make vmtest` runs|
|NVIDIA driver|535+, open or closed (D15); 535–550 select other discovery control ids (F64)|
|systemd|254 for the daemon unit's `RestartSteps=`/`RestartMaxDelaySec=` (older versions skip them and retry every 2 s); Ubuntu 22.04's 249 is the oldest the units target|
|Toolchain|Rust 1.81 (the workspace's `rust-version`, `Cargo.toml`, for both crates: the oldest rustc the build and host tests were run with)|

## Layout

|Path|Contents|
|---|---|
|`daemon/`|The cargo crate `nvidia-dp-cecd`: holder, daemon, protocol, emulator, engine, RM display logic, AUX/tunneling/EDID/pump/scan, FFI|
|`tests/host/`|The one host test crate, with every fake|
|`tests/vm/`|The holder's VM test (`pixi run vmtest`)|
|`packaging/`|The two units and the resume barrier drop-in, `install.sh` (the installer: SteamOS and every other system), `PKGBUILD` (Arch), `lib/` (install logic shared by the installer and the Arch package), `arch/`, `steamos/` (SteamOS's source build), `cecd/` (the patched cecd for SteamOS: patches, build, launcher)|
|`.github/workflows/`|`ci.yml` (`pixi run check`, `make static`) and `release.yml` (`make dist` on a `v*` tag)|
|`tools/`|`nvaux-probe.py`|
|`docs/`|Human documentation|

The C module of the previous design (`kmod/`, `include/uapi/`) is only in
git history. File-level detail:
[`docs/development.md`](docs/development.md#layout).

## Hard rules

1. **AUX writes only to the CEC tunneling block (`0x3000`–`0x30FF`).** Never
   write link-training, link-config, power-state or MST registers; the NVIDIA
   DisplayPort library owns those. Reads elsewhere are fine (caps, OUI/ID).
2. **One RM call per AUX transaction, at most 16 data bytes.** Never hold
   anything across transactions; the driver interleaves its own AUX traffic
   (link training, IRQ_HPD handling) between ours.
3. **Never read-and-clear state the driver consumes.** In particular do not
   clear `DEVICE_SERVICE_IRQ_VECTOR(_ESI*)`; use `DP_CEC_TUNNELING_IRQ_FLAGS`
   (`0x3004`), which only we touch. Do not use RM controls that consume
   hotplug/IRQ state; event *notifications* (`NV2080_NOTIFIERS_DP_IRQ`) are
   broadcast and safe to subscribe to. A driver that registered its own
   `drm_dp_cec` adapter on a GPU (negativo17's `nvidia-kmod` patch) consumes
   the tunneling registers itself: the daemon leaves that GPU alone
   (`Registry::left_to_driver`).
4. **RM ABI comes from the headers of the driver it runs against.**
   - Every RM struct and control ID we declare cites its source header and
     the driver tags it was checked against, and is guarded by a size
     assertion. The RM ABI lives in `daemon/src/rm/abi.rs`, the ioctl-only
     ABI in `daemon/src/nvctl.rs`.
   - When adding a driver branch, diff the headers; do not guess.
     Branch-dependent ids and layouts are selected by the running driver's
     major (F17: the `NVOS21`/`NVOS64` alloc change in 575; F64:
     `GET_SUPPORTED`/`GET_CONNECT_STATE` before 555, `SystemCtrl::for_major`).
   - RM checks each control's `paramsSize` against its control table
     (`rs_resource.c`) and the ioctl path checks the top-level `NVOS*`
     structs, but nothing checks a same-size struct with a wrong layout, or
     controls whose table size is 0.
5. **The NVIDIA boundary.** Only the daemon talks to RM, through the ioctls
   on `/dev/nvidiactl` and `/dev/nvidiaN`; the holder opens nothing of
   NVIDIA's. The project has no kernel code: never add a module or anything
   else that calls NVIDIA kernel symbols (`nvidia_get_rm_ops()` and the
   like), and never work around the kernel's license and taint checks.
   The only kernel parts we use are upstream: `drivers/media/cec`,
   `pulse8-cec` and `serport`, through their userspace APIs.
6. **Never expose raw AUX access** to other programs. Root is required
   (`NV0073_CTRL_CMD_DP_AUXCH_CTRL` is `RMCTRL_FLAGS_PRIVILEGED`). The
   holder's socket carries CEC frames, ports and physical addresses, never
   DPCD addresses or AUX transfers, and stays root-only (`RuntimeDirectory`
   mode 0700, `UMask=0077`). Neither process drops privileges itself; their
   units confine them, and keep it that way:
   - `packaging/nvidia-dp-cec-holder.service`:
     `CapabilityBoundingSet=CAP_SYS_ADMIN` (for `TIOCSETD`),
     `NoNewPrivileges=yes`, `DevicePolicy=closed` with only `/dev/ptmx`,
     `char-pts` and `char-cec`, `RestrictAddressFamilies=AF_UNIX`,
     `PrivateNetwork=yes`, `ProtectKernelModules=yes` (the modules load in
     the `+` `ExecStartPre=`). `char-cec` only works with `cec` loaded
     before the unit starts: keep `Wants=`/`After=modprobe@cec.service`
     (F95).
   - `packaging/nvidia-dp-cecd.service`:
     `CapabilityBoundingSet=CAP_SYS_ADMIN`, `NoNewPrivileges=yes`,
     `DevicePolicy=closed` with only `char-nvidia` and
     `char-nvidia-frontend`, `RestrictAddressFamilies=AF_UNIX` (the holder's
     socket), `PrivateNetwork=yes`.
7. **Dependencies.**
   - Rust built with cargo on stable, with no external crates: the FFI `std`
     lacks (ioctls, pty, inotify, `sd_notify`, signal masks) is hand-written
     in `daemon/src/sys.rs`, the only `extern "C"` block. At runtime nothing
     beyond the C library (glibc and `libgcc_s` dynamically), no libsystemd.
   - Releases ship one static musl binary for every system (`make dist`,
     built by `.github/workflows/release.yml` with a pinned Rust); a source
     install on SteamOS builds it in Valve's toolchain (D48). Target
     environments include read-only-rootfs distros without a toolchain.
   - Development uses pixi (`pixi.toml`, conda-forge) for the everyday
     checks. Binaries pixi builds carry an RPATH into `.pixi/` and are for
     development only; release builds (`make dist`, `makepkg`,
     `steamos/build.sh`) never use pixi.
   - The patched cecd (`packaging/cecd/`) is Valve's program with its own
     crates, built outside the workspace: nothing of it goes into `daemon/`,
     and the daemon and the holder work the same without it. It is LGPL: a
     release with its binary always has its complete source and `LICENSES`.
8. **Keep responsibilities clean.**
   - The CEC protocol (logical-address claiming, core messages, retries,
     timing) belongs to `drivers/media/cec`, `pulse8-cec` and the adapter's
     firmware. Neither the holder nor the daemon makes CEC decisions: no
     address claiming, no replies, no retries. The daemon puts each transmit
     on the bus once; `drivers/media/cec` retries.
   - A transmit a daemon took is never sent again: when that daemon
     disconnects, the holder fails it (`TRANSMIT_FAILED_LINE`), and a
     restarted daemon never gets it (D51). The holder holds only transmits no
     daemon took yet, up to the 1.0 s bound (D43). A transmit the daemon took
     before a detected resume, or that the holder cancelled with `K`, is
     dropped, never sent late.
   - The holder answers `pulse8-cec`'s own commands (set-up, ping, ack mask,
     controlled mode) from its emulated firmware state; that is emulation,
     not a CEC decision. Registration policy is the daemon's
     (`daemon/src/registry.rs`); the holder only keeps ports alive and
     re-creates them.
   - cecd is a CEC client and does make CEC decisions; the patches in
     `packaging/cecd/patches/` may change them. A fix goes there only when
     the fault is cecd's, never to work around the holder or the daemon.
9. **Testing on real hardware.**
   - Read-only probes are always fine.
   - Writing DPCD, loading kernel modules (`serport`, `pulse8-cec`),
     starting the holder or the daemon, or installing packages on someone's
     machine needs their go-ahead.
   - Never reboot, suspend or restart a display session to test without
     asking.
   - A local, untracked test-rig notes file, if present, describes the test
     machine: how to connect, build for it, deploy, check and undo. Use it
     for anything checked on that system; never commit it or copy its hosts
     or addresses into tracked files.
10. **Commit every change.** Each completed change (code, docs) is
    committed on its own with a message describing what changed;
    never leave finished work uncommitted.
11. **Check the CEC specification before implementing a feature.** Before
    writing code for a new feature, or for a change to which CEC messages are
    sent, when, in what order, from which address or how one is answered,
    read what the specification says about it.
    - It must be in `docs/reference/` before you start. If
      `docs/reference/HDMI-CEC-1.3a.pdf` is missing, get it from
      <https://clueless.abris.no/wp-content/uploads/2024/12/HDMI-CEC-v1.3a-Specifications.pdf>
      (sha256 `697cd76428d7a153df12f8b8a468e1a6632b067bb17720ee38e70e179a60f363`);
      if that is gone, ask the user for the official HDMI 1.3a from
      <https://www.hdmi.org/docs/Hdmi13aSpecs>, which needs a form and a
      license agreement. `pdftotext -layout` makes it searchable.
    - **Never commit it**, or parts of it: its license doesn't allow passing
      it on. Git ignores `docs/reference/`.
    - 1.3a (Supplement 1, CEC) is the newest version open to the public. What
      is newer (1.4b, and CEC 2.0 in HDMI 2.0) is for HDMI Adopters only: use
      the kernel's CEC documentation, `include/uapi/linux/cec.h` and
      `cec-compliance` for it, and say so where 1.3a may be out of date.
    - Name the sections that apply in the proposal and in the commit message
      or the patch.
    - A design outside the specification is not implemented until the user
      has agreed to it, knowing which rule it breaks, what a device that keeps
      the rule does with it, and what the gain is. That it works on the test
      rig's TV is no argument.
    - For DisplayPort, the same goes for the VESA specification named below
      (rules 1–3).

## Working practice

- Keep findings with evidence (command, driver version, output, the test rig
  they came from) in your local, untracked notes (never committed) as you
  make them.
- When behaviour, requirements or status change in a way users see, update
  the docs in the same change. Each fact has one owner and every other place
  links to it: requirements, limits and status in `README.md`, user steps in
  `docs/install.md`, tested adapters in `docs/adapters.md`, internals in
  `docs/development.md`, agent rules here, what changed for users in each
  release in `CHANGELOG.md` (published as the release notes, so in plain
  language, with full URLs, and each paragraph and bullet on one line: GitHub
  shows every line break in release notes).
  `README.md` and `docs/install.md` describe the code as it is, in the
  present tense: no history, earlier builds, re-verification or protocol
  history (a version in a line a user sees, such as `holder protocol 1.0`,
  is fine). `docs/development.md` may use the past for design rationale ("we
  tried X; it failed because Y, so Z"), not as a changelog. History lives in
  local notes and git history.
- Name the concrete thing, never a broad label: not "the framework does the
  protocol" but which component (`drivers/media/cec`, `pulse8-cec`, the
  holder, cecd, the adapter's firmware, RM's
  `NV0073_CTRL_CMD_DP_AUXCH_CTRL`) does which job (logical-address claiming,
  retransmission, ...). The same applies to "the driver", "the stack", "the
  registers", "the state".
- Reference sources:
  - NVIDIA open-gpu-kernel-modules: `src/common/sdk/nvidia/inc/`,
    `src/nvidia/generated/g_disp_objs_nvoc.c` for control flags, and
    `kernel-open/nvidia/nv.c` for the ioctl path and its PM lock.
  - Linux: `drm_dp_cec.c`, `include/drm/display/drm_dp.h`,
    `include/media/cec.h`, `drivers/media/cec/usb/pulse8/pulse8-cec.c`,
    `drivers/input/serio/serport.c` and `drivers/media/cec/core/`.
  - cecd (holo/linux-cec) for what SteamOS's CEC client does with
    `/dev/cecN`.
  - Specs: VESA DisplayPort 1.3 §5.3.3.3.1 (CEC-Tunneling-over-AUX) and the
    CEC specification (rule 11).
- Checks (commands and details:
  [`docs/development.md`](docs/development.md#tests)):
  - `pixi run check`: `make` (the daemon, warning-free; also the dead-code
    check), `make test` (every host test through cargo,
    warnings as errors, no GPU or root needed), `cargo clippy` over every
    target with warnings as errors, the shellcheck lint of the packaging
    scripts and `python3 tools/nvaux-probe.py --help`.
  - `make static` builds the musl binary warning-free (outside pixi:
    conda-forge's Rust has no musl target).
  - `make dist` for changes to it or to what a release holds: the three
    files in `dist/`, and the tarball unpacks to a prebuilt tree
    (`build/VERSION`, `build/nvidia-dp-cecd`, `build/cecd/cecd`).
  - `make cecd` for changes in `packaging/cecd/` (clones Valve's source,
    runs cecd's tests, builds it).
  - `pixi run vmtest`: the holder against the kernel's `serport` and
    `pulse8-cec` in VMs, plus the systemd suite with the real units, no GPU
    needed ([`tests/vm/README.md`](tests/vm/README.md)). Run it for changes
    to the holder, `pulse8.rs`, `sys.rs` or the units.
  - Packaging changes: in `packaging/` (a scratch copy if it writes into
    the tree), `makepkg -f` and `namcap` on the result;
    `packaging/install.sh --dry-run`, also with `NVDPCEC_LAYOUT=steamos`
    (dry runs only); for the release path, a copy of `install.sh` outside
    the tree with `--dry-run --archive dist/nvidia-dp-cec-x86_64.tar.gz`.
  - Workflows (`.github/workflows/`) are checked locally (the YAML parses,
    actions pinned to a commit SHA with a version comment); never push,
    tag or dispatch to test one.
  - Integration testing uses `cec-ctl`, `cec-compliance` and, on SteamOS,
    cecd.
