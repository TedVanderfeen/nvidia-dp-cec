# VM test of the C module

`make vmtest` (or `tests/vm/run.sh [KERNEL...]`) boots each kernel in QEMU with virtme-ng,
inserts `kmod/nvidia-dp-cec.ko` built for that kernel, and runs `ctl_client.py`. That script is
a fake helper: it speaks the uapi of `include/uapi/nvidia-dp-cec.h` with no GPU, adds adapters
under the PCI host bridge `0000:00:00.0`, answers every `TRANSMIT` with a `TX_DONE` and injects
`RX` events, while `cec-ctl` from v4l-utils acts as the CEC application on `/dev/cecN`.

## Kernels

| Name | Kernel | Module built against |
|---|---|---|
| `ubuntu-5.15` | Ubuntu 22.04 `5.15.0-203-generic` (`.deb`s) | its `linux-headers` `.deb`s |
| `debian-6.12` | Debian 13 `6.12.117+deb13-amd64` (`.deb`s) | its `linux-headers` `.deb`s |
| `host` | the running kernel, `/usr/lib/modules/$(uname -r)/vmlinuz` | `/usr/lib/modules/$(uname -r)/build` |
| `debug` | mainline 7.3.7, virtme-ng's minimal config plus `debug.config`: `CONFIG_DEBUG_KOBJECT_RELEASE`, KASAN, lockdep, `DEBUG_OBJECTS`, `DEBUG_LIST` | the kernel's own external-module tree |

## Scenarios

Each starts from a freshly inserted module and fails on any kernel splat (`WARNING`, `BUG`,
KASAN, lockdep, ODEBUG) or a new W/D/B/M/L taint.

| Scenario | Checks |
|---|---|
| `load_unload` | insert and remove twice; control device mode 0600, refcount 0 |
| `hello_version` | single opener (`EBUSY`); `EPROTO` before `HELLO`; `ENOTTY`; versions 2 and 4 `EPROTONOSUPPORT`; 3 attaches |
| `add_connector` | `/dev/cecN` with connector info, caps, default name; debugfs status and key; parent is the auxiliary device under `0000:00:00.0`; `EEXIST` |
| `add_no_connector` | no connector info, 4 logical addresses, given name |
| `add_errors` | empty key, unknown flag bits `EINVAL`; missing PCI device `ENODEV`; unterminated text fields cut |
| `enable_playback` | no `ENABLE` without a physical address; `SET_PHYS_ADDR` then `cec-ctl --playback`: `ENABLE`, poll, `LOG_ADDR_MASK` 0x8010, in that order, without transmit timeouts |
| `tx_ok`, `tx_nack`, `tx_error` | `cec-ctl --give-device-power-status` as `TRANSMIT`, answered OK (plus an `RX` reply), NACK, ERROR |
| `rx_core` | an `RX` of GIVE_PHYSICAL_ADDR makes the framework transmit REPORT_PHYSICAL_ADDR |
| `rx_monitor` | `RX` events reach `cec-ctl -m` |
| `monitor_all` | `cec-ctl -M` gives `MONITOR_ALL` 1 and 0, and shows a message for another address; refused without `CAP_SNOOPING` |
| `remove` | `REMOVE`, then `ENOENT` for it and unknown ids; events for them consumed; ids never reused |
| `remove_while_open` | `REMOVE` while `cec-ctl -M` holds the node, then close it |
| `orphan_reattach` | pending transmit fails at helper close; orphaned in debugfs; transmits fail; re-add within 10 s: same id and node, replay `ENABLE`/`MONITOR_ALL`/`LOG_ADDR_MASK`, still there after the grace |
| `orphan_changed_connector`, `orphan_changed_caps` | re-add with other facts: new id, no replay, unconfigured |
| `orphan_changed_while_open` | the replaced orphan's node still open in monitor-all mode, closed after the fresh registration |
| `orphan_timeout` | not re-added: unregistered 10 s after close; a later add is fresh |
| `reattach_only` | `ADD_REATTACH_ONLY` re-attaches an orphan without a connector, with replay |
| `reattach_only_none` | `ADD_REATTACH_ONLY` with no orphan, or an attached key: `ENOENT`, nothing registered |
| `reattach_only_mismatch` | `ADD_REATTACH_ONLY` against an orphan with a connector, other caps or connector: `ENOENT`, orphan untouched and expires |
| `rmmod_pinned` | `rmmod` refused while the control device, `cec-ctl`, or a plain fd holds the module; succeeds after |
| `rmmod_after_close` | `rmmod` right after the helper closes unregisters both orphans |
| `bad_inputs` | short reads, wrong-size writes `EINVAL`; `EAGAIN`; bad records consumed; whole records only; `EFAULT` |
| `queue_full` | 22 re-attaches queue 66 requests: 64 kept; enabling refused while full; works after draining |
| `cycles` | `VMTEST_CYCLES` (20) load, add, configure, remove (with an open monitor), re-attach, unload cycles |

