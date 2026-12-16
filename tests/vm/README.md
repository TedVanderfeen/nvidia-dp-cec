# VM test of the port holder

`make vmtest` (or `tests/vm/run.sh [KERNEL...]`) builds `build/nvidia-dp-cecd` and boots each
kernel twice in QEMU with virtme-ng, on the host's root filesystem read-only, to run
`holder_vm.py` (design `docs/reports/serio-cec-design.md` §10.2). There is no GPU: the real
`nvidia-dp-cecd hold` keeps its emulated Pulse-Eight dongles on ptys with `serport`, the in-tree
`pulse8-cec` registers `/dev/cecN`, and a fake daemon in `holder_vm.py` speaks the holder
protocol and plays a CEC bus (a TV at logical address 0 that answers
`<Give Device Power Status>`, 50 ms per frame). `cec-ctl` from v4l-utils is the CEC application.

- **Main suite**, under vng's own init: one holder process, the fake daemon in the test script.
- **systemd suite**, with systemd as init (`vng --systemd`): the units of `packaging/` as
  written, with `@DAEMON@` filled in, as runtime units; the daemon unit's `ExecStart=` runs the
  fake daemon (`holder_vm.py fake-daemon`), except in `systemd_real_daemon`.

## Kernels

| Name | Kernel |
|---|---|
| `host` | the running kernel, `/usr/lib/modules/$(uname -r)/vmlinuz`, its own `serport` and `pulse8-cec` |
| `debug` | mainline 7.3.7, virtme-ng's minimal config plus `debug.config`: KASAN, lockdep, `DEBUG_KOBJECT_RELEASE`, `DEBUG_OBJECTS`, `DEBUG_LIST`, `PM_DEBUG`; `serport` built in |
| `debian-6.12` | Debian 13 `6.12.117+deb13-amd64` (`.deb`s) |
| `ubuntu-5.15` | Ubuntu 22.04 `5.15.0-203-generic` (`.deb`s), the kernel floor |

Every kernel runs with the host's userspace, so the systemd suite always tests the host's
systemd; Ubuntu 22.04's systemd 249 (no `RestartSteps=`) is not covered.

## Scenarios

Each fails on a kernel splat (`WARNING`, `BUG`, KASAN, lockdep, ODEBUG, a hung task) or a new
M/B/D/W/L taint; `main_kernel_log` and `systemd_kernel_log` check the whole boot. Timeouts grow
threefold on the KASAN kernel. `DEBUG_KOBJECT_RELEASE` frees a devnode's minor seconds late, so
on the debug kernel the node may come back as `/dev/cec1`; the minor is checked on the others.

Main suite:

| Scenario | Checks |
|---|---|
| `node_pa` | the daemon's `O` creates `/dev/cec0` (`A` new), driver `pulse8-cec`, PA 2.0.0.0 from `P`; `status` counts no opens for the holder's own fd and PA ioctl |
| `playback_round_trip` | `cec-ctl --playback`: `E` on, `M` 0x0010, LA 4; `<Give Device Power Status>` answered |
| `inotify_node` | a watch of our own on the node: `IN_OPEN` for another process's open, nothing for the holder's PA ioctl; an ACL set as udev does gives `IN_ATTRIB` without `IN_OPEN`; the holder's consumer count follows |
| `daemon_restarts` | 12 restarts: same node, ctime, adapter and LA 4, an fd opened before still works; `A` existing, `E`, `M`, `N` replayed; a transmit sent while no daemon is attached is held and answered through the next one (Decision 5) |
| `tx_bound_late_result` | a result 2 s late: `K` 1.5 s after `X`, the core's retry answered, the late result dropped |
| `tx_disconnect_fails_taken` | a transmit a daemon took fails when it disconnects and is never given to the next daemon |
| `tx_held_without_daemon` | within 10 s of a disconnect a transmit is held 1.5 s and fails; after 10 s it fails at once |
| `hpd_bounce` | `VMTEST_CYCLES` TV-wake sequences: the TV's `<Give Physical Address>` and vendor id, PA invalid 15 ms after the framework's reply reached the bus, back after 1 s; same node, LA 4 back |
| `close_ends_reader` | `C`: the node goes, the reader thread ends on the master's hang-up without reporting a death; a new `O` gets `/dev/cec0` again |
| `freezes` | `VMTEST_CYCLES` freezes (`pm_test=freezer`): `D` with the next generation, the node back on `/dev/cec0` with PA 2.0.0.0 (the kept fd closed at the death), LA 4 claimed again |
| `freeze_k_before_d` | a transmit in flight at the freeze gets `K` before `D` (R7) |
| `freezes_without_daemon` | 5 freezes with no daemon: no gate, the holder re-applies its cached PA |
| `daemon_gate_delayed_up` | `U` 1.3 s after `D`: no node before it (`status`: `waiting-for-daemon`), the node right after it |
| `daemon_gate_fast_up` | `U` at once (the fast-resume race): the node at once |
| `daemon_gate_stale_up` | a `U` for the previous generation is ignored |
| `death_without_suspend` | a ptrace attach to the reader thread ends its `read()`: `D`, `U`, the node back at once |
| `daemon_gate_disconnect` | the daemon disconnects while the gate waits for it: the gate opens |
| `daemon_gate_cap` | no `U`: the node after 10 s, with a warning |
| `pa_from_elsewhere_while_gone` | F103, the HDMI replug: the daemon's PA is f.f.f.f and every transmit fails; another process sets 2.0.0.0 with `CEC_ADAP_S_PHYS_ADDR`; the holder sets f.f.f.f back (its log line); the daemon's 2.0.0.0 then claims LA 4 again for the earlier `cec-ctl --playback` configuration, no restart, and a round trip works |
| `freeze_kept_fd_no_spin` | 5 freezes: the kept fd's adapter goes before the reader's wake; the holder's CPU time over them stays flat (no `poll()` spin) |
| `r2_peer_not_reading` | a client that sends 8000 `Q` and reads nothing is dropped at the 64 KiB cap; `pulse8-cec` and the daemon are served meanwhile |
| `libcec` | libcec 8.1.7's `cec-client`: registers and keeps PA 2.0.0.0, `tx 40:8f` answered; a daemon restart goes unnoticed; a freeze ends its connection and it registers again on the re-created node |
| `status_live` | `nvidia-dp-cecd status`: both version lines with the same build id, the port line |
| `barrier_no_death`, `seat_never_active`, `barrier_no_consumer`, `barrier_opened`, `barrier_not_opened`, `barrier_cap` | `nvidia-dp-cecd resume-barrier` against each row of §3.5's table, with a fake `/run/systemd/seats/seat0` written as logind does (rename from `seat0.XXXXXX`) and a consumer that keeps the node open and re-opens it 50 ms after it appears |
| `consumer_open_before_watch` | a consumer opens a new node while the holder is held (syscall tracing) at its node watch, so its `IN_OPEN` is missed (`status`: `opens 0`), and claims LA 4 on that fd: the next freeze's barrier waits for the new node ("not opened within 300 ms", not "no consumer") |
| `consumer_open_new_node_before_watch` | after a death with a consumer, the re-created node is opened the same way before the watch and configured: the barrier answers "every new node was opened" |
| `seat_gate_waits` | seat0 lost just before the freeze: no node until it is active again (`waiting-for-seat0`); the barrier answers after 250 ms meanwhile |
| `seat_gate_cap` | seat0 never comes back: the node after 10 s, with a warning |
| `seat_lost_long_before` | seat0 lost more than 30 s before the death: no wait |
| `holder_stop` | SIGTERM: every node and the socket go; `status` then exits 4, `resume-barrier` 0 at once |

systemd suite:

| Scenario | Checks |
|---|---|
| `systemd_start` | with `serport`/`pulse8-cec` unloaded and `dev.tty.ldisc_autoload=0`: starting the holder unit loads them (`modprobe` without a path), pulls in the daemon after `READY=1`, the node gets its PA, LA 4 and a round trip work through the confined holder; no denial or warning in either unit's journal |
| `systemd_udev_change` | a `change` uevent through the real udevd: no `IN_OPEN` on the node, no consumer counted |
| `systemd_suspend_barrier` | `systemctl suspend` with `pm_test=freezer`: the port dies and comes back, the barrier drop-in runs in `systemd-suspend.service` and logs its answer |
| `systemd_holder_kill` | `kill -9` of the holder: systemd restarts it, the daemon is stopped (`Requires=`) and started again (`Wants=`), a new node and a round trip |
| `systemd_exit_codes` | the daemon exiting 2, 3 or 0 is not restarted; 1 is; 4 is, after 2 s and then a longer delay (`RestartSteps=`, systemd ≥ 254) |
| `systemd_holder_stop` | stopping the holder stops the daemon; both stay stopped, the node goes |
| `systemd_real_daemon` | the real `nvidia-dp-cecd run` under its unit: without an NVIDIA driver it exits 2 after the 30 s node wait and is not restarted |