## Upstream CEC core bug B1: `cec-monitor-all.sh`

`tests/vm/cec-monitor-all.sh [KERNEL...]` is a before/after test of `cec-monitor-all.patch`, a
fix for `drivers/media/cec/core/cec-adap.c`: monitor-all opened on an already enabled adapter
never reaches the driver, and closing it on a disabled adapter tells the driver again. For each
kernel it runs the `b1_*` probes of `ctl_client.py` with the kernel's own `cec.ko`, with the
CEC core of the matching upstream release rebuilt here, and with that source plus the patch
(`--cec-ko`). The probes PASS only with the fix:

| Probe | Checks |
|---|---|
| `b1_late_monitor` | our module: `cec-ctl -M` after `--playback` gives `MONITOR_ALL` 1 |
| `b1_close_hpd_low` | our module: closing `-M` after the physical address went invalid sends no second `MONITOR_ALL` 0 |
| `b1_dp_late_monitor` | `drm_dp_cec.c` (amdgpu, i915, nouveau) through `dp-cec-fake/`: `-M` after `--playback` writes `DP_CEC_SNOOPING_ENABLE` to DPCD 0x3001 |
| `b1_dp_close_hpd_low` | `drm_dp_cec.c`: closing `-M` with HPD low makes no AUX access |

`dp-cec-fake/` is a test module that runs the kernel's `drm_dp_cec.c` on an emulated DPCD and
logs every access to 0x3001; the DP probes need `CONFIG_DRM_DISPLAY_DP_AUX_CEC` (Debian 6.12
and the host, not the debug kernel).

## Requirements and cache

No root. `/dev/kvm`, `curl`, `bsdtar`, `python3`, `make`, gcc and clang (for clang-built
host kernels), `depmod`/`modprobe`, and `cec-ctl` on the host (the guest uses the host's root
filesystem read-only). Everything else lives in `$VMTEST_CACHE` (default `~/.cache/vmtest`):

| Path | What |
|---|---|
| `root/`, `bin/`, `xbin/` | QEMU 11.1.4, virtiofsd, busybox, bc from pinned Arch packages; wrappers; `x86_64-linux-gnu-*` links for Debian's headers |
| `venv/` | virtme-ng 1.42 |
| `k/ubuntu-5.15/`, `k/debian-6.12/` | unpacked kernels, headers, and only the modules the guest needs |
| `kdebug/` | the debug kernel, its modules and external-module tree (the source is deleted after building) |
| `build/<kernel>/` | the module built for each kernel |
| `logs/<kernel>.log` | the guest's full output |
| `b1/` | `cec-monitor-all.sh`: upstream CEC core sources and the `cec.ko`/`dp-cec-fake.ko` builds |

Each part is rebuilt when its pinned versions (or `debug.config`) change; delete the cache to
start over. The cache holds about 480 MB. On 16 cores, a run from an empty cache downloads about
400 MB and builds the debug kernel in about 3 minutes; with the cache, the three plain kernels
take about 1 minute each and the debug kernel about 10 (most of it the 20 cycles under
`CONFIG_DEBUG_KOBJECT_RELEASE`).

## Environment

- `VMTEST_CACHE`: the cache directory.
- `VMTEST_CYCLES`: cycles per kernel (default 20).
- `VMTEST_ONLY`: scenario names, passed to `ctl_client.py --only`.
- `VMTEST_KEEP_SRC=1`: keep the debug kernel's source tree after building it.