## Upstream CEC core bug B1: `cec-monitor-all.sh`

`tests/vm/cec-monitor-all.sh [KERNEL...]` is a before/after test of `cec-monitor-all.patch`, a
fix for `drivers/media/cec/core/cec-adap.c`: monitor-all opened on an already enabled adapter
never reaches the driver, and closing it on a disabled adapter tells the driver again. For each
kernel it runs `cec_monitor_all.py` with the kernel's own `cec.ko`, with the CEC core of the
matching upstream release rebuilt here, and with that source plus the patch (`--cec-ko`). The
probes PASS only with the fix:

| Probe | Checks |
|---|---|
| `b1_dp_late_monitor` | `drm_dp_cec.c` (amdgpu, i915, nouveau) through `dp-cec-fake/`: `-M` after `--playback` writes `DP_CEC_SNOOPING_ENABLE` to DPCD 0x3001 |
| `b1_dp_close_hpd_low` | `drm_dp_cec.c`: closing `-M` with HPD low makes no AUX access |

`dp-cec-fake/` is a test module that runs the kernel's `drm_dp_cec.c` on an emulated DPCD and
logs every access to 0x3001; the probes need `CONFIG_DRM_DISPLAY_DP_AUX_CEC` (Debian 6.12 and the
host, not the debug kernel or Ubuntu's 5.15). With no arguments it runs those two kernels. The
holder doesn't use monitor-all; the test stays until the patch
([`docs/reports/draft-cec-monitor-all-bug.md`](../../docs/reports/draft-cec-monitor-all-bug.md))
is upstream (tracker F88).

## Requirements and cache

No root. `/dev/kvm`, `curl`, `bsdtar`, `python3`, `make`, cargo (for `build/nvidia-dp-cecd`),
`depmod`/`modprobe`, and `cec-ctl` on the host (the guest uses the host's root filesystem
read-only); for `cec-monitor-all.sh` also gcc and clang (for clang-built host kernels).
Everything else lives in `$VMTEST_CACHE` (default `~/.cache/vmtest`):

| Path | What |
|---|---|
| `root/`, `bin/`, `xbin/` | QEMU 11.1.4, virtiofsd, busybox, bc from pinned Arch packages; wrappers; `x86_64-linux-gnu-*` links for Debian's headers |
| `venv/` | virtme-ng 1.42 |
| `libcec/` | libcec 8.1.7 (`cec-client`) from the Arch archive, for the `libcec` scenario |
| `k/ubuntu-5.15/`, `k/debian-6.12/` | unpacked kernels, headers, and only the modules the guest needs |
| `kdebug/` | the debug kernel, its modules and external-module tree (the source is deleted after building) |
| `logs/<kernel>.main.log`, `logs/<kernel>.systemd.log` | the guest's full output per suite |
| `b1/`, `logs/b1-*.log` | `cec-monitor-all.sh`: upstream CEC core sources, the `cec.ko`/`dp-cec-fake.ko` builds, the guests' output |

Each part is rebuilt when its pinned versions (or `debug.config`) change; delete the cache to
start over. A run from an empty cache downloads about 400 MB and builds the debug kernel in
about 3 minutes on 16 cores.

## Environment

- `VMTEST_CACHE`: the cache directory.
- `VMTEST_DAEMON`: the binary under test (default `build/nvidia-dp-cecd`).
- `VMTEST_CYCLES`: HPD bounces and freezes per kernel (default 25).
- `VMTEST_SUITES`: `main`, `systemd` or both (default).
- `VMTEST_ONLY`: scenario names, passed to `holder_vm.py --only`.
- `VMTEST_KEEP_SRC=1`: keep the debug kernel's source tree after building it.
